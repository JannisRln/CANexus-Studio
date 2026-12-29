//! Triggers saved with the project, one file each (DEV-041, REQ-TX-012,
//! REQ-GIT-004).
//!
//! The panel follows the project: it takes over what was opened, reloaded or
//! discarded, and hands every edit back as an unsaved change. A saved trigger
//! names channels, DBC signals and generator jobs as the project does; it is
//! resolved again when those change, and stays off while one is missing.

use std::collections::{BTreeMap, BTreeSet};

use canexus_core::{
    can::bus_event::CanBusState,
    event::ChannelId,
    trigger::{BusEventMatch, CompareOp, TriggerId},
};
use canexus_project::{
    computed_definition::ComputedInput,
    generator_sequence::SignalReference,
    trigger_definition::{
        ActionConfig, BusEvent, Combine as SavedCombine, ConditionConfig, Direction, FrameMatch,
        JobReference, Rearm, SignalTest, TriggerDefinition,
    },
    valid_page_name,
};

use super::{Definition, TriggerPanel};
use crate::{
    generator_panel::{GeneratorHost, Project},
    trigger_host::{TriggerCommand, MAX_DEFINITIONS},
    trigger_model::{
        bounded_text, BusDraft, Combine, DirectionFilter, FrameDraft, LeafDraft, RearmKind,
        SignalDraft, SignalSource, SignalTestKind, TestDraft, TriggerDraft, TxActionDraft,
        ValueDraft, ValueSignal,
    },
};

/// The project a trigger refers to.
pub(crate) struct Names<'a> {
    pub(crate) project: Project<'a>,
    pub(crate) generators: &'a mut GeneratorHost,
    /// Finds a signal of the measurement, or says why it cannot be used.
    pub(crate) values: &'a dyn Fn(&ComputedInput) -> Result<ValueSignal, String>,
}

/// A change of a trigger file; `None` deletes it.
pub(crate) type Change = (String, Option<toml::Table>);

/// What the panel knows about the files of the open project.
#[derive(Default)]
pub(super) struct Files {
    /// The content last taken over; `None` without a project.
    seen: Option<BTreeMap<String, String>>,
    /// Changes the project has not accepted yet.
    changes: BTreeMap<String, Option<TriggerDefinition>>,
    /// Why the project does not accept them.
    pub(super) error: Option<String>,
}

/// How a trigger relates to the project.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum Origin {
    /// Added or edited in the panel; not handed to the project yet.
    #[default]
    Edited,
    /// The project has it as shown.
    Saved(Box<TriggerDefinition>),
    /// It cannot be saved and ends with the application.
    Session(String),
}

fn test_config(test: &TestDraft) -> SignalTest {
    match (test.kind, test.op) {
        (SignalTestKind::Rising, _) => SignalTest::Rising,
        (SignalTestKind::Falling, _) => SignalTest::Falling,
        (SignalTestKind::Crossing, _) => SignalTest::Crossing,
        (SignalTestKind::Compare, CompareOp::Eq) => SignalTest::Equal,
        (SignalTestKind::Compare, CompareOp::Ne) => SignalTest::NotEqual,
        (SignalTestKind::Compare, CompareOp::Lt) => SignalTest::Less,
        (SignalTestKind::Compare, CompareOp::Le) => SignalTest::LessOrEqual,
        (SignalTestKind::Compare, CompareOp::Gt) => SignalTest::Greater,
        (SignalTestKind::Compare, CompareOp::Ge) => SignalTest::GreaterOrEqual,
    }
}

fn test_draft(test: SignalTest, value: f64) -> TestDraft {
    let compare = |op| (SignalTestKind::Compare, op);
    let (kind, op) = match test {
        SignalTest::Equal => compare(CompareOp::Eq),
        SignalTest::NotEqual => compare(CompareOp::Ne),
        SignalTest::Less => compare(CompareOp::Lt),
        SignalTest::LessOrEqual => compare(CompareOp::Le),
        SignalTest::Greater => compare(CompareOp::Gt),
        SignalTest::GreaterOrEqual => compare(CompareOp::Ge),
        SignalTest::Rising => (SignalTestKind::Rising, CompareOp::Gt),
        SignalTest::Falling => (SignalTestKind::Falling, CompareOp::Gt),
        SignalTest::Crossing => (SignalTestKind::Crossing, CompareOp::Gt),
    };
    TestDraft {
        kind,
        op,
        value_text: value.to_string(),
    }
}

const fn event_config(event: BusEventMatch) -> BusEvent {
    match event {
        BusEventMatch::ErrorFrame => BusEvent::ErrorFrame,
        BusEventMatch::State(CanBusState::ErrorActive) => BusEvent::ErrorActive,
        BusEventMatch::State(CanBusState::ErrorWarning) => BusEvent::ErrorWarning,
        BusEventMatch::State(CanBusState::ErrorPassive) => BusEvent::ErrorPassive,
        BusEventMatch::State(CanBusState::BusOff) => BusEvent::BusOff,
    }
}

const fn event_draft(event: BusEvent) -> BusEventMatch {
    match event {
        BusEvent::ErrorFrame => BusEventMatch::ErrorFrame,
        BusEvent::ErrorActive => BusEventMatch::State(CanBusState::ErrorActive),
        BusEvent::ErrorWarning => BusEventMatch::State(CanBusState::ErrorWarning),
        BusEvent::ErrorPassive => BusEventMatch::State(CanBusState::ErrorPassive),
        BusEvent::BusOff => BusEventMatch::State(CanBusState::BusOff),
    }
}

impl Names<'_> {
    fn channel_name(&self, channel: u32) -> Result<String, String> {
        let name = self.project.channel_name(ChannelId::new(channel));
        name.map(str::to_owned)
            .ok_or_else(|| format!("channel {channel} is not a channel of the project"))
    }

    fn save_frame(&self, frame: &FrameDraft) -> Result<FrameMatch, String> {
        let (id, data, mask) = frame.values()?;
        Ok(FrameMatch {
            channel: frame.channel.map(|c| self.channel_name(c)).transpose()?,
            can_id: id.map(|id| id.raw()),
            extended: id.is_some_and(|id| id.is_extended()),
            data,
            mask: if frame.mask_text.trim().is_empty() {
                Vec::new()
            } else {
                mask
            },
            direction: match frame.direction {
                DirectionFilter::Any => None,
                DirectionFilter::Rx => Some(Direction::Rx),
                DirectionFilter::Tx => Some(Direction::Tx),
            },
        })
    }

    fn save_signal(&self, signal: &SignalDraft) -> Result<SignalReference, String> {
        let source = signal.source.as_ref().ok_or("no DBC message is chosen")?;
        let channel = self.channel_name(signal.channel)?;
        self.project
            .signal_reference(&channel, &source.message, &signal.signal)
            .ok_or_else(|| {
                format!(
                    "{} is not in a DBC file of the project that is assigned to {channel}",
                    source.message.name
                )
            })
    }

    /// The saved form of a valid draft, or why it cannot be saved.
    fn save(
        &self,
        id: &str,
        draft: &TriggerDraft,
        enabled: bool,
    ) -> Result<TriggerDefinition, String> {
        let mut conditions = Vec::new();
        for leaf in &draft.leaves {
            conditions.push(match leaf {
                LeafDraft::Frame(frame) => ConditionConfig::Frame(self.save_frame(frame)?),
                LeafDraft::Signal(signal) => ConditionConfig::Signal {
                    signal: self.save_signal(signal)?,
                    test: test_config(&signal.test),
                    value: signal.test.value()?,
                },
                LeafDraft::Value(value) => ConditionConfig::Value {
                    signal: match &value.signal {
                        Some(signal) => signal.input.clone(),
                        None => return Err("no signal is chosen".into()),
                    },
                    test: test_config(&value.test),
                    value: value.test.value()?,
                },
                LeafDraft::AfterStart { ms } => ConditionConfig::AfterStart { ms: *ms },
                LeafDraft::Count {
                    frame,
                    n,
                    window_ms,
                } => ConditionConfig::Count {
                    frame: self.save_frame(frame)?,
                    count: *n,
                    window_ms: *window_ms,
                },
                LeafDraft::Bus(bus) => ConditionConfig::Bus {
                    event: event_config(bus.event),
                    channel: bus.channel.map(|c| self.channel_name(c)).transpose()?,
                    count: bus.n,
                    window_ms: (bus.n > 1).then_some(bus.window_ms),
                },
            });
        }
        let mut actions = Vec::new();
        if draft.bookmark {
            let label = bounded_text(&draft.bookmark_label, &draft.name)?;
            actions.push(ActionConfig::Bookmark { label });
        }
        if draft.notify {
            let text = bounded_text(&draft.notify_text, &draft.name)?;
            actions.push(ActionConfig::Notify { text });
        }
        for action in &draft.tx_actions {
            let job = action.row.and_then(|row| self.generators.trigger_job(row));
            let job = job.ok_or(
                "a TX action uses a row of the Transmit widget, which is not part of the project",
            )?;
            actions.push(if action.start {
                ActionConfig::StartTx(job)
            } else {
                ActionConfig::StopTx(job)
            });
        }
        if draft.start_logging {
            actions.push(ActionConfig::StartLogging);
        }
        if draft.stop_logging {
            actions.push(ActionConfig::StopLogging);
        }
        if let Some(script) = &draft.run_script {
            let script = script.clone();
            actions.push(ActionConfig::RunScript { script });
        }
        let saved = TriggerDefinition {
            enabled,
            combine: match draft.combine {
                Combine::Single | Combine::And => SavedCombine::All,
                Combine::Or => SavedCombine::Any,
            },
            rearm: match draft.rearm {
                RearmKind::Once => Rearm::Once,
                RearmKind::Every => Rearm::Every,
                RearmKind::Holdoff => Rearm::Holdoff,
            },
            holdoff_ms: (draft.rearm == RearmKind::Holdoff).then_some(draft.holdoff_ms),
            pre_frames: draft.pre_frames,
            post_frames: draft.post_frames,
            conditions,
            actions,
            ..TriggerDefinition::new(id, draft.name.trim())
        };
        saved.validate()?;
        Ok(saved)
    }

    /// Resolves a channel name. A missing one gets a number no channel has,
    /// so that applying the form cannot turn it into another channel.
    fn channel(&self, name: &str, problem: &mut Option<String>) -> u32 {
        self.project.channel_id(name).map_or_else(
            || {
                problem.get_or_insert_with(|| format!("The project has no channel {name}"));
                self.project.channel_count()
            },
            ChannelId::get,
        )
    }

    fn load_frame(&self, frame: &FrameMatch, problem: &mut Option<String>) -> FrameDraft {
        let hex = |bytes: &[u8]| {
            let bytes: Vec<_> = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
            bytes.join(" ")
        };
        let channel = frame.channel.as_deref();
        FrameDraft {
            channel: channel.map(|name| self.channel(name, problem)),
            id_text: frame
                .can_id
                .map_or_else(String::new, |id| format!("{id:X}")),
            extended: frame.extended,
            data_text: hex(&frame.data),
            mask_text: hex(&frame.mask),
            direction: match frame.direction {
                None => DirectionFilter::Any,
                Some(Direction::Rx) => DirectionFilter::Rx,
                Some(Direction::Tx) => DirectionFilter::Tx,
            },
        }
    }

    /// The form of a saved trigger, and what is missing in the project.
    fn load(&mut self, saved: &TriggerDefinition) -> (TriggerDraft, Option<String>) {
        let mut problem = None;
        let mut leaves = Vec::new();
        for condition in &saved.conditions {
            leaves.push(match condition {
                ConditionConfig::Frame(frame) => {
                    LeafDraft::Frame(self.load_frame(frame, &mut problem))
                }
                ConditionConfig::Signal {
                    signal,
                    test,
                    value,
                } => {
                    let channel = self.channel(&signal.channel, &mut problem);
                    let source = match self.project.labelled_signal_source(signal) {
                        Ok((dbc_label, source)) => Some(SignalSource {
                            dbc_label,
                            id: source.id,
                            message: source.message,
                        }),
                        Err(error) => {
                            problem.get_or_insert(error);
                            None
                        }
                    };
                    LeafDraft::Signal(SignalDraft {
                        source,
                        signal: signal.name.clone(),
                        channel,
                        test: test_draft(*test, *value),
                    })
                }
                ConditionConfig::Value {
                    signal,
                    test,
                    value,
                } => LeafDraft::Value(ValueDraft {
                    signal: match (self.values)(signal) {
                        Ok(signal) => Some(Box::new(signal)),
                        Err(error) => {
                            problem.get_or_insert(error);
                            None
                        }
                    },
                    test: test_draft(*test, *value),
                }),
                ConditionConfig::AfterStart { ms } => LeafDraft::AfterStart { ms: *ms },
                ConditionConfig::Count {
                    frame,
                    count,
                    window_ms,
                } => LeafDraft::Count {
                    frame: self.load_frame(frame, &mut problem),
                    n: *count,
                    window_ms: *window_ms,
                },
                ConditionConfig::Bus {
                    event,
                    channel,
                    count,
                    window_ms,
                } => LeafDraft::Bus(BusDraft {
                    event: event_draft(*event),
                    channel: channel
                        .as_deref()
                        .map(|name| self.channel(name, &mut problem)),
                    n: *count,
                    window_ms: window_ms.unwrap_or(BusDraft::default().window_ms),
                }),
            });
        }
        let mut draft = TriggerDraft {
            combine: match (saved.conditions.len(), saved.combine) {
                (1, _) => Combine::Single,
                (_, SavedCombine::All) => Combine::And,
                (_, SavedCombine::Any) => Combine::Or,
            },
            leaves,
            rearm: match saved.rearm {
                Rearm::Once => RearmKind::Once,
                Rearm::Every => RearmKind::Every,
                Rearm::Holdoff => RearmKind::Holdoff,
            },
            pre_frames: saved.pre_frames,
            post_frames: saved.post_frames,
            bookmark: false,
            ..TriggerDraft::new(&saved.name)
        };
        if let Some(ms) = saved.holdoff_ms {
            draft.holdoff_ms = ms;
        }
        for action in &saved.actions {
            match action {
                ActionConfig::Bookmark { label } => {
                    draft.bookmark = true;
                    draft.bookmark_label.clone_from(label);
                }
                ActionConfig::Notify { text } => {
                    draft.notify = true;
                    draft.notify_text.clone_from(text);
                }
                ActionConfig::StartTx(job) => draft.tx_actions.push(self.tx(true, job)),
                ActionConfig::StopTx(job) => draft.tx_actions.push(self.tx(false, job)),
                ActionConfig::StartLogging => draft.start_logging = true,
                ActionConfig::StopLogging => draft.stop_logging = true,
                ActionConfig::RunScript { script } => draft.run_script = Some(script.clone()),
            }
        }
        (draft, problem)
    }

    /// A job that no longer exists keeps its number: the start is refused and
    /// the form shows it as deleted.
    fn tx(&mut self, start: bool, job: &JobReference) -> TxActionDraft {
        TxActionDraft {
            start,
            row: Some(self.generators.trigger_number(job)),
        }
    }
}

/// A file name for an object, from its name. `kind` starts one that would not
/// be valid otherwise.
pub(crate) fn file_id(name: &str, kind: &str, taken: &BTreeSet<&str>) -> String {
    let mut stem = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            stem.push(c.to_ascii_lowercase());
        } else if !stem.is_empty() && !stem.ends_with('-') {
            stem.push('-');
        }
    }
    stem.truncate(48);
    let mut stem = stem.trim_end_matches('-').to_owned();
    if !valid_page_name(&stem) {
        stem = format!("{kind}-{stem}").trim_end_matches('-').to_owned();
    }
    let mut id = stem.clone();
    let mut number = 1;
    while taken.contains(id.as_str()) {
        number += 1;
        id = format!("{stem}-{number}");
    }
    id
}

impl TriggerPanel {
    /// Follows the triggers of the open project, given as the text of each
    /// file with unsaved changes included, and returns the changes made here.
    ///
    /// Call it every frame and report each change with
    /// [`Self::change_accepted`]; one that is not accepted is returned again.
    pub(crate) fn follow_project<'a>(
        &mut self,
        files: impl Iterator<Item = (&'a str, &'a str)>,
        names: &mut Names<'_>,
    ) -> Vec<Change> {
        let channels = names.project.channels.iter();
        if !channels.clone().eq(self.channels.iter()) {
            self.channels = channels.map(|name| (*name).to_owned()).collect();
        }
        self.take_over(&files.collect());
        self.hand_back(names);
        for index in 0..self.defs.len() {
            self.resolve(index, names);
        }
        if self.files.changes.is_empty() {
            self.files.error = None;
        }
        self.files
            .changes
            .iter()
            .filter_map(|(id, definition)| {
                let table = match definition {
                    Some(definition) => Some(definition.table().ok()?),
                    None => None,
                };
                Some((id.clone(), table))
            })
            .collect()
    }

    /// Whether the project took over a change, or why not.
    pub(crate) fn change_accepted(&mut self, id: &str, result: Result<(), String>) {
        self.files.error = result.as_ref().err().cloned();
        if result.is_ok() {
            self.files.changes.remove(id);
            // Compare the file next time, also if the change is discarded
            // before the panel has seen it.
            if let Some(seen) = &mut self.files.seen {
                seen.insert(id.to_owned(), String::new());
            }
        }
    }

    /// Takes over files that changed outside the panel.
    fn take_over(&mut self, files: &BTreeMap<&str, &str>) {
        let seen = self.files.seen.get_or_insert_with(BTreeMap::new);
        let same = seen.len() == files.len()
            && seen
                .iter()
                .all(|(id, text)| files.get(id.as_str()) == Some(&text.as_str()));
        if same {
            return;
        }
        let ids: BTreeSet<String> = seen
            .keys()
            .map(String::as_str)
            .chain(files.keys().copied())
            .map(str::to_owned)
            .collect();
        for id in ids {
            let text = files.get(id.as_str()).copied();
            let known = self.files.seen.as_ref().and_then(|seen| seen.get(&id));
            // An edit made here wins until the project has taken it.
            if known.map(String::as_str) == text || self.files.changes.contains_key(&id) {
                continue;
            }
            let position = self
                .defs
                .iter()
                .position(|def| def.file.as_deref() == Some(id.as_str()));
            match text {
                None => {
                    if let Some(index) = position {
                        self.drop_definition(index);
                    }
                }
                Some(text) => {
                    // The project was checked when it was opened.
                    if let Ok(saved) = TriggerDefinition::decode(&id, text) {
                        self.show_saved(position, saved);
                    }
                }
            }
            if let Some(seen) = &mut self.files.seen {
                match text {
                    Some(text) => seen.insert(id, text.to_owned()),
                    None => seen.remove(&id),
                };
            }
        }
    }

    fn show_saved(&mut self, position: Option<usize>, saved: TriggerDefinition) {
        let origin = Origin::Saved(Box::new(saved));
        match position {
            Some(index) if self.defs[index].origin == origin => {}
            Some(index) => {
                self.defs[index].origin = origin;
                self.defs[index].resolved = None;
            }
            // The project is bounded the same way; triggers of this session
            // may leave less room.
            None if self.defs.len() >= MAX_DEFINITIONS => {}
            None => {
                let Origin::Saved(saved) = &origin else {
                    return;
                };
                let key = self.next_key;
                self.next_key += 1;
                self.defs.push(Definition {
                    key,
                    engine_id: TriggerId(0),
                    draft: TriggerDraft::new(&saved.name),
                    enabled: saved.enabled,
                    pending: None,
                    error: None,
                    problem: Some(String::new()),
                    file: Some(saved.id.clone()),
                    resolved: None,
                    origin,
                });
            }
        }
    }

    /// Turns edits made in the panel into changes of files.
    fn hand_back(&mut self, names: &mut Names<'_>) {
        for index in 0..self.defs.len() {
            let def = &self.defs[index];
            // An edit counts once the engine has accepted it. What could not be
            // saved may be possible later, for example once a DBC is assigned.
            if matches!(def.origin, Origin::Saved(_)) || def.pending.is_some() {
                continue;
            }
            let id = def.file.clone().unwrap_or_else(|| {
                let defs = self.defs.iter().filter_map(|def| def.file.as_deref());
                let seen = self.files.seen.iter().flatten().map(|(id, _)| id.as_str());
                let changes = self.files.changes.keys().map(String::as_str);
                let taken = defs.chain(seen).chain(changes).collect();
                file_id(&def.draft.name, "trigger", &taken)
            });
            match names.save(&id, &def.draft, def.enabled) {
                Ok(saved) => {
                    let (resolved, _) = names.load(&saved);
                    let def = &mut self.defs[index];
                    def.file = Some(id.clone());
                    def.resolved = Some(resolved);
                    def.origin = Origin::Saved(Box::new(saved.clone()));
                    self.files.changes.insert(id, Some(saved));
                }
                Err(reason) => self.defs[index].origin = Origin::Session(reason),
            }
        }
    }

    /// Follows changes of channels, DBC files and generators.
    fn resolve(&mut self, index: usize, names: &mut Names<'_>) {
        let def = &self.defs[index];
        let Origin::Saved(saved) = &def.origin else {
            return;
        };
        if def.pending.is_some() {
            return;
        }
        let saved = saved.clone();
        if def.enabled != saved.enabled {
            let key = def.key;
            self.switch(key, saved.enabled);
        }
        let (draft, missing) = names.load(&saved);
        let def = &self.defs[index];
        if def.resolved.as_ref() == Some(&draft) && missing.is_some() == def.problem.is_some() {
            return;
        }
        let problem = missing.or_else(|| {
            let id = TriggerId(self.next_engine_id);
            let config = draft.build_with(id, &self.scripts);
            config
                .and_then(|config| self.check_budget(&config, Some(def.key)))
                .err()
        });
        let was_running = def.problem.is_none();
        let previous = def.engine_id;
        if let Some(problem) = problem {
            if was_running {
                self.enqueue(TriggerCommand::Remove(previous));
            }
            let def = &mut self.defs[index];
            def.resolved = Some(draft.clone());
            def.draft = draft;
            def.problem = Some(problem);
            return;
        }
        let engine_id = self.allocate_engine_id();
        let Ok(config) = draft.build_with(engine_id, &self.scripts) else {
            return;
        };
        let live = self.session.is_some();
        let def = &mut self.defs[index];
        def.resolved = Some(draft.clone());
        let old = std::mem::replace(&mut def.draft, draft);
        def.engine_id = engine_id;
        def.problem = None;
        def.error = None;
        let enabled = def.enabled;
        let command = if was_running {
            if live {
                def.pending = Some((previous, old));
            }
            TriggerCommand::Replace {
                old: previous,
                config,
                enabled,
            }
        } else {
            TriggerCommand::Add { config, enabled }
        };
        self.enqueue(command);
    }

    /// Records a switched trigger as a change of its file.
    pub(super) fn save_enabled(&mut self, key: u64) {
        let Some(def) = self.defs.iter_mut().find(|def| def.key == key) else {
            return;
        };
        let enabled = def.enabled;
        if let Origin::Saved(saved) = &mut def.origin {
            saved.enabled = enabled;
            let change = Some(saved.as_ref().clone());
            self.files.changes.insert(saved.id.clone(), change);
        }
    }

    /// Records a deleted trigger as a deleted file.
    pub(super) fn delete_file(&mut self, id: String) {
        let saved = self.files.seen.as_ref();
        if saved.is_some_and(|seen| seen.contains_key(&id)) {
            self.files.changes.insert(id, None);
        } else {
            self.files.changes.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests;
