//! Bounded, toolkit-independent latest-value and live-history storage.
//!
//! The byte budget covers retained inline samples and one independent latest
//! value per series. It does not include metadata, decoder queues, allocator
//! bookkeeping, or recording buffers. A fixed per-series reservation gives
//! each admitted series a fair bound even at different acquisition rates.

use std::{collections::VecDeque, mem::size_of};

/// Initial shared live-history sample budget from ADR-008.
pub const DEFAULT_HISTORY_BYTES: usize = 128 * 1024 * 1024;

/// Computes a conservative equal reservation for every admitted series.
///
/// Returns no capacity if the budget cannot accommodate a latest value and
/// one historical sample per series. The caller must enforce `max_series`.
#[must_use]
pub fn fair_capacity<T>(bytes: usize, max_series: usize, requested: usize) -> Option<usize> {
    let slot = size_of::<T>().max(1);
    let series_bytes = bytes.checked_div(max_series)?;
    let capacity = series_bytes.checked_div(slot)?.checked_sub(1)?;
    (capacity > 0).then_some(capacity.min(requested.max(1)))
}

/// Sample facts used by the bounded timeline, independent of presentation.
pub trait HistorySample: Copy {
    /// Time on the caller's explicitly selected timeline.
    fn time(&self) -> f64;
    /// Whether this sample contains a valid reading.
    fn is_valid(&self) -> bool;
}

/// Result of admitting a sample into live history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PushOutcome {
    /// Stored without losing retained history.
    Stored,
    /// Stored; the oldest retained sample was evicted.
    Evicted,
    /// Rejected: invalid time or older than the newest observation.
    OutOfOrder,
}

/// Separate latest-value slot and bounded chronological ring for one series.
///
/// The owner chooses and validates the source identity and timeline before
/// admission. Eviction is a retention event, never a capture/recording drop.
#[derive(Debug)]
pub struct LiveHistory<T> {
    samples: VecDeque<T>,
    capacity: usize,
    latest: Option<T>,
    evicted: u64,
    invalid: u64,
}

impl<T: HistorySample> LiveHistory<T> {
    /// Reserves the bounded history once, avoiding growth above its quota.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
            latest: None,
            evicted: 0,
            invalid: 0,
        }
    }

    /// Rebalance after a control-plane change. Drop oldest history first,
    /// preserving the independent latest slot and all quality counters.
    pub(super) fn resize(&mut self, capacity: usize) -> u64 {
        let capacity = capacity.max(1);
        let removed = self.samples.len().saturating_sub(capacity);
        self.samples.drain(..removed);
        self.evicted = self.evicted.saturating_add(removed as u64);
        if capacity < self.capacity {
            self.samples.shrink_to(capacity);
        } else if capacity > self.capacity {
            self.samples.reserve_exact(capacity - self.samples.len());
        }
        self.capacity = capacity;
        removed as u64
    }

    /// Admits a time-ordered observation.
    pub fn push(&mut self, sample: T) -> PushOutcome {
        let time = sample.time();
        if !time.is_finite() || self.latest.is_some_and(|last| time < last.time()) {
            return PushOutcome::OutOfOrder;
        }
        let outcome = if self.samples.len() == self.capacity {
            self.samples.pop_front();
            self.evicted = self.evicted.saturating_add(1);
            PushOutcome::Evicted
        } else {
            PushOutcome::Stored
        };
        if !sample.is_valid() {
            self.invalid = self.invalid.saturating_add(1);
        }
        self.samples.push_back(sample);
        self.latest = Some(sample);
        outcome
    }

    /// Independent most recent observation, including invalid readings.
    #[must_use]
    pub fn latest(&self) -> Option<&T> {
        self.latest.as_ref()
    }

    /// Retained historical samples in timeline order.
    #[must_use]
    pub fn samples(&self) -> &VecDeque<T> {
        &self.samples
    }

    /// Number of history evictions, not capture loss.
    #[must_use]
    pub fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Number of invalid observations admitted since creation.
    #[must_use]
    pub fn invalid(&self) -> u64 {
        self.invalid
    }

    /// Oldest and newest retained sample time.
    #[must_use]
    pub fn time_range(&self) -> Option<(f64, f64)> {
        Some((self.samples.front()?.time(), self.samples.back()?.time()))
    }

    /// Last retained observation at or before a timeline time.
    #[must_use]
    pub fn sample_at(&self, time: f64) -> Option<&T> {
        let after = self.samples.partition_point(|sample| sample.time() <= time);
        after
            .checked_sub(1)
            .and_then(|index| self.samples.get(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Sample(f64, bool);

    impl HistorySample for Sample {
        fn time(&self) -> f64 {
            self.0
        }

        fn is_valid(&self) -> bool {
            self.1
        }
    }

    #[test]
    fn bounded_history_keeps_latest_and_counts_evictions_separately() {
        let mut history = LiveHistory::new(2);
        assert_eq!(history.push(Sample(1.0, true)), PushOutcome::Stored);
        assert_eq!(history.push(Sample(2.0, false)), PushOutcome::Stored);
        assert_eq!(history.push(Sample(3.0, true)), PushOutcome::Evicted);
        assert_eq!(history.latest(), Some(&Sample(3.0, true)));
        assert_eq!(history.evicted(), 1);
        assert_eq!(history.invalid(), 1);
        assert_eq!(history.time_range(), Some((2.0, 3.0)));
        assert_eq!(history.sample_at(1.0), None);
        assert_eq!(history.sample_at(2.5), Some(&Sample(2.0, false)));
        assert_eq!(history.push(Sample(1.0, true)), PushOutcome::OutOfOrder);
        assert_eq!(
            history.push(Sample(f64::NAN, true)),
            PushOutcome::OutOfOrder
        );
        assert_eq!(history.latest(), Some(&Sample(3.0, true)));
    }

    #[test]
    fn equal_reservations_cannot_exceed_inline_sample_budget() {
        let slot = size_of::<Sample>();
        let bytes = 4 * slot * 5;
        let capacity = fair_capacity::<Sample>(bytes, 4, 100).unwrap();
        assert_eq!(capacity, 4);
        assert_eq!(4 * (capacity + 1) * slot, bytes);
        assert_eq!(fair_capacity::<Sample>(bytes, 4, 2), Some(2));
        assert_eq!(fair_capacity::<Sample>(slot, 4, 100), None);
        assert_eq!(fair_capacity::<Sample>(bytes, 0, 100), None);
    }
}
