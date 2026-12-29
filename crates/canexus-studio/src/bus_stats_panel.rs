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
use canexus_studio::toolbar_icons::{compact_icon, ToolbarIcon};
use eframe::egui;

use crate::{
    bus_stats::{fps_text, load_text, state_text, BusStatsSnapshot, ChannelStats},
    capture::Snapshot,
    dbc_library::DbcSlot,
    msg_timing::{
        self, Period, TimeoutChoice, TimingChoice, TimingColumn, TimingRow, TimingSnapshot,
        TimingSort,
    },
    timing_section::{Bounds, Measured, Section, Shown},
    trace_format::{TimeOrigins, ViewContext},
};
use canexus_core::{
    can::CanFrame,
    event::{Observed, RawEventId},
    statistics::message_timing::TimeoutState,
};

/// Message timing table of the panel and its link to the Trace.
#[derive(Default)]
pub(crate) struct TimingView {
    pub choice: TimingChoice,
    /// Text of the filter.
    query: String,
    /// The frame selected in the Trace; its message is marked.
    pub selected: Option<Observed<CanFrame>>,
    /// A frame to show in the Trace, taken by the application.
    pub jump: Option<RawEventId>,
    /// Result of the last navigation.
    pub notice: Option<String>,
    /// Bring the table into view.
    reveal: bool,
    /// A section of the Trace shown instead of the measurement.
    section: Option<Section>,
    /// The user wants to leave the section.
    leave: bool,
}

impl TimingView {
    /// Shows only the message of `event`, or says why it is not timed.
    pub(crate) fn focus(&mut self, timing: &TimingSnapshot, event: &Observed<CanFrame>) {
        self.reveal = true;
        self.notice = None;
        self.section = None;
        match crate::trace_timing::stream(Some(timing), event) {
            Ok(row) => self.query = msg_timing::id_text(row.id),
            Err(reason) => {
                let id = msg_timing::id_text(event.value.id());
                self.notice = Some(format!("{id}: {reason}"));
            }
        }
    }

    /// Shows the timing of a section of the Trace, for all its messages.
    pub(crate) fn time(
        &mut self,
        bounds: Bounds,
        snapshot: &Snapshot,
        dbc: &[DbcSlot],
        ctx: &egui::Context,
    ) {
        self.reveal = true;
        self.notice = None;
        self.query.clear();
        let timeout = self.choice.timeout;
        self.section = Some(Section::start(bounds, snapshot, dbc, timeout, ctx));
    }

    /// Keeps the section up to date. Call it every frame.
    pub(crate) fn follow(&mut self, snapshot: &Snapshot, dbc: &[DbcSlot], ctx: &egui::Context) {
        let timeout = self.choice.timeout;
        let section = self.section.as_mut();
        if section.is_some_and(|section| !section.follow(snapshot, dbc, timeout, ctx)) {
            self.section = None;
            self.notice = Some("The Trace with the timed section has ended.".to_owned());
        }
    }
}

/// Which frames the section covers, and how to leave it.
fn section_line(ui: &mut egui::Ui, section: &Section, origins: &TimeOrigins) -> bool {
    let mut leave = false;
    ui.horizontal_wrapped(|ui| {
        match section.shown() {
            Shown::Running => {
                ui.spinner();
                ui.label("Reading the section of the Trace\u{2026}");
            }
            Shown::Done(measured) => {
                let text = section_text(measured, origins);
                components::status(ui, StatusKind::Info, &text);
            }
            Shown::Failed(error) => {
                components::status(ui, StatusKind::Error, error);
            }
        }
        leave = components::button(
            ui,
            components::ButtonKind::Secondary,
            "Back to the measurement",
            true,
        )
        .on_hover_text("Show the timing of the measurement or replay again")
        .clicked();
    });
    if let Shown::Done(measured) = section.shown() {
        for note in &measured.notes {
            components::status(ui, StatusKind::Warning, note);
        }
    }
    leave
}

/// For example `Section of the Trace: 1.200000 to 3.700000 s, 412 frames`.
fn section_text(measured: &Measured, origins: &TimeOrigins) -> String {
    let view = ViewContext {
        origins: Some(origins),
        ..ViewContext::default()
    };
    let Some((first, last)) = &measured.ends else {
        return "Section of the Trace: no frame is left".to_owned();
    };
    let [from, to] = [first, last].map(|event| view.time_cell(&event.timestamp));
    let frames = measured.frames;
    format!("Section of the Trace: {from} to {to} s, {frames} frames")
}

const TIMING_HEADERS: [&str; 11] = [
    "Channel",
    "Message",
    "ID",
    "Cycle (DBC)",
    "Received",
    "Mean period",
    "Min",
    "Max",
    "Jitter (\u{3c3})",
    "Mean deviation",
    "Timeout",
];

/// Timing rows drawn at once; a filter narrows larger tables.
const TIMING_ROW_LIMIT: usize = 200;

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

/// One row per channel needs this width; below it, each channel is a column.
const TABLE_WIDTH: f32 = 960.0;

/// Placeholder of a value that does not exist for this source.
const NONE: &str = "\u{2014}";

fn use_table(width: f32) -> bool {
    width >= TABLE_WIDTH
}

fn session_status(capture_active: bool, stats: &BusStatsSnapshot) -> &'static str {
    let has_channels = !stats.channels.is_empty();
    if stats.replay {
        return "Recording";
    }
    match (capture_active, stats.live, has_channels) {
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
/// `view` belongs to the message timing table; the host forwards a changed
/// choice to the capture and to `stats`, and a jump to the Trace.
pub(crate) fn show(
    ui: &mut egui::Ui,
    stats: &BusStatsSnapshot,
    capture: &Snapshot,
    capture_active: bool,
    view: &mut TimingView,
) {
    design_system::native_scope(ui, |ui| {
        show_contents(ui, stats, capture, capture_active, view);
    });
}

fn show_contents(
    ui: &mut egui::Ui,
    stats: &BusStatsSnapshot,
    capture: &Snapshot,
    capture_active: bool,
    view: &mut TimingView,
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
                            session_status(capture_active, stats),
                        );
                        // Says nothing about losses while it was recorded.
                        if !stats.replay {
                            ui.separator();
                            loss_status(ui, capture);
                        }
                    });
                    problems(ui, stats, capture);
                    crate::project_ui::section_label(ui, "Channels");

                    if stats.channels.is_empty() {
                        components::empty_state(
                            ui,
                            if capture_active {
                                "Waiting for channel statistics."
                            } else if stats.replay {
                                "No frames replayed since the start or the last jump."
                            } else {
                                "No measurement statistics."
                            },
                        );
                    } else {
                        channel_table(ui, stats);
                    }
                    if !stats.channels.is_empty() {
                        ui.weak(if stats.live {
                            "\u{2014} = unavailable"
                        } else if stats.replay {
                            "\u{2014} = unavailable. Rates in the time of the recording; \
                             totals since its start or the last jump."
                        } else {
                            "\u{2014} = unavailable. Rates are zero after Stop; totals stay."
                        });
                    }
                    ui.separator();
                    if !stats.replay {
                        capture_health(ui, capture);
                        ui.separator();
                    }
                    // Last: the only part that can be longer than the panel.
                    message_timing(
                        ui,
                        &stats.timing,
                        &capture.time_origins,
                        capture_active,
                        view,
                    );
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
        ui.label(
            "Message timing uses the source timestamps of received frames and the \
             DBC GenMsgCycleTime of the highest-priority enabled DBC per channel. \
             Received messages without a cycle time are timed too, but have no \
             timeout. \
             The timeout is judged at the newest frame of the same channel; any \
             capture loss restarts every period, so no period spans a gap.",
        );
    })
    .body_returned
    .is_some()
}

/// Acquisition loss, always in the strip at the top.
fn loss_status(ui: &mut egui::Ui, capture: &Snapshot) {
    let lost = capture_loss_detected(capture.receiver_loss, capture.rejected);
    let text = if lost {
        format!(
            "Capture loss: upstream {} | rejected {}",
            capture.receiver_loss, capture.rejected
        )
    } else {
        "No capture loss".to_owned()
    };
    let kind = if lost {
        StatusKind::Warning
    } else {
        StatusKind::Neutral
    };
    components::status(ui, kind, &text).on_hover_text(
        "Frames lost before the application (upstream) and frames it rejected for lack of memory.",
    );
}

/// Anything that makes the numbers below incomplete.
fn problems(ui: &mut egui::Ui, stats: &BusStatsSnapshot, capture: &Snapshot) {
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

/// Session-wide counters and buffers.
fn capture_health(ui: &mut egui::Ui, capture: &Snapshot) {
    crate::project_ui::section_label(ui, "Capture");
    components::table(ui, "bus-statistics-capture", true, |ui| {
        ui.label("Accepted events");
        ui.monospace(capture.accepted.to_string());
        ui.end_row();
        ui.label("Evicted from history")
            .on_hover_text("Older events removed to keep the memory limit. Not a capture loss.");
        ui.monospace(capture.evicted.to_string());
        ui.end_row();
        let Some(pressure) = capture.pressure else {
            return;
        };
        ui.label("Receiver queue");
        let queue = format!(
            "peak {}/{} batches, now {}",
            pressure.queue_peak_batches,
            pressure.queue_capacity_batches,
            pressure.queue_pending_batches
        );
        ui.monospace(&queue).widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Label, true, format!("Receiver queue {queue}"))
        });
        ui.end_row();
        ui.label("Batch memory");
        ui.monospace(format!(
            "peak {}",
            byte_size(pressure.shared_batch_peak_bytes)
        ))
        .on_hover_text(format!(
            "Soft target {}, hard ceiling {}",
            byte_size(pressure.shared_batch_target_bytes),
            byte_size(pressure.shared_batch_limit_bytes),
        ));
        ui.end_row();
    });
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

/// Counters and controller state per channel, also in System Diagnostics:
/// a row per channel if that fits, else a column per channel.
pub(crate) fn channel_table(ui: &mut egui::Ui, stats: &BusStatsSnapshot) {
    let width = ui.available_width();
    let wide = use_table(width);
    // The whole width, but at most what keeps a row readable as one line.
    let columns = HEADERS.len() as f32;
    let min_column = (width / columns - components::TABLE_COLUMN_GAP).clamp(0.0, 150.0);
    egui::ScrollArea::horizontal()
        .id_salt(("bus-statistics-channels", wide))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if wide {
                grid(ui, stats, min_column);
            } else {
                channel_columns(ui, stats);
            }
        });
}

/// Width of one channel column; controller states are longer than counters.
fn channel_column_width(stats: &BusStatsSnapshot) -> f32 {
    if stats.channels.iter().any(|row| row.controller.is_some()) {
        190.0
    } else {
        104.0
    }
}

/// One column per channel, so channels compare line by line in a narrow dock.
fn channel_columns(ui: &mut egui::Ui, stats: &BusStatsSnapshot) {
    let width = channel_column_width(stats);
    let row = |ui: &mut egui::Ui, name: &str, value: &dyn Fn(&mut egui::Ui, &ChannelStats)| {
        ui.label(name);
        for channel in &stats.channels {
            let size = egui::vec2(width, ui.spacing().interact_size.y);
            // Numbers line up at their last digit.
            let layout = egui::Layout::right_to_left(egui::Align::Center);
            ui.allocate_ui_with_layout(size, layout, |ui| {
                ui.set_min_width(width);
                value(ui, channel);
            });
        }
        ui.end_row();
    };
    let number = |ui: &mut egui::Ui, text: String| {
        ui.monospace(text);
    };
    components::table(ui, "bus-statistics-channels", true, |ui| {
        row(ui, "", &|ui, channel| {
            ui.add(
                egui::Label::new(egui::RichText::new(channel_name(channel)).strong()).truncate(),
            );
        });
        row(ui, "Bus state", &bus_state);
        row(
            ui,
            "Bus load (est.)",
            &|ui, channel| match load_fraction(channel.bus_load_percent) {
                Some(fraction) => {
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .desired_width(width)
                            .text(load_text(channel.bus_load_percent)),
                    );
                }
                None => number(ui, NONE.to_owned()),
            },
        );
        row(ui, "RX rate", &|ui, channel| {
            number(ui, fps_text(channel.rx_fps))
        });
        row(ui, "TX rate", &|ui, channel| {
            number(ui, fps_text(channel.tx_fps))
        });
        row(ui, "RX frames", &|ui, channel| {
            number(ui, channel.rx_total.to_string())
        });
        row(ui, "TX frames", &|ui, channel| {
            number(ui, channel.tx_total.to_string())
        });
        row(ui, "Error frames", &|ui, channel| {
            number(ui, error_frames(channel))
        });
        row(ui, "Driver overflows", &|ui, channel| {
            number(ui, driver_overflows(channel))
        });
    });
}

/// Status line of the message timing section.
fn timing_status(timing: &TimingSnapshot, capture_active: bool) -> (StatusKind, String) {
    if !timing.configured {
        return (
            StatusKind::Neutral,
            if capture_active {
                "Waiting for the DBC configuration".to_owned()
            } else {
                "Start a measurement to time its messages".to_owned()
            },
        );
    }
    if timing.rows.is_empty() {
        return (StatusKind::Neutral, "No frames received yet".to_owned());
    }
    let count = |counted: fn(&TimingRow) -> bool| {
        let rows = timing.rows.iter();
        rows.filter(|row| counted(row)).count()
    };
    let cyclic = count(|row| row.expected.is_some());
    let mut text = if cyclic > 0 {
        let seen = count(|row| row.expected.is_some() && row.observations > 0);
        format!("{seen} of {cyclic} messages with a cycle time received")
    } else if timing.cycle_messages == 0 {
        "No enabled DBC gives a cycle time".to_owned()
    } else {
        "No message with a cycle time on these channels".to_owned()
    };
    let timeouts = count(|row| row.state == TimeoutState::Exceeded);
    if timeouts > 0 {
        text.push_str(&format!(", {timeouts} in timeout"));
    }
    let others = timing.rows.len() - cyclic;
    if others > 0 {
        text.push_str(&format!("; {others} without one"));
    }
    (
        if timeouts > 0 {
            StatusKind::Warning
        } else {
            StatusKind::Neutral
        },
        text,
    )
}

/// Every row matching `query`, in the display order of `sort`.
fn ordered_timing_rows<'a>(
    timing: &'a TimingSnapshot,
    query: &str,
    sort: TimingSort,
) -> Vec<&'a TimingRow> {
    let mut rows: Vec<&TimingRow> = timing
        .rows
        .iter()
        .filter(|row| msg_timing::row_matches(row, query))
        .collect();
    msg_timing::order_rows(&mut rows, sort, timing.period);
    rows
}

/// Rows matching `query` in display order, at most [`TIMING_ROW_LIMIT`],
/// with the total match count.
fn visible_timing_rows<'a>(
    timing: &'a TimingSnapshot,
    query: &str,
    sort: TimingSort,
) -> (Vec<&'a TimingRow>, usize) {
    let mut rows = ordered_timing_rows(timing, query, sort);
    let total = rows.len();
    rows.truncate(TIMING_ROW_LIMIT);
    (rows, total)
}

fn message_timing(
    ui: &mut egui::Ui,
    timing: &TimingSnapshot,
    origins: &TimeOrigins,
    capture_active: bool,
    view: &mut TimingView,
) {
    if std::mem::take(&mut view.reveal) {
        ui.scroll_to_cursor(Some(egui::Align::TOP));
    }
    // Taken out for the time of drawing; the view stays changeable.
    let section = view.section.take();
    let done = match section.as_ref().map(Section::shown) {
        Some(Shown::Done(measured)) => Some(&measured.timing),
        _ => None,
    };
    timing_contents(
        ui,
        done.unwrap_or(timing),
        section.as_ref().map(|section| (section, origins)),
        capture_active,
        view,
    );
    if !std::mem::take(&mut view.leave) {
        view.section = section;
    }
}

fn timing_contents(
    ui: &mut egui::Ui,
    timing: &TimingSnapshot,
    section: Option<(&Section, &TimeOrigins)>,
    capture_active: bool,
    view: &mut TimingView,
) {
    let choice = &mut view.choice;
    crate::project_ui::section_label(
        ui,
        if timing.replay {
            "Message timing (replay)"
        } else {
            "Message timing"
        },
    );
    ui.horizontal_wrapped(|ui| {
        let label = ui.label("Timeout:");
        egui::ComboBox::from_id_salt("message-timing-timeout")
            .selected_text(choice.timeout.label())
            .show_ui(ui, |ui| {
                for option in TimeoutChoice::ALL {
                    ui.selectable_value(&mut choice.timeout, option, option.label());
                }
            })
            .response
            .labelled_by(label.id)
            .on_hover_text(
                "Limit after the last received frame; a change restarts the statistics.",
            );
        if section.is_some() {
            return;
        }
        let label = ui.label("Period:");
        egui::ComboBox::from_id_salt("message-timing-period")
            .selected_text(choice.period.label())
            .show_ui(ui, |ui| {
                for option in Period::ALL {
                    ui.selectable_value(&mut choice.period, option, option.label());
                }
            })
            .response
            .labelled_by(label.id)
            .on_hover_text(
                "Frames that count for Received, the periods and the jitter, here and in the \
                 Trace. The last seconds end with the newest frame of the channel. A change \
                 keeps the statistics.",
            );
    });
    if let Some((section, origins)) = section {
        view.leave = section_line(ui, section, origins);
        if !matches!(section.shown(), Shown::Done(_)) {
            return;
        }
    }
    let (kind, text) = timing_status(timing, capture_active);
    components::status(ui, kind, &text);
    if timing.loss_fences > 0 {
        components::status(
            ui,
            StatusKind::Warning,
            &format!(
                "{} restarted the periods {} time(s)",
                if section.is_some() {
                    "Missing frames"
                } else if timing.replay {
                    "Skipped unreadable records"
                } else {
                    "Capture loss"
                },
                timing.loss_fences
            ),
        );
    }
    if timing.truncated {
        components::status(
            ui,
            StatusKind::Warning,
            &format!(
                "Only the first {} cycle-time messages are timed",
                canexus_core::statistics::dbc_timing::MAX_DBC_TIMING_MESSAGES
            ),
        );
    }
    if timing.senders_truncated {
        components::status(
            ui,
            StatusKind::Warning,
            &format!(
                "Only the first {} further J1939 senders are timed",
                msg_timing::MAX_SENDER_ROWS
            ),
        );
    }
    if timing.others_truncated {
        components::status(
            ui,
            StatusKind::Warning,
            &format!(
                "Only the first {} messages without a cycle time are timed",
                msg_timing::MAX_OTHER_ROWS
            ),
        );
    }
    if timing.untimed_channels {
        components::status(
            ui,
            StatusKind::Warning,
            "Channels beyond the limit are not timed",
        );
    }
    if let Some(notice) = &view.notice {
        ui.add(egui::Label::new(notice).wrap());
    }
    if timing.rows.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        components::search_field(
            ui,
            "message-timing-search",
            "Filter",
            &mut view.query,
            "Message, DBC or ID",
        );
    });
    let sort_id = ui.make_persistent_id("message-timing-sort");
    let mut sort = ui.data(|data| data.get_temp::<TimingSort>(sort_id).unwrap_or_default());
    let (rows, total) = visible_timing_rows(timing, &view.query, sort);
    if rows.is_empty() {
        components::empty_state(ui, "No timed message matches the filter.");
    } else if ds_copy_button(ui) {
        ui.ctx().copy_text(timing_tsv(timing, &view.query, sort));
    }
    if rows.is_empty() {
        return;
    }
    if total > rows.len() {
        ui.label(format!(
            "Showing {} of {total} messages; {}. Filter to narrow.",
            rows.len(),
            order_text(sort)
        ));
    }
    let selected = view.selected.as_ref();
    let selected = selected.and_then(|event| crate::trace_timing::stream(Some(timing), event).ok());
    let jump = &mut view.jump;
    egui::ScrollArea::horizontal()
        .id_salt("message-timing-table")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            components::table(ui, "message-timing-grid", true, |ui| {
                for (column, header) in TimingColumn::ALL.into_iter().zip(TIMING_HEADERS) {
                    // The titles of numbers stand over their last digit.
                    let clicked = match column {
                        TimingColumn::Channel
                        | TimingColumn::Message
                        | TimingColumn::Id
                        | TimingColumn::Timeout => sort_header(ui, header, column, sort),
                        _ => {
                            components::table_right(ui, |ui| sort_header(ui, header, column, sort))
                        }
                    };
                    if clicked {
                        sort = sort.clicked(column);
                    }
                }
                ui.end_row();
                for row in rows {
                    let marked = selected.is_some_and(|selected| std::ptr::eq(selected, row));
                    if let Some(id) = timing_row(ui, row, timing.period, marked) {
                        *jump = Some(id);
                    }
                    ui.end_row();
                }
            });
        });
    ui.data_mut(|data| data.insert_temp(sort_id, sort));
}

/// Header text with the sort direction of `column`, if it is sorted.
fn header_text(header: &str, column: TimingColumn, sort: TimingSort) -> String {
    match (sort.column == Some(column), sort.descending) {
        (true, false) => format!("{header} \u{2191}"),
        (true, true) => format!("{header} \u{2193}"),
        (false, _) => header.to_owned(),
    }
}

/// A clickable column header; returns whether it was activated.
fn sort_header(ui: &mut egui::Ui, header: &str, column: TimingColumn, sort: TimingSort) -> bool {
    components::button(
        ui,
        components::ButtonKind::Quiet,
        &header_text(header, column, sort),
        true,
    )
    .on_hover_text(format!(
        "Sort by {header}; click again to reverse, a third time for the default order. \
         Empty values stay last."
    ))
    .clicked()
}

/// The current order in words, for the truncation note.
fn order_text(sort: TimingSort) -> String {
    match sort.column {
        None => "timeouts first, unseen last".to_owned(),
        Some(column) => {
            let header = TimingColumn::ALL
                .iter()
                .position(|candidate| *candidate == column)
                .map_or("", |index| TIMING_HEADERS[index]);
            format!(
                "sorted by {header}, {}",
                if sort.descending {
                    "descending"
                } else {
                    "ascending"
                }
            )
        }
    }
}

fn ds_copy_button(ui: &mut egui::Ui) -> bool {
    components::button(ui, components::ButtonKind::Secondary, "Copy table", true)
        .on_hover_text("Copy every matching row as tab-separated text, including rows not drawn")
        .clicked()
}

/// Every row matching `query`, in display order, as tab-separated text with
/// a header line; durations in milliseconds.
fn timing_tsv(timing: &TimingSnapshot, query: &str, sort: TimingSort) -> String {
    let rows = ordered_timing_rows(timing, query, sort);
    let mut text = TIMING_HEADERS.join("\t");
    text.push_str("\tDBC\tGaps\n");
    for row in rows {
        let measured = row.measured(timing.period);
        let periods = measured.periods;
        let cells = [
            msg_timing::channel_text(row.channel),
            row.name.to_string(),
            msg_timing::id_text(row.id),
            msg_timing::ms_text(row.expected.map(|cycle| cycle.as_nanos() as f64)),
            measured.observations.to_string(),
            msg_timing::ms_text(periods.map(|p| p.mean_ns)),
            msg_timing::ms_text(periods.map(|p| p.minimum_ns)),
            msg_timing::ms_text(periods.map(|p| p.maximum_ns)),
            msg_timing::ms_text(periods.map(|p| p.jitter_stddev_ns())),
            msg_timing::deviation_text(row.mean_error_ns(timing.period)),
            msg_timing::state_text(row).to_owned(),
            row.dbc.to_string(),
            row.discontinuities.to_string(),
        ];
        text.push_str(&cells.join("\t"));
        text.push('\n');
    }
    text
}

/// Draws a row, `marked` if its message is selected in the Trace. Returns a
/// frame to show there.
fn timing_row(
    ui: &mut egui::Ui,
    row: &TimingRow,
    period: Period,
    marked: bool,
) -> Option<RawEventId> {
    let mut jump = None;
    ui.label(msg_timing::channel_text(row.channel));
    ui.horizontal(|ui| {
        let actions = format!("Actions for {} {}", msg_timing::id_text(row.id), row.name);
        let menu = compact_icon(ui, ToolbarIcon::More, &actions, "Show in Trace");
        egui::Popup::menu(&menu).show(|ui| {
            jump = trace_menu(ui, row, period);
        });
        let unknown = row.dbc.is_empty();
        let mut name = if unknown {
            egui::RichText::new("not in a DBC").weak()
        } else {
            egui::RichText::new(&*row.name)
        };
        let mut frame = egui::Frame::new().inner_margin(egui::Margin::symmetric(4, 0));
        if marked {
            let selection = ui.visuals().selection;
            name = name.color(selection.stroke.color).strong();
            frame = frame.fill(selection.bg_fill);
        }
        let shown = frame.show(ui, |ui| ui.label(name)).inner;
        if !unknown {
            shown.on_hover_text(format!("Defined in {}", row.dbc));
        }
    });
    ui.monospace(msg_timing::id_text(row.id));
    let measured = row.measured(period);
    let periods = measured.periods;
    for text in [
        msg_timing::ms_text(row.expected.map(|cycle| cycle.as_nanos() as f64)),
        measured.observations.to_string(),
        msg_timing::ms_text(periods.map(|p| p.mean_ns)),
        msg_timing::ms_text(periods.map(|p| p.minimum_ns)),
        msg_timing::ms_text(periods.map(|p| p.maximum_ns)),
        msg_timing::ms_text(periods.map(|p| p.jitter_stddev_ns())),
        msg_timing::deviation_text(row.mean_error_ns(period)),
    ] {
        components::table_number(ui, text);
    }
    let kind = match row.state {
        TimeoutState::Exceeded => StatusKind::Error,
        TimeoutState::WithinLimit => StatusKind::Success,
        TimeoutState::Unknown if row.observations > 0 => StatusKind::Warning,
        _ => StatusKind::Neutral,
    };
    let response = components::status(ui, kind, msg_timing::state_text(row));
    if let Some(limit) = row.timeout {
        response.on_hover_text(format!(
            "Limit {}; {} gap(s) in this stream",
            msg_timing::ms_text(Some(limit.as_nanos() as f64)),
            row.discontinuities
        ));
    }
    jump
}

/// Frames of a message to show in the Trace, with label and explanation.
fn trace_frames(
    row: &TimingRow,
    period: Period,
) -> [(Option<RawEventId>, &'static str, &'static str); 2] {
    let longest = row.measured(period).periods.map(|p| p.maximum_at);
    [
        (
            row.newest,
            "Newest frame in Trace",
            "Show the last received frame of this message; in a timeout, the one before the gap",
        ),
        (
            longest,
            "Longest period in Trace",
            "Show the frame that ended the longest period",
        ),
    ]
}

fn trace_menu(ui: &mut egui::Ui, row: &TimingRow, period: Period) -> Option<RawEventId> {
    let mut chosen = None;
    for (id, label, hint) in trace_frames(row, period) {
        let button = ui.add_enabled(id.is_some(), egui::Button::new(label));
        if button.on_hover_text(hint).clicked() {
            chosen = id;
            ui.close();
        }
    }
    chosen
}

fn grid(ui: &mut egui::Ui, stats: &BusStatsSnapshot, min_column: f32) {
    components::wide_table(ui, "bus-statistics-grid", true, min_column, |ui| {
        for header in HEADERS {
            if matches!(header, "Channel" | "Bus state") {
                components::table_header(ui, header);
            } else {
                components::table_right(ui, |ui| components::table_header(ui, header));
            }
        }
        ui.end_row();
        for row in &stats.channels {
            ui.label(channel_name(row));
            for text in [
                fps_text(row.rx_fps),
                fps_text(row.tx_fps),
                row.rx_total.to_string(),
                row.tx_total.to_string(),
                error_frames(row),
                load_text(row.bus_load_percent),
            ] {
                components::table_number(ui, text);
            }
            bus_state(ui, row);
            components::table_number(ui, driver_overflows(row));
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

    fn channel() -> ChannelStats {
        ChannelStats {
            channel: 0,
            label: "Virtual".into(),
            rx_fps: 100.0,
            tx_fps: 1.0,
            rx_total: 100,
            tx_total: 1,
            rates: None,
            bus_load_percent: None,
            controller: None,
        }
    }

    #[test]
    fn migrated_statistics_render_with_both_themes_and_densities() {
        use design_system::{configure_density, Density};

        let context = egui::Context::default();
        design_system::legacy_host::configure_theme(&context);
        let stats = BusStatsSnapshot {
            live: true,
            replay: false,
            channels: vec![channel()],
            unattributed_frames: 2,
            timing: timing_fixture(),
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
                        let before = TimingChoice {
                            timeout: TimeoutChoice::Cycles150,
                            period: Period::Last10,
                        };
                        let mut view = TimingView {
                            choice: before,
                            ..TimingView::default()
                        };
                        show(ui, &stats, &capture, true, &mut view);
                        assert_eq!(view.choice, before);
                        assert!(view.jump.is_none());
                        assert_eq!(ui.visuals().panel_fill, parent_fill);
                    });
                    output.textures_delta.clear();
                }
            }
        }
        assert_eq!(stats.channels[0].rx_total, 100);
        assert_eq!(capture.receiver_loss, 1);
    }

    /// Statistics of a single period.
    fn one_period(ms: u64) -> canexus_core::statistics::message_timing::PeriodStatistics {
        use canexus_core::statistics::message_timing::{
            MessageKey, MessageTimingMonitor, TimingConfig,
        };
        let mut event = crate::recording_fixtures::frame(0);
        let config = TimingConfig {
            key: MessageKey::from_observation(&event),
            expected_period: None,
            timeout: None,
        };
        let mut monitor = MessageTimingMonitor::new(&[config]).unwrap();
        monitor.observe(&event);
        let resolution = event.timestamp.resolution;
        event.timestamp.ticks +=
            ms * 1_000_000 * resolution.denominator() / resolution.numerator_ns();
        monitor.observe(&event);
        monitor.rows()[0].periods.unwrap()
    }

    fn timing_fixture() -> TimingSnapshot {
        use canexus_core::{can::CanId, statistics::dbc_timing::TimeoutPolicy};
        use std::{sync::Arc, time::Duration};
        let row = |name: &str, observations, state| TimingRow {
            channel: 0,
            name: Arc::from(name),
            dbc: Arc::from("demo"),
            id: CanId::standard(0x123).unwrap(),
            format: canexus_core::can::CanFormat::Classic,
            expected: Some(Duration::from_millis(10)),
            timeout: Some(Duration::from_millis(15)),
            observations,
            discontinuities: 0,
            periods: None,
            recent: Default::default(),
            newest: None,
            state,
        };
        TimingSnapshot {
            configured: true,
            cycle_messages: 3,
            policy: Some(TimeoutPolicy::CycleMultiple { percent: 150 }),
            rows: vec![
                row("Fine", 5, TimeoutState::WithinLimit),
                row("Missing", 0, TimeoutState::Unknown),
                row("Late", 3, TimeoutState::Exceeded),
            ]
            .into(),
            truncated: false,
            senders_truncated: false,
            others_truncated: false,
            loss_fences: 1,
            untimed_channels: false,
            replay: false,
            period: Period::Start,
        }
    }

    #[test]
    fn timing_rows_put_timeouts_first_and_filter_by_name() {
        let timing = timing_fixture();
        let (rows, total) = visible_timing_rows(&timing, "", TimingSort::default());
        let names: Vec<_> = rows.iter().map(|row| &*row.name).collect();
        assert_eq!(names, ["Late", "Fine", "Missing"]);
        assert_eq!(total, 3);
        let (rows, total) = visible_timing_rows(&timing, "fin", TimingSort::default());
        assert_eq!((rows.len(), total), (1, 1));
        assert_eq!(
            timing_status(&timing, true),
            (
                StatusKind::Warning,
                "2 of 3 messages with a cycle time received, 1 in timeout".to_owned()
            )
        );
    }

    #[test]
    fn a_timed_message_shows_its_newest_and_its_slowest_frame() {
        let mut timing = timing_fixture();
        let mut rows = timing.rows.to_vec();
        let mut event = crate::recording_fixtures::frame(0);
        event.direction = canexus_core::event::EventDirection::Rx;
        (rows[0].id, rows[0].channel) = (event.value.id(), event.channel.get());
        rows[0].format = event.value.flags().format;
        rows[0].periods = Some(one_period(12));
        rows[0].newest = Some(event.id);
        timing.rows = rows.into();
        let mut view = TimingView::default();
        view.focus(&timing, &event);
        assert_eq!(view.notice, None);
        let (shown, _) = visible_timing_rows(&timing, &view.query, TimingSort::default());
        assert!(shown.iter().any(|row| &*row.name == "Fine"));

        let row = &timing.rows[0];
        let frames = |period| trace_frames(row, period).map(|(id, ..)| id);
        let slowest = one_period(12).maximum_at;
        assert_eq!(frames(Period::Start), [Some(event.id), Some(slowest)]);
        assert_eq!(frames(Period::Last10), [Some(event.id), None]);

        event.direction = canexus_core::event::EventDirection::Tx;
        view.focus(&timing, &event);
        assert!(view.notice.unwrap().contains("Only received frames"));
    }

    #[test]
    fn copied_timing_table_holds_every_matching_row_with_a_header() {
        let mut timing = timing_fixture();
        let mut rows = timing.rows.to_vec();
        for _ in 0..TIMING_ROW_LIMIT {
            rows.push(rows[0].clone());
        }
        timing.rows = rows.into();
        let text = timing_tsv(&timing, "", TimingSort::default());
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 1 + 3 + TIMING_ROW_LIMIT, "not truncated");
        assert!(lines[0].starts_with("Channel\tMessage\tID\t"));
        assert!(lines[0].ends_with("\tTimeout\tDBC\tGaps"));
        assert!(lines[1].starts_with("CAN 1\tLate\t0x123\t10.00 ms\t3\t"));
        assert!(lines[1].ends_with("\tTimeout\tdemo\t0"));
        assert_eq!(lines[1].split('\t').count(), TIMING_HEADERS.len() + 2);
        assert_eq!(
            timing_tsv(&timing, "missing", TimingSort::default())
                .lines()
                .count(),
            2
        );
    }

    #[test]
    fn timing_columns_sort_both_ways_with_empty_values_last() {
        let mut timing = timing_fixture();
        let mut rows = timing.rows.to_vec();
        // Fine: mean deviation +2 ms, Late: -1 ms, Missing: none.
        rows[0].periods = Some(one_period(12));
        rows[2].periods = Some(one_period(9));
        timing.rows = rows.into();
        let names = |sort| {
            visible_timing_rows(&timing, "", sort)
                .0
                .iter()
                .map(|row| row.name.to_string())
                .collect::<Vec<_>>()
        };
        let by = |column, descending| TimingSort {
            column: Some(column),
            descending,
        };
        assert_eq!(
            names(by(TimingColumn::Deviation, false)),
            ["Late", "Fine", "Missing"]
        );
        assert_eq!(
            names(by(TimingColumn::Deviation, true)),
            ["Fine", "Late", "Missing"],
            "rows without a value stay last when descending"
        );
        assert_eq!(
            names(by(TimingColumn::Message, false)),
            ["Fine", "Late", "Missing"]
        );
        assert_eq!(
            names(by(TimingColumn::Received, true)),
            ["Fine", "Late", "Missing"]
        );
        assert_eq!(
            names(by(TimingColumn::Timeout, false)),
            ["Late", "Fine", "Missing"]
        );
        // Equal values keep the attention order (timeouts first).
        assert_eq!(
            names(by(TimingColumn::Channel, true)),
            ["Late", "Fine", "Missing"]
        );
        // The copied table follows the same order.
        let text = timing_tsv(&timing, "", by(TimingColumn::Deviation, true));
        let first: Vec<_> = text
            .lines()
            .skip(1)
            .map(|line| line.split('\t').nth(1).unwrap())
            .collect();
        assert_eq!(first, ["Fine", "Late", "Missing"]);
    }

    #[test]
    fn header_clicks_cycle_ascending_descending_default() {
        let sort = TimingSort::default().clicked(TimingColumn::Mean);
        assert_eq!(
            header_text("Mean period", TimingColumn::Mean, sort),
            "Mean period \u{2191}"
        );
        assert_eq!(order_text(sort), "sorted by Mean period, ascending");
        let sort = sort.clicked(TimingColumn::Mean);
        assert_eq!(
            header_text("Mean period", TimingColumn::Mean, sort),
            "Mean period \u{2193}"
        );
        assert_eq!(header_text("Min", TimingColumn::Min, sort), "Min");
        let other = sort.clicked(TimingColumn::Min);
        assert_eq!(
            other,
            TimingSort {
                column: Some(TimingColumn::Min),
                descending: false
            }
        );
        assert_eq!(sort.clicked(TimingColumn::Mean), TimingSort::default());
        assert_eq!(
            order_text(TimingSort::default()),
            "timeouts first, unseen last"
        );
    }

    #[test]
    fn timing_status_explains_why_nothing_is_timed() {
        let mut timing = TimingSnapshot::default();
        assert_eq!(
            timing_status(&timing, false).1,
            "Start a measurement to time its messages"
        );
        timing.configured = true;
        assert_eq!(timing_status(&timing, true).1, "No frames received yet");
        let mut other = timing_fixture().rows[0].clone();
        other.expected = None;
        timing.rows = vec![other].into();
        assert_eq!(
            timing_status(&timing, true).1,
            "No enabled DBC gives a cycle time; 1 without one"
        );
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
        let status = |active, live, replay, channels: bool| {
            let mut stats = BusStatsSnapshot {
                live,
                replay,
                ..BusStatsSnapshot::default()
            };
            if channels {
                stats.channels = vec![channel()];
            }
            session_status(active, &stats)
        };
        assert_eq!(status(true, true, false, true), "Live statistics");
        assert_eq!(
            status(true, false, false, true),
            "Waiting for current statistics"
        );
        assert_eq!(
            status(false, true, false, true),
            "Waiting for final statistics"
        );
        assert_eq!(
            status(false, false, false, true),
            "Last session (capture stopped)"
        );
        assert_eq!(status(false, false, false, false), "No channel statistics");
        assert_eq!(status(false, false, true, false), "Recording");
        assert_eq!(status(false, false, true, true), "Recording");
    }

    #[test]
    fn a_recording_shows_no_state_of_a_measurement() {
        let texts = |replay: bool| {
            let stats = BusStatsSnapshot {
                replay,
                channels: vec![channel()],
                ..BusStatsSnapshot::default()
            };
            let context = egui::Context::default();
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                let mut timing = TimingView::default();
                show(ui, &stats, &Snapshot::default(), false, &mut timing);
            });
            output.textures_delta.clear();
            let texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            });
            texts.collect::<Vec<_>>()
        };
        let has = |texts: &[String], text: &str| texts.iter().any(|shown| shown == text);
        let measurement = texts(false);
        assert!(has(&measurement, "No capture loss"));
        assert!(has(&measurement, "Accepted events"));
        let recording = texts(true);
        assert!(has(&recording, "Recording"));
        assert!(!has(&recording, "No capture loss"));
        assert!(!has(&recording, "Accepted events"));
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
