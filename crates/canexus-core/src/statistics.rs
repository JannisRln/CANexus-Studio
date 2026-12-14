//! Toolkit-independent signal and traffic statistics.
//!
//! For numeric samples, the caller owns selection, units, sample quality, gap
//! handling and time provenance. This module does not interpret timestamps or
//! decimated data.

pub mod bus_load;
pub mod dbc_timing;
pub mod message_timing;
pub mod traffic;

/// Invalid input to finite-sample statistics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatisticsError {
    /// The selection contains no samples.
    Empty,
    /// The first non-finite value in input order.
    NonFinite { index: usize },
}

/// Statistics over a nonempty selection of finite values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampleStatistics {
    /// Number of samples in the selection.
    pub count: usize,
    /// Smallest observed value.
    pub minimum: f64,
    /// Largest observed value.
    pub maximum: f64,
    /// Arithmetic (sample-weighted, not time-weighted) mean.
    pub mean: f64,
    /// Last value minus first value in input order, not the value range.
    ///
    /// Absent if the subtraction overflows to a non-finite result.
    pub endpoint_difference: Option<f64>,
}

/// Calculates statistics over original, finite samples in selection order.
///
/// Rejects an empty selection or the first NaN/infinity rather than silently
/// discarding values. The caller must handle missing/invalid sample metadata
/// before calling this function. The mean is calculated in two passes using
/// compensated summation, with power-of-two scaling based on the selection
/// length only when necessary to prevent overflow. Unlike scaling by the
/// largest sample, this preserves small residuals across a wide dynamic range.
/// Like other floating-point reductions it is approximate; scaling may still
/// underflow values near the subnormal limit.
///
/// Runs in O(n) time and O(1) additional space, with no heap allocation.
pub fn summarize(samples: &[f64]) -> Result<SampleStatistics, StatisticsError> {
    let first = *samples.first().ok_or(StatisticsError::Empty)?;
    let mut minimum = first;
    let mut maximum = first;
    for (index, &sample) in samples.iter().enumerate() {
        if !sample.is_finite() {
            return Err(StatisticsError::NonFinite { index });
        }
        minimum = minimum.min(sample);
        maximum = maximum.max(sample);
    }

    let scale = minimum.abs().max(maximum.abs());
    let mean = if scale == 0.0 {
        0.0
    } else {
        let count = samples.len() as f64;
        // Bound the sum of absolute terms by MAX / 2, leaving headroom
        // for rounding and compensation. Power-of-two division is exact
        // for normal results and does not depend on the sample magnitude.
        let divisor = if scale > (f64::MAX / 2.0) / count {
            2.0 * samples.len().next_power_of_two() as f64
        } else {
            1.0
        };
        let mut sum: f64 = 0.0;
        let mut correction = 0.0;
        for &sample in samples {
            let term = sample / divisor;
            let next = sum + term;
            // Neumaier compensation also handles a term larger than the sum.
            correction += if sum.abs() >= term.abs() {
                (sum - next) + term
            } else {
                (term - next) + sum
            };
            sum = next;
        }
        // Undo the scaling together with division by the sample count.
        // Rounding must not move the mean outside the observed interval.
        ((sum + correction) / (count / divisor)).clamp(minimum, maximum)
    };

    let difference = samples[samples.len() - 1] - first;
    Ok(SampleStatistics {
        count: samples.len(),
        minimum,
        maximum,
        mean,
        endpoint_difference: difference.is_finite().then_some(difference),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vector_and_ordered_endpoint_difference() {
        let stats = summarize(&[4.0, -2.0, 8.0, 2.0]).unwrap();
        assert_eq!(
            stats,
            SampleStatistics {
                count: 4,
                minimum: -2.0,
                maximum: 8.0,
                mean: 3.0,
                endpoint_difference: Some(-2.0),
            }
        );
        let reversed = summarize(&[2.0, 8.0, -2.0, 4.0]).unwrap();
        assert_eq!(reversed.mean, stats.mean);
        assert_eq!(reversed.endpoint_difference, Some(2.0));
    }

    #[test]
    fn empty_and_non_finite_samples_are_explicit_errors() {
        assert_eq!(summarize(&[]), Err(StatisticsError::Empty));
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                summarize(&[1.0, invalid, 3.0]),
                Err(StatisticsError::NonFinite { index: 1 })
            );
        }
        assert_eq!(
            summarize(&[f64::NAN, f64::INFINITY]),
            Err(StatisticsError::NonFinite { index: 0 })
        );
    }

    #[test]
    fn singleton_zero_and_subnormal_values() {
        for value in [7.0, -7.0, 0.0, f64::from_bits(1)] {
            let stats = summarize(&[value]).unwrap();
            assert_eq!(stats.count, 1);
            assert_eq!(stats.minimum, value);
            assert_eq!(stats.maximum, value);
            assert_eq!(stats.mean, value);
            assert_eq!(stats.endpoint_difference, Some(0.0));
        }
        assert_eq!(summarize(&[0.0, -0.0]).unwrap().mean, 0.0);
        let tiny = f64::from_bits(1);
        assert_eq!(summarize(&[tiny, tiny]).unwrap().mean, tiny);
    }

    #[test]
    fn large_finite_mean_and_overflowing_difference_are_independent() {
        let max = f64::MAX;
        assert_eq!(summarize(&[max, max]).unwrap().mean, max);
        assert_eq!(summarize(&[-max, -max]).unwrap().mean, -max);
        for values in [[-max, max], [max, -max]] {
            let stats = summarize(&values).unwrap();
            assert_eq!(stats.minimum, -max);
            assert_eq!(stats.maximum, max);
            assert_eq!(stats.mean, 0.0);
            assert_eq!(stats.endpoint_difference, None);
        }
    }

    #[test]
    fn compensated_mean_retains_small_residual_after_cancellation() {
        let stats = summarize(&[1e16, 1.0, -1e16]).unwrap();
        assert!((stats.mean - 1.0 / 3.0).abs() < 1e-15);
    }

    #[test]
    fn wide_dynamic_range_preserves_representable_residual() {
        let max = f64::MAX;
        let small = 1e-100;
        for values in [[max, -max, small], [small, max, -max], [-max, small, max]] {
            let stats = summarize(&values).unwrap();
            assert!((stats.mean / (small / 3.0) - 1.0).abs() < 1e-15);
        }

        // Even a same-sign prefix whose unscaled sum would overflow must
        // preserve the small residual after subsequent cancellation.
        let stats = summarize(&[max, max, -max, -max, small]).unwrap();
        assert!((stats.mean / (small / 5.0) - 1.0).abs() < 1e-15);
    }
}
