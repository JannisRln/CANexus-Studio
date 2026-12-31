//! Provider-qualified measurement identities and observations (ADR-008).
//!
//! A selected object is not yet a runtime sample identity: the owning
//! project/session, concrete acquisition source/channel and generation must
//! qualify it when binding acquisition. Never persist process-local catalog IDs.

pub mod external;
pub mod external_wire;
pub mod formula;
pub mod frame_source;
pub mod history;
pub mod runtime;
pub mod service;
pub mod subscriptions;
pub mod xcp;
pub mod xcp_replay;

use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    app_service::SessionHandle,
    can::{CanFrame, CanId},
    dbc::{
        signal::{DbcRawValue, DbcSignalRaw},
        DbcSourceId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::EventTimestamp,
    xcp::{daq::EcuTimestamp, scalar::RawValue},
    SourceId,
};

/// A signal within one loaded DBC resource, independent of catalog priority.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct DbcSignalKey {
    /// Catalog-local resource identity.
    pub dbc: DbcSourceId,
    /// Typed message identifier; standard and extended IDs remain distinct.
    pub message: CanId,
    /// Signal name within the message.
    pub signal: String,
}

/// Provider-qualified object identity shared by measurement consumers.
///
/// DBC is the first provider. New providers add distinct variants rather than
/// overloading CAN identifiers or using display names as cross-source keys.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum MeasurementObjectKey {
    /// A signal decoded from CAN/CAN FD using a DBC definition.
    Dbc(DbcSignalKey),
    /// A resolved logical XCP measurement object, independent of ECU addresses.
    Xcp(xcp::XcpSignalKey),
    /// An object mapped into a CANopen PDO, decoded passively.
    Canopen(frame_source::CanopenSignalKey),
    /// A separately versioned, host-qualified external provider object.
    External(external::ExternalSignalKey),
    /// A signal computed from others by a formula of the project.
    Computed(ComputedSignalKey),
    /// One physical field of a ReadDataByIdentifier response.
    Uds(UdsSignalKey),
}

/// Portable identity for a single numeric field of a diagnostic response.
/// An identity does not authorize or start requests.
#[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdsSignalKey {
    /// Target profile and route.
    pub ecu: String,
    /// Catalog and diagnostic layer.
    pub source: String,
    /// ReadDataByIdentifier parameter.
    pub did: u16,
    /// Field identifier within this DID.
    pub field: String,
    /// Unit of the converted physical value.
    pub unit: String,
    /// Stable descriptor of the decoding rules.
    pub layout: String,
}

/// Identity of a computed signal. Its name, unit and formula can change.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ComputedSignalKey {
    /// Stable ID within the project.
    pub id: String,
}

impl MeasurementObjectKey {
    /// Constructs a DBC measurement object identity.
    #[must_use]
    pub fn dbc(dbc: DbcSourceId, message: CanId, signal: String) -> Self {
        Self::Dbc(DbcSignalKey {
            dbc,
            message,
            signal,
        })
    }

    /// Returns the diagnostic field identity for UDS objects.
    #[must_use]
    pub fn as_uds(&self) -> Option<&UdsSignalKey> {
        if let Self::Uds(key) = self {
            Some(key)
        } else {
            None
        }
    }

    /// Returns the DBC-specific identity only for DBC objects.
    #[must_use]
    pub fn as_dbc(&self) -> Option<&DbcSignalKey> {
        match self {
            Self::Dbc(key) => Some(key),
            Self::Xcp(_)
            | Self::Canopen(_)
            | Self::External(_)
            | Self::Computed(_)
            | Self::Uds(_) => None,
        }
    }

    /// Returns the XCP-specific identity only for XCP objects.
    #[must_use]
    pub fn as_xcp(&self) -> Option<&xcp::XcpSignalKey> {
        match self {
            Self::Dbc(_)
            | Self::Canopen(_)
            | Self::External(_)
            | Self::Computed(_)
            | Self::Uds(_) => None,
            Self::Xcp(key) => Some(key),
        }
    }

    /// Returns the CANopen-specific identity only for mapped PDO objects.
    #[must_use]
    pub fn as_canopen(&self) -> Option<&frame_source::CanopenSignalKey> {
        match self {
            Self::Canopen(key) => Some(key),
            Self::Dbc(_) | Self::Xcp(_) | Self::External(_) | Self::Computed(_) | Self::Uds(_) => {
                None
            }
        }
    }

    /// Returns the identity of a computed signal only for those.
    #[must_use]
    pub fn as_computed(&self) -> Option<&ComputedSignalKey> {
        match self {
            Self::Computed(key) => Some(key),
            Self::Dbc(_) | Self::Xcp(_) | Self::Canopen(_) | Self::External(_) | Self::Uds(_) => {
                None
            }
        }
    }

    /// Returns the DBC resource identity, if applicable.
    #[must_use]
    pub fn dbc_source(&self) -> Option<DbcSourceId> {
        self.as_dbc().map(|key| key.dbc)
    }

    /// Human-readable object name, not a unique identifier.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Dbc(key) => &key.signal,
            Self::Xcp(key) => key.name(),
            Self::Canopen(key) => &key.signal().name,
            Self::External(key) => &key.object,
            Self::Computed(key) => &key.id,
            Self::Uds(key) => &key.field,
        }
    }

    /// Human-readable provider/resource label, not a unique identifier.
    #[must_use]
    pub fn source_label(&self) -> String {
        match self {
            Self::Dbc(key) => format!("DBC #{}", key.dbc.get()),
            Self::Xcp(key) => key.source_label(),
            Self::Canopen(key) => key.source_label(),
            Self::External(key) => format!("{} / {}", key.provider, key.resource),
            Self::Computed(_) => "Computed".to_owned(),
            Self::Uds(key) => format!("UDS {} · 0x{:04X}", key.ecu, key.did),
        }
    }
}

/// Process-local identity of one opened offline recording, never persisted.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ReplaySessionId(u64);

impl ReplaySessionId {
    /// Allocates a distinct offline session without opening hardware.
    ///
    /// Exhaustion fails closed rather than reusing a previous identity.
    #[must_use]
    pub fn allocate() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()
            .map(Self)
    }
}

/// Acquisition owner; replay never fabricates a live service session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MeasurementSessionId {
    /// A service-owned live capture session and project instance.
    Live(SessionHandle),
    /// A distinct offline recording session.
    Replay(ReplaySessionId),
    /// Local diagnostic session, including simulated ECUs without a live capture.
    Diagnostics(u64),
}

/// Concrete acquisition identity within a live or offline session.
///
/// The session includes the owning project instance and capture generation.
/// Artifact and data generations are assigned by the trusted provider; a
/// catalog change or discontinuity must not reuse a retired generation.
/// This identity is neither an authorization token nor a persisted binding.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MeasurementSourceId {
    /// Live service session or independently opened offline session.
    pub session: MeasurementSessionId,
    /// Runtime acquisition source.
    pub source: SourceId,
    /// Channel within the acquisition source.
    pub channel: ChannelId,
    /// Distinct lease for an independently reconnecting provider within
    /// the capture session. Passive DBC uses the capture session itself.
    pub acquisition_lease: Option<u64>,
    /// Provider-owned artifact or description revision.
    pub artifact_revision: u64,
    /// Provider-owned data epoch within the session.
    pub data_generation: u64,
}

/// Fully qualified measurement identity, separate from a selection key.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MeasurementKey {
    /// Concrete acquisition context.
    pub source: MeasurementSourceId,
    /// Provider-qualified object.
    pub object: MeasurementObjectKey,
}

/// Inline scalar value. Integer precision is retained until explicit conversion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MeasurementScalar {
    /// Signed integer.
    Signed(i64),
    /// Unsigned integer.
    Unsigned(u64),
    /// Floating-point value.
    Float(f64),
    /// Original binary32 bit pattern (including NaN payload and signed zero).
    Float32Bits(u32),
    /// Original binary64 bit pattern.
    Float64Bits(u64),
    /// Canonical target boolean.
    Bool(bool),
}

impl MeasurementScalar {
    /// Explicit potentially lossy conversion for numerical display/plotting.
    #[must_use]
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Signed(value) => value as f64,
            Self::Unsigned(value) => value as f64,
            Self::Float(value) => value,
            Self::Float32Bits(bits) => f64::from(f32::from_bits(bits)),
            Self::Float64Bits(bits) => f64::from_bits(bits),
            Self::Bool(value) => f64::from(u8::from(value)),
        }
    }

    /// Integer value-table key, if representable without loss.
    #[must_use]
    pub fn integer_key(self) -> Option<i64> {
        match self {
            Self::Signed(value) => Some(value),
            Self::Unsigned(value) => i64::try_from(value).ok(),
            Self::Bool(value) => Some(value.into()),
            Self::Float(_) | Self::Float32Bits(_) | Self::Float64Bits(_) => None,
        }
    }
}

impl From<DbcSignalRaw> for MeasurementScalar {
    fn from(raw: DbcSignalRaw) -> Self {
        match raw {
            DbcSignalRaw::Integer(DbcRawValue::Signed(value)) => Self::Signed(value),
            DbcSignalRaw::Integer(DbcRawValue::Unsigned(value)) => Self::Unsigned(value),
            DbcSignalRaw::Float(value) => Self::Float(value),
        }
    }
}

impl From<RawValue> for MeasurementScalar {
    fn from(raw: RawValue) -> Self {
        match raw {
            RawValue::Unsigned(value) => Self::Unsigned(value),
            RawValue::Signed(value) => Self::Signed(value),
            RawValue::Float32Bits(bits) => Self::Float32Bits(bits),
            RawValue::Float64Bits(bits) => Self::Float64Bits(bits),
            RawValue::Bool(value) => Self::Bool(value),
        }
    }
}

/// A typed reading, or an explicit quality state without a new value.
///
/// Clock correlation quality is orthogonal and remains in the timestamp.
/// Stale/unavailable/gap states do not manufacture a fresh reading; a cache
/// may retain a separate last valid observation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MeasurementReading {
    /// A successfully decoded reading.
    Valid {
        /// Source value before conversion, if supplied by the provider.
        raw: Option<MeasurementScalar>,
        /// Converted physical or logical value.
        physical: MeasurementScalar,
    },
    /// Decoding or value validation failed.
    Invalid,
    /// The raw value was decoded, but its physical conversion is invalid.
    InvalidRaw(MeasurementScalar),
    /// Expected update did not arrive within its configured freshness policy.
    Stale,
    /// The provider or object is unavailable.
    Unavailable,
    /// A discontinuity or known sample loss.
    Gap,
}

impl MeasurementReading {
    /// Creates a successful DBC scalar reading without losing raw precision.
    #[must_use]
    pub fn dbc(raw: DbcSignalRaw, physical: f64) -> Self {
        Self::Valid {
            raw: Some(raw.into()),
            physical: MeasurementScalar::Float(physical),
        }
    }

    /// The original typed raw value, if this reading contains one.
    #[must_use]
    pub fn raw(self) -> Option<MeasurementScalar> {
        match self {
            Self::Valid { raw, .. } => raw,
            Self::InvalidRaw(raw) => Some(raw),
            _ => None,
        }
    }

    /// The physical value, if this reading contains one.
    #[must_use]
    pub fn physical(self) -> Option<MeasurementScalar> {
        match self {
            Self::Valid { physical, .. } => Some(physical),
            _ => None,
        }
    }
}

/// Provenance of a negotiated XCP DAQ field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XcpDaqOrigin {
    /// Actual DAQ list number.
    pub list: u16,
    /// ODT ordinal in the acknowledged layout.
    pub odt: usize,
    /// ECU event channel.
    pub event: u16,
    /// Plan-local signal identity, never an address or persistent selector.
    pub signal: u64,
    /// Raw, potentially wrapping ECU timestamp; not correlated to host time.
    pub ecu_timestamp: Option<EcuTimestamp>,
}

/// Exact source observation facts, distinct from a projected plot time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SampleProvenance {
    /// DBC decoding from a CAN/CAN FD observation.
    CanFrame {
        /// Source-local sequence identity.
        event_id: RawEventId,
        /// Original logical channel.
        channel: ChannelId,
        /// Typed CAN message identifier.
        message: CanId,
        /// Original receive/transmit direction.
        direction: EventDirection,
    },
    /// DBC decoding from a message of several CAN frames (J1939-21).
    J1939Transfer {
        /// Source-local sequence identity of the last frame.
        event_id: RawEventId,
        /// Original logical channel.
        channel: ChannelId,
        /// Identifier that names the message with its sender and destination.
        /// No frame carried it.
        message: CanId,
        /// Direction of the last frame.
        direction: EventDirection,
    },
    /// XCP DAQ data from a validated received DTO.
    XcpDaq {
        /// Original captured event.
        event_id: RawEventId,
        /// Original logical channel.
        channel: ChannelId,
        /// Original slave response CAN ID.
        message: CanId,
        /// Validated DAQ field and independent ECU clock facts.
        origin: XcpDaqOrigin,
    },
    /// XCP value read with SHORT_UPLOAD (polling) from a validated response.
    /// The timestamp is the arrival of the response, not an ECU sample time.
    XcpPoll {
        /// Original captured event of the response.
        event_id: RawEventId,
        /// Original logical channel.
        channel: ChannelId,
        /// Original slave response CAN ID.
        message: CanId,
        /// Plan-local signal identity, never an address or persistent selector.
        signal: u64,
    },
    /// Host receipt of a completed diagnostic exchange, not an ECU sample clock.
    Uds {
        /// Runtime diagnostic source.
        source: SourceId,
        /// Provider-local channel.
        channel: ChannelId,
        /// Requested DID.
        did: u16,
    },
    /// Passive external measurement observation, not a fabricated CAN event.
    External {
        source: SourceId,
        channel: ChannelId,
        object_id: u32,
        sequence: u64,
        /// Declared provider uncertainty; not a verified cross-clock mapping.
        uncertainty_ns: Option<u64>,
    },
    /// Result of a formula, with the origin of the input sample that caused it.
    Computed {
        /// Source of that sample.
        source: SourceId,
        /// Its logical channel.
        channel: ChannelId,
        /// Its captured event, if it came from the bus.
        event_id: Option<RawEventId>,
    },
}

impl SampleProvenance {
    /// Exact raw event reference for CAN-derived observations.
    #[must_use]
    pub fn can_event_id(self) -> Option<RawEventId> {
        match self {
            Self::CanFrame { event_id, .. }
            | Self::J1939Transfer { event_id, .. }
            | Self::XcpDaq { event_id, .. }
            | Self::XcpPoll { event_id, .. } => Some(event_id),
            Self::External { .. } | Self::Uds { .. } => None,
            Self::Computed { event_id, .. } => event_id,
        }
    }
}

/// Typed observation payload, stored inline without duplicating a series key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeasurementObservation {
    /// Original timestamp, including clock domain, resolution and quality.
    pub timestamp: EventTimestamp,
    /// Provider-reported clock error bound. None carries no synchronization guarantee.
    pub uncertainty_ns: Option<u64>,
    /// Source provenance.
    pub provenance: SampleProvenance,
    /// Reading and value quality.
    pub reading: MeasurementReading,
}

impl MeasurementObservation {
    /// Preserves the original CAN observation facts while deriving a reading.
    #[must_use]
    pub fn from_frame(event: &Observed<CanFrame>, reading: MeasurementReading) -> Self {
        Self {
            timestamp: event.timestamp,
            uncertainty_ns: None,
            provenance: SampleProvenance::CanFrame {
                event_id: event.id,
                channel: event.channel,
                message: event.value.id(),
                direction: event.direction,
            },
            reading,
        }
    }

    /// A reading of the J1939 message `message` that `last` completed.
    #[must_use]
    pub fn from_transfer(
        last: &Observed<CanFrame>,
        message: CanId,
        reading: MeasurementReading,
    ) -> Self {
        Self {
            timestamp: last.timestamp,
            uncertainty_ns: None,
            provenance: SampleProvenance::J1939Transfer {
                event_id: last.id,
                channel: last.channel,
                message,
                direction: last.direction,
            },
            reading,
        }
    }
}

/// A borrowed, qualified observation; no per-sample key allocation.
///
/// Construction checks the acquisition context supplied by the producer and
/// the observation's source facts. The service must still validate liveness
/// and retire scopes; a matching identity does not authorize hardware access.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeasurementSample<'a> {
    key: &'a MeasurementKey,
    observation: &'a MeasurementObservation,
}

impl<'a> MeasurementSample<'a> {
    /// Binds an observation only to its matching source generation and object.
    #[must_use]
    pub fn bind(
        key: &'a MeasurementKey,
        observed_key: &MeasurementKey,
        observation: &'a MeasurementObservation,
    ) -> Option<Self> {
        if key != observed_key {
            return None;
        }
        let observed_source = observed_key.source;
        let matches = match (&key.object, observation.provenance) {
            (
                MeasurementObjectKey::Dbc(object),
                SampleProvenance::CanFrame {
                    event_id,
                    channel,
                    message,
                    ..
                }
                | SampleProvenance::J1939Transfer {
                    event_id,
                    channel,
                    message,
                    ..
                },
            ) => {
                event_id.source == observed_source.source
                    && channel == observed_source.channel
                    && message == object.message
            }
            // The COB-ID is device configuration rather than identity. The
            // artifact revision fences a layout with another COB-ID.
            (
                MeasurementObjectKey::Canopen(object),
                SampleProvenance::CanFrame {
                    event_id, channel, ..
                },
            ) => {
                event_id.source == observed_source.source
                    && channel == observed_source.channel
                    && channel == object.channel()
            }
            (
                MeasurementObjectKey::Xcp(object),
                SampleProvenance::XcpDaq {
                    event_id,
                    channel,
                    message,
                    ..
                }
                | SampleProvenance::XcpPoll {
                    event_id,
                    channel,
                    message,
                    ..
                },
            ) => {
                event_id.source == observed_source.source
                    && channel == observed_source.channel
                    && channel == object.channel()
                    && message == object.response_id()
            }
            (
                MeasurementObjectKey::External(object),
                SampleProvenance::External {
                    source,
                    channel,
                    object_id,
                    ..
                },
            ) => {
                source == observed_source.source
                    && channel == observed_source.channel
                    && object_id == object.wire_id
            }
            (
                MeasurementObjectKey::Uds(object),
                SampleProvenance::Uds {
                    source,
                    channel,
                    did,
                },
            ) => {
                source == observed_source.source
                    && channel == observed_source.channel
                    && did == object.did
                    && matches!(
                        observed_source.session,
                        MeasurementSessionId::Diagnostics(_)
                    )
            }
            // The inputs may come from several sources.
            (MeasurementObjectKey::Computed(_), SampleProvenance::Computed { .. }) => true,
            _ => false,
        };
        matches.then_some(Self { key, observation })
    }

    /// Qualified identity of this sample.
    #[must_use]
    pub fn key(self) -> &'a MeasurementKey {
        self.key
    }

    /// Original typed observation.
    #[must_use]
    pub fn observation(self) -> &'a MeasurementObservation {
        self.observation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use crate::{
        app_service::{
            AppService, Command, Origin, Permission, ProjectHandle, Reply, Scope, SERVICE_VERSION,
        },
        can::CanFrameFlags,
        ingest::{BatchBudget, IngestConfig},
        session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        },
        time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
    };
    use std::time::{Duration, Instant};

    fn service() -> AppService {
        AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        )
    }

    fn start(host: &mut AppService, project: ProjectHandle) -> SessionHandle {
        let client = host
            .connect(
                project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
        let Reply::Started(session) = host
            .dispatch(
                client,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("expected virtual capture session");
        };
        session
    }

    fn frame() -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: 42,
            },
            channel: ChannelId::new(2),
            timestamp: EventTimestamp::new(
                1234,
                ClockDomainId::new(3),
                TimestampResolution::new(1000, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
            .unwrap(),
        }
    }

    #[test]
    fn qualified_samples_reject_foreign_project_session_and_provider_generations() {
        let mut host = service();
        let project = host.open_project(&[SourceId::new(1)]).unwrap();
        let session = start(&mut host, project);
        let event = frame();
        let key = MeasurementKey {
            source: MeasurementSourceId {
                session: MeasurementSessionId::Live(session),
                source: event.id.source,
                channel: event.channel,
                acquisition_lease: None,
                artifact_revision: 10,
                data_generation: 20,
            },
            object: MeasurementObjectKey::dbc(
                DbcSourceId::new(1),
                event.value.id(),
                "Speed".into(),
            ),
        };
        let reading =
            MeasurementReading::dbc(DbcSignalRaw::Integer(DbcRawValue::Unsigned(u64::MAX)), 12.5);
        let observation = MeasurementObservation::from_frame(&event, reading);
        let sample = MeasurementSample::bind(&key, &key, &observation).unwrap();
        assert_eq!(sample.key(), &key);
        assert_eq!(sample.observation(), &observation);
        assert_eq!(observation.timestamp, event.timestamp);
        assert_eq!(observation.provenance.can_event_id(), Some(event.id));
        assert_eq!(reading.raw(), Some(MeasurementScalar::Unsigned(u64::MAX)));
        assert_eq!(reading.physical(), Some(MeasurementScalar::Float(12.5)));
        assert_eq!(reading.raw().unwrap().integer_key(), None);
        assert_eq!(MeasurementScalar::Bool(true).integer_key(), Some(1));

        let mut foreign = key.clone();
        foreign.source.data_generation += 1;
        assert!(MeasurementSample::bind(&key, &foreign, &observation).is_none());
        foreign = key.clone();
        foreign.source.artifact_revision += 1;
        assert!(MeasurementSample::bind(&key, &foreign, &observation).is_none());
        foreign = key.clone();
        foreign.object =
            MeasurementObjectKey::dbc(DbcSourceId::new(2), event.value.id(), "Speed".into());
        assert!(MeasurementSample::bind(&key, &foreign, &observation).is_none());

        host.stop_capture(session).unwrap();
        let restarted = start(&mut host, project);
        assert_eq!(restarted.project(), session.project());
        assert_ne!(restarted.generation(), session.generation());
        foreign = key.clone();
        foreign.source.session = MeasurementSessionId::Live(restarted);
        assert!(MeasurementSample::bind(&key, &foreign, &observation).is_none());

        // Reopening the same logical source in another project cannot alias
        // the previous project/session, even if the remaining IDs are equal.
        host.close_project(project);
        let other_project = host.open_project(&[SourceId::new(1)]).unwrap();
        let other_session = start(&mut host, other_project);
        assert_ne!(other_session.project(), session.project());
        foreign = key.clone();
        foreign.source.session = MeasurementSessionId::Live(other_session);
        assert!(MeasurementSample::bind(&key, &foreign, &observation).is_none());
        host.close_project(other_project);

        let mut wrong_event = event;
        wrong_event.channel = ChannelId::new(99);
        let wrong = MeasurementObservation::from_frame(&wrong_event, reading);
        assert!(MeasurementSample::bind(&key, &key, &wrong).is_none());
        wrong_event = event;
        wrong_event.id.source = SourceId::new(99);
        let wrong = MeasurementObservation::from_frame(&wrong_event, reading);
        assert!(MeasurementSample::bind(&key, &key, &wrong).is_none());
    }

    #[test]
    fn replay_sessions_never_reuse_the_same_identity() {
        let first = ReplaySessionId::allocate().unwrap();
        let second = ReplaySessionId::allocate().unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn quality_states_never_invent_raw_or_physical_values() {
        for reading in [
            MeasurementReading::Invalid,
            MeasurementReading::Stale,
            MeasurementReading::Unavailable,
            MeasurementReading::Gap,
        ] {
            assert_eq!(reading.raw(), None);
            assert_eq!(reading.physical(), None);
        }
        let event = frame();
        let observation = MeasurementObservation::from_frame(&event, MeasurementReading::Invalid);
        assert_eq!(observation.timestamp, event.timestamp);
        assert_eq!(observation.provenance.can_event_id(), Some(event.id));
    }

    #[test]
    fn dbc_identity_includes_resource_typed_message_and_signal() {
        let standard = CanId::standard(0x123).unwrap();
        let extended = CanId::extended(0x123).unwrap();
        let key = |dbc, message, signal: &str| {
            MeasurementObjectKey::dbc(DbcSourceId::new(dbc), message, signal.into())
        };
        let original = key(1, standard, "Speed");
        let keys = HashSet::from([
            original.clone(),
            key(2, standard, "Speed"),
            key(1, extended, "Speed"),
            key(1, CanId::standard(0x124).unwrap(), "Speed"),
            key(1, standard, "Other"),
            key(1, standard, "Speed"),
        ]);
        assert_eq!(keys.len(), 5);
        assert!(keys.contains(&original));
        assert_eq!(original.name(), "Speed");
        assert_eq!(original.source_label(), "DBC #1");
        assert_eq!(original.dbc_source(), Some(DbcSourceId::new(1)));
        assert_eq!(original.as_dbc().unwrap().message, standard);
    }
}
