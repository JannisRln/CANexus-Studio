//! System Diagnostics window: losses, queues and history of the application.
//!
//! Read-only. Every number comes from snapshots that are already published;
//! nothing here samples a queue or touches the capture.

use std::time::Instant;

use canexus_studio::design_system::{
    self,
    components::{self as ds, ChromeKind, StatusKind},
};
use eframe::egui;

use crate::{
    bus_stats::{BusStatsSnapshot, ControllerStats},
    bus_stats_panel::{byte_size, channel_table},
    capture::Snapshot,
    hardware_source::HardwareStatus,
    loss_details_text,
    project_ui::section_label,
    recording_controller::{RecordingPhaseView, RecordingView},
    recording_ui, spill_ui,
};

/// Published state the window shows.
pub(crate) struct View<'a> {
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) channels: &'a BusStatsSnapshot,
    pub(crate) hardware: &'a [HardwareStatus],
    pub(crate) recording: &'a RecordingView,
    /// The Trace shows a recording; channels and recorder still describe the
    /// live measurement.
    pub(crate) offline: bool,
    pub(crate) managed_ram: String,
}

/// One bounded queue. Being full is not a loss; `lost` counts losses.
#[derive(Debug, PartialEq)]
struct Queue {
    name: String,
    unit: &'static str,
    now: usize,
    /// `None` if the owner does not record it.
    peak: Option<usize>,
    /// 0 before the owner has reported its size.
    capacity: usize,
    lost: u64,
    last_overflow: Option<Instant>,
}

impl Queue {
    /// Severity of the present fill level.
    fn kind(&self) -> StatusKind {
        if self.capacity == 0 {
            StatusKind::Neutral
        } else if self.now >= self.capacity {
            StatusKind::Error
        } else if self.now * 5 >= self.capacity * 4 {
            StatusKind::Warning
        } else {
            StatusKind::Success
        }
    }
}

fn can(channel: u32) -> String {
    format!("CAN {}", u64::from(channel) + 1)
}

/// The controller's own error counters, which the channel table leaves out.
fn controller_errors(channel: u32, controller: &ControllerStats) -> String {
    let name = can(channel);
    if controller.chip_state_reports == 0 {
        format!("{name}: TEC and REC not reported")
    } else {
        format!(
            "{name}: TEC {}, REC {}",
            controller.tx_errors, controller.rx_errors
        )
    }
}

fn recording_live(recording: &RecordingView) -> bool {
    recording.phase == RecordingPhaseView::Recording && recording.counters_known
}

fn queues(view: &View<'_>) -> Vec<Queue> {
    let mut queues = Vec::new();
    if let Some(pressure) = view.snapshot.pressure {
        queues.push(Queue {
            name: "Trace receiver".into(),
            unit: "batches",
            now: pressure.queue_pending_batches,
            peak: Some(pressure.queue_peak_batches),
            capacity: pressure.queue_capacity_batches,
            lost: pressure.queue_overflow_events,
            last_overflow: None,
        });
    }
    for channel in view.hardware {
        let name = can(channel.desktop_channel);
        let events = channel.bus_event_queue;
        queues.push(Queue {
            name: format!("{name} bus events"),
            unit: "events",
            now: events.pending,
            peak: Some(events.peak),
            capacity: events.capacity,
            lost: events.dropped,
            last_overflow: events.last_overflow,
        });
        if let Some(relay) = channel.relay_queue {
            queues.push(Queue {
                name: format!("{name} capture relay"),
                unit: "batches",
                now: relay.pending_batches,
                peak: Some(relay.peak_batches),
                capacity: relay.capacity_batches,
                lost: relay.overflow_events,
                last_overflow: None,
            });
        }
    }
    if recording_live(view.recording) {
        let counters = view.recording.counters;
        queues.push(Queue {
            name: "Recorder".into(),
            unit: "batches",
            now: counters.queue.queued_batches,
            peak: None,
            capacity: counters.queue.capacity_batches,
            lost: counters.lost,
            last_overflow: None,
        });
    }
    queues
}

/// Counters that must stay zero, with what a non-zero value means.
fn losses(view: &View<'_>) -> Vec<(&'static str, u64, &'static str)> {
    let mut losses = vec![
        (
            "Lost before the application",
            view.snapshot.receiver_loss,
            "Frames the capture receiver could not take over in time.",
        ),
        (
            "Rejected for lack of memory",
            view.snapshot.rejected,
            "Frames refused because the managed memory was used up.",
        ),
        (
            "Bus events lost",
            view.snapshot.bus_events.upstream_dropped,
            "Error frames and controller state changes, not data frames.",
        ),
    ];
    if view.recording.counters_known {
        losses.push((
            "Missing in the recording",
            view.recording.counters.lost,
            "Frames lost before or at the recorder. The Trace can still show them.",
        ));
    }
    if let Some(spill) = &view.snapshot.spill {
        let stats = spill.stats();
        losses.push((
            "Missing in the disk history",
            stats.dropped_events + stats.failed_events,
            "Older Trace events that could not be written to disk.",
        ));
    }
    if !view.hardware.is_empty() {
        losses.push((
            "Driver overflow reports",
            view.hardware
                .iter()
                .map(|channel| channel.health.driver_overflow_reports)
                .sum(),
            "Reports of the driver, not a number of lost frames.",
        ));
    }
    losses
}

pub(crate) fn show(ui: &mut egui::Ui, view: &View<'_>) {
    design_system::native_scope(ui, |ui| {
        let losses = losses(view);
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| summary(ui, &losses));
        if view.offline {
            ds::status(
                ui,
                StatusKind::Info,
                "A recording is open. Channels and recorder describe the live measurement, not this file.",
            );
        }
        if let Some(error) = &view.snapshot.error {
            ds::status(ui, StatusKind::Error, error);
        }

        section_label(ui, "Losses");
        table(ui, "diagnostics-losses", |ui| {
            for (name, count, meaning) in &losses {
                ui.label(*name);
                counter(ui, *count);
                ui.weak(*meaning);
                ui.end_row();
            }
        });
        for (title, loss) in [
            ("Last rejected frames", view.snapshot.last_rejection),
            ("Last lost frames", view.snapshot.last_receiver_loss),
        ] {
            if let Some(loss) = loss {
                ds::tree_branch(ui, title, title, |ui| {
                    ui.label(loss_details_text(loss));
                    ui.weak("The times are those of the lost frames, not of the loss.");
                });
            }
        }
        ui.separator();

        section_label(ui, "Queues");
        queue_table(ui, &queues(view));
        ui.separator();

        section_label(ui, "Channels");
        if view.channels.channels.is_empty() {
            ds::empty_state(ui, "No channel statistics.");
        } else {
            channel_table(ui, view.channels);
            for channel in &view.channels.channels {
                if let Some(controller) = channel.controller {
                    ui.label(controller_errors(channel.channel, &controller));
                }
            }
        }
        ui.separator();

        section_label(ui, "Trace history");
        history(ui, view);
        ui.separator();

        section_label(ui, "Recorder");
        ui.label(recording_ui::recording_status_text(view.recording));
        if let Some(error) = &view.recording.error {
            ds::status(ui, StatusKind::Error, error);
        }
        ds::tree_branch(ui, "diagnostics-notes", "What is not measured", |ui| {
            ui.label("Fill level of the driver's receive FIFO.");
            ui.label("Peak and size of the disk history queue.");
            ui.label("Queues of decoders and protocol plugins.");
        });
    });
}

/// The answer most people open this window for.
fn summary(ui: &mut egui::Ui, losses: &[(&str, u64, &str)]) {
    let affected = losses.iter().filter(|(_, count, _)| *count > 0).count();
    if affected == 0 {
        ds::status(ui, StatusKind::Success, "No losses reported");
    } else {
        ds::status(
            ui,
            StatusKind::Warning,
            &format!("Losses in {affected} of {} counters", losses.len()),
        );
    }
}

/// The shared table with room between its narrow number columns.
fn table(ui: &mut egui::Ui, id: &str, rows: impl FnOnce(&mut egui::Ui)) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        ds::table(ui, id, true, rows);
    });
}

fn counter(ui: &mut egui::Ui, count: u64) {
    if count == 0 {
        ui.monospace("0");
    } else {
        ds::status(ui, StatusKind::Warning, &count.to_string());
    }
}

fn queue_table(ui: &mut egui::Ui, queues: &[Queue]) {
    if queues.is_empty() {
        ds::empty_state(ui, "No queues in use. Start a measurement to see them.");
        return;
    }
    table(ui, "diagnostics-queues", |ui| {
        for header in ["Queue", "Fill level", "Now", "Peak", "Size", "Lost"] {
            ds::table_header(ui, header);
        }
        ui.end_row();
        for queue in queues {
            ui.label(&queue.name);
            fill_level(ui, queue);
            ui.monospace(queue.now.to_string());
            ui.monospace(
                queue
                    .peak
                    .map_or_else(|| "\u{2014}".to_owned(), |peak| peak.to_string()),
            );
            ui.monospace(if queue.capacity == 0 {
                "\u{2014}".to_owned()
            } else {
                format!("{} {}", queue.capacity, queue.unit)
            });
            ui.horizontal(|ui| {
                counter(ui, queue.lost);
                if let Some(last) = queue.last_overflow {
                    ui.weak(format!("{:.0} s ago", last.elapsed().as_secs_f64()));
                }
            });
            ui.end_row();
        }
    });
}

/// Bar of the present fill level with a mark at the peak. The numbers beside
/// it carry the same information as text.
fn fill_level(ui: &mut egui::Ui, queue: &Queue) {
    let theme = design_system::theme_for(ui.visuals());
    let height = 8.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(120.0, height), egui::Sense::hover());
    let share = |value: usize| (value as f32 / queue.capacity.max(1) as f32).min(1.0);
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 2.0, theme.surface_container_highest);
    let mut fill = rect;
    fill.set_width(rect.width() * share(queue.now));
    painter.rect_filled(fill, 2.0, queue.kind().foreground(ui.visuals()));
    if let Some(peak) = queue.peak.filter(|peak| *peak > 0) {
        let x = (rect.left() + rect.width() * share(peak)).clamp(rect.left() + 1.0, rect.right());
        painter.vline(
            x - 1.0,
            rect.y_range(),
            egui::Stroke::new(2.0, theme.on_surface_variant),
        );
    }
    response.on_hover_text("Now, with a mark at the peak");
}

fn history(ui: &mut egui::Ui, view: &View<'_>) {
    let snapshot = view.snapshot;
    table(ui, "diagnostics-history", |ui| {
        for header in ["", "Kept", "Removed"] {
            ds::table_header(ui, header);
        }
        ui.end_row();
        ui.label("Frames");
        ui.monospace(snapshot.retained.to_string());
        ui.monospace(snapshot.evicted.to_string());
        ui.end_row();
        ui.label("Bus events");
        ui.monospace(snapshot.bus_events.events.len().to_string());
        ui.monospace(snapshot.bus_events.evicted.to_string());
        ui.end_row();
    });
    ui.weak("Removed entries were captured and made room for newer ones. They are not losses.");
    ui.label(format!("Accepted frames: {}", snapshot.accepted));
    ui.label(&view.managed_ram);
    if let Some(pressure) = snapshot.pressure {
        ui.label(format!(
            "Batch memory: peak {}, soft target {}, hard ceiling {}",
            byte_size(pressure.shared_batch_peak_bytes),
            byte_size(pressure.shared_batch_target_bytes),
            byte_size(pressure.shared_batch_limit_bytes),
        ));
    }
    if let Some(spill) = &snapshot.spill {
        let stats = spill.stats();
        ui.label(spill_ui::health_text(&stats));
        ui.label(format!(
            "Batches waiting for the disk: {}",
            stats.queued_batches
        ));
    }
    if snapshot.replay_page_probe.is_some() {
        ui.weak("Older recorded bus events stay on disk.");
    }
    ui.label(format!("Trace source generation: {}", snapshot.epoch));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capture::CapturePressure, hardware_source::RelayQueuePressure};
    use canexus_hardware::{
        worker::{BusEventQueuePressure, Health},
        OpenMode,
    };

    fn recording() -> RecordingView {
        RecordingView {
            phase: RecordingPhaseView::Idle,
            counters: Default::default(),
            counters_known: false,
            active_time: None,
            encoded_bytes_per_second: None,
            directory: None,
            error: None,
        }
    }

    fn hardware() -> HardwareStatus {
        HardwareStatus {
            health: Health {
                driver_overflow_reports: 2,
                ..Health::default()
            },
            bus_event_queue: BusEventQueuePressure {
                pending: 1,
                capacity: 64,
                peak: 60,
                dropped: 0,
                last_overflow: None,
            },
            relay_queue: Some(RelayQueuePressure {
                pending_batches: 8,
                capacity_batches: 8,
                peak_batches: 8,
                overflow_events: 5,
            }),
            mode: OpenMode::ListenOnly,
            label: "Fixture".into(),
            desktop_channel: 1,
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            accepted: 40,
            retained: 30,
            evicted: 10,
            pressure: Some(CapturePressure {
                queue_pending_batches: 104,
                queue_pending_events: 900,
                queue_overflow_events: 0,
                queue_peak_batches: 110,
                queue_capacity_batches: 128,
                shared_batch_target_bytes: 1 << 20,
                shared_batch_limit_bytes: 2 << 20,
                shared_batch_peak_bytes: 1 << 10,
            }),
            ..Snapshot::default()
        }
    }

    fn painted(view: &View<'_>) -> Vec<String> {
        fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        let context = egui::Context::default();
        design_system::legacy_host::configure_theme(&context);
        let mut all = Vec::new();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(660.0, 1200.0),
                )),
                ..Default::default()
            };
            let mut output = context.run_ui(input, |ui| show(ui, view));
            output.textures_delta.clear();
            all.clear();
            for clipped in &output.shapes {
                collect(&clipped.shape, &mut all);
            }
        }
        all
    }

    #[test]
    fn queue_fill_levels_warn_before_the_queue_is_full() {
        let queue = |now, capacity| Queue {
            name: String::new(),
            unit: "batches",
            now,
            peak: None,
            capacity,
            lost: 0,
            last_overflow: None,
        };
        assert_eq!(queue(0, 128).kind(), StatusKind::Success);
        assert_eq!(queue(102, 128).kind(), StatusKind::Success);
        assert_eq!(queue(103, 128).kind(), StatusKind::Warning);
        assert_eq!(queue(128, 128).kind(), StatusKind::Error);
        assert_eq!(queue(0, 0).kind(), StatusKind::Neutral);
    }

    #[test]
    fn controller_errors_tell_unknown_from_zero() {
        let mut controller = ControllerStats {
            state: canexus_hardware::BusState::ErrorActive,
            tx_errors: 0,
            rx_errors: 3,
            error_frames: 0,
            chip_state_reports: 0,
            driver_overflow_reports: 0,
        };
        assert_eq!(
            controller_errors(1, &controller),
            "CAN 2: TEC and REC not reported"
        );
        controller.chip_state_reports = 1;
        assert_eq!(controller_errors(1, &controller), "CAN 2: TEC 0, REC 3");
    }

    #[test]
    fn every_reporting_queue_has_its_own_row_and_channel_name() {
        let (snapshot, hardware, mut recording) = (snapshot(), [hardware()], recording());
        let names = |recording: &RecordingView| {
            queues(&View {
                snapshot: &snapshot,
                channels: &BusStatsSnapshot::default(),
                hardware: &hardware,
                recording,
                offline: false,
                managed_ram: String::new(),
            })
            .into_iter()
            .map(|queue| (queue.name, queue.now, queue.lost))
            .collect::<Vec<_>>()
        };
        let live = vec![
            ("Trace receiver".to_owned(), 104, 0),
            ("CAN 2 bus events".to_owned(), 1, 0),
            ("CAN 2 capture relay".to_owned(), 8, 5),
        ];
        assert_eq!(names(&recording), live);
        recording.phase = RecordingPhaseView::Recording;
        assert_eq!(names(&recording), live, "no sample, no row");
        recording.counters_known = true;
        assert_eq!(names(&recording).last().unwrap().0, "Recorder");
    }

    #[test]
    fn window_answers_the_loss_question_first() {
        let recording = recording();
        let quiet = snapshot();
        let mut view = View {
            snapshot: &quiet,
            channels: &BusStatsSnapshot::default(),
            hardware: &[],
            recording: &recording,
            offline: false,
            managed_ram: "Managed RAM 1.0/2.0 MiB".into(),
        };
        let texts = painted(&view);
        assert_eq!(texts[0], "No losses reported");
        assert!(texts.iter().any(|text| text == "128 batches"));
        assert!(!texts.iter().any(|text| text.contains("not this file")));

        // Evicted history alone is not a loss.
        assert!(losses(&view).iter().all(|(_, count, _)| *count == 0));

        let lossy = Snapshot {
            receiver_loss: 7,
            ..snapshot()
        };
        let hardware = [hardware()];
        view.snapshot = &lossy;
        view.hardware = &hardware;
        view.offline = true;
        let texts = painted(&view);
        assert_eq!(texts[0], "Losses in 2 of 4 counters");
        assert!(texts.iter().any(|text| text.contains("not this file")));
    }
}
