use std::time::Duration;

/// Fixed-size benchmark histogram with 100 µs buckets up to 10 ms.
#[derive(Clone, Debug)]
pub struct PublicationLatency {
    buckets: [u64; Self::BUCKETS],
}

impl PublicationLatency {
    const BUCKET_WIDTH_US: u128 = 100;
    const OVERFLOW_BUCKET: usize = 100;
    const BUCKETS: usize = Self::OVERFLOW_BUCKET + 1;

    pub(super) fn record(&mut self, latency: Duration) {
        let bucket = (latency.as_micros() / Self::BUCKET_WIDTH_US)
            .min(Self::OVERFLOW_BUCKET as u128) as usize;
        self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
    }

    pub(super) fn merge(&mut self, other: &Self) {
        for (total, count) in self.buckets.iter_mut().zip(other.buckets) {
            *total = total.saturating_add(count);
        }
    }

    /// Returns the number of published observations sampled.
    #[must_use]
    pub fn samples(&self) -> u64 {
        self.buckets
            .iter()
            .copied()
            .fold(0_u64, u64::saturating_add)
    }

    /// Returns the number of samples at or above 10 ms.
    #[must_use]
    pub fn overflows(&self) -> u64 {
        self.buckets[Self::OVERFLOW_BUCKET]
    }

    /// Returns the bounds of the bucket containing the nearest-rank percentile.
    ///
    /// The upper bound is exclusive and is absent for the overflow bucket.
    /// Returns no bucket for an empty histogram or a percentile outside 1–100.
    #[must_use]
    pub fn percentile_bounds_us(&self, percentile: u8) -> Option<(u64, Option<u64>)> {
        let samples = self.samples();
        if samples == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = (u128::from(samples) * u128::from(percentile)).div_ceil(100) as u64;
        let mut cumulative = 0_u64;
        for (index, &count) in self.buckets.iter().enumerate() {
            cumulative = cumulative.saturating_add(count);
            if cumulative >= rank {
                let lower = index as u64 * Self::BUCKET_WIDTH_US as u64;
                let upper = (index != Self::OVERFLOW_BUCKET)
                    .then_some(lower + Self::BUCKET_WIDTH_US as u64);
                return Some((lower, upper));
            }
        }
        None
    }
}

impl Default for PublicationLatency {
    fn default() -> Self {
        Self {
            buckets: [0; Self::BUCKETS],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_distinguishes_bucket_and_overflow_bounds() {
        let mut latency = PublicationLatency::default();
        assert_eq!(latency.percentile_bounds_us(50), None);
        for sample in [0, 99, 100, 9_999, 10_000] {
            latency.record(Duration::from_micros(sample));
        }
        assert_eq!(latency.samples(), 5);
        assert_eq!(latency.overflows(), 1);
        assert_eq!(latency.percentile_bounds_us(50), Some((100, Some(200))));
        assert_eq!(
            latency.percentile_bounds_us(80),
            Some((9_900, Some(10_000)))
        );
        assert_eq!(latency.percentile_bounds_us(81), Some((10_000, None)));
        assert_eq!(latency.percentile_bounds_us(0), None);
        assert_eq!(latency.percentile_bounds_us(101), None);
    }
}
