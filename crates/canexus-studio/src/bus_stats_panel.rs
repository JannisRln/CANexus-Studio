//! egui rendering of the Bus Statistics panel (REQ-CAN-013).
//!
//! All numbers come from the toolkit-independent [`crate::bus_stats`] model,
//! computed on the capture thread; this file only draws the latest published
//! snapshot and never touches the capture queue.

use canexus_hardware::BusState;
use canexus_studio::design_system::{
    self,
    components::{self, ChromeKind, StatusKind},
};
use eframe::egui;

use crate::{
    bus_stats::{fps_text, load_text, state_text, BusStatsSnapshot, ChannelStats},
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

/// Switch to the comparison table only when the dock has enough logical space.
const TABLE_WIDTH: f32 = 960.0;

/// Placeholder of a value that does not exist for this source.
const NONE: &str = "\u{2014}";

fn use_table(width: f32) -> bool {
    width >= TABLE_WIDTH
}

fn session_status(capture_active: bool, live: bool, has_channels: bool) -> &'static str {
    match (capture_active, live, has_channels) {
        (true, true, _) => "Live statistics",
        (true, false, _) => "Waiting for current statistics",
        (false, true, _) => "Waiting for final statistics",
        (false, false, true) => "Last session (capture stopped)",
        (false, false, false) => "No channel statistics",
    }
}

fn capture_loss_detected(upstream: u64, rejected: u64) -> bool {
    upstream != 0 || rejected != 0
}

fn load_fraction(load: Option<f64>) -> Option<f32> {
    load.filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| (value / 100.0).min(1.0) as f32)
}

/// Draws the panel. `capture` carries the session-level loss counters.
pub(crate) fn show(
    ui: &mut egui::Ui,
    stats: &BusStatsSnapshot,
    capture: &Snapshot,
    capture_active: bool,
) {
    design_system::native_scope(ui, |ui| show_contents(ui, stats, capture, capture_active));
}

fn show_contents(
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
            // One vertical viewport contains the status, rows and explanations.
            // A full-height table must not push loss information out of reach.
            egui::ScrollArea::vertical()
                .id_salt("bus-statistics-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
                        components::status(
                            ui,
                            if capture_active && stats.live {
                                StatusKind::Success
                            } else {
                                StatusKind::Neutral
                            },
                            session_status(capture_active, stats.live, !stats.channels.is_empty()),
                        );
                    });
                    health(ui, stats, capture);
                    ui.separator();
                    crate::project_ui::section_label(ui, "Channels");

                    if stats.channels.is_empty() {
                        components::empty_state(
                            ui,
                            if capture_active {
                                "Waiting for channel statistics."
                            } else {
                                "No measurement statistics."
                            },
                        );
                    } else if use_table(ui.available_width()) {
                        egui::ScrollArea::horizontal()
                            .id_salt("bus-statistics-table")
                            .auto_shrink([false, true])
                            .show(ui, |ui| grid(ui, stats));
                    } else {
                        for row in &stats.channels {
                            ui.push_id(row.channel, |ui| compact_channel(ui, row));
                            ui.separator();
                        }
                    }

                    if !stats.live && !stats.channels.is_empty() {
                        ui.label("Final totals are retained; rates are zero after Stop.");
                    }
                    ui.label("\u{2014} = unavailable");
                    let _ = statistics_details(ui);
                });
        },
    );
}

/// Explanatory material is optional; the health strip and all counters remain
/// outside this disclosure. Returns whether the detail body was rendered.
fn statistics_details(ui: &mut egui::Ui) -> bool {
    components::tree_branch(ui, "statistics-methodology", "Statistics details", |ui| {
        ui.label(
            "Virtual and imported sources have no controller; a load estimate requires known bit rates.",
        );
        ui.label(
            "Bus load is estimated from delivered frames at the configured bit rate \
             (nominal bit stuffing); lost frames are not included.",
        );
        ui.label("TX counts are echoes.");
    })
    .body_returned
    .is_some()
}

fn health(ui: &mut egui::Ui, stats: &BusStatsSnapshot, capture: &Snapshot) {
    crate::project_ui::section_label(ui, "Capture");
    ui.label(format!("Accepted events: {}", capture.accepted));
    if let Some(pressure) = capture.pressure {
        ui.label(format!(
            "Receiver queue peak {}/{} batches",
            pressure.queue_peak_batches, pressure.queue_capacity_batches
        ));
        ui.label(format!(
            "Shared batch backing peak {} (soft target {}, hard ceiling {})",
            byte_size(pressure.shared_batch_peak_bytes),
            byte_size(pressure.shared_batch_target_bytes),
            byte_size(pressure.shared_batch_limit_bytes),
        ));
    }
    let loss = format!(
        "Capture loss: upstream {} | rejected {}",
        capture.receiver_loss, capture.rejected
    );
    components::status(
        ui,
        if capture_loss_detected(capture.receiver_loss, capture.rejected) {
            StatusKind::Warning
        } else {
            StatusKind::Neutral
        },
        &loss,
    );
    ui.label(format!(
        "Evicted from history: {} (retention, not acquisition loss)",
        capture.evicted
    ));
    if stats.unattributed_frames > 0 {
        components::status(
            ui,
            StatusKind::Warning,
            &format!("Uncounted channel frames: {}", stats.unattributed_frames),
        );
    }
    if let Some(error) = &capture.error {
        components::status(ui, StatusKind::Error, error);
    }
}

/// Binary byte size with one decimal in the largest fitting unit (B to GiB).
pub(crate) fn byte_size(bytes: usize) -> String {
    const UNITS: [&str; 3] = ["KiB", "MiB", "GiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn channel_name(row: &ChannelStats) -> String {
    let number = u64::from(row.channel) + 1;
    if row.label.is_empty() {
        format!("CAN {number}")
    } else {
        format!("CAN {number} ({})", row.label)
    }
}

fn error_frames(row: &ChannelStats) -> String {
    row.controller.map_or_else(
        || NONE.to_owned(),
        |controller| controller.error_frames.to_string(),
    )
}

fn driver_overflows(row: &ChannelStats) -> String {
    row.controller.map_or_else(
        || NONE.to_owned(),
        |controller| controller.driver_overflow_reports.to_string(),
    )
}

fn bus_state(ui: &mut egui::Ui, row: &ChannelStats) {
    let text = state_text(row.controller.as_ref());
    components::status(
        ui,
        controller_status(row.controller.map(|controller| controller.state)),
        &text,
    );
}

fn controller_status(state: Option<BusState>) -> StatusKind {
    match state {
        Some(BusState::BusOff) => StatusKind::Error,
        Some(BusState::ErrorWarning | BusState::ErrorPassive) => StatusKind::Warning,
        _ => StatusKind::Neutral,
    }
}

fn metric(ui: &mut egui::Ui, label: &str, value: String) {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ui.monospace(value);
    });
}

fn compact_channel(ui: &mut egui::Ui, row: &ChannelStats) {
    ui.strong(channel_name(row));
    ui.horizontal_wrapped(|ui| {
        ui.label("Bus state:");
        bus_state(ui, row);
    });
    metric(ui, "RX rate:", fps_text(row.rx_fps));
    metric(ui, "TX rate:", fps_text(row.tx_fps));
    ui.label("Bus load (est.)");
    if let Some(fraction) = load_fraction(row.bus_load_percent) {
        ui.add(egui::ProgressBar::new(fraction).text(load_text(row.bus_load_percent)));
    } else {
        ui.monospace(NONE);
    }
    metric(ui, "RX frames:", row.rx_total.to_string());
    metric(ui, "TX frames:", row.tx_total.to_string());
    metric(ui, "Error frames:", error_frames(row));
    metric(ui, "Driver overflows:", driver_overflows(row));
}

fn grid(ui: &mut egui::Ui, stats: &BusStatsSnapshot) {
    components::table(ui, "bus-statistics-grid", true, |ui| {
        for header in HEADERS {
            components::table_header(ui, header);
        }
        ui.end_row();
        for row in &stats.channels {
            ui.label(channel_name(row));
            ui.monospace(fps_text(row.rx_fps));
            ui.monospace(fps_text(row.tx_fps));
            ui.monospace(row.rx_total.to_string());
            ui.monospace(row.tx_total.to_string());
            ui.monospace(error_frames(row));
            ui.monospace(load_text(row.bus_load_percent));
            bus_state(ui, row);
            ui.monospace(driver_overflows(row));
            ui.end_row();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_methodology_is_collapsed_on_first_render() {
        let context = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 900.0),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(input, |ui| {
            assert!(!statistics_details(ui));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn migrated_statistics_render_with_both_themes_and_densities() {
        use design_system::{configure_density, Density};

        let context = egui::Context::default();
        design_system::legacy_host::configure_theme(&context);
        let stats = BusStatsSnapshot {
            live: true,
            channels: vec![ChannelStats {
                channel: 0,
                label: "Virtual".into(),
                rx_fps: 100.0,
                tx_fps: 1.0,
                rx_total: 100,
                tx_total: 1,
                rates: None,
                bus_load_percent: None,
                controller: None,
            }],
            unattributed_frames: 2,
        };
        let capture = Snapshot {
            receiver_loss: 1,
            rejected: 2,
            evicted: 3,
            error: Some("Fixture error".into()),
            ..Default::default()
        };
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                configure_density(&context, density);
                for width in [320.0, 1280.0] {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 900.0),
                        )),
                        ..Default::default()
                    };
                    let mut output = context.run_ui(input, |ui| {
                        let parent_fill = ui.visuals().panel_fill;
                        show(ui, &stats, &capture, true);
                        assert_eq!(ui.visuals().panel_fill, parent_fill);
                    });
                    output.textures_delta.clear();
                }
            }
        }
        assert_eq!(stats.channels[0].rx_total, 100);
        assert_eq!(capture.receiver_loss, 1);
    }

    #[test]
    fn controller_health_is_not_inferred_from_missing_data() {
        assert_eq!(controller_status(None), StatusKind::Neutral);
        assert_eq!(
            controller_status(Some(BusState::Unknown)),
            StatusKind::Neutral
        );
        assert_eq!(
            controller_status(Some(BusState::ErrorActive)),
            StatusKind::Neutral
        );
        assert_eq!(
            controller_status(Some(BusState::ErrorWarning)),
            StatusKind::Warning
        );
        assert_eq!(
            controller_status(Some(BusState::ErrorPassive)),
            StatusKind::Warning
        );
        assert_eq!(controller_status(Some(BusState::BusOff)), StatusKind::Error);
    }

    #[test]
    fn byte_sizes_use_the_largest_fitting_binary_unit() {
        assert_eq!(byte_size(0), "0 B");
        assert_eq!(byte_size(1023), "1023 B");
        assert_eq!(byte_size(1024), "1.0 KiB");
        assert_eq!(byte_size(74_854), "73.1 KiB");
        assert_eq!(byte_size(7_058_288_435), "6.6 GiB");
        assert_eq!(byte_size(usize::MAX), "17179869184.0 GiB");
    }

    #[test]
    fn layout_switches_at_logical_width_boundary() {
        assert!(!use_table(296.0));
        assert!(!use_table(TABLE_WIDTH - 1.0));
        assert!(use_table(TABLE_WIDTH));
        assert!(use_table(1280.0));
    }

    #[test]
    fn session_status_distinguishes_start_stop_and_empty_states() {
        assert_eq!(session_status(true, true, true), "Live statistics");
        assert_eq!(
            session_status(true, false, true),
            "Waiting for current statistics"
        );
        assert_eq!(
            session_status(false, true, true),
            "Waiting for final statistics"
        );
        assert_eq!(
            session_status(false, false, true),
            "Last session (capture stopped)"
        );
        assert_eq!(session_status(false, false, false), "No channel statistics");
    }

    #[test]
    fn acquisition_loss_is_detected_without_combining_counters() {
        assert!(!capture_loss_detected(0, 0));
        assert!(capture_loss_detected(1, 0));
        assert!(capture_loss_detected(0, 1));
        assert!(capture_loss_detected(u64::MAX, u64::MAX));
    }

    #[test]
    fn load_indicator_distinguishes_unavailable_from_zero_and_bounds_fill() {
        assert_eq!(load_fraction(None), None);
        assert_eq!(load_fraction(Some(f64::NAN)), None);
        assert_eq!(load_fraction(Some(-1.0)), None);
        assert_eq!(load_fraction(Some(0.0)), Some(0.0));
        assert_eq!(load_fraction(Some(50.0)), Some(0.5));
        assert_eq!(load_fraction(Some(100.0)), Some(1.0));
        assert_eq!(load_fraction(Some(125.0)), Some(1.0));
        assert_eq!(load_text(Some(125.0)), "125.0 %");
    }
}
