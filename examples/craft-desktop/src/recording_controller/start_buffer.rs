//! Bounded shared-batch history and startup hand-off. No I/O takes place
//! here. The capture owner reserves headroom for every possible retained
//! batch, including the writer queue.

use std::{collections::VecDeque, time::Duration};

use canexus_core::{
    recording::bus_events::{BusObservation, QUEUE},
    session::{CaptureBatch, Generation},
};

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
    bus_history: VecDeque<BusObservation>,
    bus_history_lost: u64,
    first: Option<u64>,
    discarded_through: Option<u64>,
    pub(super) pending: Option<Pending>,
}

pub(super) struct Pending {
    pub(super) generation: Generation,
    pub(super) batches: VecDeque<CaptureBatch>,
    pub(super) lost: u64,
    pub(super) bus_events: VecDeque<BusObservation>,
    pub(super) bus_lost: u64,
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
        self.bus_history.clear();
        self.bus_history_lost = 0;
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

    pub(super) fn offer_bus(&mut self, generation: Generation, event: BusObservation) {
        if let Some(pending) = &mut self.pending {
            if pending.generation == generation && pending.accepting {
                if pending.bus_events.len() == QUEUE {
                    pending.bus_lost = pending.bus_lost.saturating_add(1);
                } else {
                    pending.bus_events.push_back(event);
                }
            }
        } else if self.seconds > 0 {
            if self.bus_history.len() == QUEUE {
                self.bus_history.pop_front();
                self.bus_history_lost = self.bus_history_lost.saturating_add(1);
            }
            self.bus_history.push_back(event);
        }
    }

    pub(super) fn note_bus_loss(&mut self, generation: Generation, count: u64) {
        if let Some(pending) = &mut self.pending {
            if pending.generation == generation && pending.accepting {
                pending.bus_lost = pending.bus_lost.saturating_add(count);
            }
        } else if self.seconds > 0 {
            self.bus_history_lost = self.bus_history_lost.saturating_add(count);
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
        let mut bus_events = VecDeque::new();
        let mut bus_lost = 0;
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
            let clock = batches
                .front()
                .and_then(|batch| batch.batch.events().first())
                .map(|event| event.timestamp.domain);
            bus_lost = self.bus_history_lost;
            for event in self.bus_history.drain(..) {
                match event.timestamp.elapsed_ns() {
                    Some(ns) if Some(event.timestamp.domain) == clock => {
                        if ns >= cutoff {
                            bus_events.push_back(event);
                        }
                    }
                    _ => bus_lost = bus_lost.saturating_add(1),
                }
            }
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
            bus_events,
            bus_lost,
            accepting: true,
            limit,
        });
        (limit, notice)
    }
}
