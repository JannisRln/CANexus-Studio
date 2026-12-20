//! Converts the separately versioned passive wire proof into ordinary typed
//! measurement samples. Native loading/trust is outside the safe Core.

use super::{
    external_wire::{self as wire, Error, Lifecycle},
    history::HistorySample,
    service, MeasurementKey, MeasurementObjectKey, MeasurementObservation, MeasurementReading,
    MeasurementSample, MeasurementScalar, MeasurementSourceId, SampleProvenance,
};
use crate::time::{
    ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
};
use std::collections::HashMap;

/// Stable resource/object names plus the descriptor-local wire identity. The
/// wire ID is never a persisted binding or a host-issued permission.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ExternalSignalKey {
    pub provider: String,
    pub resource: String,
    pub object: String,
    pub wire_id: u32,
}

/// A sample and the host-selected series timeline, independent of raw ticks.
/// Do not use this arrival timeline as proof of device clock synchronization.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimedObservation {
    pub timeline_seconds: f64,
    pub observation: MeasurementObservation,
}

impl HistorySample for TimedObservation {
    fn time(&self) -> f64 {
        self.timeline_seconds
    }
    fn is_valid(&self) -> bool {
        matches!(self.observation.reading, MeasurementReading::Valid { .. })
    }
}

/// A headless typed service using the ordinary qualified keys and observations.
pub type MeasurementService<O> = service::Service<MeasurementKey, O, TimedObservation>;

struct ObjectBinding {
    key: MeasurementKey,
    clock: ClockDomainId,
    resolution: TimestampResolution,
    uncertainty_ns: Option<u64>,
}

/// One explicitly approved, live host scope. Provider IDs and clock numbers
/// are never accepted as global runtime source identities.
pub struct ExternalAdapter {
    session: wire::Session,
    bindings: HashMap<u32, ObjectBinding>,
}

impl ExternalAdapter {
    /// Validate discovery against the approved package ID and map each clock
    /// through the trusted host. The owner must use a fresh lease/generation
    /// on reactivation and retire on application-session close or revocation.
    pub fn activate(
        discovery_frame: &[u8],
        expected_provider: &str,
        source: MeasurementSourceId,
        lease: u64,
        approved: bool,
        mut clock: impl FnMut(u64) -> Option<ClockDomainId>,
    ) -> Result<Self, Error> {
        let session = wire::Session::activate(discovery_frame, lease, approved)?;
        if session.discovery().provider != expected_provider {
            return Err(Error::Unauthorized);
        }
        let mut bindings = HashMap::new();
        let mut clocks = HashMap::new();
        for object in &session.discovery().objects {
            let clock = match clocks.entry(object.domain) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    *entry.insert(clock(object.domain).ok_or(Error::Malformed)?)
                }
            };
            let key = MeasurementKey {
                source,
                object: MeasurementObjectKey::External(ExternalSignalKey {
                    provider: expected_provider.to_owned(),
                    resource: object.resource.clone(),
                    object: object.name.clone(),
                    wire_id: object.id,
                }),
            };
            let resolution = TimestampResolution::new(object.numerator_ns, object.denominator)
                .ok_or(Error::Malformed)?;
            bindings.insert(
                object.id,
                ObjectBinding {
                    key,
                    clock,
                    resolution,
                    uncertainty_ns: object.uncertainty_ns,
                },
            );
        }
        Ok(Self { session, bindings })
    }

    pub fn discovery(&self) -> &wire::Discovery {
        self.session.discovery()
    }
    pub fn key(&self, object_id: u32) -> Option<&MeasurementKey> {
        Some(&self.bindings.get(&object_id)?.key)
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.session.lifecycle()
    }
    pub fn retire(&mut self, cause: Lifecycle) {
        self.session.retire(cause);
    }

    /// Call the ordinary service with verified borrowed keys; no per-sample
    /// copies of resource names and no provider-selected host clock IDs.
    /// The caller must report any downstream rejection, not retry an accepted
    /// sequence or silently claim complete recording.
    pub fn accept(
        &mut self,
        bytes: &[u8],
        credits: usize,
        mut consume: impl FnMut(MeasurementSample<'_>),
    ) -> Result<usize, Error> {
        let samples = self.session.accept(bytes, credits)?;
        let count = samples.len();
        for sample in samples {
            let binding = self
                .bindings
                .get(&sample.object)
                .expect("validated descriptor");
            let reading = match (sample.quality, sample.value) {
                (wire::Quality::Valid, Some(value)) => {
                    let scalar = match value {
                        wire::Value::Signed(v) => MeasurementScalar::Signed(v),
                        wire::Value::Unsigned(v) => MeasurementScalar::Unsigned(v),
                        wire::Value::Float32Bits(v) => MeasurementScalar::Float32Bits(v),
                        wire::Value::Float64Bits(v) => MeasurementScalar::Float64Bits(v),
                        wire::Value::Bool(v) => MeasurementScalar::Bool(v),
                    };
                    // Preview allows identity conversions only; no provider can
                    // claim a calibrated conversion or verified clock mapping.
                    MeasurementReading::Valid {
                        raw: Some(scalar),
                        physical: scalar,
                    }
                }
                (wire::Quality::Invalid, _) => MeasurementReading::Invalid,
                (wire::Quality::Stale, _) => MeasurementReading::Stale,
                (wire::Quality::Unavailable, _) => MeasurementReading::Unavailable,
                (wire::Quality::Gap, _) => MeasurementReading::Gap,
                _ => unreachable!("wire validator rejects missing valid readings"),
            };
            let source = binding.key.source;
            let observation = MeasurementObservation {
                timestamp: EventTimestamp::new(
                    sample.ticks,
                    binding.clock,
                    binding.resolution,
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                uncertainty_ns: binding.uncertainty_ns,
                provenance: SampleProvenance::External {
                    source: source.source,
                    channel: source.channel,
                    object_id: sample.object,
                    sequence: sample.sequence,
                    uncertainty_ns: binding.uncertainty_ns,
                },
                reading,
            };
            consume(
                MeasurementSample::bind(&binding.key, &binding.key, &observation)
                    .expect("host-qualified observation"),
            );
        }
        Ok(count)
    }
}
