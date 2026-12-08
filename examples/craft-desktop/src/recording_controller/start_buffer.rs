//! Bounded shared-batch history and startup hand-off. No I/O takes place
//! here. The capture owner reserves headroom for every possible retained
//! batch, including the writer queue.

use std::{collections::VecDeque, time::Duration};

use canexus_core::session::{CaptureBatch, Generation};

pub(super) const PRE_BATCHES: usize = 512;
pub(super) const MAX_SECONDS: u64 = 60;
const HANDOFF_MARGIN_SECONDS: u64 = 2;

fn copy(delivery: &CaptureBatch) -> CaptureBatch {
    CaptureBatch {
        generation: delivery.generation,
        batch: delivery.batch.clone(),
    }
}

fn first_ns(batch: &CaptureBatch) -> Option<u64> {
    batch
        .batch
        .events()
        .iter()
        .filter_map(|row| row.timestamp.elapsed_ns())
        .min()
}

fn last_ns(batch: &CaptureBatch) -> Option<u64> {
    batch
        .batch
        .events()
        .iter()
        .filter_map(|row| row.timestamp.elapsed_ns())
        .max()
}

#[derive(Default)]
pub(super) struct StartBuffer {
    seconds: u64,
    history: VecDeque<CaptureBatch>,
    first: Option<u64>,
    discarded_through: Option<u64>,
    pub(super) pending: Option<Pending>,
}

pub(super) struct Pending {
    pub(super) generation: Generation,
    pub(super) batches: VecDeque<CaptureBatch>,
    pub(super) lost: u64,
    pub(super) accepting: bool,
    limit: usize,
}

impl StartBuffer {
    pub(super) fn seconds(&self) -> u64 {
        self.seconds
    }

    pub(super) fn configure(&mut self, seconds: u64) {
        let seconds = seconds.min(MAX_SECONDS);
        if self.seconds != seconds {
            self.seconds = seconds;
            self.clear_history();
        }
    }

    pub(super) fn clear_history(&mut self) {
        self.history.clear();
        self.first = None;
        self.discarded_through = None;
    }

    pub(super) fn reset(&mut self) {
        self.clear_history();
        self.pending = None;
    }

    pub(super) fn offer(&mut self, delivery: &CaptureBatch) {
        if let Some(pending) = &mut self.pending {
            if pending.generation != delivery.generation || !pending.accepting {
                return;
            }
            if pending.batches.len() >= pending.limit {
                pending.lost = pending.lost.saturating_add(delivery.batch.len() as u64);
            } else {
                pending.batches.push_back(copy(delivery));
            }
            return;
        }
        if self.seconds == 0 {
            return;
        }
        let Some(last) = last_ns(delivery) else {
            return;
        };
        if let Some(first) = first_ns(delivery) {
            self.first.get_or_insert(first);
        }
        self.history.push_back(copy(delivery));
        let retention =
            Duration::from_secs(self.seconds + HANDOFF_MARGIN_SECONDS).as_nanos() as u64;
        let cutoff = last.saturating_sub(retention);
        while self.history.len() > PRE_BATCHES
            || self
                .history
                .front()
                .and_then(last_ns)
                .is_some_and(|end| end < cutoff)
        {
            if let Some(old) = self.history.pop_front().and_then(|batch| last_ns(&batch)) {
                self.discarded_through = Some(
                    self.discarded_through
                        .map_or(old, |previous| previous.max(old)),
                );
            }
        }
    }

    /// The triggering clock is the same single source clock as the desktop
    /// trigger engine. Keep whole overlapping batches in capture order; at
    /// most one batch may extend before the requested boundary in monotonic
    /// capture. A missing interval is explicit, never filled by inference.
    pub(super) fn begin(
        &mut self,
        generation: Generation,
        trigger_at: Option<Duration>,
        live_queue: usize,
    ) -> (usize, Option<String>) {
        let mut batches = VecDeque::new();
        let mut notice = None;
        let mut limit = live_queue;
        if let Some(at) = trigger_at.filter(|_| self.seconds > 0) {
            limit = limit.saturating_add(PRE_BATCHES);
            let at = u64::try_from(at.as_nanos()).unwrap_or(u64::MAX);
            let requested = Duration::from_secs(self.seconds).as_nanos() as u64;
            let cutoff = at.saturating_sub(requested);
            let short = at < requested
                || self.first.is_none_or(|first| first > cutoff)
                || self.discarded_through.is_some_and(|end| end >= cutoff);
            batches.extend(self.history.drain(..).filter(|batch| {
                batch.generation == generation && last_ns(batch).is_some_and(|last| last >= cutoff)
            }));
            let frames: usize = batches.iter().map(|batch| batch.batch.len()).sum();
            notice = Some(format!(
                "Pre-trigger: requested {} s; {} buffered observations incl. hand-off{}",
                self.seconds,
                frames,
                if short { " (history truncated)" } else { "" },
            ));
        }
        self.clear_history();
        self.pending = Some(Pending {
            generation,
            batches,
            lost: 0,
            accepting: true,
            limit,
        });
        (limit, notice)
    }
}
