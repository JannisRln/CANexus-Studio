//! Signal generator editor inside the shared Send panel (DEV-014).
//!
//! Preview compilation runs on a bounded, single-flight background worker.
//! The immutable result is sent through the ordinary row start command,
//! never a separate scheduler or hardware route.

mod chart;
use super::{components, ButtonKind, StatusKind};
use crate::toolbar_icons::ToolbarIcon;
use std::{
    num::NonZeroU32,
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

use canexus_core::{
    event::ChannelId,
    transmit::generator::{
        CompiledGenerator, GeneratorRun, GeneratorTarget, SignalAction, SignalState, SignalTiming,
        SignalWaveform, Waveform, MAX_GENERATOR_SIGNALS, MAX_GENERATOR_SLOTS,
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
    slots: u32,
    cycles: u32,
    continuous: bool,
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
            slots: 100,
            cycles: 1,
            continuous: false,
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
        let suffix = if self.unit.is_empty() {
            String::new()
        } else {
            format!(" {}", self.unit)
        };
        if fields.is_none() {
            ui.label(format!(
                "Enter {slots} values separated by commas or spaces."
            ));
            changed |= ui
                .add(
                    egui::TextEdit::multiline(&mut self.samples)
                        .desired_rows(2)
                        .desired_width(ui.available_width())
                        .char_limit(65536),
                )
                .changed();
        }
        egui::Grid::new("parameters").num_columns(2).show(ui, |ui| {
            if let Some((first, second)) = fields {
                changed |= components::numeric_field(
                    ui,
                    first,
                    egui::DragValue::new(&mut self.a).speed(0.1).suffix(&suffix),
                )
                .changed();
                ui.end_row();
                if let Some(label) = second {
                    changed |= components::numeric_field(
                        ui,
                        label,
                        egui::DragValue::new(&mut self.b).speed(0.1).suffix(&suffix),
                    )
                    .changed();
                    ui.end_row();
                }
            }
            if matches!(self.kind, Kind::Step | Kind::Square) {
                let (label, max) = if self.kind == Kind::Step {
                    ("Step slot", slots - 1)
                } else {
                    ("High slots", slots)
                };
                changed |= components::numeric_field(
                    ui,
                    label,
                    egui::DragValue::new(&mut self.at).range(0..=max),
                )
                .changed();
                ui.end_row();
            }
            if self.kind != Kind::Constant {
                changed |= components::numeric_field(
                    ui,
                    "Phase advance",
                    egui::DragValue::new(&mut self.phase)
                        .range(0..=slots - 1)
                        .suffix(" slots"),
                )
                .changed();
                ui.end_row();
            }
        });
        changed
    }
}

type PreviewResult = Result<CompiledGenerator, String>;

/// Configuration is retained only for live Send rows. Compiled frames and
/// runtime permissions are never cached with a draft.
struct Draft {
    waves: Vec<WaveEdit>,
    period_ms: u64,
    delay_ms: u64,
    preview_signal: usize,
    preview_slot: usize,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            waves: Vec::new(),
            period_ms: 10,
            delay_ms: 0,
            preview_signal: 0,
            preview_slot: 0,
        }
    }
}

#[derive(Default)]
pub(super) struct GeneratorPanel {
    selected: Option<RowId>,
    source: Option<SendRow>,
    draft: Draft,
    saved: std::collections::BTreeMap<RowId, (SendRow, Draft)>,
    due: f64,
    revision: u64,
    pending: Option<(u64, mpsc::Receiver<PreviewResult>)>,
    preview: Option<CompiledGenerator>,
    error: Option<String>,
}

impl GeneratorPanel {
    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.preview = None;
        self.error = None;
    }

    fn bind(&mut self, row: Option<&SendRow>) {
        if self.source.as_ref() == row {
            return;
        }
        self.invalidate();
        self.due = 0.0;
        if let Some(previous) = self.source.take() {
            if !self.draft.waves.is_empty() {
                self.saved
                    .insert(previous.id, (previous, std::mem::take(&mut self.draft)));
            }
        }
        self.source = row.cloned();
        if let Some(row) = row {
            if let Some((old, draft)) = self.saved.remove(&row.id) {
                if old.dbc == row.dbc {
                    self.draft = draft;
                    return;
                }
            }
        }
        self.draft = Draft::default();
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
                self.draft.waves.push(WaveEdit::new(name, unit, value));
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
        let period = Duration::from_millis(self.draft.period_ms);
        let timings = self
            .draft
            .waves
            .iter()
            .map(|edit| SignalTiming {
                slots: edit.slots,
                cycles: NonZeroU32::new(if edit.continuous { 0 } else { edit.cycles }),
            })
            .collect::<Vec<_>>();
        let waveforms = self
            .draft
            .waves
            .iter()
            .map(|edit| {
                let wave = edit.waveform()?;
                if let Waveform::Samples(values) = &wave.waveform {
                    if values.len() != edit.slots as usize {
                        return Err(format!(
                            "{} needs {} samples. Found {}.",
                            edit.name,
                            edit.slots,
                            values.len()
                        ));
                    }
                }
                Ok(wave)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (send, receive) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("signal-generator-preview".into())
            .spawn(move || {
                let result = CompiledGenerator::compile_tracks(
                    GeneratorTarget {
                        channel,
                        id,
                        flags,
                        message: &message,
                    },
                    period,
                    &waveforms,
                    &timings,
                )
                .map_err(|error| {
                    use canexus_core::transmit::generator::GeneratorError;
                    match error {
                        GeneratorError::OutOfRange {slot, signal} => format!("{signal} exceeds the DBC range at slot {slot}. Adjust the waveform values."),
                        GeneratorError::InvalidWaveform(name) => {
                            let wave = waveforms.iter().find(|wave| wave.name == name);
                            let reason = match wave.map(|wave| &wave.waveform) {
                                Some(Waveform::Ramp { .. }) => "Set at least two samples per cycle for a ramp.",
                                Some(Waveform::Sine { amplitude, .. }) if *amplitude < 0.0 => "Amplitude must be zero or greater.",
                                Some(Waveform::Triangle { low, high } | Waveform::Square { low, high, .. }) if low > high => "Low must not exceed High.",
                                _ => "Enter finite waveform values within the signal range.",
                            };
                            format!("{name} · {reason}")
                        }
                        GeneratorError::Encode {slot, error} => format!("Cannot encode slot {slot}. {error:?}"),
                        _ => format!("Cannot build preview. {error:?}"),
                    }
                });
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

    pub(super) fn select_initial(&mut self, row: Option<RowId>) {
        if self.selected.is_none() {
            self.select(row);
        }
    }

    pub(super) fn select(&mut self, row: Option<RowId>) {
        self.selected = row;
    }

    fn timing(&mut self, ui: &mut egui::Ui, index: usize) -> bool {
        ui.strong("Message timing");
        let mut changed = false;
        egui::Grid::new("timing").num_columns(2).show(ui, |ui| {
            changed |= components::numeric_field(
                ui,
                "Frame interval",
                egui::DragValue::new(&mut self.draft.period_ms)
                    .range(1..=MAX_PERIOD_MS)
                    .suffix(" ms"),
            )
            .changed();
            ui.end_row();
            components::numeric_field(
                ui,
                "Start delay",
                egui::DragValue::new(&mut self.draft.delay_ms)
                    .range(0..=MAX_DELAY_MS)
                    .suffix(" ms"),
            );
            ui.end_row();
        });
        ui.separator();
        let wave = &mut self.draft.waves[index];
        ui.strong(format!("{} · signal timing", wave.name));
        egui::Grid::new(("track-timing", index))
            .num_columns(2)
            .show(ui, |ui| {
                changed |= components::numeric_field(
                    ui,
                    "Samples / cycle",
                    egui::DragValue::new(&mut wave.slots).range(1..=MAX_GENERATOR_SLOTS),
                )
                .changed();
                ui.end_row();
                let repeat = ui.label("Cycles");
                ui.horizontal(|ui| {
                    changed |= ui
                        .add_enabled(
                            !wave.continuous,
                            egui::DragValue::new(&mut wave.cycles).range(1..=u32::MAX),
                        )
                        .labelled_by(repeat.id)
                        .changed();
                    changed |= ui.checkbox(&mut wave.continuous, "Continuous").changed();
                });
                ui.end_row();
            });
        match self.summary() {
            Ok(summary) => {
                ui.monospace(summary);
            }
            Err(reason) => {
                ui.colored_label(ui.visuals().error_fg_color, reason);
            }
        }
        changed
    }

    fn summary(&self) -> Result<String, &'static str> {
        let Some(wave) = self.draft.waves.get(self.draft.preview_signal) else {
            return Err("Set at least one active signal in the Send list.");
        };
        run_summary(
            self.draft.period_ms,
            wave.slots,
            self.cycle_count(self.draft.preview_signal),
            self.draft.delay_ms,
        )
    }

    fn cycle_count(&self, index: usize) -> u32 {
        if self.draft.waves[index].continuous {
            0
        } else {
            self.draft.waves[index].cycles
        }
    }

    fn editor(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = self.timing(ui, self.draft.preview_signal);
        ui.strong("Waveform");
        let index = &mut self.draft.preview_signal;
        let wave = &mut self.draft.waves[*index];
        if let Some(def) = self
            .source
            .as_ref()
            .and_then(|row| row.dbc.as_ref())
            .and_then(|dbc| {
                dbc.message
                    .signals
                    .iter()
                    .find(|signal| signal.name == wave.name)
            })
        {
            if def.minimum != 0.0 || def.maximum != 0.0 {
                ui.weak(format!(
                    "DBC range  {} … {} {}",
                    def.minimum, def.maximum, wave.unit
                ));
            }
        }
        let slots = wave.slots;
        changed |= ui.push_id(*index, |ui| wave.show(ui, slots)).inner;
        changed
    }

    fn preview_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Cycle preview");
            ui.weak("All signals · longest cycle");
        });
        if let Some(error) = &self.error {
            components::status(ui, StatusKind::Error, error);
            return;
        }
        let Some(program) = &self.preview else {
            ui.spinner();
            ui.label("Validating samples…");
            return;
        };
        chart::show(
            ui,
            program,
            self.draft.preview_signal,
            &mut self.draft.preview_slot,
        );
        if let Some(sample) = program.sample(self.draft.preview_slot) {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.strong("Payload");
                ui.monospace(format!(
                    "DLC {} · {} bytes",
                    sample.frame.dlc(),
                    sample.frame.data_len()
                ));
                if components::icon_button(
                    ui,
                    ButtonKind::Quiet,
                    ToolbarIcon::Copy,
                    "Copy hex",
                    true,
                )
                .clicked()
                {
                    ui.ctx().copy_text(hex(sample.frame.data()));
                }
            });
            ui.monospace(hex(sample.frame.data()));
            ui.collapsing("All signal values", |ui| {
                for (signal, value) in program.signals().iter().zip(sample.values) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(&signal.name);
                        ui.monospace(format!("{value} {}", signal.unit));
                    });
                }
            });
        }
    }

    // Only the latest draft may become startable. A pending compile finishes
    // normally and poll_preview discards its result if the revision changed.
    fn update_preview(&mut self, ui: &egui::Ui, changed: bool) {
        let now = ui.input(|input| input.time);
        if changed {
            for wave in &mut self.draft.waves {
                wave.phase = wave.phase.min(wave.slots - 1);
                wave.at = wave.at.min(if wave.kind == Kind::Step {
                    wave.slots - 1
                } else {
                    wave.slots
                });
            }
            self.invalidate();
            self.due = now + 0.15;
        }
        if self.pending.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(40));
        } else if self.preview.is_none() && self.error.is_none() {
            if now < self.due {
                ui.ctx()
                    .request_repaint_after(Duration::from_secs_f64(self.due - now));
            } else if let Err(error) = self.begin_preview() {
                self.error = Some(error);
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(40));
            }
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
        self.saved
            .retain(|id, _| rows.iter().any(|row| row.id == *id));
        let Some(first) = rows.iter().find(|row| row.dbc.is_some()) else {
            self.bind(None);
            ui.strong("Choose a DBC message");
            ui.label("Use Add DBC message above to create a signal generator. Preview works without a measurement.");
            return None;
        };
        if !rows
            .iter()
            .any(|r| r.dbc.is_some() && self.selected == Some(r.id))
        {
            self.selected = Some(first.id);
        }
        let label =
            |row: &SendRow| format!("{} · 0x{} · CAN {}", row.name, row.id_text, row.channel + 1);
        let selected = rows.iter().find(|r| self.selected == Some(r.id))?;
        egui::ComboBox::from_id_salt("generator-row")
            .width(ui.available_width().min(440.0))
            .truncate()
            .selected_text(label(selected))
            .show_ui(ui, |ui| {
                for row in rows.iter().filter(|row| row.dbc.is_some()) {
                    ui.selectable_value(&mut self.selected, Some(row.id), label(row));
                }
            });
        let row = rows.iter().find(|r| self.selected == Some(r.id))?;
        self.bind(Some(row));
        let current = binding_current(row, library);
        let active = status
            .active
            .iter()
            .find(|job| job.row == row.id && job.generator);
        let channel = active.map_or(row.channel, |job| job.channel);
        let problem = link.and_then(|link| link.target().channel_problem(channel));
        let running = status
            .rows
            .get(&row.id)
            .is_some_and(|s| s.state == RowState::Running);
        let reason = if !current {
            Some("DBC unavailable for this channel. Check the message in the Send list.")
        } else if !row.enabled {
            Some("Enable this row in the Send list.")
        } else if let Some(reason) = problem.as_deref() {
            Some(reason)
        } else if link.is_none() || !armed {
            Some("Start a measurement to send.")
        } else if running && active.is_none() {
            Some("Stop the existing Send job before starting this generator.")
        } else {
            None
        };
        if let Some(link) = link {
            match link.target() {
                crate::send_engine::TxTarget::Physical { channels } => {
                    if let Some(device) = channels.iter().find(|c| c.channel == channel) {
                        components::status(
                            ui,
                            StatusKind::Warning,
                            &format!(
                                "Live hardware · CAN {} · {} · Start and Resume transmit on the physical bus.",
                                channel + 1,
                                device.label
                            ),
                        );
                    }
                }
                crate::send_engine::TxTarget::Virtual => {
                    ui.label(format!("Virtual CAN {}", channel + 1));
                }
            }
        }
        let mut command = None;
        let mut start = false;
        let mut selected_only = false;
        let invalid = self.draft.waves.iter().enumerate().find_map(|(i, w)| {
            run_summary(
                self.draft.period_ms,
                w.slots,
                self.cycle_count(i),
                self.draft.delay_ms,
            )
            .err()
            .map(|error| format!("{} · {error}", w.name))
        });
        if let Some(error) = &invalid {
            components::status(ui, StatusKind::Error, error);
        }
        ui.horizontal_wrapped(|ui| {
            if let Some(job) = active {
                let advancing = job.signals.is_empty()
                    || job.signals.iter().any(|s| s.state == SignalState::Running);
                let state = if job.paused {
                    "Paused"
                } else if advancing {
                    "Running"
                } else {
                    "Signals paused"
                };
                ui.strong(format!("{state} · #{}", job.id));
                if job.paused {
                    if components::icon_button(
                        ui,
                        ButtonKind::Primary,
                        ToolbarIcon::Resume,
                        "Resume",
                        reason.is_none(),
                    )
                    .clicked()
                    {
                        command = Some(TxCommand::ResumeGenerator(row.id, job.id));
                    }
                } else if components::icon_button(
                    ui,
                    ButtonKind::Secondary,
                    ToolbarIcon::Freeze,
                    "Pause",
                    link.is_some() && advancing,
                )
                .clicked()
                {
                    command = Some(TxCommand::PauseGenerator(row.id, job.id));
                }
                if components::icon_button(
                    ui,
                    ButtonKind::Destructive,
                    ToolbarIcon::Stop,
                    "Stop",
                    link.is_some(),
                )
                .clicked()
                {
                    command = Some(TxCommand::Stop(row.id));
                }
            } else {
                let ready = reason.is_none() && self.preview.is_some() && invalid.is_none();
                start = components::icon_button(
                    ui,
                    ButtonKind::Primary,
                    ToolbarIcon::Start,
                    "Start all",
                    ready,
                )
                .clicked();
                if let Some(wave) = self.draft.waves.get(self.draft.preview_signal) {
                    selected_only = components::icon_button(
                        ui,
                        ButtonKind::Secondary,
                        ToolbarIcon::Start,
                        "Start selected",
                        ready,
                    )
                    .on_hover_text(format!(
                        "Start {}. Other signals hold their first programmed value.",
                        wave.name
                    ))
                    .clicked();
                }
            }
            if let Some(reason) = reason {
                ui.weak(reason);
            }
            if let Some(s) = status.rows.get(&row.id) {
                if active.is_none() {
                    ui.label(format!("{:?}", s.state));
                }
                ui.monospace(format!(
                    "{} requested · {} confirmed · {} late · {} skipped · {} failed",
                    s.requested, s.confirmed, s.late, s.missed, s.failed
                ));
            }
        });
        if let Some(error) = status.rows.get(&row.id).and_then(|s| s.error.as_ref()) {
            components::status(ui, StatusKind::Error, error);
        }
        if let Some(job) = active {
            ui.weak("Live signals · edits apply on the next message start.");
            for (index, signal) in job.signals.iter().enumerate() {
                ui.push_id((job.id, index), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(&signal.name);
                        ui.monospace(format!("{:?} · slot {}", signal.state, signal.slot));
                        let (label, action) = match signal.state {
                            SignalState::Stopped | SignalState::Completed => {
                                ("Start", SignalAction::Start)
                            }
                            SignalState::Running => ("Pause", SignalAction::Pause),
                            SignalState::Paused => ("Resume", SignalAction::Resume),
                        };
                        let enabled = if action == SignalAction::Pause {
                            link.is_some()
                        } else {
                            reason.is_none() && !job.paused
                        };
                        if components::button(ui, ButtonKind::Secondary, label, enabled).clicked() {
                            command =
                                Some(TxCommand::GeneratorSignal(row.id, job.id, index, action));
                        }
                        if signal.state != SignalState::Stopped
                            && components::button(ui, ButtonKind::Quiet, "Stop", link.is_some())
                                .clicked()
                        {
                            command = Some(TxCommand::GeneratorSignal(
                                row.id,
                                job.id,
                                index,
                                SignalAction::Stop,
                            ));
                        }
                    });
                });
            }
            ui.weak("Pause holds the last sample. Stop resets the signal to its first sample.");
        } else if self.draft.waves.len() > 1 {
            ui.weak("Start selected holds the other signals at their first programmed values.");
        }
        ui.separator();
        if self.draft.waves.is_empty() {
            ui.label(
                self.error
                    .as_deref()
                    .unwrap_or("Set active signals in the Send list."),
            );
            return command;
        }
        if !current {
            self.preview = None;
            return command;
        }
        ui.horizontal_wrapped(|ui| {
            ui.strong("Edit signal");
            let index = &mut self.draft.preview_signal;
            let name = &self.draft.waves[*index].name;
            egui::ComboBox::from_id_salt("edit-signal")
                .width(ui.available_width().clamp(120.0, 360.0))
                .truncate()
                .selected_text(format!(
                    "{} / {}   {}",
                    *index + 1,
                    self.draft.waves.len(),
                    name
                ))
                .show_ui(ui, |ui| {
                    for (i, wave) in self.draft.waves.iter().enumerate() {
                        ui.selectable_value(
                            index,
                            i,
                            format!(
                                "{} · {} · {} ms",
                                wave.name,
                                wave.kind.label(),
                                u64::from(wave.slots) * self.draft.period_ms
                            ),
                        );
                    }
                });
        });
        let layout = |editor: &mut Self, ui: &mut egui::Ui| {
            let changed = editor.editor(ui);
            editor.update_preview(ui, changed);
        };
        if ui.available_width() >= 660.0 {
            ui.columns(2, |cols| {
                layout(self, &mut cols[0]);
                self.preview_ui(&mut cols[1]);
            });
        } else {
            layout(self, ui);
            ui.separator();
            self.preview_ui(ui);
        }
        // Committing a focused value can invalidate the preview on the same
        // frame as the click. Only send the validated, still-visible draft.
        if (start || selected_only) && self.summary().is_ok() {
            let program = self.preview.clone()?;
            let program = if selected_only {
                program.only_signal(self.draft.preview_signal).ok()?
            } else {
                program
            };
            return Some(TxCommand::Start {
                row: row.id,
                job: RowJob::Generator {
                    program,
                    run: GeneratorRun {
                        initial_delay: Duration::from_millis(self.draft.delay_ms),
                        cycles: None,
                    },
                },
            });
        }
        command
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
    let total = duration_ms + delay_ms;
    Ok(format!("{count} samples · {total} ms total"))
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
        assert!(run_summary(10, 100, 3, 5).unwrap().contains("3005 ms"));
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
    #[test]
    fn switching_messages_keeps_each_draft_but_never_reuses_a_compiled_run() {
        let entry = import_text(
            DbcLibrary::default().allocate_id(),
            "demo".into(),
            None,
            DEMO_DBC,
            false,
        )
        .unwrap();
        let message = &entry.messages[0];
        let mut first = SendRow::from_dbc(
            1,
            DbcBinding::new("demo".into(), message.can_id, Arc::clone(&message.message)),
        );
        let second = first.duplicate(2);
        let mut panel = GeneratorPanel::default();
        panel.bind(Some(&first));
        panel.draft.waves[0].slots = 15;
        panel.draft.waves[0].continuous = true;
        panel.draft.waves[0].kind = Kind::Samples;
        panel.draft.waves[0].samples = "1, 2".into();
        assert!(panel.begin_preview().unwrap_err().contains("15 samples"));
        panel.bind(Some(&second));
        assert_eq!(panel.draft.waves[0].slots, 100);
        assert_eq!(panel.cycle_count(0), 1);
        first.enabled = false;
        panel.bind(Some(&first));
        assert_eq!(panel.draft.waves[0].slots, 15);
        assert_eq!(panel.cycle_count(0), 0);
        assert_eq!(panel.draft.waves[0].samples, "1, 2");
        assert!(panel.preview.is_none());
        assert!(panel.error.is_none());
        first.dbc.as_mut().unwrap().values[0].1 = 4.0;
        panel.bind(Some(&first));
        assert_eq!(panel.draft.waves[0].kind, Kind::Constant);
        assert_eq!(panel.draft.waves[0].a, 4.0);
    }

    #[test]
    fn generator_layout_supports_compact_and_wide_offline_previews() {
        use crate::design_system::{self, Density};
        let mut library = DbcLibrary::default();
        let entry =
            import_text(library.allocate_id(), "demo".into(), None, DEMO_DBC, false).unwrap();
        let message = &entry.messages[0];
        let row = SendRow::from_dbc(
            1,
            DbcBinding::new("demo".into(), message.can_id, Arc::clone(&message.message)),
        );
        library.add(entry, ChannelScope::All).unwrap();
        let mut panel = GeneratorPanel::default();
        panel.bind(Some(&row));
        panel.draft.waves[0].kind = Kind::Sine;
        panel.draft.waves[0].a = 55.0;
        panel.draft.waves[0].b = 35.0;
        panel.begin_preview().unwrap();
        let (_, rx) = panel.pending.take().unwrap();
        panel.preview = Some(rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap());
        panel.draft.preview_slot = 25;
        for (width, theme, density) in [
            (340, egui::Theme::Light, Density::Comfortable),
            (820, egui::Theme::Dark, Density::Compact),
        ] {
            let ctx = egui::Context::default();
            design_system::configure_theme(&ctx);
            ctx.set_theme(theme);
            design_system::configure_density(&ctx, density);
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width as f32, 900.0),
                    )),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                        design_system::native_scope(ui, |ui| {
                            let available = ui.available_width();
                            assert!(panel
                                .show(
                                    ui,
                                    None,
                                    &library,
                                    std::slice::from_ref(&row),
                                    false,
                                    &TxStatus::default()
                                )
                                .is_none());
                            assert!(
                                ui.min_rect().width() <= available + 1.0,
                                "width {} exceeded {available}",
                                ui.min_rect().width()
                            );
                        });
                    });
                });
                output.textures_delta.clear();
            }
            assert!(panel.preview.is_some());
            assert_eq!(panel.draft.preview_slot, 25);
        }
    }
}
