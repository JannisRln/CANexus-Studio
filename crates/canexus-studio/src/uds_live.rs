//! Hardware-only UDS controls. The normal service gate owns every TX decision.
use crate::{
    capture::{Snapshot, TxLink},
    send_engine::{RowJob, Schedule, TxCommand},
};
use canexus_core::{can::CanId, event::ChannelId};
use canexus_plugin_uds::{Exchange, Probe, Route};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

// Send rows start at 1. Reserve zero for this session's diagnostic one-shot.
const PROBE_ROW: u64 = 0;

pub(crate) fn queue(tx: &TxLink, route: Route, probe: Probe) -> Result<(), String> {
    let target = tx.target();
    if !target.is_physical() || !tx.status().armed {
        return Err("Physical TX is not armed".into());
    }
    if let Some(reason) = target.channel_problem(route.channel.get()) {
        return Err(reason);
    }
    let frame = probe.plan(route).ok_or("Invalid UDS request")?;
    tx.send(TxCommand::Start {
        row: PROBE_ROW,
        job: RowJob::Frame {
            channel: route.channel,
            frame,
            schedule: Schedule::OneShot,
        },
    })
    .map_err(|e| format!("Queue refused request ({e:?})"))
}

#[derive(Clone, Default)]
struct State {
    hardware: bool,
    channel: u32,
    request: String,
    response: String,
    notice: String,
    code: String,
    description: String,
    hide_value: bool,
    hide_timing: bool,
}

fn parse_id(text: &str) -> Option<CanId> {
    let text = text.trim();
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if text.is_empty() || text.len() > 8 || !text.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let id = u32::from_str_radix(text, 16).ok()?;
    if text.len() > 3 {
        CanId::extended(id)
    } else {
        CanId::standard(id as u16)
    }
}

fn time(ns: Option<u64>) -> String {
    ns.map(|n| format!("{:.3} ms", n as f64 / 1e6))
        .unwrap_or_else(|| "Unavailable".into())
}

pub(crate) fn summary(x: &Exchange) -> String {
    let mut text = format!("ECU 0x{:X} · {}", x.route.response.raw(), x.result);
    if let Some(value) = &x.value {
        text.push_str(" · ");
        text.push_str(value);
    }
    text.push_str(&format!(
        " · {} · {} pending",
        time(x.elapsed_ns),
        x.pending
    ));
    text
}

pub(crate) fn inspect(ui: &mut egui::Ui, x: &Exchange) -> Option<u64> {
    let mut jump = None;
    ds::tree_branch(
        ui,
        ("uds-transaction", x.frames[0].sequence),
        "UDS transaction",
        |ui| {
            ui.strong(summary(x));
            ui.label(format!(
                "CAN {} · 0x{:X} → 0x{:X}",
                x.route.channel.get() + 1,
                x.route.request.raw(),
                x.route.response.raw()
            ));
            ui.label(x.request.to_string());
            ui.label(format!(
                "First reply {} · Total {}",
                time(x.first_response_ns),
                time(x.elapsed_ns)
            ));
            ui.label("ISO-TP frames · select a sequence to jump");
            ui.horizontal_wrapped(|ui| {
                for id in &x.frames {
                    if ds::button(ui, ButtonKind::Quiet, &format!("#{}", id.sequence), true)
                        .clicked()
                    {
                        jump = Some(id.sequence);
                    }
                }
            });
            if x.omitted > 0 {
                ui.label(format!("{} intermediate frames omitted", x.omitted));
            }
        },
    );
    jump
}

/// Returns true when the virtual editor should be hidden.
pub(crate) fn show(ui: &mut egui::Ui, snapshot: &Snapshot, tx: Option<&TxLink>) -> bool {
    let Some(tx) = tx.filter(|tx| tx.target().is_physical()) else {
        return false;
    };
    let key = ui.make_persistent_id(("uds-live", snapshot.epoch));
    let mut state = ui
        .data_mut(|d| d.get_temp::<State>(key))
        .unwrap_or_else(|| State {
            request: "7E0".into(),
            response: "7E8".into(),
            channel: tx.target().channels().first().copied().unwrap_or_default(),
            ..State::default()
        });
    ds::toolbar_group(ui, |ui| {
        if ds::toggle_button(ui, !state.hardware, "Virtual ECU", true).clicked() {
            state.hardware = false;
        }
        if ds::toggle_button(ui, state.hardware, "Hardware · UDS", true).clicked() {
            state.hardware = true;
        }
    });
    if state.hardware {
        egui::ScrollArea::vertical()
            .id_salt("uds-live-scroll")
            .show(ui, |ui| state.render(ui, snapshot, tx));
    }
    let hardware = state.hardware;
    ui.data_mut(|d| d.insert_temp(key, state));
    hardware
}

impl State {
    fn route(&self) -> Option<Route> {
        let route = Route {
            channel: ChannelId::new(self.channel),
            request: parse_id(&self.request)?,
            response: parse_id(&self.response)?,
        };
        (route.request != route.response).then_some(route)
    }
    fn render(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, tx: &TxLink) {
        let log = &snapshot.transfers.uds;
        ui.strong("Physical CAN · UDS");
        ds::toolbar_group(ui, |ui| {
            for ch in tx.target().channels() {
                if ds::toggle_button(ui, self.channel == ch, &format!("CAN {}", ch + 1), true)
                    .clicked()
                {
                    self.channel = ch;
                    self.notice.clear();
                }
            }
        });
        ui.label("Hex IDs · 1–3 digits for standard, 4–8 for extended");
        ds::toolbar_group(ui, |ui| {
            for (label, text) in [
                ("Request", &mut self.request),
                ("Response", &mut self.response),
            ] {
                let invalid = parse_id(text).is_none();
                if ds::text_field(
                    ui,
                    label,
                    egui::TextEdit::singleline(text).desired_width(90.0),
                    invalid,
                )
                .changed()
                {
                    self.notice.clear();
                }
            }
        });
        let route = self.route();
        let known = route.is_some_and(|r| {
            (0..8).any(|i| Route::conventional(r.channel, i) == Some(r)) || log.custom() == Some(r)
        });
        if !known
            && ds::button(ui, ButtonKind::Quiet, "Apply custom pair", route.is_some())
                .on_hover_text(
                    "Replace the custom pair for this capture. Standard 7E0–7EF pairs stay active.",
                )
                .clicked()
        {
            if let Some(r) = route {
                self.notice = if log.configure(r) {
                    "Custom pair selected for this capture"
                } else {
                    "Use distinct IDs outside 7DF–7EF"
                }
                .into();
            }
        }
        let status = tx.status();
        let ready = known
            && status.armed
            && !status.disposed
            && tx.target().channel_problem(self.channel).is_none();
        if !ready {
            ds::status(ui,StatusKind::Warning,"Monitoring only · sending requires a valid pair, a TX channel and armed measurement");
        }
        ui.label("Single request on the physical bus · no automatic repeats");
        if let Some(r) = route {
            for (probe, label) in [
                (Probe::CountDtcs, "Read DTC count"),
                (Probe::TesterPresent, "Tester present"),
            ] {
                if let Some(frame) = probe.plan(r) {
                    let caption = format!(
                        "{} · TX 0x{:X} · {}",
                        label,
                        r.request.raw(),
                        crate::diagnostics::hex(frame.data())
                    );
                    if ds::button(ui, ButtonKind::Quiet, &caption, ready).clicked() {
                        self.notice = match queue(tx, r, probe) {
                            Ok(()) => format!("{label} queued · check Trace for the ECU reply"),
                            Err(e) => e,
                        };
                    }
                }
            }
        }
        if !self.notice.is_empty() {
            ui.label(&self.notice);
        }
        if let Some(row) = status.rows.get(&PROBE_ROW) {
            if let Some(error) = &row.error {
                ds::status(ui, StatusKind::Error, error);
            } else {
                ui.label(format!(
                    "Adapter job {:?} · {} confirmed",
                    row.state, row.confirmed
                ));
            }
        }
        ui.separator();
        ds::tree_branch(ui, "uds-catalog", "Session DID and DTC catalog", |ui| {
            ui.label(
                "Use 4 hex digits for a text DID or 6 for a DTC. Changes apply to new replies.",
            );
            ds::text_field(
                ui,
                "Code",
                egui::TextEdit::singleline(&mut self.code).char_limit(6),
                false,
            );
            ds::text_field(
                ui,
                "Description",
                egui::TextEdit::singleline(&mut self.description).char_limit(64),
                false,
            );
            if ds::button(ui, ButtonKind::Quiet, "Add description", true).clicked() {
                self.notice = if log.describe(&self.code, &self.description) {
                    "Description queued for new replies"
                } else {
                    "Check hex code, description and catalog capacity"
                }
                .into();
            }
        });
        ui.strong("Recent UDS transactions · selected channel");
        let rows = log.recent(ChannelId::new(self.channel));
        if rows.is_empty() {
            ds::empty_state(ui, "Waiting for a matching request and final response.");
            return;
        }
        ds::toolbar_group(ui, |ui| {
            ds::checkbox(ui, &mut self.hide_value, "Hide value");
            ds::checkbox(ui, &mut self.hide_timing, "Hide timing");
        });
        egui::ScrollArea::horizontal().show(ui, |ui| {
            egui::Grid::new("uds-rows").striped(true).show(ui, |ui| {
                for title in ["ECU", "Service / DID", "Result / NRC"] {
                    ui.strong(title);
                }
                if !self.hide_value {
                    ui.strong("Value");
                }
                if !self.hide_timing {
                    ui.strong("First reply");
                    ui.strong("Total");
                }
                ui.strong("Pending");
                ui.end_row();
                for x in rows {
                    ui.monospace(format!("0x{:X}", x.route.response.raw()));
                    ui.label(x.request.to_string());
                    ui.label(x.result.to_string());
                    if !self.hide_value {
                        ui.label(x.value.as_deref().unwrap_or("—"));
                    }
                    if !self.hide_timing {
                        ui.label(time(x.first_response_ns));
                        ui.label(time(x.elapsed_ns));
                    }
                    ui.label(x.pending.to_string());
                    ui.end_row();
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_format_preserves_ide() {
        assert_eq!(parse_id("7E0"), CanId::standard(0x7e0));
        assert_eq!(parse_id("000007E0"), CanId::extended(0x7e0));
        for invalid in ["800", "-", "20000000", ""] {
            assert_eq!(parse_id(invalid), None);
        }
    }
}
