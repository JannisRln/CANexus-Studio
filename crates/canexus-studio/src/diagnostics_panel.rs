//! egui rendering of the Diagnostics panel (DEV-039).
//!
//! All state and logic live in the toolkit-independent
//! [`crate::diagnostics`] module; this file only draws it.

mod odx;
mod parameters;
mod profiles;
mod sampling;
mod workspace;

use canexus_core::uds::{DidAccess, ResetType, SessionType};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, ChromeKind, StatusKind},
};
use eframe::egui;

use crate::capture::{Snapshot, TxLink};
use crate::diagnostics::{
    dtc_label, dtc_status_text, hex, parse_hex_bytes, request_from_bytes, session_label,
    Diagnostics, DtcSub, FormState, HistoryEntry, InputError, Outcome, Service, DID_TEXT_LIMIT,
};
use crate::uds_live::{self, Bus};

/// Input mode of the request editor.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Mode {
    #[default]
    Form,
    Raw,
}

/// Panel state: controller plus transient UI inputs.
#[derive(Default)]
pub(crate) struct DiagnosticsPanel {
    controller: Diagnostics,
    workspace: workspace::Workspace,
    parameters: parameters::Browser,
    profiles: profiles::Profiles,
    sampling: sampling::Sampling,
    mode: Mode,
    form: FormState,
    raw: String,
    selected: Option<u64>,
    issues_only: bool,
    history_query: String,
    reveal_detail: bool,
    focus_raw: bool,
    error: Option<String>,
    bus: Bus,
    /// The user prefers the demo ECU although a measurement runs.
    demo: bool,
}

/// The measurement whose bus the panel can use.
type Live<'a> = Option<(&'a Snapshot, &'a TxLink)>;

impl DiagnosticsPanel {
    /// Draws the panel. Requests go to the bus of a running measurement, or
    /// to the demo ECU, which is bounded virtual-time work.
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, tx: Option<&TxLink>) {
        if self.sampling.idle() {
            if let Some(number) = self.bus.sync(snapshot, tx, &mut self.controller) {
                self.selected = Some(number);
                self.parameters.complete(number, &self.controller);
            }
        }
        let live = tx.map(|tx| (snapshot, tx));
        design_system::native_scope(ui, |ui| self.show_contents(ui, live));
    }

    fn show_contents(&mut self, ui: &mut egui::Ui, measurement: Live<'_>) {
        self.parameters.poll(ui);
        self.profile_navigation(ui, measurement.is_none());
        if measurement.is_some() {
            uds_live::target_switch(ui, &mut self.demo);
        }
        let live = measurement.filter(|_| !self.demo);
        egui::ScrollArea::vertical()
            .id_salt("diagnostics-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                match live {
                    Some((snapshot, tx)) => self.bus.target(ui, snapshot, tx),
                    None => self.target(ui, measurement.is_some()),
                }
                self.navigation(ui);
                if self.workspace.faults {
                    self.fault_memory(ui);
                    return;
                }
                ui.separator();
                if ui.available_width() >= 800.0 {
                    ui.columns(2, |cols| {
                        self.editor(&mut cols[0], live);
                        self.detail(&mut cols[1]);
                    });
                } else {
                    self.editor(ui, live);
                    ui.separator();
                    self.detail(ui);
                }
                ui.separator();
                self.history(ui);
                if let Some((snapshot, _)) = live {
                    self.bus.observed(ui, snapshot);
                }
            });
    }

    fn target(&mut self, ui: &mut egui::Ui, measuring: bool) {
        let addressing = self.controller.addressing();
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            components::status(ui, StatusKind::Info, "Demo ECU · sends nothing to a bus");
            ui.monospace(format!(
                "TX 0x{:03X} · RX 0x{:03X}",
                addressing.request_id, addressing.response_id
            ));
            ui.label(format!(
                "Session: {}",
                session_label(self.controller.ecu_session())
            ));
        });
        if !measuring {
            components::note(ui, "Start a measurement to reach an ECU on the bus.");
        }
        ui.horizontal_wrapped(|ui| {
            let mut state = self.controller.allow_state_changing();
            if components::checkbox(ui, &mut state, "Allow state-changing requests")
                .on_hover_text(
                    "Sessions other than default, ECUReset, WriteDataByIdentifier, ClearDTC",
                )
                .changed()
            {
                self.controller.set_allow_state_changing(state);
            }
            let mut raw = self.controller.allow_raw();
            if components::checkbox(ui, &mut raw, "Allow unmodelled raw services").changed() {
                self.controller.set_allow_raw(raw);
            }
        });
        components::tree_branch(ui, "diag-ecu-data", "Demo ECU data", |ui| {
            for did in self.controller.dids() {
                let access = match did.access {
                    DidAccess::ReadOnly => "read-only",
                    DidAccess::Writable {
                        extended_only: true,
                    } => "writable (extended session)",
                    DidAccess::Writable { .. } => "writable",
                };
                ui.monospace(format!(
                    "DID 0x{:04X} [{access}] {}",
                    did.did,
                    hex(&did.data)
                ));
            }
            for dtc in self.controller.dtcs() {
                ui.monospace(format!("DTC {:06X} status 0x{:02X}", dtc.code, dtc.status));
            }
            if components::button(ui, ButtonKind::Destructive, "Reset demo ECU", true).clicked() {
                self.controller.reset_ecu();
            }
        });
    }

    fn editor(&mut self, ui: &mut egui::Ui, live: Live<'_>) {
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            ui.strong("Request");
            if components::toggle_button(ui, self.mode == Mode::Form, "Service form", true)
                .clicked()
            {
                self.mode = Mode::Form;
            }
            if components::toggle_button(ui, self.mode == Mode::Raw, "Raw hex", true).clicked() {
                self.mode = Mode::Raw;
            }
        });
        // The preview is computed from the same request model that is sent.
        let mut enter_pressed = false;
        let preview = match self.mode {
            Mode::Form => {
                self.form_fields(ui);
                self.form.build()
            }
            Mode::Raw => {
                let parsed = parse_hex_bytes(&self.raw).and_then(|b| request_from_bytes(&b));
                let invalid = !self.raw.trim().is_empty() && parsed.is_err();
                let response = components::text_field(
                    ui,
                    "Request bytes (hex)",
                    egui::TextEdit::singleline(&mut self.raw)
                        .hint_text("e.g. 22 F1 90")
                        .desired_width(f32::INFINITY),
                    invalid,
                )
                .on_hover_text("Press Enter to send");
                if std::mem::take(&mut self.focus_raw) {
                    response.request_focus();
                    response.scroll_to_me(Some(egui::Align::Center));
                }
                enter_pressed =
                    response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                self.request()
            }
        };
        // Same authorization check as the send path: warn before sending.
        let blocked = preview.as_ref().ok().and_then(|request| match live {
            Some(_) => self.bus.blocked_reason(request),
            None => self.controller.blocked_reason(request),
        });
        let bytes = match &preview {
            Ok(request) => request
                .encode(canexus_core::uds::DEFAULT_MAX_PAYLOAD)
                .map_err(|e| format!("{e:?}")),
            Err(error) => Err(error.to_string()),
        };
        match &bytes {
            Ok(bytes) => {
                ui.monospace(format!(
                    "TX preview · {} B  {}",
                    bytes.len(),
                    history_preview(bytes)
                ));
            }
            Err(message) => {
                components::status(
                    ui,
                    StatusKind::Warning,
                    &format!("Invalid input: {message}"),
                );
            }
        }
        if let Some(reason) = &blocked {
            components::status(
                ui,
                StatusKind::Warning,
                &format!("Not authorized: {reason}"),
            );
        }
        let ready = live.is_none_or(|(_, tx)| self.bus.problem(tx).is_none());
        let target = if live.is_some() {
            self.bus.label()
        } else {
            "the demo ECU".into()
        };
        let clicked = components::button(
            ui,
            ButtonKind::Primary,
            if blocked.is_some() {
                "Record blocked attempt"
            } else if live.is_some() {
                "Send to ECU"
            } else {
                "Send to demo ECU"
            },
            bytes.is_ok() && ready,
        )
        .on_hover_text(if blocked.is_some() {
            "Sending records a blocked attempt; nothing reaches the ECU".into()
        } else {
            format!("Send the request to {target}")
        })
        .clicked();
        if (clicked || enter_pressed) && bytes.is_ok() && ready {
            self.send(live);
        }
        if let Some(error) = &self.error {
            components::status(ui, StatusKind::Error, error);
        }
    }

    /// Sends the current editor request; the outcome, including a blocked
    /// attempt, is shown in the history and selected for inspection.
    fn send(&mut self, live: Live<'_>) {
        let parameter = self.parameters.binding(self.mode, &self.form);
        if let Some((snapshot, tx)) = live {
            let sent = self
                .request()
                .map_err(|error| error.to_string())
                .and_then(|request| self.bus.send(request, snapshot, tx, &mut self.controller));
            self.error = match sent {
                Ok(number) => {
                    if number.is_none() {
                        self.parameters.pending = if self.bus.is_broadcast() {
                            None
                        } else {
                            parameter
                        };
                    }
                    self.selected = number.or(self.selected);
                    None
                }
                Err(error) => Some(error),
            };
            return;
        }
        let result = self
            .request()
            .map(|request| self.controller.submit(request));
        match result {
            Ok(number) => {
                self.selected = Some(number);
                self.parameters.record(number, parameter, &self.controller);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn request(&self) -> Result<canexus_core::uds::Request, InputError> {
        match self.mode {
            Mode::Form => self.form.build(),
            Mode::Raw => parse_hex_bytes(&self.raw).and_then(|bytes| request_from_bytes(&bytes)),
        }
    }

    fn form_fields(&mut self, ui: &mut egui::Ui) {
        components::combo(
            ui,
            "diagnostics-service",
            "Service",
            self.form.service.label(),
            |ui| {
                for service in Service::ALL {
                    ui.selectable_value(&mut self.form.service, service, service.label());
                }
            },
        );
        self.service_browser(ui);
        if let Some(did) = self.parameters.show(ui, self.form.service, &self.form.did) {
            self.form.service = Service::ReadDid;
            self.form.did = format!("{did:04X}");
            self.error = None;
        }
        self.odx_fields(ui);
        match self.form.service {
            Service::SessionControl => {
                ui.horizontal_wrapped(|ui| {
                    for (session, label) in [
                        (SessionType::Default, "Default"),
                        (SessionType::Programming, "Programming"),
                        (SessionType::Extended, "Extended"),
                    ] {
                        ui.selectable_value(&mut self.form.session, session, label);
                    }
                });
            }
            Service::EcuReset => {
                ui.horizontal_wrapped(|ui| {
                    for (reset, label) in [
                        (ResetType::Hard, "Hard"),
                        (ResetType::KeyOffOn, "Key off/on"),
                        (ResetType::Soft, "Soft"),
                    ] {
                        ui.selectable_value(&mut self.form.reset, reset, label);
                    }
                });
            }
            Service::TesterPresent => {}
            Service::ReadDid => {
                hex_field(ui, "DID (hex)", &mut self.form.did, Some(DID_TEXT_LIMIT));
                components::toolbar_group(ui, |ui| {
                    for (did, label) in [
                        ("F190", "VIN · F190"),
                        ("F195", "Software · F195"),
                        ("0100", "Data · 0100"),
                    ] {
                        if components::toggle_button(
                            ui,
                            self.form.did.eq_ignore_ascii_case(did),
                            label,
                            true,
                        )
                        .clicked()
                        {
                            self.form.did = did.into();
                        }
                    }
                });
            }
            Service::WriteDid => {
                hex_field(ui, "Write DID (hex)", &mut self.form.write_did, Some(6));
                hex_field(ui, "Data (hex)", &mut self.form.data, None);
            }
            Service::ReadDtc => {
                ui.horizontal_wrapped(|ui| {
                    for (sub, label) in [
                        (DtcSub::Count, "0x01 count"),
                        (DtcSub::ByMask, "0x02 by mask"),
                        (DtcSub::Supported, "0x0A supported"),
                    ] {
                        ui.selectable_value(&mut self.form.dtc_sub, sub, label);
                    }
                });
                if self.form.dtc_sub != DtcSub::Supported {
                    hex_field(ui, "Mask (hex)", &mut self.form.mask, None);
                }
            }
            Service::ClearDtc => {
                hex_field(ui, "Group (hex, FFFFFF = all)", &mut self.form.group, None);
            }
        }
        if matches!(
            self.form.service,
            Service::SessionControl | Service::EcuReset | Service::TesterPresent
        ) {
            components::checkbox(ui, &mut self.form.suppress, "Suppress positive response");
        }
    }

    fn history(&mut self, ui: &mut egui::Ui) {
        let previous_issues = self.issues_only;
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            ui.strong(format!("History ({})", self.controller.history().len()));
            components::checkbox(ui, &mut self.issues_only, "Issues only")
                .on_hover_text("Show negative responses, blocked requests and failures");
            if components::button(
                ui,
                ButtonKind::Quiet,
                "Clear history",
                !self.controller.history().is_empty(),
            )
            .on_hover_text("Clear request history")
            .clicked()
            {
                self.controller.clear_history();
                self.parameters.results.clear();
                self.selected = None;
                self.issues_only = false;
                self.history_query.clear();
            }
        });
        if self.controller.history().is_empty() {
            components::empty_state(ui, "No requests yet. Send a request to start the history.");
            return;
        }
        let search = components::text_field(
            ui,
            "Search history",
            egui::TextEdit::singleline(&mut self.history_query)
                .hint_text("Service, target, result or hex bytes")
                .char_limit(128)
                .desired_width(f32::INFINITY),
            false,
        )
        .on_hover_text("Search complete requests and responses, e.g. F190 or 7F 22 31");
        let history = self.controller.history();
        let filter = HistoryFilter::new(&self.history_query, self.issues_only);
        let mut entries: Vec<_> = history
            .iter()
            .rev()
            .filter(|entry| filter.matches(entry))
            .collect();
        let mut reset = false;
        if self.issues_only || !self.history_query.is_empty() {
            components::toolbar_group(ui, |ui| {
                ui.label(format!("{} of {}", entries.len(), history.len()));
                reset = components::button(ui, ButtonKind::Quiet, "Reset filters", true).clicked();
            });
            if reset {
                self.history_query.clear();
                self.issues_only = false;
                entries = history.iter().rev().collect();
                ui.ctx().request_repaint();
            }
        }
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("diagnostics-history-scroll")
            .max_height(240.0);
        if reset || search.changed() || previous_issues != self.issues_only {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show(ui, |ui| {
            if entries.is_empty() {
                components::empty_state(ui, "No matches. Reset filters to see all requests.");
            }
            for entry in entries {
                ui.push_id(entry.number, |ui| {
                    let selected = self.selected == Some(entry.number);
                    components::toolbar_group(ui, |ui| {
                        if components::toggle_button(
                            ui,
                            selected,
                            &format!("#{} {}", entry.number, entry.service),
                            true,
                        )
                        .clicked()
                        {
                            self.selected = Some(entry.number);
                            self.reveal_detail = true;
                        }
                        components::status(
                            ui,
                            outcome_status(&entry.outcome),
                            &short_result(&entry.outcome),
                        );
                        ui.monospace(elapsed_text(entry));
                        ui.label(entry.link.as_deref().unwrap_or("Demo ECU"));
                    });
                    let direction = if matches!(entry.outcome, Outcome::Blocked(_)) {
                        "Blocked"
                    } else {
                        "TX"
                    };
                    ui.monospace(format!(
                        "{direction}  {}",
                        history_preview(&entry.request_bytes)
                    ));
                    if !entry.response_bytes.is_empty() {
                        ui.monospace(format!("RX  {}", history_preview(&entry.response_bytes)));
                    }
                    if entry.pending_count != 0 {
                        ui.label(format!("{} pending responses", entry.pending_count));
                    }
                    ui.separator();
                });
            }
        });
    }

    fn load_raw(&mut self, bytes: &[u8]) {
        self.raw = hex(bytes);
        self.focus_raw = true;
        self.mode = Mode::Raw;
        self.error = None;
    }

    fn detail(&mut self, ui: &mut egui::Ui) {
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            let heading = ui.strong(match self.selected {
                Some(number) => format!("Selected exchange #{number}"),
                None => "Selected exchange".into(),
            });
            if std::mem::take(&mut self.reveal_detail) {
                heading.scroll_to_me(Some(egui::Align::Min));
            }
        });
        let Some(entry) = self
            .selected
            .and_then(|n| self.controller.history().iter().find(|e| e.number == n))
        else {
            if self.selected.is_some() {
                ui.label("The selected entry is no longer in the history.");
            } else if !self.controller.history().is_empty() {
                ui.label("Select a history entry to inspect its response.");
            } else {
                components::empty_state(ui, "Read DID F190 to see the VIN and the ISO-TP frames.");
            }
            return;
        };
        let edit = ui
            .push_id(entry.number, |ui| {
                self.parameters.result(ui, entry.number);
                detail_view(ui, entry, !self.raw.is_empty())
            })
            .inner;
        if edit {
            let bytes = entry.request_bytes.clone();
            self.load_raw(&bytes);
            ui.ctx().request_repaint();
        }
    }
}

struct HistoryFilter {
    text: String,
    bytes: Vec<u8>,
    issues_only: bool,
}

impl HistoryFilter {
    fn new(query: &str, issues_only: bool) -> Self {
        let text = query.trim().to_ascii_lowercase();
        let bytes = parse_hex_bytes(&text).unwrap_or_default();
        Self {
            text,
            bytes,
            issues_only,
        }
    }

    fn matches(&self, entry: &HistoryEntry) -> bool {
        if self.issues_only && !is_issue(&entry.outcome) {
            return false;
        }
        let contains = |value: &str| value.to_ascii_lowercase().contains(&self.text);
        self.text.is_empty()
            || contains(entry.service)
            || contains(entry.link.as_deref().unwrap_or("Demo ECU"))
            || contains(&short_result(&entry.outcome))
            || vin(entry).is_some_and(contains)
            || (!self.bytes.is_empty()
                && [&entry.request_bytes, &entry.response_bytes]
                    .iter()
                    .any(|payload| {
                        payload
                            .windows(self.bytes.len())
                            .any(|window| window == self.bytes)
                    }))
    }
}

/// Keep the history rendering cost bounded; the selected detail retains full bytes.
fn history_preview(bytes: &[u8]) -> String {
    const PREVIEW_BYTES: usize = 32;
    let shown = bytes.len().min(PREVIEW_BYTES);
    let mut preview = hex(&bytes[..shown]);
    if shown < bytes.len() {
        use std::fmt::Write as _;
        let _ = write!(preview, " … (+{} bytes)", bytes.len() - shown);
    }
    preview
}

fn hex_field(ui: &mut egui::Ui, name: &str, value: &mut String, limit: Option<usize>) {
    let mut edit = egui::TextEdit::singleline(value).desired_width(f32::INFINITY);
    if let Some(limit) = limit {
        edit = edit.char_limit(limit);
    }
    components::text_field(ui, name, edit, false);
}

fn outcome_text(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Positive(text) => format!("OK: {text}"),
        Outcome::Suppressed => "OK (positive response suppressed)".into(),
        Outcome::Negative { code, name } => format!("NRC 0x{code:02X} {name}"),
        Outcome::Blocked(text) => format!("Blocked: {text}"),
        Outcome::Failed(text) => format!("Failed: {text}"),
    }
}

fn show_outcome(ui: &mut egui::Ui, outcome: &Outcome) {
    components::status(ui, outcome_status(outcome), &outcome_text(outcome));
}

fn outcome_status(outcome: &Outcome) -> StatusKind {
    match outcome {
        Outcome::Positive(_) | Outcome::Suppressed => StatusKind::Success,
        Outcome::Blocked(_) => StatusKind::Warning,
        Outcome::Negative { .. } | Outcome::Failed(_) => StatusKind::Error,
    }
}

fn is_issue(outcome: &Outcome) -> bool {
    !matches!(outcome, Outcome::Positive(_) | Outcome::Suppressed)
}

fn short_result(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Positive(_) => "Positive".into(),
        Outcome::Suppressed => "Suppressed".into(),
        Outcome::Negative { code, .. } => format!("NRC 0x{code:02X}"),
        Outcome::Blocked(_) => "Blocked".into(),
        Outcome::Failed(_) => "Failed".into(),
    }
}

/// Time until the response was complete. A request on the bus without one has
/// no such time.
fn elapsed_text(entry: &HistoryEntry) -> String {
    if entry.link.is_some() && entry.elapsed.is_zero() {
        "—".into()
    } else {
        format!("{} ms", entry.elapsed.as_millis())
    }
}

fn vin(entry: &HistoryEntry) -> Option<&str> {
    let bytes = entry.response_bytes.strip_prefix(&[0x62, 0xf1, 0x90])?;
    if entry.request_bytes != [0x22, 0xf1, 0x90]
        || !matches!(entry.outcome, Outcome::Positive(_))
        || bytes.len() != 17
        || !bytes.iter().all(u8::is_ascii_alphanumeric)
    {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

fn dtc_table(ui: &mut egui::Ui, entry: &HistoryEntry, mask: u8) {
    egui::ScrollArea::both()
        .id_salt("diag-dtcs")
        .max_height(220.0)
        .show(ui, |ui| {
            egui::Grid::new("diag-dtc-table")
                .striped(true)
                .show(ui, |ui| {
                    for title in ["DTC", "Code", "Status", "Meaning"] {
                        ui.strong(title);
                    }
                    ui.end_row();
                    for dtc in entry
                        .dtcs
                        .iter()
                        .filter(|dtc| mask == 0 || dtc.status & mask != 0)
                    {
                        ui.monospace(dtc_label(dtc.code));
                        ui.monospace(format!("{:06X}", dtc.code));
                        ui.monospace(format!("{:02X}", dtc.status));
                        ui.label(dtc_status_text(dtc.status));
                        ui.end_row();
                    }
                });
        });
}

fn detail_view(ui: &mut egui::Ui, entry: &HistoryEntry, has_draft: bool) -> bool {
    ui.strong(format!(
        "#{} {} (SID 0x{:02X})",
        entry.number, entry.service, entry.sid
    ));
    ui.label(entry.link.as_deref().unwrap_or("Demo ECU"));
    if let Some(value) = vin(entry) {
        components::status(ui, StatusKind::Success, &format!("VIN  {value}"));
    } else if entry.dtcs.is_empty() {
        show_outcome(ui, &entry.outcome);
    } else {
        let text = format!("OK: {} DTCs", entry.dtcs.len());
        components::status(ui, StatusKind::Success, &text);
    }
    if !entry.dtcs.is_empty() {
        dtc_table(ui, entry, 0);
    }
    let mut edit = false;
    components::toolbar_group(ui, |ui| {
        let label = if has_draft {
            "Replace raw draft"
        } else {
            "Edit as raw"
        };
        edit = components::button(
            ui,
            ButtonKind::Quiet,
            label,
            !entry.request_bytes.is_empty(),
        )
        .on_hover_text("Load the request in the raw editor without sending")
        .clicked();
        if components::button(
            ui,
            ButtonKind::Quiet,
            "Copy response",
            !entry.response_bytes.is_empty(),
        )
        .clicked()
        {
            ui.ctx().copy_text(hex(&entry.response_bytes));
        }
    });
    ui.monospace(format!("Request  {}", hex(&entry.request_bytes)));
    if !entry.response_bytes.is_empty() {
        ui.monospace(format!("Response  {}", hex(&entry.response_bytes)));
    }
    if matches!(entry.outcome, Outcome::Blocked(_)) || entry.frames.is_empty() {
        return edit;
    }
    components::tree_branch(
        ui,
        "transport",
        &format!(
            "Timing and ISO-TP · {} · {} frames",
            elapsed_text(entry),
            entry.frames.len() + entry.frames_dropped
        ),
        |ui| {
            if entry.link.is_some() {
                let first = entry.first_reply.map_or_else(
                    || "—".into(),
                    |time| format!("{:.1} ms", time.as_secs_f64() * 1000.0),
                );
                ui.label(format!(
                    "On the bus: first reply {first}, complete {}, {} x NRC 0x78",
                    elapsed_text(entry),
                    entry.pending_count
                ));
            } else {
                ui.label(format!(
                    "Elapsed {} ms, P2 limit used {} ms (P2 {} ms, P2* {} ms), {} x NRC 0x78",
                    entry.elapsed.as_millis(),
                    entry.p2_used().as_millis(),
                    entry.p2.as_millis(),
                    entry.p2_star.as_millis(),
                    entry.pending_count
                ));
            }
            components::status(
                ui,
                if entry.frames_dropped != 0 {
                    StatusKind::Warning
                } else {
                    StatusKind::Neutral
                },
                &format!(
                    "Transport frames: {} shown, {} omitted",
                    entry.frames.len(),
                    entry.frames_dropped
                ),
            );
            egui::ScrollArea::vertical()
                .id_salt("diag-frames")
                .max_height(220.0)
                .show(ui, |ui| {
                    for frame in &entry.frames {
                        let dir = match frame.direction {
                            crate::diagnostics::Direction::Tx => "Tx",
                            crate::diagnostics::Direction::Rx => "Rx",
                        };
                        ui.monospace(format!(
                            "{:>6.1} ms {dir} {:03X}  {}",
                            frame.at.as_secs_f64() * 1000.0,
                            frame.id,
                            hex(&frame.data)
                        ));
                    }
                });
        },
    );
    edit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_combines_text_and_complete_payloads_with_issue_filter() {
        let mut panel = DiagnosticsPanel::default();
        panel.send(None);
        let entry = panel.controller.history().back().unwrap();
        for query in [
            " ", "demo ecu", "F190", "0xf1 90", "Wcnx", "30 30 31", "positive",
        ] {
            assert!(HistoryFilter::new(query, false).matches(entry), "{query}");
        }
        for query in [",", "90 62", "F19", "7F 22"] {
            assert!(!HistoryFilter::new(query, false).matches(entry), "{query}");
        }
        assert!(!HistoryFilter::new("F190", true).matches(entry));
        let mut long = entry.clone();
        long.response_bytes.resize(64, 0);
        long.response_bytes.extend([0xab, 0xcd]);
        assert!(HistoryFilter::new("AB CD", false).matches(&long));
        panel.load_raw(&[0x22, 0xff, 0xff]);
        panel.send(None);
        let negative = panel.controller.history().back().unwrap();
        assert!(HistoryFilter::new("7f2231", true).matches(negative));
        assert!(HistoryFilter::new("nrc 0x31", true).matches(negative));
        assert!(!HistoryFilter::new("F190", true).matches(negative));
    }

    #[test]
    fn inspect_vin_and_edit_without_transmitting_or_granting_permissions() {
        let mut panel = DiagnosticsPanel::default();
        panel.send(None);
        let entry = panel.controller.history().back().unwrap();
        assert_eq!(vin(entry), Some("WCNX0DEMO00000001"));
        assert!(!is_issue(&entry.outcome));
        let bytes = entry.request_bytes.clone();
        let selected = panel.selected;
        panel.load_raw(&bytes);
        assert_eq!(panel.mode, Mode::Raw);
        assert_eq!(panel.raw, "22 F1 90");
        assert_eq!(panel.selected, selected);
        assert_eq!(panel.controller.history().len(), 1);
        assert!(!panel.controller.allow_state_changing());
        assert!(!panel.controller.allow_raw());
        panel.raw = "22 FF FF".into();
        panel.send(None);
        let negative = panel.controller.history().back().unwrap();
        assert!(is_issue(&negative.outcome));
        assert_eq!(short_result(&negative.outcome), "NRC 0x31");
        assert_eq!(vin(negative), None);
    }

    #[test]
    fn an_unanswered_bus_request_shows_no_response_time() {
        use canexus_core::{event::ChannelId, uds::Request};
        let mut panel = DiagnosticsPanel::default();
        panel.send(None);
        let route = canexus_plugin_uds::Route::conventional(ChannelId::new(1), 0).unwrap();
        panel.controller.record_unsent(
            &Request::ReadDataByIdentifier { dids: vec![0xf190] },
            route,
            Outcome::Failed("timeout".into()),
        );
        let history = panel.controller.history();
        assert!(elapsed_text(&history[0]).ends_with(" ms"));
        assert_eq!(elapsed_text(&history[1]), "—");
        assert_eq!(history[1].link.as_deref(), Some("CAN 2 · 7E0 → 7E8"));
    }

    #[test]
    fn issue_filter_keeps_blocked_failed_and_negative_results() {
        assert!(is_issue(&Outcome::Blocked("local".into())));
        assert!(is_issue(&Outcome::Failed("timeout".into())));
        assert!(is_issue(&Outcome::Negative {
            code: 0x22,
            name: "Conditions not correct".into()
        }));
        assert!(!is_issue(&Outcome::Suppressed));
    }

    #[test]
    fn passive_rendering_preserves_request_and_authorization_state() {
        use design_system::Density;

        let ctx = egui::Context::default();
        design_system::legacy_host::configure_theme(&ctx);
        let mut panel = DiagnosticsPanel::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                design_system::configure_density(&ctx, density);
                for mode in [Mode::Form, Mode::Raw] {
                    panel.mode = mode;
                    for width in [320.0, 1280.0] {
                        let input = egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width, 900.0),
                            )),
                            ..Default::default()
                        };
                        let mut output = ctx.run_ui(input, |ui| {
                            let parent_fill = ui.visuals().panel_fill;
                            panel.show(ui, &Snapshot::default(), None);
                            assert_eq!(ui.visuals().panel_fill, parent_fill);
                        });
                        output.textures_delta.clear();
                        assert!(panel.controller.history().is_empty());
                        assert!(!panel.controller.allow_state_changing());
                        assert!(!panel.controller.allow_raw());
                    }
                }
            }
        }
        // A blocked request warns before sending and is recorded only once sent.
        panel.mode = Mode::Raw;
        panel.raw = "85 01".into();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            panel.show(ui, &Snapshot::default(), None)
        });
        output.textures_delta.clear();
        assert!(panel.controller.history().is_empty());
        panel.send(None);
        assert!(matches!(
            panel.controller.history().back().map(|e| &e.outcome),
            Some(Outcome::Blocked(_))
        ));
        assert_eq!(panel.error, None, "blocked attempts live in the history");
        panel.controller.clear_history();
        panel.mode = Mode::Form;
        let number = panel.controller.submit_form(&panel.form).unwrap();
        panel.selected = Some(number);
        panel.history_query = "F190".into();
        panel.issues_only = true;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            panel.show(ui, &Snapshot::default(), None)
        });
        output.textures_delta.clear();
        assert_eq!(panel.controller.history().len(), 1);
        assert_eq!(panel.selected, Some(number));
        assert!(!panel.controller.allow_state_changing());
        assert!(!panel.controller.allow_raw());
    }

    #[test]
    fn history_preview_preserves_short_payloads_and_discloses_truncation() {
        assert_eq!(history_preview(&[]), "");
        assert_eq!(
            history_preview(&[0x22, 0xF1, 0x90]),
            hex(&[0x22, 0xF1, 0x90])
        );
        let payload = vec![0xA5; 64];
        assert_eq!(
            history_preview(&payload),
            format!("{} … (+32 bytes)", hex(&payload[..32]))
        );
    }

    #[test]
    fn outcomes_use_shared_semantic_roles() {
        assert_eq!(
            outcome_status(&Outcome::Positive("done".into())),
            StatusKind::Success
        );
        assert_eq!(outcome_status(&Outcome::Suppressed), StatusKind::Success);
        assert_eq!(
            outcome_status(&Outcome::Blocked("denied".into())),
            StatusKind::Warning
        );
        assert_eq!(
            outcome_status(&Outcome::Failed("timeout".into())),
            StatusKind::Error
        );
    }

    #[test]
    fn outcome_labels_explain_state_without_relying_on_color() {
        assert_eq!(outcome_text(&Outcome::Positive("done".into())), "OK: done");
        assert_eq!(
            outcome_text(&Outcome::Blocked("not authorized".into())),
            "Blocked: not authorized"
        );
        // The controller message carries no prefix of its own (no "Blocked: Blocked:").
        let mut diag = Diagnostics::default();
        diag.submit_raw("85 01").unwrap();
        let text = outcome_text(&diag.history()[0].outcome);
        assert!(
            text.starts_with("Blocked: Unmodelled raw service 0x85"),
            "{text}"
        );
        assert_eq!(
            outcome_text(&Outcome::Failed("timeout".into())),
            "Failed: timeout"
        );
        assert_eq!(
            outcome_text(&Outcome::Suppressed),
            "OK (positive response suppressed)"
        );
    }
}
