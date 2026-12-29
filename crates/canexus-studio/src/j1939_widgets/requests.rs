//! Requests of the J1939 widgets and their answers.
//!
//! A click sends one request through the capture worker, which authorizes and
//! transmits it (see [`crate::send_engine::j1939`]). Fault lists and address
//! claims appear in the widgets because they were observed on the bus, not
//! because an answer was reported here. Other answers are kept per widget
//! until the next measurement. Clearing faults needs a confirmation that names
//! everything it affects; an accepted command changes no list that is shown.

use super::{ecu_text, table_time, StatusKind};
use crate::{
    capture::{Snapshot, TxLink},
    send_engine::{
        j1939::{Outcome, Request as BusRequest},
        TxCommand,
    },
    toolbar_icons::ToolbarIcon,
};
use canexus_core::{
    event::ChannelId,
    protocol_plugin::j1939::{
        control::{Answer, FaultList},
        exchange::{Clear, Failure, Reply, Report, ANSWER_TIMEOUT},
        request::{Request, DEFAULT_PRIORITY, GLOBAL_ADDRESS},
        Claim, Monitor, Name, Pgn,
    },
    time::EventTimestamp,
};
use canexus_studio::design_system::components::{self as ds, ButtonKind};
use eframe::egui;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const ADDRESS_CLAIM: u32 = 0xEE00;
pub(super) const DM1: u32 = 0xFECA;
pub(super) const DM2: u32 = 0xFECB;
const VEHICLE_IDENTIFICATION: u32 = 0xFEEC;
/// Answers kept by one widget; the oldest are dropped first.
const MAX_ANSWERS: usize = 256;

static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct Waiting {
    ticket: u64,
    request: Request,
    clear: Option<Clear>,
    /// The measurement of the request; it can end first.
    link: TxLink,
}

#[derive(Clone)]
struct Stored {
    channel: ChannelId,
    address: u8,
    pgn: Pgn,
    at: Option<EventTimestamp>,
    fields: Vec<(&'static str, String)>,
}

/// Clearing that the user has to confirm.
#[derive(Clone, Copy)]
struct Confirmation {
    target: Target,
    clear: Clear,
    /// ECU behind the address when the dialog was opened.
    name: Option<Name>,
}

/// Requests of one widget. Nothing of it is saved.
#[derive(Clone)]
pub(super) struct Requests {
    epoch: u64,
    waiting: Option<Waiting>,
    pub(super) notice: Option<(StatusKind, String)>,
    answers: Vec<Stored>,
    confirmation: Option<Confirmation>,
    /// Group chosen for the selected ECU.
    group: Pgn,
}

impl Default for Requests {
    fn default() -> Self {
        Self {
            epoch: 0,
            waiting: None,
            notice: None,
            answers: Vec::new(),
            confirmation: None,
            group: pgn(VEHICLE_IDENTIFICATION),
        }
    }
}

/// Where a request goes.
#[derive(Clone, Copy)]
pub(super) struct Target {
    pub channel: u32,
    /// Source address of CANexus.
    pub own: u8,
    /// Address of one ECU or [`GLOBAL_ADDRESS`].
    pub ecu: u8,
}

fn pgn(value: u32) -> Pgn {
    Pgn::new(value).expect("a canonical PGN")
}

fn group_name(pgn: Pgn) -> String {
    pgn.standard_name()
        .map_or_else(|| format!("PGN 0x{:04X}", pgn.raw()), str::to_owned)
}

/// Last address claim of the ECU that `target` is for.
fn claim(snapshot: &Snapshot, target: Target) -> Option<Claim> {
    snapshot
        .transfers
        .with_nodes(ChannelId::new(target.channel), |monitor| {
            monitor.claim(target.ecu)
        })
        .flatten()
}

fn address_text(address: u8) -> String {
    format!("0x{address:02X}")
}

/// Text of an identification group, or its bytes.
fn fields(pgn: Pgn, payload: &[u8]) -> Vec<(&'static str, String)> {
    let names: &[&str] = match pgn.raw() {
        VEHICLE_IDENTIFICATION => &["VIN"],
        0xFEEB => &["Make", "Model", "Serial number", "Unit number"],
        0xFDC5 => &["Part number", "Serial number", "Location", "Type"],
        0xFEDA => &["Software"],
        _ => &[],
    };
    // Software identification starts with the number of its fields.
    let text = match pgn.raw() {
        0xFEDA => payload.get(1..).unwrap_or_default(),
        _ => payload,
    };
    let used = text.iter().rposition(|byte| *byte != 0xFF);
    let text = &text[..used.map_or(0, |last| last + 1)];
    let printable = text.iter().all(|byte| (0x20..0x7F).contains(byte));
    if names.is_empty() || text.is_empty() || !printable {
        let bytes: Vec<_> = payload.iter().map(|byte| format!("{byte:02X}")).collect();
        return vec![("Bytes", bytes.join(" "))];
    }
    let text = String::from_utf8_lossy(text);
    text.split('*')
        .enumerate()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(index, value)| {
            let name = names.get(index).or(names.last()).copied();
            (name.unwrap_or_default(), value.trim().to_owned())
        })
        .collect()
}

/// "all active faults" or "the active fault SPN 100, FMI 1".
fn clear_text(clear: Clear) -> String {
    let list_name = |list| match list {
        FaultList::Active => "active",
        FaultList::PreviouslyActive => "previous",
    };
    match clear {
        Clear::All(list) => format!("all {} faults", list_name(list)),
        Clear::Fault { list, spn, fmi } => {
            format!("the {} fault SPN {spn}, FMI {fmi}", list_name(list))
        }
    }
}

/// Result line of clearing. It never says that a list is empty.
fn describe_clear(report: &Report, clear: Clear) -> (StatusKind, String) {
    let ecu = address_text(report.request.destination);
    let faults = clear_text(clear);
    let request = match clear {
        Clear::All(FaultList::Active)
        | Clear::Fault {
            list: FaultList::Active,
            ..
        } => "DM1",
        _ => "DM2",
    };
    let failure = match &report.result {
        Ok(_) => {
            return (
                StatusKind::Success,
                format!("{ecu} accepted clearing {faults}. Request {request} for the new list."),
            )
        }
        Err(failure) => failure,
    };
    let refused = |reason: &str| format!("{ecu} did not clear {faults}: {reason}");
    let text = match failure {
        Failure::Refused(Answer::AccessDenied) => refused("access denied"),
        Failure::Refused(Answer::CannotRespond) => refused("busy"),
        Failure::Refused(_) => refused("not supported or not possible now"),
        Failure::ClearRefused(code) => refused(&format!("refused with code {code}")),
        Failure::NotOnBus | Failure::Send(_) => {
            format!("The command to clear {faults} was not sent")
        }
        // The command was on its way; only a new list can tell.
        _ => format!(
            "No confirmation from {ecu} for clearing {faults}. It may have been done; \
             request {request} for the current list."
        ),
    };
    (StatusKind::Error, text)
}

/// Result line of a finished request.
fn describe(report: &Report) -> (StatusKind, String) {
    if let Some(clear) = report.clear {
        return describe_clear(report, clear);
    }
    let ecu = address_text(report.request.destination);
    let group = group_name(report.request.pgn);
    let failure = match &report.result {
        Ok(Reply::Payload(_)) => return (StatusKind::Success, format!("{ecu} sent {group}")),
        Ok(Reply::Acknowledged) => {
            return (
                StatusKind::Warning,
                format!("{ecu} accepted the request for {group}, but sent nothing"),
            )
        }
        Ok(Reply::Senders(senders)) => {
            let list: Vec<_> = senders.iter().map(|sender| address_text(*sender)).collect();
            return (
                StatusKind::Success,
                format!("{group}: answer from {}", list.join(", ")),
            );
        }
        Err(failure) => failure,
    };
    let seconds = ANSWER_TIMEOUT.as_secs_f32();
    let text = match failure {
        Failure::NoAnswer if report.request.destination == GLOBAL_ADDRESS => {
            format!("No ECU sent {group} within {seconds} s")
        }
        Failure::NoAnswer => format!("{ecu} did not answer within {seconds} s ({group})"),
        Failure::Refused(Answer::AccessDenied) => format!("{ecu} denied access to {group}"),
        Failure::Refused(Answer::CannotRespond) => {
            format!("{ecu} is busy and cannot send {group} now")
        }
        Failure::Refused(_) => format!("{ecu} does not support {group}"),
        Failure::Incomplete { received, length } => {
            format!("The answer of {ecu} stopped after {received} of {length} bytes ({group})")
        }
        Failure::ClearRefused(code) => format!("{ecu} refused with code {code}"),
        Failure::Aborted(code) => format!("{ecu} aborted its answer with code {code} ({group})"),
        Failure::AddressConflict => format!(
            "Another node sends with the own address {}. Choose another own address.",
            address_text(report.request.source)
        ),
        Failure::NotOnBus => "The request was not seen on the bus".to_owned(),
        Failure::Send(reason) => format!("The request could not be sent: {reason}"),
        Failure::Cancelled(reason) => format!("Request ended: {reason}"),
    };
    (StatusKind::Error, text)
}

impl Requests {
    /// Takes over a new measurement and the result of the own request.
    pub(super) fn sync(&mut self, snapshot: &Snapshot) {
        if self.epoch != snapshot.epoch {
            self.epoch = snapshot.epoch;
            self.answers.clear();
            // A confirmation is valid for one measurement only.
            self.confirmation = None;
            if self.waiting.is_none() {
                self.notice = None;
            }
        }
        let Some(waiting) = &self.waiting else { return };
        let (live, status) = waiting.link.j1939_status();
        let notice = match status.result(waiting.ticket) {
            Some(Outcome::Refused(reason)) => (StatusKind::Error, format!("Not sent: {reason}")),
            Some(Outcome::Done(report)) => {
                let report = report.clone();
                self.store(&report);
                describe(&report)
            }
            None if !live => (
                StatusKind::Error,
                "The measurement ended before the answer".to_owned(),
            ),
            None => return,
        };
        self.waiting = None;
        self.notice = Some(notice);
    }

    /// Keeps an answer that the widgets do not show from the observations.
    fn store(&mut self, report: &Report) {
        let Ok(Reply::Payload(payload)) = &report.result else {
            return;
        };
        let (channel, address, pgn) = (
            report.channel,
            report.request.destination,
            report.request.pgn,
        );
        if matches!(pgn.raw(), ADDRESS_CLAIM | DM1 | DM2) {
            return;
        }
        self.answers
            .retain(|a| (a.channel, a.address, a.pgn) != (channel, address, pgn));
        if self.answers.len() >= MAX_ANSWERS {
            self.answers.remove(0);
        }
        self.answers.push(Stored {
            channel,
            address,
            pgn,
            at: report.at,
            fields: fields(pgn, payload),
        });
    }

    /// Why nothing can be requested now.
    fn problem(&self, snapshot: &Snapshot, tx: Option<&TxLink>, target: Target) -> Option<String> {
        let Some((tx, status)) = tx.and_then(|tx| {
            let (live, status) = tx.j1939_status();
            live.then_some((tx, status))
        }) else {
            return Some("Start the measurement to send requests".to_owned());
        };
        if let Some(reason) = tx.target().channel_problem(target.channel) {
            return Some(reason);
        }
        if status.busy() || self.waiting.is_some() {
            return Some("Another J1939 request is still running".to_owned());
        }
        if target.ecu == target.own {
            return Some("This is the own address of CANexus".to_owned());
        }
        let used =
            snapshot
                .transfers
                .with_nodes(ChannelId::new(target.channel), |monitor: &Monitor| {
                    monitor
                        .sender(target.own)
                        .is_some_and(|sender| sender.received)
                });
        used.unwrap_or(false).then(|| {
            format!(
                "Another node uses {}. Choose another own address.",
                address_text(target.own)
            )
        })
    }

    /// A button that sends one request.
    pub(super) fn button(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        snapshot: &Snapshot,
        tx: Option<&TxLink>,
        target: Target,
        group: u32,
    ) {
        let problem = self.problem(snapshot, tx, target);
        let response = ds::button(ui, ButtonKind::Secondary, label, problem.is_none());
        let receiver = if target.ecu == GLOBAL_ADDRESS {
            "all ECUs".to_owned()
        } else {
            address_text(target.ecu)
        };
        let name = group_name(pgn(group));
        let clicked = response.clicked();
        match (problem, tx) {
            (Some(reason), _) => {
                response.on_disabled_hover_text(reason);
            }
            (None, Some(tx)) => {
                response.on_hover_text(format!(
                    "Sends one request for {name} to {receiver} on CAN {}",
                    target.channel + 1
                ));
                if clicked {
                    self.send(tx, target, pgn(group));
                }
            }
            (None, None) => {}
        }
    }

    pub(super) fn send(&mut self, tx: &TxLink, target: Target, pgn: Pgn) {
        self.transmit(tx, target, pgn, None);
    }

    fn transmit(&mut self, tx: &TxLink, target: Target, pgn: Pgn, clear: Option<Clear>) {
        let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
        let request = Request {
            pgn,
            source: target.own,
            destination: target.ecu,
            priority: DEFAULT_PRIORITY,
        };
        let sent = tx.send(TxCommand::J1939(BusRequest {
            ticket,
            channel: ChannelId::new(target.channel),
            request,
            clear,
        }));
        match sent {
            Ok(()) => {
                self.notice = None;
                self.waiting = Some(Waiting {
                    ticket,
                    request,
                    clear,
                    link: tx.clone(),
                });
            }
            Err(error) => {
                self.notice = Some((
                    StatusKind::Error,
                    format!("The measurement did not take the request ({error:?})"),
                ));
            }
        }
    }

    /// A button that opens the confirmation for clearing faults of one ECU.
    pub(super) fn clear_button(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        snapshot: &Snapshot,
        tx: Option<&TxLink>,
        target: Target,
        clear: Clear,
    ) {
        let problem = self.problem(snapshot, tx, target);
        let response = ds::icon_button(
            ui,
            ButtonKind::Quiet,
            ToolbarIcon::Delete,
            label,
            problem.is_none(),
        );
        let clicked = response.clicked();
        if let Some(reason) = problem {
            response.on_disabled_hover_text(reason);
            return;
        }
        response.on_hover_text(format!(
            "Clear {} of {}. Asks before anything is sent.",
            clear_text(clear),
            address_text(target.ecu)
        ));
        if clicked {
            self.ask_to_clear(snapshot, target, clear);
        }
    }

    pub(super) fn ask_to_clear(&mut self, snapshot: &Snapshot, target: Target, clear: Clear) {
        self.confirmation = Some(Confirmation {
            target,
            clear,
            name: claim(snapshot, target).map(|claim| claim.name),
        });
    }

    /// Draws the open confirmation and sends the command once it is given.
    pub(super) fn confirm(&mut self, ui: &egui::Ui, snapshot: &Snapshot, tx: Option<&TxLink>) {
        let Some(Confirmation {
            target,
            clear,
            name,
        }) = self.confirmation
        else {
            return;
        };
        let claim = claim(snapshot, target);
        let problem = if claim.map(|claim| claim.name) == name {
            self.problem(snapshot, tx, target)
        } else {
            Some("This address was claimed meanwhile. Check the ECU and ask again.".to_owned())
        };
        let ecu = match claim {
            Some(claim) if claim.contested => "several ECUs claimed this address".to_owned(),
            Some(claim) => ecu_text(claim.name),
            None => "unknown, no address claim seen".to_owned(),
        };
        let faults = clear_text(clear);
        let title = format!("Clear {faults}?");
        let id = ui.scope_id().with("j1939-clear");
        let response = ds::dialog(ui.ctx(), id, &title, |ui| {
            ui.set_max_width(440.0);
            ds::property_grid(ui, "j1939-clear-scope", |ui| {
                for (label, value) in [
                    ("ECU", format!("{} \u{b7} {ecu}", address_text(target.ecu))),
                    ("Channel", crate::channel_names::label(target.channel)),
                    ("Own address", address_text(target.own)),
                    ("Message", group_name(clear.pgn())),
                ] {
                    ui.label(label);
                    ui.label(value);
                    ui.end_row();
                }
            });
            ui.label("The ECU deletes this information and possibly related data. This cannot be undone.");
            if let Some(problem) = &problem {
                ds::status(ui, StatusKind::Error, problem);
            }
            ui.horizontal(|ui| {
                let cancel = ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked();
                let kind = ButtonKind::Destructive;
                let clear = ds::icon_button(
                    ui,
                    kind,
                    ToolbarIcon::Delete,
                    "Clear faults",
                    problem.is_none(),
                )
                .clicked();
                (cancel, clear)
            })
            .inner
        });
        let (cancel, confirmed) = response.inner;
        if confirmed && problem.is_none() {
            self.confirmation = None;
            if let Some(tx) = tx {
                self.transmit(tx, target, clear.pgn(), Some(clear));
            }
        } else if cancel || response.should_close() {
            self.confirmation = None;
        }
    }

    /// State of the running request or the result of the last one.
    pub(super) fn status(&self, ui: &mut egui::Ui) {
        if let Some(waiting) = &self.waiting {
            let group = match waiting.clear {
                Some(clear) => format!("the answer to clear {}", clear_text(clear)),
                None => group_name(waiting.request.pgn),
            };
            let text = if waiting.request.destination == GLOBAL_ADDRESS {
                format!("Waiting for {group} of all ECUs\u{2026}")
            } else {
                let ecu = address_text(waiting.request.destination);
                format!("Waiting for {group} of {ecu}\u{2026}")
            };
            ds::status(ui, StatusKind::Info, &text);
        } else if let Some((kind, text)) = &self.notice {
            ds::status(ui, *kind, text);
        }
    }

    /// Request for the selected ECU and what it has answered.
    pub(super) fn ecu(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        tx: Option<&TxLink>,
        target: Target,
    ) {
        ui.horizontal_wrapped(|ui| {
            ds::combo(
                ui,
                "j1939-request-group",
                "Information",
                &group_name(self.group),
                |ui| {
                    for group in Pgn::read_only_groups() {
                        ui.selectable_value(&mut self.group, group, group_name(group));
                    }
                },
            );
            let group = self.group.raw();
            self.button(ui, "Request", snapshot, tx, target, group);
        });
        let channel = ChannelId::new(target.channel);
        let answers: Vec<_> = self
            .answers
            .iter()
            .filter(|answer| answer.channel == channel && answer.address == target.ecu)
            .collect();
        if answers.is_empty() {
            return;
        }
        ds::table(ui, "j1939-answers", true, |ui| {
            for title in ["Answer", "Received (s)", "Content"] {
                ds::table_header(ui, title);
            }
            ui.end_row();
            for answer in answers {
                for (index, (name, value)) in answer.fields.iter().enumerate() {
                    if index == 0 {
                        ui.label(group_name(answer.pgn));
                        ds::table_number(ui, table_time(snapshot, answer.at.as_ref()));
                    } else {
                        ui.label("");
                        ui.label("");
                    }
                    ui.label(format!("{name}: {value}"));
                    ui.end_row();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identification_is_split_into_its_named_fields() {
        let text = |group, payload: &[u8]| fields(pgn(group), payload);
        assert_eq!(
            text(VEHICLE_IDENTIFICATION, b"WCNX0DEMO00000001*"),
            [("VIN", "WCNX0DEMO00000001".to_owned())]
        );
        assert_eq!(
            text(0xFEEB, b"CNX*DEMO**7*"),
            [
                ("Make", "CNX".to_owned()),
                ("Model", "DEMO".to_owned()),
                ("Unit number", "7".to_owned())
            ]
        );
        assert_eq!(
            text(0xFEDA, b"\x02V1*V2*\xFF\xFF"),
            [("Software", "V1".to_owned()), ("Software", "V2".to_owned())]
        );
        // Numbers and unreadable text stay bytes.
        assert_eq!(text(0xFEE5, &[1, 0xFF]), [("Bytes", "01 FF".to_owned())]);
        assert_eq!(
            text(VEHICLE_IDENTIFICATION, &[0xFF; 2]),
            [("Bytes", "FF FF".to_owned())]
        );
    }
}
