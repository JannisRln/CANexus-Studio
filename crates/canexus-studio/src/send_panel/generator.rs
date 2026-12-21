//! Signal generator editor inside the shared Send panel (DEV-014).
//!
//! Preview compilation runs on a bounded, single-flight background worker.
//! The immutable result is sent through the ordinary row start command,
//! never a separate scheduler or hardware route.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::{
    num::NonZeroU32,
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

use canexus_core::{
    event::ChannelId,
    transmit::generator::{
        CompiledGenerator, GeneratorRun, GeneratorTarget, SignalWaveform, Waveform,
        MAX_GENERATOR_SIGNALS, MAX_GENERATOR_SLOTS,
    },
};
use eframe::egui;

use crate::{
    capture::TxLink,
    dbc_library::DbcLibrary,
    diagnostics::hex,
    send_engine::{RowId, RowJob, RowState, TxCommand, TxStatus},
    send_model::{active_values, SendRow, MAX_DELAY_MS, MAX_PERIOD_MS},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Constant,
    Step,
    Ramp,
    Sine,
    Triangle,
    Square,
    Samples,
}

impl Kind {
    const ALL: [Self; 7] = [
        Self::Constant,
        Self::Step,
        Self::Ramp,
        Self::Sine,
        Self::Triangle,
        Self::Square,
        Self::Samples,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Constant => "Constant",
            Self::Step => "Step",
            Self::Ramp => "Ramp",
            Self::Sine => "Sine",
            Self::Triangle => "Triangle",
            Self::Square => "Square",
            Self::Samples => "Samples",
        }
    }
}

struct WaveEdit {
    name: String,
    unit: String,
    kind: Kind,
    a: f64,
    b: f64,
    at: u32,
    phase: u32,
    samples: String,
}

impl WaveEdit {
    fn new(name: String, unit: String, value: f64) -> Self {
        Self {
            name,
            unit,
            kind: Kind::Constant,
            a: value,
            b: value,
            at: 1,
            phase: 0,
            samples: value.to_string(),
        }
    }

    fn waveform(&self) -> Result<SignalWaveform, String> {
        let waveform = match self.kind {
            Kind::Constant => Waveform::Constant(self.a),
            Kind::Step => Waveform::Step {
                before: self.a,
                after: self.b,
                at_slot: self.at,
            },
            Kind::Ramp => Waveform::Ramp {
                start: self.a,
                end: self.b,
            },
            Kind::Sine => Waveform::Sine {
                offset: self.a,
                amplitude: self.b,
            },
            Kind::Triangle => Waveform::Triangle {
                low: self.a,
                high: self.b,
            },
            Kind::Square => Waveform::Square {
                low: self.a,
                high: self.b,
                high_slots: self.at,
            },
            Kind::Samples => {
                let mut values = Vec::new();
                for token in self
                    .samples
                    .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                    .filter(|part| !part.is_empty())
                {
                    if values.len() >= MAX_GENERATOR_SLOTS as usize {
                        return Err("Too many samples".into());
                    }
                    values.push(
                        token
                            .parse::<f64>()
                            .map_err(|_| format!("Invalid sample for {}: {token}", self.name))?,
                    );
                }
                Waveform::Samples(values)
            }
        };
        Ok(SignalWaveform {
            name: self.name.clone(),
            waveform,
            phase_slots: self.phase,
        })
    }

    fn show(&mut self, ui: &mut egui::Ui, slots: u32) -> bool {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("{} [{}]", self.name, self.unit));
            egui::ComboBox::from_id_salt("kind")
                .selected_text(self.kind.label())
                .show_ui(ui, |ui| {
                    for kind in Kind::ALL {
                        changed |= ui
                            .selectable_value(&mut self.kind, kind, kind.label())
                            .changed();
                    }
                });
            let fields = match self.kind {
                Kind::Constant => Some(("Value", None)),
                Kind::Step => Some(("Before", Some("After"))),
                Kind::Ramp => Some(("Start", Some("End"))),
                Kind::Sine => Some(("Offset", Some("Amplitude"))),
                Kind::Triangle | Kind::Square => Some(("Low", Some("High"))),
                Kind::Samples => None,
            };
            if let Some((first, second)) = fields {
                ui.label(first);
                changed |= ui
                    .add(egui::DragValue::new(&mut self.a).speed(0.1))
                    .changed();
                if let Some(second) = second {
                    ui.label(second);
                    changed |= ui
                        .add(egui::DragValue::new(&mut self.b).speed(0.1))
                        .changed();
                }
            } else {
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut self.samples)
                            .char_limit(65536)
                            .hint_text("Comma- or space-separated samples"),
                    )
                    .changed();
            }
            if matches!(self.kind, Kind::Step | Kind::Square) {
                ui.label(if self.kind == Kind::Step {
                    "Step slot"
                } else {
                    "High slots"
                });
                let max = if self.kind == Kind::Step {
                    slots - 1
                } else {
                    slots
                };
                changed |= ui
                    .add(egui::DragValue::new(&mut self.at).range(0..=max))
                    .changed();
            }
            ui.label("Phase slots");
            changed |= ui
                .add(egui::DragValue::new(&mut self.phase).range(0..=slots - 1))
                .changed();
        });
        changed
    }
}

type PreviewResult = Result<CompiledGenerator, String>;

/// Session-independent editor. It never stores or restores TX authorization.
pub(super) struct GeneratorPanel {
    selected: Option<RowId>,
    source: Option<SendRow>,
    waves: Vec<WaveEdit>,
    period_ms: u64,
    slots: u32,
    cycles: u32,
    delay_ms: u64,
    revision: u64,
    pending: Option<(u64, mpsc::Receiver<PreviewResult>)>,
    preview: Option<CompiledGenerator>,
    preview_signal: usize,
    preview_slot: usize,
    error: Option<String>,
}

impl Default for GeneratorPanel {
    fn default() -> Self {
        Self {
            selected: None,
            source: None,
            waves: Vec::new(),
            period_ms: 10,
            slots: 100,
            cycles: 1,
            delay_ms: 0,
            revision: 0,
            pending: None,
            preview: None,
            preview_signal: 0,
            preview_slot: 0,
            error: None,
        }
    }
}

impl GeneratorPanel {
    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.preview = None;
        self.preview_signal = 0;
        self.preview_slot = 0;
        self.error = None;
    }

    fn bind(&mut self, row: Option<&SendRow>) {
        if self.source.as_ref() == row {
            return;
        }
        self.invalidate();
        self.source = row.cloned();
        self.waves.clear();
        if let Some(binding) = row.and_then(|row| row.dbc.as_ref()) {
            let values = active_values(&binding.message, &binding.values);
            if values.len() > MAX_GENERATOR_SIGNALS {
                self.error = Some("Too many active signals for one generator".into());
                return;
            }
            for (name, value) in values {
                let unit = binding
                    .message
                    .signals
                    .iter()
                    .find(|signal| signal.name == name)
                    .map_or_else(String::new, |signal| signal.unit.clone());
                self.waves.push(WaveEdit::new(name, unit, value));
            }
        }
    }

    fn begin_preview(&mut self) -> Result<(), String> {
        let row = self.source.as_ref().ok_or("Select a DBC row")?;
        let binding = row.dbc.as_ref().ok_or("Select a DBC row")?;
        let channel = ChannelId::new(row.channel);
        let id = binding.can_id;
        let message = Arc::clone(&binding.message);
        let flags = row.flags();
        let period = Duration::from_millis(self.period_ms);
        let slots = self.slots;
        let waveforms = self
            .waves
            .iter()
            .map(WaveEdit::waveform)
            .collect::<Result<Vec<_>, _>>()?;
        let (send, receive) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("signal-generator-preview".into())
            .spawn(move || {
                let result = CompiledGenerator::compile(
                    GeneratorTarget {
                        channel,
                        id,
                        flags,
                        message: &message,
                    },
                    period,
                    slots,
                    &waveforms,
                )
                .map_err(|error| format!("{error:?}"));
                let _ = send.send(result);
            })
            .map_err(|error| error.to_string())?;
        self.pending = Some((self.revision, receive));
        Ok(())
    }

    fn poll_preview(&mut self) {
        let Some((revision, receive)) = &self.pending else {
            return;
        };
        let revision = *revision;
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Preview worker stopped".into()),
        };
        self.pending = None;
        if revision != self.revision {
            return;
        }
        match result {
            Ok(program) => self.preview = Some(program),
            Err(error) => self.error = Some(error),
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        link: Option<&TxLink>,
        library: &DbcLibrary,
        rows: &[SendRow],
        armed: bool,
        status: &TxStatus,
    ) -> Option<TxCommand> {
        self.poll_preview();
        if self.pending.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        ui.collapsing("Signal generator", |ui| {
            ui.label("Select a DBC send row and build a preview. Preview does not transmit.");
            let label = rows
                .iter()
                .find(|row| Some(row.id) == self.selected && row.dbc.is_some())
                .map_or("Select DBC row", |row| row.name.as_str());
            egui::ComboBox::from_id_salt("generator-row")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for row in rows.iter().filter(|row| row.dbc.is_some()) {
                        ui.selectable_value(&mut self.selected, Some(row.id), &row.name);
                    }
                });
            let row = rows.iter().find(|row| Some(row.id) == self.selected && row.dbc.is_some());
            self.bind(row);
            let Some(row) = row else {
                if !rows.iter().any(|row| row.dbc.is_some()) {
                    ui.label("Add a DBC message to the Send list first.");
                }
                return None;
            };
            let current = binding_current(row, library);
            let mut changed = false;
            ui.horizontal_wrapped(|ui| {
                ui.label("Sample interval");
                changed |= ui.add(egui::DragValue::new(&mut self.period_ms)
                    .range(1..=MAX_PERIOD_MS).suffix(" ms")).changed();
                ui.label("Samples/cycle");
                changed |= ui.add(egui::DragValue::new(&mut self.slots)
                    .range(1..=MAX_GENERATOR_SLOTS)).changed();
                ui.label("Cycles (0 = continuous)");
                ui.add(egui::DragValue::new(&mut self.cycles));
                ui.label("Initial delay");
                ui.add(egui::DragValue::new(&mut self.delay_ms).range(0..=MAX_DELAY_MS).suffix(" ms"));
            });
            let timing = run_summary(self.period_ms, self.slots, self.cycles, self.delay_ms);
            match &timing {
                Ok(summary) => { ui.monospace(summary.as_str()); }
                Err(reason) => { ui.colored_label(ui.visuals().error_fg_color, *reason); }
            }
            for (index, wave) in self.waves.iter_mut().enumerate() {
                ui.push_id(index, |ui| {
                    changed |= wave.show(ui, self.slots);
                });
            }
            if changed {
                self.invalidate();
            }
            if !current {
                self.preview = None;
                ui.colored_label(ui.visuals().error_fg_color, "DBC binding changed, was disabled, or is outside this channel. Add the current DBC row again.");
            }
            if self.waves.is_empty() {
                ui.label("No usable active signals. Set the DBC multiplexor and active signals in the Send row.");
            }
            if ui.add_enabled(
                current && self.pending.is_none() && !self.waves.is_empty(),
                icon_button(ToolbarIcon::Reveal, "Build generator preview"),
            ).clicked() {
                self.invalidate();
                if let Err(error) = self.begin_preview() {
                    self.error = Some(error);
                }
            }
            if self.pending.is_some() {
                ui.label("Compiling preview…");
            }
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            if let Some(program) = &self.preview {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("{} validated samples", program.len()));
                    ui.label("Preview slot");
                    ui.add(egui::DragValue::new(&mut self.preview_slot).range(0..=program.len()-1));
                });
                preview_chart(ui, program, &mut self.preview_signal, &mut self.preview_slot);
                if let Some(sample) = program.sample(self.preview_slot) {
                    ui.label(format!("Offset {:.3} ms · DLC {} · {} bytes", sample.offset.as_secs_f64()*1000.0, sample.frame.dlc(), sample.frame.data_len()));
                    ui.monospace(hex(sample.frame.data()));
                    for (signal, value) in program.signals().iter().zip(sample.values) {
                        ui.label(format!("{}: {value:.6} {}", signal.name, signal.unit));
                    }
                }
            }
            let running = status.rows.get(&row.id).is_some_and(|s| s.state == RowState::Running);
            let active = status.active.iter().find(|job| job.row == row.id && job.generator);
            let channel = active.map_or(row.channel, |job| job.channel);
            let problem = link.and_then(|link| link.target().channel_problem(channel));
            let ready = armed && row.enabled && current && link.is_some() && problem.is_none();
            if let Some(reason) = problem {
                ui.colored_label(ui.visuals().error_fg_color, reason);
            } else if let Some(link) = link {
                match link.target() {
                    crate::send_engine::TxTarget::Physical { channels } => {
                        if let Some(device) = channels.iter().find(|c| c.channel == channel) {
                            ui.colored_label(ui.visuals().warn_fg_color, format!("Live hardware · CAN {} · {} · Start and Resume transmit on the physical bus.", channel + 1, device.label));
                        }
                    }
                    crate::send_engine::TxTarget::Virtual => {
                        ui.label(format!("Virtual CAN {}", channel + 1));
                    }
                }
            }
            let startable = ready && !running && active.is_none() && self.preview.is_some() && timing.is_ok();
            if let Some(job) = active {
                let state = if job.paused { "Paused" } else { "Running" };
                ui.strong(format!("{state} · generator #{}", job.id));
                ui.label("Edits apply on the next start. Resume continues the original pattern.");
            } else if self.preview.is_some() && !ready {
                ui.label("Enable the row and start a measurement with TX available on its channel.");
            }
            let mut command = None;
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(startable, icon_button(ToolbarIcon::Start, "Start generator")).clicked() {
                    if let Some(program) = &self.preview {
                        command = Some(TxCommand::Start {
                            row: row.id,
                            job: RowJob::Generator {
                                program: program.clone(),
                                run: GeneratorRun {
                                    initial_delay: Duration::from_millis(self.delay_ms),
                                    cycles: NonZeroU32::new(self.cycles),
                                },
                            },
                        });
                    }
                }
                if let Some(job) = active {
                    if job.paused {
                        if ui.add_enabled(ready, icon_button(ToolbarIcon::Resume, "Resume generator")).clicked() {
                            command = Some(TxCommand::ResumeGenerator(row.id, job.id));
                        }
                    } else if ui.add_enabled(link.is_some(), icon_button(ToolbarIcon::Freeze, "Pause generator")).clicked() {
                        command = Some(TxCommand::PauseGenerator(row.id, job.id));
                    }
                }
                if ui.add_enabled(link.is_some(), icon_button(ToolbarIcon::Stop, "Stop row")).clicked() {
                    command = Some(TxCommand::Stop(row.id));
                }
            });
            if let Some(status) = status.rows.get(&row.id) {
                if active.is_none() {
                    ui.label(format!("Row {:?}", status.state));
                }
                ui.monospace(format!("Requested {} · confirmed {} · late {} · skipped {} · failed {}", status.requested, status.confirmed, status.late, status.missed, status.failed));
                if let Some(error) = &status.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
            }
            command
        }).body_returned.flatten()
    }
}

/// A finite run includes the final sample's hold interval. The scheduler
/// separately validates the deadline against the current measurement clock.
fn run_summary(
    period_ms: u64,
    slots: u32,
    cycles: u32,
    delay_ms: u64,
) -> Result<String, &'static str> {
    let cycle_ms = period_ms * u64::from(slots);
    if cycles == 0 {
        return Ok(format!("{cycle_ms} ms/cycle · continuous"));
    }
    let count = slots
        .checked_mul(cycles)
        .ok_or("Too many samples. Reduce cycles or samples per cycle.")?;
    let duration_ms = period_ms * u64::from(count);
    if duration_ms + delay_ms > u64::MAX / 1_000_000 {
        return Err("Run exceeds the scheduler clock range. Reduce the interval or cycles.");
    }
    Ok(format!(
        "{cycle_ms} ms/cycle · {count} samples · {duration_ms} ms plus delay"
    ))
}

/// Plot one requested column from the validated cycle, never live TX results.
/// The keyboard-editable slot field and the chart share one cursor.
fn preview_chart(
    ui: &mut egui::Ui,
    program: &CompiledGenerator,
    column: &mut usize,
    slot: &mut usize,
) {
    let signals = program.signals();
    egui::ComboBox::from_id_salt("preview-signal")
        .selected_text(&signals[*column].name)
        .show_ui(ui, |ui| {
            for (i, signal) in signals.iter().enumerate() {
                ui.selectable_value(column, i, &signal.name);
            }
        });
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0), 80.0),
        egui::Sense::click_and_drag(),
    );
    let last = program.len() - 1;
    if let Some(pos) = response.interact_pointer_pos() {
        let fraction = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
        *slot = (fraction * last as f32).round() as usize;
    }
    if !ui.is_rect_visible(rect) {
        return;
    }
    let values = (0..program.len()).filter_map(|i| program.sample(i).map(|s| s.values[*column]));
    let (low, high) = values
        .clone()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), value| {
            (lo.min(value), hi.max(value))
        });
    let x = |i: usize| rect.left() + rect.width() * i as f32 / last.max(1) as f32;
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, ui.visuals().extreme_bg_color);
    painter.vline(
        x(*slot),
        rect.y_range(),
        egui::Stroke::new(1.0, ui.visuals().text_color()),
    );
    let stroke = egui::Stroke::new(1.5, ui.visuals().hyperlink_color);
    if low == high {
        painter.hline(rect.x_range(), rect.center().y, stroke);
    } else if (high - low).is_finite() {
        let points = values
            .enumerate()
            .map(|(i, value)| {
                let frac = ((value - low) / (high - low)) as f32;
                egui::pos2(x(i), rect.bottom() - 2.0 - frac * (rect.height() - 4.0))
            })
            .collect();
        painter.add(egui::Shape::line(points, stroke));
    }
    ui.monospace(format!(
        "Requested range {low} … {high} {}",
        signals[*column].unit
    ));
}

fn binding_current(row: &SendRow, library: &DbcLibrary) -> bool {
    let Some(binding) = &row.dbc else {
        return false;
    };
    library.slots().iter().any(|slot| {
        slot.enabled
            && slot.scope.applies_to(ChannelId::new(row.channel))
            && slot
                .entry
                .message(binding.can_id)
                .is_some_and(|message| Arc::ptr_eq(&message.message, &binding.message))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dbc_library::{import_text, ChannelScope, DEMO_DBC},
        send_model::DbcBinding,
    };

    #[test]
    fn run_summary_handles_continuous_and_rejects_counter_or_clock_overflow() {
        assert!(run_summary(10, 100, 0, 0).unwrap().contains("continuous"));
        assert!(run_summary(10, 100, 3, 5).unwrap().contains("3000 ms"));
        assert!(run_summary(1, 2, u32::MAX, 0).is_err());
        assert!(run_summary(MAX_PERIOD_MS, 1, u32::MAX, 0).is_err());
    }

    #[test]
    fn invalidation_discards_a_late_worker_result() {
        let mut panel = GeneratorPanel::default();
        let (send, receive) = mpsc::sync_channel(1);
        panel.pending = Some((panel.revision, receive));
        panel.invalidate();
        send.send(Err("obsolete error".to_owned())).unwrap();
        panel.poll_preview();
        assert!(panel.pending.is_none());
        assert!(panel.preview.is_none());
        assert!(panel.error.is_none());
    }

    #[test]
    fn sampled_input_is_parsed_and_invalid_text_is_reported() {
        let mut edit = WaveEdit::new("A".into(), "V".into(), 1.0);
        edit.kind = Kind::Samples;
        edit.samples = "1, 2; 3\n4".into();
        assert_eq!(
            edit.waveform().unwrap().waveform,
            Waveform::Samples(vec![1.0, 2.0, 3.0, 4.0])
        );
        edit.samples = "1, nope".into();
        assert!(edit.waveform().is_err());
    }

    #[test]
    fn removed_or_disabled_dbc_cannot_start_a_prepared_pattern() {
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        let entry = import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap();
        let message = &entry.messages[0];
        let row = SendRow::from_dbc(
            1,
            DbcBinding::new("demo".into(), message.can_id, Arc::clone(&message.message)),
        );
        library.add(entry, ChannelScope::All).unwrap();
        assert!(binding_current(&row, &library));
        library.set_enabled(id, false);
        assert!(!binding_current(&row, &library));
        library.remove(id);
        assert!(!binding_current(&row, &library));
    }
}
