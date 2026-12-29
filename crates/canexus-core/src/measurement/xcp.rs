//! Projection of verified XCP acquisitions into the common measurement model.
//!
//! The protocol/session owner remains responsible for authorization, layout
//! acknowledgement, current artifact bindings and lifecycle fencing. These
//! types do not configure DAQ, issue uploads or correlate ECU and host clocks.

use serde::{Deserialize, Serialize};
use std::{
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

use crate::{
    can::{CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed},
    xcp::{
        calibration,
        daq::{self, Dto},
        metadata::{Step, StoredSymbol, SymbolKey},
        scalar::RawValue,
        sessions::EcuKey,
    },
};

use super::{
    MeasurementObjectKey, MeasurementObservation, MeasurementReading, MeasurementScalar,
    SampleProvenance, XcpDaqOrigin,
};

/// Exact logical XCP object and configured CAN route. Addresses, display
/// names, PIDs and session-local ODT indices are not object identities.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XcpSignalKey {
    artifact: String,
    ecu: Option<EcuKey>,
    channel: ChannelId,
    request: CanId,
    response: CanId,
    symbol: SymbolKey,
    name: String,
}

impl Hash for XcpSignalKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.artifact.hash(state);
        self.ecu.hash(state);
        self.channel.hash(state);
        self.request.hash(state);
        self.response.hash(state);
        self.symbol.hash(state);
    }
}

impl XcpSignalKey {
    /// Constructs a fully qualified logical selector. Ambiguous symbols,
    /// missing artifact names and malformed routes are refused.
    #[must_use]
    pub fn new(
        artifact: String,
        ecu: Option<EcuKey>,
        channel: ChannelId,
        request: CanId,
        response: CanId,
        symbol: SymbolKey,
    ) -> Option<Self> {
        if artifact.is_empty()
            || artifact.len() > 4096
            || artifact.chars().any(char::is_control)
            || request == response
            || request.is_extended() != response.is_extended()
            || !symbol.is_valid()
            || symbol.scope.is_none()
        {
            return None;
        }
        let name = symbol.path();
        Some(Self {
            artifact,
            ecu,
            channel,
            request,
            response,
            symbol,
            name,
        })
    }

    /// Portable project resource identity.
    #[must_use]
    pub fn artifact(&self) -> &str {
        &self.artifact
    }

    /// Explicit project ECU key, when configured.
    #[must_use]
    pub fn ecu(&self) -> Option<&EcuKey> {
        self.ecu.as_ref()
    }

    /// Configured logical CAN channel.
    #[must_use]
    pub fn channel(&self) -> ChannelId {
        self.channel
    }

    /// Configured master identifier.
    #[must_use]
    pub fn request_id(&self) -> CanId {
        self.request
    }

    /// Configured slave identifier.
    #[must_use]
    pub fn response_id(&self) -> CanId {
        self.response
    }

    /// Exact, build-independent selector; never a resolved address.
    #[must_use]
    pub fn symbol(&self) -> &SymbolKey {
        &self.symbol
    }

    /// Qualified display path for generic consumers; not an identity.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Human-readable source label.
    #[must_use]
    pub fn source_label(&self) -> String {
        self.ecu.as_ref().map_or_else(
            || {
                let channel =
                    super::runtime::catalog::ChannelScope::Channel(self.channel.get()).label();
                format!("XCP {} / {channel}", self.artifact)
            },
            |ecu| format!("XCP {} / {}", ecu.as_str(), self.artifact),
        )
    }

    /// The variable as a project names it; `None` without a project ECU.
    #[must_use]
    pub fn reference(&self) -> Option<XcpSignalReference> {
        XcpSignalReference::new(self.ecu.clone()?, self.symbol.clone())
    }

    /// Converts the logical object into a self-contained binding, without runtime
    /// IDs, addresses, DAQ list numbers or capture sequence values.
    #[must_use]
    pub fn binding(&self) -> XcpSignalBinding {
        XcpSignalBinding {
            artifact: self.artifact.clone(),
            ecu: self.ecu.as_ref().map(|ecu| ecu.as_str().to_owned()),
            channel: self.channel.get(),
            master: self.request.raw(),
            slave: self.response.raw(),
            extended: self.request.is_extended(),
            root: self.symbol.root.clone(),
            unit: self.symbol.unit.clone(),
            scope: self.symbol.scope.clone().expect("qualified selector"),
            steps: self.symbol.steps.clone(),
        }
    }

    /// Qualified common object identity.
    #[must_use]
    pub fn into_object(self) -> MeasurementObjectKey {
        MeasurementObjectKey::Xcp(self)
    }
}

/// A variable as a project names it: its ECU and its name. The firmware and
/// the CAN route belong to the ECU definition, so changing them, or building
/// the firmware elsewhere, changes no file that uses the variable.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(try_from = "StoredReference", into = "StoredReference")]
pub struct XcpSignalReference {
    ecu: EcuKey,
    symbol: SymbolKey,
}

/// Saved form of [`XcpSignalReference`]; the variable as in [`StoredSymbol`].
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredReference {
    ecu: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
}

impl From<XcpSignalReference> for StoredReference {
    fn from(reference: XcpSignalReference) -> Self {
        let StoredSymbol {
            signal,
            root,
            scope,
            steps,
            unit,
        } = StoredSymbol::from(&reference.symbol);
        Self {
            ecu: reference.ecu.as_str().to_owned(),
            signal,
            root,
            scope,
            steps,
            unit,
        }
    }
}

impl TryFrom<StoredReference> for XcpSignalReference {
    type Error = &'static str;

    fn try_from(stored: StoredReference) -> Result<Self, Self::Error> {
        let symbol = StoredSymbol {
            signal: stored.signal,
            root: stored.root,
            scope: stored.scope,
            steps: stored.steps,
            unit: stored.unit,
        };
        let ecu = EcuKey::new(&stored.ecu).map_err(|_| "invalid ECU ID")?;
        Self::new(ecu, symbol.try_into()?).ok_or("invalid variable name")
    }
}

impl XcpSignalReference {
    /// `None` for an invalid name or one without its scope.
    #[must_use]
    pub fn new(ecu: EcuKey, symbol: SymbolKey) -> Option<Self> {
        (symbol.is_valid() && symbol.scope.is_some()).then_some(Self { ecu, symbol })
    }

    /// Project ID of the ECU.
    #[must_use]
    pub fn ecu(&self) -> &EcuKey {
        &self.ecu
    }

    /// The variable in the firmware of the ECU.
    #[must_use]
    pub fn symbol(&self) -> &SymbolKey {
        &self.symbol
    }

    /// ECU and variable for people.
    #[must_use]
    pub fn label(&self) -> String {
        format!("XCP {} · {}", self.ecu.as_str(), self.symbol.path())
    }
}

/// Self-contained, explicitly qualified XCP subscription of a recording.
/// Resolving this data never establishes ECU access or a valid
/// artifact/address binding.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct XcpSignalBinding {
    artifact: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ecu: Option<String>,
    channel: u32,
    master: u32,
    slave: u32,
    extended: bool,
    root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
    scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    steps: Vec<Step>,
}

impl XcpSignalBinding {
    /// Validates portable fields, preserving standard/extended route identity.
    #[must_use]
    pub fn resolve(&self) -> Option<XcpSignalKey> {
        let id = |raw| {
            if self.extended {
                CanId::extended(raw)
            } else {
                CanId::standard(u16::try_from(raw).ok()?)
            }
        };
        let ecu = match &self.ecu {
            Some(ecu) => Some(EcuKey::new(ecu).ok()?),
            None => None,
        };
        XcpSignalKey::new(
            self.artifact.clone(),
            ecu,
            ChannelId::new(self.channel),
            id(self.master)?,
            id(self.slave)?,
            SymbolKey {
                root: self.root.clone(),
                unit: self.unit.clone(),
                scope: Some(self.scope.clone()),
                steps: self.steps.clone(),
            },
        )
    }

    /// Describes an unresolved binding without inventing a live value.
    #[must_use]
    pub fn label(&self) -> String {
        self.resolve().map_or_else(
            || "Invalid XCP binding".into(),
            |key| format!("{} · {}", key.source_label(), key.name()),
        )
    }
}

/// Read-only metadata of a verified acquisition field.
#[derive(Clone, Debug)]
pub struct XcpSignalDescriptor {
    /// Exact logical measurement object.
    pub key: XcpSignalKey,
    /// Physical unit from the provider's metadata, if known.
    pub unit: String,
    /// Names of raw values, strictly ascending by raw value.
    pub labels: Vec<crate::dbc::import::DbcValueEntry>,
    /// Equal for two acquisitions whose values of this object mean the same:
    /// same firmware, type and conversion. Their samples then form one
    /// series. `None` is equal to nothing.
    pub meaning: Option<u64>,
}

impl XcpSignalDescriptor {
    /// Sets [`Self::meaning`] from everything a value is made with.
    #[must_use]
    pub fn meaning_from(mut self, basis: &impl std::fmt::Debug) -> Self {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        format!("{basis:?} {:?} {:?}", self.unit, self.labels).hash(&mut hasher);
        self.meaning = Some(hasher.finish());
        self
    }
}

/// Shared generation lease for a single verified dynamic DAQ acquisition.
/// The existing protocol owner revokes the lease on stop, cancellation,
/// loss or artifact change. Consumers do not gain any protocol authority.
#[derive(Debug)]
pub struct XcpAcquisition {
    // Layout IDs can be reused after a reconnect. Order leases separately.
    pub(super) lease: Option<u64>,
    generation: u64,
    descriptors: Arc<[XcpSignalDescriptor]>,
    active: AtomicBool,
    /// Timeline time of its end in a recording, `u64::MAX` without one.
    ended_ns: AtomicU64,
}

impl XcpAcquisition {
    /// Creates a private acquisition context; it is inactive until the
    /// protocol owner confirms successful start.
    #[must_use]
    pub fn new(generation: u64, descriptors: Arc<[XcpSignalDescriptor]>) -> Self {
        Self {
            lease: super::subscriptions::reserve_ids(1).ok(),
            generation,
            descriptors,
            active: AtomicBool::new(false),
            ended_ns: AtomicU64::new(u64::MAX),
        }
    }

    /// Current prepared-layout generation.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Exact field identities and metadata in plan-local signal order.
    #[must_use]
    pub fn descriptors(&self) -> &[XcpSignalDescriptor] {
        &self.descriptors
    }

    /// Called only by the existing verified protocol owner.
    pub fn activate(&self) {
        self.active.store(true, Ordering::Release);
    }

    /// Revokes future publication before releasing the protocol context.
    pub fn retire(&self) {
        self.active.store(false, Ordering::Release);
    }

    /// Notes where a recording shows the end of this acquisition. It stays
    /// active, because playback can return to an earlier time.
    pub(super) fn end_at(&self, timeline_ns: u64) {
        self.ended_ns.fetch_min(timeline_ns, Ordering::AcqRel);
    }

    /// Timeline time from which on a recording has no values of it.
    pub(super) fn ended_ns(&self) -> Option<u64> {
        Some(self.ended_ns.load(Ordering::Acquire)).filter(|&ns| ns != u64::MAX)
    }

    /// Whether this acquisition may still publish observations.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.lease.is_some() && self.active.load(Ordering::Acquire)
    }
}

/// A bounded batch offered by the existing XCP protocol owner.
/// Indices refer to the acquisition's immutable descriptors, not addresses.
#[derive(Debug)]
pub struct XcpBatch {
    /// Exact verified acquisition generation.
    pub acquisition: Arc<XcpAcquisition>,
    /// Decoded observations in source order; the index is zero-based.
    pub samples: Vec<(usize, MeasurementObservation)>,
    /// Samples lost in the provider's bounded handoff queue.
    pub dropped: u64,
}

/// Preserves exact raw representations even when conversion is unavailable.
#[must_use]
pub fn reading(raw: Option<RawValue>, physical: Option<f64>) -> MeasurementReading {
    let Some(raw) = raw else {
        return MeasurementReading::Invalid;
    };
    let raw = MeasurementScalar::from(raw);
    match physical.filter(|value| value.is_finite()) {
        Some(physical) => MeasurementReading::Valid {
            raw: Some(raw),
            physical: MeasurementScalar::Float(physical),
        },
        None => MeasurementReading::InvalidRaw(raw),
    }
}

/// Projects an existing verified explicit XCP read result. This does not
/// create a polling subscription or fabricate a timestamp for an upload.
#[must_use]
pub fn upload_reading(observation: calibration::Observation) -> MeasurementReading {
    reading(Some(observation.raw), observation.physical.ok())
}

/// Converts a decoded DAQ sample, retaining the actual CAN observation
/// timestamp and independent raw ECU timestamp. The caller must supply
/// acknowledged layout facts, not values guessed from a raw Trace page.
#[must_use]
pub fn daq_observation(
    frame: &Observed<CanFrame>,
    origin: XcpDaqOrigin,
    sample: daq::Sample,
) -> Option<MeasurementObservation> {
    if frame.direction != EventDirection::Rx || origin.signal != sample.signal {
        return None;
    }
    Some(MeasurementObservation {
        timestamp: frame.timestamp,
        uncertainty_ns: None,
        provenance: SampleProvenance::XcpDaq {
            event_id: frame.id,
            channel: frame.channel,
            message: frame.value.id(),
            origin,
        },
        reading: reading(sample.raw.ok(), sample.physical.ok()),
    })
}

/// Converts a value polled with SHORT_UPLOAD. `None` in `sample` records that
/// the ECU refused the read. The timestamp is that of the response frame.
#[must_use]
pub fn poll_observation(
    frame: &Observed<CanFrame>,
    signal: u64,
    sample: Option<daq::Sample>,
) -> Option<MeasurementObservation> {
    if frame.direction != EventDirection::Rx || sample.is_some_and(|s| s.signal != signal) {
        return None;
    }
    Some(MeasurementObservation {
        timestamp: frame.timestamp,
        uncertainty_ns: None,
        provenance: SampleProvenance::XcpPoll {
            event_id: frame.id,
            channel: frame.channel,
            message: frame.value.id(),
            signal,
        },
        reading: sample.map_or(MeasurementReading::Invalid, |sample| {
            reading(sample.raw.ok(), sample.physical.ok())
        }),
    })
}

/// Projects the actual validated decoder packet without heap allocation.
/// Each output carries its plan-local signal ID; the owner resolves it to
/// the exact logical object and current acquisition generation.
pub fn dto_observations<'a>(
    dto: &'a Dto<'_>,
) -> impl Iterator<Item = (u64, MeasurementObservation)> + 'a {
    dto.samples().filter_map(move |sample| {
        let signal = sample.signal;
        let origin = XcpDaqOrigin {
            list: dto.list,
            odt: dto.odt,
            event: dto.event,
            signal,
            ecu_timestamp: dto.ecu_timestamp,
        };
        daq_observation(dto.frame, origin, sample).map(|observation| (signal, observation))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        can::CanFrameFlags,
        event::RawEventId,
        measurement::{
            MeasurementKey, MeasurementSample, MeasurementSessionId, MeasurementSourceId,
            ReplaySessionId,
        },
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        xcp::{daq::EcuTimestamp, metadata::Step, scalar::CodecError},
        SourceId,
    };

    #[test]
    fn source_labels_count_channels_from_one() {
        let with_ecu = key(1, "app.elf", "ECU", "speed");
        assert_eq!(with_ecu.source_label(), "XCP ECU / app.elf");
        let without_ecu = XcpSignalKey {
            ecu: None,
            ..with_ecu
        };
        assert_eq!(without_ecu.source_label(), "XCP app.elf / CAN 2");
        let bus = crate::measurement::runtime::Bus {
            source: 3,
            channel: 1,
        };
        assert_eq!(bus.label(), "CAN 2 (source 3)");
    }

    fn key(channel: u32, artifact: &str, ecu: &str, member: &str) -> XcpSignalKey {
        XcpSignalKey::new(
            artifact.into(),
            Some(EcuKey::new(ecu).unwrap()),
            ChannelId::new(channel),
            CanId::standard(0x600).unwrap(),
            CanId::standard(0x601).unwrap(),
            SymbolKey {
                root: "motor".into(),
                unit: Some("main.c".into()),
                scope: Some(vec![]),
                steps: vec![Step::Member {
                    name: member.into(),
                }],
            },
        )
        .unwrap()
    }

    #[test]
    fn exact_object_identity_includes_ecu_artifact_route_and_selector() {
        let keys = std::collections::HashSet::from([
            key(1, "firmware", "ecu1", "speed"),
            key(1, "firmware", "ecu2", "speed"),
            key(2, "firmware", "ecu1", "speed"),
            key(1, "other", "ecu1", "speed"),
            key(1, "firmware", "ecu1", "current"),
            key(1, "firmware", "ecu1", "speed"),
        ]);
        assert_eq!(keys.len(), 5);
        let object = key(1, "firmware", "ecu1", "speed");
        let text = serde_json::to_string(&object.binding()).unwrap();
        let portable: XcpSignalBinding = serde_json::from_str(&text).unwrap();
        assert_eq!(portable.resolve(), Some(object));
        assert!(!text.contains("address"));
    }

    #[test]
    fn invalid_physical_value_retains_integer_and_ieee_raw_bits() {
        assert_eq!(
            reading(Some(RawValue::Unsigned(u64::MAX)), None),
            MeasurementReading::InvalidRaw(MeasurementScalar::Unsigned(u64::MAX))
        );
        let bits = 0x7fc0_1234;
        let reading = reading(Some(RawValue::Float32Bits(bits)), Some(f64::NAN));
        assert_eq!(reading.raw(), Some(MeasurementScalar::Float32Bits(bits)));
        assert_eq!(reading.physical(), None);
    }

    #[test]
    fn daq_keeps_clock_and_source_facts_and_rejects_mismatched_route() {
        let frame = Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: 17,
            },
            channel: ChannelId::new(1),
            timestamp: EventTimestamp::new(
                1234,
                ClockDomainId::new(5),
                TimestampResolution::new(1000, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x601).unwrap(),
                CanFrameFlags::CLASSIC,
                2,
                &[0, 42],
            )
            .unwrap(),
        };
        let origin = XcpDaqOrigin {
            list: 3,
            odt: 0,
            event: 7,
            signal: 9,
            ecu_timestamp: Some(EcuTimestamp {
                counter: u32::MAX,
                width: 4,
                unit_code: 3,
                timestamp_ticks: 2,
            }),
        };
        let sample = daq::Sample {
            signal: 9,
            raw: Ok(RawValue::Unsigned(42)),
            physical: Ok(21.0),
        };
        let observation = daq_observation(&frame, origin, sample).unwrap();
        assert_eq!(observation.timestamp, frame.timestamp);
        assert_eq!(observation.provenance.can_event_id(), Some(frame.id));
        assert_eq!(
            observation.provenance,
            SampleProvenance::XcpDaq {
                event_id: frame.id,
                channel: frame.channel,
                message: frame.value.id(),
                origin,
            }
        );
        let source = MeasurementSourceId {
            session: MeasurementSessionId::Replay(ReplaySessionId::allocate().unwrap()),
            source: frame.id.source,
            channel: frame.channel,
            acquisition_lease: Some(1),
            artifact_revision: 3,
            data_generation: 4,
        };
        let expected = MeasurementKey {
            source,
            object: key(1, "firmware", "ecu1", "speed").into_object(),
        };
        assert!(MeasurementSample::bind(&expected, &expected, &observation).is_some());
        let mut foreign = expected.clone();
        foreign.source.data_generation += 1;
        assert!(MeasurementSample::bind(&expected, &foreign, &observation).is_none());
        foreign = expected.clone();
        foreign.object = key(2, "firmware", "ecu1", "speed").into_object();
        assert!(MeasurementSample::bind(&foreign, &foreign, &observation).is_none());

        let mut tx = frame;
        tx.direction = EventDirection::Tx;
        assert!(daq_observation(&tx, origin, sample).is_none());
        let invalid = daq::Sample {
            signal: 9,
            raw: Err(CodecError::NonFinite),
            physical: Err(daq::ValueError::Codec(CodecError::NonFinite)),
        };
        assert_eq!(
            daq_observation(&frame, origin, invalid).unwrap().reading,
            MeasurementReading::Invalid
        );
    }
}
