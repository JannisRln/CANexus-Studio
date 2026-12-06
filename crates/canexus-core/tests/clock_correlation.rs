//! Public API regression tests for bounded clock correlation.

use canexus_core::time::correlation::{
    ClockCalibration, ClockCorrelation, ClockEpoch, CorrelationError, TemporalRelation,
};
use canexus_core::time::{
    ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
};
use std::ops::RangeInclusive;

fn resolution(numerator: u64, denominator: u64) -> TimestampResolution {
    TimestampResolution::new(numerator, denominator).unwrap()
}

fn epoch(domain: u64, generation: u64) -> ClockEpoch {
    ClockEpoch {
        domain: ClockDomainId::new(domain),
        generation,
    }
}

fn calibration() -> ClockCalibration {
    ClockCalibration {
        source: epoch(1, 1),
        source_resolution: resolution(1_000, 1),
        reference: epoch(99, 1),
        anchor_tick: 100,
        anchor_ns: 10_000,
        rate: resolution(1_001, 1),
        valid_ticks: 0..=200,
        uncertainty_ns: 5,
    }
}

fn timestamp(ticks: u64, c: &ClockCalibration, origin: TimestampOrigin) -> EventTimestamp {
    EventTimestamp::new(
        ticks,
        c.source.domain,
        c.source_resolution,
        origin,
        TimestampQuality::Uncorrelated,
    )
}

#[test]
fn calibrated_rate_preserves_raw_hardware_timestamp_and_handles_negative_delta() {
    let c = calibration();
    let mapping = ClockCorrelation::new(c.clone()).unwrap();
    let hardware = timestamp(102, &c, TimestampOrigin::Hardware);
    let mapped = mapping.map(c.source, hardware).unwrap();

    assert_eq!(mapped.bounds_ns(), (11_997, 12_007));
    assert_eq!(mapped.original(), hardware);
    assert_eq!(mapped.source(), c.source);
    assert_eq!(mapped.reference(), c.reference);

    let earlier = timestamp(98, &c, TimestampOrigin::Hardware);
    assert_eq!(
        mapping.map(c.source, earlier).unwrap().bounds_ns(),
        (7_993, 8_003)
    );
}

#[test]
fn fractional_nanoseconds_round_outward_on_both_sides_of_anchor() {
    let mut c = calibration();
    c.rate = resolution(1, 3);
    c.anchor_ns = 0;
    c.uncertainty_ns = 0;
    let mapping = ClockCorrelation::new(c.clone()).unwrap();
    for (tick, expected) in [(98, (-1, 0)), (100, (0, 0)), (102, (0, 1)), (103, (1, 1))] {
        let raw = timestamp(tick, &c, TimestampOrigin::Synthetic);
        assert_eq!(mapping.map(c.source, raw).unwrap().bounds_ns(), expected);
    }
}

#[test]
fn compares_two_sources_without_claiming_order_inside_uncertainty() {
    let mut hardware = calibration();
    hardware.rate = resolution(1, 1);
    let mut host = hardware.clone();
    host.source = epoch(2, 1);
    host.source_resolution = resolution(1, 1);
    host.anchor_ns += 10;
    let first = ClockCorrelation::new(hardware.clone()).unwrap();
    let second = ClockCorrelation::new(host.clone()).unwrap();
    let a = first
        .map(
            hardware.source,
            timestamp(100, &hardware, TimestampOrigin::Hardware),
        )
        .unwrap();
    let touching = second
        .map(host.source, timestamp(100, &host, TimestampOrigin::Host))
        .unwrap();
    let later = second
        .map(host.source, timestamp(101, &host, TimestampOrigin::Host))
        .unwrap();

    assert_eq!(a.compare(touching), TemporalRelation::Indeterminate);
    assert_eq!(touching.compare(a), TemporalRelation::Indeterminate);
    assert_eq!(a.compare(later), TemporalRelation::Before);
    assert_eq!(later.compare(a), TemporalRelation::After);
    assert_eq!(later.original().origin, TimestampOrigin::Host);
    assert_eq!(a.compare(a), TemporalRelation::Indeterminate);
}

#[test]
fn exact_points_can_coincide_but_reference_epochs_cannot_be_mixed() {
    let mut c = calibration();
    c.uncertainty_ns = 0;
    let raw = timestamp(100, &c, TimestampOrigin::Host);
    let a = ClockCorrelation::new(c.clone())
        .unwrap()
        .map(c.source, raw)
        .unwrap();
    assert_eq!(a.compare(a), TemporalRelation::Coincident);
    c.reference.generation += 1;
    let b = ClockCorrelation::new(c.clone())
        .unwrap()
        .map(c.source, raw)
        .unwrap();
    assert_eq!(a.compare(b), TemporalRelation::DifferentReference);
    assert_eq!(b.compare(a), TemporalRelation::DifferentReference);
}

#[test]
fn rejects_stale_epochs_wrong_domains_resolutions_and_discontinuities() {
    let c = calibration();
    let map = ClockCorrelation::new(c.clone()).unwrap();
    let raw = timestamp(100, &c, TimestampOrigin::Hardware);
    assert_eq!(
        map.map(epoch(1, 2), raw),
        Err(CorrelationError::SourceMismatch)
    );
    assert_eq!(
        map.map(
            c.source,
            EventTimestamp {
                domain: ClockDomainId::new(2),
                ..raw
            }
        ),
        Err(CorrelationError::SourceMismatch)
    );
    assert_eq!(
        map.map(
            c.source,
            EventTimestamp {
                resolution: resolution(2, 1),
                ..raw
            }
        ),
        Err(CorrelationError::ResolutionMismatch)
    );
    assert_eq!(
        map.map(
            c.source,
            EventTimestamp {
                quality: TimestampQuality::Discontinuous,
                ..raw
            }
        ),
        Err(CorrelationError::Discontinuous)
    );
}

#[test]
fn rejects_invalid_calibration_and_extrapolation() {
    let mut c = calibration();
    c.valid_ticks = 90..=110;
    let map = ClockCorrelation::new(c.clone()).unwrap();
    for tick in [90, 110] {
        assert!(map
            .map(c.source, timestamp(tick, &c, TimestampOrigin::Host))
            .is_ok());
    }
    for tick in [89, 111] {
        assert_eq!(
            map.map(c.source, timestamp(tick, &c, TimestampOrigin::Host)),
            Err(CorrelationError::OutsideValidity)
        );
    }
    c.valid_ticks = 101..=110;
    assert_eq!(
        ClockCorrelation::new(c.clone()),
        Err(CorrelationError::InvalidValidity)
    );
    c.valid_ticks = RangeInclusive::new(110, 90);
    assert_eq!(
        ClockCorrelation::new(c),
        Err(CorrelationError::InvalidValidity)
    );
}

#[test]
fn reports_overflow_of_scaled_delta_and_uncertainty_bounds() {
    let mut c = calibration();
    c.anchor_tick = 0;
    c.anchor_ns = 0;
    c.valid_ticks = 0..=u64::MAX;
    c.rate = resolution(u64::MAX, 1);
    let map = ClockCorrelation::new(c.clone()).unwrap();
    assert_eq!(
        map.map(c.source, timestamp(u64::MAX, &c, TimestampOrigin::Host)),
        Err(CorrelationError::Overflow)
    );
    c.anchor_ns = i128::MAX;
    let map = ClockCorrelation::new(c.clone()).unwrap();
    assert_eq!(
        map.map(c.source, timestamp(0, &c, TimestampOrigin::Host)),
        Err(CorrelationError::Overflow)
    );
    c.anchor_ns = i128::MIN;
    let map = ClockCorrelation::new(c.clone()).unwrap();
    assert_eq!(
        map.map(c.source, timestamp(0, &c, TimestampOrigin::Host)),
        Err(CorrelationError::Overflow)
    );
}

#[test]
fn accepts_full_unsigned_delta_when_offset_makes_bounds_representable() {
    let mut c = calibration();
    c.anchor_tick = 0;
    c.anchor_ns = i128::MIN;
    c.valid_ticks = 0..=u64::MAX;
    c.rate = resolution(u64::MAX, 1);
    c.uncertainty_ns = 0;
    let map = ClockCorrelation::new(c.clone()).unwrap();
    let expected = i128::MAX - 2 * i128::from(u64::MAX);
    assert_eq!(
        map.map(c.source, timestamp(u64::MAX, &c, TimestampOrigin::Host))
            .unwrap()
            .bounds_ns(),
        (expected, expected)
    );

    c.anchor_tick = u64::MAX;
    c.anchor_ns = i128::MAX;
    let map = ClockCorrelation::new(c.clone()).unwrap();
    let expected = i128::MIN + 2 * i128::from(u64::MAX);
    assert_eq!(
        map.map(c.source, timestamp(0, &c, TimestampOrigin::Host))
            .unwrap()
            .bounds_ns(),
        (expected, expected)
    );
}

#[test]
fn bounds_match_signed_euclidean_reference_for_small_rational_rates() {
    let mut c = calibration();
    c.anchor_tick = 20;
    c.anchor_ns = -30;
    c.valid_ticks = 0..=40;
    for numerator in 1..=7 {
        for denominator in 1..=7 {
            c.rate = resolution(numerator, denominator);
            for uncertainty in 0..=3 {
                c.uncertainty_ns = uncertainty;
                let mapping = ClockCorrelation::new(c.clone()).unwrap();
                for tick in c.valid_ticks.clone() {
                    let scaled =
                        (i128::from(tick) - i128::from(c.anchor_tick)) * i128::from(numerator);
                    let divisor = i128::from(denominator);
                    let lower = c.anchor_ns + scaled.div_euclid(divisor) - i128::from(uncertainty);
                    let upper =
                        c.anchor_ns - (-scaled).div_euclid(divisor) + i128::from(uncertainty);
                    let raw = timestamp(tick, &c, TimestampOrigin::Synthetic);
                    assert_eq!(
                        mapping.map(c.source, raw).unwrap().bounds_ns(),
                        (lower, upper)
                    );
                }
            }
        }
    }
}

#[test]
fn imported_origin_is_rejected_without_explicit_imported_calibration() {
    let c = calibration();
    let plain = ClockCorrelation::new(c.clone()).unwrap();
    let raw = timestamp(100, &c, TimestampOrigin::Imported);
    assert_eq!(
        plain.map(c.source, raw),
        Err(CorrelationError::ImportedOrigin)
    );

    let explicit = ClockCorrelation::new_for_imported(c.clone()).unwrap();
    let mapped = explicit.map(c.source, raw).unwrap();
    assert_eq!(mapped.original(), raw);
}
