//! Toolkit-independent host of the headless trigger engine (DEV-041).
//!
//! The host wraps the sans-IO [`TriggerEngine`] for the capture worker. The
//! worker feeds it the unfiltered observed stream, applies bounded UI
//! commands and publishes an immutable [`TriggerStatus`] snapshot; the UI
//! thread never touches the engine.
//!
//! # Action dispatch
//!
//! [`TriggerAction::Bookmark`] (a marker list) and [`TriggerAction::Notify`]
//! (a bounded log) are executed by the host itself. The side-effecting
//! actions StartTx, StopTx, StartLogging, StopLogging and InvokeScript become
//! bounded [`Effect`]s that the capture worker drains with
//! [`TriggerHost::take_effects`] and applies where the owner of the effect
//! lives (the TX engine on the same worker, the recorder and the Script
//! Manager on the UI thread); the outcome is reported back with
//! [`TriggerHost::report_tx`], [`TriggerCommand::LoggingOutcome`] or
//! [`TriggerCommand::ScriptOutcome`] and shows up in [`ActionStats`] and the
//! notification log. A script starts only under the Script Manager's own
//! gates (enabled row, approved launch, owner direction DEV-DEC-034). The host
//! never arms transmission (DEV-DEC-016).
//!
//! A `Once` trigger is spent when it fires, even if its StartTx was refused
//! (disarmed, stale or missing row) or its logging request was ignored; it
//! needs a re-arm to fire again.
//!
//! # Lifecycle
//!
//! A removed trigger leaves the engine ([`TriggerEngine::remove`]) and frees
//! its slot and capture budget. An edit is one atomic
//! [`TriggerEngine::replace`] under a new engine identifier: either the new
//! definition runs in the old one's place, or the engine rejects it and the
//! old trigger keeps running. Snapshots a retired trigger was collecting
//! complete as incomplete.

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

pub(crate) mod values;

use canexus_core::{
    can::{bus_event::CanBusEvent, CanFrame},
    event::Observed,
    measurement::runtime::{watch::WatchedValue, SeriesMeta},
    trigger::{
        EngineLimits, EngineStats, RearmPolicy, ScriptId, TriggerAction, TriggerConfig,
        TriggerEngine, TriggerFiring, TriggerId, TriggerOutput, TriggerSnapshot, TriggerStats,
        TxJobRef,
    },
};

/// Retained bookmarks; the oldest are dropped first.
pub const MAX_BOOKMARKS: usize = 256;
/// Retained notifications; the oldest are dropped first.
pub const MAX_NOTIFICATIONS: usize = 64;
/// Retained completed snapshots; the oldest are dropped first.
pub const MAX_SNAPSHOTS: usize = 16;
/// Trigger definitions the panel keeps live at once.
pub const MAX_DEFINITIONS: usize = canexus_project::trigger_definition::MAX_TRIGGERS;
/// Rows tracked by the host: live triggers plus rejected ones awaiting removal.
const MAX_ROWS: usize = 128;
/// Action effects waiting for the worker; further ones are dropped and counted.
pub const MAX_EFFECTS: usize = 64;

/// The desktop has one recorder: every logging action targets it.
pub const LOGGING_TARGET: canexus_core::trigger::LoggingTargetId =
    canexus_core::trigger::LoggingTargetId(0);

/// The firing an action belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActionOrigin {
    /// Trigger that fired.
    pub trigger: TriggerId,
    /// 1-based firing count of the trigger.
    pub firing: u64,
    /// Engine time of the firing.
    pub at: Duration,
}

/// What the firing asks the owner of an effect to do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffectKind {
    /// Start the job of a Send row (needs armed transmission).
    StartTx(TxJobRef),
    /// Stop the job of a Send row (never gated).
    StopTx(TxJobRef),
    /// Start the recorder.
    StartLogging,
    /// Stop the recorder.
    StopLogging,
    /// Start a project script through the Script Manager.
    InvokeScript(ScriptId),
}

/// A side effect requested by a firing, drained by the capture worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Effect {
    /// The firing.
    pub origin: ActionOrigin,
    /// The request.
    pub kind: EffectKind,
}

/// Which logging request an outcome answers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoggingKind {
    /// StartLogging.
    Start,
    /// StopLogging.
    Stop,
}

/// A logging request forwarded from the worker to the UI thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoggingRequest {
    /// The firing.
    pub origin: ActionOrigin,
    /// Start or stop.
    pub kind: LoggingKind,
}

/// What the UI thread did with a logging request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoggingOutcome {
    /// A recorder start was requested; the recorder starts on a background
    /// thread and its own status shows a later failure.
    StartRequested,
    /// A recorder stop was requested (finalizing is asynchronous; a stop
    /// during the recorder's start is deferred until it is up).
    StopRequested,
    /// Ignored: a recording is already active or finalizing.
    AlreadyRecording,
    /// Ignored: no output directory is set.
    NoDirectory,
    /// Ignored: nothing is recording.
    NotRecording,
    /// Ignored: no live capture or no managed RAM profile for the recorder.
    Unavailable,
}

/// A script request forwarded from the worker to the UI thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScriptRequest {
    /// The firing.
    pub origin: ActionOrigin,
    /// Host reference of the project script (see the panel's registry).
    pub script: ScriptId,
}

/// What the UI thread did with a script request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScriptOutcome {
    /// The script run was queued on the Script Manager's worker.
    Started(String),
    /// Ignored: the script is still running from an earlier start.
    AlreadyRunning(String),
    /// Refused: the reference names no script of the open project.
    NotFound,
    /// Refused by the Script Manager's gates (not enabled, launch not
    /// approved, no interpreter, ...).
    Refused(String, String),
}

/// Outcome of a trigger-initiated TX request on the worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TxOutcome {
    /// The row's job was started.
    Started,
    /// Refused because transmission is not armed. The host never arms.
    RefusedDisarmed,
    /// Refused because a Send row edit was not yet published to the worker.
    RefusedStale,
    /// Refused because the Send row is missing, deleted or invalid.
    RefusedMissingRow(String),
    /// The TX engine refused the start (for example already running).
    Rejected(String),
    /// The row's job was stopped.
    Stopped,
    /// A stop found nothing running.
    NotRunning,
}

/// Counters of the dispatched actions (REQ-TX-012), per session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ActionStats {
    /// StartTx actions that started a job.
    pub tx_started: u64,
    /// StartTx actions refused because transmission was disarmed.
    pub tx_refused_disarmed: u64,
    /// StartTx actions refused because a row edit was not published yet.
    pub tx_refused_stale: u64,
    /// StartTx actions refused because the row was missing or invalid.
    pub tx_refused_missing_row: u64,
    /// StartTx actions the TX engine rejected (for example already running).
    pub tx_rejected: u64,
    /// StopTx actions that stopped a running job.
    pub tx_stopped: u64,
    /// StopTx actions that found nothing running.
    pub tx_stop_not_running: u64,
    /// Logging requests handed to the UI thread.
    pub logging_forwarded: u64,
    /// StartLogging requests applied (recorder start requested).
    pub logging_start_requested: u64,
    /// StopLogging requests applied (recorder stop requested).
    pub logging_stop_requested: u64,
    /// Logging requests the UI ignored (already recording, no directory,
    /// not recording, unavailable).
    pub logging_ignored: u64,
    /// Script requests handed to the UI thread.
    pub scripts_forwarded: u64,
    /// Script requests that queued a run.
    pub scripts_started: u64,
    /// Script requests that were refused or ignored (already running, not
    /// found, gated).
    pub scripts_refused: u64,
    /// TX and logging actions not run because the firing came from an
    /// offline replay (replay never transmits or records).
    pub replay_suppressed: u64,
    /// Actions dropped because a bounded queue was full.
    pub dropped: u64,
    /// Outcome notifications merged into the previous identical one.
    pub notes_coalesced: u64,
}

/// A request from the UI thread to the trigger host.
#[derive(Clone, Debug)]
pub enum TriggerCommand {
    /// Adds a trigger; rejections are reported in the row status.
    Add {
        /// Definition built with the typed builder.
        config: TriggerConfig,
        /// Initial enabled state.
        enabled: bool,
    },
    /// Atomically replaces `old` by `config`. A rejected replacement leaves
    /// `old` running and reports the reason in the new row.
    Replace {
        /// Slot to retire once the new trigger is accepted.
        old: TriggerId,
        /// New definition.
        config: TriggerConfig,
        /// Initial enabled state of the new trigger.
        enabled: bool,
    },
    /// Removes a trigger and frees its engine slot.
    Remove(TriggerId),
    /// Enables or disables a trigger.
    SetEnabled(TriggerId, bool),
    /// Re-arms a `Once` trigger that already fired.
    Rearm(TriggerId),
    /// Allows StartTx actions again after a Stop all.
    ResumeTx,
    /// The UI thread's answer to a forwarded logging request.
    LoggingOutcome {
        /// The request the outcome answers.
        request: LoggingRequest,
        /// What the UI did.
        outcome: LoggingOutcome,
    },
    /// The UI thread's answer to a forwarded script request.
    ScriptOutcome {
        /// The request the outcome answers.
        request: ScriptRequest,
        /// What the UI did.
        outcome: ScriptOutcome,
    },
}

/// A bookmark created by a firing (REQ-TX-012 Bookmark).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Bookmark {
    /// Trigger that fired.
    pub trigger: TriggerId,
    /// 1-based firing count of the trigger.
    pub firing: u64,
    /// Engine time of the firing.
    pub at: Duration,
    /// Capture sequence of the causing frame, if one caused it.
    pub sequence: Option<u64>,
    /// The causing bus event, if one caused it.
    pub bus_event: Option<CanBusEvent>,
    /// Marker text.
    pub label: String,
}

/// A notification created by a firing (REQ-TX-012 Notify).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Notification {
    /// Trigger that fired.
    pub trigger: TriggerId,
    /// 1-based firing count of the trigger.
    pub firing: u64,
    /// Engine time of the firing.
    pub at: Duration,
    /// Message text.
    pub text: String,
}

/// Published state of one trigger.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TriggerRowStatus {
    /// Engine identifier.
    pub id: TriggerId,
    /// Whether the trigger evaluates.
    pub enabled: bool,
    /// A `Once` trigger waits for a re-arm.
    pub disarmed: bool,
    /// Engine counters (fires, suppressed edges, snapshots).
    pub stats: TriggerStats,
    /// Engine time of the last firing.
    pub last_fire: Option<Duration>,
    /// Why the engine rejected the trigger, if it did.
    pub error: Option<String>,
}

/// Immutable snapshot published by the worker for the UI.
#[derive(Clone, Debug, Default)]
pub struct TriggerStatus {
    /// One entry per live trigger, in insertion order.
    pub rows: Vec<TriggerRowStatus>,
    /// Engine counters.
    pub engine: EngineStats,
    /// Bookmarks, oldest first, at most [`MAX_BOOKMARKS`].
    pub bookmarks: VecDeque<Bookmark>,
    /// Notifications, oldest first, at most [`MAX_NOTIFICATIONS`].
    pub notifications: VecDeque<Notification>,
    /// Completed snapshots, oldest first, at most [`MAX_SNAPSHOTS`].
    pub snapshots: VecDeque<Arc<TriggerSnapshot>>,
    /// Bookmarks dropped to stay within the bound.
    pub bookmarks_dropped: u64,
    /// Notifications dropped to stay within the bound.
    pub notifications_dropped: u64,
    /// Snapshots dropped to stay within the bound.
    pub snapshots_dropped: u64,
    /// Actions that are not available (InvokeScript) and were not run.
    pub undispatched_actions: u64,
    /// Counters of the dispatched TX and logging actions.
    pub actions: ActionStats,
    /// Backlog batches never evaluated because evaluation fell behind.
    pub batches_shed: u64,
    /// Frames in those batches.
    pub frames_shed: u64,
    /// Bus events never evaluated for the same reason.
    pub bus_events_shed: u64,
    /// Measured values never evaluated for the same reason.
    pub values_lost: u64,
    /// Host-level problem to show to the user.
    pub notice: Option<String>,
    /// StartTx actions are refused since a Stop all.
    pub tx_paused: bool,
}

struct RowInfo {
    enabled: bool,
    once: bool,
    disarmed: bool,
    last_fire: Option<Duration>,
    error: Option<String>,
    /// The accepted definition, kept to rebuild the engine on a restart.
    config: Option<TriggerConfig>,
}

/// Engine plus dispatch state owned by the capture worker.
pub struct TriggerHost {
    engine: TriggerEngine,
    rows: BTreeMap<u32, RowInfo>,
    bookmarks: VecDeque<Bookmark>,
    notifications: VecDeque<Notification>,
    snapshots: VecDeque<Arc<TriggerSnapshot>>,
    bookmarks_dropped: u64,
    notifications_dropped: u64,
    snapshots_dropped: u64,
    undispatched: u64,
    actions: ActionStats,
    effects: Vec<Effect>,
    notice: Option<String>,
    tx_paused: bool,
    dirty: bool,
    /// Engine time of the newest frame or bus event and the worker wall time
    /// it was fed.
    last_time: Option<(Duration, Duration)>,
    batches_shed: u64,
    frames_shed: u64,
    bus_events_shed: u64,
    values_lost: u64,
    /// Changes with every definition and its enabled state.
    definitions: u64,
}

impl Default for TriggerHost {
    fn default() -> Self {
        Self::new()
    }
}

impl TriggerHost {
    /// A host with an empty engine and default bounds.
    #[must_use]
    pub fn new() -> Self {
        Self {
            engine: TriggerEngine::new(EngineLimits::default()),
            rows: BTreeMap::new(),
            bookmarks: VecDeque::new(),
            notifications: VecDeque::new(),
            snapshots: VecDeque::new(),
            bookmarks_dropped: 0,
            notifications_dropped: 0,
            snapshots_dropped: 0,
            undispatched: 0,
            actions: ActionStats::default(),
            effects: Vec::new(),
            notice: None,
            tx_paused: false,
            dirty: true,
            last_time: None,
            batches_shed: 0,
            frames_shed: 0,
            bus_events_shed: 0,
            values_lost: 0,
            definitions: 0,
        }
    }

    // No explicit engine start: the engine takes the first observed frame's
    // domain time as the epoch, which is correct for any adapter clock.

    /// Counts a shed backlog batch of `frames` frames (never evaluated).
    pub fn shed(&mut self, frames: usize) {
        self.batches_shed += 1;
        self.frames_shed += frames as u64;
        self.dirty = true;
    }

    /// Counts bus events that were never evaluated.
    pub fn shed_bus(&mut self, events: usize) {
        self.bus_events_shed += events as u64;
        self.dirty = true;
    }

    /// Counts measured values that were never evaluated.
    pub fn lost_values(&mut self, values: u64) {
        if values > 0 {
            self.values_lost += values;
            self.dirty = true;
        }
    }

    /// Signals whose values the enabled triggers need, without duplicates.
    #[must_use]
    pub fn signals(&self) -> Vec<SeriesMeta> {
        let mut needed = Vec::new();
        for row in self.rows.values().filter(|row| row.enabled) {
            if let Some(config) = &row.config {
                config.condition.measured_signals(&mut needed);
            }
        }
        let mut known = HashSet::new();
        let needed = needed.into_iter().filter(|meta| known.insert(&meta.key));
        needed.cloned().collect()
    }

    /// Changes when [`Self::signals`] can have changed.
    #[must_use]
    pub const fn definitions(&self) -> u64 {
        self.definitions
    }

    /// Records a host-level problem for the UI.
    pub fn note(&mut self, text: impl Into<String>) {
        self.notice = Some(text.into());
        self.dirty = true;
    }

    /// Refuses StartTx actions until [`TriggerCommand::ResumeTx`]. The next
    /// match would otherwise undo a Stop all within milliseconds.
    pub fn pause_tx(&mut self) {
        self.tx_paused = true;
        self.dirty = true;
    }

    /// Whether StartTx actions are refused since a Stop all.
    #[must_use]
    pub const fn is_tx_paused(&self) -> bool {
        self.tx_paused
    }

    /// Applies one UI command.
    pub fn apply(&mut self, command: TriggerCommand) {
        self.dirty = true;
        self.definitions += 1;
        match command {
            TriggerCommand::Add { config, enabled } => self.add(config, enabled),
            TriggerCommand::Replace {
                old,
                config,
                enabled,
            } => self.replace(old, config, enabled),
            TriggerCommand::Remove(id) => {
                let Some(row) = self.rows.remove(&id.0) else {
                    return;
                };
                if row.error.is_some() {
                    return;
                }
                match self.engine.remove(id) {
                    Ok(outputs) => {
                        for output in outputs {
                            self.handle(output);
                        }
                    }
                    Err(error) => self.notice = Some(format!("Trigger {}: {error:?}", id.0)),
                }
            }
            TriggerCommand::SetEnabled(id, enabled) => {
                let Some(row) = self.rows.get_mut(&id.0) else {
                    return;
                };
                if row.error.is_some() {
                    return;
                }
                row.enabled = enabled;
                self.set_enabled_in_engine(id, enabled);
            }
            TriggerCommand::LoggingOutcome { request, outcome } => {
                self.logging_outcome(request, outcome);
            }
            TriggerCommand::ScriptOutcome { request, outcome } => {
                self.script_outcome(request, &outcome);
            }
            TriggerCommand::ResumeTx => self.tx_paused = false,
            TriggerCommand::Rearm(id) => {
                if self.engine.rearm(id).is_ok() {
                    if let Some(row) = self.rows.get_mut(&id.0) {
                        row.disarmed = false;
                    }
                }
            }
        }
    }

    fn add(&mut self, config: TriggerConfig, enabled: bool) {
        let id = config.id;
        if !self.admit_row(id) {
            return;
        }
        let once = config.rearm == RearmPolicy::Once;
        let kept = config.clone();
        let result = self.engine.add(config).map(|()| Vec::new());
        self.settle(id, once, enabled, kept, result);
    }

    /// Replaces a live `old` trigger atomically; without a live `old` (it was
    /// rejected or is unknown) the definition is simply added.
    fn replace(&mut self, old: TriggerId, config: TriggerConfig, enabled: bool) {
        let live = self.rows.get(&old.0).is_some_and(|row| row.error.is_none());
        let id = config.id;
        if !live || id == old {
            // The panel always allocates a new identifier; anything else is
            // added (and a duplicate reported) rather than guessed at.
            self.add(config, enabled);
            return;
        }
        if !self.admit_row(id) {
            return;
        }
        let once = config.rearm == RearmPolicy::Once;
        let kept = config.clone();
        let result = self.engine.replace(old, config);
        if result.is_ok() {
            self.rows.remove(&old.0);
        }
        self.settle(id, once, enabled, kept, result);
    }

    /// Whether a row for `id` may be created; reports why not.
    fn admit_row(&mut self, id: TriggerId) -> bool {
        if self.rows.contains_key(&id.0) {
            self.notice = Some(format!("Trigger {} already exists", id.0));
            return false;
        }
        if self.rows.len() >= MAX_ROWS {
            self.notice = Some("Too many triggers in this capture session".into());
            return false;
        }
        true
    }

    /// Records the engine's answer to an add or replace as the row of `id`.
    fn settle(
        &mut self,
        id: TriggerId,
        once: bool,
        enabled: bool,
        config: TriggerConfig,
        result: Result<Vec<TriggerOutput>, canexus_core::trigger::TriggerError>,
    ) {
        let error = match result {
            Ok(outputs) => {
                for output in outputs {
                    self.handle(output);
                }
                None
            }
            Err(canexus_core::trigger::TriggerError::TooManyTriggers) => {
                Some("The engine has no free trigger slot; delete a trigger first".to_owned())
            }
            Err(error) => Some(format!("Rejected by the engine: {error:?}")),
        };
        let accepted = error.is_none();
        self.rows.insert(
            id.0,
            RowInfo {
                enabled: enabled && accepted,
                once,
                disarmed: false,
                last_fire: None,
                error,
                config: accepted.then_some(config),
            },
        );
        if accepted && !enabled {
            self.set_enabled_in_engine(id, false);
        }
    }

    fn set_enabled_in_engine(&mut self, id: TriggerId, enabled: bool) {
        match self.engine.set_enabled(id, enabled) {
            Ok(outputs) => {
                for output in outputs {
                    self.handle(output);
                }
            }
            Err(error) => self.notice = Some(format!("Trigger {}: {error:?}", id.0)),
        }
    }

    /// Feeds observed frames, in capture order and unfiltered. `wall` is the
    /// worker's monotonic time, used only to extrapolate the frame clock in
    /// [`Self::tick`].
    pub fn feed(&mut self, frames: &[Observed<CanFrame>], wall: Duration) {
        if frames.is_empty() {
            return;
        }
        self.dirty = true;
        for frame in frames {
            if let Some(ns) = frame.timestamp.elapsed_ns() {
                self.last_time = Some((Duration::from_nanos(ns), wall));
            }
            for output in self.engine.on_frame(frame) {
                self.handle(output);
            }
        }
    }

    /// Feeds error frames and controller state changes, in the order they
    /// arrived. `wall` is the clock of [`Self::feed`].
    pub fn feed_bus(&mut self, events: &[Observed<CanBusEvent>], wall: Duration) {
        for event in events {
            self.dirty = true;
            let now = self.engine_time(wall).unwrap_or_default();
            let outputs = self.engine.on_bus_event(event, now);
            self.last_time = Some((self.engine.now(), wall));
            for output in outputs {
                self.handle(output);
            }
        }
    }

    /// Feeds measured values, after the frames that carried them. `wall` is
    /// the clock of [`Self::feed`].
    pub fn feed_values(&mut self, values: &[WatchedValue], wall: Duration) {
        for value in values {
            self.dirty = true;
            let now = self.engine_time(wall).unwrap_or_default();
            for output in self.engine.on_value(value, now) {
                self.handle(output);
            }
        }
    }

    /// The newest engine time plus the wall time elapsed since (the adapter's
    /// synthetic clock is never mixed with raw wall time).
    fn engine_time(&self, wall: Duration) -> Option<Duration> {
        self.last_time
            .map(|(time, fed)| time.saturating_add(wall.saturating_sub(fed)))
    }

    /// Drives time conditions between frames. They wait for the first frame
    /// or bus event of the session.
    pub fn tick(&mut self, wall: Duration) {
        let Some(now) = self.engine_time(wall) else {
            return;
        };
        for output in self.engine.on_time(now) {
            self.dirty = true;
            self.handle(output);
        }
    }

    /// Restarts evaluation from a clean engine with the same definitions and
    /// enabled states, for a replay position jump (seek, rewind, loop). Pending
    /// snapshots complete as incomplete; `Once` triggers are armed again and
    /// the engine counters start over. Bookmarks, notifications, snapshots and
    /// action counters are kept.
    pub fn restart_evaluation(&mut self) {
        self.flush();
        let mut engine = TriggerEngine::new(EngineLimits::default());
        for (id, row) in &mut self.rows {
            let Some(config) = &row.config else {
                continue;
            };
            if let Err(error) = engine.add(config.clone()) {
                row.error = Some(format!("Rejected by the engine: {error:?}"));
                row.enabled = false;
                row.config = None;
                continue;
            }
            row.disarmed = false;
            if !row.enabled {
                let _ = engine.set_enabled(TriggerId(*id), false);
            }
        }
        self.engine = engine;
        self.last_time = None;
        self.dirty = true;
    }

    /// Completes pending snapshots as incomplete (capture stop).
    pub fn flush(&mut self) {
        for output in self.engine.flush() {
            self.dirty = true;
            self.handle(output);
        }
    }

    /// Returns true once after anything changed.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    fn handle(&mut self, output: TriggerOutput) {
        match output {
            TriggerOutput::Fired(firing) => self.dispatch(firing),
            TriggerOutput::Snapshot(snapshot) => {
                if self.snapshots.len() >= MAX_SNAPSHOTS {
                    self.snapshots.pop_front();
                    self.snapshots_dropped += 1;
                }
                self.snapshots.push_back(Arc::new(snapshot));
            }
            // The output enum is non-exhaustive; unknown outputs are ignored.
            _ => {}
        }
    }

    fn dispatch(&mut self, firing: TriggerFiring) {
        if let Some(row) = self.rows.get_mut(&firing.trigger.0) {
            row.last_fire = Some(firing.at);
            row.disarmed = row.once;
        }
        let sequence = firing.event.map(|event| event.sequence);
        let origin = ActionOrigin {
            trigger: firing.trigger,
            firing: firing.sequence,
            at: firing.at,
        };
        for action in firing.actions {
            match action {
                TriggerAction::Bookmark { label } => {
                    if self.bookmarks.len() >= MAX_BOOKMARKS {
                        self.bookmarks.pop_front();
                        self.bookmarks_dropped += 1;
                    }
                    self.bookmarks.push_back(Bookmark {
                        trigger: firing.trigger,
                        firing: firing.sequence,
                        at: firing.at,
                        sequence,
                        bus_event: firing.bus_event.map(|event| event.value),
                        label,
                    });
                }
                TriggerAction::Notify { text } => {
                    if self.notifications.len() >= MAX_NOTIFICATIONS {
                        self.notifications.pop_front();
                        self.notifications_dropped += 1;
                    }
                    self.notifications.push_back(Notification {
                        trigger: firing.trigger,
                        firing: firing.sequence,
                        at: firing.at,
                        text,
                    });
                }
                TriggerAction::StartTx { job, .. } => {
                    self.push_effect(origin, EffectKind::StartTx(job));
                }
                TriggerAction::StopTx { job } => {
                    self.push_effect(origin, EffectKind::StopTx(job));
                }
                TriggerAction::StartLogging { .. } => {
                    self.push_effect(origin, EffectKind::StartLogging);
                }
                TriggerAction::StopLogging { .. } => {
                    self.push_effect(origin, EffectKind::StopLogging);
                }
                TriggerAction::InvokeScript { id, .. } => {
                    self.push_effect(origin, EffectKind::InvokeScript(id));
                }
                // Any future action is never executed.
                _ => self.undispatched += 1,
            }
        }
    }

    fn push_effect(&mut self, origin: ActionOrigin, kind: EffectKind) {
        if self.effects.len() >= MAX_EFFECTS {
            self.actions.dropped += 1;
            self.push_note(
                origin,
                "Action dropped: too many pending actions".to_owned(),
            );
            return;
        }
        self.effects.push(Effect { origin, kind });
    }

    /// Takes the effects requested since the last call (at most
    /// [`MAX_EFFECTS`]), in firing order.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// Records a notification for an action outcome. An identical
    /// consecutive text of the same trigger is merged (and counted), so a
    /// trigger that fires every frame cannot flush the log; the counters stay
    /// exact.
    fn push_note(&mut self, origin: ActionOrigin, text: String) {
        self.dirty = true;
        if self
            .notifications
            .back()
            .is_some_and(|last| last.trigger == origin.trigger && last.text == text)
        {
            self.actions.notes_coalesced += 1;
            return;
        }
        if self.notifications.len() >= MAX_NOTIFICATIONS {
            self.notifications.pop_front();
            self.notifications_dropped += 1;
        }
        self.notifications.push_back(Notification {
            trigger: origin.trigger,
            firing: origin.firing,
            at: origin.at,
            text,
        });
    }

    /// Counts a TX action outcome decided by the worker and notifies.
    pub fn report_tx(&mut self, origin: ActionOrigin, row: &str, outcome: &TxOutcome) {
        let text = match outcome {
            TxOutcome::Started => {
                self.actions.tx_started += 1;
                format!("Start TX: {row} started")
            }
            TxOutcome::RefusedDisarmed => {
                self.actions.tx_refused_disarmed += 1;
                format!("Start TX refused: transmission is not armed in this measurement ({row})")
            }
            TxOutcome::RefusedStale => {
                self.actions.tx_refused_stale += 1;
                format!("Start TX refused: {row}: the measurement does not have its latest definition yet")
            }
            TxOutcome::RefusedMissingRow(reason) => {
                self.actions.tx_refused_missing_row += 1;
                format!("Start TX refused: {row}: {reason}")
            }
            TxOutcome::Rejected(reason) => {
                self.actions.tx_rejected += 1;
                format!("Start TX rejected: {row}: {reason}")
            }
            TxOutcome::Stopped => {
                self.actions.tx_stopped += 1;
                format!("Stop TX: {row} stopped")
            }
            TxOutcome::NotRunning => {
                self.actions.tx_stop_not_running += 1;
                format!("Stop TX: {row} was not running")
            }
        };
        self.push_note(origin, text);
    }

    /// Counts a logging request handed to the UI thread.
    pub fn logging_forwarded(&mut self) {
        self.actions.logging_forwarded += 1;
        self.dirty = true;
    }

    /// Counts a logging request that could not be handed over (queue full).
    pub fn logging_dropped(&mut self, request: LoggingRequest) {
        self.actions.dropped += 1;
        self.push_note(
            request.origin,
            "Logging action dropped: the UI has not consumed earlier requests".to_owned(),
        );
    }

    /// Counts a TX or logging action of a replay firing that is not run and
    /// notifies once per identical text.
    pub fn report_replay_suppressed(&mut self, origin: ActionOrigin, action: &str) {
        self.actions.replay_suppressed += 1;
        self.push_note(
            origin,
            format!("{action} not run: triggers in a replay never transmit or record"),
        );
    }

    /// Counts a script request handed to the UI thread.
    pub fn script_forwarded(&mut self) {
        self.actions.scripts_forwarded += 1;
        self.dirty = true;
    }

    /// Counts a script request that could not be handed over (queue full).
    pub fn script_dropped(&mut self, request: ScriptRequest) {
        self.actions.dropped += 1;
        self.push_note(
            request.origin,
            "Script action dropped: the UI has not consumed earlier requests".to_owned(),
        );
    }

    fn script_outcome(&mut self, request: ScriptRequest, outcome: &ScriptOutcome) {
        let text = match outcome {
            ScriptOutcome::Started(name) => {
                self.actions.scripts_started += 1;
                format!("Run script: {name} started")
            }
            ScriptOutcome::AlreadyRunning(name) => {
                self.actions.scripts_refused += 1;
                format!("Run script ignored: {name} is still running")
            }
            ScriptOutcome::NotFound => {
                self.actions.scripts_refused += 1;
                format!(
                    "Run script refused: script #{} is not part of the open project",
                    request.script.0
                )
            }
            ScriptOutcome::Refused(name, reason) => {
                self.actions.scripts_refused += 1;
                format!("Run script refused: {name}: {reason}")
            }
        };
        self.push_note(request.origin, text);
    }

    fn logging_outcome(&mut self, request: LoggingRequest, outcome: LoggingOutcome) {
        let text = match outcome {
            LoggingOutcome::StartRequested => {
                self.actions.logging_start_requested += 1;
                "Start logging: recording start requested (frames before the trigger are not recorded)"
            }
            LoggingOutcome::StopRequested => {
                self.actions.logging_stop_requested += 1;
                "Stop logging: recording stop requested"
            }
            LoggingOutcome::AlreadyRecording => {
                self.actions.logging_ignored += 1;
                "Start logging ignored: a recording is already active"
            }
            LoggingOutcome::NoDirectory => {
                self.actions.logging_ignored += 1;
                "Start logging ignored: no output directory is set"
            }
            LoggingOutcome::NotRecording => {
                self.actions.logging_ignored += 1;
                "Stop logging ignored: nothing is recording"
            }
            LoggingOutcome::Unavailable => {
                self.actions.logging_ignored += 1;
                match request.kind {
                    LoggingKind::Start => "Start logging ignored: recording is unavailable",
                    LoggingKind::Stop => "Stop logging ignored: recording is unavailable",
                }
            }
        };
        self.push_note(request.origin, text.to_owned());
    }

    /// Builds the immutable snapshot for the UI.
    #[must_use]
    pub fn status(&self) -> Arc<TriggerStatus> {
        let rows = self
            .rows
            .iter()
            .map(|(id, row)| TriggerRowStatus {
                id: TriggerId(*id),
                enabled: row.enabled,
                disarmed: row.disarmed,
                stats: self
                    .engine
                    .trigger_stats(TriggerId(*id))
                    .unwrap_or_default(),
                last_fire: row.last_fire,
                error: row.error.clone(),
            })
            .collect();
        Arc::new(TriggerStatus {
            rows,
            engine: self.engine.stats(),
            bookmarks: self.bookmarks.clone(),
            notifications: self.notifications.clone(),
            snapshots: self.snapshots.clone(),
            bookmarks_dropped: self.bookmarks_dropped,
            notifications_dropped: self.notifications_dropped,
            snapshots_dropped: self.snapshots_dropped,
            undispatched_actions: self.undispatched,
            actions: self.actions,
            batches_shed: self.batches_shed,
            frames_shed: self.frames_shed,
            bus_events_shed: self.bus_events_shed,
            values_lost: self.values_lost,
            notice: self.notice.clone(),
            tx_paused: self.tx_paused,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        trigger::{
            CaptureConfig, Condition, FrameCondition, IdMatch, LoggingTargetId, ScriptId,
            TriggerBuilder,
        },
        SourceId,
    };

    fn frame(sequence: u64, tick: u64, id: u16) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                tick,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                1,
                &[id as u8],
            )
            .unwrap(),
        }
    }

    fn on_id(id: u32, rearm: RearmPolicy) -> TriggerBuilder {
        let id16 = u16::try_from(id).unwrap();
        TriggerBuilder::new(
            TriggerId(id),
            Condition::frame(
                FrameCondition::any().with_id(IdMatch::exact(CanId::standard(id16).unwrap())),
            ),
        )
        .rearm(rearm)
    }

    /// Trigger `id` firing on every frame with CAN identifier `can_id`.
    fn on_id_with(id: u32, can_id: u16) -> TriggerConfig {
        TriggerBuilder::new(
            TriggerId(id),
            Condition::frame(
                FrameCondition::any().with_id(IdMatch::exact(CanId::standard(can_id).unwrap())),
            ),
        )
        .build()
    }

    fn add(host: &mut TriggerHost, config: TriggerConfig, enabled: bool) {
        host.apply(TriggerCommand::Add { config, enabled });
    }

    #[test]
    fn bookmark_and_notify_are_dispatched_with_the_causing_sequence() {
        let mut host = TriggerHost::new();
        let config = on_id(0x123, RearmPolicy::Every)
            .action(TriggerAction::bookmark("mark"))
            .action(TriggerAction::notify("hello"))
            .build();
        add(&mut host, config, true);
        host.feed(
            &[frame(0, 0, 1), frame(1, 10, 0x123), frame(2, 20, 2)],
            Duration::ZERO,
        );
        let status = host.status();
        assert_eq!(status.rows[0].stats.fires, 1);
        assert_eq!(status.rows[0].last_fire, Some(Duration::from_millis(10)));
        let bookmark = &status.bookmarks[0];
        assert_eq!(
            (bookmark.sequence, bookmark.label.as_str()),
            (Some(1), "mark")
        );
        assert_eq!(status.notifications[0].text, "hello");
        assert_eq!(status.undispatched_actions, 0);
    }

    #[test]
    fn side_effect_actions_become_bounded_effects() {
        let mut host = TriggerHost::new();
        let config = on_id(1, RearmPolicy::Every)
            .action(TriggerAction::start_tx(TxJobRef(7)))
            .action(TriggerAction::StopTx { job: TxJobRef(7) })
            .action(TriggerAction::StartLogging {
                target: LoggingTargetId(0),
            })
            .action(TriggerAction::invoke_script(ScriptId(1)))
            .build();
        add(&mut host, config, true);
        host.feed(&[frame(0, 0, 1)], Duration::ZERO);
        let status = host.status();
        assert_eq!(status.rows[0].stats.fires, 1);
        assert_eq!(status.undispatched_actions, 0);
        assert!(status.bookmarks.is_empty() && status.notifications.is_empty());
        let kinds: Vec<EffectKind> = host.take_effects().iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                EffectKind::StartTx(TxJobRef(7)),
                EffectKind::StopTx(TxJobRef(7)),
                EffectKind::StartLogging,
                EffectKind::InvokeScript(ScriptId(1)),
            ]
        );
        assert!(host.take_effects().is_empty());
    }

    #[test]
    fn script_outcomes_are_counted_and_notified() {
        let mut host = TriggerHost::new();
        let request = ScriptRequest {
            origin: ActionOrigin {
                trigger: TriggerId(1),
                firing: 1,
                at: Duration::ZERO,
            },
            script: ScriptId(3),
        };
        host.script_forwarded();
        host.apply(TriggerCommand::ScriptOutcome {
            request,
            outcome: ScriptOutcome::Started("check.py".to_owned()),
        });
        host.apply(TriggerCommand::ScriptOutcome {
            request,
            outcome: ScriptOutcome::Refused("check.py".to_owned(), "approve the launch".to_owned()),
        });
        host.apply(TriggerCommand::ScriptOutcome {
            request,
            outcome: ScriptOutcome::NotFound,
        });
        host.script_dropped(request);
        let status = host.status();
        let stats = status.actions;
        assert_eq!(
            (
                stats.scripts_forwarded,
                stats.scripts_started,
                stats.scripts_refused,
                stats.dropped
            ),
            (1, 1, 2, 1)
        );
        let texts: Vec<&str> = status
            .notifications
            .iter()
            .map(|note| note.text.as_str())
            .collect();
        assert_eq!(texts[0], "Run script: check.py started");
        assert!(texts[1].contains("approve the launch"));
        assert!(texts[2].contains("script #3"));
    }

    #[test]
    fn pending_effects_are_bounded_and_identical_notes_are_coalesced() {
        let mut host = TriggerHost::new();
        add(
            &mut host,
            on_id(1, RearmPolicy::Every)
                .action(TriggerAction::start_tx(TxJobRef(1)))
                .build(),
            true,
        );
        let frames: Vec<_> = (0..(MAX_EFFECTS as u64 + 10))
            .map(|n| frame(n, n, 1))
            .collect();
        host.feed(&frames, Duration::ZERO);
        assert_eq!(host.take_effects().len(), MAX_EFFECTS);
        let status = host.status();
        assert_eq!(status.actions.dropped, 10);
        assert_eq!(status.notifications.len(), 1, "identical notes merge");
        assert_eq!(status.actions.notes_coalesced, 9);
    }

    #[test]
    fn outcomes_are_counted_and_notified() {
        let mut host = TriggerHost::new();
        let origin = ActionOrigin {
            trigger: TriggerId(1),
            firing: 1,
            at: Duration::ZERO,
        };
        host.report_tx(origin, "Send 1", &TxOutcome::RefusedDisarmed);
        host.report_tx(origin, "Send 1", &TxOutcome::Started);
        host.report_tx(origin, "Send 1", &TxOutcome::Stopped);
        host.report_tx(origin, "Send 1", &TxOutcome::NotRunning);
        host.report_tx(
            origin,
            "Send 9",
            &TxOutcome::RefusedMissingRow("deleted".into()),
        );
        host.apply(TriggerCommand::LoggingOutcome {
            request: LoggingRequest {
                origin,
                kind: LoggingKind::Start,
            },
            outcome: LoggingOutcome::NoDirectory,
        });
        let status = host.status();
        let stats = status.actions;
        assert_eq!(stats.tx_refused_disarmed, 1);
        assert_eq!(stats.tx_started, 1);
        assert_eq!(stats.tx_stopped, 1);
        assert_eq!(stats.tx_stop_not_running, 1);
        assert_eq!(stats.tx_refused_missing_row, 1);
        assert_eq!(stats.logging_ignored, 1);
        assert_eq!(status.notifications.len(), 6);
        assert!(status.notifications[0].text.contains("not armed"));
    }

    #[test]
    fn once_and_holdoff_suppression_are_visible_in_the_status() {
        let mut host = TriggerHost::new();
        add(&mut host, on_id(1, RearmPolicy::Once).build(), true);
        add(
            &mut host,
            on_id(2, RearmPolicy::Holdoff(Duration::from_millis(100))).build(),
            true,
        );
        host.feed(
            &[
                frame(0, 0, 1),
                frame(1, 10, 2),
                frame(2, 20, 1),
                frame(3, 50, 2),
            ],
            Duration::ZERO,
        );
        host.feed(&[frame(4, 200, 2)], Duration::ZERO);
        let status = host.status();
        let once = &status.rows[0];
        assert_eq!(once.stats.fires, 1);
        assert_eq!(once.stats.suppressed_once, 1);
        assert!(once.disarmed);
        let holdoff = &status.rows[1];
        assert_eq!(holdoff.stats.fires, 2);
        assert_eq!(holdoff.stats.suppressed_holdoff, 1);
        host.apply(TriggerCommand::Rearm(TriggerId(1)));
        assert!(!host.status().rows[0].disarmed);
    }

    #[test]
    fn disabled_triggers_do_not_fire_and_enabling_resumes() {
        let mut host = TriggerHost::new();
        add(&mut host, on_id(1, RearmPolicy::Every).build(), false);
        host.feed(&[frame(0, 0, 1), frame(1, 10, 1)], Duration::ZERO);
        assert_eq!(host.status().rows[0].stats.fires, 0);
        assert!(!host.status().rows[0].enabled);
        host.apply(TriggerCommand::SetEnabled(TriggerId(1), true));
        host.feed(&[frame(2, 20, 1)], Duration::ZERO);
        assert_eq!(host.status().rows[0].stats.fires, 1);
        host.apply(TriggerCommand::SetEnabled(TriggerId(1), false));
        host.feed(&[frame(3, 30, 1)], Duration::ZERO);
        assert_eq!(host.status().rows[0].stats.fires, 1);
    }

    #[test]
    fn snapshots_surface_flags_and_flush_marks_incomplete() {
        let mut host = TriggerHost::new();
        let config = on_id(9, RearmPolicy::Every)
            .capture(CaptureConfig::new(3, 2).with_max_pending(2))
            .build();
        add(&mut host, config, true);
        // Only one frame precedes the trigger: pre history is short.
        host.feed(
            &[
                frame(0, 0, 1),
                frame(1, 10, 9),
                frame(2, 20, 2),
                frame(3, 30, 3),
            ],
            Duration::ZERO,
        );
        // Sequence 5 is missing (4 never reached the engine).
        host.feed(&[frame(5, 40, 9)], Duration::ZERO);
        host.flush();
        let status = host.status();
        assert_eq!(status.snapshots.len(), 2);
        let first = &status.snapshots[0];
        assert_eq!((first.pre.len(), first.post.len()), (1, 2));
        assert!(first.flags.pre_history_short && !first.flags.post_incomplete);
        assert_eq!(first.trigger_frame.map(|f| f.id.sequence), Some(1));
        let second = &status.snapshots[1];
        assert!(second.flags.post_incomplete, "flush completes it early");
        assert_eq!(second.flags.pre_missing_events, 1);
    }

    #[test]
    fn retained_results_are_bounded() {
        let mut host = TriggerHost::new();
        let config = on_id(1, RearmPolicy::Every)
            .action(TriggerAction::bookmark("b"))
            .action(TriggerAction::notify("n"))
            .capture(CaptureConfig::new(0, 0))
            .build();
        add(&mut host, config, true);
        let total = (MAX_BOOKMARKS + 10) as u64;
        let frames: Vec<_> = (0..total).map(|i| frame(i, i, 1)).collect();
        host.feed(&frames, Duration::ZERO);
        let status = host.status();
        assert_eq!(status.bookmarks.len(), MAX_BOOKMARKS);
        assert_eq!(status.bookmarks_dropped, 10);
        assert_eq!(status.notifications.len(), MAX_NOTIFICATIONS);
        assert_eq!(status.snapshots.len(), MAX_SNAPSHOTS);
        assert_eq!(status.snapshots_dropped, total - MAX_SNAPSHOTS as u64);
    }

    #[test]
    fn rejections_and_removals_are_reported_without_panicking() {
        let mut host = TriggerHost::new();
        let bad = on_id(1, RearmPolicy::Holdoff(Duration::ZERO)).build();
        add(&mut host, bad, true);
        let status = host.status();
        assert!(status.rows[0]
            .error
            .as_deref()
            .unwrap()
            .contains("Rejected"));
        host.apply(TriggerCommand::Remove(TriggerId(1)));
        assert!(host.status().rows.is_empty());
        add(&mut host, on_id(2, RearmPolicy::Every).build(), true);
        host.apply(TriggerCommand::Remove(TriggerId(2)));
        host.feed(&[frame(0, 0, 2)], Duration::ZERO);
        let status = host.status();
        assert!(status.rows.is_empty(), "removed triggers are gone");
        assert!(status.notice.is_none());
        host.apply(TriggerCommand::Remove(TriggerId(99)));
        host.apply(TriggerCommand::SetEnabled(TriggerId(99), true));
        // Adding a live identifier again is refused instead of overwriting.
        add(&mut host, on_id(3, RearmPolicy::Every).build(), true);
        add(&mut host, on_id(3, RearmPolicy::Every).build(), true);
        assert!(host.status().notice.is_some());
    }

    #[test]
    fn removals_and_edits_free_engine_slots_within_one_session() {
        let slots = u32::try_from(EngineLimits::default().max_triggers).unwrap();
        let mut host = TriggerHost::new();
        for id in 1..=slots {
            host.apply(TriggerCommand::Add {
                config: on_id_with(id, 1),
                enabled: true,
            });
        }
        host.apply(TriggerCommand::Add {
            config: on_id_with(slots + 1, 1),
            enabled: true,
        });
        let full = host.status();
        assert!(full
            .rows
            .last()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("no free"));
        host.apply(TriggerCommand::Remove(TriggerId(slots + 1)));
        host.apply(TriggerCommand::Remove(TriggerId(1)));
        host.apply(TriggerCommand::Add {
            config: on_id_with(slots + 2, 1),
            enabled: true,
        });
        let status = host.status();
        assert_eq!(status.rows.len(), slots as usize);
        assert!(status.rows.iter().all(|row| row.error.is_none()));
        // A full engine still accepts any number of edits.
        let mut current = 2;
        for next in 1_000..1_000 + 3 * slots {
            host.apply(TriggerCommand::Replace {
                old: TriggerId(current),
                config: on_id_with(next, 1),
                enabled: true,
            });
            current = next;
        }
        let status = host.status();
        assert_eq!(status.rows.len(), slots as usize);
        assert!(status.rows.iter().all(|row| row.error.is_none()));
        host.feed(&[frame(0, 0, 1)], Duration::ZERO);
        assert!(host.status().rows.iter().all(|row| row.stats.fires == 1));
    }

    #[test]
    fn removing_a_collecting_trigger_publishes_its_incomplete_snapshot() {
        let mut host = TriggerHost::new();
        let config = on_id(1, RearmPolicy::Every)
            .capture(CaptureConfig::new(1, 5))
            .build();
        add(&mut host, config, true);
        host.feed(&[frame(0, 0, 1)], Duration::ZERO);
        assert!(host.status().snapshots.is_empty());
        host.apply(TriggerCommand::Remove(TriggerId(1)));
        let status = host.status();
        assert_eq!(status.snapshots.len(), 1);
        assert!(status.snapshots[0].flags.post_incomplete);
        assert!(status.rows.is_empty());
    }

    #[test]
    fn an_accepted_replacement_keeps_the_disabled_state_and_order() {
        let mut host = TriggerHost::new();
        host.apply(TriggerCommand::Add {
            config: on_id_with(1, 1),
            enabled: true,
        });
        host.apply(TriggerCommand::Add {
            config: on_id_with(2, 1),
            enabled: true,
        });
        host.apply(TriggerCommand::Replace {
            old: TriggerId(1),
            config: on_id_with(3, 1),
            enabled: false,
        });
        host.feed(&[frame(0, 0, 1)], Duration::ZERO);
        let status = host.status();
        let ids: Vec<_> = status.rows.iter().map(|row| row.id.0).collect();
        assert_eq!(ids, vec![2, 3]);
        assert!(!status.rows[1].enabled);
        assert_eq!(status.rows[1].stats.fires, 0, "disabled replacement");
        assert_eq!(status.rows[0].stats.fires, 1);
    }

    #[test]
    fn time_triggers_are_driven_between_frames_after_the_first_frame() {
        use canexus_core::trigger::TimeCondition;
        let mut host = TriggerHost::new();
        let config = TriggerBuilder::new(
            TriggerId(1),
            Condition::Time(TimeCondition::AfterStart(Duration::from_secs(1))),
        )
        .action(TriggerAction::bookmark("late"))
        .build();
        add(&mut host, config, true);
        // Without any frame the domain clock is unknown: nothing fires.
        host.tick(Duration::from_secs(5));
        assert_eq!(host.status().rows[0].stats.fires, 0);
        host.feed(&[frame(0, 0, 1)], Duration::from_millis(10));
        host.tick(Duration::from_millis(500));
        assert_eq!(host.status().rows[0].stats.fires, 0);
        // No further traffic: wall time since the frame advances the clock.
        host.tick(Duration::from_millis(1_100));
        let status = host.status();
        assert_eq!(status.rows[0].stats.fires, 1);
        assert_eq!(status.bookmarks[0].sequence, None, "time-driven firing");
    }

    #[test]
    fn shed_batches_are_counted_persistently() {
        let mut host = TriggerHost::new();
        host.shed(4);
        host.note("transient");
        host.note("overwritten");
        host.shed(4);
        let status = host.status();
        assert_eq!((status.batches_shed, status.frames_shed), (2, 8));
    }

    #[test]
    fn the_first_frame_sets_the_epoch_for_any_clock_origin() {
        use canexus_core::trigger::TimeCondition;
        let mut host = TriggerHost::new();
        let config = TriggerBuilder::new(
            TriggerId(1),
            Condition::Time(TimeCondition::AfterStart(Duration::from_secs(1))),
        )
        .build();
        add(&mut host, config, true);
        // The adapter clock starts at 1 hour, not zero.
        host.feed(&[frame(0, 3_600_000, 1)], Duration::ZERO);
        assert_eq!(host.status().rows[0].stats.fires, 0);
        host.tick(Duration::from_millis(1_100));
        assert_eq!(host.status().rows[0].stats.fires, 1);
    }

    #[test]
    fn a_rejected_replacement_keeps_the_old_trigger() {
        let mut host = TriggerHost::new();
        add(&mut host, on_id(1, RearmPolicy::Every).build(), true);
        let bad = on_id(2, RearmPolicy::Holdoff(Duration::ZERO)).build();
        host.apply(TriggerCommand::Replace {
            old: TriggerId(1),
            config: bad,
            enabled: true,
        });
        host.feed(&[frame(0, 0, 1)], Duration::ZERO);
        let status = host.status();
        assert_eq!(status.rows.len(), 2);
        assert_eq!(status.rows[0].stats.fires, 1, "old trigger still runs");
        assert!(status.rows[1].error.is_some());
        host.apply(TriggerCommand::Replace {
            old: TriggerId(1),
            config: on_id(3, RearmPolicy::Every).build(),
            enabled: true,
        });
        let status = host.status();
        assert!(
            status.rows.iter().all(|r| r.id != TriggerId(1)),
            "old retired"
        );
    }
}
