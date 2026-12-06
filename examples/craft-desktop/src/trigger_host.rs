//! Toolkit-independent host of the headless trigger engine (DEV-041).
//!
//! The host wraps the sans-IO [`TriggerEngine`] for the capture worker. The
//! worker feeds it the unfiltered observed stream, applies bounded UI
//! commands and publishes an immutable [`TriggerStatus`] snapshot; the UI
//! thread never touches the engine.
//!
//! # Action dispatch
//!
//! This increment dispatches [`TriggerAction::Bookmark`] (a marker list) and
//! [`TriggerAction::Notify`] (a bounded log) only. Every other action, such
//! as starting or stopping transmission or logging and invoking scripts, is
//! counted in [`TriggerStatus::undispatched_actions`] and otherwise ignored:
//! triggers never transmit from the desktop.
//!
//! # Core limitation
//!
//! The engine has no remove operation. A removed or edited trigger is
//! disabled and hidden (its engine slot stays used until the capture session
//! ends), and an edit allocates a new engine identifier.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use canexus_core::{
    can::CanFrame,
    event::Observed,
    trigger::{
        EngineLimits, EngineStats, RearmPolicy, TriggerAction, TriggerConfig, TriggerEngine,
        TriggerFiring, TriggerId, TriggerOutput, TriggerSnapshot, TriggerStats,
    },
};

/// Retained bookmarks; the oldest are dropped first.
pub const MAX_BOOKMARKS: usize = 256;
/// Retained notifications; the oldest are dropped first.
pub const MAX_NOTIFICATIONS: usize = 64;
/// Retained completed snapshots; the oldest are dropped first.
pub const MAX_SNAPSHOTS: usize = 16;
/// Trigger definitions the panel keeps live at once.
pub const MAX_DEFINITIONS: usize = 32;
/// Engine slots tracked by the host, including removed triggers.
const MAX_ROWS: usize = 128;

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
    /// Adds `config`, and only if the engine accepted it disables and hides
    /// `old`. A rejected replacement leaves `old` running.
    Replace {
        /// Slot to retire once the new trigger is accepted.
        old: TriggerId,
        /// New definition.
        config: TriggerConfig,
        /// Initial enabled state of the new trigger.
        enabled: bool,
    },
    /// Disables and hides a trigger (the engine cannot remove it).
    Remove(TriggerId),
    /// Enables or disables a trigger.
    SetEnabled(TriggerId, bool),
    /// Re-arms a `Once` trigger that already fired.
    Rearm(TriggerId),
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
    /// Capture sequence of the causing frame; `None` for time-driven firings.
    pub sequence: Option<u64>,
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
    /// Actions that are not available in this increment and were not run.
    pub undispatched_actions: u64,
    /// Backlog batches never evaluated because evaluation fell behind.
    pub batches_shed: u64,
    /// Frames in those batches.
    pub frames_shed: u64,
    /// Host-level problem to show to the user.
    pub notice: Option<String>,
}

struct RowInfo {
    enabled: bool,
    once: bool,
    disarmed: bool,
    removed: bool,
    last_fire: Option<Duration>,
    error: Option<String>,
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
    notice: Option<String>,
    dirty: bool,
    /// Domain time of the newest frame and the worker wall time it was fed.
    last_frame: Option<(Duration, Duration)>,
    batches_shed: u64,
    frames_shed: u64,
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
            notice: None,
            dirty: true,
            last_frame: None,
            batches_shed: 0,
            frames_shed: 0,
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

    /// Records a host-level problem for the UI.
    pub fn note(&mut self, text: impl Into<String>) {
        self.notice = Some(text.into());
        self.dirty = true;
    }

    /// Applies one UI command.
    pub fn apply(&mut self, command: TriggerCommand) {
        self.dirty = true;
        match command {
            TriggerCommand::Add { config, enabled } => self.add(config, enabled),
            TriggerCommand::Replace {
                old,
                config,
                enabled,
            } => {
                let new = config.id;
                self.add(config, enabled);
                if self.rows.get(&new.0).is_some_and(|row| row.error.is_none()) {
                    self.apply(TriggerCommand::Remove(old));
                }
            }
            TriggerCommand::Remove(id) => {
                let Some(row) = self.rows.get_mut(&id.0) else {
                    return;
                };
                if row.error.is_some() {
                    self.rows.remove(&id.0);
                    return;
                }
                row.removed = true;
                row.enabled = false;
                self.set_enabled_in_engine(id, false);
            }
            TriggerCommand::SetEnabled(id, enabled) => {
                let Some(row) = self.rows.get_mut(&id.0) else {
                    return;
                };
                if row.error.is_some() || row.removed {
                    return;
                }
                row.enabled = enabled;
                self.set_enabled_in_engine(id, enabled);
            }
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
        if self.rows.contains_key(&id.0) {
            self.notice = Some(format!("Trigger {} already exists", id.0));
            return;
        }
        if self.rows.len() >= MAX_ROWS {
            self.notice = Some("Too many triggers in this capture session; restart capture".into());
            return;
        }
        let once = config.rearm == RearmPolicy::Once;
        let error = self.engine.add(config).err().map(|error| {
            use canexus_core::trigger::TriggerError::TooManyTriggers;
            if error == TooManyTriggers {
                "The engine has no free trigger slot (it cannot remove triggers); restart capture"
                    .to_owned()
            } else {
                format!("Rejected by the engine: {error:?}")
            }
        });
        let accepted = error.is_none();
        self.rows.insert(
            id.0,
            RowInfo {
                enabled: enabled && accepted,
                once,
                disarmed: false,
                removed: false,
                last_fire: None,
                error,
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
                self.last_frame = Some((Duration::from_nanos(ns), wall));
            }
            for output in self.engine.on_frame(frame) {
                self.handle(output);
            }
        }
    }

    /// Drives time conditions between frames: engine time is the newest
    /// frame's domain time plus the wall time elapsed since it was fed (the
    /// adapter's synthetic clock is never mixed with raw wall time). Time
    /// triggers therefore wait for the first frame of the session.
    pub fn tick(&mut self, wall: Duration) {
        let Some((domain, fed)) = self.last_frame else {
            return;
        };
        let now = domain.saturating_add(wall.saturating_sub(fed));
        for output in self.engine.on_time(now) {
            self.dirty = true;
            self.handle(output);
        }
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
                // StartTx/StopTx/StartLogging/StopLogging/InvokeScript are
                // not available in this increment; nothing is executed.
                _ => self.undispatched += 1,
            }
        }
    }

    /// Builds the immutable snapshot for the UI.
    #[must_use]
    pub fn status(&self) -> Arc<TriggerStatus> {
        let rows = self
            .rows
            .iter()
            .filter(|(_, row)| !row.removed)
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
            batches_shed: self.batches_shed,
            frames_shed: self.frames_shed,
            notice: self.notice.clone(),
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
        trigger::{CaptureConfig, Condition, FrameCondition, IdMatch, TriggerBuilder, TxJobRef},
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
    fn tx_logging_and_script_actions_are_never_dispatched() {
        let mut host = TriggerHost::new();
        let config = on_id(1, RearmPolicy::Every)
            .action(TriggerAction::start_tx(TxJobRef(7)))
            .action(TriggerAction::StopTx { job: TxJobRef(7) })
            .build();
        add(&mut host, config, true);
        host.feed(&[frame(0, 0, 1)], Duration::ZERO);
        let status = host.status();
        assert_eq!(status.rows[0].stats.fires, 1);
        assert_eq!(status.undispatched_actions, 2);
        assert!(status.bookmarks.is_empty() && status.notifications.is_empty());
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
        assert!(host.status().rows.is_empty(), "removed triggers are hidden");
        host.apply(TriggerCommand::Remove(TriggerId(99)));
        host.apply(TriggerCommand::SetEnabled(TriggerId(99), true));
        // Re-adding a used identifier is refused instead of overwriting.
        add(&mut host, on_id(2, RearmPolicy::Every).build(), true);
        assert!(host.status().notice.is_some());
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
