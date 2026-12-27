//! Bounded pre-trigger history and pre/post-trigger snapshots (REQ-TX-013).

use std::{collections::VecDeque, time::Duration};

use super::TriggerId;
use crate::{
    can::{bus_event::CanBusEvent, CanFrame},
    event::Observed,
};

/// Pre/post-trigger capture configuration of one trigger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureConfig {
    /// Requested number of frames before the trigger frame.
    pub pre_frames: usize,
    /// Optional bound on retained payload bytes (frame data only).
    pub pre_bytes: Option<usize>,
    /// Requested number of frames after the trigger frame.
    pub post_frames: usize,
    /// Optional time after which an incomplete snapshot is completed.
    pub post_timeout: Option<Duration>,
    /// Maximum snapshots collecting post-trigger frames at once.
    pub max_pending: usize,
}

impl CaptureConfig {
    /// Creates a configuration with one pending snapshot, no byte bound and no
    /// post-trigger timeout.
    #[must_use]
    pub const fn new(pre_frames: usize, post_frames: usize) -> Self {
        Self {
            pre_frames,
            pre_bytes: None,
            post_frames,
            post_timeout: None,
            max_pending: 1,
        }
    }

    /// Sets the retained payload byte bound.
    #[must_use]
    pub const fn with_pre_bytes(mut self, bytes: usize) -> Self {
        self.pre_bytes = Some(bytes);
        self
    }

    /// Sets the post-trigger completion timeout.
    #[must_use]
    pub const fn with_post_timeout(mut self, timeout: Duration) -> Self {
        self.post_timeout = Some(timeout);
        self
    }

    /// Sets the number of snapshots that may collect concurrently.
    #[must_use]
    pub const fn with_max_pending(mut self, max_pending: usize) -> Self {
        self.max_pending = max_pending;
        self
    }
}

/// Explicit truncation and loss indicators of a snapshot.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SnapshotFlags {
    /// Fewer pre-trigger frames than requested because fewer had been
    /// observed since the engine started.
    pub pre_history_short: bool,
    /// Fewer pre-trigger frames than requested although enough were observed:
    /// the payload byte bound evicted them.
    pub pre_byte_limited: bool,
    /// Events missing from the fed stream inside the pre-trigger window,
    /// inferred from per-source sequence gaps (heuristic; see module docs).
    pub pre_missing_events: u64,
    /// The snapshot was completed before all post-trigger frames arrived
    /// (timeout or flush).
    pub post_incomplete: bool,
    /// Events missing from the fed stream inside the post-trigger window.
    pub post_missing_events: u64,
}

impl SnapshotFlags {
    /// Reports whether any truncation or inferred loss is present.
    #[must_use]
    pub const fn is_degraded(&self) -> bool {
        self.pre_history_short
            || self.pre_byte_limited
            || self.pre_missing_events > 0
            || self.post_incomplete
            || self.post_missing_events > 0
    }
}

/// Frames around one firing.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerSnapshot {
    /// Trigger that fired.
    pub trigger: TriggerId,
    /// Per-trigger firing sequence (1-based) this snapshot belongs to.
    pub firing_sequence: u64,
    /// Engine time of the firing.
    pub fired_at: Duration,
    /// Frame that caused the firing; `None` if a bus event or time did.
    pub trigger_frame: Option<Observed<CanFrame>>,
    /// Bus event that caused the firing.
    pub trigger_bus_event: Option<Observed<CanBusEvent>>,
    /// Up to `pre_frames` frames observed before the trigger, oldest first.
    pub pre: Vec<Observed<CanFrame>>,
    /// Up to `post_frames` frames observed after the trigger, oldest first.
    pub post: Vec<Observed<CanFrame>>,
    /// Requested pre-trigger frame count.
    pub pre_requested: usize,
    /// Requested post-trigger frame count.
    pub post_requested: usize,
    /// Truncation and loss indicators.
    pub flags: SnapshotFlags,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub(crate) observed: Observed<CanFrame>,
    /// Events missing from the stream immediately before this one.
    pub(crate) missing_before: u64,
}

/// Bounded history ring.
#[derive(Debug)]
pub(crate) struct Ring {
    cap_frames: usize,
    cap_bytes: Option<usize>,
    entries: VecDeque<Entry>,
    bytes: usize,
    observed_total: u64,
    byte_evictions: u64,
}

impl Ring {
    pub(crate) fn new(cap_frames: usize, cap_bytes: Option<usize>) -> Self {
        Self {
            cap_frames,
            cap_bytes,
            entries: VecDeque::new(),
            bytes: 0,
            observed_total: 0,
            byte_evictions: 0,
        }
    }

    /// Drops all history and restarts the observed count.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.bytes = 0;
        self.observed_total = 0;
    }

    pub(crate) fn push(&mut self, entry: Entry) {
        self.observed_total = self.observed_total.saturating_add(1);
        if self.cap_frames == 0 {
            return;
        }
        let len = usize::from(entry.observed.value.data_len());
        self.entries.push_back(entry);
        self.bytes += len;
        while self.entries.len() > self.cap_frames {
            self.pop_front();
        }
        if let Some(cap) = self.cap_bytes {
            while self.bytes > cap {
                if !self.pop_front() {
                    break;
                }
                self.byte_evictions = self.byte_evictions.saturating_add(1);
            }
        }
    }

    fn pop_front(&mut self) -> bool {
        match self.entries.pop_front() {
            Some(old) => {
                self.bytes -= usize::from(old.observed.value.data_len());
                true
            }
            None => false,
        }
    }

    /// Returns the retained entries, oldest first, with the history flags.
    pub(crate) fn history(&self) -> (Vec<Entry>, bool, bool) {
        let pre: Vec<Entry> = self.entries.iter().copied().collect();
        let short = pre.len() < self.cap_frames;
        let unseen = self.observed_total < self.cap_frames as u64;
        (pre, short && unseen, short && self.byte_evictions > 0)
    }
}

/// A snapshot still collecting post-trigger frames.
#[derive(Debug)]
pub(crate) struct Pending {
    pub(crate) snapshot: TriggerSnapshot,
    pub(crate) deadline: Option<Duration>,
}

impl Pending {
    pub(crate) fn is_full(&self) -> bool {
        self.snapshot.post.len() >= self.snapshot.post_requested
    }

    pub(crate) fn add(&mut self, entry: Entry) {
        self.snapshot.flags.post_missing_events = self
            .snapshot
            .flags
            .post_missing_events
            .saturating_add(entry.missing_before);
        self.snapshot.post.push(entry.observed);
    }

    pub(crate) fn finish(mut self) -> TriggerSnapshot {
        if !self.is_full() {
            self.snapshot.flags.post_incomplete = true;
        }
        self.snapshot
    }
}

/// Builds the pre-trigger part of a snapshot.
pub(crate) fn build_snapshot(
    ring: &Ring,
    config: &CaptureConfig,
    trigger: TriggerId,
    firing_sequence: u64,
    fired_at: Duration,
    trigger_entry: Option<Entry>,
    trigger_bus_event: Option<Observed<CanBusEvent>>,
) -> TriggerSnapshot {
    let (entries, short, byte_limited) = ring.history();
    let mut missing = entries
        .iter()
        .skip(1)
        .fold(0u64, |acc, e| acc.saturating_add(e.missing_before));
    if let Some(entry) = &trigger_entry {
        missing = missing.saturating_add(entry.missing_before);
    }
    TriggerSnapshot {
        trigger,
        firing_sequence,
        fired_at,
        trigger_frame: trigger_entry.map(|e| e.observed),
        trigger_bus_event,
        pre: entries.into_iter().map(|e| e.observed).collect(),
        post: Vec::new(),
        pre_requested: config.pre_frames,
        post_requested: config.post_frames,
        flags: SnapshotFlags {
            pre_history_short: short,
            pre_byte_limited: byte_limited,
            pre_missing_events: missing,
            post_incomplete: false,
            post_missing_events: 0,
        },
    }
}
