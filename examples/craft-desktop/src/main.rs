mod capture;
mod native_renderer;
mod trace_projection;

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::Observed,
};
use capture::{Capture, Snapshot, ROW_LIMIT};
use craft_ui::{
    docking::{DockArea, DockContent, DockStyle, Layout, Node},
    layout::{SplitAxis, SplitSize},
};
use eframe::egui;
use native_renderer::configure_renderer;
use std::{
    fmt::Write,
    sync::{Arc, Mutex},
    time::Duration,
};
use trace_projection::{project_rows, same_identity, TraceMode, TraceRow};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Panel {
    Trace,
    Inspector,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Column {
    Sequence,
    Time,
    Channel,
    Id,
    Format,
}

const SEQUENCE_WIDTH: f32 = 112.0;
const COLUMNS: [(Column, &str, f32); 5] = [
    (Column::Sequence, "Sequence", SEQUENCE_WIDTH),
    (Column::Time, "Time (ms)", 90.0),
    (Column::Channel, "Channel", 72.0),
    (Column::Id, "CAN ID", 100.0),
    (Column::Format, "Format", 85.0),
];

struct Trace {
    mode: TraceMode,
    id: String,
    format: Option<CanFormat>,
    sort: Column,
    descending: bool,
    follow: bool,
    selected: Option<Observed<CanFrame>>,
}

impl Default for Trace {
    fn default() -> Self {
        Self {
            mode: TraceMode::Chronological,
            id: String::new(),
            format: None,
            sort: Column::Sequence,
            descending: false,
            follow: true,
            selected: None,
        }
    }
}

impl Trace {
    fn rows<'a>(&self, snapshot: &'a Snapshot) -> Result<Vec<TraceRow<'a>>, &'static str> {
        let id_filter = match self.id.trim() {
            "" => None,
            query => {
                let value = query
                    .strip_prefix("0x")
                    .or_else(|| query.strip_prefix("0X"))
                    .unwrap_or(query);
                Some(
                    u32::from_str_radix(value, 16)
                        .ok()
                        .filter(|id| *id <= 0x1fff_ffff)
                        .ok_or("Enter a hexadecimal CAN ID from 0 to 1FFFFFFF.")?,
                )
            }
        };
        let matching = snapshot.rows.iter().filter(|event| {
            id_filter.is_none_or(|id| event.value.id().raw() == id)
                && self
                    .format
                    .is_none_or(|format| event.value.flags().format == format)
        });
        let mut rows = project_rows(matching, self.mode);
        if self.mode == TraceMode::Fixed && self.sort == Column::Sequence {
            if self.descending {
                rows.reverse();
            }
            return Ok(rows);
        }
        rows.sort_unstable_by_key(|row| {
            let event = row.event;
            let key = match self.sort {
                Column::Sequence => event.id.sequence,
                Column::Time => event.timestamp.ticks,
                Column::Channel => u64::from(event.channel.get()),
                Column::Id => u64::from(event.value.id().raw()),
                Column::Format => u64::from(event.value.flags().format == CanFormat::Fd),
            };
            (key, row.first_sequence)
        });
        if self.descending {
            rows.reverse();
        }
        Ok(rows)
    }

    fn inspected_frame<'a>(&'a self, snapshot: &'a Snapshot) -> Option<&'a Observed<CanFrame>> {
        let selected = self.selected.as_ref()?;
        if self.mode == TraceMode::Fixed {
            snapshot
                .rows
                .iter()
                .rev()
                .find(|event| same_identity(event, selected))
                .or(Some(selected))
        } else {
            Some(selected)
        }
    }
}

struct Panels<'a> {
    snapshot: &'a Snapshot,
    trace: &'a mut Trace,
}

impl DockContent<Panel> for Panels<'_> {
    fn body(&mut self, ui: &mut egui::Ui, panel: &Panel) {
        match panel {
            Panel::Trace => self.trace(ui),
            Panel::Inspector => inspector(ui, self.trace.inspected_frame(self.snapshot)),
        }
    }

    fn logical_label(&self, panel: &Panel) -> String {
        match panel {
            Panel::Trace => "Trace",
            Panel::Inspector => "Inspector",
        }
        .into()
    }
}

impl Panels<'_> {
    fn trace(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.selectable_value(
                &mut self.trace.mode,
                TraceMode::Chronological,
                "Chronological",
            );
            ui.selectable_value(&mut self.trace.mode, TraceMode::Fixed, "Fixed");
            if self.trace.mode == TraceMode::Fixed {
                ui.label("One row per message · counts within retained history");
            }
        });
        ui.horizontal(|ui| {
            let id_label = ui.label("CAN ID");
            ui.add(
                egui::TextEdit::singleline(&mut self.trace.id)
                    .hint_text("Hexadecimal")
                    .desired_width(100.0),
            )
            .labelled_by(id_label.id);
            ui.selectable_value(&mut self.trace.format, None, "All");
            ui.selectable_value(&mut self.trace.format, Some(CanFormat::Classic), "Classic");
            ui.selectable_value(&mut self.trace.format, Some(CanFormat::Fd), "FD");
            ui.add_enabled(
                self.trace.mode == TraceMode::Chronological,
                egui::Checkbox::new(&mut self.trace.follow, "Follow"),
            );
        });
        ui.add_space(8.0);
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal(|ui| {
                for (column, label, width) in COLUMNS {
                    let label = if self.trace.mode == TraceMode::Fixed && column == Column::Sequence
                    {
                        "First retained".to_owned()
                    } else {
                        label.to_owned()
                    };
                    let label = if self.trace.sort == column {
                        format!("{label} {}", if self.trace.descending { "↓" } else { "↑" })
                    } else {
                        label
                    };
                    if ui
                        .add_sized([width, 24.0], egui::Button::new(label))
                        .clicked()
                    {
                        self.trace.descending = self.trace.sort == column && !self.trace.descending;
                        self.trace.sort = column;
                    }
                }
                if self.trace.mode == TraceMode::Fixed {
                    ui.add_sized(
                        [72.0, 24.0],
                        egui::Label::new(egui::RichText::new("Count").strong()),
                    );
                    ui.add_sized(
                        [90.0, 24.0],
                        egui::Label::new(egui::RichText::new("Cycle (ms)").strong()),
                    );
                }
                ui.strong("Data");
            });
            ui.separator();
            let rows = match self.trace.rows(self.snapshot) {
                Ok(rows) => rows,
                Err(error) => {
                    ui.label(error);
                    return;
                }
            };
            if rows.is_empty() {
                ui.label("No frames match the current view.");
                return;
            }
            let follow = self.trace.mode == TraceMode::Chronological
                && self.trace.follow
                && self.trace.sort == Column::Sequence
                && !self.trace.descending;
            egui::ScrollArea::vertical()
                .stick_to_bottom(follow)
                .show_rows(ui, 25.0, rows.len(), |ui, visible| {
                    for row in &rows[visible] {
                        let event = row.event;
                        ui.horizontal(|ui| {
                            let selected = self.trace.selected.as_ref().is_some_and(|row| {
                                if self.trace.mode == TraceMode::Fixed {
                                    same_identity(row, event)
                                } else {
                                    row.id == event.id
                                }
                            });
                            let sequence = row.first_sequence;
                            if ui
                                .add_sized(
                                    [SEQUENCE_WIDTH, 25.0],
                                    egui::Button::selectable(
                                        selected,
                                        egui::RichText::new(sequence.to_string()).monospace(),
                                    ),
                                )
                                .clicked()
                            {
                                self.trace.selected = Some(*event);
                            }
                            ui.add_sized(
                                [90.0, 25.0],
                                egui::Label::new(
                                    egui::RichText::new(event.timestamp.ticks.to_string())
                                        .monospace(),
                                ),
                            );
                            ui.add_sized(
                                [72.0, 25.0],
                                egui::Label::new(format!("CAN {}", event.channel.get() + 1)),
                            );
                            ui.add_sized(
                                [100.0, 25.0],
                                egui::Label::new(
                                    egui::RichText::new(format!("{:X}", event.value.id().raw()))
                                        .monospace(),
                                ),
                            );
                            ui.add_sized(
                                [85.0, 25.0],
                                egui::Label::new(format_name(event.value.flags().format)),
                            );
                            if self.trace.mode == TraceMode::Fixed {
                                ui.add_sized([72.0, 25.0], egui::Label::new(row.count.to_string()));
                                let cycle = row
                                    .cycle_ticks
                                    .map_or_else(|| "—".to_owned(), |ticks| ticks.to_string());
                                ui.add_sized([90.0, 25.0], egui::Label::new(cycle));
                            }
                            ui.monospace(payload(event.value.data()));
                        });
                    }
                });
        });
    }
}

fn format_name(format: CanFormat) -> &'static str {
    match format {
        CanFormat::Classic => "Classic",
        CanFormat::Fd => "FD",
    }
}

fn payload(bytes: &[u8]) -> String {
    let mut payload = String::with_capacity(bytes.len() * 3);
    for &byte in bytes {
        if !payload.is_empty() {
            payload.push(' ');
        }
        write!(payload, "{byte:02X}").expect("string write");
    }
    payload
}

fn inspector(ui: &mut egui::Ui, selected: Option<&Observed<CanFrame>>) {
    let Some(event) = selected else {
        ui.label("Select a sequence in Trace to inspect the frame.");
        return;
    };
    ui.heading(format!("0x{:X}", event.value.id().raw()));
    ui.label(format!(
        "Sequence {} · {} ms",
        event.id.sequence, event.timestamp.ticks
    ));
    ui.label(format!(
        "CAN {} · {:?} · {}",
        event.channel.get() + 1,
        event.direction,
        format_name(event.value.flags().format)
    ));
    ui.label(if event.value.id().is_extended() {
        "Extended identifier"
    } else {
        "Standard identifier"
    });
    ui.label(format!(
        "DLC {} · {} payload bytes",
        event.value.dlc(),
        event.value.data_len()
    ));
    ui.label(format!(
        "Remote: {} · Bit rate switch: {}",
        event.value.flags().remote,
        event.value.flags().bit_rate_switch
    ));
    for line in event.value.data().chunks(8) {
        ui.monospace(payload(line));
    }
}

struct App {
    layout: Layout<Panel>,
    trace: Trace,
    output: Arc<Mutex<Snapshot>>,
    frozen: Option<Snapshot>,
    capture: Option<Capture>,
    error: Option<String>,
    smoke: bool,
    smoke_stopped: bool,
    preview: bool,
    preview_ready: bool,
}

impl App {
    fn new(smoke: bool, preview_mode: Option<TraceMode>) -> Self {
        let mut app = Self {
            layout: default_layout(),
            trace: Trace {
                mode: preview_mode.unwrap_or_default(),
                ..Trace::default()
            },
            output: Arc::new(Mutex::new(Snapshot::default())),
            frozen: None,
            capture: None,
            error: None,
            smoke,
            smoke_stopped: false,
            preview: preview_mode.is_some(),
            preview_ready: false,
        };
        if smoke || preview_mode.is_some() {
            app.start();
        }
        app
    }

    fn start(&mut self) {
        self.output = Arc::new(Mutex::new(Snapshot::default()));
        self.trace.selected = None;
        self.frozen = None;
        self.error = None;
        match Capture::start(Arc::clone(&self.output)) {
            Ok(capture) => self.capture = Some(capture),
            Err(error) => self.error = Some(format!("Unable to start capture: {error}")),
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.capture.as_ref().is_some_and(Capture::is_finished) {
            self.capture = None;
        }
        let snapshot = self.output.lock().expect("trace snapshot").clone();
        let preview_frame = self.preview && !self.preview_ready && snapshot.rows.len() >= 16;
        if preview_frame {
            if let Some(capture) = &mut self.capture {
                capture.stop();
            } else {
                self.trace.selected = snapshot
                    .rows
                    .iter()
                    .rev()
                    .find(|row| row.value.flags().format == CanFormat::Fd)
                    .copied();
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.heading("CANexus Studio");
            ui.separator();
            ui.label("Virtual CAN / CAN FD");
            if ui
                .add_enabled(self.capture.is_none(), egui::Button::new("Start"))
                .clicked()
            {
                self.start();
            }
            if let Some(capture) = &mut self.capture {
                if ui
                    .add_enabled(!capture.is_stopping(), egui::Button::new("Stop"))
                    .clicked()
                {
                    capture.stop();
                }
            }
            if ui
                .button(if self.frozen.is_some() {
                    "Resume view"
                } else {
                    "Freeze view"
                })
                .clicked()
            {
                self.frozen = self.frozen.is_none().then(|| snapshot.clone());
            }
            if ui.button("Reset panels").clicked() {
                self.layout = default_layout();
            }
            let mut theme = ui.options(|options| options.theme_preference);
            ui.selectable_value(&mut theme, egui::ThemePreference::System, "System theme");
            ui.selectable_value(&mut theme, egui::ThemePreference::Dark, "Dark theme");
            ui.selectable_value(&mut theme, egui::ThemePreference::Light, "Light theme");
            ui.ctx().set_theme(theme);
        });
        ui.horizontal_wrapped(|ui| {
            let state = match &self.capture {
                Some(capture) if capture.is_stopping() => "Stopping",
                Some(_) => "Capturing",
                None => "Stopped",
            };
            ui.strong(state);
            ui.label(format!(
                "Accepted {}   RAM rejected {}   Queue lost {}   Trace evicted {}",
                snapshot.accepted, snapshot.rejected, snapshot.receiver_loss, snapshot.evicted
            ));
            if self.frozen.is_some() {
                ui.label("View frozen");
            }
        });
        if let Some(error) = self.error.as_ref().or(snapshot.error.as_ref()) {
            ui.label(error);
        }
        ui.separator();
        let style = DockStyle::from_ui(ui);
        let actions = DockArea::new(egui::Id::unique("analysis-workspace"))
            .show_content(
                ui,
                &self.layout,
                &style,
                &mut Panels {
                    snapshot: self.frozen.as_ref().unwrap_or(&snapshot),
                    trace: &mut self.trace,
                },
            )
            .actions;
        if let Err(error) = self.layout.apply_all(actions, |_| Default::default()) {
            self.error = Some(format!("{error:?}"));
        }
        if self.capture.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
        if preview_frame && self.capture.is_none() {
            self.preview_ready = true;
            ui.ctx().request_repaint();
            eprintln!("CANexus Studio preview ready");
        }
        if self.smoke {
            assert!(self.error.is_none() && snapshot.error.is_none());
            if !self.smoke_stopped
                && snapshot
                    .rows
                    .iter()
                    .any(|row| row.value.flags().format == CanFormat::Fd)
            {
                self.capture.as_mut().expect("capture running").stop();
                self.smoke_stopped = true;
            }
            if self.smoke_stopped && self.capture.is_none() {
                assert!(snapshot
                    .rows
                    .iter()
                    .any(|row| row.value.flags().format == CanFormat::Classic));
                assert!(snapshot.rows.len() <= ROW_LIMIT);
                assert_eq!(snapshot.accepted, snapshot.rows.len() as u64);
                println!(
                    "Opened CANexus, captured Classic and FD, rendered live trace and stopped."
                );
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

fn default_layout() -> Layout<Panel> {
    let tabs = |panel| Node::Tabs {
        panels: vec![panel],
        active: 0,
    };
    Layout {
        root: Some(Node::Split {
            axis: SplitAxis::Horizontal,
            size: SplitSize::Ratio(0.73),
            first: Box::new(tabs(Panel::Trace)),
            second: Box::new(tabs(Panel::Inspector)),
        }),
        floating: Vec::new(),
    }
}

fn configure_theme(ctx: &egui::Context) {
    let color = egui::Color32::from_rgb;
    // Dark palette from docs/design/tokens.json.
    let mut dark = egui::Visuals::dark();
    dark.panel_fill = color(11, 18, 26);
    dark.window_fill = color(16, 28, 39);
    dark.faint_bg_color = color(21, 37, 50);
    dark.extreme_bg_color = color(16, 28, 39);
    dark.widgets.inactive.weak_bg_fill = color(21, 37, 50);
    dark.widgets.hovered.weak_bg_fill = color(29, 51, 66);
    dark.selection.bg_fill = color(29, 51, 66);
    dark.selection.stroke.color = color(37, 211, 191);
    ctx.set_visuals_of(egui::Theme::Dark, dark);
}

fn main() -> eframe::Result {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let smoke = args.iter().any(|arg| arg == "--smoke");
    let preview_mode = if smoke {
        None
    } else {
        args.iter().find_map(|arg| match arg.as_str() {
            "--preview" => Some(TraceMode::Chronological),
            "--preview-fixed" => Some(TraceMode::Fixed),
            _ => None,
        })
    };
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1260.0, 760.0])
            .with_min_inner_size([740.0, 420.0]),
        ..Default::default()
    };
    configure_renderer(&mut options);
    eframe::run_native(
        "CANexus Studio",
        options,
        Box::new(move |creation| {
            configure_theme(&creation.egui_ctx);
            if preview_mode.is_some() {
                creation.egui_ctx.set_theme(egui::Theme::Dark);
            }
            Ok(Box::new(App::new(smoke, preview_mode)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        event::RawEventId,
        time::{ClockDomainId, TimestampResolution},
        virtual_can::{fixtures, VirtualCanAdapter},
        SourceId,
    };

    fn captured_fixture() -> Snapshot {
        let fixture = fixtures::mixed_classic_fd();
        let mut adapter = VirtualCanAdapter::new(
            SourceId::new(1),
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            &fixture,
        )
        .unwrap();
        adapter.start().unwrap();
        adapter.advance_to(25).unwrap();
        let rows = std::iter::from_fn(|| adapter.next_due().unwrap()).collect();
        Snapshot {
            rows,
            ..Snapshot::default()
        }
    }

    #[test]
    fn trace_filters_and_sorts_captured_rows() {
        let snapshot = captured_fixture();
        let mut trace = Trace {
            id: "0X1ABCDE".into(),
            ..Trace::default()
        };
        assert_eq!(
            trace.rows(&snapshot).unwrap()[0].event.id,
            RawEventId {
                source: SourceId::new(1),
                sequence: 1
            }
        );
        trace.id = "bogus".into();
        assert!(trace.rows(&snapshot).is_err());
        trace.id.clear();
        trace.sort = Column::Id;
        trace.descending = true;
        trace.format = Some(CanFormat::Classic);
        assert_eq!(
            trace
                .rows(&snapshot)
                .unwrap()
                .iter()
                .map(|row| row.event.id.sequence)
                .collect::<Vec<_>>(),
            [2, 0, 3]
        );
    }

    #[test]
    fn fixed_overwrite_preserves_tied_order_and_updates_inspector_without_rendering_trace() {
        let snapshot = captured_fixture();
        let selected = snapshot.rows[0];
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            sort: Column::Format,
            selected: Some(selected),
            ..Trace::default()
        };
        let before: Vec<_> = trace
            .rows(&snapshot)
            .unwrap()
            .iter()
            .map(|row| row.first_sequence)
            .collect();
        let mut overwrite = selected;
        overwrite.id.sequence = 4;
        let updated = Snapshot {
            rows: snapshot.rows.iter().copied().chain([overwrite]).collect(),
            ..snapshot
        };
        let after: Vec<_> = trace
            .rows(&updated)
            .unwrap()
            .iter()
            .map(|row| row.first_sequence)
            .collect();
        assert_eq!(before, after);
        assert_eq!(trace.inspected_frame(&updated), Some(&overwrite));
        trace.mode = TraceMode::Chronological;
        assert_eq!(trace.inspected_frame(&updated), Some(&selected));
    }
}
