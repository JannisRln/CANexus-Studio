//! Bounded affine clock correlation with explicit uncertainty.
//!
//! Mapping parameters are supplied by a calibration provider, not inferred
//! from individual events. Raw timestamps are retained unchanged.

use super::{
    ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
};
use std::ops::RangeInclusive;

/// Identity of one uninterrupted clock counter lifetime.
///
/// The caller must allocate a fresh generation after a reset, reconnect or
/// change of clock identity, and must not reuse identities across captures.
/// Generation values are scoped to the identity provider. Callers combining
/// independently assigned epochs with capture-session generations must keep
/// those namespaces separate. Process-local identities must not be persisted
/// or compared across process restarts.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ClockEpoch {
    /// Domain of the clock counter.
    pub domain: ClockDomainId,
    /// Caller-assigned generation of the uninterrupted counter.
    pub generation: u64,
}

/// Calibration parameters for mapping a source epoch to a reference epoch.
///
/// The calibrated rate may differ from the source's nominal resolution to
/// account for drift. The uncertainty must conservatively bound the mapping
/// error over the entire inclusive validity interval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClockCalibration {
    /// Source clock epoch.
    pub source: ClockEpoch,
    /// Expected original timestamp resolution.
    pub source_resolution: TimestampResolution,
    /// Reference timeline identity (not necessarily UTC).
    pub reference: ClockEpoch,
    /// Source tick corresponding to the reference anchor.
    pub anchor_tick: u64,
    /// Reference timeline nanoseconds at the anchor.
    pub anchor_ns: i128,
    /// Calibrated reference nanoseconds per source tick.
    pub rate: TimestampResolution,
    /// Source ticks for which the calibration is valid.
    pub valid_ticks: RangeInclusive<u64>,
    /// Maximum absolute calibration error in nanoseconds.
    pub uncertainty_ns: u64,
}

/// Why a calibration could not be constructed or applied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CorrelationError {
    /// The validity interval is empty or excludes the calibration anchor.
    InvalidValidity,
    /// The timestamp does not belong to the calibrated source epoch.
    SourceMismatch,
    /// The nominal source resolution does not match the calibration.
    ResolutionMismatch,
    /// The original timestamp indicates a clock discontinuity.
    Discontinuous,
    /// The timestamp came from an imported file and the mapping was not
    /// explicitly created for imported time bases.
    ImportedOrigin,
    /// The timestamp is outside the calibrated validity interval.
    OutsideValidity,
    /// The mapped interval cannot be represented without overflow.
    Overflow,
}

/// Immutable clock mapping, validated at construction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClockCorrelation {
    calibration: ClockCalibration,
    accepts_imported: bool,
}

impl ClockCorrelation {
    /// Validates the calibration interval and retains the supplied parameters.
    pub fn new(calibration: ClockCalibration) -> Result<Self, CorrelationError> {
        if !calibration.valid_ticks.contains(&calibration.anchor_tick) {
            return Err(CorrelationError::InvalidValidity);
        }
        Ok(Self {
            calibration,
            accepts_imported: false,
        })
    }

    /// Like [`Self::new`], but explicitly calibrated for timestamps with
    /// [`TimestampOrigin::Imported`].
    ///
    /// Plain mappings reject imported timestamps with
    /// [`CorrelationError::ImportedOrigin`] because a foreign file's time base
    /// is not related to any capture clock unless the caller supplies a
    /// calibration for that specific file.
    pub fn new_for_imported(calibration: ClockCalibration) -> Result<Self, CorrelationError> {
        Self::new(calibration).map(|mut mapping| {
            mapping.accepts_imported = true;
            mapping
        })
    }

    /// Maps one timestamp to conservative inclusive reference-time bounds.
    ///
    /// The caller supplies the source epoch from the event's capture context.
    /// No extrapolation, implicit UTC conversion or synchronization claim is
    /// made. Fractional nanoseconds are rounded outward, not truncated.
    pub fn map(
        &self,
        source: ClockEpoch,
        timestamp: EventTimestamp,
    ) -> Result<CorrelatedTimestamp, CorrelationError> {
        let c = &self.calibration;
        if source != c.source || timestamp.domain != source.domain {
            return Err(CorrelationError::SourceMismatch);
        }
        if timestamp.resolution != c.source_resolution {
            return Err(CorrelationError::ResolutionMismatch);
        }
        if timestamp.origin == TimestampOrigin::Imported && !self.accepts_imported {
            return Err(CorrelationError::ImportedOrigin);
        }
        if timestamp.quality == TimestampQuality::Discontinuous {
            return Err(CorrelationError::Discontinuous);
        }
        if !c.valid_ticks.contains(&timestamp.ticks) {
            return Err(CorrelationError::OutsideValidity);
        }

        // Two u64 factors fit in u128. Keep the full unsigned delta so
        // that a signed anchor can offset even a delta larger than i128::MAX.
        let magnitude =
            u128::from(timestamp.ticks.abs_diff(c.anchor_tick)) * u128::from(c.rate.numerator_ns());
        let denominator = u128::from(c.rate.denominator());
        let floor = magnitude / denominator;
        let ceil = magnitude.div_ceil(denominator);

        let (lower, upper) = if timestamp.ticks < c.anchor_tick {
            (
                c.anchor_ns.checked_sub_unsigned(ceil),
                c.anchor_ns.checked_sub_unsigned(floor),
            )
        } else {
            (
                c.anchor_ns.checked_add_unsigned(floor),
                c.anchor_ns.checked_add_unsigned(ceil),
            )
        };
        let uncertainty = i128::from(c.uncertainty_ns);
        let lower_ns = lower
            .and_then(|value| value.checked_sub(uncertainty))
            .ok_or(CorrelationError::Overflow)?;
        let upper_ns = upper
            .and_then(|value| value.checked_add(uncertainty))
            .ok_or(CorrelationError::Overflow)?;

        Ok(CorrelatedTimestamp {
            original: timestamp,
            source,
            reference: c.reference,
            lower_ns,
            upper_ns,
        })
    }
}

/// A timestamp projected onto a reference timeline without losing provenance.
///
/// The bounds include calibration uncertainty and sub-nanosecond rounding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CorrelatedTimestamp {
    original: EventTimestamp,
    source: ClockEpoch,
    reference: ClockEpoch,
    lower_ns: i128,
    upper_ns: i128,
}

impl CorrelatedTimestamp {
    /// Returns the unmodified source timestamp.
    #[must_use]
    pub const fn original(self) -> EventTimestamp {
        self.original
    }

    /// Returns the source epoch.
    #[must_use]
    pub const fn source(self) -> ClockEpoch {
        self.source
    }

    /// Returns the reference timeline identity.
    #[must_use]
    pub const fn reference(self) -> ClockEpoch {
        self.reference
    }

    /// Returns inclusive lower and upper reference-time bounds in nanoseconds.
    #[must_use]
    pub const fn bounds_ns(self) -> (i128, i128) {
        (self.lower_ns, self.upper_ns)
    }

    /// Compares only timestamps on the same reference epoch.
    ///
    /// Touching or overlapping intervals cannot establish a strict order.
    /// Equality is reported only when both intervals are the same single point.
    #[must_use]
    pub fn compare(self, other: Self) -> TemporalRelation {
        if self.reference != other.reference {
            TemporalRelation::DifferentReference
        } else if self.upper_ns < other.lower_ns {
            TemporalRelation::Before
        } else if self.lower_ns > other.upper_ns {
            TemporalRelation::After
        } else if self.lower_ns == self.upper_ns
            && other.lower_ns == other.upper_ns
            && self.lower_ns == other.lower_ns
        {
            TemporalRelation::Coincident
        } else {
            TemporalRelation::Indeterminate
        }
    }
}

/// What the correlation bounds can establish about two timestamps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemporalRelation {
    /// The first timestamp is strictly earlier.
    Before,
    /// The first timestamp is strictly later.
    After,
    /// Both timestamps resolve to the same exact reference-time point.
    Coincident,
    /// Overlapping uncertainty prevents a strict ordering.
    Indeterminate,
    /// The timestamps use different reference clock epochs.
    DifferentReference,
}
