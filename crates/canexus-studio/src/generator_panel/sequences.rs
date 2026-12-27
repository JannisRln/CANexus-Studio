//! Sequences of generator widgets: which run belongs to which saved sequence,
//! and their editor (DEV-012, REQ-TX-001/004/021/024).
//!
//! The capture worker runs the steps. A start hands over the frames the rows
//! have at that moment; later edits do not reach a running sequence.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use canexus_core::transmit::sequence::SequenceDefinition;
use canexus_project::{
    generator_sequence::{
        Comparison, OnTimeout, SequenceConfig, SignalReference, StepConfig, MAX_JUMPS,
        MAX_SEQUENCES, MAX_STEPS,
    },
    interactive_generator::GeneratorConfig,
};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use crate::{
    capture::TxLink,
    send_engine::{SeqStatusMap, TxCommand},
    sequence_host::{trigger_run, widget_run, SeqId, SeqState, SeqStatus},
    toolbar_icons::{icon_button, ToolbarIcon},
};

/// Longest wait or timeout offered by the editor.
const MAX_WAIT_MS: u64 = 3_600_000;
/// Most signals the picker lists at once.
const MAX_SIGNALS: usize = 100;
const STOP_FAILED: &str = "Stop failed. Stop all requested.";

/// Widget and sequence ID.
pub(super) type Key = (String, String);

struct Run {
    id: SeqId,
    /// Rows whose frames the sequence sends.
    rows: BTreeSet<String>,
    by_trigger: bool,
    /// Set once a stop was sent; the start time of that run.
    stopped: Option<Duration>,
}

impl Run {
    fn started(&self, published: &Published) -> Option<Duration> {
        published.get(&self.id).map(|status| status.started)
    }

    fn is_active(&self, published: &Published) -> bool {
        match published.get(&self.id) {
            Some(status) => !status.state.is_final(),
            None if self.by_trigger => false,
            // The worker takes starts in order and forgets old results.
            // Without a result, only the newest start can still be waiting.
            None => published.keys().next_back().is_none_or(|id| *id < self.id),
        }
    }

    /// Runs of triggers share one ID, so a stop counts only for the run it
    /// was sent to.
    fn is_stopping(&self, published: &Published) -> bool {
        self.stopped
            .is_some_and(|at| !self.by_trigger || self.started(published) == Some(at))
    }
}

/// The newest run of each sequence in the live measurement.
#[derive(Default)]
pub(super) struct SequenceRuns {
    /// Never reused, so a trigger cannot end up with another sequence.
    numbers: BTreeMap<Key, u32>,
    /// Counts on across measurements, so an old run is never mistaken for a
    /// new one.
    started: u64,
    /// Started in the widget.
    runs: BTreeMap<Key, Run>,
    /// Sequences the worker may start or has started for a trigger.
    triggered: BTreeMap<Key, Run>,
}

/// What the worker has published about sequences of generators.
pub(super) type Published = SeqStatusMap;

fn rows(sequence: &SequenceConfig) -> BTreeSet<String> {
    sequence.messages().into_iter().map(str::to_owned).collect()
}

impl SequenceRuns {
    /// Forgets the runs of an ended measurement.
    pub(super) fn clear(&mut self) {
        self.runs.clear();
        self.triggered.clear();
    }

    /// The state of the runs; empty without any, to save the copy.
    pub(super) fn published(&self, tx: &TxLink) -> Published {
        if self.runs.is_empty() && self.triggered.is_empty() {
            return Published::new();
        }
        tx.sequence_status()
    }

    /// The number the worker knows a sequence by.
    pub(super) fn number(&mut self, widget: &str, sequence: &str) -> u32 {
        let next = u32::try_from(self.numbers.len()).unwrap_or(u32::MAX);
        let key = (widget.to_owned(), sequence.to_owned());
        *self.numbers.entry(key).or_insert(next)
    }

    /// Widget and sequence with this number.
    pub(super) fn identity(&self, number: u32) -> Option<&Key> {
        let mut numbers = self.numbers.iter();
        numbers.find(|(_, n)| **n == number).map(|(key, _)| key)
    }

    /// The active run of a sequence, else the one that started last.
    fn find(&self, widget: &str, sequence: &str, published: &Published) -> Option<&Run> {
        let key = (widget.to_owned(), sequence.to_owned());
        let runs = [self.triggered.get(&key), self.runs.get(&key)];
        runs.into_iter()
            .flatten()
            .max_by_key(|run| (run.is_active(published), run.started(published)))
    }

    pub(super) fn start(
        &mut self,
        widget: &str,
        sequence: &SequenceConfig,
        definition: SequenceDefinition,
        published: &Published,
        tx: &TxLink,
    ) -> Result<(), String> {
        let run = self.find(widget, &sequence.id, published);
        if run.is_some_and(|run| run.is_active(published)) {
            return Err(format!("{} is already running", sequence.name));
        }
        let id = widget_run(self.number(widget, &sequence.id), self.started);
        tx.send(TxCommand::SeqStart {
            id,
            def: Box::new(definition),
        })
        .map_err(|error| format!("{} not started: {error:?}", sequence.name))?;
        self.started += 1;
        let run = Run {
            id,
            rows: rows(sequence),
            by_trigger: false,
            stopped: None,
        };
        self.runs
            .insert((widget.to_owned(), sequence.id.clone()), run);
        Ok(())
    }

    /// Follows the runs the worker starts for a trigger. `sequence` is the
    /// definition a start uses from now on.
    pub(super) fn follow_trigger(
        &mut self,
        widget: &str,
        sequence: &SequenceConfig,
        published: &Published,
    ) {
        let id = trigger_run(self.number(widget, &sequence.id));
        let key = (widget.to_owned(), sequence.id.clone());
        let run = self.triggered.entry(key).or_insert(Run {
            id,
            rows: BTreeSet::new(),
            by_trigger: true,
            stopped: None,
        });
        // A running one still sends the rows of its own definition.
        if !run.is_active(published) {
            run.rows.clear();
        }
        run.rows.extend(rows(sequence));
    }

    /// Stops the runs `selected` picks. A stop that cannot be queued becomes
    /// Stop all, so an operator is never left unable to stop.
    fn stop_where(
        &mut self,
        published: &Published,
        tx: &TxLink,
        selected: impl Fn(&str, &str, &Run) -> bool,
    ) -> Result<(), String> {
        let mut result = Ok(());
        for ((widget, sequence), run) in self.runs.iter_mut().chain(&mut self.triggered) {
            if !run.is_active(published) || !selected(widget, sequence, run) {
                continue;
            }
            if tx.send(TxCommand::SeqStop(run.id)).is_err() {
                tx.request_stop_all();
                result = Err(STOP_FAILED.to_owned());
            }
            run.stopped = Some(run.started(published).unwrap_or_default());
        }
        result
    }

    pub(super) fn stop(
        &mut self,
        widget: &str,
        sequence: &str,
        published: &Published,
        tx: &TxLink,
    ) -> Result<(), String> {
        self.stop_where(published, tx, |w, s, _| w == widget && s == sequence)
    }

    /// Stops runs the definition no longer permits: the sequence was deleted,
    /// or a row it sends was deleted or has Use off.
    pub(super) fn stop_withdrawn(
        &mut self,
        widget: &str,
        config: &GeneratorConfig,
        published: &Published,
        tx: &TxLink,
    ) -> Result<(), String> {
        let permitted = |id: &String| {
            let mut rows = config.messages.iter();
            rows.any(|row| row.id == *id && row.enabled)
        };
        self.stop_where(published, tx, |w, sequence, run| {
            w == widget
                && !run.is_stopping(published)
                && !(config.sequences.iter().any(|s| s.id == sequence)
                    && run.rows.iter().all(permitted))
        })
    }

    /// Stops the runs of widgets that no longer exist.
    pub(super) fn stop_removed(
        &mut self,
        exists: impl Fn(&str) -> bool,
        published: &Published,
        tx: &TxLink,
    ) -> Result<(), String> {
        self.stop_where(published, tx, |widget, _, run| {
            !run.is_stopping(published) && !exists(widget)
        })
    }

    pub(super) fn active(&self, widget: &str, published: &Published) -> usize {
        let runs = self.runs.iter().chain(&self.triggered);
        runs.filter(|((w, _), run)| w == widget && run.is_active(published))
            .count()
    }
}

/// What the user asked for.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Action {
    Add,
    Change(SequenceConfig),
    Delete(String),
    Start(String),
    Stop(String),
}

/// Text being typed; it applies on Enter or when the field loses focus.
#[derive(Clone)]
struct Editing {
    field: egui::Id,
    text: String,
}

/// View state of the sequences, not saved.
#[derive(Clone, Default)]
pub(super) struct SequencesUi {
    open: bool,
    editing: Option<Editing>,
    /// Text in the search field of the signal picker.
    signal_filter: String,
    #[cfg(test)]
    pub(super) test_controls: BTreeMap<String, egui::Rect>,
}

/// What the list shows of one sequence.
pub(super) struct SequenceView<'a> {
    pub(super) config: &'a SequenceConfig,
    /// Why the definition cannot be sent; the user can fix it here.
    pub(super) problem: Option<String>,
    /// Why no sequence could start now, for example without a measurement.
    pub(super) unavailable: Option<String>,
}

/// Signals of the project's DBCs.
pub(super) trait Signals {
    /// Up to `limit` signals whose label contains `text`.
    fn find(&self, text: &str, limit: usize) -> Vec<(String, SignalReference)>;
    fn unit(&self, signal: &SignalReference) -> Option<String>;
}

/// Rows, channels and signals a step can name.
pub(super) struct Choices<'a> {
    pub(super) config: &'a GeneratorConfig,
    pub(super) channels: &'a [&'a str],
    pub(super) signals: &'a dyn Signals,
}

impl SequencesUi {
    pub(super) const fn is_open(&self) -> bool {
        self.open
    }

    /// Switches between the frames and the sequences of a generator. Both
    /// keep running while the other one is shown.
    pub(super) fn tabs<R>(
        &mut self,
        ui: &mut egui::Ui,
        config: &GeneratorConfig,
        running: (usize, usize),
        actions: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        ui.horizontal_wrapped(|ui| {
            for (open, name, count) in [
                (false, "Frames", config.messages.len()),
                (true, "Sequences", config.sequences.len()),
            ] {
                if ds::page_tab(ui, self.open == open, &format!("{name} ({count})")).clicked() {
                    self.open = open;
                }
            }
            let result = actions(ui);
            // Behind the controls, so that they do not move when a run starts.
            let running: Vec<_> = [(running.0, "frame"), (running.1, "sequence")]
                .into_iter()
                .filter(|(count, _)| *count > 0)
                .map(|(count, name)| format!("{count} {name}{}", if count == 1 { "" } else { "s" }))
                .collect();
            if !running.is_empty() {
                let text = format!("Running: {}", running.join(", "));
                ds::status(ui, StatusKind::Success, &text);
            }
            result
        })
        .inner
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        widget: &str,
        choices: &Choices<'_>,
        runs: &SequenceRuns,
        published: &Published,
        view: impl Fn(&SequenceConfig) -> (Option<String>, Option<String>),
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        #[cfg(test)]
        self.test_controls.clear();
        let sequences = &choices.config.sequences;
        let more = sequences.len() < MAX_SEQUENCES;
        let add = ds::button(ui, ButtonKind::Primary, "+ Sequence", more)
            .on_hover_text("Steps that send frames of this generator, wait and repeat");
        self.record("add", &add);
        if add.clicked() {
            actions.push(Action::Add);
        }
        egui::ScrollArea::vertical()
            .id_salt("sequence-list")
            .auto_shrink(false)
            .show(ui, |ui| {
                for config in sequences {
                    let (problem, unavailable) = view(config);
                    let run = runs.find(widget, &config.id, published);
                    let view = SequenceView {
                        config,
                        problem,
                        unavailable,
                    };
                    ui.push_id(&config.id, |ui| {
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            self.sequence(ui, &view, choices, run, published, &mut actions);
                        });
                    });
                }
            });
        actions
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn record(&mut self, name: &str, response: &egui::Response) {
        #[cfg(test)]
        self.test_controls.insert(name.to_owned(), response.rect);
        #[cfg(not(test))]
        let _ = (name, response);
    }

    fn sequence(
        &mut self,
        ui: &mut egui::Ui,
        view: &SequenceView<'_>,
        choices: &Choices<'_>,
        run: Option<&Run>,
        published: &Published,
        actions: &mut Vec<Action>,
    ) {
        let config = view.config;
        let active = run.is_some_and(|run| run.is_active(published));
        let mut changed = config.clone();
        ui.horizontal_wrapped(|ui| {
            let name = self.text(ui, "name", &config.name, 150.0, |text| {
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            });
            if let Some(name) = name {
                changed.name = name;
            }
            let blocker = view.problem.as_ref().or(view.unavailable.as_ref());
            let can_start = !active && blocker.is_none();
            let start = ds::button(ui, ButtonKind::Primary, "Start", can_start);
            let start = match blocker {
                Some(reason) => start.on_disabled_hover_text(reason),
                None => start,
            }
            .accessible_name(format!("Start sequence {}", config.name));
            self.record("start", &start);
            if start.clicked() {
                actions.push(Action::Start(config.id.clone()));
            }
            let stop = ds::stop_button(ui, "Stop", active, active)
                .accessible_name(format!("Stop sequence {}", config.name));
            self.record("stop", &stop);
            if stop.clicked() {
                actions.push(Action::Stop(config.id.clone()));
            }
            let delete = ds::button(ui, ButtonKind::Secondary, "Delete", !active)
                .on_disabled_hover_text("Stop the sequence first")
                .accessible_name(format!("Delete sequence {}", config.name));
            if delete.clicked() {
                actions.push(Action::Delete(config.id.clone()));
            }
            let status = run.and_then(|run| published.get(&run.id));
            let (kind, text) = describe(status, active);
            match &view.problem {
                Some(problem) if !active => ds::status(ui, StatusKind::Warning, problem),
                _ => ds::status(ui, kind, &text),
            };
        });
        self.steps(ui, &mut changed, choices);
        if changed != *config {
            actions.push(Action::Change(changed));
        }
    }

    fn steps(&mut self, ui: &mut egui::Ui, sequence: &mut SequenceConfig, choices: &Choices<'_>) {
        let count = sequence.steps.len();
        let mut remove = None;
        let mut swap = None;
        for (index, step) in sequence.steps.iter_mut().enumerate() {
            let number = index + 1;
            ui.push_id(index, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("{number}."));
                    self.step(ui, step, number, count, choices);
                    let up = ui
                        .add_enabled(index > 0, icon_button(ToolbarIcon::ArrowUp, "Up"))
                        .accessible_name(format!("Move step {number} up"));
                    if up.clicked() {
                        swap = Some(index - 1);
                    }
                    let last = number == count;
                    let down = ui
                        .add_enabled(!last, icon_button(ToolbarIcon::ArrowDown, "Down"))
                        .accessible_name(format!("Move step {number} down"));
                    if down.clicked() {
                        swap = Some(index);
                    }
                    let delete = ui
                        .add(icon_button(ToolbarIcon::Delete, "Remove"))
                        .accessible_name(format!("Remove step {number}"));
                    if delete.clicked() {
                        remove = Some(index);
                    }
                });
            });
        }
        if let Some(index) = remove {
            sequence.remove_step(index);
        } else if let Some(index) = swap {
            sequence.swap_with_next(index);
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Add step");
            let row = choices.config.messages.first().map(|row| row.id.clone());
            let channel = choices.channels.first();
            let new = [
                (
                    "Send",
                    "Send a frame of this generator once",
                    row.map(|message| StepConfig::Send { message }),
                ),
                (
                    "Wait",
                    "Wait for a time",
                    Some(StepConfig::Wait { ms: 100 }),
                ),
                (
                    "Wait for frame",
                    "Wait until a frame is received",
                    channel.map(|channel| StepConfig::WaitForFrame {
                        channel: (*channel).to_owned(),
                        can_id: 0x123,
                        extended: false,
                        timeout_ms: 1000,
                        on_timeout: OnTimeout::Fail,
                    }),
                ),
                (
                    "Wait for signal",
                    "Wait until a received signal has a value",
                    Some(StepConfig::WaitForSignal {
                        signal: None,
                        compare: Comparison::Equal,
                        value: 0.0,
                        timeout_ms: 1000,
                        on_timeout: OnTimeout::Fail,
                    }),
                ),
                (
                    "Go to step",
                    "Repeat steps a number of times",
                    (count > 0).then_some(StepConfig::Jump { step: 1, times: 1 }),
                ),
                (
                    "End",
                    "End the sequence before its last step",
                    Some(StepConfig::End),
                ),
            ];
            for (label, hint, step) in new {
                let enabled = count < MAX_STEPS && step.is_some();
                let button = ds::button(ui, ButtonKind::Secondary, label, enabled)
                    .on_hover_text(hint)
                    .accessible_name(format!("Add step: {label}"));
                self.record(label, &button);
                if let Some(step) = step.filter(|_| button.clicked()) {
                    sequence.steps.push(step);
                }
            }
        });
    }

    fn step(
        &mut self,
        ui: &mut egui::Ui,
        step: &mut StepConfig,
        number: usize,
        count: usize,
        choices: &Choices<'_>,
    ) {
        match step {
            StepConfig::Send { message } => {
                ui.label("Send");
                let rows = &choices.config.messages;
                let current = rows.iter().find(|row| row.id == *message);
                egui::ComboBox::from_id_salt("frame")
                    .selected_text(current.map_or("Deleted frame", |row| &row.name))
                    .show_ui(ui, |ui| {
                        for row in rows {
                            ui.push_id(&row.id, |ui| {
                                ui.selectable_value(message, row.id.clone(), &row.name);
                            });
                        }
                    })
                    .response
                    .accessible_name(format!("Frame of step {number}"));
            }
            StepConfig::Wait { ms } => {
                ui.label("Wait");
                milliseconds(ui, ms, &format!("Wait of step {number}"));
            }
            StepConfig::WaitForFrame {
                channel,
                can_id,
                extended,
                timeout_ms,
                on_timeout,
            } => {
                ui.label("Wait for frame");
                egui::ComboBox::from_id_salt("channel")
                    .selected_text(channel.as_str())
                    .show_ui(ui, |ui| {
                        for name in choices.channels {
                            ui.selectable_value(channel, (*name).to_owned(), *name);
                        }
                    })
                    .response
                    .accessible_name(format!("Channel of step {number}"));
                let max = if *extended { 0x1FFF_FFFF } else { 0x7FF };
                let id = self.text(ui, "id", &format!("0x{can_id:X}"), 90.0, |text| {
                    let digits = text.trim();
                    let digits = digits
                        .strip_prefix("0x")
                        .or_else(|| digits.strip_prefix("0X"))
                        .unwrap_or(digits);
                    let id = u32::from_str_radix(digits, 16).ok()?;
                    (id <= max).then_some(id)
                });
                if let Some(id) = id {
                    *can_id = id;
                }
                if ds::checkbox(ui, extended, "Ext").changed() && !*extended {
                    *can_id &= 0x7FF;
                }
                ui.label("for");
                milliseconds(ui, timeout_ms, &format!("Timeout of step {number}"));
                ui.label("then");
                on_timeout_ui(ui, on_timeout, number, count);
            }
            StepConfig::WaitForSignal {
                signal,
                compare,
                value,
                timeout_ms,
                on_timeout,
            } => {
                ui.label("Wait for signal");
                self.signal_picker(ui, signal, number, choices.signals);
                let sign = |compare: Comparison| {
                    let mut all = Comparison::ALL.iter();
                    all.find(|(c, _)| *c == compare)
                        .map_or("", |(_, sign)| sign)
                };
                egui::ComboBox::from_id_salt("compare")
                    .selected_text(sign(*compare))
                    .width(50.0)
                    .show_ui(ui, |ui| {
                        for (choice, sign) in Comparison::ALL {
                            ui.selectable_value(compare, choice, sign);
                        }
                    })
                    .response
                    .accessible_name(format!("Comparison of step {number}"));
                let typed = self.text(ui, "value", &value.to_string(), 70.0, |text| {
                    let value = text.trim().parse::<f64>().ok()?;
                    value.is_finite().then_some(value)
                });
                if let Some(typed) = typed {
                    *value = typed;
                }
                if let Some(unit) = signal.as_ref().and_then(|s| choices.signals.unit(s)) {
                    ui.label(unit);
                }
                ui.label("for");
                milliseconds(ui, timeout_ms, &format!("Timeout of step {number}"));
                ui.label("then");
                on_timeout_ui(ui, on_timeout, number, count);
            }
            StepConfig::Jump { step, times } => {
                ui.label("Go to step");
                jump(ui, step, times, number, count);
            }
            StepConfig::End => {
                ui.label("End");
            }
        }
    }

    fn signal_picker(
        &mut self,
        ui: &mut egui::Ui,
        signal: &mut Option<SignalReference>,
        number: usize,
        signals: &dyn Signals,
    ) {
        let text = signal.as_ref().map_or_else(
            || "Choose signal".to_owned(),
            |signal| format!("{} · {}", signal.message, signal.name),
        );
        let hint = signal
            .as_ref()
            .map(|signal| format!("{} on {}", signal.path, signal.channel));
        let response = egui::ComboBox::from_id_salt("signal")
            .selected_text(text)
            .width(200.0)
            .height(300.0)
            // A click into the search field must not close the list.
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.signal_filter)
                        .hint_text("Find signal")
                        .char_limit(128),
                );
                let found = signals.find(&self.signal_filter, MAX_SIGNALS);
                if found.is_empty() {
                    ui.label("No signal found. Assign a DBC to a channel of the project.");
                }
                let more = found.len() == MAX_SIGNALS;
                for (index, (label, choice)) in found.into_iter().enumerate() {
                    ui.push_id(index, |ui| {
                        let current = signal.as_ref() == Some(&choice);
                        let entry = ui.selectable_label(current, label);
                        self.record("choice", &entry);
                        if entry.clicked() {
                            *signal = Some(choice);
                            ui.close();
                        }
                    });
                }
                if more {
                    ui.label(format!("The first {MAX_SIGNALS}; type to find others"));
                }
            })
            .response
            .accessible_name(format!("Signal of step {number}"));
        self.record("signal", &response);
        if let Some(hint) = hint {
            response.on_hover_text(hint);
        }
    }

    /// A text field that applies on Enter or when it loses focus. Input `parse`
    /// refuses is marked, and dropped when the field loses focus.
    fn text<T>(
        &mut self,
        ui: &mut egui::Ui,
        salt: &str,
        value: &str,
        width: f32,
        parse: impl Fn(&str) -> Option<T>,
    ) -> Option<T> {
        let field = ui.make_persistent_id(salt);
        let own = self.editing.as_ref().filter(|edit| edit.field == field);
        let mut text = own.map_or_else(|| value.to_owned(), |edit| edit.text.clone());
        let edited = own.is_some();
        let invalid = parse(&text).is_none();
        let response = ui
            .scope(|ui| {
                if invalid {
                    ds::mark_invalid(ui);
                }
                let edit = ds::line_edit(&mut text).id(field).char_limit(128);
                ui.add(edit.desired_width(width))
            })
            .inner
            .accessible_name(salt);
        self.record(salt, &response);
        if response.changed() {
            self.editing = Some(Editing { field, text });
            return None;
        }
        if !edited || response.has_focus() {
            return None;
        }
        self.editing = None;
        let cancelled = ui.input(|input| input.key_pressed(egui::Key::Escape));
        parse(&text).filter(|_| !cancelled && text != value)
    }
}

fn milliseconds(ui: &mut egui::Ui, value: &mut u64, name: &str) {
    ui.add(
        egui::DragValue::new(value)
            .range(1..=MAX_WAIT_MS)
            .suffix(" ms"),
    )
    .accessible_name(name);
}

fn jump(ui: &mut egui::Ui, step: &mut usize, times: &mut u32, number: usize, count: usize) {
    // A target that no longer exists stays visible until it is changed.
    ui.add(
        egui::DragValue::new(step)
            .range(1..=count.max(1))
            .clamp_existing_to_range(false),
    )
    .accessible_name(format!("Target of step {number}"));
    ui.add(
        egui::DragValue::new(times)
            .range(1..=MAX_JUMPS)
            .suffix(" times"),
    )
    .accessible_name(format!("Jumps of step {number}"));
}

fn on_timeout_ui(ui: &mut egui::Ui, value: &mut OnTimeout, number: usize, count: usize) {
    const FAIL: &str = "fail";
    const CONTINUE: &str = "continue";
    const JUMP: &str = "go to step";
    let selected = match value {
        OnTimeout::Fail => FAIL,
        OnTimeout::Continue => CONTINUE,
        OnTimeout::Jump { .. } => JUMP,
    };
    egui::ComboBox::from_id_salt("on-timeout")
        .selected_text(selected)
        .show_ui(ui, |ui| {
            for (label, choice) in [
                (FAIL, OnTimeout::Fail),
                (CONTINUE, OnTimeout::Continue),
                (JUMP, OnTimeout::Jump { step: 1, times: 1 }),
            ] {
                if ui.selectable_label(label == selected, label).clicked() && label != selected {
                    *value = choice;
                }
            }
        })
        .response
        .accessible_name(format!("After the timeout of step {number}"));
    if let OnTimeout::Jump { step, times } = value {
        jump(ui, step, times, number, count);
    }
}

fn describe(status: Option<&SeqStatus>, active: bool) -> (StatusKind, String) {
    let Some(status) = status else {
        let text = if active { "Starting" } else { "Not started" };
        return (StatusKind::Neutral, text.into());
    };
    let step = status
        .step
        .filter(|_| active)
        .map_or_else(String::new, |step| format!(" · step {}", step + 1));
    let kind = match status.state {
        SeqState::Running | SeqState::Completed => StatusKind::Success,
        SeqState::Waiting => StatusKind::Info,
        SeqState::Failed | SeqState::Refused => StatusKind::Error,
        SeqState::Cancelled => StatusKind::Neutral,
    };
    let label = match status.state {
        SeqState::Cancelled => "Stopped",
        state => state.label(),
    };
    let mut text = format!("{label}{step} · {} sent", status.sent);
    if let Some(reason) = status.failure.as_ref().or(status.message.as_ref()) {
        text = format!("{text} · {reason}");
    }
    (kind, text)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::mpsc::Receiver, time::Duration};

    use canexus_core::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::ChannelId,
    };
    use canexus_project::interactive_generator::MessageConfig;

    use super::{super::new_row, *};
    use crate::send_engine::TxEngine;

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn send(message: &str) -> StepConfig {
        StepConfig::Send {
            message: message.into(),
        }
    }

    /// Two rows, and one sequence that sends both in a loop.
    fn config() -> GeneratorConfig {
        let mut config = GeneratorConfig::default();
        for (id, can_id) in [("a", 0x100), ("b", 0x200)] {
            let mut row: MessageConfig = new_row(format!("Frame {id}"), "Drive").unwrap();
            row.id = id.into();
            row.can_id = can_id;
            row.enabled = true;
            config.messages.push(row);
        }
        config.sequences.push(SequenceConfig {
            id: "s".into(),
            name: "Loop".into(),
            steps: vec![
                send("a"),
                StepConfig::Wait { ms: 5 },
                send("b"),
                StepConfig::Jump {
                    step: 1,
                    times: 100,
                },
            ],
        });
        config
    }

    fn definition(config: &GeneratorConfig) -> SequenceDefinition {
        let channels = BTreeMap::from([("Drive".to_owned(), ChannelId::new(0))]);
        let frame = |row: &MessageConfig| {
            let id = CanId::standard(u16::try_from(row.can_id).unwrap()).unwrap();
            Ok(CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &row.payload).unwrap())
        };
        config.sequences[0]
            .compile(config, &channels, frame, |_| Err("no signals".into()))
            .unwrap()
    }

    /// The transmit engine with the queue in front of it, as in a capture.
    struct Bench {
        tx: TxLink,
        commands: Receiver<TxCommand>,
        engine: TxEngine,
        runs: SequenceRuns,
        now: u64,
    }

    impl Bench {
        fn new() -> Self {
            let (tx, commands) = TxLink::detached();
            let mut engine = TxEngine::new();
            engine.apply(TxCommand::Arm(true), at(0));
            Self {
                tx,
                commands,
                engine,
                runs: SequenceRuns::default(),
                now: 0,
            }
        }

        fn published(&self) -> Published {
            self.engine.snapshot().sequences
        }

        fn start(&mut self, widget: &str, config: &GeneratorConfig) -> Result<(), String> {
            let published = self.published();
            let sequence = &config.sequences[0];
            self.runs
                .start(widget, sequence, definition(config), &published, &self.tx)
        }

        /// Runs the worker for some milliseconds; returns the sent IDs.
        fn work(&mut self, ms: u64) -> Vec<u32> {
            for command in self.commands.try_iter() {
                self.engine.apply(command, at(self.now));
            }
            let mut sent = Vec::new();
            for _ in 0..ms {
                self.now += 1;
                for emission in self.engine.step(at(self.now), 16) {
                    self.engine.confirm(emission.request, at(self.now));
                    sent.push(emission.frame.id().raw());
                }
            }
            sent
        }

        fn active(&self, widget: &str) -> usize {
            self.runs.active(widget, &self.published())
        }
    }

    #[test]
    fn a_sequence_sends_its_rows_and_is_active_until_it_is_stopped() {
        let config = config();
        let mut bench = Bench::new();
        assert_eq!(bench.active("w"), 0);
        bench.start("w", &config).unwrap();
        assert_eq!(bench.active("w"), 1, "also before the worker took it");
        assert!(bench.start("w", &config).is_err(), "no second start");
        assert_eq!(bench.work(12), [0x100, 0x200, 0x100, 0x200, 0x100]);
        assert_eq!((bench.active("w"), bench.active("other")), (1, 0));
        // The Transmit widget does not count or show it.
        assert_eq!(bench.engine.snapshot().transmit_jobs(), 0);

        let published = bench.published();
        bench.runs.stop("w", "s", &published, &bench.tx).unwrap();
        assert!(bench.work(50).is_empty());
        assert_eq!(bench.active("w"), 0);
        bench.start("w", &config).unwrap();
        assert!(!bench.work(5).is_empty(), "it can start again");
    }

    #[test]
    fn removing_use_a_row_the_sequence_or_the_widget_stops_the_run_once() {
        let mut off = config();
        off.messages[1].enabled = false;
        let mut no_row = config();
        no_row.messages.remove(0);
        let mut no_sequence = config();
        no_sequence.sequences.clear();
        for changed in [off, no_row, no_sequence] {
            let mut bench = Bench::new();
            bench.start("w", &config()).unwrap();
            bench.start("kept", &config()).unwrap();
            bench.work(3);
            let published = bench.published();
            for config in [&config(), &changed, &changed] {
                bench
                    .runs
                    .stop_withdrawn("w", config, &published, &bench.tx)
                    .unwrap();
            }
            let stops: Vec<_> = bench.commands.try_iter().collect();
            assert!(matches!(stops[..], [TxCommand::SeqStop(_)]), "{stops:?}");
        }

        let mut bench = Bench::new();
        bench.start("w", &config()).unwrap();
        bench.start("kept", &config()).unwrap();
        bench.work(3);
        let published = bench.published();
        let exists = |widget: &str| widget == "kept";
        bench
            .runs
            .stop_removed(exists, &published, &bench.tx)
            .unwrap();
        bench.work(1);
        assert_eq!((bench.active("w"), bench.active("kept")), (0, 1));
    }

    #[test]
    fn an_edit_does_not_reach_a_running_sequence() {
        let mut config = config();
        let mut bench = Bench::new();
        bench.start("w", &config).unwrap();
        bench.work(1);
        config.messages[1].can_id = 0x300;
        config.sequences[0].steps.truncate(1);
        assert_eq!(bench.work(10), [0x200, 0x100, 0x200, 0x100]);
    }

    #[test]
    fn a_stop_that_does_not_fit_the_queue_requests_stop_all() {
        let mut bench = Bench::new();
        bench.start("w", &config()).unwrap();
        while bench.tx.send(TxCommand::StopAll).is_ok() {}
        let published = bench.published();
        let result = bench.runs.stop("w", "s", &published, &bench.tx);
        assert_eq!(result, Err(STOP_FAILED.to_owned()));
        assert_ne!(bench.tx.pending_safety(), 0);
        assert!(bench.start("x", &config()).is_err(), "no room for a start");
        assert_eq!(bench.active("x"), 0);
    }

    #[test]
    fn the_widget_and_a_trigger_control_the_same_sequence() {
        let mut bench = Bench::new();
        let config = config();
        let number = bench.runs.number("w", "s");
        let published = bench.published();
        bench
            .runs
            .follow_trigger("w", &config.sequences[0], &published);
        assert_eq!(bench.active("w"), 0);

        // Started by the trigger, stopped in the widget.
        let start = |bench: &mut Bench| {
            let now = Duration::from_millis(bench.now);
            let definition = Box::new(definition(&config));
            bench.engine.start_sequence(number, definition, now)
        };
        start(&mut bench).unwrap();
        assert_eq!(bench.active("w"), 1);
        assert!(bench.start("w", &config).is_err(), "it runs already");
        let published = bench.published();
        bench.runs.stop("w", "s", &published, &bench.tx).unwrap();
        bench.work(5);
        assert_eq!(bench.active("w"), 0);

        // Started in the widget, stopped by the trigger.
        bench.start("w", &config).unwrap();
        bench.work(5);
        assert_eq!(bench.active("w"), 1);
        assert!(start(&mut bench).is_err());
        let now = Duration::from_millis(bench.now);
        assert!(bench.engine.stop_sequence(number, now));
        assert!(!bench.engine.stop_sequence(number, now));
        assert_eq!(bench.active("w"), 0);

        // Each run of the trigger is withdrawn on its own.
        for _ in 0..2 {
            start(&mut bench).unwrap();
            let published = bench.published();
            for _ in 0..2 {
                bench
                    .runs
                    .stop_removed(|_| false, &published, &bench.tx)
                    .unwrap();
            }
            assert_eq!(bench.commands.try_iter().count(), 1);
            bench.now += 1;
            let now = Duration::from_millis(bench.now);
            assert!(bench.engine.stop_sequence(number, now));
        }
    }

    #[test]
    fn a_result_the_worker_has_forgotten_does_not_block_the_next_start() {
        let mut short = config();
        short.sequences[0].steps.truncate(1);
        let mut bench = Bench::new();
        bench.start("first", &short).unwrap();
        for _ in 0..crate::sequence_host::MAX_SEQUENCE_STATUS {
            bench.work(2);
            bench.start("w", &short).unwrap();
        }
        bench.work(2);
        let first = bench
            .runs
            .find("first", "s", &bench.published())
            .unwrap()
            .id;
        assert!(!bench.published().contains_key(&first));
        assert_eq!(bench.active("first"), 0);
        bench.start("first", &short).unwrap();
    }

    /// A DBC with one signal.
    struct OneSignal;

    fn speed() -> SignalReference {
        SignalReference {
            channel: "Drive".into(),
            path: "bus.dbc".into(),
            message: "Engine".into(),
            can_id: 0x123,
            extended: false,
            name: "Speed".into(),
        }
    }

    impl Signals for OneSignal {
        fn find(&self, text: &str, _: usize) -> Vec<(String, SignalReference)> {
            let label = "Engine · Speed".to_owned();
            let found = label.contains(text);
            found.then(|| (label, speed())).into_iter().collect()
        }

        fn unit(&self, signal: &SignalReference) -> Option<String> {
            (*signal == speed()).then(|| "rpm".into())
        }
    }

    fn frame(
        context: &egui::Context,
        ui_state: &mut SequencesUi,
        config: &GeneratorConfig,
        bench: &Bench,
        events: Vec<egui::Event>,
    ) -> Vec<Action> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        let choices = Choices {
            config,
            channels: &["Body", "Drive"],
            signals: &OneSignal,
        };
        let mut actions = Vec::new();
        let published = bench.published();
        let mut output = context.run_ui(input, |ui| {
            let view = |_: &SequenceConfig| (None, None);
            actions = ui_state.show(ui, "w", &choices, &bench.runs, &published, view);
        });
        output.textures_delta.clear();
        actions
    }

    /// Clicks a control, laid out in the frame before.
    fn click(
        context: &egui::Context,
        ui_state: &mut SequencesUi,
        config: &GeneratorConfig,
        bench: &Bench,
        control: &str,
    ) -> Vec<Action> {
        frame(context, ui_state, config, bench, Vec::new());
        let pos = ui_state.test_controls[control].center();
        let mut actions = Vec::new();
        for pressed in [true, false] {
            let events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            actions.extend(frame(context, ui_state, config, bench, events));
        }
        actions
    }

    #[test]
    fn the_list_adds_edits_and_starts_only_on_a_click() {
        let context = egui::Context::default();
        let mut ui_state = SequencesUi::default();
        let mut bench = Bench::new();
        let mut config = config();
        let mut press = |config: &GeneratorConfig, bench: &Bench, control: &str| {
            click(&context, &mut ui_state, config, bench, control)
        };
        assert_eq!(press(&config, &bench, "add"), [Action::Add]);
        for (control, kind) in [
            ("Send", send("a")),
            ("Wait", StepConfig::Wait { ms: 100 }),
            ("End", StepConfig::End),
            (
                "Wait for signal",
                StepConfig::WaitForSignal {
                    signal: None,
                    compare: Comparison::Equal,
                    value: 0.0,
                    timeout_ms: 1000,
                    on_timeout: OnTimeout::Fail,
                },
            ),
        ] {
            let actions = press(&config, &bench, control);
            config.sequences[0].steps.push(kind);
            let changed = config.sequences[0].clone();
            assert_eq!(actions, [Action::Change(changed)], "{control}");
        }
        // The picker changes only the signal of its step.
        assert!(press(&config, &bench, "signal").is_empty(), "opens");
        let actions = press(&config, &bench, "choice");
        if let Some(StepConfig::WaitForSignal { signal, .. }) = config.sequences[0].steps.last_mut()
        {
            *signal = Some(speed());
        }
        let changed = config.sequences[0].clone();
        assert_eq!(actions, [Action::Change(changed)]);
        assert!(press(&config, &bench, "stop").is_empty(), "nothing runs");
        let id = || "s".to_owned();
        assert_eq!(press(&config, &bench, "start"), [Action::Start(id())]);
        config.sequences[0].steps.pop();
        bench.start("w", &config).unwrap();
        bench.work(2);
        assert!(press(&config, &bench, "start").is_empty(), "it runs");
        assert_eq!(press(&config, &bench, "stop"), [Action::Stop(id())]);
    }
}
