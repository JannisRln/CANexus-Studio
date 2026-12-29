//! Opt-in trigger evaluation during offline replay (DEV-041, owner direction
//! DEV-DEC-034).
//!
//! The replay worker owns a [`TriggerHost`] fed with the replayed frames in
//! replay order, only while the user has enabled "Evaluate triggers during
//! replay" (off by default). The panel talks to it through an ordinary
//! [`TriggerLink`], so definitions, status, bookmarks, notifications and
//! snapshots work as in a live capture.
//!
//! Replay is virtual: StartTx/StopTx and StartLogging/StopLogging of a replay
//! firing are never run; they are counted as suppressed and notified. Bookmark
//! and Notify run in the host; InvokeScript is forwarded to the UI thread and
//! starts a project script under the Script Manager's own gates.
//!
//! Measured values are joined with the frames by their time, so a replay gives
//! the same firings at every speed.
//!
//! The engine clock follows the frame timestamps only (no wall-clock ticks),
//! so time conditions advance with replayed frames, independent of the
//! replay speed and not while paused. A position jump backwards (seek, stop,
//! loop) restarts evaluation with the same definitions.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        PoisonError,
    },
    time::{Duration, Instant},
};

use canexus_core::{
    can::{bus_event::CanBusEvent, CanFrame},
    event::Observed,
    recording::reader::RecordedFrame,
};

use crate::{
    capture::{TriggerEnds, TriggerLink},
    replay_bus::ReplayBus,
    signal_store::SignalFeed,
    trigger_actions::SCRIPT_QUEUE_LIMIT,
    trigger_host::{values::MeasuredValues, EffectKind, ScriptRequest, TriggerHost},
};

/// Panel commands applied per worker pass.
const COMMAND_BATCH: usize = 64;
/// Minimum interval between published statuses.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(30);

/// Longest wait for the store to decode the frames of one step.
const VALUE_WAIT: Duration = Duration::from_secs(1);

/// Trigger evaluation owned by the replay worker.
pub(crate) struct ReplayTriggers {
    host: TriggerHost,
    ends: TriggerEnds,
    enabled: std::sync::Arc<AtomicBool>,
    was_enabled: bool,
    last_timeline: Option<u64>,
    restart_pending: bool,
    scratch: Vec<Observed<CanFrame>>,
    bus: ReplayBus,
    bus_events: Vec<Observed<CanBusEvent>>,
    last_publish: Option<Instant>,
    values: MeasuredValues,
    signals: Option<SignalFeed>,
    /// Start of the recording on the axis of the frames.
    first_ns: u64,
    /// The store read frames that are not played for the triggers.
    skipped: bool,
}

impl ReplayTriggers {
    /// A runtime, the panel's link to it and the shared enable switch
    /// (initially off).
    pub(crate) fn new() -> (Self, TriggerLink, std::sync::Arc<AtomicBool>) {
        let (link, ends) = TriggerLink::hosted_elsewhere();
        let enabled = std::sync::Arc::new(AtomicBool::new(false));
        let runtime = Self {
            host: TriggerHost::new(),
            ends,
            enabled: std::sync::Arc::clone(&enabled),
            was_enabled: false,
            last_timeline: None,
            restart_pending: false,
            scratch: Vec::new(),
            bus: ReplayBus::default(),
            bus_events: Vec::new(),
            last_publish: None,
            values: MeasuredValues::default(),
            signals: None,
            first_ns: 0,
            skipped: false,
        };
        (runtime, link, enabled)
    }

    /// Sets the store that decodes the replayed frames, which counts the time
    /// from `first_ns` on.
    pub(crate) fn set_signals(&mut self, feed: Option<&SignalFeed>, first_ns: u64) {
        self.values = MeasuredValues::new(feed.and_then(SignalFeed::watch));
        self.signals = feed.cloned();
        self.first_ns = first_ns;
    }

    /// Call it before the store gets frames, `played` or only for the views.
    pub(crate) fn prepare(&mut self, played: bool) {
        if played && std::mem::take(&mut self.skipped) && self.values.is_used() {
            self.take_values();
            self.values.taken.clear();
        }
        self.skipped |= !played;
    }

    /// Waits for the values of all frames the store got.
    fn take_values(&mut self) {
        if let Some(feed) = &self.signals {
            feed.drain(VALUE_WAIT);
        }
        self.values.take(&mut self.host);
    }

    /// Sets the error frames and controller states the recording contains.
    pub(crate) fn set_bus(&mut self, bus: ReplayBus) {
        self.bus = bus;
    }

    /// Everything the replay will play has been fed.
    pub(crate) fn finish(&mut self) {
        if !self.was_enabled || self.restart_pending {
            return;
        }
        if let Some(last) = self.last_timeline {
            self.bus.finish(last, |event| self.bus_events.push(event));
            self.feed_bus();
        }
    }

    fn feed_bus(&mut self) {
        self.host.feed_bus(&self.bus_events, Duration::ZERO);
        self.bus_events.clear();
    }

    /// Marks an explicit position jump; evaluation restarts before the next
    /// frame.
    pub(crate) fn jumped(&mut self) {
        self.restart_pending = true;
    }

    /// Evaluates replayed frames (in replay order) if evaluation is enabled.
    pub(crate) fn feed(&mut self, frames: &[RecordedFrame]) {
        let enabled = self.enabled.load(Ordering::Acquire);
        if enabled != self.was_enabled {
            self.was_enabled = enabled;
            // Enabling mid-replay starts from a clean clock.
            self.restart_pending = true;
        }
        if !enabled || frames.is_empty() {
            return;
        }
        let backwards = self
            .last_timeline
            .is_some_and(|last| frames[0].timeline_ns < last);
        if self.restart_pending || backwards {
            if !self.restart_pending {
                self.finish();
            }
            self.restart_pending = false;
            self.host.restart_evaluation();
            self.bus.restart();
        }
        if self.values.is_used() {
            self.take_values();
        }
        let values = std::mem::take(&mut self.values.taken);
        let mut values = values.as_slice();
        // The store starts again where the recording does.
        let pass = frames
            .windows(2)
            .rposition(|pair| pair[1].timeline_ns < pair[0].timeline_ns)
            .map_or(0, |last| last + 1);
        self.scratch.clear();
        for (index, frame) in frames.iter().enumerate() {
            if self
                .last_timeline
                .is_some_and(|last| frame.timeline_ns < last)
                && !self.scratch.is_empty()
            {
                // A loop wrap inside one batch: evaluate the part before it,
                // then restart for the part after it.
                self.host.feed(&self.scratch, Duration::ZERO);
                self.scratch.clear();
                self.finish();
                self.host.restart_evaluation();
                self.bus.restart();
            }
            self.last_timeline = Some(frame.timeline_ns);
            self.bus.observe(
                frame.observed.timestamp,
                frame.timeline_ns,
                |_, _| {},
                |event| self.bus_events.push(event),
            );
            if !self.bus_events.is_empty() {
                self.host.feed(&self.scratch, Duration::ZERO);
                self.scratch.clear();
                self.feed_bus();
            }
            if index >= pass {
                let t = frame.timeline_ns.saturating_sub(self.first_ns) as f64 / 1e9;
                let before = values.partition_point(|value| value.t < t);
                if before > 0 {
                    self.host.feed(&self.scratch, Duration::ZERO);
                    self.scratch.clear();
                    self.host.feed_values(&values[..before], Duration::ZERO);
                    values = &values[before..];
                }
            }
            self.scratch.push(frame.observed);
        }
        self.host.feed(&self.scratch, Duration::ZERO);
        self.scratch.clear();
        self.host.feed_values(values, Duration::ZERO);
    }

    /// Applies panel commands, dispatches the effects of firings and
    /// publishes the status (rate-limited unless `force`).
    pub(crate) fn pump(&mut self, force: bool) {
        for _ in 0..COMMAND_BATCH {
            match self.ends.commands.try_recv() {
                Ok(command) => self.host.apply(command),
                Err(_) => break,
            }
        }
        let enabled = self.enabled.load(Ordering::Acquire);
        self.values.follow(&self.host, enabled);
        for effect in self.host.take_effects() {
            match effect.kind {
                EffectKind::StartTx(_) => {
                    self.host
                        .report_replay_suppressed(effect.origin, "Start TX");
                }
                EffectKind::StopTx(_) => {
                    self.host.report_replay_suppressed(effect.origin, "Stop TX");
                }
                EffectKind::StartLogging => {
                    self.host
                        .report_replay_suppressed(effect.origin, "Start logging");
                }
                EffectKind::StopLogging => {
                    self.host
                        .report_replay_suppressed(effect.origin, "Stop logging");
                }
                EffectKind::InvokeScript(script) => {
                    let request = ScriptRequest {
                        origin: effect.origin,
                        script,
                    };
                    let mut queue = self
                        .ends
                        .scripts
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if queue.len() >= SCRIPT_QUEUE_LIMIT {
                        drop(queue);
                        self.host.script_dropped(request);
                    } else {
                        queue.push_back(request);
                        drop(queue);
                        self.host.script_forwarded();
                    }
                }
            }
        }
        let due = self
            .last_publish
            .is_none_or(|last| last.elapsed() >= PUBLISH_INTERVAL);
        if force || (due && self.host.take_dirty()) {
            self.last_publish = Some(Instant::now());
            *self
                .ends
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = self.host.status();
        }
    }
}

impl Drop for ReplayTriggers {
    fn drop(&mut self) {
        self.host.flush();
        *self
            .ends
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self.host.status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigger_host::TriggerCommand;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        trigger::{
            Condition, FrameCondition, IdMatch, RearmPolicy, ScriptId, TriggerAction,
            TriggerBuilder, TriggerId, TxJobRef,
        },
        SourceId,
    };

    fn recorded(sequence: u64, ms: u64, id: u16) -> RecordedFrame {
        RecordedFrame {
            observed: Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    sequence,
                },
                channel: ChannelId::new(0),
                timestamp: EventTimestamp::new(
                    ms,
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
                    &[1],
                )
                .unwrap(),
            },
            original_provenance: None,
            timeline_ns: ms * 1_000_000,
            offset: 0,
        }
    }

    fn once_with_actions() -> TriggerCommand {
        let config = TriggerBuilder::new(
            TriggerId(1),
            Condition::frame(
                FrameCondition::any().with_id(IdMatch::exact(CanId::standard(0x10).unwrap())),
            ),
        )
        .rearm(RearmPolicy::Once)
        .action(TriggerAction::bookmark("hit"))
        .action(TriggerAction::start_tx(TxJobRef(1)))
        .action(TriggerAction::StopLogging {
            target: crate::trigger_host::LOGGING_TARGET,
        })
        .action(TriggerAction::invoke_script(ScriptId(2)))
        .build();
        TriggerCommand::Add {
            config,
            enabled: true,
        }
    }

    #[test]
    fn evaluation_is_off_until_enabled() {
        let (mut runtime, link, enabled) = ReplayTriggers::new();
        link.send(once_with_actions()).unwrap();
        runtime.pump(true);
        runtime.feed(&[recorded(0, 1, 0x10)]);
        runtime.pump(true);
        assert_eq!(link.status().rows[0].stats.fires, 0);
        assert!(link.status().bookmarks.is_empty());
        enabled.store(true, Ordering::Release);
        runtime.feed(&[recorded(1, 2, 0x10)]);
        runtime.pump(true);
        let status = link.status();
        assert_eq!(status.rows[0].stats.fires, 1);
        assert_eq!(status.bookmarks.len(), 1);
    }

    #[test]
    fn replay_firings_never_transmit_or_record_but_forward_scripts() {
        let (mut runtime, link, enabled) = ReplayTriggers::new();
        enabled.store(true, Ordering::Release);
        link.send(once_with_actions()).unwrap();
        runtime.pump(true);
        runtime.feed(&[recorded(0, 1, 0x10)]);
        runtime.pump(true);
        let stats = link.status().actions;
        assert_eq!(stats.replay_suppressed, 2, "Start TX and Stop logging");
        assert_eq!((stats.tx_started, stats.logging_forwarded), (0, 0));
        assert_eq!(stats.scripts_forwarded, 1);
        let scripts = link.take_scripts();
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0].script, ScriptId(2));
        assert!(link.take_logging().is_empty());
    }

    #[test]
    fn a_backward_jump_restarts_evaluation_and_rearms_once_triggers() {
        let (mut runtime, link, enabled) = ReplayTriggers::new();
        enabled.store(true, Ordering::Release);
        link.send(once_with_actions()).unwrap();
        runtime.pump(true);
        runtime.feed(&[recorded(0, 10, 0x10), recorded(1, 20, 0x10)]);
        runtime.pump(true);
        assert_eq!(link.status().bookmarks.len(), 1, "Once fires once");
        // Loop wrap inside one batch, then an explicit seek.
        runtime.feed(&[recorded(2, 30, 1), recorded(3, 5, 0x10)]);
        runtime.pump(true);
        assert_eq!(link.status().bookmarks.len(), 2);
        runtime.jumped();
        runtime.feed(&[recorded(4, 40, 0x10)]);
        runtime.pump(true);
        let status = link.status();
        assert_eq!(status.bookmarks.len(), 3);
        assert_eq!(status.engine.time_regressions, 0);
    }
}
