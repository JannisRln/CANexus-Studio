//! Interactive Generator on project pages (DEV-012, REQ-TX-021–025).
//!
//! This module edits saved definitions and hands explicit commands to the
//! capture worker. The worker sends on its own thread: drawing, hiding or
//! stalling this view neither sends a frame nor stops one.

mod files;
mod sequences;
pub(crate) mod triggers;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use canexus_core::{
    can::{CanFrame, CanId},
    dbc::import::{DbcMessage, DbcSignal},
    event::ChannelId,
    protocol_plugin::j1939::{
        request::{Request, RequestEffect, RequestError, DEFAULT_PRIORITY, GLOBAL_ADDRESS},
        Pgn,
    },
    transmit::{interactive::InteractiveSnapshot, sequence::SequenceDefinition},
};
use canexus_project::{
    generator_sequence::{SequenceConfig, SignalReference, SignalSource},
    interactive_generator::{
        DbcReference, GeneratorConfig, MessageConfig, MessageGroup, SendMode, MAX_GROUPS,
        MAX_MESSAGES,
    },
    interactive_generator_binding::{row_can_id, LiveValue, ResolvedDbc},
    new_workspace_id,
    trigger_definition::JobReference,
    valid_channel_name, LoadedProject,
};
use canexus_studio::{
    design_system::{
        self,
        components::{self as ds, ButtonKind, StatusKind},
    },
    interactive_generator_host::{self as host, MeasurementIdentities},
    interactive_generator_ui::{
        Action, Channel, DbcChoice, DbcKey, GeneratorUi, Group, Mode, RequestChoice, View,
    },
};
use eframe::egui;

use crate::{
    capture::TxLink,
    dbc_library::{DbcEntry, DbcMessageRef, DbcSlot},
    j1939_transport,
    send_engine::{RowId, TxCommand},
    send_model::default_physical,
};
use files::{Chosen, FileResult, FilesUi};
use sequences::{SequenceRuns, SequencesUi};
use triggers::{Source, TriggerRows};

/// Active transmit jobs by project widget; widgets without any are absent.
pub(crate) type ActiveJobs = BTreeMap<String, usize>;

/// Command tracking of the live measurement, shared by all generator widgets.
#[derive(Default)]
pub(crate) struct GeneratorHost {
    ids: Option<MeasurementIdentities>,
    sequences: SequenceRuns,
    triggers: TriggerRows,
}

impl GeneratorHost {
    /// Follows the live measurement and takes over its newest results.
    fn attach(
        &mut self,
        snapshot: Option<&InteractiveSnapshot>,
    ) -> (Option<&mut MeasurementIdentities>, &mut SequenceRuns) {
        let generation = snapshot.map(|snapshot| snapshot.generation);
        if self.ids.as_ref().map(MeasurementIdentities::generation) != generation {
            self.ids = generation.map(MeasurementIdentities::new);
            self.sequences.clear();
            self.triggers.clear();
        }
        if let (Some(ids), Some(snapshot)) = (&mut self.ids, snapshot) {
            ids.reconcile(snapshot);
        }
        (self.ids.as_mut(), &mut self.sequences)
    }

    /// Whether no widget was shown or used by a trigger in this measurement
    /// yet.
    fn is_idle(&self) -> bool {
        self.ids
            .as_ref()
            .is_none_or(MeasurementIdentities::is_empty)
    }

    /// Rows and sequences of all generators, for the choice in the trigger
    /// form.
    pub(crate) fn trigger_rows(&mut self, sources: &[Source<'_>]) -> Vec<(RowId, String)> {
        self.triggers.names(sources, &mut self.sequences)
    }

    /// The number a trigger action has for a saved job, also a deleted one.
    pub(crate) fn trigger_number(&mut self, job: &JobReference) -> RowId {
        self.triggers.number(job, &mut self.sequences)
    }

    /// The saved form of a job; `None` for a row of the Transmit widget.
    pub(crate) fn trigger_job(&self, number: RowId) -> Option<JobReference> {
        self.triggers.job(number, &self.sequences)
    }

    /// Hands the rows and sequences that triggers use to the running
    /// measurement. Call it after drawing, so that edits of this frame are
    /// included.
    pub(crate) fn publish_trigger_rows(
        &mut self,
        wanted: &BTreeSet<RowId>,
        sources: &[Source<'_>],
        project: &Project<'_>,
        tx: &TxLink,
    ) {
        let (_, snapshot) = tx.interactive_status();
        self.attach(snapshot.as_ref());
        if let (Some(ids), Some(snapshot)) = (&mut self.ids, snapshot) {
            self.triggers.publish(
                wanted,
                sources,
                project,
                ids,
                &mut self.sequences,
                &snapshot,
                tx,
            );
        }
    }

    /// Adds the number of active jobs of each of these widgets that has any.
    pub(crate) fn count_active<'a>(
        &mut self,
        tx: &TxLink,
        widgets: impl Iterator<Item = &'a str>,
        counts: &mut ActiveJobs,
    ) {
        let mut widgets = widgets.peekable();
        if widgets.peek().is_none() || self.is_idle() {
            return;
        }
        let (_, snapshot) = tx.interactive_status();
        let ((Some(ids), sequences), Some(snapshot)) =
            (self.attach(snapshot.as_ref()), snapshot.as_ref())
        else {
            return;
        };
        let published = sequences.published(tx);
        for widget in widgets {
            let jobs = ids.active_jobs(snapshot, widget) + sequences.active(widget, &published);
            if jobs > 0 {
                counts.insert(widget.to_owned(), jobs);
            }
        }
    }

    /// Stops the frames of widgets that were removed from the project, with
    /// their page or alone (REQ-TX-024). `exists` must cover every page.
    pub(crate) fn stop_removed(&mut self, tx: Option<&TxLink>, exists: impl Fn(&str) -> bool) {
        let Some(tx) = tx else {
            self.attach(None);
            return;
        };
        if self.is_idle() {
            return;
        }
        let (_, snapshot) = tx.interactive_status();
        let ((Some(ids), sequences), Some(snapshot)) =
            (self.attach(snapshot.as_ref()), snapshot.as_ref())
        else {
            return;
        };
        let published = sequences.published(tx);
        // A failed stop has requested Stop all already.
        let _ = sequences.stop_removed(&exists, &published, tx);
        if ids
            .stop_removed(snapshot, exists, |request| send(tx, request))
            .is_err()
        {
            tx.request_stop_all();
        }
    }
}

fn send(
    tx: &TxLink,
    request: canexus_core::transmit::interactive::InteractiveRequest,
) -> Result<(), String> {
    tx.send(TxCommand::Interactive(Box::new(request)))
        .map_err(|error| format!("{error:?}"))
}

/// Project data the widgets of one frame share.
pub(crate) struct Project<'a> {
    pub(crate) directory: &'a Path,
    /// Logical project channels in declaration order; the position is the
    /// desktop channel, as for DBC assignments and project captures.
    pub(crate) channels: Vec<&'a str>,
    pub(crate) dbcs: &'a [DbcSlot],
}

impl<'a> Project<'a> {
    pub(crate) fn new(project: &'a LoadedProject, dbcs: &'a [DbcSlot]) -> Self {
        Self {
            directory: project.instance.context().project_dir(),
            channels: project
                .definition
                .channels
                .keys()
                .map(String::as_str)
                .collect(),
            dbcs,
        }
    }
}

impl Project<'_> {
    pub(crate) fn channel_id(&self, name: &str) -> Option<ChannelId> {
        let index = self.channels.iter().position(|channel| *channel == name)?;
        u32::try_from(index).ok().map(ChannelId::new)
    }

    /// Project-relative path of a DBC, the form saved in a definition.
    fn dbc_path(&self, slot: &DbcSlot) -> Option<String> {
        let path = slot
            .entry
            .path
            .as_deref()?
            .strip_prefix(self.directory)
            .ok()?;
        let parts: Option<Vec<_>> = path
            .components()
            .map(|component| component.as_os_str().to_str())
            .collect();
        Some(parts?.join("/")).filter(|path| !path.is_empty())
    }

    fn choices(&self) -> Vec<DbcChoice> {
        // One file assigned to several channels has one slot per channel; its
        // messages are offered once, and the row chooses the channel.
        let mut choices: Vec<DbcChoice> = Vec::new();
        let mut offered = BTreeSet::new();
        for choice in self.all_choices() {
            let key = &choice.key;
            if offered.insert((
                key.path.clone(),
                key.message.clone(),
                key.can_id,
                key.extended,
            )) {
                choices.push(choice);
            }
        }
        choices
    }

    fn all_choices(&self) -> impl Iterator<Item = DbcChoice> + '_ {
        self.dbcs
            .iter()
            .filter(|slot| slot.enabled)
            .filter_map(|slot| Some((slot, self.dbc_path(slot)?)))
            .flat_map(|(slot, path)| {
                slot.entry.messages.iter().map(move |message| DbcChoice {
                    key: DbcKey {
                        path: path.clone(),
                        message: message.message.name.clone(),
                        can_id: message.can_id.raw(),
                        extended: message.can_id.is_extended(),
                    },
                    label: format!("{} · {}", slot.entry.label, message.message.name),
                })
            })
    }

    /// Groups that can be requested: those J1939 defines as information, then
    /// the J1939 messages of the enabled DBCs. Groups whose request clears
    /// faults are not offered.
    fn request_choices(&self) -> Vec<RequestChoice> {
        let standard =
            Pgn::read_only_groups().filter_map(|pgn| Some((pgn, pgn.standard_name()?.to_owned())));
        let from_dbc = self
            .dbcs
            .iter()
            .filter(|slot| slot.enabled)
            .flat_map(|slot| slot.entry.j1939_messages())
            .map(|(pgn, message)| (pgn, message.message.name.clone()));
        let mut offered = BTreeSet::new();
        standard
            .chain(from_dbc)
            .filter(|(pgn, _)| pgn.request_effect() != RequestEffect::ClearsFaults)
            .filter(|(pgn, _)| offered.insert(pgn.raw()))
            .map(|(pgn, name)| RequestChoice { pgn, name })
            .collect()
    }

    /// The row's current definition from a DBC assigned to the row's channel.
    fn resolve(&self, row: &MessageConfig) -> Option<ResolvedDbc> {
        let reference = row.dbc.as_ref()?;
        let channel = self.channel_id(&row.channel)?;
        let id = row_can_id(row)?;
        let (_, entry) = self.message(channel, &reference.path, id, &reference.message)?;
        Some(ResolvedDbc {
            path: reference.path.clone(),
            id,
            message: (*entry.message).clone(),
            definition: entry.definition_id().to_owned(),
        })
    }

    /// A message by its identifier and name, from a DBC assigned to `channel`.
    fn message(
        &self,
        channel: ChannelId,
        path: &str,
        id: CanId,
        name: &str,
    ) -> Option<(&DbcEntry, &DbcMessageRef)> {
        self.dbcs
            .iter()
            .filter(|slot| slot.enabled && slot.scope.applies_to(channel))
            .filter(|slot| self.dbc_path(slot).as_deref() == Some(path))
            .find_map(|slot| {
                let message = slot.entry.message(id)?;
                (message.message.name == name).then_some((&*slot.entry, message))
            })
    }

    fn channel_ids(&self) -> BTreeMap<String, ChannelId> {
        self.channels
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), self.channel_id(name)?)))
            .collect()
    }

    /// Number of channels; no channel has this number.
    pub(crate) fn channel_count(&self) -> u32 {
        u32::try_from(self.channels.len()).unwrap_or(u32::MAX)
    }

    pub(crate) fn channel_name(&self, id: ChannelId) -> Option<&str> {
        self.channels.get(usize::try_from(id.get()).ok()?).copied()
    }

    /// The definition of a signal a sequence or trigger waits for.
    fn signal_source(&self, signal: &SignalReference) -> Result<SignalSource, String> {
        self.labelled_signal_source(signal)
            .map(|(_, source)| source)
    }

    /// The same with the label of the DBC.
    pub(crate) fn labelled_signal_source(
        &self,
        signal: &SignalReference,
    ) -> Result<(String, SignalSource), String> {
        let found = self
            .channel_id(&signal.channel)
            .zip(signal.id())
            .and_then(|(channel, id)| self.message(channel, &signal.path, id, &signal.message));
        let (entry, message) = found.ok_or_else(|| {
            let SignalReference {
                message,
                path,
                channel,
                ..
            } = signal;
            format!("{message} is not in {path} on {channel}")
        })?;
        if !fits_one_frame(message) {
            return Err(format!(
                "{} is sent in several frames; its signals cannot be compared here",
                signal.message
            ));
        }
        let source = SignalSource {
            id: entry.id_match(message),
            message: Arc::clone(&message.message),
        };
        Ok((entry.label.clone(), source))
    }

    /// The saved form of a signal of `message`, if a DBC of the project
    /// assigned to `channel` has it.
    pub(crate) fn signal_reference(
        &self,
        channel: &str,
        message: &DbcMessage,
        signal: &str,
    ) -> Option<SignalReference> {
        let id = self.channel_id(channel)?;
        let slots = self.dbcs.iter().filter(|slot| slot.enabled);
        slots
            .filter(|slot| slot.scope.applies_to(id))
            .find_map(|slot| {
                let path = self.dbc_path(slot)?;
                let mut messages = slot.entry.messages.iter();
                let found = messages.find(|entry| *entry.message == *message)?;
                let reference = SignalReference {
                    channel: channel.to_owned(),
                    path,
                    message: message.name.clone(),
                    can_id: found.can_id.raw(),
                    extended: found.can_id.is_extended(),
                    name: signal.to_owned(),
                };
                self.signal_source(&reference).ok().map(|_| reference)
            })
    }

    /// What a start of the sequence runs now.
    fn compile(
        &self,
        config: &GeneratorConfig,
        sequence: &SequenceConfig,
        channels: &BTreeMap<String, ChannelId>,
    ) -> Result<SequenceDefinition, String> {
        let frame = |row: &MessageConfig| self.frame(row);
        let source = |signal: &SignalReference| self.signal_source(signal);
        sequence
            .compile(config, channels, frame, source)
            .map_err(|problem| problem.to_string())
    }

    /// The frame a row sends now.
    fn frame(&self, row: &MessageConfig) -> Result<CanFrame, String> {
        LiveValue::of(row, self.resolve(row).as_ref()).map(|value| value.frame)
    }

    fn view_channels(&self, tx: Option<&TxLink>, ready: bool) -> Vec<Channel> {
        self.channels
            .iter()
            .zip(0_u32..)
            .map(|(name, index)| Channel {
                key: (*name).to_owned(),
                label: format!("{name} (CAN {})", index + 1),
                problem: match tx {
                    None => Some("Start a measurement first".into()),
                    Some(tx) => tx.target().channel_problem(index).or_else(|| {
                        (!ready).then(|| "Transmission is not ready in this measurement".into())
                    }),
                },
            })
            .collect()
    }
}

/// Whether the message arrives in one CAN frame. Longer messages, usually of
/// J1939, are split by a transport protocol.
fn fits_one_frame(message: &DbcMessageRef) -> bool {
    message.message.length <= if message.pgn.is_some() { 8 } else { 64 }
}

impl sequences::Signals for Project<'_> {
    fn find(&self, text: &str, limit: usize) -> Vec<(String, SignalReference)> {
        let text = text.trim().to_lowercase();
        let several = self.channels.len() > 1;
        let mut found = Vec::new();
        for (name, index) in self.channels.iter().zip(0_u32..) {
            let channel = ChannelId::new(index);
            let slots = self.dbcs.iter().filter(|slot| slot.enabled);
            for slot in slots.filter(|slot| slot.scope.applies_to(channel)) {
                let Some(path) = self.dbc_path(slot) else {
                    continue;
                };
                for message in slot.entry.messages.iter().filter(|m| fits_one_frame(m)) {
                    for signal in &message.message.signals {
                        let mut label = format!("{} · {}", message.message.name, signal.name);
                        if several {
                            label = format!("{name} · {label}");
                        }
                        if !label.to_lowercase().contains(&text) {
                            continue;
                        }
                        let signal = SignalReference {
                            channel: (*name).to_owned(),
                            path: path.clone(),
                            message: message.message.name.clone(),
                            can_id: message.can_id.raw(),
                            extended: message.can_id.is_extended(),
                            name: signal.name.clone(),
                        };
                        found.push((label, signal));
                        if found.len() == limit {
                            return found;
                        }
                    }
                }
            }
        }
        found
    }

    fn unit(&self, signal: &SignalReference) -> Option<String> {
        let source = self.signal_source(signal).ok()?;
        let mut signals = source.message.signals.iter();
        let found = signals.find(|candidate| candidate.name == signal.name)?;
        Some(found.unit.clone()).filter(|unit| !unit.is_empty())
    }
}

/// The live measurement, if any, as one frame of the desktop sees it.
struct Live<'a> {
    ids: Option<&'a mut MeasurementIdentities>,
    runs: &'a mut SequenceRuns,
    snapshot: Option<&'a InteractiveSnapshot>,
    published: &'a sequences::Published,
    tx: Option<&'a TxLink>,
}

/// One widget: its saved definition and its view state.
#[derive(Clone, Default)]
pub(crate) struct GeneratorWidget {
    config: GeneratorConfig,
    ui: GeneratorUi,
    sequences: SequencesUi,
    /// Last problem; stays visible until another action succeeds.
    message: Option<String>,
    files: FilesUi,
    /// Result of the last import or export.
    file_result: Option<FileResult>,
}

impl GeneratorWidget {
    pub(crate) fn new(config: GeneratorConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub(crate) const fn config(&self) -> &GeneratorConfig {
        &self.config
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        widget: &str,
        project: &Project<'_>,
        host: &mut GeneratorHost,
        tx: Option<&TxLink>,
    ) {
        let (ready, snapshot) = tx.map_or((false, None), TxLink::interactive_status);
        let (mut ids, runs) = host.attach(snapshot.as_ref());
        let published = tx.map(|tx| runs.published(tx)).unwrap_or_default();
        let channels = project.view_channels(tx, ready);
        if let Some(Err(error)) = ids.as_mut().map(|ids| ids.register(widget, &self.config)) {
            self.message = Some(error);
        }
        if let Some(message) = &self.message {
            ds::status(ui, StatusKind::Warning, message);
        }
        let sending = ids.as_ref().zip(snapshot.as_ref());
        let sending = sending.map_or(0, |(ids, snapshot)| ids.active_jobs(snapshot, widget));
        let running = (sending, runs.active(widget, &published));
        let content = !self.config.messages.is_empty() || !self.config.sequences.is_empty();
        let chosen = self.sequences.tabs(ui, &self.config, running, |ui| {
            self.files.show(ui, project.directory, content)
        });
        if let Some(chosen) = chosen {
            self.message = self.use_file(chosen, project).err();
        }
        if let Some(result) = &self.file_result {
            let dismissed = ui
                .horizontal_wrapped(|ui| {
                    ds::status(ui, result.kind, &result.text);
                    ds::button(ui, ButtonKind::Quiet, "Dismiss", true).clicked()
                })
                .inner;
            if dismissed {
                self.file_result = None;
            }
        }
        let mut actions = Vec::new();
        let mut sequence_actions = Vec::new();
        if self.sequences.is_open() {
            sequence_actions = design_system::native_scope(ui, |ui| {
                self.sequence_list(ui, widget, project, &channels, runs, &published)
            })
            .inner;
        } else {
            let snapshot = snapshot.as_ref();
            actions = self.table(ui, widget, project, ids.as_deref(), snapshot, &channels);
        }
        let live = Live {
            ids,
            runs,
            snapshot: snapshot.as_ref(),
            published: &published,
            tx,
        };
        let copy = |text| ui.ctx().copy_text(text);
        self.execute(widget, project, live, actions, sequence_actions, copy);
    }

    /// Applies what the user did in this frame: first the edits, then the
    /// starts and stops, then changed values of running rows.
    fn execute(
        &mut self,
        widget: &str,
        project: &Project<'_>,
        live: Live<'_>,
        actions: Vec<Action>,
        sequence_actions: Vec<sequences::Action>,
        copy: impl Fn(String),
    ) {
        let Live {
            ids,
            runs,
            snapshot,
            published,
            tx,
        } = live;
        let mut starts = Vec::new();
        let mut stops = Vec::new();
        let mut failed = false;
        for action in actions {
            match action {
                Action::Start(rows) => starts.push(rows),
                Action::Stop(rows) => stops.push(rows),
                action => {
                    let result = self.edit(&action, project, &copy);
                    failed |= result.is_err();
                    self.message = result.err();
                }
            }
        }
        let mut sequence_starts = Vec::new();
        let mut sequence_stops = Vec::new();
        for action in sequence_actions {
            match action {
                sequences::Action::Start(id) => sequence_starts.push(id),
                sequences::Action::Stop(id) => sequence_stops.push(id),
                action => {
                    let result = self.change(|config| apply_sequence(config, action));
                    failed |= result.is_err();
                    self.message = result.err();
                }
            }
        }
        let (Some(ids), Some(snapshot), Some(tx)) = (ids, snapshot, tx) else {
            return;
        };
        let channels = project.channel_ids();
        // A rejected edit must not start the sequence with its old definition.
        for id in sequence_starts.iter().filter(|_| !failed) {
            let sequence = self.config.sequences.iter().find(|s| s.id == *id);
            let Some(sequence) = sequence else { continue };
            self.message = project
                .compile(&self.config, sequence, &channels)
                .and_then(|definition| runs.start(widget, sequence, definition, published, tx))
                .err();
        }
        for id in &sequence_stops {
            if let Err(error) = runs.stop(widget, id, published, tx) {
                self.message = Some(error);
            }
        }
        if let Err(error) = runs.stop_withdrawn(widget, &self.config, published, tx) {
            self.message = Some(error);
        }
        // Nor may it start the row.
        for rows in starts.iter().filter(|_| !failed) {
            self.message = ids
                .start(
                    snapshot,
                    widget,
                    &self.config,
                    rows,
                    &channels,
                    |row| project.resolve(row),
                    |request| send(tx, request),
                )
                .err();
        }
        stops.push(ids.withdrawn_rows(snapshot, widget, &self.config));
        for rows in stops.iter().filter(|rows| !rows.is_empty()) {
            let result = ids.stop(snapshot, widget, rows, |request| send(tx, request));
            if let Err(error) = result {
                tx.request_stop_all();
                self.message = Some(format!("Stop failed ({error}). Stop all requested."));
            }
        }
        // A full queue is retried with the next frame; the row shows until then
        // that other values are being sent.
        let _ = ids.update_running(
            snapshot,
            widget,
            &self.config,
            |row| project.resolve(row),
            |request| send(tx, request),
        );
    }

    fn use_file(&mut self, chosen: Chosen, project: &Project<'_>) -> Result<(), String> {
        self.file_result = None;
        self.file_result = Some(match chosen {
            Chosen::Export(path) => files::export(&path, &self.config)?,
            Chosen::Import(path) => {
                let (config, result) = files::import(&path, &self.config, &project.channels)?;
                self.config = config;
                result
            }
        });
        Ok(())
    }

    fn table(
        &mut self,
        ui: &mut egui::Ui,
        widget: &str,
        project: &Project<'_>,
        ids: Option<&MeasurementIdentities>,
        snapshot: Option<&InteractiveSnapshot>,
        channels: &[Channel],
    ) -> Vec<Action> {
        let rows: Vec<_> = self
            .config
            .messages
            .iter()
            .map(|row| {
                let status = ids
                    .zip(snapshot)
                    .and_then(|(ids, snapshot)| ids.status(snapshot, widget, &row.id));
                let pending = ids.is_some_and(|ids| ids.is_pending(widget, &row.id));
                let mut message =
                    host::project_message(row, status, pending, project.resolve(row).as_ref());
                if let Some(ids) = ids {
                    if let Some(notice) = ids.notice(widget, &row.id) {
                        message.status.error = Some(notice.to_owned());
                    }
                    if message.status.active {
                        message.status.effective_payload = ids
                            .accepted_payload(widget, &row.id)
                            .map(host::payload_text)
                            .filter(|payload| *payload != message.draft.payload);
                    }
                }
                message
            })
            .collect();
        let groups: Vec<_> = self
            .config
            .groups
            .iter()
            .map(|group| Group {
                id: group.id.clone(),
                name: group.name.clone(),
            })
            .collect();
        self.ui.show(
            ui,
            View {
                widget_key: widget,
                rows: &rows,
                channels,
                groups: &groups,
                dbc: &project.choices(),
                requests: &project.request_choices(),
            },
            |ui, _, signal| {
                let mut value = signal.value;
                let response = ui.add(egui::DragValue::new(&mut value).speed(0.1));
                response.changed().then_some(value)
            },
        )
    }

    fn sequence_list(
        &mut self,
        ui: &mut egui::Ui,
        widget: &str,
        project: &Project<'_>,
        channels: &[Channel],
        runs: &SequenceRuns,
        published: &sequences::Published,
    ) -> Vec<sequences::Action> {
        let config = &self.config;
        // Several steps and sequences may send the same row; encode it once.
        let frames = RefCell::new(BTreeMap::new());
        let ids = project.channel_ids();
        let view = |sequence: &SequenceConfig| {
            let frame = |row: &MessageConfig| {
                let mut frames = frames.borrow_mut();
                let frame = frames.entry(row.id.clone());
                frame.or_insert_with(|| project.frame(row)).clone()
            };
            let source = |signal: &SignalReference| project.signal_source(signal);
            let problem = sequence.compile(config, &ids, frame, source);
            let rows = sequence.messages();
            let mut used = config
                .messages
                .iter()
                .filter(|row| rows.contains(row.id.as_str()));
            let unavailable = used.find_map(|row| {
                let mut channels = channels.iter();
                channels.find(|c| c.key == row.channel)?.problem.clone()
            });
            // Without a frame to send, any channel shows the measurement state.
            let measurement = || {
                let mut problems = channels.iter().map(|channel| channel.problem.clone());
                problems.next().filter(|_| rows.is_empty()).flatten()
            };
            (
                problem.err().map(|problem| problem.to_string()),
                unavailable.or_else(measurement),
            )
        };
        let choices = sequences::Choices {
            config,
            channels: &project.channels,
            signals: project,
        };
        self.sequences
            .show(ui, widget, &choices, runs, published, view)
    }

    fn edit(
        &mut self,
        action: &Action,
        project: &Project<'_>,
        copy: impl FnOnce(String),
    ) -> Result<(), String> {
        self.change(|config| apply(config, action, project, copy))
    }

    /// Applies one edit to a copy, so an invalid result changes nothing.
    fn change(
        &mut self,
        edit: impl FnOnce(&mut GeneratorConfig) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut config = self.config.clone();
        edit(&mut config)?;
        // Includes the size limit of the saved page.
        config.encode()?;
        self.config = config;
        Ok(())
    }
}

fn room(config: &GeneratorConfig, rows: usize) -> Result<(), String> {
    if config.messages.len() + rows > MAX_MESSAGES {
        return Err(format!("A generator holds at most {MAX_MESSAGES} frames"));
    }
    Ok(())
}

/// A new row. It is off and has no schedule running: adding a frame, like
/// opening a project or starting a measurement, never sends anything.
fn new_row(name: String, channel: &str) -> Result<MessageConfig, String> {
    if !valid_channel_name(channel) {
        return Err(format!("{channel}: invalid channel name"));
    }
    Ok(MessageConfig {
        id: new_workspace_id()?,
        name,
        group: None,
        enabled: false,
        channel: channel.to_owned(),
        can_id: 0x123,
        extended: false,
        fd: false,
        brs: false,
        payload: vec![0; 8],
        mode: SendMode::OneShot,
        period_ms: 100,
        delay_ms: 0,
        // A cyclic row repeats until it is stopped.
        repetitions: 0,
        dbc: None,
        waveform: None,
        requested_pgn: None,
    })
}

/// Address that J1939 reserves for the first external diagnostic tool.
pub(crate) const TOOL_ADDRESS: u8 = 0xF9;

/// A request to all ECUs, sent once per Start. It is off, like every new row.
fn request_row(pgn: Pgn, project: &Project<'_>) -> Result<MessageConfig, String> {
    let channel = project
        .channels
        .iter()
        .find(|name| {
            project
                .channel_id(name)
                .is_some_and(|channel| j1939_transport::is_j1939_channel(project.dbcs, channel))
        })
        .or(project.channels.first())
        .ok_or("Add a project channel first")?;
    let name = project
        .request_choices()
        .into_iter()
        .find(|choice| choice.pgn == pgn)
        .map_or_else(|| format!("PGN 0x{:04X}", pgn.raw()), |choice| choice.name);
    let mut row = new_row(format!("Request {name}"), channel)?;
    row.payload = Vec::new();
    row.period_ms = 1000;
    let request = Request {
        pgn,
        source: TOOL_ADDRESS,
        destination: GLOBAL_ADDRESS,
        priority: DEFAULT_PRIORITY,
    };
    set_request(&mut row, request)?;
    Ok(row)
}

fn set_request(row: &mut MessageConfig, request: Request) -> Result<(), String> {
    let id = request.id().map_err(|error| match error {
        RequestError::Priority(_) => "The priority must be 0 to 7".to_owned(),
        RequestError::Source(address) => {
            format!("0x{address:02X} cannot be the source address of this request")
        }
        RequestError::Destination(address) => {
            format!("0x{address:02X} cannot be the destination of this request")
        }
    })?;
    row.requested_pgn = Some(request.pgn.raw());
    row.can_id = id.raw();
    row.extended = true;
    Ok(())
}

/// Start value of the DBC, else a neutral one: physical zero, else the nearest
/// declared limit, else raw zero. Always a value the signal can encode.
fn initial_value(signal: &DbcSignal) -> f64 {
    if let Some(value) = signal.start_value {
        return value;
    }
    let wanted = if signal.minimum < signal.maximum {
        0.0_f64.clamp(signal.minimum, signal.maximum)
    } else {
        0.0
    };
    if signal
        .layout
        .physical_to_raw(signal.conversion, wanted)
        .is_ok()
    {
        wanted
    } else {
        default_physical(signal)
    }
}

/// Whether a row must save this value. A signal without a saved value is sent
/// as raw zero, but a multiplexor without one selects nothing. Leaving out
/// zeros keeps messages with many signals within the size limit of a page.
fn must_save(signal: &DbcSignal, value: f64) -> bool {
    signal.is_multiplexor || value != default_physical(signal)
}

/// Start values of the signals the initial multiplexor values select. Others
/// get theirs when the multiplexor selects them ([`select_start_values`]).
fn initial_values(message: &DbcMessage) -> BTreeMap<String, f64> {
    let values: Vec<f64> = message.signals.iter().map(initial_value).collect();
    let active = message.active_signals(|index| values.get(index).copied());
    message
        .signals
        .iter()
        .zip(values)
        .zip(active)
        .filter(|((signal, value), active)| {
            *active && value.is_finite() && must_save(signal, *value)
        })
        .map(|((signal, value), _)| (signal.name.clone(), value))
        .collect()
}

/// Gives signals the multiplexor now selects their start value of the DBC,
/// unless they have a value. Start values of deselected signals are dropped,
/// because a row saves a limited number of values.
fn select_start_values(message: &DbcMessage, values: &mut BTreeMap<String, f64>) {
    // A start value can itself select further signals. Every pass but the last
    // adds a value of a selected signal, so this ends.
    loop {
        let mut added = false;
        let active = message.active_signals(|index| {
            let signal = &message.signals[index];
            values.get(&signal.name).copied()
        });
        for (signal, active) in message.signals.iter().zip(active) {
            let start = signal.start_value;
            let Some(start) = start.filter(|value| must_save(signal, *value)) else {
                continue;
            };
            if active {
                values.entry(signal.name.clone()).or_insert_with(|| {
                    added = true;
                    start
                });
            } else if values.get(&signal.name) == Some(&start) {
                values.remove(&signal.name);
            }
        }
        if !added {
            break;
        }
    }
}

fn dbc_row(key: &DbcKey, project: &Project<'_>) -> Result<MessageConfig, String> {
    let id = if key.extended {
        CanId::extended(key.can_id)
    } else {
        u16::try_from(key.can_id).ok().and_then(CanId::standard)
    }
    .ok_or("Invalid DBC message identifier")?;
    let (slot, message) = project
        .dbcs
        .iter()
        .filter(|slot| slot.enabled && project.dbc_path(slot).as_deref() == Some(&key.path))
        .find_map(|slot| Some((slot, slot.entry.message(id)?)))
        .filter(|(_, message)| message.message.name == key.message)
        .ok_or("The DBC message is no longer available")?;
    // Prefer a channel the DBC is assigned to; elsewhere it cannot be used.
    let channel = project
        .channels
        .iter()
        .find(|name| {
            project
                .channel_id(name)
                .is_some_and(|channel| slot.scope.applies_to(channel))
        })
        .or(project.channels.first())
        .ok_or("Add a project channel first")?;
    let mut row = new_row(key.message.clone(), channel)?;
    row.can_id = key.can_id;
    row.extended = key.extended;
    row.fd = message.message.length > 8;
    row.payload = Vec::new();
    if let Some(cycle) = message.cycle_time {
        row.period_ms = u64::try_from(cycle.as_millis()).unwrap_or(row.period_ms);
    }
    row.dbc = Some(DbcReference {
        path: key.path.clone(),
        message: key.message.clone(),
        definition: message.definition_id().to_owned(),
        signals: initial_values(&message.message),
    });
    Ok(row)
}

fn apply_sequence(config: &mut GeneratorConfig, action: sequences::Action) -> Result<(), String> {
    use sequences::Action;
    match action {
        Action::Add => {
            let taken = |name: &String| config.sequences.iter().any(|s| s.name == *name);
            let name = (1..)
                .map(|number| format!("Sequence {number}"))
                .find(|name| !taken(name));
            config.sequences.push(SequenceConfig {
                id: new_workspace_id()?,
                name: name.unwrap_or_default(),
                steps: Vec::new(),
            });
        }
        Action::Change(sequence) => {
            let mut saved = config.sequences.iter_mut();
            let saved = saved.find(|saved| saved.id == sequence.id);
            *saved.ok_or("sequence no longer exists")? = sequence;
        }
        Action::Delete(id) => config.sequences.retain(|sequence| sequence.id != id),
        Action::Start(_) | Action::Stop(_) => {}
    }
    Ok(())
}

fn apply(
    config: &mut GeneratorConfig,
    action: &Action,
    project: &Project<'_>,
    copy: impl FnOnce(String),
) -> Result<(), String> {
    match action {
        Action::AddManual => {
            room(config, 1)?;
            let channel = project
                .channels
                .first()
                .ok_or("Add a project channel first")?;
            let name = format!("Frame {}", config.messages.len() + 1);
            config.messages.push(new_row(name, channel)?);
        }
        Action::AddDbc(key) => {
            room(config, 1)?;
            config.messages.push(dbc_row(key, project)?);
        }
        Action::AddRequest(pgn) => {
            room(config, 1)?;
            config.messages.push(request_row(*pgn, project)?);
        }
        Action::Edit(id, draft) => {
            let row = config
                .messages
                .iter_mut()
                .find(|row| row.id == *id)
                .ok_or("message no longer exists")?;
            // Identity and payload of a DBC row come from the DBC message.
            if let Some(request) = draft.request {
                set_request(row, request)?;
            } else if row.dbc.is_none() {
                let digits = draft.can_id.trim();
                let digits = digits
                    .strip_prefix("0x")
                    .or_else(|| digits.strip_prefix("0X"))
                    .unwrap_or(digits);
                row.can_id =
                    u32::from_str_radix(digits, 16).map_err(|_| "Invalid hexadecimal CAN ID")?;
                row.extended = draft.extended;
                row.payload = draft
                    .payload
                    .split_ascii_whitespace()
                    .map(|byte| u8::from_str_radix(byte, 16).map_err(|_| "Invalid payload"))
                    .collect::<Result<_, _>>()?;
            }
            row.fd = draft.fd;
            row.brs = draft.brs;
            row.name.clone_from(&draft.name);
            row.group.clone_from(&draft.group);
            row.enabled = draft.enabled;
            row.channel.clone_from(&draft.channel);
            row.mode = match draft.mode {
                Mode::OneShot => SendMode::OneShot,
                Mode::Cyclic => SendMode::Cyclic,
                Mode::OnChange => SendMode::OnChange,
                Mode::Waveform => SendMode::Waveform,
            };
            row.period_ms = draft.cycle_ms;
            // Single frames cannot wait or count; a delay would prevent the start.
            let single = matches!(draft.mode, Mode::OneShot | Mode::OnChange);
            row.delay_ms = if single { 0 } else { draft.delay_ms };
            row.repetitions = if single { 0 } else { draft.repetitions };
        }
        Action::SignalValue(id, signal, value) => {
            let row = config.messages.iter_mut().find(|row| row.id == *id);
            let row = row.ok_or("message has no DBC signals")?;
            let resolved = project.resolve(row);
            let reference = row.dbc.as_mut().ok_or("message has no DBC signals")?;
            if !value.is_finite() {
                return Err("signal value must be finite".into());
            }
            reference.signals.insert(signal.clone(), *value);
            let message = resolved.map(|dbc| dbc.message);
            let message = message.filter(|message| message.name == reference.message);
            let is_multiplexor = |message: &DbcMessage| {
                let mut signals = message.signals.iter();
                signals.any(|entry| entry.name == *signal && entry.is_multiplexor)
            };
            if let Some(message) = message.filter(|message| is_multiplexor(message)) {
                select_start_values(&message, &mut reference.signals);
            }
        }
        Action::AcceptDbc(ids) => {
            for row in config.messages.iter_mut().filter(|r| ids.contains(&r.id)) {
                let dbc = project
                    .resolve(row)
                    .ok_or("DBC message not available on this channel")?;
                let reference = row.dbc.as_mut().ok_or("message has no DBC signals")?;
                let known = |name: &String| dbc.message.signals.iter().any(|s| s.name == *name);
                reference.signals.retain(|name, _| known(name));
                reference.definition = dbc.definition;
            }
        }
        Action::Duplicate(ids) => {
            room(config, ids.len())?;
            let copies: Vec<_> = config
                .messages
                .iter()
                .filter(|row| ids.contains(&row.id))
                .cloned()
                .collect();
            for mut row in copies {
                row.id = new_workspace_id()?;
                row.name = format!("{} copy", row.name);
                row.enabled = false;
                config.messages.push(row);
            }
        }
        Action::Delete(ids) => config.messages.retain(|row| !ids.contains(&row.id)),
        Action::SetGroup(ids, group) => {
            for row in &mut config.messages {
                if ids.contains(&row.id) {
                    row.group.clone_from(group);
                }
            }
        }
        Action::CreateGroup(name) => {
            if config.groups.len() >= MAX_GROUPS {
                return Err(format!("A generator holds at most {MAX_GROUPS} groups"));
            }
            config.groups.push(MessageGroup {
                id: new_workspace_id()?,
                name: name.clone(),
            });
        }
        Action::Copy(ids) => copy(host::copy_messages(config, ids)?),
        Action::Paste(text) => *config = host::paste_messages(config, text)?,
        Action::Start(_) | Action::Stop(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod acceptance;

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use canexus_core::{
        can::CanFrameFlags,
        dbc::DbcSourceId,
        event::{EventDirection, Observed, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use canexus_project::generator_sequence::{Comparison, OnTimeout, StepConfig};
    use canexus_studio::interactive_generator_ui::Message;

    use super::{sequences::Signals, *};
    use crate::{
        dbc_library::{import_text, ChannelScope},
        send_engine::TxEngine,
    };

    const DBC: &str = r#"VERSION ""
BU_: E
BO_ 100 Muxed: 8 E
 SG_ Sel M : 0|8@1+ (1,0) [0|1] "" E
 SG_ A m0 : 8|8@1+ (1,0) [0|255] "" E
 SG_ B m1 : 8|8@1+ (1,0) [0|255] "" E
BO_ 200 Big: 64 E
 SG_ S : 0|8@1+ (1,0) [0|255] "" E
BO_ 300 Offset: 1 E
 SG_ T : 0|8@1+ (1,5) [0|0] "" E
"#;

    fn slots(channel: u32) -> Vec<DbcSlot> {
        slots_of(channel, DBC)
    }

    pub(crate) fn slots_of(channel: u32, text: &str) -> Vec<DbcSlot> {
        let path = Path::new("/p/dbc/bus.dbc").to_path_buf();
        let id = DbcSourceId::new(1);
        let entry = import_text(id, "bus".into(), Some(path), text, false).unwrap();
        vec![DbcSlot {
            entry: Arc::new(entry),
            enabled: true,
            scope: ChannelScope::Channel(channel),
        }]
    }

    fn project(dbcs: &[DbcSlot]) -> Project<'_> {
        Project {
            directory: Path::new("/p"),
            channels: vec!["Body", "Drive"],
            dbcs,
        }
    }

    fn act(widget: &mut GeneratorWidget, project: &Project<'_>, action: &Action) {
        widget.edit(action, project, |_| {}).unwrap();
    }

    fn draft(widget: &GeneratorWidget, project: &Project<'_>, row: usize) -> Message {
        let row = &widget.config.messages[row];
        host::project_message(row, None, false, project.resolve(row).as_ref())
    }

    #[test]
    fn new_duplicated_and_pasted_rows_are_off() {
        let dbcs = slots(1);
        let project = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        act(&mut widget, &project, &Action::AddManual);
        act(
            &mut widget,
            &project,
            &Action::AddDbc(project.choices()[0].key.clone()),
        );
        assert!(widget.config.messages.iter().all(|row| !row.enabled));
        // Even a row that is switched on yields copies that are off.
        let mut on = draft(&widget, &project, 0).draft;
        on.enabled = true;
        let id = widget.config.messages[0].id.clone();
        act(&mut widget, &project, &Action::Edit(id.clone(), on));
        act(&mut widget, &project, &Action::Duplicate(vec![id.clone()]));
        let mut text = String::new();
        widget
            .edit(&Action::Copy(vec![id]), &project, |copy| text = copy)
            .unwrap();
        act(&mut widget, &project, &Action::Paste(text));
        let on: Vec<_> = widget.config.messages.iter().map(|m| m.enabled).collect();
        assert_eq!(on, [true, false, false, false]);
    }

    #[test]
    fn a_dbc_on_several_channels_is_offered_once() {
        let mut dbcs = slots(0);
        dbcs.extend(slots(1));
        assert_eq!(project(&dbcs).choices().len(), 3);
    }

    #[test]
    fn every_dbc_message_of_the_picker_can_be_encoded() {
        let dbcs = slots(1);
        let project = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        for choice in project.choices() {
            act(&mut widget, &project, &Action::AddDbc(choice.key));
        }
        assert_eq!(widget.config.messages.len(), 3);
        for index in 0..3 {
            let row = &widget.config.messages[index];
            assert_eq!(row.channel, "Drive", "the channel the DBC is assigned to");
            assert_eq!(draft(&widget, &project, index).problem, None);
        }
        assert!(widget.config.messages[1].fd, "64 bytes need CAN FD");

        // Another multiplexor value selects other signals; both keep values.
        let id = widget.config.messages[0].id.clone();
        for (signal, value) in [("A", 7.0), ("Sel", 1.0), ("B", 9.0)] {
            act(
                &mut widget,
                &project,
                &Action::SignalValue(id.clone(), signal.into(), value),
            );
        }
        let names = |widget: &GeneratorWidget| {
            let signals = draft(widget, &project, 0).signals;
            signals.into_iter().map(|s| s.name).collect::<Vec<_>>()
        };
        assert_eq!(names(&widget), ["Sel", "B"]);
        let row = &widget.config.messages[0];
        let value = LiveValue::of(row, project.resolve(row).as_ref()).unwrap();
        assert_eq!(value.frame.data()[..2], [1, 9]);
        act(
            &mut widget,
            &project,
            &Action::SignalValue(id, "Sel".into(), 0.0),
        );
        assert_eq!(names(&widget), ["Sel", "A"]);
        let row = &widget.config.messages[0];
        let value = LiveValue::of(row, project.resolve(row).as_ref()).unwrap();
        assert_eq!(value.frame.data()[..2], [0, 7]);
    }

    #[test]
    fn a_new_row_takes_the_start_values_of_the_dbc() {
        let text = format!(
            "{DBC}BA_DEF_ SG_ \"GenSigStartValue\" INT 0 0;\n\
             BA_ \"GenSigStartValue\" SG_ 100 Sel 1;\n\
             BA_ \"GenSigStartValue\" SG_ 100 A 5;\n"
        );
        let mut dbcs = slots(1);
        let path = Path::new("/p/dbc/bus.dbc").to_path_buf();
        let id = DbcSourceId::new(1);
        let entry = import_text(id, "bus".into(), Some(path), &text, false).unwrap();
        dbcs[0].entry = Arc::new(entry);
        let project = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        act(
            &mut widget,
            &project,
            &Action::AddDbc(project.choices()[0].key.clone()),
        );
        let data = |widget: &GeneratorWidget| {
            let row = &widget.config.messages[0];
            let value = LiveValue::of(row, project.resolve(row).as_ref()).unwrap();
            value.frame.data()[..2].to_vec()
        };
        // The multiplexor selects B, which has no start value.
        assert_eq!(data(&widget), [1, 0]);
        // A gets its start value when the multiplexor selects it.
        let id = widget.config.messages[0].id.clone();
        act(
            &mut widget,
            &project,
            &Action::SignalValue(id.clone(), "Sel".into(), 0.0),
        );
        assert_eq!(data(&widget), [0, 5]);
        // A changed value stays saved while another signal is selected.
        for (signal, value) in [("A", 6.0), ("Sel", 1.0), ("Sel", 0.0)] {
            let action = Action::SignalValue(id.clone(), signal.into(), value);
            act(&mut widget, &project, &action);
        }
        assert_eq!(data(&widget), [0, 6]);
    }

    #[test]
    fn start_values_reach_signals_of_a_nested_multiplexor() {
        let text = r#"VERSION ""
BU_: E
BO_ 100 Nested: 8 E
 SG_ Outer M : 0|8@1+ (1,0) [0|0] "" E
 SG_ Inner m1M : 8|8@1+ (1,0) [0|0] "" E
 SG_ Leaf m3 : 16|8@1+ (1,0) [0|0] "" E
SG_MUL_VAL_ 100 Inner Outer 1-1;
SG_MUL_VAL_ 100 Leaf Inner 3-3;
BA_DEF_ SG_ "GenSigStartValue" INT 0 0;
BA_ "GenSigStartValue" SG_ 100 Inner 3;
BA_ "GenSigStartValue" SG_ 100 Leaf 9;
"#;
        let id = DbcSourceId::new(1);
        let entry = import_text(id, "bus".into(), None, text, false).unwrap();
        let message = entry.message(CanId::standard(100).unwrap()).unwrap();
        let message = &message.message;
        let mut values = initial_values(message);
        let outer = |value| BTreeMap::from([("Outer".to_owned(), value)]);
        assert_eq!(values, outer(0.0));
        values.insert("Outer".into(), 1.0);
        select_start_values(message, &mut values);
        let mut all = outer(1.0);
        all.extend([("Inner".to_owned(), 3.0), ("Leaf".to_owned(), 9.0)]);
        assert_eq!(values, all);
        values.insert("Outer".into(), 0.0);
        select_start_values(message, &mut values);
        assert_eq!(values, outer(0.0));
    }

    #[test]
    fn a_message_with_hundreds_of_selected_signals_can_be_added() {
        use std::fmt::Write;
        let mut text = String::from("VERSION \"\"\nBU_: E\nBO_ 100 Wide: 64 E\n");
        for bit in 0..512 {
            let name = format!("Signal_with_a_long_name_{bit:08}");
            writeln!(text, " SG_ {name} : {bit}|1@1+ (1,0) [0|1] \"\" E").unwrap();
        }
        text.push_str("BA_DEF_ SG_ \"GenSigStartValue\" INT 0 0;\n");
        // The first 100 bits start with 1, more than the former limit of 64.
        for bit in 0..100 {
            let name = format!("Signal_with_a_long_name_{bit:08}");
            writeln!(text, "BA_ \"GenSigStartValue\" SG_ 100 {name} 1;").unwrap();
        }
        let mut dbcs = slots(1);
        let path = Path::new("/p/dbc/bus.dbc").to_path_buf();
        let id = DbcSourceId::new(1);
        let entry = import_text(id, "bus".into(), Some(path), &text, false).unwrap();
        dbcs[0].entry = Arc::new(entry);
        let project = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        let add = Action::AddDbc(project.choices()[0].key.clone());
        act(&mut widget, &project, &add);
        let id = widget.config.messages[0].id.clone();
        let last = "Signal_with_a_long_name_00000511".to_owned();
        act(&mut widget, &project, &Action::SignalValue(id, last, 1.0));
        let shown = draft(&widget, &project, 0);
        assert_eq!((shown.problem, shown.signals.len()), (None, 512));
        let row = &widget.config.messages[0];
        assert_eq!(row.dbc.as_ref().unwrap().signals.len(), 101);
        let value = LiveValue::of(row, project.resolve(row).as_ref()).unwrap();
        let mut expected = [0; 64];
        expected[..12].fill(0xFF);
        expected[12] = 0x0F;
        expected[63] = 0x80;
        assert_eq!(value.frame.data(), expected);
    }

    #[test]
    fn a_large_multiplexed_message_with_start_values_can_be_added() {
        use std::fmt::Write;
        // 510 signals with long names, one selected by each multiplexor value.
        let mut text = String::from(
            "VERSION \"\"\nBU_: E\nBO_ 100 Large: 8 E\n SG_ Sel M : 0|16@1+ (1,0) [0|0] \"\" E\n",
        );
        for value in 0..510 {
            let name = format!("Signal_with_a_long_name_{value:08}");
            writeln!(text, " SG_ {name} m{value} : 16|16@1+ (1,0) [0|0] \"\" E").unwrap();
        }
        text.push_str(
            "BA_DEF_ SG_ \"GenSigStartValue\" INT 0 0;\nBA_DEF_DEF_ \"GenSigStartValue\" 7;\n",
        );
        let mut dbcs = slots(1);
        let path = Path::new("/p/dbc/bus.dbc").to_path_buf();
        let id = DbcSourceId::new(1);
        let entry = import_text(id, "bus".into(), Some(path), &text, false).unwrap();
        dbcs[0].entry = Arc::new(entry);
        let project = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        act(
            &mut widget,
            &project,
            &Action::AddDbc(project.choices()[0].key.clone()),
        );
        let id = widget.config.messages[0].id.clone();
        for selected in 7..207_u8 {
            let action = Action::SignalValue(id.clone(), "Sel".into(), selected.into());
            act(&mut widget, &project, &action);
            let row = &widget.config.messages[0];
            let value = LiveValue::of(row, project.resolve(row).as_ref()).unwrap();
            assert_eq!(value.frame.data()[..4], [selected, 0, 7, 0]);
            assert_eq!(row.dbc.as_ref().unwrap().signals.len(), 2);
        }
    }

    #[test]
    fn a_dbc_row_uses_the_assignment_of_its_own_channel() {
        let dbcs = slots(1);
        let project = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        act(
            &mut widget,
            &project,
            &Action::AddDbc(project.choices()[0].key.clone()),
        );
        let mut other = widget.config.messages[0].clone();
        other.id = "other".into();
        other.channel = "Body".into();
        assert!(project.resolve(&widget.config.messages[0]).is_some());
        assert!(project.resolve(&other).is_none(), "not assigned to Body");
        other
            .dbc
            .as_mut()
            .unwrap()
            .signals
            .insert("Gone".into(), 1.0);
        other.channel = "Drive".into();
        let error = LiveValue::of(&other, project.resolve(&other).as_ref()).unwrap_err();
        assert!(error.contains("Gone"), "{error}");
    }

    #[test]
    fn a_changed_dbc_locks_its_rows_until_it_is_accepted() {
        let dbcs = slots(1);
        let before = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        for name in ["Muxed", "Offset"] {
            let choices = before.choices();
            let choice = choices.iter().find(|c| c.key.message == name).unwrap();
            act(&mut widget, &before, &Action::AddDbc(choice.key.clone()));
        }
        let id = widget.config.messages[0].id.clone();
        let value = Action::SignalValue(id.clone(), "A".into(), 10.0);
        act(&mut widget, &before, &value);
        assert_eq!(draft(&widget, &before, 0).problem, None);

        // Other scaling: the saved 10 would silently become other bytes.
        let text = DBC.replace("A m0 : 8|8@1+ (1,0)", "A m0 : 8|8@1+ (2,0)");
        let dbcs = slots_of(1, &text);
        let after = project(&dbcs);
        let shown = draft(&widget, &after, 0);
        assert!(shown.dbc_changed);
        assert!(shown.problem.unwrap().contains("DBC changed"));
        assert_eq!(shown.signals.len(), 2, "the values can be checked");
        let row = &widget.config.messages[0];
        assert!(LiveValue::of(row, after.resolve(row).as_ref()).is_err());
        let other = draft(&widget, &after, 1);
        assert_eq!((other.dbc_changed, other.problem), (false, None));

        // The lock is saved, and editing a value does not lift it.
        let saved = widget.config.encode().unwrap();
        let mut widget = GeneratorWidget::new(GeneratorConfig::decode(&saved).unwrap());
        act(&mut widget, &after, &value);
        assert!(draft(&widget, &after, 0).dbc_changed);
        act(&mut widget, &after, &Action::AcceptDbc(vec![id.clone()]));
        let shown = draft(&widget, &after, 0);
        assert_eq!((shown.dbc_changed, shown.problem), (false, None));
        assert!(shown.draft.payload.starts_with("00 05"));
        assert!(draft(&widget, &before, 0).dbc_changed);

        // A removed signal cannot block the row for ever.
        let text = DBC.replace(" SG_ A m0 : 8|8@1+ (1,0) [0|255] \"\" E\n", "");
        let dbcs = slots_of(1, &text);
        let removed = project(&dbcs);
        act(&mut widget, &removed, &Action::AcceptDbc(vec![id.clone()]));
        assert_eq!(draft(&widget, &removed, 0).problem, None);
        let missing = widget.edit(&Action::AcceptDbc(vec![id]), &project(&[]), |_| {});
        assert!(missing.is_err(), "nothing to accept without the DBC");
    }

    #[test]
    fn row_edits_reach_the_saved_definition_or_change_nothing() {
        let project = project(&[]);
        let mut widget = GeneratorWidget::default();
        act(&mut widget, &project, &Action::AddManual);
        act(&mut widget, &project, &Action::CreateGroup("Doors".into()));
        let group = widget.config.groups[0].id.clone();
        let mut edited = draft(&widget, &project, 0).draft;
        edited.group = Some(group.clone());
        edited.mode = Mode::Cyclic;
        edited.payload = "01 02 03".into();
        let id = widget.config.messages[0].id.clone();
        act(
            &mut widget,
            &project,
            &Action::Edit(id.clone(), edited.clone()),
        );
        let row = &widget.config.messages[0];
        assert_eq!(row.group, Some(group));
        assert_eq!(row.payload, [1, 2, 3]);
        assert_eq!(row.repetitions, 0, "cyclic means until stopped");
        edited.delay_ms = 250;
        edited.repetitions = 3;
        let edit = Action::Edit(id.clone(), edited.clone());
        act(&mut widget, &project, &edit);
        let shown = draft(&widget, &project, 0).draft;
        assert_eq!((shown.delay_ms, shown.repetitions), (250, 3));
        // Another mode has no delay, which would prevent its start.
        edited.mode = Mode::OneShot;
        act(
            &mut widget,
            &project,
            &Action::Edit(id.clone(), edited.clone()),
        );
        let row = &widget.config.messages[0];
        assert_eq!((row.delay_ms, row.repetitions), (0, 0));

        let saved = widget.config.clone();
        edited.payload = ["00"; 9].join(" ");
        assert!(widget
            .edit(&Action::Edit(id, edited), &project, |_| {})
            .is_err());
        assert_eq!(widget.config, saved);
    }

    #[test]
    fn channels_name_why_they_cannot_send() {
        let project = project(&[]);
        let idle = project.view_channels(None, false);
        assert_eq!(idle[1].label, "Drive (CAN 2)");
        assert!(idle.iter().all(|channel| channel.problem.is_some()));
        let (tx, _commands) = TxLink::detached();
        let live = project.view_channels(Some(&tx), true);
        assert!(live.iter().all(|channel| channel.problem.is_none()));
        let many = Project {
            channels: vec!["A", "B", "C"],
            ..project
        };
        let live = many.view_channels(Some(&tx), true);
        assert!(live[2].problem.is_some(), "no third virtual channel");
    }

    const J1939_DBC: &str = "VERSION \"\"\nBU_: E\n\
        BO_ 2565866496 EEC1: 8 E\n SG_ Speed : 24|16@1+ (0.125,0) [0|8031] \"rpm\" E\n\
        BO_ 2566836992 ClearAll: 8 E\n SG_ X : 0|8@1+ (1,0) [0|255] \"\" E\n\
        BA_DEF_ BO_ \"VFrameFormat\" ENUM \"StandardCAN\",\"ExtendedCAN\",\"reserved\",\"J1939PG\";\n\
        BA_DEF_DEF_ \"VFrameFormat\" \"J1939PG\";\n";

    fn j1939_slots(channel: u32) -> Vec<DbcSlot> {
        let path = Path::new("/p/dbc/truck.dbc").to_path_buf();
        let id = DbcSourceId::new(1);
        let entry = import_text(id, "truck".into(), Some(path), J1939_DBC, false).unwrap();
        vec![DbcSlot {
            entry: Arc::new(entry),
            enabled: true,
            scope: ChannelScope::Channel(channel),
        }]
    }

    #[test]
    fn signals_are_found_by_name_on_the_channels_of_their_dbc() {
        let mut dbcs = j1939_slots(1);
        let project = project(&dbcs);
        let labels = |text: &str, limit| {
            let found = project.find(text, limit).into_iter();
            found.map(|(label, _)| label).collect::<Vec<_>>()
        };
        assert_eq!(labels(" eec1 ", 9), ["Drive · EEC1 · Speed"]);
        assert_eq!(labels("", 1).len(), 1);
        assert_eq!(labels("", 9).len(), 2);
        assert!(labels("Body", 9).is_empty(), "no DBC there");
        let (_, speed) = project.find("speed", 1).remove(0);
        assert_eq!(project.unit(&speed).as_deref(), Some("rpm"));
        let other = |edit: fn(&mut SignalReference)| {
            let mut signal = speed.clone();
            edit(&mut signal);
            project.signal_source(&signal).err().unwrap()
        };
        let missing = "EEC1 is not in dbc/truck.dbc on Body";
        assert_eq!(other(|signal| signal.channel = "Body".into()), missing);
        assert!(other(|signal| signal.can_id += 1).contains("is not in"));
        assert!(other(|signal| signal.message = "X".into()).contains("is not in"));

        let long = J1939_DBC.replace("EEC1: 8 E", "EEC1: 20 E");
        assert_ne!(long, J1939_DBC);
        let id = DbcSourceId::new(1);
        let path = Some(Path::new("/p/dbc/truck.dbc").to_path_buf());
        dbcs[0].entry = Arc::new(import_text(id, "t".into(), path, &long, false).unwrap());
        let project = self::project(&dbcs);
        assert!(project.find("speed", 9).is_empty());
        let error = project.signal_source(&speed).err().unwrap();
        assert!(error.contains("several frames"), "{error}");
    }

    #[test]
    fn a_sequence_sends_after_a_j1939_signal_of_any_sender_has_its_value() {
        let dbcs = j1939_slots(1);
        let project = project(&dbcs);
        let mut row = new_row("Answer".into(), "Drive").unwrap();
        row.enabled = true;
        let sequence = SequenceConfig {
            id: "s".into(),
            name: "Speed".into(),
            steps: vec![
                StepConfig::WaitForSignal {
                    signal: Some(project.find("speed", 1).remove(0).1),
                    compare: Comparison::Equal,
                    value: 100.5,
                    timeout_ms: 100,
                    on_timeout: OnTimeout::Fail,
                },
                StepConfig::Send {
                    message: row.id.clone(),
                },
            ],
        };
        let mut config = GeneratorConfig::default();
        config.messages.push(row);
        let definition = project
            .compile(&config, &sequence, &project.channel_ids())
            .unwrap();
        let ms = Duration::from_millis;
        let received = |at: u64, direction, rpm: f64| {
            let raw = ((rpm / 0.125) as u16).to_le_bytes();
            let data = [0, 0, 0, raw[0], raw[1], 0, 0, 0];
            // The DBC declares sender 0 and priority 6.
            let id = CanId::extended(0x0CF0_0421).unwrap();
            Observed {
                id: RawEventId {
                    source: SourceId::new(0),
                    sequence: at,
                },
                channel: ChannelId::new(1),
                direction,
                timestamp: EventTimestamp::new(
                    at,
                    ClockDomainId::new(1),
                    TimestampResolution::new(1_000_000, 1).unwrap(),
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                value: CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &data).unwrap(),
            }
        };
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), ms(0));
        let def = Box::new(definition);
        engine.apply(TxCommand::SeqStart { id: 1, def }, ms(0));
        let mut sent = Vec::new();
        for (at, direction, rpm) in [
            (10, EventDirection::Rx, 100.0),
            (20, EventDirection::Tx, 100.5),
            (30, EventDirection::Rx, 100.5),
        ] {
            engine.step(ms(at), 16);
            engine.feed_frames(&[received(at, direction, rpm)], ms(at));
            sent.push(engine.step(ms(at + 1), 16).len());
        }
        assert_eq!(sent, [0, 0, 1]);
    }

    #[test]
    fn requests_are_offered_by_name_without_those_that_clear_faults() {
        let dbcs = j1939_slots(1);
        let choices = project(&dbcs).request_choices();
        let name = |pgn| {
            let choice = choices.iter().find(|choice| choice.pgn.raw() == pgn);
            choice.map(|choice| choice.name.as_str())
        };
        assert_eq!(name(0xFEEC), Some("Vehicle identification"));
        assert_eq!(name(0xF004), Some("EEC1"), "from the DBC");
        // DM11 has another name in this DBC and is still recognized.
        assert_eq!(dbcs[0].entry.j1939_messages().count(), 2);
        assert_eq!(name(0xFED3), None);
    }

    #[test]
    fn a_new_request_is_off_addressed_to_all_and_editable() {
        let dbcs = j1939_slots(1);
        let project = project(&dbcs);
        let mut widget = GeneratorWidget::default();
        act(
            &mut widget,
            &project,
            &Action::AddRequest(Pgn::new(0xF004).unwrap()),
        );
        let row = widget.config.messages[0].clone();
        assert_eq!(row.name, "Request EEC1");
        assert!(!row.enabled);
        assert_eq!(row.mode, SendMode::OneShot);
        assert_eq!(row.channel, "Drive", "the channel with the J1939 DBC");
        let shown = draft(&widget, &project, 0);
        assert_eq!(shown.problem, None);
        assert_eq!(shown.draft.can_id, "0x18EAFFF9");
        assert_eq!(
            (shown.draft.dlc, shown.draft.payload.as_str()),
            (3, "04 F0 00")
        );
        assert_eq!(shown.draft.validate(), Ok(()));

        let mut edited = shown.draft;
        edited.request = Some(Request {
            pgn: Pgn::new(0xFEEC).unwrap(),
            source: 0xFA,
            destination: 0x00,
            priority: 3,
        });
        edited.mode = Mode::Cyclic;
        let edit = Action::Edit(row.id.clone(), edited.clone());
        act(&mut widget, &project, &edit);
        let shown = draft(&widget, &project, 0);
        assert_eq!(shown.problem, None);
        assert_eq!(shown.draft.can_id, "0xCEA00FA");
        assert_eq!(shown.draft.payload, "EC FE 00");

        // Repeating an unknown group is shown as a problem, not started.
        let request = edited.request.as_mut().unwrap();
        request.pgn = Pgn::new(0xFF10).unwrap();
        act(
            &mut widget,
            &project,
            &Action::Edit(row.id.clone(), edited.clone()),
        );
        let problem = draft(&widget, &project, 0).problem.unwrap();
        assert!(problem.contains("read-only"), "{problem}");

        // An impossible address changes nothing.
        let saved = widget.config.clone();
        edited.request.as_mut().unwrap().source = GLOBAL_ADDRESS;
        let error = widget
            .edit(&Action::Edit(row.id, edited), &project, |_| {})
            .unwrap_err();
        assert!(error.contains("0xFF"), "{error}");
        assert_eq!(widget.config, saved);
    }
}
