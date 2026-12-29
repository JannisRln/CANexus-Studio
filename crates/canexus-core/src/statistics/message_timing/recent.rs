//! Statistics of one stream over the last seconds of its own clock.
//!
//! A window is a ring of [`SLOTS`] equal slots. The running slot counts too,
//! so a window of 10 s covers the last 9.5 to 10 s. Memory does not depend on
//! the frame rate.

use std::time::Duration;

use super::{delta_ns, PeriodStatistics};
use crate::{event::RawEventId, time::EventTimestamp};

/// Slots of one window.
const SLOTS: usize = 20;

/// Frames and periods of a stream within one window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RecentTiming {
    /// Frames in the window.
    pub observations: u64,
    /// Periods that ended in the window; `None` without one.
    pub periods: Option<PeriodStatistics>,
}

impl RecentTiming {
    fn merge(&mut self, other: Self) {
        self.observations = self.observations.saturating_add(other.observations);
        match (&mut self.periods, other.periods) {
            (Some(own), Some(other)) => own.merge(other),
            (own @ None, other) => *own = other,
            (Some(_), None) => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    /// Number of the slot since the first frame of the ring.
    number: u64,
    timing: RecentTiming,
}

/// Ring of slots for one stream and window.
#[derive(Clone, Debug)]
pub(super) struct Window {
    slot_ns: f64,
    /// First and newest frame; both restart when the clock cannot go on.
    clock: Option<(EventTimestamp, EventTimestamp)>,
    slots: [Slot; SLOTS],
}

impl Window {
    pub(super) fn new(length: Duration) -> Self {
        Self {
            slot_ns: (length.as_nanos() as f64 / SLOTS as f64).max(1.0),
            clock: None,
            slots: [Slot::default(); SLOTS],
        }
    }

    fn number(&self, first: EventTimestamp, now: EventTimestamp) -> Option<u64> {
        delta_ns(now, first).map(|ns| (ns / self.slot_ns) as u64)
    }

    /// Counts a frame and the period that ended with it.
    pub(super) fn observe(&mut self, at: RawEventId, now: EventTimestamp, period_ns: Option<f64>) {
        let first = match self.clock {
            Some((first, newest)) if delta_ns(now, newest).is_some() => first,
            // Another clock, or one that went back, such as a repeated replay:
            // the older frames are not in the last seconds of this one.
            _ => {
                self.slots = [Slot::default(); SLOTS];
                now
            }
        };
        self.clock = Some((first, now));
        let number = self.number(first, now).unwrap_or(0);
        let slot = &mut self.slots[(number % SLOTS as u64) as usize];
        if slot.number != number {
            *slot = Slot {
                number,
                timing: RecentTiming::default(),
            };
        }
        slot.timing.merge(RecentTiming {
            observations: 1,
            periods: period_ns.map(|ns| PeriodStatistics::first(ns, at)),
        });
    }

    /// The window that ends at `now`, a time of the same clock; empty for a
    /// time that cannot be compared.
    pub(super) fn at(&self, now: EventTimestamp) -> RecentTiming {
        let mut total = RecentTiming::default();
        let Some(newest) = self
            .clock
            .and_then(|(first, last)| delta_ns(now, last).and(self.number(first, now)))
        else {
            return total;
        };
        for slot in &self.slots {
            if slot.timing.observations > 0 && newest - slot.number.min(newest) < SLOTS as u64 {
                total.merge(slot.timing);
            }
        }
        total
    }
}
