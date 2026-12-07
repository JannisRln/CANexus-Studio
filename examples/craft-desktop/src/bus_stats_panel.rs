//! egui rendering of the Bus Statistics panel (REQ-CAN-013).
//!
//! All numbers come from the toolkit-independent [`crate::bus_stats`] model,
//! computed on the capture thread; this file only draws the latest published
//! snapshot and never touches the capture queue.

use eframe::egui;

use crate::{
    bus_stats::{fps_text, load_text, state_text, BusStatsSnapshot},
    capture::Snapshot,
};

const HEADERS: [&str; 9] = [
    "Channel",
    "RX rate",
    "TX rate",
    "RX frames",
    "TX frames",
    "Error frames",
    "Bus load (est.)",
    "Bus state",
    "Driver overflows",
];

/// Placeholder of a value that does not exist for this source.
const NONE: &str = "\u{2014}";

/// Draws the panel. `capture` carries the session-level loss counters.
pub(crate) fn show(
    ui: &mut egui::Ui,
    stats: &BusStatsSnapshot,
    capture: &Snapshot,
    capture_active: bool,
) {
    ui.scope_builder(
        egui::UiBuilder::new()
            .id_salt("bus-statistics")
            .accessibility_label("Bus Statistics"),
        |ui| {
            if stats.channels.is_empty() {
                ui.label(if capture_active {
                    "Waiting for the first frame of each channel."
                } else {
                    "Start a capture to see per-channel rates, bus load and error counters."
                });
            } else {
                egui::ScrollArea::both()
                    .id_salt("bus-statistics-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| grid(ui, stats));
            }
            ui.separator();
            if stats.channels.iter().any(|c| c.controller.is_none()) {
                ui.label(
                    "\u{2014} means not available: virtual and imported sources have no bit \
                     rate or controller.",
                );
            }
            ui.label(
                "Bus load is an estimate from delivered frames at the configured bit rate \
                 (nominal bit stuffing); lost frames are not included.",
            );
            ui.label(format!(
                "Capture loss: upstream {} | rejected {} | evicted from history {}{}",
                capture.receiver_loss,
                capture.rejected,
                capture.evicted,
                if stats.unattributed_frames > 0 {
                    format!(" | uncounted channel frames {}", stats.unattributed_frames)
                } else {
                    String::new()
                }
            ));
            if !stats.live && !stats.channels.is_empty() {
                ui.label("Capture stopped: totals of the last session, rates are zero.");
            }
        },
    );
}

fn grid(ui: &mut egui::Ui, stats: &BusStatsSnapshot) {
    egui::Grid::new("bus-statistics-grid")
        .striped(true)
        .num_columns(HEADERS.len())
        .show(ui, |ui| {
            for header in HEADERS {
                ui.strong(header);
            }
            ui.end_row();
            for row in &stats.channels {
                let name = if row.label.is_empty() {
                    format!("CAN {}", row.channel + 1)
                } else {
                    format!("CAN {} ({})", row.channel + 1, row.label)
                };
                ui.label(name);
                ui.monospace(fps_text(row.rx_fps));
                ui.monospace(fps_text(row.tx_fps));
                ui.monospace(row.rx_total.to_string());
                ui.monospace(row.tx_total.to_string());
                ui.monospace(row.controller.map_or_else(
                    || NONE.to_owned(),
                    |controller| controller.error_frames.to_string(),
                ));
                ui.monospace(load_text(row.bus_load_percent));
                ui.label(state_text(row.controller.as_ref()));
                ui.monospace(row.controller.map_or_else(
                    || NONE.to_owned(),
                    |controller| controller.driver_overflow_reports.to_string(),
                ));
                ui.end_row();
            }
        });
}
