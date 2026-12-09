//! egui rendering of the Diagnostics panel (DEV-039).
//!
//! All state and logic live in the toolkit-independent
//! [`crate::diagnostics`] module; this file only draws it.

use canexus_core::uds::{DidAccess, ResetType, SessionType};
use eframe::egui;

use crate::diagnostics::{
    hex, parse_hex_bytes, request_from_bytes, Diagnostics, DtcSub, FormState, HistoryEntry,
    Outcome, Service, DID_TEXT_LIMIT,
};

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
    mode: Mode,
    form: FormState,
    raw: String,
    selected: Option<u64>,
    error: Option<String>,
}

impl DiagnosticsPanel {
    /// Draws the panel. Sending a request is bounded virtual-time work.
    pub(crate) fn show(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("diagnostics-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.target(ui);
                ui.separator();
                self.editor(ui);
                ui.separator();
                self.history(ui);
                self.detail(ui);
            });
    }

    fn target(&mut self, ui: &mut egui::Ui) {
        ui.heading("Virtual ECU");
        let addressing = self.controller.addressing();
        ui.label(format!(
            "Virtual ECU over virtual ISO-TP: request 0x{:03X}, response 0x{:03X}, session {:?}",
            addressing.request_id,
            addressing.response_id,
            self.controller.ecu_session()
        ));
        let mut state = self.controller.allow_state_changing();
        if ui
            .checkbox(&mut state, "Allow state-changing requests")
            .on_hover_text("Sessions other than default, ECUReset, WriteDataByIdentifier, ClearDTC")
            .changed()
        {
            self.controller.set_allow_state_changing(state);
        }
        let mut raw = self.controller.allow_raw();
        if ui
            .checkbox(&mut raw, "Allow unmodelled raw services")
            .changed()
        {
            self.controller.set_allow_raw(raw);
        }
        egui::CollapsingHeader::new("Virtual ECU data")
            .id_salt("diag-ecu-data")
            .show(ui, |ui| {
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
                if ui.button("Reset virtual ECU").clicked() {
                    self.controller.reset_ecu();
                }
            });
    }

    fn editor(&mut self, ui: &mut egui::Ui) {
        ui.heading("Request");
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.mode, Mode::Form, "Service form");
            ui.selectable_value(&mut self.mode, Mode::Raw, "Raw hex");
        });
        // The preview is computed from the same request model that is sent.
        let preview = match self.mode {
            Mode::Form => {
                self.form_fields(ui);
                self.form.build()
            }
            Mode::Raw => {
                let label = ui.label("Request bytes (hex)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.raw)
                        .hint_text("e.g. 22 F1 90")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(label.id);
                parse_hex_bytes(&self.raw).and_then(|b| request_from_bytes(&b))
            }
        };
        let bytes = match &preview {
            Ok(request) => request
                .encode(canexus_core::uds::DEFAULT_MAX_PAYLOAD)
                .map_err(|e| format!("{e:?}")),
            Err(error) => Err(error.to_string()),
        };
        match &bytes {
            Ok(bytes) => {
                ui.monospace(format!("Request: {}", hex(bytes)));
            }
            Err(message) => {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("Invalid input: {message}"),
                );
            }
        }
        if ui
            .add_enabled(bytes.is_ok(), egui::Button::new("Send"))
            .clicked()
        {
            let result = match self.mode {
                Mode::Form => self.controller.submit_form(&self.form),
                Mode::Raw => self.controller.submit_raw(&self.raw),
            };
            match result {
                Ok(number) => {
                    self.selected = Some(number);
                    self.error = match self.controller.history().back().map(|e| &e.outcome) {
                        Some(Outcome::Blocked(message)) => Some(message.clone()),
                        _ => None,
                    };
                }
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    fn form_fields(&mut self, ui: &mut egui::Ui) {
        let service_label = ui.label("Service");
        egui::ComboBox::from_id_salt("diagnostics-service")
            .selected_text(self.form.service.label())
            .show_ui(ui, |ui| {
                for service in Service::ALL {
                    ui.selectable_value(&mut self.form.service, service, service.label());
                }
            })
            .response
            .labelled_by(service_label.id);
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
            }
            Service::WriteDid => {
                hex_field(ui, "DID (hex)", &mut self.form.did, Some(DID_TEXT_LIMIT));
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
            ui.checkbox(&mut self.form.suppress, "Suppress positive response");
        }
    }

    fn history(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("History ({})", self.controller.history().len()));
            if ui.button("Clear").clicked() {
                self.controller.clear_history();
                self.selected = None;
            }
        });
        if self.controller.history().is_empty() {
            ui.label("No requests yet. Select a service and send a virtual request.");
            return;
        }
        // Keep the selected response reachable even with a full history.
        egui::ScrollArea::vertical()
            .id_salt("diagnostics-history-scroll")
            .max_height(240.0)
            .show(ui, |ui| {
                for entry in self.controller.history().iter().rev() {
                    ui.push_id(entry.number, |ui| {
                        let selected = self.selected == Some(entry.number);
                        if ui
                            .selectable_label(
                                selected,
                                format!("#{} {}", entry.number, entry.service),
                            )
                            .clicked()
                        {
                            self.selected = Some(entry.number);
                        }
                        show_outcome(ui, &entry.outcome);
                        ui.monospace(hex(&entry.request_bytes));
                        ui.label(format!(
                            "{} ms | {} pending responses",
                            entry.elapsed.as_millis(),
                            entry.pending_count
                        ));
                        ui.separator();
                    });
                }
            });
    }

    fn detail(&self, ui: &mut egui::Ui) {
        let Some(entry) = self
            .selected
            .and_then(|n| self.controller.history().iter().find(|e| e.number == n))
        else {
            if self.selected.is_some() {
                ui.separator();
                ui.label("The selected entry is no longer in the history.");
            } else if !self.controller.history().is_empty() {
                ui.label("Select a history entry to inspect its response.");
            }
            return;
        };
        ui.separator();
        detail_view(ui, entry);
    }
}

fn hex_field(ui: &mut egui::Ui, name: &str, value: &mut String, limit: Option<usize>) {
    let label = ui.label(name);
    let mut edit = egui::TextEdit::singleline(value).desired_width(f32::INFINITY);
    if let Some(limit) = limit {
        edit = edit.char_limit(limit);
    }
    ui.add(edit).labelled_by(label.id);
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
    let color = match outcome {
        Outcome::Positive(_) | Outcome::Suppressed => {
            crate::design_system::success_color(ui.visuals())
        }
        Outcome::Blocked(_) => ui.visuals().warn_fg_color,
        Outcome::Negative { .. } | Outcome::Failed(_) => ui.visuals().error_fg_color,
    };
    ui.colored_label(color, outcome_text(outcome));
}

fn detail_view(ui: &mut egui::Ui, entry: &HistoryEntry) {
    ui.strong(format!(
        "#{} {} (SID 0x{:02X})",
        entry.number, entry.service, entry.sid
    ));
    ui.monospace(format!("Request:  {}", hex(&entry.request_bytes)));
    ui.monospace(format!("Response: {}", hex(&entry.response_bytes)));
    show_outcome(ui, &entry.outcome);
    ui.label(format!(
        "Elapsed {} ms, P2 limit used {} ms (P2 {} ms, P2* {} ms), {} x NRC 0x78",
        entry.elapsed.as_millis(),
        entry.p2_used().as_millis(),
        entry.p2.as_millis(),
        entry.p2_star.as_millis(),
        entry.pending_count
    ));
    ui.label(format!(
        "Transport frames: {} shown, {} omitted",
        entry.frames.len(),
        entry.frames_dropped
    ));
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_labels_explain_state_without_relying_on_color() {
        assert_eq!(outcome_text(&Outcome::Positive("done".into())), "OK: done");
        assert_eq!(
            outcome_text(&Outcome::Blocked("not authorized".into())),
            "Blocked: not authorized"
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
