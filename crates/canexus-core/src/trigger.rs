//! Headless, sans-IO trigger engine with pre/post-trigger capture
//! (REQ-TX-011, REQ-TX-012, REQ-TX-013).
//!
//! The host feeds observed CAN frames ([`TriggerEngine::on_frame`]), error
//! frames and controller state changes ([`TriggerEngine::on_bus_event`]),
//! measured values ([`TriggerEngine::on_value`]) and time ([`TriggerEngine::on_time`]). The engine evaluates configured triggers in
//! insertion order and returns [`TriggerOutput`]s: firings with typed
//! [`TriggerAction`]s and completed [`TriggerSnapshot`]s. It never performs a
//! side effect; actions that need authorization carry that requirement and
//! the dispatcher must check it.
//!
//! # Clock
//!
//! Engine time is a monotonic `Duration`. Frames contribute
//! `timestamp.elapsed_ns()`; the first frame with a representable time locks
//! the clock domain. Frames of other domains or without a representable time
//! are skipped entirely (not evaluated, no history, no time/epoch effect) and
//! counted in [`EngineStats::foreign_clock_frames`]. `on_time` must use the same domain.
//! Time moving backwards is clamped and counted.
//!
//! Bus events are never skipped because of their clock: one of another domain
//! is evaluated at the host's current engine time. Before the first frame
//! they run on a provisional clock, and what triggers remember is moved to
//! the frame clock once a frame locks another domain.
//!
//! # Loss information
//!
//! The observation stream has no explicit gap events. Upstream loss is
//! inferred from per-source sequence gaps (`RawEventId::sequence`) and is a
//! heuristic: it counts events missing *from the stream fed to the engine*,
//! including events the caller filtered out before feeding.
//!
//! # Lifecycle
//!
//! [`TriggerEngine::add`] takes a slot and reserves the worst-case capture
//! buffer of the trigger; [`TriggerEngine::remove`] frees both, and
//! [`TriggerEngine::replace`] swaps a definition atomically in place. Both
//! complete the retired trigger's collecting snapshots as incomplete.
//!
//! # Condition syntax
//!
//! Triggers are built from typed values ([`Condition`], [`TriggerBuilder`]).
//! A text expression syntax is an open decision and intentionally absent.

pub mod action;
pub mod capture;
pub mod condition;
mod node;

use std::{collections::HashMap, time::Duration};

pub use action::{LoggingTargetId, RequiredAuthorization, ScriptId, TriggerAction, TxJobRef};
pub use capture::{CaptureConfig, SnapshotFlags, TriggerSnapshot};
pub use condition::{
    BusCondition, BusEventMatch, CompareOp, Condition, DataMatch, FrameCondition, IdMatch,
    SignalCondition, SignalTest, TimeCondition, ValueCondition, MAX_COUNT, MAX_DATA_MATCH_BYTES,
};

use crate::{
    can::{bus_event::CanBusEvent, CanFrame},
    event::Observed,
    measurement::runtime::watch::WatchedValue,
    time::{ClockDomainId, EventTimestamp},
    SourceId,
};
use capture::{build_snapshot, Entry, Pending, Ring};
use node::{Ctx, Node};

/// Hard ceiling for [`EngineLimits::max_depth`]; larger values are clamped so
/// recursion over condition trees stays bounded.
pub const MAX_DEPTH_CEILING: usize = 32;

/// Host-assigned trigger identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TriggerId(pub u32);

/// Trigger configuration or evaluation failure.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TriggerError {
    /// The feature is not supported by the event model.
    Unsupported(&'static str),
    /// A configuration value is invalid.
    InvalidParameter(&'static str),
    /// Condition tree exceeds the depth limit.
    TooDeep,
    /// Condition tree exceeds the node limit.
    TooManyNodes,
    /// The trigger id already exists.
    DuplicateTrigger(TriggerId),
    /// The trigger id is unknown.
    UnknownTrigger(TriggerId),
    /// The engine holds its maximum number of triggers.
    TooManyTriggers,
    /// Too many actions, or action text too long.
    ActionLimit,
    /// Capture buffer request exceeds a per-trigger or engine-wide bound.
    BufferLimit,
    /// A gated action does not carry the authorization requirement of its kind.
    ActionAuthorizationMismatch,
    /// Signal not found in the supplied DBC message.
    UnknownSignal {
        /// Message name.
        message: String,
        /// Requested signal.
        signal: String,
    },
}

/// Re-arm policy applied after a trigger fired.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RearmPolicy {
    /// Fire once, then stay disarmed until [`TriggerEngine::rearm`].
    Once,
    /// Fire on every edge.
    Every,
    /// Fire on an edge only if the last firing is older than the duration.
    Holdoff(Duration),
}

/// Engine-wide bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EngineLimits {
    /// Maximum triggers.
    pub max_triggers: usize,
    /// Maximum condition depth (root is depth 1).
    pub max_depth: usize,
    /// Maximum nodes per condition.
    pub max_nodes: usize,
    /// Maximum actions per trigger.
    pub max_actions: usize,
    /// Maximum bookmark/notify text bytes.
    pub max_text_bytes: usize,
    /// Maximum pre-trigger frames per trigger.
    pub max_pre_frames: usize,
    /// Maximum post-trigger frames per snapshot.
    pub max_post_frames: usize,
    /// Maximum concurrently collecting snapshots per trigger.
    pub max_pending: usize,
    /// Upper bound of frames buffered across all triggers
    /// (`pre * (max_pending + 1) + post * max_pending` per trigger, summed).
    pub max_total_buffered_frames: usize,
    /// Maximum tracked sources for gap detection.
    pub max_sources: usize,
}

impl Default for EngineLimits {
    fn default() -> Self {
        Self {
            max_triggers: 64,
            max_depth: 8,
            max_nodes: 64,
            max_actions: 16,
            max_text_bytes: 256,
            max_pre_frames: 65_536,
            max_post_frames: 65_536,
            max_pending: 8,
            max_total_buffered_frames: 262_144,
            max_sources: 1_024,
        }
    }
}

/// A complete trigger definition.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerConfig {
    /// Identifier.
    pub id: TriggerId,
    /// Condition tree.
    pub condition: Condition,
    /// Re-arm policy.
    pub rearm: RearmPolicy,
    /// Actions emitted on each firing, in order.
    pub actions: Vec<TriggerAction>,
    /// Optional pre/post-trigger capture.
    pub capture: Option<CaptureConfig>,
}

/// Fluent builder for [`TriggerConfig`].
#[derive(Clone, Debug)]
pub struct TriggerBuilder {
    config: TriggerConfig,
}

impl TriggerBuilder {
    /// Starts a trigger that fires every edge with no actions or capture.
    #[must_use]
    pub fn new(id: TriggerId, condition: Condition) -> Self {
        Self {
            config: TriggerConfig {
                id,
                condition,
                rearm: RearmPolicy::Every,
                actions: Vec::new(),
                capture: None,
            },
        }
    }

    /// Sets the re-arm policy.
    #[must_use]
    pub fn rearm(mut self, rearm: RearmPolicy) -> Self {
        self.config.rearm = rearm;
        self
    }

    /// Appends an action.
    #[must_use]
    pub fn action(mut self, action: TriggerAction) -> Self {
        self.config.actions.push(action);
        self
    }

    /// Enables capture.
    #[must_use]
    pub fn capture(mut self, capture: CaptureConfig) -> Self {
        self.config.capture = Some(capture);
        self
    }

    /// Finishes the configuration (validated when added to an engine).
    #[must_use]
    pub fn build(self) -> TriggerConfig {
        self.config
    }
}

/// Whether a firing has an associated snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotDisposition {
    /// No capture configured.
    NotConfigured,
    /// A [`TriggerOutput::Snapshot`] will follow.
    Pending,
    /// Capture configured but `max_pending` snapshots were already collecting;
    /// no snapshot exists for this firing.
    Suppressed,
}

/// One trigger firing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TriggerFiring {
    /// Trigger that fired.
    pub trigger: TriggerId,
    /// 1-based firing count of this trigger.
    pub sequence: u64,
    /// Engine time, or the time of the causing value.
    pub at: Duration,
    /// Causing frame, if any; for a value the message that carried it.
    pub event: Option<crate::event::RawEventId>,
    /// Causing bus event, if any.
    pub bus_event: Option<Observed<CanBusEvent>>,
    /// Actions to dispatch, in configured order.
    pub actions: Vec<TriggerAction>,
    /// Snapshot status.
    pub snapshot: SnapshotDisposition,
}

/// Engine output, in deterministic order.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum TriggerOutput {
    /// A trigger fired.
    Fired(TriggerFiring),
    /// A snapshot completed.
    Snapshot(TriggerSnapshot),
}

/// Per-trigger counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TriggerStats {
    /// Evaluations (frames, bus events and time ticks).
    pub evaluations: u64,
    /// Firings.
    pub fires: u64,
    /// Edges suppressed because a `Once` trigger is disarmed.
    pub suppressed_once: u64,
    /// Edges suppressed by the holdoff.
    pub suppressed_holdoff: u64,
    /// Snapshots completed.
    pub snapshots_completed: u64,
    /// Firings whose snapshot was suppressed by `max_pending`.
    pub snapshots_suppressed: u64,
    /// Signal decode failures seen by signal nodes.
    pub signal_decode_errors: u64,
}

/// Engine-wide counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EngineStats {
    /// Frames fed.
    pub frames: u64,
    /// Bus events fed.
    pub bus_events: u64,
    /// Measured values fed.
    pub values: u64,
    /// Time moved backwards and was clamped.
    pub time_regressions: u64,
    /// Frames from another clock domain or without elapsed time.
    pub foreign_clock_frames: u64,
    /// Sources not tracked for gap detection because of `max_sources`.
    pub untracked_sources: u64,
}

struct Trigger {
    id: TriggerId,
    root: Node,
    rearm: RearmPolicy,
    actions: Vec<TriggerAction>,
    capture: Option<CaptureConfig>,
    ring: Ring,
    pending: Vec<Pending>,
    enabled: bool,
    disarmed: bool,
    prev_level: bool,
    last_fire: Option<Duration>,
    stats: TriggerStats,
}

/// The trigger engine.
pub struct TriggerEngine {
    limits: EngineLimits,
    triggers: Vec<Trigger>,
    now: Duration,
    epoch: Option<Duration>,
    domain: Option<ClockDomainId>,
    /// Domain of the first bus event if it came before the first frame.
    provisional: Option<ClockDomainId>,
    last_seq: HashMap<SourceId, u64>,
    stats: EngineStats,
}

impl std::fmt::Debug for TriggerEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TriggerEngine")
            .field("triggers", &self.triggers.len())
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

impl TriggerEngine {
    /// Creates an engine with the given bounds.
    #[must_use]
    pub fn new(mut limits: EngineLimits) -> Self {
        limits.max_depth = limits.max_depth.min(MAX_DEPTH_CEILING);
        Self {
            limits,
            triggers: Vec::new(),
            now: Duration::ZERO,
            epoch: None,
            domain: None,
            provisional: None,
            last_seq: HashMap::new(),
            stats: EngineStats::default(),
        }
    }

    /// Sets the start epoch used by after-start and periodic conditions. If
    /// never called, the first observed time is the epoch.
    pub fn start(&mut self, now: Duration) {
        self.now = self.now.max(now);
        self.epoch = Some(now);
    }

    /// Validates and adds a trigger; evaluation order is insertion order.
    pub fn add(&mut self, config: TriggerConfig) -> Result<(), TriggerError> {
        let trigger = self.compile(config, None)?;
        self.triggers.push(trigger);
        Ok(())
    }

    /// Removes a trigger and frees its slot and capture budget. Snapshots it
    /// was still collecting complete as incomplete and are returned, as for
    /// [`Self::set_enabled`]. The evaluation order of the remaining triggers
    /// is unchanged.
    pub fn remove(&mut self, id: TriggerId) -> Result<Vec<TriggerOutput>, TriggerError> {
        let index = self.position(id)?;
        let mut removed = self.triggers.remove(index);
        Ok(finish_pending(&mut removed))
    }

    /// Atomically replaces trigger `old` by `config` at the same position in
    /// the evaluation order. The new trigger is validated as if `old` were
    /// already gone, so a full engine can still replace a trigger, and
    /// `config.id` may equal `old`. On error the engine is unchanged and
    /// `old` keeps running. On success the new trigger starts with fresh
    /// state and counters (enabled, armed, empty history) and the snapshots
    /// `old` was collecting complete as incomplete and are returned.
    pub fn replace(
        &mut self,
        old: TriggerId,
        config: TriggerConfig,
    ) -> Result<Vec<TriggerOutput>, TriggerError> {
        let index = self.position(old)?;
        let trigger = self.compile(config, Some(index))?;
        let mut previous = std::mem::replace(&mut self.triggers[index], trigger);
        Ok(finish_pending(&mut previous))
    }

    /// Validates `config` against the limits and the triggers in the engine,
    /// leaving out the one at `exclude`, and builds its runtime state.
    fn compile(
        &self,
        config: TriggerConfig,
        exclude: Option<usize>,
    ) -> Result<Trigger, TriggerError> {
        let lim = self.limits;
        let others = || {
            self.triggers
                .iter()
                .enumerate()
                .filter(move |(index, _)| Some(*index) != exclude)
                .map(|(_, t)| t)
        };
        if others().count() >= lim.max_triggers {
            return Err(TriggerError::TooManyTriggers);
        }
        if others().any(|t| t.id == config.id) {
            return Err(TriggerError::DuplicateTrigger(config.id));
        }
        config.condition.validate(lim.max_depth, lim.max_nodes)?;
        if config.actions.iter().any(|a| !a.requirement_consistent()) {
            return Err(TriggerError::ActionAuthorizationMismatch);
        }
        if config.actions.len() > lim.max_actions
            || config
                .actions
                .iter()
                .any(|a| a.text_len() > lim.max_text_bytes)
        {
            return Err(TriggerError::ActionLimit);
        }
        if let RearmPolicy::Holdoff(d) = config.rearm {
            if d.is_zero() {
                return Err(TriggerError::InvalidParameter("zero holdoff"));
            }
        }
        let mut buffered = 0usize;
        if let Some(c) = &config.capture {
            if c.pre_frames > lim.max_pre_frames
                || c.post_frames > lim.max_post_frames
                || c.max_pending == 0
                || c.max_pending > lim.max_pending
                || c.pre_bytes == Some(0)
            {
                return Err(TriggerError::BufferLimit);
            }
            buffered = buffer_bound(*c);
        }
        let used: usize = others().map(|t| t.capture.map_or(0, buffer_bound)).sum();
        if used.saturating_add(buffered) > lim.max_total_buffered_frames {
            return Err(TriggerError::BufferLimit);
        }
        let root = Node::compile(&config.condition);
        let ring = config.capture.map_or_else(
            || Ring::new(0, None),
            |c| Ring::new(c.pre_frames, c.pre_bytes),
        );
        Ok(Trigger {
            id: config.id,
            root,
            rearm: config.rearm,
            actions: config.actions,
            capture: config.capture,
            ring,
            pending: Vec::new(),
            enabled: true,
            disarmed: false,
            prev_level: false,
            last_fire: None,
            stats: TriggerStats::default(),
        })
    }

    /// Number of triggers in the engine (each holds one slot).
    #[must_use]
    pub fn len(&self) -> usize {
        self.triggers.len()
    }

    /// Whether the engine holds no trigger.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.triggers.is_empty()
    }

    /// Worst-case buffered frames reserved by the triggers' capture
    /// configurations, the quantity bounded by
    /// [`EngineLimits::max_total_buffered_frames`].
    #[must_use]
    pub fn reserved_buffer_frames(&self) -> usize {
        self.triggers
            .iter()
            .map(|t| t.capture.map_or(0, buffer_bound))
            .sum()
    }

    /// Enables or disables a trigger. Disabled triggers neither evaluate nor
    /// record history. Disabling completes pending snapshots as incomplete
    /// (returned) and discards the history ring; after re-enabling, snapshots
    /// report `pre_history_short` until the ring refills, which marks the
    /// discontinuity.
    pub fn set_enabled(
        &mut self,
        id: TriggerId,
        enabled: bool,
    ) -> Result<Vec<TriggerOutput>, TriggerError> {
        let t = self.find(id)?;
        let mut out = Vec::new();
        if t.enabled && !enabled {
            for p in t.pending.drain(..) {
                t.stats.snapshots_completed += 1;
                out.push(TriggerOutput::Snapshot(p.finish()));
            }
            t.ring.clear();
        }
        t.enabled = enabled;
        Ok(out)
    }

    /// Re-arms a `Once` trigger that already fired.
    pub fn rearm(&mut self, id: TriggerId) -> Result<(), TriggerError> {
        self.find(id)?.disarmed = false;
        Ok(())
    }

    /// Returns per-trigger counters.
    #[must_use]
    pub fn trigger_stats(&self, id: TriggerId) -> Option<TriggerStats> {
        self.triggers.iter().find(|t| t.id == id).map(|t| t.stats)
    }

    /// Returns engine-wide counters.
    #[must_use]
    pub const fn stats(&self) -> EngineStats {
        self.stats
    }

    fn position(&self, id: TriggerId) -> Result<usize, TriggerError> {
        self.triggers
            .iter()
            .position(|t| t.id == id)
            .ok_or(TriggerError::UnknownTrigger(id))
    }

    fn find(&mut self, id: TriggerId) -> Result<&mut Trigger, TriggerError> {
        self.triggers
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or(TriggerError::UnknownTrigger(id))
    }

    fn advance(&mut self, t: Duration) {
        if t < self.now {
            self.stats.time_regressions += 1;
        } else {
            self.now = t;
        }
        self.epoch.get_or_insert(self.now);
    }

    /// Feeds one observed frame.
    pub fn on_frame(&mut self, observed: &Observed<CanFrame>) -> Vec<TriggerOutput> {
        self.stats.frames += 1;
        let ts = observed.timestamp;
        let Some(ns) = ts.elapsed_ns() else {
            self.stats.foreign_clock_frames += 1;
            return Vec::new();
        };
        if self.domain.is_none() {
            self.lock_clock(ts.domain, Duration::from_nanos(ns));
        }
        if self.domain != Some(ts.domain) {
            // Foreign clock domain: not evaluated, no effect on time or epoch.
            self.stats.foreign_clock_frames += 1;
            return Vec::new();
        }
        self.advance(Duration::from_nanos(ns));
        let missing = self.missing_before(observed);
        let entry = Entry {
            observed: *observed,
            missing_before: missing,
        };
        self.run(Some(entry), None, None)
    }

    /// Feeds one observed bus event. `now` is the current engine time by the
    /// host's estimate, used if the event has another clock than the frames.
    ///
    /// Bus events reach the host beside the frames, so one may be older than
    /// the last frame; it is then evaluated at the current engine time.
    pub fn on_bus_event(
        &mut self,
        observed: &Observed<CanBusEvent>,
        now: Duration,
    ) -> Vec<TriggerOutput> {
        self.stats.bus_events += 1;
        let at = self.own_time(observed.timestamp).unwrap_or(now);
        self.advance(self.now.max(at));
        self.run(None, Some(observed), None)
    }

    /// Feeds one value of a measured signal. `now` is the current engine time
    /// by the host's estimate.
    ///
    /// Values are decoded beside the frames and reach the host after them, so
    /// a condition that joins both sees the frame first. The firing names the
    /// message and the time of the value; everything else counts from the
    /// time at which it arrived.
    pub fn on_value(&mut self, value: &WatchedValue, now: Duration) -> Vec<TriggerOutput> {
        self.stats.values += 1;
        let at = self.own_time(value.timestamp).map_or(now, |at| at.min(now));
        self.advance(self.now.max(at));
        self.run(None, None, Some((value, at)))
    }

    /// The time in engine time, if it is of the clock of the engine.
    fn own_time(&mut self, time: EventTimestamp) -> Option<Duration> {
        if self.domain.is_none() && self.epoch.is_none() {
            self.provisional = Some(time.domain);
        }
        let own_clock = self.domain.or(self.provisional) == Some(time.domain);
        time.elapsed_ns()
            .filter(|_| own_clock)
            .map(Duration::from_nanos)
    }

    /// Current engine time.
    #[must_use]
    pub const fn now(&self) -> Duration {
        self.now
    }

    /// Adopts the clock of the first frame. If bus events came earlier on
    /// another clock, remembered times keep their distance to now.
    fn lock_clock(&mut self, domain: ClockDomainId, first: Duration) {
        self.domain = Some(domain);
        if self.provisional.take().is_none_or(|p| p == domain) {
            return;
        }
        let old = self.now;
        let shift = |t: Duration| match t.checked_sub(old) {
            Some(ahead) => first.saturating_add(ahead),
            None => first.saturating_sub(old.saturating_sub(t)),
        };
        for t in &mut self.triggers {
            t.root.rebase(&shift);
            t.last_fire = t.last_fire.map(shift);
            for p in &mut t.pending {
                p.deadline = p.deadline.map(shift);
            }
        }
        self.epoch = self.epoch.map(shift);
        self.now = first;
    }

    /// Advances time without a frame (periodic/time conditions, snapshot
    /// timeouts).
    pub fn on_time(&mut self, now: Duration) -> Vec<TriggerOutput> {
        self.advance(now);
        self.run(None, None, None)
    }

    /// Completes all pending snapshots as incomplete (for example at
    /// shutdown or stop of capture).
    pub fn flush(&mut self) -> Vec<TriggerOutput> {
        let mut out = Vec::new();
        for t in &mut self.triggers {
            for p in t.pending.drain(..) {
                t.stats.snapshots_completed += 1;
                out.push(TriggerOutput::Snapshot(p.finish()));
            }
        }
        out
    }

    fn missing_before(&mut self, observed: &Observed<CanFrame>) -> u64 {
        let source = observed.id.source;
        let seq = observed.id.sequence;
        if let Some(last) = self.last_seq.get_mut(&source) {
            let missing = if seq > *last { seq - *last - 1 } else { 0 };
            *last = seq;
            missing
        } else if self.last_seq.len() < self.limits.max_sources {
            self.last_seq.insert(source, seq);
            0
        } else {
            self.stats.untracked_sources += 1;
            0
        }
    }

    fn run(
        &mut self,
        entry: Option<Entry>,
        bus: Option<&Observed<CanBusEvent>>,
        value: Option<(&WatchedValue, Duration)>,
    ) -> Vec<TriggerOutput> {
        let now = self.now;
        let epoch = self.epoch.unwrap_or(now);
        let mut out = Vec::new();
        let mut cache = Vec::new();
        for t in &mut self.triggers {
            if !t.enabled {
                continue;
            }
            // Post-trigger collection precedes evaluation: the current frame
            // follows earlier firings.
            let mut i = 0;
            while i < t.pending.len() {
                let p = &mut t.pending[i];
                if let Some(e) = &entry {
                    if !p.is_full() {
                        p.add(*e);
                    }
                }
                if p.is_full() || p.deadline.is_some_and(|d| now >= d) {
                    let p = t.pending.remove(i);
                    t.stats.snapshots_completed += 1;
                    out.push(TriggerOutput::Snapshot(p.finish()));
                } else {
                    i += 1;
                }
            }

            let mut ctx = Ctx {
                now,
                epoch,
                frame: entry.as_ref().map(|e| &e.observed),
                bus,
                value: value.map(|(value, _)| value),
                signal_decode_errors: 0,
                cache: &mut cache,
            };
            let o = t.root.eval(&mut ctx);
            t.stats.evaluations += 1;
            t.stats.signal_decode_errors += ctx.signal_decode_errors;
            let edge = o.pulse || (o.level && !t.prev_level);
            t.prev_level = o.level;
            if edge {
                fire(t, now, entry.as_ref(), bus, value, &mut out);
            }
            if let Some(e) = entry {
                t.ring.push(e);
            }
        }
        out
    }
}

/// Completes the snapshots a retired trigger was collecting as incomplete.
fn finish_pending(t: &mut Trigger) -> Vec<TriggerOutput> {
    t.pending
        .drain(..)
        .map(|p| {
            t.stats.snapshots_completed += 1;
            TriggerOutput::Snapshot(p.finish())
        })
        .collect()
}

/// Worst-case buffered frames: the ring, plus every pending snapshot holding
/// a copy of the pre-trigger frames and its post-trigger frames.
fn buffer_bound(c: CaptureConfig) -> usize {
    c.pre_frames
        .saturating_mul(c.max_pending.saturating_add(1))
        .saturating_add(c.post_frames.saturating_mul(c.max_pending))
}

fn fire(
    t: &mut Trigger,
    now: Duration,
    entry: Option<&Entry>,
    bus: Option<&Observed<CanBusEvent>>,
    value: Option<(&WatchedValue, Duration)>,
    out: &mut Vec<TriggerOutput>,
) {
    if t.disarmed {
        t.stats.suppressed_once += 1;
        return;
    }
    if let (RearmPolicy::Holdoff(d), Some(last)) = (t.rearm, t.last_fire) {
        if now.saturating_sub(last) < d {
            t.stats.suppressed_holdoff += 1;
            return;
        }
    }
    t.stats.fires += 1;
    t.last_fire = Some(now);
    if t.rearm == RearmPolicy::Once {
        t.disarmed = true;
    }
    let sequence = t.stats.fires;
    let mut disposition = SnapshotDisposition::NotConfigured;
    let mut immediate = None;
    if let Some(cfg) = t.capture {
        if t.pending.len() >= cfg.max_pending {
            disposition = SnapshotDisposition::Suppressed;
            t.stats.snapshots_suppressed += 1;
        } else {
            disposition = SnapshotDisposition::Pending;
            let snapshot = build_snapshot(
                &t.ring,
                &cfg,
                t.id,
                sequence,
                now,
                entry.copied(),
                bus.copied(),
            );
            let pending = Pending {
                snapshot,
                deadline: cfg.post_timeout.map(|d| now.saturating_add(d)),
            };
            if pending.is_full() {
                immediate = Some(pending);
            } else {
                t.pending.push(pending);
            }
        }
    }
    out.push(TriggerOutput::Fired(TriggerFiring {
        trigger: t.id,
        sequence,
        at: value.map_or(now, |(_, at)| at),
        event: match value {
            Some((value, _)) => value.event_id,
            None => entry.map(|e| e.observed.id),
        },
        bus_event: bus.copied(),
        actions: t.actions.clone(),
        snapshot: disposition,
    }));
    if let Some(p) = immediate {
        t.stats.snapshots_completed += 1;
        out.push(TriggerOutput::Snapshot(p.finish()));
    }
}
