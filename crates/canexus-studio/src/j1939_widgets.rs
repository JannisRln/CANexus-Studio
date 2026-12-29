//! J1939 Network Explorer and J1939 Diagnostics (DEV-046, REQ-J1939-007).
//!
//! Both widgets show what the capture or replay worker has observed (see
//! [`crate::j1939_transport`]). Only a click on a request button sends
//! something; opening, selecting and restoring them has no effect on the bus.
//! Each instance has its own channel, ECU and filter.

use canexus_core::{
    event::ChannelId,
    protocol_plugin::j1939::{
        control::FaultList,
        diagnostics::Snapshot as FaultSnapshot,
        exchange::Clear,
        network::{Departure, Sender},
        request::GLOBAL_ADDRESS,
        sim::SimulatedEcu,
        Claim, Dtc, Monitor, Name,
    },
    time::EventTimestamp,
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{
    capture::{Snapshot, TxLink},
    generator_panel::TOOL_ADDRESS,
    j1939_frames::{ecu_text, lamp_fields, name_fields, LAMPS},
    msg_timing::channel_text,
    toolbar_icons::ToolbarIcon,
    trace_format::{format_seconds, ViewContext},
};

mod requests;

use requests::{Requests, Target};

pub(crate) const NETWORK_KIND: &str = "builtin.j1939.network";
pub(crate) const DIAGNOSTICS_KIND: &str = "builtin.j1939.diagnostics";

/// Number of ordinary ECU addresses; 0xFE and 0xFF belong to no ECU.
const ADDRESSES: u8 = 0xFE;
const MAX_SEARCH: usize = 128;
/// Channels that can be chosen before anything was received.
const CHANNELS: u32 = 8;

/// ECU that answers requests on the virtual bus.
pub(crate) fn virtual_ecu() -> SimulatedEcu {
    SimulatedEcu::new(0x00, Name(0x8000_0A00_1230_0005))
}

/// One widget with its saved settings and its requests.
#[derive(Clone, Default)]
pub(crate) struct J1939Widget {
    pub(crate) view: J1939View,
    requests: Requests,
    /// Set for one frame by "Open Diagnostics".
    open: Option<OpenDiagnostics>,
}

/// ECU whose faults the user wants to see.
#[derive(Clone, Copy)]
pub(crate) struct OpenDiagnostics(Target);

impl OpenDiagnostics {
    pub(crate) fn is_shown_by(&self, view: &J1939View) -> bool {
        view.channel == self.0.channel && view.ecu == Some(self.0.ecu)
    }

    /// Changes only what is shown; the own address stays.
    pub(crate) fn apply(&self, view: &mut J1939View) {
        view.channel = self.0.channel;
        view.ecu = Some(self.0.ecu);
    }

    #[cfg(test)]
    pub(crate) fn test(channel: u32, ecu: u8, own: u8) -> Self {
        Self(Target { channel, own, ecu })
    }

    pub(crate) fn new_view(&self) -> J1939View {
        J1939View {
            channel: self.0.channel,
            ecu: Some(self.0.ecu),
            own_address: self.0.own,
            ..J1939View::default()
        }
    }
}

impl From<J1939View> for J1939Widget {
    fn from(view: J1939View) -> Self {
        Self {
            view,
            requests: Requests::default(),
            open: None,
        }
    }
}

impl J1939Widget {
    pub(crate) fn take_open_diagnostics(&mut self) -> Option<OpenDiagnostics> {
        self.open.take()
    }

    #[cfg(test)]
    pub(crate) fn set_test_result(&mut self, text: &str) {
        self.requests.notice = Some((StatusKind::Success, text.to_owned()));
    }

    #[cfg(test)]
    pub(crate) fn test_result(&self) -> Option<String> {
        self.requests.notice.as_ref().map(|(_, text)| text.clone())
    }

    /// Continues with the answers and requests of `old`, the same widget
    /// before its page was rebuilt.
    pub(crate) fn resume(&mut self, old: Self) {
        self.requests = old.requests;
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        kind: &str,
        snapshot: &Snapshot,
        tx: Option<&TxLink>,
    ) {
        self.requests.sync(snapshot);
        let host = &mut Host {
            snapshot,
            tx,
            requests: &mut self.requests,
            open: &mut self.open,
        };
        design_system::native_scope(ui, |ui| {
            if kind == NETWORK_KIND {
                self.view.network(ui, host);
            } else {
                self.view.diagnostics(ui, host);
            }
            host.requests.confirm(ui, snapshot, tx);
        });
    }
}

/// What a widget reads and sends through while it is drawn.
struct Host<'a> {
    snapshot: &'a Snapshot,
    tx: Option<&'a TxLink>,
    requests: &'a mut Requests,
    open: &'a mut Option<OpenDiagnostics>,
}

impl Host<'_> {
    fn button(&mut self, ui: &mut egui::Ui, label: &str, target: Target, group: u32) {
        self.requests
            .button(ui, label, self.snapshot, self.tx, target, group);
    }

    fn clear_button(&mut self, ui: &mut egui::Ui, label: &str, target: Target, clear: Clear) {
        self.requests
            .clear_button(ui, label, self.snapshot, self.tx, target, clear);
    }
}

/// Saved settings of one widget. They hold no received data.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct J1939View {
    /// Zero-based channel number, as in the Trace.
    #[serde(with = "crate::channel_names")]
    pub(crate) channel: u32,
    pub(crate) ecu: Option<u8>,
    /// Diagnostics shows the previously active faults (DM2).
    previous: bool,
    search: String,
    conflicts: bool,
    /// Source address of the requests.
    pub(crate) own_address: u8,
}

impl Default for J1939View {
    fn default() -> Self {
        Self {
            channel: 0,
            ecu: None,
            previous: false,
            search: String::new(),
            conflicts: false,
            own_address: TOOL_ADDRESS,
        }
    }
}

impl J1939View {
    pub(crate) fn valid(&self) -> bool {
        self.ecu.is_none_or(|address| address < ADDRESSES)
            && self.own_address < ADDRESSES
            && self.search.chars().count() <= MAX_SEARCH
    }

    /// The list that Diagnostics shows for one ECU.
    fn list(&self) -> FaultList {
        if self.previous {
            FaultList::PreviouslyActive
        } else {
            FaultList::Active
        }
    }

    fn target(&self, ecu: u8) -> Target {
        Target {
            channel: self.channel,
            own: self.own_address,
            ecu,
        }
    }

    fn own_address_field(&mut self, ui: &mut egui::Ui) {
        ds::numeric_field(
            ui,
            "Own address",
            egui::DragValue::new(&mut self.own_address)
                .range(0..=ADDRESSES - 1)
                .hexadecimal(2, false, true)
                .prefix("0x"),
        )
        .on_hover_text("Address that CANexus sends requests from. No ECU may use it.");
    }

    /// Copies the rows of the chosen channel.
    fn rows(&self, snapshot: &Snapshot) -> Vec<Row> {
        snapshot
            .transfers
            .with_nodes(ChannelId::new(self.channel), rows)
            .unwrap_or_default()
    }

    fn channel_combo(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        let observed = snapshot.transfers.j1939_channels();
        ds::combo(
            ui,
            "j1939-channel",
            "Channel",
            &channel_text(self.channel),
            |ui| {
                let mut channels: Vec<_> = (0..CHANNELS)
                    .chain(observed.iter().map(|channel| channel.get()))
                    .chain([self.channel])
                    .collect();
                channels.sort_unstable();
                channels.dedup();
                for channel in channels {
                    let mut text = channel_text(channel);
                    if observed.contains(&ChannelId::new(channel)) {
                        text.push_str(" \u{b7} J1939 seen");
                    }
                    if ui.selectable_label(self.channel == channel, text).clicked() {
                        self.channel = channel;
                    }
                }
            },
        );
    }

    /// Explains why there are no rows.
    fn nothing_seen(&self, ui: &mut egui::Ui, host: &Host<'_>) {
        let others: Vec<_> = host
            .snapshot
            .transfers
            .j1939_channels()
            .into_iter()
            .map(|channel| channel_text(channel.get()))
            .collect();
        let channel = channel_text(self.channel);
        let text = if others.is_empty() && host.tx.is_some_and(|tx| tx.j1939_status().0) {
            format!("No J1939 messages on {channel} yet. ECUs that are silent answer a request.")
        } else if others.is_empty() {
            format!(
                "No J1939 messages on {channel} yet. Start the measurement or play a recording."
            )
        } else {
            format!(
                "No J1939 messages on {channel}. There are some on {}.",
                others.join(", ")
            )
        };
        ds::empty_state(ui, &text);
    }

    fn network(&mut self, ui: &mut egui::Ui, host: &mut Host<'_>) {
        let snapshot = host.snapshot;
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            self.channel_combo(ui, snapshot);
            ds::search_field_with_limit(
                ui,
                "j1939-search",
                "Search ECUs",
                &mut self.search,
                "Address or NAME field",
                MAX_SEARCH,
            );
            ds::checkbox(ui, &mut self.conflicts, "Conflicts only");
            self.own_address_field(ui);
            let all = self.target(GLOBAL_ADDRESS);
            host.button(ui, "Request address claims", all, requests::ADDRESS_CLAIM);
        });
        host.requests.status(ui);
        let rows = self.rows(snapshot);
        if rows.is_empty() {
            self.nothing_seen(ui, host);
            return;
        }
        let homeless = snapshot
            .transfers
            .with_nodes(ChannelId::new(self.channel), Monitor::last_cannot_claim)
            .flatten();
        let time = |timestamp: &EventTimestamp| time_text(snapshot, timestamp);
        egui::ScrollArea::both()
            .id_salt("j1939-network")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if let Some(claim) = homeless {
                    ds::status(
                        ui,
                        StatusKind::Error,
                        &format!(
                            "An ECU found no free address at {} s: {}",
                            time(&claim.observation.timestamp),
                            ecu_text(claim.name)
                        ),
                    );
                }
                let shown: Vec<_> = rows
                    .iter()
                    .filter(|row| row.matches(&self.search))
                    .filter(|row| !self.conflicts || row.contested())
                    .collect();
                if shown.is_empty() {
                    ds::empty_state(ui, "No ECU matches the search and filter.");
                    return;
                }
                ds::table(ui, "j1939-ecus", true, |ui| {
                    for title in ["Address", "Status", "Last message (s)", "Messages", "ECU"] {
                        ds::table_header(ui, title);
                    }
                    ui.end_row();
                    for row in &shown {
                        self.address_cell(ui, row.address);
                        let (kind, status) = row.status();
                        ds::status(ui, kind, &status);
                        ds::table_number(
                            ui,
                            table_time(
                                snapshot,
                                row.sender.map(|sender| sender.last.timestamp).as_ref(),
                            ),
                        );
                        ds::table_number(
                            ui,
                            row.sender.map_or(0, |sender| sender.frames).to_string(),
                        );
                        ui.label(row.name_text());
                        ui.end_row();
                    }
                });
                if let Some(row) = shown.iter().find(|row| self.ecu == Some(row.address)) {
                    ui.separator();
                    row.details(ui, &time);
                    ui.separator();
                    let target = self.target(row.address);
                    if ds::icon_button(
                        ui,
                        ButtonKind::Secondary,
                        ToolbarIcon::Pulse,
                        "Open Diagnostics",
                        true,
                    )
                    .on_hover_text("Show the faults of this ECU on this page. Sends nothing.")
                    .clicked()
                    {
                        *host.open = Some(OpenDiagnostics(target));
                    }
                    host.requests.ecu(ui, snapshot, host.tx, target);
                }
            });
    }

    fn address_cell(&mut self, ui: &mut egui::Ui, address: u8) {
        let selected = self.ecu == Some(address);
        let text = egui::RichText::new(format!("0x{address:02X}")).monospace();
        if ui.selectable_label(selected, text).clicked() {
            self.ecu = (!selected).then_some(address);
        }
    }

    fn diagnostics(&mut self, ui: &mut egui::Ui, host: &mut Host<'_>) {
        let snapshot = host.snapshot;
        let rows = self.rows(snapshot);
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            self.channel_combo(ui, snapshot);
            let selected = self
                .ecu
                .map_or_else(|| "All".to_owned(), |address| format!("0x{address:02X}"));
            ds::combo(ui, "j1939-ecu", "ECU", &selected, |ui| {
                if ui.selectable_label(self.ecu.is_none(), "All").clicked() {
                    self.ecu = None;
                }
                for row in &rows {
                    let text = format!("0x{:02X} \u{b7} {}", row.address, row.name_text());
                    if ui
                        .selectable_label(self.ecu == Some(row.address), text)
                        .clicked()
                    {
                        self.ecu = Some(row.address);
                    }
                }
            });
            if self.ecu.is_some() {
                for (previous, label) in [(false, "Active (DM1)"), (true, "Previous (DM2)")] {
                    if ui
                        .selectable_label(self.previous == previous, label)
                        .clicked()
                    {
                        self.previous = previous;
                    }
                }
            }
            self.own_address_field(ui);
            let target = self.target(self.ecu.unwrap_or(GLOBAL_ADDRESS));
            for (previous, label, group) in [
                (false, "Request DM1", requests::DM1),
                (true, "Request DM2", requests::DM2),
            ] {
                // One ECU: the list that is shown. All: both columns.
                if self.ecu.is_none() || self.previous == previous {
                    host.button(ui, label, target, group);
                }
            }
            if self.ecu.is_some() {
                host.clear_button(ui, "Clear all\u{2026}", target, Clear::All(self.list()));
            }
        });
        host.requests.status(ui);
        if rows.is_empty() {
            self.nothing_seen(ui, host);
            return;
        }
        egui::ScrollArea::both()
            .id_salt("j1939-diagnostics")
            .auto_shrink([false, false])
            .show(ui, |ui| match self.ecu {
                Some(address) => self.fault_list(ui, host, address),
                None => self.fault_overview(ui, &rows),
            });
    }

    /// One line per ECU that has sent a fault list.
    fn fault_overview(&mut self, ui: &mut egui::Ui, rows: &[Row]) {
        if rows.iter().all(|row| row.faults == [None, None]) {
            ds::empty_state(
                ui,
                "No fault lists yet. ECUs send active faults (DM1) on their own and \
                 previous faults (DM2) only on request.",
            );
            return;
        }
        ds::table(ui, "j1939-faults-overview", true, |ui| {
            for title in ["Address", "Active faults", "Previous faults", "ECU"] {
                ds::table_header(ui, title);
            }
            ui.end_row();
            for row in rows.iter().filter(|row| row.faults != [None, None]) {
                self.address_cell(ui, row.address);
                for faults in row.faults {
                    let (kind, text) = match faults {
                        None => (StatusKind::Neutral, "Not received".to_owned()),
                        Some(count) if count.uncertain => (
                            StatusKind::Warning,
                            format!("{}, may be outdated", count.faults),
                        ),
                        Some(FaultCount { faults: 0, .. }) => {
                            (StatusKind::Success, "None".to_owned())
                        }
                        Some(count) => (StatusKind::Error, count.faults.to_string()),
                    };
                    ds::status(ui, kind, &text);
                }
                ui.label(row.name_text());
                ui.end_row();
            }
        });
    }

    fn fault_list(&self, ui: &mut egui::Ui, host: &mut Host<'_>, address: u8) {
        let snapshot = host.snapshot;
        let faults = snapshot
            .transfers
            .with_nodes(ChannelId::new(self.channel), |monitor| {
                let ecu = monitor.diagnostics().ecu(address)?;
                let list = if self.previous {
                    &ecu.previously_active
                } else {
                    &ecu.active
                };
                list.as_ref().map(Faults::from)
            })
            .flatten();
        let Some(faults) = faults else {
            let text = if self.previous {
                format!(
                    "0x{address:02X} has not sent its previous faults (DM2). ECUs send them \
                     only on request."
                )
            } else {
                format!("0x{address:02X} has not sent active faults (DM1) yet.")
            };
            ds::empty_state(ui, &text);
            return;
        };
        let kind = if self.previous { "previous" } else { "active" };
        let (status, summary) = match faults.dtcs.len() {
            0 => (StatusKind::Success, format!("No {kind} faults")),
            1 => (StatusKind::Error, format!("1 {kind} fault")),
            count => (StatusKind::Error, format!("{count} {kind} faults")),
        };
        ui.horizontal_wrapped(|ui| {
            // An old list says nothing about the state now.
            let status = if faults.uncertain {
                StatusKind::Neutral
            } else {
                status
            };
            ds::status(ui, status, &summary);
            ui.label(format!(
                "received at {} s",
                time_text(snapshot, &faults.received)
            ));
        });
        if faults.uncertain {
            ds::status(
                ui,
                StatusKind::Warning,
                "May be outdated: messages were lost or the address changed hands since",
            );
        }
        ds::table(ui, "j1939-lamps", false, |ui| {
            for title in ["Lamp", "Status", "Flashing"] {
                ds::table_header(ui, title);
            }
            ui.end_row();
            for (lamp, shift) in LAMPS {
                let (status, flashing) = lamp_fields(faults.lamps, faults.flash, shift);
                ui.label(lamp);
                let kind = match status {
                    "On" | "Error" => StatusKind::Warning,
                    _ => StatusKind::Neutral,
                };
                ds::status(ui, kind, status);
                ui.label(flashing);
                ui.end_row();
            }
        });
        if faults.dtcs.is_empty() {
            return;
        }
        ui.separator();
        ds::table(ui, "j1939-faults", true, |ui| {
            for title in ["SPN", "FMI", "Occurrences", ""] {
                ds::table_header(ui, title);
            }
            ui.end_row();
            for fault in &faults.dtcs {
                ds::table_number(ui, fault.spn.to_string());
                ds::table_number(ui, fault.fmi.to_string());
                ds::table_number(
                    ui,
                    fault
                        .occurrence_count
                        .map_or_else(|| "\u{2014}".to_owned(), |count| count.to_string()),
                );
                let clear = Clear::Fault {
                    list: self.list(),
                    spn: fault.spn,
                    fmi: fault.fmi,
                };
                ui.push_id((fault.spn, fault.fmi), |ui| {
                    host.clear_button(ui, "Clear\u{2026}", self.target(address), clear);
                });
                ui.end_row();
            }
        });
    }
}

/// Seconds since the first frame, as in the Trace, to the millisecond. "~"
/// marks a value that has no exact start.
fn time_text(snapshot: &Snapshot, timestamp: &EventTimestamp) -> String {
    let view = ViewContext {
        origins: Some(&snapshot.time_origins),
        ..ViewContext::default()
    };
    let (ns, exact) = view.relative_ns(timestamp);
    let text = format_seconds(ns, 3);
    if exact {
        text
    } else {
        format!("~{text}")
    }
}

/// [`time_text`] of a table cell that can be empty.
fn table_time(snapshot: &Snapshot, timestamp: Option<&EventTimestamp>) -> String {
    timestamp.map_or_else(
        || "\u{2014}".to_owned(),
        |timestamp| time_text(snapshot, timestamp),
    )
}

/// Size and quality of one fault list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FaultCount {
    faults: usize,
    uncertain: bool,
}

/// Copy of one fault list.
struct Faults {
    received: EventTimestamp,
    lamps: u8,
    flash: u8,
    uncertain: bool,
    dtcs: Vec<Dtc>,
}

impl From<&FaultSnapshot> for Faults {
    fn from(list: &FaultSnapshot) -> Self {
        Self {
            received: list.last.timestamp,
            lamps: list.lamps,
            flash: list.flash,
            uncertain: list.uncertain,
            dtcs: list.dtcs().to_vec(),
        }
    }
}

/// What is known about one source address.
#[derive(Clone, Debug)]
struct Row {
    address: u8,
    sender: Option<Sender>,
    claim: Option<Claim>,
    departure: Option<Departure>,
    /// Active and previously active faults.
    faults: [Option<FaultCount>; 2],
}

fn rows(monitor: &Monitor) -> Vec<Row> {
    (0..ADDRESSES)
        .filter_map(|address| {
            let count = |list: &Option<FaultSnapshot>| {
                list.as_ref().map(|list| FaultCount {
                    faults: list.dtcs().len(),
                    uncertain: list.uncertain,
                })
            };
            let ecu = monitor.diagnostics().ecu(address);
            let row = Row {
                address,
                sender: monitor.sender(address),
                claim: monitor.claim(address),
                departure: monitor.departure(address),
                faults: ecu.map_or([None, None], |ecu| {
                    [count(&ecu.active), count(&ecu.previously_active)]
                }),
            };
            // Claims and fault lists come from frames of the same address.
            row.sender.is_some().then_some(row)
        })
        .collect()
}

impl Row {
    fn contested(&self) -> bool {
        self.claim.is_some_and(|claim| claim.contested)
    }

    fn name_text(&self) -> String {
        match (self.claim, self.departure) {
            (Some(claim), _) if claim.contested => "Several ECUs".to_owned(),
            (Some(claim), _) => ecu_text(claim.name),
            (None, Some(_)) => "Unknown since the address change".to_owned(),
            (None, None) => "Unknown, no address claim seen".to_owned(),
        }
    }

    /// The most important thing to know about the address.
    fn status(&self) -> (StatusKind, String) {
        if self.sender.is_some_and(|sender| !sender.received) {
            return (StatusKind::Info, "Sent by CANexus".to_owned());
        }
        match (self.claim, self.departure) {
            (Some(claim), _) if claim.contested => {
                (StatusKind::Error, "Address conflict".to_owned())
            }
            (Some(claim), _) if claim.uncertain => {
                (StatusKind::Warning, "Claim may be outdated".to_owned())
            }
            (
                Some(Claim {
                    moved_from: Some(old),
                    ..
                }),
                _,
            ) => (StatusKind::Success, format!("Claimed, was 0x{old:02X}")),
            (Some(_), _) => (StatusKind::Success, "Claimed".to_owned()),
            (
                None,
                Some(Departure {
                    moved_to: Some(new),
                    ..
                }),
            ) => (StatusKind::Neutral, format!("Moved to 0x{new:02X}")),
            (None, Some(_)) => (StatusKind::Warning, "Gave up its address".to_owned()),
            (None, None) => (StatusKind::Neutral, "Sends without claim".to_owned()),
        }
    }

    fn matches(&self, search: &str) -> bool {
        let text = format!(
            "0x{:02X} {} {}",
            self.address,
            self.status().1,
            self.name_text()
        )
        .to_lowercase();
        search
            .to_lowercase()
            .split_whitespace()
            .all(|word| text.contains(word))
    }

    fn details(&self, ui: &mut egui::Ui, time: &dyn Fn(&EventTimestamp) -> String) {
        ui.strong(format!("ECU 0x{:02X}", self.address));
        if let Some(departure) = self.departure {
            let at = time(&departure.observation.timestamp);
            let to = departure.moved_to.map_or_else(
                || "found no free address".to_owned(),
                |address| format!("claimed 0x{address:02X}"),
            );
            ui.label(format!("{} {to} at {at} s", ecu_text(departure.name)));
        }
        let Some(claim) = self.claim else {
            ui.label("No address claim seen, so the ECU behind this address is not known.");
            return;
        };
        ui.label(format!(
            "Last address claim at {} s",
            time(&claim.observation.timestamp)
        ));
        if claim.contested {
            ds::status(
                ui,
                StatusKind::Error,
                "Another ECU also claimed this address. The NAME is the one of the last claim.",
            );
        }
        if claim.uncertain {
            ds::status(
                ui,
                StatusKind::Warning,
                "Messages were lost since; a later claim may be missing",
            );
        }
        name_fields(ui, claim.name);
    }
}

#[cfg(test)]
mod tests;
