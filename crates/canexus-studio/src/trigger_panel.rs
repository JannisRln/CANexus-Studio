//! egui rendering and command logic of the Trigger panel (DEV-041).
//!
//! The panel owns the editable trigger list. Definitions are built only with
//! the typed builder from form controls (see [`crate::trigger_model`]); there
//! is no text syntax. It talks to the trigger host of the running capture
//! through a [`TriggerLink`]: commands go through a bounded queue (a local
//! outbox retries when it is full) and the status is a published snapshot, so
//! the UI thread never blocks and never evaluates triggers.
//!
//! # Lifecycle
//!
//! Definitions live in this panel. With an open project they are saved as its
//! files (see [`project`]); otherwise they end with the application, and they
//! are not part of the saved workspace layout. Each capture session has a
//! fresh engine. When a new session starts the panel re-sends every
//! definition, so engine state (counters, snapshots, bookmarks, history)
//! starts from zero while definitions are kept. After a capture stops, the
//! last status stays visible until the next session starts.

pub(crate) mod project;

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::Arc,
};

use canexus_core::{
    can::CanFrame,
    event::Observed,
    measurement::MeasurementObjectKey as SignalKey,
    trigger::{SnapshotFlags, TriggerConfig, TriggerId, TriggerSnapshot},
};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, ChromeKind, StatusKind},
};
use eframe::egui;

use crate::{
    capture::{TriggerLink, TriggerSendError},
    dbc_library::DbcLibrary,
    diagnostics::hex,
    send_engine::{RowId, FIRST_GENERATOR_ROW},
    trigger_host::{
        LoggingOutcome, LoggingRequest, ScriptOutcome, ScriptRequest, TriggerCommand,
        TriggerRowStatus, TriggerStatus, MAX_BOOKMARKS, MAX_DEFINITIONS, MAX_NOTIFICATIONS,
        MAX_SNAPSHOTS,
    },
    trigger_model::{
        buffer_bound, engine_buffer_limit, engine_slot_limit, BusDraft, Combine, DirectionFilter,
        FrameDraft, LeafDraft, LeafKind, RearmKind, ScriptRegistry, SignalDraft, SignalSource,
        SignalTestKind, TestDraft, TriggerDraft, TxActionDraft, ValueDraft, ValueSignal,
        BUS_EVENTS, COMPARE_OPS, MAX_CAPTURE_FRAMES, MAX_GROUP_LEAVES, MAX_TX_ACTIONS,
        MAX_WINDOW_MS,
    },
};

use project::{Files, Origin};

/// Maximum DBC messages offered in the picker at once.
const PICKER_LIMIT: usize = 200;
/// Payload bytes drawn per frame line of a snapshot detail.
const DETAIL_BYTES: usize = 8;
/// Frames drawn per snapshot detail section.
const DETAIL_FRAMES: usize = 40;
/// Commands the outbox may hold; larger bursts are dropped with a message.
const OUTBOX_LIMIT: usize = 4 * MAX_DEFINITIONS + 8;

/// One definition in the list.
struct Definition {
    /// Stable identity inside the panel.
    key: u64,
    /// Identifier of the current engine slot (changes on edit).
    engine_id: TriggerId,
    draft: TriggerDraft,
    enabled: bool,
    /// An edit the engine has not confirmed yet: the previous slot and draft,
    /// restored if the engine rejects the new definition.
    pending: Option<(TriggerId, TriggerDraft)>,
    /// Why the last edit was rejected by the engine.
    error: Option<String>,
    /// Why it is not in the engine: something it uses is missing.
    problem: Option<String>,
    /// Name of its project file without the extension.
    file: Option<String>,
    origin: Origin,
    /// The saved definition as last resolved against the project.
    resolved: Option<TriggerDraft>,
}

/// The open editor form.
struct Editor {
    /// Definition being edited, or `None` for a new one.
    target: Option<u64>,
    draft: TriggerDraft,
    error: Option<String>,
    picker_filter: String,
    /// The condition a signal is being chosen for.
    picking: Option<usize>,
}

impl Editor {
    fn new(target: Option<u64>, draft: TriggerDraft) -> Self {
        Self {
            target,
            draft,
            error: None,
            picker_filter: String::new(),
            picking: None,
        }
    }
}

/// State of the Trigger panel.
pub struct TriggerPanel {
    defs: Vec<Definition>,
    next_key: u64,
    next_engine_id: u32,
    editor: Option<Editor>,
    outbox: VecDeque<TriggerCommand>,
    session: Option<u64>,
    status: Arc<TriggerStatus>,
    selected_snapshot: Option<(TriggerId, u64)>,
    message: Option<String>,
    /// A command was lost; the engine no longer matches the definitions.
    out_of_sync: bool,
    files: Files,
    /// Channels of the project in the order of their numbers.
    channels: Vec<String>,
    /// Script references carried by InvokeScript actions.
    scripts: ScriptRegistry,
    /// Script expressions of the open project, offered by the editor.
    project_scripts: Vec<String>,
    /// Evaluate triggers on replayed frames (opt-in, off by default).
    replay_enabled: bool,
    /// The link in use belongs to an offline replay, not a live capture.
    replay_source: bool,
    /// The button that chooses a signal was pressed.
    pick_request: bool,
}

impl Default for TriggerPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl TriggerPanel {
    /// An empty panel with no triggers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            defs: Vec::new(),
            next_key: 1,
            next_engine_id: 1,
            editor: None,
            outbox: VecDeque::new(),
            session: None,
            status: Arc::new(TriggerStatus::default()),
            selected_snapshot: None,
            message: None,
            out_of_sync: false,
            files: Files::default(),
            channels: Vec::new(),
            scripts: ScriptRegistry::default(),
            project_scripts: Vec::new(),
            replay_enabled: false,
            replay_source: false,
            pick_request: false,
        }
    }

    /// Rows that Start TX and Stop TX actions name, including a definition the
    /// engine still uses until it confirms an edit.
    #[must_use]
    pub fn tx_rows(&self) -> BTreeSet<RowId> {
        self.defs
            .iter()
            .flat_map(|def| {
                let previous = def.pending.as_ref().map(|(_, draft)| draft);
                std::iter::once(&def.draft).chain(previous)
            })
            .flat_map(|draft| &draft.tx_actions)
            .filter_map(|action| action.row)
            .collect()
    }

    /// Whether the user wants to choose a signal, once per request.
    pub(crate) fn take_pick_request(&mut self) -> bool {
        std::mem::take(&mut self.pick_request)
    }

    /// Whether the editor still waits for a signal.
    pub(crate) fn is_picking(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.picking.is_some())
    }

    /// Puts the chosen signal into the condition it was requested for.
    pub(crate) fn picked(&mut self, signal: ValueSignal) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let leaves = &mut editor.draft.leaves;
        let leaf = editor
            .picking
            .take()
            .and_then(|index| leaves.get_mut(index));
        if let Some(LeafDraft::Value(value)) = leaf {
            value.signal = Some(Box::new(signal));
        }
    }

    /// Triggers that are on, with the signals whose values they need.
    pub(crate) fn measured(&self) -> impl Iterator<Item = (&str, Vec<&SignalKey>)> {
        let active = |def: &&Definition| def.enabled && def.problem.is_none();
        self.defs.iter().filter(active).map(|def| {
            let leaves = def.draft.leaves.iter();
            let signals = leaves.filter_map(|leaf| match leaf {
                LeafDraft::Value(value) => Some(&value.signal.as_ref()?.meta.key),
                _ => None,
            });
            (def.draft.name.as_str(), signals.collect())
        })
    }

    fn starts_tx(&self) -> bool {
        let mut actions = self.defs.iter().flat_map(|def| &def.draft.tx_actions);
        actions.any(|action| action.start)
    }

    /// Whether the form is open and offers rows.
    #[must_use]
    pub const fn is_editing(&self) -> bool {
        self.editor.is_some()
    }

    /// Tells the panel whether the link it gets is an offline replay's.
    pub fn set_replay_source(&mut self, replay: bool) {
        self.replay_source = replay;
    }

    /// Whether triggers are evaluated during an offline replay.
    #[must_use]
    pub fn replay_enabled(&self) -> bool {
        self.replay_enabled
    }

    /// Sets the project scripts the editor offers for the script action.
    pub fn set_project_scripts(&mut self, scripts: Vec<String>) {
        self.project_scripts = scripts;
    }

    /// The project script expression an InvokeScript action refers to.
    #[must_use]
    pub fn script_expression(&self, id: canexus_core::trigger::ScriptId) -> Option<String> {
        self.scripts.expression(id)
    }

    /// Reports what the Script Manager did with a forwarded script request,
    /// so the worker counts it and notifies. Dropped when no session is live.
    pub fn report_script(&mut self, request: ScriptRequest, outcome: ScriptOutcome) {
        self.enqueue(TriggerCommand::ScriptOutcome { request, outcome });
    }

    /// Number of defined triggers.
    #[cfg(test)]
    pub(crate) fn definition_count(&self) -> usize {
        self.defs.len()
    }

    fn allocate_engine_id(&mut self) -> TriggerId {
        let id = self.next_engine_id;
        self.next_engine_id = self.next_engine_id.saturating_add(1);
        TriggerId(id)
    }

    fn enqueue(&mut self, command: TriggerCommand) {
        if self.session.is_none() {
            return;
        }
        if self.outbox.len() >= OUTBOX_LIMIT {
            self.out_of_sync = true;
            return;
        }
        self.outbox.push_back(command);
    }

    /// Reports what the UI did with a forwarded logging request, so the
    /// worker counts it and notifies. Dropped when no session is live.
    pub fn report_logging(&mut self, request: LoggingRequest, outcome: LoggingOutcome) {
        self.enqueue(TriggerCommand::LoggingOutcome { request, outcome });
    }

    /// Engine slots and buffer frames the definitions use, leaving out
    /// `exclude`. The engine frees a slot on deletion and swaps it in place
    /// on an edit, so the definitions are the whole budget.
    fn budget(&self, exclude: Option<u64>) -> (usize, usize) {
        self.defs
            .iter()
            .filter(|def| Some(def.key) != exclude && def.problem.is_none())
            .filter_map(|def| def.draft.build_with(def.engine_id, &self.scripts).ok())
            .fold((0, 0), |(slots, frames), config| {
                (slots + 1, frames + buffer_bound(&config))
            })
    }

    /// Refuses a new engine slot that would exceed the slot or buffer limit.
    fn check_budget(&self, config: &TriggerConfig, exclude: Option<u64>) -> Result<(), String> {
        let (slots, frames) = self.budget(exclude);
        if slots >= engine_slot_limit() {
            return Err(format!(
                "All {} engine trigger slots are used; delete a trigger first",
                engine_slot_limit()
            ));
        }
        let bound = buffer_bound(config);
        if frames.saturating_add(bound) > engine_buffer_limit() {
            return Err(format!(
                "Pre/post capture buffers would exceed the engine budget ({} of {} frames \
                 reserved, this trigger needs {bound}); lower the frame counts or delete a \
                 trigger with capture",
                frames,
                engine_buffer_limit()
            ));
        }
        Ok(())
    }

    /// Adds a trigger from a draft (enabled), validating it first.
    pub fn add_definition(&mut self, draft: TriggerDraft) -> Result<u64, String> {
        if self.defs.len() >= MAX_DEFINITIONS {
            return Err(format!("At most {MAX_DEFINITIONS} triggers"));
        }
        let engine_id = self.allocate_engine_id();
        let config = draft.build_with(engine_id, &self.scripts)?;
        self.check_budget(&config, None)?;
        let key = self.next_key;
        self.next_key += 1;
        self.defs.push(Definition {
            key,
            engine_id,
            draft,
            enabled: true,
            pending: None,
            error: None,
            problem: None,
            file: None,
            origin: Origin::Edited,
            resolved: None,
        });
        self.enqueue(TriggerCommand::Add {
            config,
            enabled: true,
        });
        Ok(key)
    }

    /// Replaces a definition. The engine swaps the trigger atomically under a
    /// new identifier, which resets this trigger's counters and history; a
    /// rejected edit keeps the previous version running.
    pub fn update_definition(&mut self, key: u64, draft: TriggerDraft) -> Result<(), String> {
        let new_id = TriggerId(self.next_engine_id);
        let config = draft.build_with(new_id, &self.scripts)?;
        let index = self
            .defs
            .iter()
            .position(|def| def.key == key)
            .ok_or("The trigger no longer exists")?;
        if self.defs[index].pending.is_some() {
            return Err("The previous edit of this trigger is still being applied".to_owned());
        }
        self.check_budget(&config, Some(key))?;
        self.next_engine_id = self.next_engine_id.saturating_add(1);
        let old_id = self.defs[index].engine_id;
        let enabled = self.defs[index].enabled;
        let old_draft = std::mem::replace(&mut self.defs[index].draft, draft);
        self.defs[index].engine_id = new_id;
        self.defs[index].error = None;
        self.defs[index].origin = Origin::Edited;
        if self.defs[index].problem.take().is_some() {
            // The engine did not have the previous version.
            self.enqueue(TriggerCommand::Add { config, enabled });
            return Ok(());
        }
        if self.session.is_some() {
            self.defs[index].pending = Some((old_id, old_draft));
        }
        // One command: the host retires the old slot only after the engine
        // accepted the new definition.
        self.enqueue(TriggerCommand::Replace {
            old: old_id,
            config,
            enabled,
        });
        Ok(())
    }

    /// Deletes a definition.
    pub fn remove_definition(&mut self, key: u64) {
        if let Some(index) = self.defs.iter().position(|def| def.key == key) {
            if let Some(file) = self.defs[index].file.clone() {
                self.delete_file(file);
            }
            self.drop_definition(index);
        }
    }

    /// Removes a definition and its open form, not its file.
    fn drop_definition(&mut self, index: usize) {
        let def = self.defs.remove(index);
        if self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.target == Some(def.key))
        {
            self.editor = None;
        }
        if def.problem.is_none() {
            self.enqueue(TriggerCommand::Remove(def.engine_id));
        }
    }

    /// Enables or disables a definition.
    pub fn set_enabled(&mut self, key: u64, enabled: bool) {
        self.switch(key, enabled);
        self.save_enabled(key);
    }

    fn switch(&mut self, key: u64, enabled: bool) {
        if let Some(def) = self.defs.iter_mut().find(|def| def.key == key) {
            def.enabled = enabled;
            let id = def.engine_id;
            if def.problem.is_none() {
                self.enqueue(TriggerCommand::SetEnabled(id, enabled));
            }
        }
    }

    /// Re-arms a `Once` trigger.
    pub fn rearm(&mut self, key: u64) {
        if let Some(def) = self.defs.iter().find(|def| def.key == key) {
            let id = def.engine_id;
            self.enqueue(TriggerCommand::Rearm(id));
        }
    }

    /// Follows the capture links: `live` is the running capture's link and
    /// `last` the link of the most recent capture, which stays readable after
    /// the capture ended so its final status (flushed snapshots, last
    /// counters) is still shown. A new live session is detected here and gets
    /// every definition re-sent to its fresh engine. Never blocks.
    pub fn sync(&mut self, live: Option<&TriggerLink>, last: Option<&TriggerLink>) {
        let Some(link) = live else {
            // No live capture: queue nothing, keep showing the last status.
            self.session = None;
            self.outbox.clear();
            if let Some(last) = last {
                self.status = last.status();
            }
            return;
        };
        if self.session != Some(link.session()) {
            self.session = Some(link.session());
            self.outbox.clear();
            self.status = Arc::new(TriggerStatus::default());
            self.selected_snapshot = None;
            self.out_of_sync = false;
            for def in &mut self.defs {
                def.pending = None;
            }
            let commands: Vec<TriggerCommand> = self
                .defs
                .iter()
                .filter(|def| def.problem.is_none())
                .filter_map(|def| {
                    def.draft
                        .build_with(def.engine_id, &self.scripts)
                        .ok()
                        .map(|config| TriggerCommand::Add {
                            config,
                            enabled: def.enabled,
                        })
                })
                .collect();
            self.outbox.extend(commands);
        }
        while let Some(command) = self.outbox.pop_front() {
            match link.send(command.clone()) {
                Ok(()) => {}
                Err(TriggerSendError::QueueFull) => {
                    self.outbox.push_front(command);
                    break;
                }
                Err(TriggerSendError::Closed) => {
                    self.outbox.clear();
                    break;
                }
            }
        }
        self.status = link.status();
        self.resolve_replacements();
    }

    /// Settles edits the engine has answered. A rejected replacement restores
    /// the previous slot and draft (the old trigger kept running) and keeps
    /// the engine's reason for the list.
    fn resolve_replacements(&mut self) {
        let status = Arc::clone(&self.status);
        let mut cleanup = Vec::new();
        for def in &mut self.defs {
            let Some((old_id, _)) = &def.pending else {
                continue;
            };
            let old_id = *old_id;
            let Some(row) = status.rows.iter().find(|row| row.id == def.engine_id) else {
                continue;
            };
            if let Some(error) = &row.error {
                let rejected = def.engine_id;
                if let Some((_, draft)) = def.pending.take() {
                    def.draft = draft;
                }
                def.engine_id = old_id;
                def.error = Some(format!("Edit rejected, previous version kept: {error}"));
                cleanup.push(rejected);
            } else {
                def.pending = None;
            }
        }
        for id in cleanup {
            self.enqueue(TriggerCommand::Remove(id));
        }
    }

    /// Latest status (tests).
    #[cfg(test)]
    pub(crate) fn status(&self) -> &Arc<TriggerStatus> {
        &self.status
    }

    /// Draws the panel and returns a Trace sequence to jump to, if a bookmark
    /// was clicked.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        link: Option<&TriggerLink>,
        last: Option<&TriggerLink>,
        library: &DbcLibrary,
        send_rows: &[(RowId, String)],
    ) -> Option<u64> {
        design_system::native_scope(ui, |ui| {
            self.show_contents(ui, link, last, library, send_rows)
        })
        .inner
    }

    fn show_contents(
        &mut self,
        ui: &mut egui::Ui,
        link: Option<&TriggerLink>,
        last: Option<&TriggerLink>,
        library: &DbcLibrary,
        send_rows: &[(RowId, String)],
    ) -> Option<u64> {
        self.sync(link, last);
        if link.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        }
        let mut jump = None;
        egui::ScrollArea::vertical()
            .id_salt("trigger-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.header(ui, link.is_some());
                if self.editor.is_some() {
                    self.editor_ui(ui, library, send_rows);
                    ui.separator();
                }
                let results = self.has_results();
                if self.defs.is_empty() && !results {
                    if self.editor.is_none() {
                        components::empty_state_with_icon(
                            ui,
                            ToolbarIcon::Bolt,
                            "No triggers yet",
                            "A trigger watches the measurement for a condition, such as a CAN ID, \
                             a signal or an ECU variable, and then acts: bookmark, notify, keep the frames \
                             around it, send, record or run a script. Triggers are saved with \
                             the project.",
                        );
                    }
                } else {
                    self.list_ui(ui);
                    ui.separator();
                    if results {
                        jump = self.bookmarks_ui(ui);
                        self.notifications_ui(ui);
                        self.snapshots_ui(ui);
                    } else {
                        components::empty_state(
                            ui,
                            "No bookmarks, notifications or snapshots yet.",
                        );
                    }
                }
                Self::action_counters(ui, &self.status);
                ui.add_space(4.0);
                components::tree_branch(ui, "trigger-details", "Limits and rules", |ui| {
                    self.rules_ui(ui);
                });
            });
        jump
    }

    /// Whether a trigger of this session left something to look at, including
    /// results that were dropped.
    fn has_results(&self) -> bool {
        let status = &self.status;
        !status.bookmarks.is_empty()
            || !status.notifications.is_empty()
            || !status.snapshots.is_empty()
            || status.bookmarks_dropped != 0
            || status.notifications_dropped != 0
            || status.snapshots_dropped != 0
    }

    fn header(&mut self, ui: &mut egui::Ui, live: bool) {
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            let can_add = self.defs.len() < MAX_DEFINITIONS && self.editor.is_none();
            if components::button(ui, ButtonKind::Primary, "Add trigger", can_add).clicked() {
                let draft = TriggerDraft::new(format!("Trigger {}", self.next_key));
                self.editor = Some(Editor::new(None, draft));
            }
            let text = if live && self.replay_source {
                format!("Replay · {} frame(s) evaluated", self.status.engine.frames)
            } else if live {
                format!(
                    "Capture running · {} frame(s) evaluated",
                    self.status.engine.frames
                )
            } else {
                "No live capture: triggers apply when capture starts".to_owned()
            };
            components::status(
                ui,
                if live {
                    StatusKind::Info
                } else {
                    StatusKind::Neutral
                },
                &text,
            );
            components::checkbox(
                ui,
                &mut self.replay_enabled,
                "Evaluate triggers during replay",
            )
            .on_hover_text(
                "Off by default. When on, an open offline recording feeds its replayed \
                     frames to the triggers (live capture takes precedence). Bookmark, Notify \
                     and Run script run; Start/Stop TX and logging never run in a replay. A \
                     seek, stop or loop restarts evaluation; time conditions follow the \
                     recording's timestamps.",
            );
        });
        let status = &self.status;
        if status.batches_shed > 0 || status.bus_events_shed > 0 || status.values_lost > 0 {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!(
                    "Trigger evaluation fell behind: {} batch(es), {} frame(s), {} bus \
                     event(s) and {} measured value(s) were never evaluated in this session",
                    status.batches_shed,
                    status.frames_shed,
                    status.bus_events_shed,
                    status.values_lost
                ),
            );
        }
        if self.out_of_sync {
            components::status(
                ui,
                StatusKind::Error,
                "Trigger commands were lost: the running engine is out of sync with these \
                 definitions. Restart capture.",
            );
        }
        if live && self.status.tx_paused && self.starts_tx() {
            ui.horizontal_wrapped(|ui| {
                components::status(
                    ui,
                    StatusKind::Warning,
                    "Stop all was used: triggers start no transmission",
                );
                if components::button(ui, ButtonKind::Secondary, "Resume Start TX", true).clicked()
                {
                    self.enqueue(TriggerCommand::ResumeTx);
                }
            });
        }
        if let Some(error) = &self.files.error {
            let text = format!("Changes are not part of the project yet: {error}");
            components::status(ui, StatusKind::Warning, &text);
        }
        if let Some(message) = self.message.as_ref().or(self.status.notice.as_ref()) {
            components::status(ui, StatusKind::Warning, message);
        }
    }

    /// Engine budget and the rules of the actions, on demand.
    fn rules_ui(&self, ui: &mut egui::Ui) {
        ui.label(
            "Triggers are saved with the project, one file each. Those that are on work \
             from the next measurement start, also if they send or record. Starting \
             a measurement again resets counters, bookmarks and snapshots.",
        );
        ui.label(
            "Start TX requires measurement TX readiness; a trigger never enables it. \
             Stop TX is always allowed. After Stop all, triggers start nothing until you \
             choose Resume Start TX or start the next measurement. Start logging and Run script apply on the next UI \
             frame; logging does not record earlier frames, and a script starts only if it \
             is enabled and its launch is approved in the Script Manager.",
        );
        ui.label(
            "Measured values reach a trigger shortly after the messages that carried them: \
             ECU variables and computed signals usually within a tenth of a second. The \
             bookmark names the message and the time of the value.",
        );
        let (slots, frames) = self.budget(None);
        ui.label(format!(
            "Triggers {}/{MAX_DEFINITIONS} · engine slots {slots}/{} · capture buffers \
             {frames}/{} frames · command backlog {}/{OUTBOX_LIMIT}",
            self.defs.len(),
            engine_slot_limit(),
            engine_buffer_limit(),
            self.outbox.len(),
        ));
        ui.label(format!(
            "Kept results: {MAX_BOOKMARKS} bookmarks, {MAX_NOTIFICATIONS} notifications, \
             {MAX_SNAPSHOTS} snapshots",
        ));
    }

    fn list_ui(&mut self, ui: &mut egui::Ui) {
        ui.strong(format!("Triggers ({})", self.defs.len()));
        if self.defs.is_empty() {
            components::empty_state(ui, "No triggers. Use Add trigger to define one.");
            return;
        }
        enum Act {
            Edit(u64),
            Delete(u64),
            Enable(u64, bool),
            Rearm(u64),
        }
        let mut act = None;
        let status = Arc::clone(&self.status);
        for def in &self.defs {
            let row = status.rows.iter().find(|row| row.id == def.engine_id);
            ui.push_id(def.key, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let mut enabled = def.enabled;
                    if components::checkbox(ui, &mut enabled, "Enabled").changed() {
                        act = Some(Act::Enable(def.key, enabled));
                    }
                    let name = ui.strong(&def.draft.name);
                    if let (Some(file), Origin::Saved(_)) = (&def.file, &def.origin) {
                        name.on_hover_text(format!("Project file {file}.toml"));
                    }
                    if components::button(ui, ButtonKind::Secondary, "Edit", true).clicked() {
                        act = Some(Act::Edit(def.key));
                    }
                    if components::button(ui, ButtonKind::Destructive, "Delete", true).clicked() {
                        act = Some(Act::Delete(def.key));
                    }
                    if row.is_some_and(|row| row.disarmed)
                        && components::button(ui, ButtonKind::Primary, "Re-arm", true)
                            .on_hover_text("This Once trigger already fired")
                            .clicked()
                    {
                        act = Some(Act::Rearm(def.key));
                    }
                });
                ui.label(format!(
                    "{} · {} · pre {} / post {} frames",
                    def.draft.condition_summary(),
                    rearm_text(&def.draft),
                    def.draft.pre_frames,
                    def.draft.post_frames,
                ));
                let kind = match row {
                    Some(row) if row.error.is_some() => StatusKind::Error,
                    Some(row) if row.enabled && !row.disarmed => StatusKind::Success,
                    _ => StatusKind::Neutral,
                };
                match &def.problem {
                    Some(problem) => {
                        let text = format!("Off until this is fixed: {problem}");
                        components::status(ui, StatusKind::Warning, &text);
                    }
                    None => {
                        components::status(ui, kind, &row_status_text(row));
                    }
                }
                if let Origin::Session(reason) = &def.origin {
                    let kept = if def.file.is_some() {
                        ". The project keeps the last version that could be saved"
                    } else {
                        ""
                    };
                    let text = format!("Not saved with the project: {reason}{kept}");
                    components::status(ui, StatusKind::Warning, &text);
                }
                if let Some(error) = &def.error {
                    components::status(ui, StatusKind::Error, error);
                }
                ui.add_space(4.0);
            });
        }
        match act {
            Some(Act::Enable(key, enabled)) => self.set_enabled(key, enabled),
            Some(Act::Rearm(key)) => self.rearm(key),
            Some(Act::Delete(key)) => {
                self.remove_definition(key);
            }
            Some(Act::Edit(key)) => {
                if let Some(def) = self.defs.iter().find(|def| def.key == key) {
                    self.editor = Some(Editor::new(Some(key), def.draft.clone()));
                }
            }
            None => {}
        }
    }

    fn editor_ui(
        &mut self,
        ui: &mut egui::Ui,
        library: &DbcLibrary,
        send_rows: &[(RowId, String)],
    ) {
        let Some(mut editor) = self.editor.take() else {
            return;
        };
        let mut apply = false;
        let mut cancel = false;
        ui.strong(if editor.target.is_some() {
            "Edit trigger"
        } else {
            "New trigger"
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut editor.draft.name).desired_width(160.0));
            egui::ComboBox::from_id_salt("trigger-combine")
                .selected_text(editor.draft.combine.label())
                .show_ui(ui, |ui| {
                    for combine in Combine::ALL {
                        if ui
                            .selectable_label(editor.draft.combine == combine, combine.label())
                            .clicked()
                        {
                            editor.draft.set_combine(combine);
                        }
                    }
                });
        });
        let mut remove = None;
        let leaf_count = editor.draft.leaves.len();
        let filter = &mut editor.picker_filter;
        for (index, leaf) in editor.draft.leaves.iter_mut().enumerate() {
            ui.push_id(("leaf", index), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("Condition {}", index + 1));
                    egui::ComboBox::from_id_salt("kind")
                        .selected_text(leaf.kind().label())
                        .show_ui(ui, |ui| {
                            for kind in LeafKind::ALL {
                                if ui
                                    .selectable_label(leaf.kind() == kind, kind.label())
                                    .clicked()
                                    && leaf.kind() != kind
                                {
                                    *leaf = LeafDraft::new(kind);
                                }
                            }
                        });
                    if leaf_count > 2
                        && editor.draft.combine != Combine::Single
                        && ui
                            .add(icon_button(ToolbarIcon::Delete, "Remove condition"))
                            .clicked()
                    {
                        remove = Some(index);
                    }
                });
                leaf_ui(ui, leaf, library, &self.channels, filter);
                if let LeafDraft::Value(value) = leaf {
                    if value_ui(ui, value) {
                        editor.picking = Some(index);
                        self.pick_request = true;
                    }
                }
            });
        }
        if let Some(index) = remove {
            editor.draft.remove_leaf(index);
            editor.picking = None;
        }
        if editor.draft.combine != Combine::Single
            && ui
                .add_enabled(
                    editor.draft.leaves.len() < MAX_GROUP_LEAVES,
                    icon_button(ToolbarIcon::Add, "Add condition"),
                )
                .clicked()
        {
            editor.draft.add_leaf();
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Re-arm");
            egui::ComboBox::from_id_salt("trigger-rearm")
                .selected_text(editor.draft.rearm.label())
                .show_ui(ui, |ui| {
                    for kind in RearmKind::ALL {
                        ui.selectable_value(&mut editor.draft.rearm, kind, kind.label());
                    }
                });
            if editor.draft.rearm == RearmKind::Holdoff {
                ui.add(
                    egui::DragValue::new(&mut editor.draft.holdoff_ms)
                        .range(1..=MAX_WINDOW_MS)
                        .suffix(" ms"),
                );
            }
            ui.label("Pre-trigger frames");
            ui.add(
                egui::DragValue::new(&mut editor.draft.pre_frames).range(0..=MAX_CAPTURE_FRAMES),
            );
            ui.label("Post-trigger frames");
            ui.add(
                egui::DragValue::new(&mut editor.draft.post_frames).range(0..=MAX_CAPTURE_FRAMES),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Actions");
            ui.checkbox(&mut editor.draft.bookmark, "Bookmark");
            if editor.draft.bookmark {
                ui.add(
                    egui::TextEdit::singleline(&mut editor.draft.bookmark_label)
                        .hint_text("label")
                        .desired_width(120.0),
                );
            }
            ui.checkbox(&mut editor.draft.notify, "Notify");
            if editor.draft.notify {
                ui.add(
                    egui::TextEdit::singleline(&mut editor.draft.notify_text)
                        .hint_text("text")
                        .desired_width(140.0),
                );
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Logging actions");
            ui.checkbox(&mut editor.draft.start_logging, "Start logging")
                .on_hover_text(
                    "Starts the recorder (output directory in the toolbar) on the next UI \
                     frame. Frames before the trigger are not recorded. Ignored if already \
                     recording.",
                );
            ui.checkbox(&mut editor.draft.stop_logging, "Stop logging")
                .on_hover_text("Stops the recorder; ignored if nothing is recording.");
        });
        script_action_ui(ui, &mut editor.draft.run_script, &self.project_scripts);
        tx_actions_ui(ui, &mut editor.draft.tx_actions, send_rows);
        if editor.draft.rearm == RearmKind::Once
            && (editor.draft.start_logging || editor.draft.tx_actions.iter().any(|a| a.start))
        {
            ui.weak(
                "A Once trigger is spent when it fires, even if its Start TX was refused \
                 (not armed) or its Start logging was ignored.",
            );
        }
        if let Some(error) = &editor.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.horizontal(|ui| {
            if ui
                .add(icon_button(ToolbarIcon::Apply, "Apply trigger"))
                .clicked()
            {
                apply = true;
            }
            if ui.add(icon_button(ToolbarIcon::Close, "Cancel")).clicked() {
                cancel = true;
            }
        });
        if apply {
            let result = match editor.target {
                Some(key) => self.update_definition(key, editor.draft.clone()),
                None => self.add_definition(editor.draft.clone()).map(|_| ()),
            };
            match result {
                Ok(()) => {
                    self.message = None;
                    return;
                }
                Err(error) => editor.error = Some(error),
            }
        }
        if !cancel {
            self.editor = Some(editor);
        }
    }

    fn bookmarks_ui(&self, ui: &mut egui::Ui) -> Option<u64> {
        let mut jump = None;
        let status = &self.status;
        if status.bookmarks.is_empty() && status.bookmarks_dropped == 0 {
            return None;
        }
        results_heading(
            ui,
            "Bookmarks",
            status.bookmarks.len(),
            status.bookmarks_dropped,
        );
        egui::ScrollArea::vertical()
            .id_salt("trigger-bookmarks")
            .max_height(110.0)
            .show(ui, |ui| {
                for (index, bookmark) in status.bookmarks.iter().enumerate().rev() {
                    let text = format!(
                        "{:>9.3} ms · {} #{} · {}{}",
                        bookmark.at.as_secs_f64() * 1000.0,
                        self.trigger_name(bookmark.trigger),
                        bookmark.firing,
                        bookmark.label,
                        bookmark
                            .sequence
                            .map(|seq| format!(" · sequence {seq}"))
                            .or(bookmark.bus_event.map(|e| format!(" · {}", e.describe())))
                            .unwrap_or_default(),
                    );
                    ui.push_id(("bookmark", index), |ui| match bookmark.sequence {
                        Some(sequence) => {
                            if ui
                                .selectable_label(false, text)
                                .on_hover_text("Show this frame in the Trace")
                                .clicked()
                            {
                                jump = Some(sequence);
                            }
                        }
                        None => {
                            ui.label(text);
                        }
                    });
                }
            });
        jump
    }

    fn notifications_ui(&self, ui: &mut egui::Ui) {
        let status = &self.status;
        if status.notifications.is_empty() && status.notifications_dropped == 0 {
            return;
        }
        results_heading(
            ui,
            "Notifications",
            status.notifications.len(),
            status.notifications_dropped,
        );
        egui::ScrollArea::vertical()
            .id_salt("trigger-notifications")
            .max_height(90.0)
            .show(ui, |ui| {
                for notification in status.notifications.iter().rev() {
                    ui.label(format!(
                        "{:>9.3} ms · {} #{} · {}",
                        notification.at.as_secs_f64() * 1000.0,
                        self.trigger_name(notification.trigger),
                        notification.firing,
                        notification.text,
                    ));
                }
            });
    }

    fn snapshots_ui(&mut self, ui: &mut egui::Ui) {
        let status = Arc::clone(&self.status);
        if status.snapshots.is_empty() && status.snapshots_dropped == 0 {
            return;
        }
        results_heading(
            ui,
            "Snapshots",
            status.snapshots.len(),
            status.snapshots_dropped,
        );
        for snapshot in status.snapshots.iter().rev() {
            let key = (snapshot.trigger, snapshot.firing_sequence);
            let selected = self.selected_snapshot == Some(key);
            let label = snapshot_summary(snapshot, &self.trigger_name(snapshot.trigger));
            ui.push_id(key.1 ^ (u64::from(key.0 .0) << 40), |ui| {
                if ui.selectable_label(selected, label).clicked() {
                    self.selected_snapshot = if selected { None } else { Some(key) };
                }
                if selected {
                    snapshot_detail(ui, snapshot);
                }
            });
        }
    }

    /// What became of the forwarded actions, once there was one.
    fn action_counters(ui: &mut egui::Ui, status: &TriggerStatus) {
        let stats = &status.actions;
        let total = stats.tx_started
            + stats.tx_refused_disarmed
            + stats.tx_refused_missing_row
            + stats.tx_refused_stale
            + stats.tx_rejected
            + stats.tx_stopped
            + stats.tx_stop_not_running
            + stats.logging_forwarded
            + stats.scripts_forwarded
            + stats.dropped;
        if total > 0 {
            ui.label(format!(
                "TX: started {}, refused (disarmed) {}, refused (missing row) {}, refused \
                 (rows just edited) {}, rejected {}, stopped {}, stop found nothing running {}",
                stats.tx_started,
                stats.tx_refused_disarmed,
                stats.tx_refused_missing_row,
                stats.tx_refused_stale,
                stats.tx_rejected,
                stats.tx_stopped,
                stats.tx_stop_not_running
            ));
            ui.label(format!(
                "Logging: forwarded {}, start requested {}, stop requested {}, ignored {}; \
                 dropped actions {}",
                stats.logging_forwarded,
                stats.logging_start_requested,
                stats.logging_stop_requested,
                stats.logging_ignored,
                stats.dropped
            ));
            if stats.scripts_forwarded > 0 {
                ui.label(format!(
                    "Scripts: forwarded {}, started {}, refused {}",
                    stats.scripts_forwarded, stats.scripts_started, stats.scripts_refused
                ));
            }
        }
        if stats.tx_refused_disarmed > 0 {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!(
                    "{} Start TX action(s) were refused because transmission is not armed",
                    stats.tx_refused_disarmed
                ),
            );
        }
        if status.undispatched_actions > 0 {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!(
                    "{} action(s) were not run because they are not available",
                    status.undispatched_actions
                ),
            );
        }
    }

    fn trigger_name(&self, id: TriggerId) -> String {
        self.defs
            .iter()
            .find(|def| def.engine_id == id)
            .map_or_else(
                || format!("Trigger (removed) {}", id.0),
                |def| def.draft.name.clone(),
            )
    }
}

/// The "Run script" action: a project script chosen from `canexus.toml`.
fn script_action_ui(ui: &mut egui::Ui, run_script: &mut Option<String>, scripts: &[String]) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Script action");
        let mut enabled = run_script.is_some();
        if ui
            .checkbox(&mut enabled, "Run script")
            .on_hover_text(
                "Starts a project script on the next UI frame, like the Script Manager's \
                 Run: the script must be enabled and its launch approved there. Ignored \
                 while the script is still running.",
            )
            .changed()
        {
            *run_script = enabled.then(|| scripts.first().cloned().unwrap_or_default());
        }
        if let Some(chosen) = run_script {
            let selected = if chosen.is_empty() {
                "Choose a script".to_owned()
            } else {
                chosen.clone()
            };
            egui::ComboBox::from_id_salt("trigger-run-script")
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for script in scripts {
                        ui.selectable_value(chosen, script.clone(), script);
                    }
                });
            if scripts.is_empty() {
                ui.weak("The project lists no scripts");
            } else if !chosen.is_empty() && !scripts.contains(chosen) {
                ui.colored_label(ui.visuals().warn_fg_color, "Not part of the open project");
            }
        }
    });
}

/// Send rows show their number; generator rows name their widget instead.
fn row_text((row, name): &(RowId, String)) -> String {
    if *row >= FIRST_GENERATOR_ROW {
        name.clone()
    } else {
        format!("Transmit: {name} (#{row})")
    }
}

/// Editor rows for Start TX and Stop TX actions.
fn tx_actions_ui(ui: &mut egui::Ui, actions: &mut Vec<TxActionDraft>, rows: &[(RowId, String)]) {
    let mut remove = None;
    for (index, action) in actions.iter_mut().enumerate() {
        ui.push_id(("tx-action", index), |ui| {
            ui.horizontal_wrapped(|ui| {
                egui::ComboBox::from_id_salt("tx-kind")
                    .selected_text(if action.start { "Start TX" } else { "Stop TX" })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut action.start, true, "Start TX");
                        ui.selectable_value(&mut action.start, false, "Stop TX");
                    });
                let selected = match action.row {
                    None => "Choose frame or sequence".to_owned(),
                    Some(id) => rows
                        .iter()
                        .find(|(row, _)| *row == id)
                        .map_or_else(|| "Deleted".to_owned(), row_text),
                };
                egui::ComboBox::from_id_salt("tx-row")
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for row in rows {
                            ui.selectable_value(&mut action.row, Some(row.0), row_text(row));
                        }
                    });
                if action.start {
                    ui.weak("needs TX readiness");
                }
                if ui
                    .add(icon_button(ToolbarIcon::Delete, "Remove TX action"))
                    .clicked()
                {
                    remove = Some(index);
                }
            });
        });
    }
    if let Some(index) = remove {
        actions.remove(index);
    }
    if ui
        .add_enabled(
            actions.len() < MAX_TX_ACTIONS,
            icon_button(ToolbarIcon::Add, "Add TX action"),
        )
        .clicked()
    {
        actions.push(TxActionDraft {
            start: true,
            row: rows.first().map(|(row, _)| *row),
        });
    }
}

fn rearm_text(draft: &TriggerDraft) -> String {
    match draft.rearm {
        RearmKind::Once => "Once".to_owned(),
        RearmKind::Every => "Every".to_owned(),
        RearmKind::Holdoff => format!("Holdoff {} ms", draft.holdoff_ms),
    }
}

/// Heading of a result list; dropped results are always stated.
fn results_heading(ui: &mut egui::Ui, name: &str, count: usize, dropped: u64) {
    ui.horizontal(|ui| {
        ui.strong(format!("{name} ({count})"));
        if dropped != 0 {
            components::status(ui, StatusKind::Warning, &format!("{dropped} older dropped"));
        }
    });
}

fn row_status_text(row: Option<&TriggerRowStatus>) -> String {
    let Some(row) = row else {
        return "Status: waiting for a capture".to_owned();
    };
    if let Some(error) = &row.error {
        return format!("Rejected: {error}");
    }
    let last = row.last_fire.map_or("never".to_owned(), |at| {
        format!("{:.3} ms", at.as_secs_f64() * 1000.0)
    });
    let state = if !row.enabled {
        "disabled"
    } else if row.disarmed {
        "disarmed (Once)"
    } else {
        "armed"
    };
    format!(
        "Status: {state} · fired {} · suppressed {} (once {}, holdoff {}) · last {last} · \
         snapshots {} (suppressed {})",
        row.stats.fires,
        row.stats.suppressed_once + row.stats.suppressed_holdoff,
        row.stats.suppressed_once,
        row.stats.suppressed_holdoff,
        row.stats.snapshots_completed,
        row.stats.snapshots_suppressed,
    )
}

fn snapshot_summary(snapshot: &TriggerSnapshot, name: &str) -> String {
    let flags = flag_names(&snapshot.flags);
    format!(
        "{name} #{} at {:.3} ms · pre {}/{} · post {}/{}{}",
        snapshot.firing_sequence,
        snapshot.fired_at.as_secs_f64() * 1000.0,
        snapshot.pre.len(),
        snapshot.pre_requested,
        snapshot.post.len(),
        snapshot.post_requested,
        if flags.is_empty() {
            String::new()
        } else {
            format!(" · {}", flags.join(", "))
        },
    )
}

/// Names of the degradation flags that are set.
fn flag_names(flags: &SnapshotFlags) -> Vec<String> {
    let mut names = Vec::new();
    if flags.pre_history_short {
        names.push("pre-history short".to_owned());
    }
    if flags.pre_byte_limited {
        names.push("pre byte-limited".to_owned());
    }
    if flags.pre_missing_events > 0 {
        names.push(format!("{} pre missing event(s)", flags.pre_missing_events));
    }
    if flags.post_incomplete {
        names.push("post incomplete".to_owned());
    }
    if flags.post_missing_events > 0 {
        names.push(format!(
            "{} post missing event(s)",
            flags.post_missing_events
        ));
    }
    names
}

fn snapshot_detail(ui: &mut egui::Ui, snapshot: &TriggerSnapshot) {
    ui.indent("snapshot-detail", |ui| {
        let flags = flag_names(&snapshot.flags);
        if flags.is_empty() {
            ui.label("Complete: no degradation flags");
        } else {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("Flags: {}", flags.join(", ")),
            );
        }
        match (&snapshot.trigger_frame, &snapshot.trigger_bus_event) {
            (Some(frame), _) => {
                ui.label("Trigger frame");
                ui.monospace(frame_line(frame));
            }
            (None, Some(event)) => {
                ui.label(format!(
                    "Trigger event: CAN {} {}",
                    u64::from(event.channel.get()) + 1,
                    event.value.describe()
                ));
            }
            (None, None) => {
                ui.label("Trigger frame: none (time-driven firing)");
            }
        }
        for (title, frames) in [
            ("Pre-trigger", &snapshot.pre),
            ("Post-trigger", &snapshot.post),
        ] {
            ui.label(format!("{title} frames: {}", frames.len()));
            for frame in frames.iter().take(DETAIL_FRAMES) {
                ui.monospace(frame_line(frame));
            }
            if frames.len() > DETAIL_FRAMES {
                ui.label(format!("... {} more", frames.len() - DETAIL_FRAMES));
            }
        }
    });
}

/// Hex of at most [`DETAIL_BYTES`] bytes so long FD payloads stay one line.
fn data_preview(data: &[u8]) -> String {
    if data.len() > DETAIL_BYTES {
        format!("{} ...", hex(&data[..DETAIL_BYTES]))
    } else {
        hex(data)
    }
}

fn frame_line(frame: &Observed<CanFrame>) -> String {
    let ms = frame
        .timestamp
        .elapsed_ns()
        .map_or(f64::NAN, |ns| ns as f64 / 1e6);
    format!(
        "{:>8} {ms:>10.3} ms CAN {} {:?} 0x{:X}{} [{}] {}",
        frame.id.sequence,
        u64::from(frame.channel.get()) + 1,
        frame.direction,
        frame.value.id().raw(),
        if frame.value.id().is_extended() {
            "x"
        } else {
            ""
        },
        frame.value.data_len(),
        data_preview(frame.value.data()),
    )
}

/// Draws the fields of one condition leaf (shared with the sequence editor).
pub(crate) fn leaf_ui(
    ui: &mut egui::Ui,
    leaf: &mut LeafDraft,
    library: &DbcLibrary,
    channels: &[String],
    filter: &mut String,
) {
    match leaf {
        LeafDraft::Frame(frame) => frame_ui(ui, frame, channels),
        LeafDraft::Signal(signal) => signal_ui(ui, signal, library, channels, filter),
        // Only a trigger can wait for one; see `value_ui`.
        LeafDraft::Value(_) => {}
        LeafDraft::AfterStart { ms } => {
            ui.horizontal_wrapped(|ui| {
                ui.label("After capture start");
                ui.add(
                    egui::DragValue::new(ms)
                        .range(0..=crate::trigger_model::MAX_AFTER_START_MS)
                        .suffix(" ms"),
                );
            });
        }
        LeafDraft::Count {
            frame,
            n,
            window_ms,
        } => {
            ui.horizontal_wrapped(|ui| {
                ui.label("Fire when");
                ui.add(egui::DragValue::new(n).range(1..=canexus_core::trigger::MAX_COUNT));
                ui.label("matching frames arrive within");
                ui.add(
                    egui::DragValue::new(window_ms)
                        .range(1..=MAX_WINDOW_MS)
                        .suffix(" ms"),
                );
            });
            frame_ui(ui, frame, channels);
        }
        LeafDraft::Bus(bus) => bus_ui(ui, bus, channels),
    }
}

fn bus_ui(ui: &mut egui::Ui, bus: &mut BusDraft, channels: &[String]) {
    ui.horizontal_wrapped(|ui| {
        any_channel_ui(ui, &mut bus.channel, channels);
        let shown = BUS_EVENTS.iter().find(|(event, _)| *event == bus.event);
        egui::ComboBox::from_id_salt("bus-event")
            .selected_text(shown.map_or("", |(_, label)| label))
            .show_ui(ui, |ui| {
                for (event, label) in BUS_EVENTS {
                    ui.selectable_value(&mut bus.event, event, label);
                }
            })
            .response
            .accessible_name("Bus event")
            .on_hover_text(
                "Vector adapters report error frames and states, PCAN adapters only error \
                 frames. The virtual channels have no bus errors.",
            );
        ui.label("Times");
        ui.add(egui::DragValue::new(&mut bus.n).range(1..=canexus_core::trigger::MAX_COUNT));
        if bus.n > 1 {
            ui.label("within");
            ui.add(
                egui::DragValue::new(&mut bus.window_ms)
                    .range(1..=MAX_WINDOW_MS)
                    .suffix(" ms"),
            );
        }
    });
}

/// Chooses a channel of the project by name, or by number without a project.
fn channel_ui(ui: &mut egui::Ui, channel: &mut u32, names: &[String]) {
    if names.is_empty() {
        let mut number = channel.saturating_add(1);
        let field = egui::DragValue::new(&mut number).range(1..=256);
        if ui.add(field.prefix("CAN ")).changed() {
            *channel = number - 1;
        }
        return;
    }
    let label = |(name, index): (&String, u32)| format!("{name} (CAN {})", index + 1);
    let choices = || names.iter().zip(0_u32..);
    let shown = choices().find(|(_, index)| index == channel).map(label);
    egui::ComboBox::from_id_salt("channel")
        .selected_text(shown.unwrap_or_else(|| "Choose channel".to_owned()))
        .show_ui(ui, |ui| {
            for choice in choices() {
                ui.selectable_value(channel, choice.1, label(choice));
            }
        })
        .response
        .accessible_name("Channel");
}

fn any_channel_ui(ui: &mut egui::Ui, channel: &mut Option<u32>, channels: &[String]) {
    let mut any = channel.is_none();
    if ui.checkbox(&mut any, "Any channel").changed() {
        *channel = if any { None } else { Some(0) };
    }
    if let Some(channel) = channel {
        channel_ui(ui, channel, channels);
    }
}

fn frame_ui(ui: &mut egui::Ui, frame: &mut FrameDraft, channels: &[String]) {
    ui.horizontal_wrapped(|ui| {
        any_channel_ui(ui, &mut frame.channel, channels);
        ui.label("CAN ID (hex)");
        ui.add(
            egui::TextEdit::singleline(&mut frame.id_text)
                .hint_text("any")
                .desired_width(80.0),
        );
        ui.checkbox(&mut frame.extended, "Extended");
        egui::ComboBox::from_id_salt("direction")
            .selected_text(frame.direction.label())
            .show_ui(ui, |ui| {
                for direction in [
                    DirectionFilter::Any,
                    DirectionFilter::Rx,
                    DirectionFilter::Tx,
                ] {
                    ui.selectable_value(&mut frame.direction, direction, direction.label());
                }
            });
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Data (hex, optional)");
        ui.add(
            egui::TextEdit::singleline(&mut frame.data_text)
                .hint_text("any payload")
                .desired_width(150.0),
        );
        ui.label("Mask");
        ui.add(
            egui::TextEdit::singleline(&mut frame.mask_text)
                .hint_text("all bits")
                .desired_width(110.0),
        );
    });
}

fn signal_ui(
    ui: &mut egui::Ui,
    signal: &mut SignalDraft,
    library: &DbcLibrary,
    channels: &[String],
    filter: &mut String,
) {
    ui.horizontal_wrapped(|ui| {
        let current = signal.source.as_ref().map_or_else(
            || "Choose DBC message".to_owned(),
            |source| format!("{} · {}", source.dbc_label, source.message.name),
        );
        let mut chosen = None;
        egui::ComboBox::from_id_salt("message")
            .selected_text(current)
            .height(260.0)
            .show_ui(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(filter)
                        .hint_text("Filter messages")
                        .desired_width(180.0),
                );
                chosen = message_picker(ui, library, filter);
            });
        if let Some(source) = chosen {
            signal.signal = source
                .message
                .signals
                .first()
                .map(|s| s.name.clone())
                .unwrap_or_default();
            if let Some(slot) = library
                .slots()
                .iter()
                .find(|slot| slot.entry.label == source.dbc_label)
            {
                if let crate::dbc_library::ChannelScope::Channel(channel) = slot.scope {
                    signal.channel = channel;
                }
            }
            signal.source = Some(source);
        }
        if let Some(source) = &signal.source {
            egui::ComboBox::from_id_salt("signal")
                .selected_text(if signal.signal.is_empty() {
                    "Choose signal"
                } else {
                    signal.signal.as_str()
                })
                .height(260.0)
                .show_ui(ui, |ui| {
                    for candidate in source.message.signals.iter().take(PICKER_LIMIT) {
                        ui.selectable_value(
                            &mut signal.signal,
                            candidate.name.clone(),
                            &candidate.name,
                        );
                    }
                });
        }
        channel_ui(ui, &mut signal.channel, channels);
    });
    ui.horizontal_wrapped(|ui| test_ui(ui, &mut signal.test));
}

/// Draws a condition on a measured value; returns whether the user wants to
/// choose the signal.
fn value_ui(ui: &mut egui::Ui, value: &mut ValueDraft) -> bool {
    ui.horizontal_wrapped(|ui| {
        let name = value.signal.as_ref().map(|signal| signal.name.as_str());
        let choose = components::button(
            ui,
            ButtonKind::Secondary,
            name.unwrap_or("Choose signal…"),
            true,
        )
        .on_hover_text(
            "An ECU variable, a computed signal or any other signal of the project. ECU \
             variables are measured while the measurement runs.",
        )
        .clicked();
        test_ui(ui, &mut value.test);
        if let Some(signal) = &value.signal {
            ui.label(&signal.meta.unit);
        }
        choose
    })
    .inner
}

fn test_ui(ui: &mut egui::Ui, test: &mut TestDraft) {
    egui::ComboBox::from_id_salt("test")
        .selected_text(test.kind.label())
        .show_ui(ui, |ui| {
            for kind in SignalTestKind::ALL {
                ui.selectable_value(&mut test.kind, kind, kind.label());
            }
        });
    if test.kind == SignalTestKind::Compare {
        let text = COMPARE_OPS
            .iter()
            .find(|(op, _)| *op == test.op)
            .map_or("?", |(_, text)| *text);
        egui::ComboBox::from_id_salt("op")
            .selected_text(text)
            .width(60.0)
            .show_ui(ui, |ui| {
                for (op, text) in COMPARE_OPS {
                    ui.selectable_value(&mut test.op, op, text);
                }
            });
    }
    ui.add(
        egui::TextEdit::singleline(&mut test.value_text)
            .hint_text("value")
            .desired_width(80.0),
    );
}

fn message_picker(ui: &mut egui::Ui, library: &DbcLibrary, filter: &str) -> Option<SignalSource> {
    let needle = filter.trim().to_lowercase();
    let mut shown = 0_usize;
    let mut any = false;
    for slot in library.slots().iter().filter(|slot| slot.enabled) {
        for message in slot.entry.messages.iter() {
            any = true;
            let label = format!(
                "{} · {} (0x{:X})",
                slot.entry.label,
                message.message.name,
                message.can_id.raw()
            );
            if !needle.is_empty() && !label.to_lowercase().contains(&needle) {
                continue;
            }
            if shown >= PICKER_LIMIT {
                ui.label(format!(
                    "More than {PICKER_LIMIT} matches; refine the filter"
                ));
                return None;
            }
            shown += 1;
            if ui.selectable_label(false, label).clicked() {
                return Some(SignalSource {
                    dbc_label: slot.entry.label.clone(),
                    id: slot.entry.id_match(message),
                    message: Arc::clone(&message.message),
                });
            }
        }
    }
    if !any {
        ui.label("Load a DBC in the Signals panel first");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigger_model::FrameDraft;

    fn frame_draft(name: &str, id: &str) -> TriggerDraft {
        let mut draft = TriggerDraft::new(name);
        draft.leaves = vec![LeafDraft::Frame(FrameDraft {
            id_text: id.to_owned(),
            ..FrameDraft::default()
        })];
        draft
    }

    #[test]
    fn definitions_are_queued_only_for_a_live_session_and_resent_on_a_new_one() {
        let mut panel = TriggerPanel::new();
        panel.add_definition(frame_draft("A", "123")).unwrap();
        panel.add_definition(frame_draft("B", "124")).unwrap();
        panel.set_enabled(2, false);
        assert!(panel.outbox.is_empty(), "nothing is queued without capture");

        let (link, receiver) = TriggerLink::detached(1);
        panel.sync(Some(&link), Some(&link));
        let commands: Vec<_> = receiver.try_iter().collect();
        assert_eq!(commands.len(), 2);
        assert!(matches!(
            &commands[1],
            TriggerCommand::Add { enabled: false, .. }
        ));

        // A restarted capture is a new session: definitions are re-sent.
        let (link2, receiver2) = TriggerLink::detached(2);
        panel.sync(Some(&link2), Some(&link2));
        assert_eq!(receiver2.try_iter().count(), 2);
        assert_eq!(panel.definition_count(), 2);

        // No more commands without changes.
        panel.sync(Some(&link2), Some(&link2));
        assert_eq!(receiver2.try_iter().count(), 0);
    }

    #[test]
    fn full_queue_keeps_commands_in_the_outbox_without_blocking() {
        let mut panel = TriggerPanel::new();
        let (link, receiver) = TriggerLink::detached(1);
        panel.sync(Some(&link), Some(&link));
        for index in 0..MAX_DEFINITIONS {
            panel
                .add_definition(frame_draft(&format!("T{index}"), "1"))
                .unwrap();
            panel.sync(Some(&link), Some(&link));
        }
        // Toggles exceed the 64 slot queue while nothing drains it.
        for index in 0..40_u64 {
            panel.set_enabled(1 + index % 32, index % 2 == 0);
            panel.sync(Some(&link), Some(&link));
        }
        assert!(!panel.outbox.is_empty(), "queue limit reached");
        assert!(!panel.out_of_sync, "nothing was lost");
        assert_eq!(receiver.try_iter().count(), 64);
        panel.sync(Some(&link), Some(&link));
        assert!(
            panel.outbox.is_empty(),
            "the outbox drains once there is room"
        );
        assert_eq!(receiver.try_iter().count(), 8);
    }

    #[test]
    fn a_lost_command_marks_the_panel_out_of_sync_until_a_new_session() {
        let mut panel = TriggerPanel::new();
        let (link, _receiver) = TriggerLink::detached(1);
        panel.sync(Some(&link), Some(&link));
        panel.add_definition(frame_draft("A", "1")).unwrap();
        for index in 0..400_u64 {
            panel.set_enabled(1, index % 2 == 0);
            panel.sync(Some(&link), Some(&link));
        }
        assert!(panel.out_of_sync);
        let (link2, _receiver2) = TriggerLink::detached(2);
        panel.sync(Some(&link2), Some(&link2));
        assert!(!panel.out_of_sync);
    }

    #[test]
    fn an_edit_is_one_replace_command_so_the_old_trigger_survives_a_rejection() {
        let mut panel = TriggerPanel::new();
        let (link, receiver) = TriggerLink::detached(1);
        let key = panel.add_definition(frame_draft("A", "1")).unwrap();
        panel.sync(Some(&link), Some(&link));
        panel.update_definition(key, frame_draft("A", "2")).unwrap();
        panel.sync(Some(&link), Some(&link));
        let commands: Vec<_> = receiver.try_iter().collect();
        assert_eq!(commands.len(), 2);
        assert!(matches!(
            &commands[1],
            TriggerCommand::Replace { old, config, .. } if old.0 == 1 && config.id.0 == 2
        ));
    }

    #[test]
    fn a_rejected_replace_restores_the_previous_slot_draft_and_shows_the_error() {
        let mut panel = TriggerPanel::new();
        let (link, receiver) = TriggerLink::detached(1);
        let key = panel.add_definition(frame_draft("A", "1")).unwrap();
        panel.sync(Some(&link), Some(&link));
        panel.update_definition(key, frame_draft("B", "2")).unwrap();
        assert!(panel.update_definition(key, frame_draft("C", "3")).is_err());
        assert_eq!(panel.defs[0].engine_id, TriggerId(2));
        let row = |id, error: Option<&str>| crate::trigger_host::TriggerRowStatus {
            id: TriggerId(id),
            enabled: true,
            disarmed: false,
            stats: Default::default(),
            last_fire: None,
            error: error.map(str::to_owned),
        };
        link.publish_for_test(TriggerStatus {
            rows: vec![
                row(1, None),
                row(2, Some("Rejected by the engine: BufferLimit")),
            ],
            ..TriggerStatus::default()
        });
        panel.sync(Some(&link), Some(&link));
        let def = &panel.defs[0];
        assert_eq!(
            (def.engine_id, def.draft.name.as_str()),
            (TriggerId(1), "A")
        );
        assert!(def.error.as_deref().unwrap().contains("BufferLimit"));
        assert!(def.pending.is_none());
        panel.sync(Some(&link), Some(&link));
        let commands: Vec<_> = receiver.try_iter().collect();
        assert!(matches!(commands.last(), Some(TriggerCommand::Remove(id)) if id.0 == 2));
        // An accepted edit just settles.
        panel.update_definition(key, frame_draft("D", "4")).unwrap();
        link.publish_for_test(TriggerStatus {
            rows: vec![row(1, None), row(3, None)],
            ..TriggerStatus::default()
        });
        panel.sync(Some(&link), Some(&link));
        assert_eq!(panel.defs[0].engine_id, TriggerId(3));
        assert!(panel.defs[0].pending.is_none() && panel.defs[0].error.is_none());
    }

    #[test]
    fn edits_and_deletions_never_exhaust_the_engine_budget() {
        let mut panel = TriggerPanel::new();
        let (link, _receiver) = TriggerLink::detached(1);
        panel.sync(Some(&link), Some(&link));
        let mut big = frame_draft("big", "1");
        big.pre_frames = crate::trigger_model::MAX_CAPTURE_FRAMES;
        big.post_frames = crate::trigger_model::MAX_CAPTURE_FRAMES;
        let bound = buffer_bound(&big.build(TriggerId(1)).unwrap());
        let key = panel.add_definition(big.clone()).unwrap();
        // Far more edits than the engine has slots or buffer for.
        for _ in 0..3 * engine_slot_limit() {
            panel.defs[0].pending = None; // as if the engine confirmed it
            panel.update_definition(key, big.clone()).unwrap();
            panel.sync(Some(&link), Some(&link));
        }
        assert_eq!(panel.budget(None), (1, bound));
        panel.remove_definition(key);
        assert_eq!(panel.budget(None), (0, 0));

        // Every allowed definition at its largest capture fits the engine,
        // so the engine never refuses the panel for slots or buffers.
        assert!(MAX_DEFINITIONS <= engine_slot_limit());
        assert!(MAX_DEFINITIONS * bound <= engine_buffer_limit());
        for index in 0..MAX_DEFINITIONS {
            panel
                .add_definition(frame_draft(&format!("T{index}"), "1"))
                .unwrap();
        }
        for def in &mut panel.defs {
            def.draft = big.clone();
        }
        assert_eq!(
            panel.budget(None),
            (MAX_DEFINITIONS, MAX_DEFINITIONS * bound)
        );
    }

    #[test]
    fn limits_and_errors_are_reported() {
        let mut panel = TriggerPanel::new();
        assert!(panel.add_definition(frame_draft("bad", "zz")).is_err());
        for index in 0..MAX_DEFINITIONS {
            panel
                .add_definition(frame_draft(&format!("T{index}"), "1"))
                .unwrap();
        }
        assert!(panel.add_definition(frame_draft("extra", "1")).is_err());
        assert!(panel
            .update_definition(9999, frame_draft("x", "1"))
            .is_err());
        panel.remove_definition(1);
        assert_eq!(panel.definition_count(), MAX_DEFINITIONS - 1);
    }

    #[test]
    fn a_new_session_clears_the_previous_status() {
        let mut panel = TriggerPanel::new();
        let (link, _receiver) = TriggerLink::detached(1);
        panel.sync(Some(&link), Some(&link));
        link.publish_for_test(TriggerStatus {
            undispatched_actions: 3,
            ..TriggerStatus::default()
        });
        panel.sync(Some(&link), Some(&link));
        assert_eq!(panel.status().undispatched_actions, 3);
        // Capture stopped: the last status stays visible.
        panel.sync(None, Some(&link));
        assert_eq!(panel.status().undispatched_actions, 3);
        let (link2, _receiver2) = TriggerLink::detached(2);
        panel.sync(Some(&link2), Some(&link2));
        assert_eq!(panel.status().undispatched_actions, 0);
    }

    #[test]
    fn logging_outcomes_are_queued_for_the_worker_only_in_a_live_session() {
        use crate::trigger_host::{ActionOrigin, LoggingKind};
        let request = LoggingRequest {
            origin: ActionOrigin {
                trigger: TriggerId(1),
                firing: 1,
                at: std::time::Duration::ZERO,
            },
            kind: LoggingKind::Start,
        };
        let mut panel = TriggerPanel::new();
        panel.report_logging(request, LoggingOutcome::StartRequested);
        let (link, receiver) = TriggerLink::detached(1);
        panel.sync(Some(&link), Some(&link));
        assert!(receiver.try_recv().is_err(), "no session: nothing queued");
        panel.report_logging(request, LoggingOutcome::NoDirectory);
        panel.sync(Some(&link), Some(&link));
        assert!(matches!(
            receiver.try_recv(),
            Ok(TriggerCommand::LoggingOutcome {
                outcome: LoggingOutcome::NoDirectory,
                ..
            })
        ));
    }

    #[test]
    fn a_script_action_is_sent_with_a_resolvable_reference() {
        use canexus_core::trigger::TriggerAction;
        let mut panel = TriggerPanel::new();
        panel.set_project_scripts(vec!["scripts/check.py".to_owned()]);
        let (link, receiver) = TriggerLink::detached(1);
        panel.sync(Some(&link), Some(&link));
        let mut draft = frame_draft("S", "1");
        draft.run_script = Some("scripts/check.py".to_owned());
        panel.add_definition(draft).unwrap();
        panel.sync(Some(&link), Some(&link));
        let Ok(TriggerCommand::Add { config, .. }) = receiver.try_recv() else {
            panic!("the trigger is added");
        };
        let id = config
            .actions
            .iter()
            .find_map(|action| match action {
                TriggerAction::InvokeScript { id, .. } => Some(*id),
                _ => None,
            })
            .expect("an InvokeScript action");
        assert_eq!(
            panel.script_expression(id).as_deref(),
            Some("scripts/check.py")
        );
        // The outcome goes back to the worker.
        let request = ScriptRequest {
            origin: crate::trigger_host::ActionOrigin {
                trigger: config.id,
                firing: 1,
                at: std::time::Duration::ZERO,
            },
            script: id,
        };
        panel.report_script(request, ScriptOutcome::NotFound);
        panel.sync(Some(&link), Some(&link));
        assert!(matches!(
            receiver.try_recv(),
            Ok(TriggerCommand::ScriptOutcome {
                outcome: ScriptOutcome::NotFound,
                ..
            })
        ));
    }
}
