//! J1939 control and diagnostic messages in the ordinary Trace (DEV-046,
//! REQ-J1939-008).
//!
//! J1939 defines these groups itself, so they need no DBC. They are named only
//! on a channel with a J1939 DBC, because nothing else says that a channel
//! carries J1939, and a definition in an enabled DBC always comes first.
//! Every text describes the shown frame alone; requests and answers are not
//! paired.

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, Observed},
    protocol_plugin::j1939::{
        control::{interpret, Answer, Control, FaultList},
        Dm1, Dtc, Error, Header, Name, Pgn,
    },
};
use canexus_studio::design_system::components as ds;
use eframe::egui;

use crate::{
    dbc_library::DbcSlot,
    j1939_transport::{is_j1939_channel, lines, Transfer},
    trace_format::{FrameName, ViewContext},
    trace_style::RowKind,
};

/// Faults named in one line; the Inspector lists all.
const CELL_FAULTS: usize = 4;
/// Address that means every ECU, or no address in an answer.
const GLOBAL: u8 = u8::MAX;

/// Lamps of a DM1 or DM2 list with the position of their two status bits.
pub(crate) const LAMPS: [(&str, u8); 4] = [
    ("Malfunction (MIL)", 6),
    ("Red stop (RSL)", 4),
    ("Amber warning (AWL)", 2),
    ("Protect (PL)", 0),
];

/// Status and flash code of the lamp at `shift`.
pub(crate) fn lamp_fields(lamps: u8, flash: u8, shift: u8) -> (&'static str, &'static str) {
    let status = match (lamps >> shift) & 3 {
        0 => "Off",
        1 => "On",
        2 => "Error",
        _ => "Unavailable",
    };
    let flashing = match (flash >> shift) & 3 {
        0 => "Slow (1 Hz)",
        1 => "Fast (2 Hz)",
        2 => "Reserved",
        _ => "Unavailable / no flash",
    };
    (status, flashing)
}

/// J1939 identifier of a frame on a J1939 channel. CAN FD, remote frames and
/// the extended data page are not J1939 on Classic CAN.
fn header(slots: &[DbcSlot], event: &Observed<CanFrame>) -> Option<Header> {
    let flags = event.value.flags();
    let header = Header::decode(event.value.id())
        .filter(|header| header.pgn.raw() & 0x2_0000 == 0)
        .filter(|_| flags.format == CanFormat::Classic && !flags.remote)?;
    is_j1939_channel(slots, event.channel).then_some(header)
}

/// Name of a control or diagnostic message, or of the one that `transfer`
/// completes with this frame.
pub(crate) fn name(
    slots: &[DbcSlot],
    transfer: Option<&Transfer>,
    event: &Observed<CanFrame>,
) -> Option<FrameName<'static>> {
    // Application messages leave here before the DBCs are looked through.
    let own = Header::decode(event.value.id())?;
    own.pgn.standard_name()?;
    let header = header(slots, event)?;
    let completed = transfer.and_then(|transfer| {
        let payload = transfer.completed_by(event)?;
        group_name(transfer.pgn(), transfer.sender(), payload, true)
    });
    completed.or_else(|| group_name(header.pgn, header.source, event.value.data(), false))
}

fn group_name(
    pgn: Pgn,
    source: u8,
    payload: &[u8],
    reassembled: bool,
) -> Option<FrameName<'static>> {
    let group = pgn.standard_name()?;
    let (name, kind) = match interpret(pgn, source, payload, reassembled) {
        Some(Ok(control)) => name_and_kind(&control, group),
        // An undecodable frame still belongs to its group.
        Some(Err(_)) | None => (group, RowKind::Message),
    };
    Some(FrameName::protocol(name, kind))
}

fn name_and_kind(control: &Control<'_>, group: &'static str) -> (&'static str, RowKind) {
    match control {
        Control::Request(_) | Control::ClearFault { .. } => (group, RowKind::DiagnosticRequest),
        Control::Acknowledgement { answer, .. } => match answer {
            Answer::Positive => (group, RowKind::DiagnosticResponse),
            Answer::Negative => ("Negative acknowledgement", RowKind::DiagnosticNegative),
            Answer::AccessDenied => ("Access denied", RowKind::DiagnosticNegative),
            Answer::CannotRespond => ("Cannot respond", RowKind::DiagnosticNegative),
        },
        Control::ClearFaultAnswer { reason: None, .. } => {
            ("DM22 accepted", RowKind::DiagnosticResponse)
        }
        Control::ClearFaultAnswer { .. } => ("DM22 refused", RowKind::DiagnosticNegative),
        Control::CannotClaim(_) => ("Cannot claim address", RowKind::Message),
        Control::Announcement { directed: true, .. } => ("TP.CM RTS", RowKind::Transport),
        Control::Announcement { .. } => ("TP.CM BAM", RowKind::Transport),
        Control::ClearToSend { .. } => ("TP.CM CTS", RowKind::Transport),
        Control::EndOfMessage { .. } => ("TP.CM EndOfMsgAck", RowKind::Transport),
        Control::Abort { .. } => ("TP.CM Abort", RowKind::Transport),
        Control::Data(_) => (group, RowKind::Transport),
        Control::AddressClaimed(_)
        | Control::CommandedAddress { .. }
        | Control::ActiveFaults(_)
        | Control::PreviousFaults(_) => (group, RowKind::Message),
    }
}

/// `Name (PGN 0xFECA)` or `PGN 0xFECA`. The name comes from the DBC as for a
/// message of `sender`, otherwise from the standard.
pub(crate) fn group_text(slots: &[DbcSlot], channel: ChannelId, pgn: Pgn, sender: u8) -> String {
    let number = format!("PGN 0x{:04X}", pgn.raw());
    let defined = slots
        .iter()
        .filter(|slot| slot.enabled && slot.scope.applies_to(channel))
        .find_map(|slot| slot.entry.group_match(pgn, sender).message());
    match defined
        .map(|found| found.message.name.as_str())
        .or_else(|| pgn.standard_name())
    {
        Some(name) => format!("{name} ({number})"),
        None => number,
    }
}

/// One line on a control or diagnostic message of its own frame.
pub(crate) fn text(slots: &[DbcSlot], event: &Observed<CanFrame>) -> Option<String> {
    Header::decode(event.value.id())?.pgn.standard_name()?;
    let header = header(slots, event)?;
    let destination = header.destination.unwrap_or(GLOBAL);
    interpret(header.pgn, header.source, event.value.data(), false)
        .map(|control| describe(slots, event.channel, (header.source, destination), &control))
}

/// One line on the control or diagnostic message that `transfer` carried.
pub(crate) fn transferred_text(
    slots: &[DbcSlot],
    transfer: &Transfer,
    payload: &[u8],
) -> Option<String> {
    interpret(transfer.pgn(), transfer.sender(), payload, true).map(|control| {
        let route = (transfer.sender(), transfer.destination());
        describe(slots, transfer.channel(), route, &control)
    })
}

fn describe(
    slots: &[DbcSlot],
    channel: ChannelId,
    (source, destination): (u8, u8),
    control: &Result<Control<'_>, Error>,
) -> String {
    let group = |pgn, sender| group_text(slots, channel, pgn, sender);
    let control = match control {
        Ok(control) => control,
        Err(Error::UnsupportedConversion) => {
            return "Fault list in an old SPN format, not decoded".to_owned();
        }
        Err(_) => return "Payload does not have the format of this message".to_owned(),
    };
    match control {
        Control::Request(pgn) => match destination {
            GLOBAL => format!("{} requested from all", group(*pgn, GLOBAL)),
            ecu => format!("{} requested from 0x{ecu:02X}", group(*pgn, ecu)),
        },
        Control::Acknowledgement {
            answer,
            pgn,
            requester,
        } => {
            let answer = match answer {
                Answer::Positive => "Accepted",
                Answer::Negative => "Refused or not supported",
                Answer::AccessDenied => "Access denied",
                Answer::CannotRespond => "Cannot respond now",
            };
            let requester =
                requester.map_or_else(String::new, |address| format!(", asked by 0x{address:02X}"));
            format!("{answer}: {}{requester}", group(*pgn, source))
        }
        Control::AddressClaimed(name) => format!("0x{source:02X} is {}", ecu_text(*name)),
        Control::CannotClaim(name) => format!("No address for {}", ecu_text(*name)),
        Control::CommandedAddress { name, address } => {
            format!("Address 0x{address:02X} for {}", ecu_text(*name))
        }
        Control::ActiveFaults(list) => faults_text(list, "active"),
        Control::PreviousFaults(list) => faults_text(list, "previous"),
        Control::ClearFault { list, fault } => {
            format!("Clear {} fault {}", list_text(*list), fault_text(*fault))
        }
        Control::ClearFaultAnswer {
            list,
            fault,
            reason,
        } => {
            let fault = format!("{} fault {}", list_text(*list), fault_text(*fault));
            match reason {
                None => format!("Clearing accepted: {fault}"),
                Some(code) => format!("Clearing refused with reason {code}: {fault}"),
            }
        }
        Control::Announcement {
            directed,
            pgn,
            length,
            packets,
        } => {
            let receiver = if *directed {
                format!("0x{destination:02X}")
            } else {
                "all".to_owned()
            };
            format!(
                "{} to {receiver}, {length} bytes in {packets} packets",
                group(*pgn, source)
            )
        }
        // The answers of a directed transfer go to the sender of its data.
        Control::ClearToSend {
            pgn, packets: 0, ..
        } => format!("Wait with {}", group(*pgn, destination)),
        Control::ClearToSend { pgn, packets, next } => format!(
            "Send {packets} packets from number {next} of {}",
            group(*pgn, destination)
        ),
        Control::EndOfMessage {
            pgn,
            length,
            packets,
        } => format!(
            "Received {}, {length} bytes in {packets} packets",
            group(*pgn, destination)
        ),
        // Either side may abort, so the sender of the data is not known.
        Control::Abort { pgn, reason } => {
            format!("Aborted with reason {reason}: {}", group(*pgn, GLOBAL))
        }
        Control::Data(packet) => format!("Packet {packet}"),
    }
}

fn ecu_text(name: Name) -> String {
    format!(
        "manufacturer {}, function {}, instance {}, identity {}",
        name.manufacturer_code(),
        name.function(),
        name.function_instance(),
        name.identity_number()
    )
}

const fn list_text(list: FaultList) -> &'static str {
    match list {
        FaultList::Active => "active",
        FaultList::PreviouslyActive => "previous",
    }
}

fn fault_text(fault: Dtc) -> String {
    let count = fault
        .occurrence_count
        .map_or_else(String::new, |count| format!(" ({count}\u{d7})"));
    format!("SPN {} FMI {}{count}", fault.spn, fault.fmi)
}

/// `2 active faults, Amber warning (AWL) on: SPN 100 FMI 4 (5×), …`
fn faults_text(list: &Dm1<'_>, kind: &str) -> String {
    let total = list.dtcs().count();
    let mut text = match total {
        0 => format!("No {kind} faults"),
        1 => format!("1 {kind} fault"),
        _ => format!("{total} {kind} faults"),
    };
    for (lamp, shift) in LAMPS {
        if (list.lamps >> shift) & 3 == 1 {
            text.push_str(&format!(", {lamp} on"));
        }
    }
    let shown: Vec<_> = list.dtcs().take(CELL_FAULTS).map(fault_text).collect();
    if !shown.is_empty() {
        text.push_str(": ");
        text.push_str(&shown.join(", "));
        if total > shown.len() {
            text.push_str(&format!(" \u{2026} +{} more", total - shown.len()));
        }
    }
    text
}

/// Inspector section with the J1939 fields of the identifier and, for control
/// and diagnostic messages, the decoded payload of the frame.
pub(crate) fn inspector_section(
    ui: &mut egui::Ui,
    event: &Observed<CanFrame>,
    view: &ViewContext<'_>,
) {
    let Some(header) = header(view.dbc, event) else {
        return;
    };
    ui.separator();
    ui.strong("J1939 frame");
    ds::property_grid(ui, "j1939-frame", |ui| {
        let destination = match header.destination {
            None | Some(GLOBAL) => "All".to_owned(),
            Some(address) => format!("0x{address:02X}"),
        };
        for (label, value) in [
            (
                "Group",
                group_text(view.dbc, event.channel, header.pgn, header.source),
            ),
            ("Sender", format!("0x{:02X}", header.source)),
            ("Destination", destination),
            ("Priority", header.priority.to_string()),
        ] {
            ui.label(label);
            ui.label(value);
            ui.end_row();
        }
    });
    if let Some(text) = text(view.dbc, event) {
        ui.add(egui::Label::new(text).wrap());
    }
    if let Some(Ok(control)) = interpret(header.pgn, header.source, event.value.data(), false) {
        details(ui, &control);
    }
}

/// Decoded control or diagnostic message that `transfer` carried. Returns
/// whether there is one.
pub(crate) fn transferred_section(
    ui: &mut egui::Ui,
    slots: &[DbcSlot],
    transfer: &Transfer,
    payload: &[u8],
) -> bool {
    let Some(text) = transferred_text(slots, transfer, payload) else {
        return false;
    };
    ui.add(egui::Label::new(text).wrap());
    if let Some(Ok(control)) = interpret(transfer.pgn(), transfer.sender(), payload, true) {
        details(ui, &control);
    }
    true
}

/// Lamps and all faults of a list, or the fields of a NAME.
fn details(ui: &mut egui::Ui, control: &Control<'_>) {
    match control {
        Control::ActiveFaults(list) | Control::PreviousFaults(list) => {
            ds::property_grid(ui, "j1939-lamps", |ui| {
                for (lamp, shift) in LAMPS {
                    let (status, flashing) = lamp_fields(list.lamps, list.flash, shift);
                    ui.label(lamp);
                    ui.label(format!("{status} \u{b7} {flashing}"));
                    ui.end_row();
                }
            });
            let faults: Vec<_> = list.dtcs().collect();
            if !faults.is_empty() {
                let title = format!("Faults ({})", faults.len());
                ds::tree_branch(ui, "j1939-faults", &title, |ui| {
                    lines(ui, "faults", faults.len(), |ui, line| {
                        ui.monospace(fault_text(faults[line]));
                    });
                });
            }
        }
        Control::AddressClaimed(name)
        | Control::CannotClaim(name)
        | Control::CommandedAddress { name, .. } => {
            ds::property_grid(ui, "j1939-name", |ui| {
                for (label, value) in [
                    ("NAME", format!("0x{:016X}", name.0)),
                    ("Manufacturer", name.manufacturer_code().to_string()),
                    ("Function", name.function().to_string()),
                    ("Function instance", name.function_instance().to_string()),
                    ("ECU instance", name.ecu_instance().to_string()),
                    ("Identity number", name.identity_number().to_string()),
                    ("Vehicle system", name.vehicle_system().to_string()),
                    (
                        "Vehicle system instance",
                        name.vehicle_system_instance().to_string(),
                    ),
                    ("Industry group", name.industry_group().to_string()),
                    (
                        "Can change its address",
                        if name.arbitrary_address_capable() {
                            "Yes".to_owned()
                        } else {
                            "No".to_owned()
                        },
                    ),
                ] {
                    ui.label(label);
                    ui.label(value);
                    ui.end_row();
                }
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
