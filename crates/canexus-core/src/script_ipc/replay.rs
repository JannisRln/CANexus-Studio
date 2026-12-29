//! Time of a replay for the timers of scripts (REQ-SCR-014).
//!
//! A replay runs at any speed, so timers follow the timeline of the recording.
//! Messages bring their own time. The position here covers the rest: scripts
//! without messages and channels on which nothing is sent.

use super::{transmit::lock_service, Binding, ScriptStatus};
use crate::event::ChannelId;
use crate::session::provider::StartedProvider;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Clone, Debug, Default)]
struct Position {
    /// Counts the starts, so that a jump can be told from a gap.
    pass: u64,
    /// First frame since the start, and the last one that was submitted.
    span: Option<(u64, u64)>,
    /// A frame was announced but perhaps not submitted. Scripts may already
    /// have read it, although the position is still before it.
    submitting: bool,
    /// Timeline minus timestamp of the frames of each channel.
    offsets: HashMap<ChannelId, i64>,
}

/// Position of the replay; none in a measurement.
#[derive(Debug, Default)]
pub(super) struct Replay(Mutex<Option<Position>>);

impl Replay {
    fn lock(&self) -> MutexGuard<'_, Option<Position>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ScriptStatus {
    /// The timers of scripts follow a replay, which starts here or continues
    /// at another position.
    pub fn restart_replay(&self) {
        let mut replay = self.replay.lock();
        let position = replay.get_or_insert_default();
        position.pass += 1;
        position.span = None;
        position.submitting = false;
    }

    /// Announces a frame before it is submitted. `timestamp_ns` is the time
    /// that scripts read from it.
    pub fn announce_replay_frame(
        &self,
        channel: ChannelId,
        timeline_ns: u64,
        timestamp_ns: Option<u64>,
    ) {
        let mut replay = self.replay.lock();
        let Some(position) = replay.as_mut() else {
            return;
        };
        position.span.get_or_insert((timeline_ns, timeline_ns));
        position.submitting = true;
        if let Some(timestamp) = timestamp_ns {
            let offset = i128::from(timeline_ns) - i128::from(timestamp);
            if let Ok(offset) = i64::try_from(offset) {
                position.offsets.insert(channel, offset);
            }
        }
    }

    /// Timeline minus timestamp on this channel, `None` before its first
    /// frame. Without a channel, all channels must have the same clock.
    pub(super) fn replay_offset(
        &self,
        channel: Option<ChannelId>,
    ) -> Result<Option<i64>, &'static str> {
        let replay = self.replay.lock();
        let Some(position) = replay.as_ref() else {
            return Ok(None);
        };
        if let Some(channel) = channel {
            return Ok(position.offsets.get(&channel).copied());
        }
        let mut offsets = position.offsets.values().copied();
        let first = offsets.next();
        if offsets.any(|offset| Some(offset) != first) {
            return Err("ambiguous_time");
        }
        Ok(first)
    }

    /// Every frame up to `timeline_ns` was submitted.
    pub fn set_replay_position(&self, timeline_ns: u64) {
        if let Some(position) = self.replay.lock().as_mut() {
            position.submitting = false;
            if let Some((_, last)) = &mut position.span {
                *last = timeline_ns.max(*last);
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClockParams {}

impl Binding {
    /// Position of the replay and which channels still have frames before it;
    /// `null` without a replay.
    pub(super) fn replay_clock(&self, _params: &ClockParams) -> Result<Value, &'static str> {
        // Timers also run without a measurement and without a host status.
        let Some((session, status)) = self.session.zip(self.status.as_ref()) else {
            return Ok(Value::Null);
        };
        // Read before the queues: what is empty afterwards has reached it.
        let Some(position) = status.replay.lock().clone() else {
            return Ok(Value::Null);
        };
        let service = self.service.upgrade().ok_or("stale_handle")?;
        let staged = match lock_service(&service)?.capture(session) {
            Some(StartedProvider::Can(capture)) => capture
                .status()
                .sources
                .iter()
                .any(|source| source.staged_events != 0),
            _ => return Err("stale_handle"),
        };
        let events = self.events.lock().map_err(|_| "unavailable")?;
        let mut channels = serde_json::Map::new();
        for state in events.iter() {
            let pending = state.subscription.status().ok_or("stale_handle")?;
            let behind = staged || pending.pending_events != 0 || state.retained_count() != 0;
            let offset = position.offsets.get(&state.channel.channel);
            channels.insert(
                state.channel.name.clone(),
                json!({"offset_ns": offset, "behind": behind}),
            );
        }
        Ok(json!({
            "pass": position.pass,
            "start_ns": position.span.map(|(start, _)| start),
            "time_ns": position.span.map(|(_, last)| last),
            "submitting": position.submitting,
            "channels": channels,
        }))
    }
}
