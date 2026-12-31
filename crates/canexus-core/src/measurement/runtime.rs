//! Bounded decoded-signal store fed from live capture and offline replay.
//!
//! REQ-SIG-009 (value, raw, label, validity and source timestamp per sample),
//! REQ-DBC-002/003 (decoding through the DEV-035 priority catalog) and
//! REQ-ARCH-013 (decoding never runs on the UI or acquisition threads).
//!
//! Data flow: the capture worker or the replay worker hands frames to a
//! [`SignalFeed`], which copies them into a bounded queue without blocking and
//! returns immediately when no signal is selected. A dedicated decode thread
//! drains the queue and decodes only the *selected* signals into per-signal
//! ring buffers ([`Series`]). Every loss is counted explicitly:
//!
//! * queue full: [`Counters::queue_dropped_frames`]
//! * ring full, oldest sample overwritten: [`Counters::evicted_samples`]
//! * non-monotonic or foreign-clock frames: `out_of_order`, `clock_mismatch`
//! * signals that could not be decoded: `decode_errors` (stored as invalid)

use super::{
    service::{ConsumerId, ConsumerRequest, Limits, OverflowPolicy, RouteId, Service},
    subscriptions::{
        Capabilities, DeliveryMode, PlanError, Registry, Request, RequestedRate, SubscriptionId,
    },
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    app_service::SessionHandle,
    can::{CanFrame, CanId},
    dbc::{
        codec::DbcSignalOutcome,
        import::{DbcMessage, DbcSignal, DbcValueEntry},
        signal::DbcValueType,
        DbcCatalog, DbcSourceId,
    },
    event::{ChannelId, Observed, RawEventId},
    ingest::{SharedBatch, WeakBatch},
    measurement::{
        frame_source::{FrameSource, FrameSources, MAX_FRAME_SIGNALS, MAX_FRAME_SOURCES},
        history::{fair_capacity, HistorySample, LiveHistory, PushOutcome, DEFAULT_HISTORY_BYTES},
        xcp::{XcpAcquisition, XcpBatch, XcpSignalKey},
        MeasurementKey, MeasurementObjectKey as SignalKey, MeasurementObservation,
        MeasurementReading, MeasurementSample, MeasurementScalar, MeasurementSessionId,
        MeasurementSourceId, ReplaySessionId, SampleProvenance,
    },
    time::{ClockDomainId, EventTimestamp},
    SourceId,
};

pub mod catalog;
pub mod computed;
pub mod script;
mod transfers;
mod uds;
pub mod watch;
use catalog::{build_catalog, DbcSet, FrameMatch};
use computed::{ComputedSet, Held};
use script::ScriptSample;

/// Samples retained per signal; older samples are overwritten and counted.
pub const SAMPLE_CAPACITY: usize = 16_384;
/// Simultaneous logical objects admitted by this decoder context.
pub const MAX_OBJECTS: usize = 1024;
/// Default decode queue entries before a capture sizes it from its
/// retained history (DEV-DEC-050). Storage grows only while the decoder
/// lags and is released again once it catches up.
pub const QUEUE_CHUNKS: usize = 4096;
/// Upper bound on decode queue entries, whatever the RAM profile.
pub const MAX_QUEUE_CHUNKS: usize = 1 << 21;
/// Queue storage kept after the decoder has caught up.
const IDLE_QUEUE_CAPACITY: usize = 256;
/// Maximum retained frame payload per decoder queue slot.
pub const FRAMES_PER_CHUNK: usize = 512;
/// Maximum typed observations in one existing provider handoff.
pub const XCP_PER_CHUNK: usize = 4096;
/// Dynamic strings and value table storage per selection or bus series.
/// XCP logical selectors have independent artifact and selector bounds.
pub const METADATA_BYTES: usize = 64 * 1024;
/// Limit the decoder's derived lookup tables independently of bus cardinality.
const CACHED_CATALOGS: usize = 32;
/// `Sample::label` of a sample without value-table label.
pub const NO_LABEL: u32 = u32::MAX;

/// Which acquisition path currently feeds the store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeedOrigin {
    /// Live capture.
    Live = 0,
    /// Offline replay.
    Replay = 1,
}

/// A typed observation projected onto the current plot timeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// Original timestamp, source provenance and typed reading.
    pub observation: MeasurementObservation,
    /// Seconds on the current plot timeline.
    pub t: f64,
    /// Index into the series' value table, or [`NO_LABEL`].
    pub label: u32,
}

impl Sample {
    /// Exact CAN event reference, when provided by the source.
    #[must_use]
    pub fn event_id(&self) -> Option<RawEventId> {
        self.observation.provenance.can_event_id()
    }

    /// Physical value projected to a plot scalar; missing readings use NaN.
    #[must_use]
    pub fn value(&self) -> f64 {
        self.observation
            .reading
            .physical()
            .map_or(f64::NAN, MeasurementScalar::as_f64)
    }

    /// Whether this observation contains a successfully decoded reading.
    #[must_use]
    pub fn valid(&self) -> bool {
        matches!(self.observation.reading, MeasurementReading::Valid { .. })
    }

    /// Displays the exact raw reading, if available.
    #[must_use]
    pub fn raw_display(&self) -> String {
        match self.observation.reading.raw() {
            Some(MeasurementScalar::Signed(value)) => value.to_string(),
            Some(MeasurementScalar::Unsigned(value)) => format!("{value} (0x{value:X})"),
            Some(MeasurementScalar::Float(value)) => value.to_string(),
            Some(MeasurementScalar::Float32Bits(bits)) => f32::from_bits(bits).to_string(),
            Some(MeasurementScalar::Float64Bits(bits)) => f64::from_bits(bits).to_string(),
            Some(MeasurementScalar::Bool(value)) => value.to_string(),
            None => String::new(),
        }
    }
}

impl HistorySample for Sample {
    fn time(&self) -> f64 {
        self.t
    }

    fn is_valid(&self) -> bool {
        self.valid()
    }
}

/// Static description of a selected signal.
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesMeta {
    /// Identity.
    pub key: SignalKey,
    /// Name of the owning message.
    pub message_name: String,
    /// Physical unit from the DBC.
    pub unit: String,
    /// Value table sorted by raw value.
    pub labels: Vec<DbcValueEntry>,
    /// Palette slot used by the plot legend.
    pub color: usize,
}

impl SeriesMeta {
    /// Checks the allocation retained by this selection before cloning it
    /// into any observed bus series. Count spare capacity as well as length.
    #[must_use]
    pub fn fits_budget(&self) -> bool {
        let bytes = self
            .message_name
            .capacity()
            .saturating_add(self.unit.capacity())
            .saturating_add(self.key.as_uds().map_or(0, |key| {
                [&key.ecu, &key.source, &key.field, &key.unit, &key.layout]
                    .into_iter()
                    .fold(0usize, |n, s| n.saturating_add(s.capacity()))
            }))
            .saturating_add(self.key.as_dbc().map_or(0, |dbc| dbc.signal.capacity()))
            .saturating_add(
                self.key
                    .as_canopen()
                    .map_or(0, |canopen| canopen.retained_bytes()),
            )
            .saturating_add(
                self.key
                    .as_computed()
                    .map_or(0, |computed| computed.id.capacity()),
            )
            .saturating_add(
                self.labels
                    .capacity()
                    .saturating_mul(std::mem::size_of::<DbcValueEntry>()),
            );
        self.labels.iter().fold(bytes, |bytes, label| {
            bytes.saturating_add(label.label.capacity())
        }) <= METADATA_BYTES
    }

    /// Builds metadata from DBC definitions.
    #[must_use]
    pub fn new(dbc: u64, message: CanId, message_def: &DbcMessage, signal: &DbcSignal) -> Self {
        Self {
            key: SignalKey::dbc(DbcSourceId::new(dbc), message, signal.name.clone()),
            message_name: message_def.name.clone(),
            unit: signal.unit.clone(),
            labels: signal.value_table.clone(),
            color: 0,
        }
    }
}

/// Bounded time series of one signal.
#[derive(Debug)]
pub struct Series {
    /// Static description.
    pub meta: SeriesMeta,
    /// Source and channel the samples were observed on.
    pub bus: Bus,
    key: Option<MeasurementKey>,
    // The series itself owns the qualified key. Use a compact local slot
    // inside this shard so fan-out never duplicates catalog strings.
    delivery: Service<(), ConsumerId, Sample>,
    route: RouteId,
    started: Instant,
    /// Input frames were lost since the last stored sample: the next one is
    /// preceded by an explicit gap marker (ADR-008 acceptance case 11).
    gap_pending: bool,
    /// Different for every series of a store.
    serial: u64,
    /// See [`super::xcp::XcpSignalDescriptor::meaning`].
    meaning: Option<u64>,
    /// Gap markers of an XCP measurement that began again.
    restarts: u64,
    /// Only of a computed signal: what it has taken from its inputs.
    held: Vec<Held>,
}

impl Series {
    /// Creates an empty ring of `capacity` samples (at least one).
    #[must_use]
    fn new(
        meta: SeriesMeta,
        bus: Bus,
        capacity: usize,
        key: Option<MeasurementKey>,
        views: &ViewRegistry,
    ) -> Option<Self> {
        let slot = std::mem::size_of::<Sample>();
        let mut delivery = Service::new(Limits {
            max_acquisitions: 1,
            max_subscriptions: MAX_VIEW_OWNERS,
            history_bytes: (capacity + 1) * slot,
            history_per_series: capacity,
            delivery_bytes: MAX_VIEW_OWNERS * slot,
            every_sample_capacity: 1,
        })?;
        let route = Self::bind_views(&mut delivery, &meta.key, views).ok()?;
        Some(Self {
            meta,
            bus,
            key,
            delivery,
            route,
            started: Instant::now(),
            gap_pending: false,
            serial: 0,
            meaning: None,
            restarts: 0,
            held: Vec::new(),
        })
    }

    fn bind_views(
        delivery: &mut Service<(), ConsumerId, Sample>,
        key: &SignalKey,
        views: &ViewRegistry,
    ) -> Result<RouteId, PlanError> {
        let passive = |owner, mode| ConsumerRequest {
            request: Request {
                owner,
                key: (),
                rate: RequestedRate::Passive,
                delivery: mode,
                delivery_hz: None,
            },
            overflow: OverflowPolicy::ReportGap,
        };
        let mut requests: Vec<_> = views
            .subscriptions()
            .iter()
            .filter(|s| &s.request.key == key)
            .map(|s| passive(s.request.owner, s.request.delivery))
            .collect();
        if requests.is_empty() {
            requests.push(passive(ConsumerId::Other(0), DeliveryMode::History));
        }
        delivery.replace(requests, |_| Some(Capabilities::passive()), |_| true)?;
        delivery
            .route(delivery.registry().subscriptions()[0].id)
            .ok_or(PlanError::Unavailable)
    }

    fn history(&self) -> &LiveHistory<Sample> {
        self.delivery
            .history(self.route)
            .expect("bound passive route")
    }

    /// Resolved view subscriptions, independent of the physical source.
    pub fn subscribers(&self) -> &[super::subscriptions::Subscription<(), ConsumerId>] {
        self.delivery.registry().subscriptions()
    }

    /// Coalescing and delivery counters for this resolved source.
    pub fn delivery_status(&self, id: SubscriptionId) -> Option<super::service::DeliveryStatus> {
        self.delivery.delivery_status(id)
    }

    /// The qualified identity assigned by the active acquisition owner.
    #[must_use]
    pub fn measurement_key(&self) -> Option<&MeasurementKey> {
        self.key.as_ref()
    }

    /// Appends a sample, keeping the ring bounded and time-ordered.
    pub fn push(&mut self, sample: Sample) -> PushOutcome {
        let ns = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.delivery
            .admit(self.route, &(), sample, ns)
            .expect("bound passive route")
    }

    /// Independent most recent sample, valid or not.
    #[must_use]
    pub fn latest(&self) -> Option<&Sample> {
        self.history().latest()
    }

    /// Samples evicted from this series, not capture loss.
    #[must_use]
    pub fn evicted(&self) -> u64 {
        self.history().evicted()
    }

    /// Invalid samples admitted so far. The gap where an XCP measurement
    /// began again is not one of them: nothing was lost.
    #[must_use]
    pub fn invalid(&self) -> u64 {
        self.history().invalid().saturating_sub(self.restarts)
    }

    /// Retained samples in time order.
    #[must_use]
    pub fn samples(&self) -> &VecDeque<Sample> {
        self.history().samples()
    }

    /// Number of retained samples.
    #[allow(clippy::len_without_is_empty)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples().len()
    }

    /// Oldest and newest retained sample time.
    #[must_use]
    pub fn time_range(&self) -> Option<(f64, f64)> {
        self.history().time_range()
    }

    /// Last sample at or before `t` (zero-order hold).
    #[must_use]
    pub fn sample_at(&self, t: f64) -> Option<&Sample> {
        self.history().sample_at(t)
    }

    /// Value-table label of a sample.
    #[must_use]
    pub fn label_of(&self, sample: &Sample) -> Option<&str> {
        self.meta
            .labels
            .get(usize::try_from(sample.label).ok()?)
            .map(|entry| entry.label.as_str())
    }
}

/// Freshness of a signal value (REQ-SIG-009).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freshness {
    /// Nothing decoded yet.
    NoData,
    /// Updated within the stale threshold.
    Fresh,
    /// Not updated for longer than the threshold.
    Stale,
    /// A selected provider or acquisition is not currently available.
    Unavailable,
}

/// Classifies a value by its age in data time.
#[must_use]
pub fn classify(age_s: Option<f64>, stale_after_s: f64) -> Freshness {
    match age_s {
        None => Freshness::NoData,
        Some(age) if age > stale_after_s => Freshness::Stale,
        Some(_) => Freshness::Fresh,
    }
}

/// Loss and activity counters; all monotonic until the next reset.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counters {
    /// Decoded observations rejected by the qualified source check.
    pub foreign_samples: u64,
    /// Typed samples lost in the provider handoff before the decoder queue.
    pub provider_dropped_samples: u64,
    /// Typed samples dropped because the common decode queue was full.
    pub queue_dropped_samples: u64,
    /// Samples stored.
    pub decoded_samples: u64,
    /// Samples overwritten because a ring was full.
    pub evicted_samples: u64,
    /// Signals that failed to decode (stored as invalid).
    pub decode_errors: u64,
    /// Frames older than the epoch start or than the last stored sample.
    pub out_of_order: u64,
    /// Frames from another clock domain than the epoch's.
    pub clock_mismatch: u64,
    /// Frames without a convertible timestamp.
    pub untimed: u64,
    /// Frames dropped because the decode queue was full.
    pub queue_dropped_frames: u64,
    /// Samples skipped because [`MAX_SERIES`] was reached.
    pub series_limit: u64,
    /// Input discontinuities (lost frames before the decoder), each marked
    /// with a gap in the affected DBC series.
    pub discontinuities: u64,
    /// Live frames whose batch the retained history had already released
    /// when the decoder reached it (DEV-DEC-050).
    pub retention_lost_frames: u64,
}

/// Why a signal could not be selected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectError {
    /// Already selected.
    Duplicate,
    /// Object count or metadata budget exceeded.
    LimitReached,
}

/// Bus a series was observed on: capture source and channel.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Bus {
    /// Runtime source identifier.
    pub source: u64,
    /// Channel local to that source.
    pub channel: u32,
}

impl Bus {
    // Diagnostic responses can span multiple frames or be simulated locally.
    // The full ECU route belongs to the field key, not a guessed CAN channel.
    const UDS: Self = Self {
        source: u64::MAX,
        channel: u32::MAX,
    };

    /// Short label such as `CAN 1 (source 1)` for channel 0 of source 1.
    #[must_use]
    pub fn label(self) -> String {
        if self == Self::UDS {
            return "UDS".into();
        }
        let channel = catalog::ChannelScope::Channel(self.channel).label();
        format!("{channel} (source {})", self.source)
    }
}

/// Upper bound on series (selected signals times observed buses).
pub const MAX_SERIES: usize = 2048;

/// Per-series passive owner quota. Other service contexts have their own limits.
const MAX_VIEW_OWNERS: usize = 256;
type ViewRegistry = Registry<SignalKey, ConsumerId>;

/// The lowest palette slot that is not in `used`.
fn free_color(used: impl Iterator<Item = usize>) -> usize {
    let used: HashSet<usize> = used.collect();
    (0..=used.len())
        .find(|slot| !used.contains(slot))
        .unwrap_or(0)
}

/// Where the signals of the current XCP acquisition go, so that no sample
/// searches the selection. Positions are valid for one store revision.
#[derive(Debug, Default)]
struct XcpTargets {
    revision: Option<u64>,
    /// Selection position per descriptor; `None` if nothing shows it.
    selection: Vec<Option<usize>>,
    /// Series of the last sample per descriptor; checked before use.
    series: Vec<usize>,
}

/// Most clocks followed on an axis of the caller; frames of others have no
/// known time.
const MAX_TIMELINES: usize = 64;

/// Largest change of the offset between a clock and the axis. Beyond it, as in
/// a file joined from several, the offset does not hold for every frame.
const TIMELINE_TOLERANCE_NS: i128 = 1_000_000;

/// Relation of the clock of a channel to the axis of the caller.
#[derive(Debug)]
struct TimelineClock {
    channel: ChannelId,
    domain: ClockDomainId,
    /// Axis minus clock; `None` once it changed.
    offset_ns: Option<i128>,
}

impl TimelineClock {
    fn is_of(&self, event: &Observed<CanFrame>) -> bool {
        self.channel == event.channel && self.domain == event.timestamp.domain
    }
}

/// Mutable store contents guarded by the hub's mutex.
///
/// The *selection* names signals (DBC, message, name). A series is created
/// lazily for every `(source, channel)` on which a selected signal is
/// observed, so frames of different channels never interleave
/// (REQ-DBC-008).
#[derive(Debug)]
pub struct StoreState {
    views: ViewRegistry,
    /// The first `visible` ones are chosen by views, the others are inputs of
    /// computed signals.
    selection: Vec<SeriesMeta>,
    visible: usize,
    computed: Arc<ComputedSet>,
    /// Changes with every accepted replacement of `computed`.
    computed_revision: u64,
    /// Kept inputs may allow values that were not computed yet.
    computed_open: bool,
    /// Computed signals a running script sets.
    script_signals: Vec<SignalKey>,
    series: Vec<Series>,
    /// Series created so far.
    serials: u64,
    capacity: usize,
    history_bytes: usize,
    counters: Counters,
    origin: Option<(ClockDomainId, u64)>,
    /// Clocks of the frames on an axis given by the caller.
    timelines: Vec<TimelineClock>,
    newest_t: Option<f64>,
    /// Timestamp of the last sample or frame, for its clock.
    newest_stamp: Option<EventTimestamp>,
    /// Like `newest_t`, but of frames only.
    newest_frame_t: Option<f64>,
    last_frame: Option<Instant>,
    diagnostics: Option<uds::Session>,
    revision: u64,
    data_generation: u64,
    /// Signals selected so far; unlike `revision` it ignores removed ones.
    added: u64,
    artifact_revision: u64,
    session: Option<MeasurementSessionId>,
    xcp: Option<Arc<XcpAcquisition>>,
    xcp_targets: XcpTargets,
    dbc: Arc<DbcSet>,
    frame_sources: FrameSources,
    /// Position in `frame_sources` of every described signal.
    frame_index: HashMap<SignalKey, usize>,
    /// Changes with every accepted replacement of `frame_sources`.
    frame_revision: u64,
    watches: Vec<watch::Watch>,
    watch_ids: u64,
    /// The producer whose input was processed last.
    feeder: Option<u64>,
}

impl StoreState {
    /// Creates an empty store with `capacity` samples per series.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self::with_budget(capacity, DEFAULT_HISTORY_BYTES).expect("default history budget")
    }

    /// Reject budgets unable to retain one latest and one historical
    /// value per admitted bus series before starting any acquisition.
    pub fn with_budget(capacity: usize, history_bytes: usize) -> Option<Self> {
        fair_capacity::<Sample>(history_bytes, MAX_SERIES, capacity)?;
        if history_bytes > isize::MAX as usize {
            return None;
        }
        Some(Self {
            views: Registry::new(4096, MAX_OBJECTS),
            selection: Vec::new(),
            visible: 0,
            computed: Arc::default(),
            computed_revision: 0,
            computed_open: false,
            script_signals: Vec::new(),
            series: Vec::new(),
            serials: 0,
            capacity: capacity.clamp(1, SAMPLE_CAPACITY),
            history_bytes,
            counters: Counters::default(),
            origin: None,
            timelines: Vec::new(),
            newest_t: None,
            newest_stamp: None,
            newest_frame_t: None,
            last_frame: None,
            diagnostics: None,
            revision: 0,
            data_generation: 0,
            added: 0,
            artifact_revision: 0,
            session: None,
            xcp: None,
            xcp_targets: XcpTargets::default(),
            dbc: Arc::new(Vec::new()),
            frame_sources: Arc::new([]),
            frame_index: HashMap::new(),
            frame_revision: 0,
            watches: Vec::new(),
            watch_ids: 0,
            feeder: None,
        })
    }

    /// Reconcile passive view demand before bus discovery. Validate the
    /// entire candidate before removing any previously visible timeline.
    pub fn replace_views(
        &mut self,
        requests: Vec<Request<SignalKey, ConsumerId>>,
        wanted: Vec<SeriesMeta>,
    ) -> Result<(), PlanError> {
        if wanted.len() > MAX_OBJECTS
            || requests.len() > 4096
            || wanted.iter().any(|m| !m.fits_budget())
        {
            return Err(PlanError::Capacity);
        }
        let mut counts = HashMap::new();
        for meta in &wanted {
            if counts.insert(&meta.key, 0usize).is_some() {
                return Err(PlanError::Duplicate);
            }
        }
        for r in &requests {
            if !matches!(r.owner, ConsumerId::Widget(_))
                || r.delivery == DeliveryMode::EverySample
                || r.delivery_hz.is_some()
            {
                return Err(PlanError::InvalidDelivery);
            }
            let count = counts.get_mut(&r.key).ok_or(PlanError::Unavailable)?;
            *count += 1;
            if *count > MAX_VIEW_OWNERS {
                return Err(PlanError::Capacity);
            }
        }
        if counts.values().any(|count| *count == 0) {
            return Err(PlanError::Unavailable);
        }
        self.views
            .replace(requests, |_| Some(Capabilities::passive()), |_| true)?;
        self.retain_visible(|key| counts.contains_key(key));
        for meta in wanted {
            if !self.is_selected(&meta.key) {
                self.add_visible(meta).map_err(|_| PlanError::Capacity)?;
            }
        }
        self.settle_inputs();
        for series in &mut self.series {
            series.route = Series::bind_views(&mut series.delivery, &series.meta.key, &self.views)?;
        }
        self.revision += 1;
        Ok(())
    }

    /// Check the acknowledged owner binding after a rejected replacement.
    pub fn view_contains(&self, owner: ConsumerId, key: &SignalKey) -> bool {
        self.views
            .subscriptions()
            .iter()
            .any(|binding| binding.request.owner == owner && &binding.request.key == key)
    }

    /// Release project view ownership before standalone bindings are restored.
    pub fn clear_views(&mut self) {
        self.views = Registry::new(4096, MAX_OBJECTS);
        self.selection.clear();
        self.visible = 0;
        self.series.clear();
        self.settle_inputs();
        self.revision += 1;
    }

    /// Keeps the views' signals that `keep` accepts. The caller settles the
    /// inputs of computed signals afterwards.
    fn retain_visible(&mut self, keep: impl Fn(&SignalKey) -> bool) {
        self.selection.truncate(self.visible);
        self.selection.retain(|meta| keep(&meta.key));
        self.visible = self.selection.len();
    }

    /// Consume a single view notification without removing shared history.
    pub fn take_view(&mut self, id: SubscriptionId, now_ns: u64) -> Option<Sample> {
        self.series
            .iter_mut()
            .find_map(|s| s.delivery.take(id, now_ns))
    }

    /// Observed series (selected signal x bus), in creation order.
    #[must_use]
    pub fn series(&self) -> &[Series] {
        &self.series
    }

    /// Unit of a signal in the current ECU measurement.
    #[must_use]
    pub fn xcp_unit(&self, key: &XcpSignalKey) -> Option<&str> {
        let descriptors = self.xcp.as_ref()?.descriptors();
        let descriptor = descriptors.iter().find(|found| found.key == *key)?;
        Some(&descriptor.unit)
    }

    /// Metadata from the existing verified XCP acquisition, never inferred
    /// from a Trace page or used to start a protocol session.
    #[must_use]
    pub fn xcp_catalog(&self) -> Vec<SeriesMeta> {
        self.xcp.as_ref().map_or_else(Vec::new, |acquisition| {
            acquisition
                .descriptors()
                .iter()
                .map(|descriptor| SeriesMeta {
                    key: descriptor.key.clone().into_object(),
                    message_name: "XCP".into(),
                    unit: descriptor.unit.clone(),
                    labels: descriptor.labels.clone(),
                    color: 0,
                })
                .collect()
        })
    }

    /// Whether this XCP acquisition can still deliver observations.
    #[must_use]
    pub fn xcp_active(&self) -> bool {
        self.xcp
            .as_ref()
            .is_some_and(|acquisition| acquisition.is_active())
    }

    /// Whether this object has a currently available provider. A saved XCP
    /// selection does not authorize or start a new acquisition.
    #[must_use]
    pub fn object_available(&self, key: &SignalKey) -> bool {
        if key.as_uds().is_some() {
            return self.series.iter().any(|series| &series.meta.key == key);
        }
        if key.as_canopen().is_some() {
            return self.frame_source(key).is_some();
        }
        if self.is_script(key) {
            return self.script_signals.contains(key);
        }
        if key.as_computed().is_some() {
            return self.computed_available(key);
        }
        key.as_xcp().is_none_or(|key| {
            self.xcp.as_ref().is_some_and(|acquisition| {
                acquisition.is_active()
                    && acquisition
                        .descriptors()
                        .iter()
                        .any(|entry| &entry.key == key)
            })
        })
    }

    /// The loaded frame source that describes `key`.
    fn frame_source(&self, key: &SignalKey) -> Option<&dyn FrameSource> {
        let position = *self.frame_index.get(key)?;
        self.frame_sources.get(position).map(AsRef::as_ref)
    }

    /// Signals described by the loaded frame sources, such as CANopen PDOs.
    #[must_use]
    pub fn frame_catalog(&self) -> Vec<SeriesMeta> {
        self.frame_sources
            .iter()
            .flat_map(|source| source.signals())
            .cloned()
            .collect()
    }

    /// Replaces all passive frame sources after validating the whole set.
    ///
    /// Series decoded with the previous layouts are dropped, because their
    /// interpretation is no longer current. DBC and XCP series are kept, and
    /// so is the selection: a signal without a source is unavailable.
    pub fn set_frame_sources(&mut self, sources: FrameSources) -> Result<(), PlanError> {
        if Arc::ptr_eq(&self.frame_sources, &sources) {
            return Ok(());
        }
        let signals: usize = sources.iter().map(|source| source.signals().len()).sum();
        if sources.len() > MAX_FRAME_SOURCES || signals > MAX_FRAME_SIGNALS {
            return Err(PlanError::Capacity);
        }
        let mut index = HashMap::with_capacity(signals);
        for (position, source) in sources.iter().enumerate() {
            for meta in source.signals() {
                let Some(key) = meta.key.as_canopen() else {
                    return Err(PlanError::Unavailable);
                };
                if key.channel() != source.channel() {
                    return Err(PlanError::Unavailable);
                }
                if !meta.fits_budget() {
                    return Err(PlanError::Capacity);
                }
                if index.insert(meta.key.clone(), position).is_some() {
                    return Err(PlanError::Duplicate);
                }
            }
        }
        self.series
            .retain(|series| series.meta.key.as_canopen().is_none());
        self.frame_sources = sources;
        self.frame_index = index;
        self.frame_revision += 1;
        self.revision += 1;
        Ok(())
    }

    /// The latest-value freshness, including provider retirement.
    #[must_use]
    pub fn freshness(&self, series: &Series) -> Freshness {
        if series.meta.key.as_computed().is_some() && !self.is_script(&series.meta.key) {
            return self.computed_freshness(&series.meta.key, series.bus);
        }
        if self.object_available(&series.meta.key) {
            let deadline = self.update_deadline(&series.meta.key);
            classify(self.effective_age(series), deadline)
        } else {
            Freshness::Unavailable
        }
    }

    /// Longest time between two updates of a signal in seconds. An older value
    /// is stale.
    #[must_use]
    pub fn update_deadline(&self, key: &SignalKey) -> f64 {
        if self.is_script(key) {
            // A script sets values when it wants to.
            return f64::INFINITY;
        }
        if key.as_computed().is_some() {
            // Each input causes a value, so the fastest one sets the pace.
            let sources = self.computed.sources(key).iter();
            return sources
                .map(|source| self.update_deadline(source))
                .fold(f64::INFINITY, f64::min);
        }
        // Allow two missed updates before a cyclic DBC goes stale.
        // Aperiodic sources and DAQ events without a declared cadence
        // have no implicit deadline. Retirement still takes precedence.
        key.as_dbc()
            .and_then(|dbc| {
                self.dbc
                    .iter()
                    .find(|slot| slot.entry.id == dbc.dbc)?
                    .entry
                    .frame_message(dbc.message)?
                    .cycle_time
            })
            .or_else(|| {
                key.as_canopen()?;
                self.frame_source(key)?.period()
            })
            .filter(|period| !period.is_zero())
            .map_or(f64::INFINITY, |period| period.as_secs_f64() * 3.0)
    }

    /// Name of a selected signal for display. A series whose DBC matches its
    /// frame only by J1939 parameter group also names the CAN identifier,
    /// which tells the senders of the same signal apart.
    #[must_use]
    pub fn signal_name(&self, key: &SignalKey) -> String {
        if let Some(signal) = self.computed.get(key) {
            return signal.name.clone();
        }
        let name = key.name();
        let by_group = key.as_dbc().filter(|dbc| {
            self.dbc
                .iter()
                .find(|slot| slot.entry.id == dbc.dbc)
                .is_some_and(|slot| {
                    matches!(slot.entry.frame_match(dbc.message), FrameMatch::Pgn(_))
                })
        });
        match by_group {
            Some(dbc) => format!("{name} (0x{:X}x)", dbc.message.raw()),
            None => name.to_owned(),
        }
    }

    /// Selected signals, whether or not data has been observed yet.
    #[must_use]
    pub fn selection(&self) -> &[SeriesMeta] {
        &self.selection[..self.visible]
    }

    /// Time of an exact retained decoded event, restricted to its message and bus.
    /// No time-domain inference is used; unavailable events return `None`.
    #[must_use]
    pub fn time_for_event(&self, event: &Observed<CanFrame>) -> Option<f64> {
        self.time_for_selected_event(event, |_| true)
    }

    /// Restricts exact-event lookup to the requesting view's subscriptions.
    pub fn time_for_selected_event(
        &self,
        event: &Observed<CanFrame>,
        includes: impl Fn(&SignalKey) -> bool,
    ) -> Option<f64> {
        self.series
            .iter()
            .filter(|series| {
                if series.meta.key.as_computed().is_some() {
                    return includes(&series.meta.key);
                }
                includes(&series.meta.key)
                    && series.bus.source == event.id.source.get()
                    && series.bus.channel == event.channel.get()
                    && (series
                        .meta
                        .key
                        .as_dbc()
                        .is_some_and(|key| key.message == event.value.id())
                        || series
                            .meta
                            .key
                            .as_xcp()
                            .is_some_and(|key| key.response_id() == event.value.id())
                        || (series.meta.key.as_canopen().is_some()
                            && self
                                .frame_source(&series.meta.key)
                                .is_some_and(|source| source.can_id() == event.value.id())))
            })
            .find_map(|series| {
                series
                    .samples()
                    .iter()
                    .rev()
                    .find(|sample| sample.event_id() == Some(event.id))
                    .map(|sample| sample.t)
            })
    }

    /// Time of any frame on the axis of the samples, also of one without a
    /// decoded signal. `None` if its clock was not seen yet, is another one
    /// than that of the samples, or does not run evenly with the axis.
    #[must_use]
    pub fn time_of_frame(&self, event: &Observed<CanFrame>) -> Option<f64> {
        let ns = event.timestamp.elapsed_ns()?;
        let domain = event.timestamp.domain;
        if let Some((origin, start)) = self.origin {
            let relative = (origin == domain).then(|| ns.checked_sub(start));
            return relative.flatten().map(|ns| ns as f64 / 1e9);
        }
        let mut clocks = self.timelines.iter();
        let clock = clocks.find(|clock| clock.is_of(event))?;
        let time = i128::from(ns) + clock.offset_ns?;
        (time >= 0).then_some(time as f64 / 1e9)
    }

    /// Learns how the clock of a frame relates to the axis of the caller.
    fn note_timeline(&mut self, event: &Observed<CanFrame>, timeline_ns: u64) {
        let Some(ns) = event.timestamp.elapsed_ns() else {
            return;
        };
        let offset = i128::from(timeline_ns) - i128::from(ns);
        let mut clocks = self.timelines.iter_mut();
        if let Some(clock) = clocks.find(|clock| clock.is_of(event)) {
            let even = |known: &i128| (known - offset).abs() <= TIMELINE_TOLERANCE_NS;
            clock.offset_ns = clock.offset_ns.filter(even);
        } else if self.timelines.len() < MAX_TIMELINES {
            self.timelines.push(TimelineClock {
                channel: event.channel,
                domain: event.timestamp.domain,
                offset_ns: Some(offset),
            });
        }
    }

    /// Counters excluding the queue drop count (owned by the hub).
    #[must_use]
    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// Latest diagnostic observation when it leads the frame timeline.
    fn diagnostic_head(&self) -> Option<(f64, Instant)> {
        self.diagnostics
            .as_ref()?
            .latest
            .filter(|(t, _)| self.newest_t.is_none_or(|frame| *t >= frame))
    }

    /// Data time of the newest frame or diagnostic sample in this epoch.
    #[must_use]
    pub fn newest_time(&self) -> Option<f64> {
        self.diagnostic_head().map(|(t, _)| t).or(self.newest_t)
    }

    /// Whether `key` is selected.
    #[must_use]
    pub fn is_selected(&self, key: &SignalKey) -> bool {
        self.selection().iter().any(|meta| &meta.key == key)
    }

    /// Age of the latest sample of `series` relative to the newest observation
    /// (data time only).
    #[must_use]
    pub fn age_of(&self, series: &Series) -> Option<f64> {
        let latest = series.latest()?;
        Some((self.newest_time()? - latest.t).max(0.0))
    }

    /// Wall-clock seconds since the latest observation on the timeline.
    #[must_use]
    pub fn idle_s(&self) -> f64 {
        self.diagnostic_head()
            .map(|(_, at)| at)
            .or(self.last_frame)
            .map_or(0.0, |at| at.elapsed().as_secs_f64())
    }

    /// Data-time age plus idle time, so a silent source also goes stale.
    #[must_use]
    pub fn effective_age(&self, series: &Series) -> Option<f64> {
        if !self.object_available(&series.meta.key) {
            return None;
        }
        let age = self.age_of(series)?;
        // Paused replay has no wall-time update obligation.
        Some(
            if matches!(self.session, Some(MeasurementSessionId::Replay(_))) {
                age
            } else {
                age + self.idle_s()
            },
        )
    }

    /// Selects a signal for decoding.
    pub fn select(&mut self, meta: SeriesMeta) -> Result<(), SelectError> {
        self.add_visible(meta)?;
        self.settle_inputs();
        Ok(())
    }

    /// Gives the first series of `key` its color and the other buses free ones.
    fn recolor(&mut self, key: &SignalKey, color: usize) {
        let own: Vec<usize> = (0..self.series.len())
            .filter(|index| &self.series[*index].meta.key == key)
            .collect();
        for (nth, index) in own.into_iter().enumerate() {
            self.series[index].meta.color = match nth {
                0 => color,
                _ => free_color(self.series.iter().map(|series| series.meta.color)),
            };
        }
    }

    fn add_visible(&mut self, mut meta: SeriesMeta) -> Result<(), SelectError> {
        if self.is_selected(&meta.key) {
            return Err(SelectError::Duplicate);
        }
        if self.visible >= MAX_OBJECTS || !meta.fits_budget() {
            return Err(SelectError::LimitReached);
        }
        if let Some(signal) = self.computed.get(&meta.key) {
            meta.unit.clone_from(&signal.meta.unit);
        }
        meta.color = free_color(self.selection().iter().map(|other| other.color));
        // It may have been an input of a computed signal until now.
        self.recolor(&meta.key, meta.color);
        self.selection.insert(self.visible, meta);
        self.visible += 1;
        self.added += 1;
        self.revision += 1;
        Ok(())
    }

    /// Removes a signal with all its per-bus series.
    pub fn deselect(&mut self, key: &SignalKey) {
        if self.is_selected(key) {
            self.retain_visible(|kept| kept != key);
            self.settle_inputs();
            self.revision += 1;
        }
    }

    /// Removes every signal of a DBC that is no longer loaded.
    pub fn retain_dbcs(&mut self, loaded: impl Fn(u64) -> bool) {
        let before = self.visible;
        let keep = |key: &SignalKey| key.dbc_source().is_none_or(|id| loaded(id.get()));
        self.retain_visible(keep);
        self.settle_inputs();
        self.series.retain(|series| keep(&series.meta.key));
        if self.visible != before {
            self.revision += 1;
        }
    }

    /// Replaces the DBC snapshot used for decoding.
    pub fn set_dbc(&mut self, dbc: Arc<DbcSet>) {
        if Arc::ptr_eq(&self.dbc, &dbc) {
            return;
        }
        // A catalog replacement changes the interpretation context. Do not
        // blend observations decoded under different artifact revisions.
        self.series.clear();
        self.data_generation = self.data_generation.wrapping_add(1);
        self.artifact_revision = self.artifact_revision.wrapping_add(1);
        self.dbc = dbc;
        self.revision += 1;
    }

    /// Generation of the retained dataset, changed on session reset or seek.
    #[must_use]
    pub fn data_generation(&self) -> u64 {
        self.data_generation
    }

    /// Records lost input frames of `source` (all sources with `None`).
    /// Each affected frame-decoded series stores a [`MeasurementReading::Gap`] before
    /// its next decoded sample instead of joining across the loss.
    pub fn mark_gap(&mut self, source: Option<SourceId>) {
        self.counters.discontinuities = self.counters.discontinuities.saturating_add(1);
        for series in &mut self.series {
            if series.meta.key.as_xcp().is_none()
                && series.meta.key.as_uds().is_none()
                && source.is_none_or(|source| series.bus.source == source.get())
            {
                series.gap_pending = true;
            }
        }
    }

    /// Clears samples, series, counters and the time origin; keeps selection.
    pub fn reset_data(&mut self) {
        self.data_generation = self.data_generation.wrapping_add(1);
        self.series.clear();
        self.session = None;
        self.xcp = None;
        self.counters = Counters::default();
        self.origin = None;
        self.timelines.clear();
        self.newest_t = None;
        self.newest_stamp = None;
        self.script_signals.clear();
        self.newest_frame_t = None;
        self.last_frame = None;
        self.diagnostics = None;
        self.reset_watches();
    }

    /// Index of the series of `key` on `bus`, creating it if the selection
    /// still contains the signal and the series bound allows it.
    fn series_index(&mut self, key: &SignalKey, bus: Bus) -> Option<usize> {
        let selection = self.selection.iter().position(|meta| &meta.key == key)?;
        self.series_index_from_selection(selection, bus)
    }

    fn series_index_from_selection(&mut self, selection: usize, bus: Bus) -> Option<usize> {
        let key = &self.selection.get(selection)?.key;
        if let Some(index) = self
            .series
            .iter()
            .position(|series| series.bus == bus && &series.meta.key == key)
        {
            return Some(index);
        }
        if self.series.len() >= MAX_SERIES {
            self.counters.series_limit += 1;
            return None;
        }
        let mut meta = self.selection[selection].clone();
        // A second bus of the same signal gets its own palette slot.
        if self
            .series
            .iter()
            .any(|series| series.meta.color == meta.color)
        {
            meta.color = free_color(self.series.iter().map(|series| series.meta.color));
        }
        let artifact_revision = if key.as_xcp().is_some() {
            self.xcp.as_ref()?.generation()
        } else if key.as_canopen().is_some() {
            self.frame_revision
        } else if key.as_computed().is_some() {
            self.computed_revision
        } else {
            self.artifact_revision
        };
        let owner = if key.as_uds().is_some() {
            Some(MeasurementSessionId::Diagnostics(
                self.diagnostics.as_ref()?.id,
            ))
        } else {
            self.session
        };
        let qualified = owner.map(|session| MeasurementKey {
            source: MeasurementSourceId {
                session,
                source: SourceId::new(bus.source),
                channel: ChannelId::new(bus.channel),
                acquisition_lease: key.as_xcp().and_then(|_| self.xcp.as_ref()?.lease),
                artifact_revision,
                data_generation: self.data_generation,
            },
            object: key.clone(),
        });
        // Geometric reservations bound the number of reallocations during
        // discovery and divide the same byte quota equally among buses.
        let slots = (self.series.len() + 1).next_power_of_two();
        let quota = fair_capacity::<Sample>(self.history_bytes, slots, self.capacity)?;
        for series in &mut self.series {
            let removed = series.delivery.set_single_route_capacity(quota);
            self.counters.evicted_samples = self.counters.evicted_samples.saturating_add(removed);
        }
        let mut series = Series::new(meta, bus, quota, qualified, &self.views)?;
        self.serials += 1;
        series.serial = self.serials;
        self.series.push(series);
        Some(self.series.len() - 1)
    }

    /// Keeps the XCP series for a new acquisition, except those whose values
    /// have another meaning now. What is not measured any more ends there.
    fn continue_xcp(&mut self, acquisition: &XcpAcquisition) {
        let meanings: HashMap<&XcpSignalKey, Option<u64>> = acquisition
            .descriptors()
            .iter()
            .map(|descriptor| (&descriptor.key, descriptor.meaning))
            .collect();
        self.series.retain_mut(|series| {
            let Some(key) = series.meta.key.as_xcp() else {
                return true;
            };
            if series.meaning.is_none()
                || meanings
                    .get(key)
                    .is_some_and(|meaning| *meaning != series.meaning)
            {
                return false;
            }
            if let Some(key) = &mut series.key {
                key.source.acquisition_lease = acquisition.lease;
                key.source.artifact_revision = acquisition.generation();
            }
            series.gap_pending = true;
            true
        });
    }

    /// Stores a sample decoded from frames, after a pending gap marker.
    fn store_frame_sample(&mut self, index: usize, sample: Sample) {
        let series = &mut self.series[index];
        // Production chunks are owner-qualified before decoding;
        // retain only observations matching that series' source.
        if series
            .measurement_key()
            .is_some_and(|key| MeasurementSample::bind(key, key, &sample.observation).is_none())
        {
            self.counters.foreign_samples += 1;
            return;
        }
        self.store_sample(index, sample);
    }

    /// Stores a sample of the series' own source.
    fn store_sample(&mut self, index: usize, sample: Sample) {
        let series = &mut self.series[index];
        if std::mem::take(&mut series.gap_pending) {
            // Same frame provenance and time as the recovery sample, which
            // follows it.
            let gap = Sample {
                observation: MeasurementObservation {
                    reading: MeasurementReading::Gap,
                    ..sample.observation
                },
                t: sample.t,
                label: NO_LABEL,
            };
            series.restarts += u64::from(series.meta.key.as_xcp().is_some());
            if series.push(gap) == PushOutcome::Evicted {
                self.counters.evicted_samples += 1;
            }
        }
        match series.push(sample) {
            PushOutcome::Stored => self.counters.decoded_samples += 1,
            PushOutcome::Evicted => {
                self.counters.decoded_samples += 1;
                self.counters.evicted_samples += 1;
            }
            PushOutcome::OutOfOrder => self.counters.out_of_order += 1,
        }
    }

    /// Fixes the time origin before the first decoded frame.
    fn start_at(&mut self, timestamp: EventTimestamp) {
        if let Some(ns) = timestamp.elapsed_ns() {
            self.origin = Some((timestamp.domain, ns));
        }
    }

    fn project_time(&mut self, timestamp: EventTimestamp) -> Option<f64> {
        let Some(ns) = timestamp.elapsed_ns() else {
            self.counters.untimed += 1;
            return None;
        };
        let domain = timestamp.domain;
        let (origin_domain, origin_ns) = *self.origin.get_or_insert((domain, ns));
        if domain != origin_domain {
            self.counters.clock_mismatch += 1;
            return None;
        }
        let Some(relative) = ns.checked_sub(origin_ns) else {
            self.counters.out_of_order += 1;
            return None;
        };
        Some(relative as f64 / 1e9)
    }

    /// Routes typed data from an already verified XCP provider into the same
    /// selected series and shared sample budget as CAN/DBC.
    fn process_xcp(&mut self, batch: XcpBatch, timeline_ns: Option<&[u64]>) {
        if !batch.acquisition.is_active()
            || self
                .xcp
                .as_ref()
                .is_some_and(|active| active.lease > batch.acquisition.lease)
        {
            self.counters.foreign_samples += batch.samples.len() as u64;
            return;
        }
        self.counters.provider_dropped_samples += batch.dropped;
        if self
            .xcp
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &batch.acquisition))
        {
            self.continue_xcp(&batch.acquisition);
            self.xcp = Some(Arc::clone(&batch.acquisition));
            self.xcp_targets.revision = None;
            // A selection has no names, or those of an earlier measurement.
            for descriptor in batch.acquisition.descriptors() {
                let selected = self
                    .selection
                    .iter_mut()
                    .find(|meta| meta.key.as_xcp() == Some(&descriptor.key));
                if let Some(meta) = selected {
                    meta.labels.clone_from(&descriptor.labels);
                    if !meta.fits_budget() {
                        meta.labels = Vec::new();
                    }
                }
            }
        }
        let Some(session) = self.session else {
            return;
        };
        if self.xcp_targets.revision != Some(self.revision) {
            let shown: HashMap<&XcpSignalKey, usize> = self
                .selection
                .iter()
                .enumerate()
                .filter_map(|(position, meta)| Some((meta.key.as_xcp()?, position)))
                .collect();
            let descriptors = batch.acquisition.descriptors();
            self.xcp_targets = XcpTargets {
                revision: Some(self.revision),
                selection: descriptors
                    .iter()
                    .map(|descriptor| shown.get(&descriptor.key).copied())
                    .collect(),
                series: vec![usize::MAX; descriptors.len()],
            };
        }
        for (position, (index, observation)) in batch.samples.into_iter().enumerate() {
            let Some(descriptor) = batch.acquisition.descriptors().get(index) else {
                self.counters.foreign_samples += 1;
                continue;
            };
            let (event_id, channel, message, signal) = match observation.provenance {
                SampleProvenance::XcpDaq {
                    event_id,
                    channel,
                    origin,
                    message,
                } => (event_id, channel, message, origin.signal),
                SampleProvenance::XcpPoll {
                    event_id,
                    channel,
                    message,
                    signal,
                } => (event_id, channel, message, signal),
                _ => {
                    self.counters.foreign_samples += 1;
                    continue;
                }
            };
            if signal != index as u64 + 1
                || channel != descriptor.key.channel()
                || message != descriptor.key.response_id()
            {
                self.counters.foreign_samples += 1;
                continue;
            }
            let Some(selection) = self.xcp_targets.selection.get(index).copied().flatten() else {
                continue;
            };
            let t = if let Some(ns) = timeline_ns.and_then(|times| times.get(position)) {
                *ns as f64 / 1e9
            } else {
                let Some(t) = self.project_time(observation.timestamp) else {
                    continue;
                };
                t
            };
            self.newest_t = Some(self.newest_t.map_or(t, |newest| newest.max(t)));
            self.newest_stamp = Some(observation.timestamp);
            self.last_frame = Some(Instant::now());
            let bus = Bus {
                source: event_id.source.get(),
                channel: channel.get(),
            };
            let source = MeasurementSourceId {
                session,
                source: event_id.source,
                channel,
                acquisition_lease: batch.acquisition.lease,
                artifact_revision: batch.acquisition.generation(),
                data_generation: self.data_generation,
            };
            let known = self.xcp_targets.series[index];
            let known = self.series.get(known).is_some_and(|series| {
                series.bus == bus && series.meta.key.as_xcp() == Some(&descriptor.key)
            });
            if !known {
                let Some(found) = self.series_index_from_selection(selection, bus) else {
                    continue;
                };
                self.series[found].meaning = descriptor.meaning;
                self.xcp_targets.series[index] = found;
            }
            let series_index = self.xcp_targets.series[index];
            let series = &mut self.series[series_index];
            if series.measurement_key().is_none_or(|expected| {
                expected.source != source
                    || expected.object.as_xcp() != Some(&descriptor.key)
                    || MeasurementSample::bind(expected, expected, &observation).is_none()
            }) {
                self.counters.foreign_samples += 1;
                continue;
            }
            // A signal selected during the measurement has no names yet.
            if series.meta.labels.is_empty() && !descriptor.labels.is_empty() {
                series.meta.labels.clone_from(&descriptor.labels);
                if !series.meta.fits_budget() {
                    series.meta.labels = Vec::new();
                }
            }
            let label = observation
                .reading
                .raw()
                .and_then(MeasurementScalar::integer_key)
                .and_then(|key| {
                    let labels = &series.meta.labels;
                    labels.binary_search_by_key(&key, |entry| entry.raw).ok()
                })
                .map_or(NO_LABEL, |index| index as u32);
            let sample = Sample {
                observation,
                t,
                label,
            };
            if !sample.valid() {
                self.counters.decode_errors += 1;
            }
            self.store_sample(series_index, sample);
        }
        self.compute(false);
    }
}

/// Decodes frames into a [`StoreState`]; owned by the decode thread.
#[derive(Default)]
pub struct Decoder {
    revision: Option<u64>,
    dbc: Option<Arc<DbcSet>>,
    catalogs: HashMap<(SourceId, ChannelId), Option<DbcCatalog<Arc<DbcMessage>>>>,
    wanted: HashMap<CanId, Vec<SignalKey>>,
    frame_routes: HashMap<(ChannelId, CanId), Vec<FrameRoute>>,
    transfers: transfers::Transfers,
}

/// A frame source with at least one selected signal.
struct FrameRoute {
    source: Arc<dyn FrameSource>,
    /// Selection position per signal of the source. Valid for one revision.
    targets: Vec<Option<usize>>,
}

impl Decoder {
    fn refresh(&mut self, state: &StoreState) {
        if self.revision == Some(state.revision)
            && self
                .dbc
                .as_ref()
                .is_some_and(|dbc| Arc::ptr_eq(dbc, &state.dbc))
        {
            return;
        }
        // Index only wanted message IDs. Rebuild on every plan change, even
        // when the underlying resources are still the same snapshot.
        self.revision = Some(state.revision);
        self.catalogs.clear();
        self.dbc = Some(Arc::clone(&state.dbc));
        self.wanted.clear();
        for meta in &state.selection {
            if let Some(key) = meta.key.as_dbc() {
                self.wanted
                    .entry(key.message)
                    .or_default()
                    .push(meta.key.clone());
            }
        }
        self.transfers
            .select(&state.dbc, self.wanted.keys().copied());
        self.frame_routes.clear();
        let selected: HashMap<_, _> = state
            .selection
            .iter()
            .enumerate()
            .filter(|(_, meta)| meta.key.as_canopen().is_some())
            .map(|(index, meta)| (&meta.key, index))
            .collect();
        if selected.is_empty() {
            return;
        }
        for source in state.frame_sources.iter() {
            let targets: Vec<_> = source
                .signals()
                .iter()
                .map(|meta| selected.get(&meta.key).copied())
                .collect();
            if targets.iter().any(Option::is_some) {
                self.frame_routes
                    .entry((source.channel(), source.can_id()))
                    .or_default()
                    .push(FrameRoute {
                        source: Arc::clone(source),
                        targets,
                    });
            }
        }
    }

    /// Decodes the selected signals of `events` into `state`, timing them
    /// by their own timestamps relative to the first frame of the epoch.
    pub fn process(&mut self, state: &mut StoreState, events: &[Observed<CanFrame>]) {
        self.process_timed(state, events, None);
    }

    /// Like [`process`](Self::process); `timeline_ns[i]` optionally gives the
    /// time of `events[i]` in nanoseconds on a caller-defined axis (replay:
    /// relative to the recording start), bypassing the epoch origin.
    ///
    /// Work is bounded by `events.len()` times the signal count of the
    /// selected messages; unselected messages cost one hash lookup.
    pub fn process_timed(
        &mut self,
        state: &mut StoreState,
        events: &[Observed<CanFrame>],
        timeline_ns: Option<&[u64]>,
    ) {
        self.refresh(state);
        self.transfers.follow(state.data_generation);
        if !events.is_empty() {
            state.last_frame = Some(Instant::now());
        }
        for (position, event) in events.iter().enumerate() {
            let t = if let Some(ns) = timeline_ns.and_then(|times| times.get(position)) {
                state.note_timeline(event, *ns);
                *ns as f64 / 1e9
            } else {
                let Some(t) = state.project_time(event.timestamp) else {
                    continue;
                };
                t
            };
            state.newest_t = Some(state.newest_t.map_or(t, |newest| newest.max(t)));
            state.newest_stamp = Some(event.timestamp);
            state.newest_frame_t = Some(state.newest_frame_t.map_or(t, |newest| newest.max(t)));
            let frame = &event.value;
            if frame.flags().remote {
                continue;
            }
            if let Some(routes) = self.frame_routes.get(&(event.channel, frame.id())) {
                for route in routes {
                    route.decode(state, event, t);
                }
            }
            if self.transfers.wants(event) {
                self.decode_transfer(state, event, t);
            }
            let Some(targets) = self.wanted.get(&frame.id()) else {
                continue;
            };
            let key = (event.id.source, event.channel);
            let dbc = &self.dbc;
            if self.catalogs.len() >= CACHED_CATALOGS && !self.catalogs.contains_key(&key) {
                // A source/channel stream must not grow the derived cache indefinitely.
                // Discarding an index never invalidates the immutable DBC snapshot.
                self.catalogs.clear();
            }
            let catalog = self.catalogs.entry(key).or_insert_with(|| {
                dbc.as_ref().and_then(|set| {
                    build_catalog(set, key.0, key.1, self.wanted.keys().copied()).ok()
                })
            });
            let Some(interpretation) = catalog
                .as_ref()
                .and_then(|catalog| catalog.default_interpretation(event))
            else {
                continue;
            };
            let dbc_id = interpretation.dbc_source;
            let matches_resource = |target: &SignalKey| target.dbc_source() == Some(dbc_id);
            if !targets.iter().any(matches_resource) {
                continue;
            }
            let Ok(outcomes) = interpretation.definition.decode_signals(frame) else {
                continue;
            };
            let origin = Origin {
                event,
                transferred: None,
                t,
            };
            store_outcomes(state, &origin, (dbc_id, targets), (outcomes, frame.data()));
        }
        state.compute(false);
    }
}

/// Where decoded signals come from.
struct Origin<'a> {
    /// The frame, or the last one of several.
    event: &'a Observed<CanFrame>,
    /// Identifier that names a message of several frames.
    transferred: Option<CanId>,
    /// Place on the plot axis.
    t: f64,
}

impl Origin<'_> {
    fn observation(&self, reading: MeasurementReading) -> MeasurementObservation {
        match self.transferred {
            Some(message) => MeasurementObservation::from_transfer(self.event, message, reading),
            None => MeasurementObservation::from_frame(self.event, reading),
        }
    }
}

/// Stores the outcomes of one message of the DBC `dbc_id` whose signals are
/// among `targets`. `data` is the decoded payload.
fn store_outcomes(
    state: &mut StoreState,
    origin: &Origin<'_>,
    (dbc_id, targets): (DbcSourceId, &[SignalKey]),
    (outcomes, data): (Vec<DbcSignalOutcome<'_>>, &[u8]),
) {
    let bus = Bus {
        source: origin.event.id.source.get(),
        channel: origin.event.channel.get(),
    };
    for outcome in outcomes {
        for target in targets.iter().filter(|target| {
            target
                .as_dbc()
                .is_some_and(|key| key.dbc == dbc_id && key.signal == outcome.signal.name)
        }) {
            let Some(index) = state.series_index(target, bus) else {
                continue;
            };
            let series = &mut state.series[index];
            let sample = match outcome.result {
                Ok(value) => {
                    let reading = match value.raw {
                        crate::dbc::signal::DbcSignalRaw::Float(v) => MeasurementReading::Valid {
                            raw: Some(match outcome.signal.layout.value_type() {
                                DbcValueType::Float32 => {
                                    MeasurementScalar::Float32Bits((v as f32).to_bits())
                                }
                                _ => MeasurementScalar::Float64Bits(v.to_bits()),
                            }),
                            physical: MeasurementScalar::Float(value.physical),
                        },
                        raw => MeasurementReading::dbc(raw, value.physical),
                    };
                    let label = value
                        .label
                        .and_then(|_| reading.raw()?.integer_key())
                        .and_then(|key| {
                            series
                                .meta
                                .labels
                                .binary_search_by_key(&key, |e| e.raw)
                                .ok()
                        })
                        .map_or(NO_LABEL, |index| index as u32);
                    Sample {
                        observation: origin.observation(reading),
                        t: origin.t,
                        label,
                    }
                }
                Err(error) => {
                    state.counters.decode_errors += 1;
                    let layout = outcome.signal.layout;
                    let raw =
                        if !matches!(error, crate::dbc::signal::DbcDecodeError::NonFiniteResult) {
                            None
                        } else {
                            match layout.value_type() {
                                DbcValueType::Float32 => layout
                                    .extract_bits(data)
                                    .ok()
                                    .map(|bits| MeasurementScalar::Float32Bits(bits as u32)),
                                DbcValueType::Float64 => layout
                                    .extract_bits(data)
                                    .ok()
                                    .map(MeasurementScalar::Float64Bits),
                                DbcValueType::Integer => layout
                                    .decode_signal_payload(data)
                                    .ok()
                                    .map(MeasurementScalar::from),
                            }
                        };
                    Sample {
                        observation: origin.observation(
                            raw.map_or(MeasurementReading::Invalid, MeasurementReading::InvalidRaw),
                        ),
                        t: origin.t,
                        label: NO_LABEL,
                    }
                }
            };
            state.store_frame_sample(index, sample);
        }
    }
}

impl FrameRoute {
    fn decode(&self, state: &mut StoreState, event: &Observed<CanFrame>, t: f64) {
        let bus = Bus {
            source: event.id.source.get(),
            channel: event.channel.get(),
        };
        self.source.decode(&event.value, &mut |signal, reading| {
            let Some(Some(selection)) = self.targets.get(signal) else {
                return;
            };
            let Some(index) = state.series_index_from_selection(*selection, bus) else {
                return;
            };
            if !matches!(reading, MeasurementReading::Valid { .. }) {
                state.counters.decode_errors += 1;
            }
            let label = reading
                .raw()
                .and_then(MeasurementScalar::integer_key)
                .and_then(|key| {
                    let labels = &state.series[index].meta.labels;
                    labels.binary_search_by_key(&key, |entry| entry.raw).ok()
                })
                .map_or(NO_LABEL, |index| index as u32);
            let sample = Sample {
                observation: MeasurementObservation::from_frame(event, reading),
                t,
                label,
            };
            state.store_frame_sample(index, sample);
        });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy)]
struct Producer {
    id: u64,
    session: MeasurementSessionId,
}

struct Chunk {
    epoch: u64,
    origin: FeedOrigin,
    producer: Producer,
    input: Input,
}

/// Decoder input carried by one queue entry.
enum Input {
    /// Copied frames; `timeline_ns` optionally gives one caller-defined time
    /// in nanoseconds per event.
    Frames {
        events: Vec<Observed<CanFrame>>,
        timeline_ns: Option<Vec<u64>>,
        /// First event after each gap that the producer knows of.
        gaps: Vec<RawEventId>,
    },
    /// A live capture batch read from the retained history, never pinned.
    Batch {
        batch: WeakBatch<CanFrame>,
        len: usize,
        source: SourceId,
    },
    /// Typed provider observations.
    Xcp {
        batch: XcpBatch,
        timeline_ns: Option<Vec<u64>>,
    },
    /// A value a script set, on the bus its series belongs to.
    Script { sample: ScriptSample, bus: Bus },
    /// No script sets these signals any more.
    ScriptEnded(Vec<super::ComputedSignalKey>),
}

/// Frames resolved for one decode step.
enum Frames {
    Copied(Vec<Observed<CanFrame>>),
    Shared(SharedBatch<CanFrame>),
}

impl Frames {
    fn as_slice(&self) -> &[Observed<CanFrame>] {
        match self {
            Self::Copied(events) => events,
            Self::Shared(batch) => batch.events(),
        }
    }
}

/// Multi-producer decode queue. Entries are small handles; storage grows
/// only while the decoder lags and shrinks back once it caught up.
struct DecodeQueue {
    items: Mutex<VecDeque<Chunk>>,
    ready: Condvar,
    space: Condvar,
    limit: AtomicUsize,
    /// The decoder still works on the entry it took last. Changed only while
    /// `items` is locked.
    busy: AtomicBool,
}

impl DecodeQueue {
    fn new(limit: usize) -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            space: Condvar::new(),
            limit: AtomicUsize::new(limit.max(1)),
            busy: AtomicBool::new(false),
        }
    }

    fn try_push(&self, chunk: Chunk) -> bool {
        let mut items = lock(&self.items);
        if items.len() >= self.limit.load(Ordering::SeqCst) {
            return false;
        }
        items.push_back(chunk);
        self.ready.notify_one();
        true
    }

    /// Waits for space while `keep_waiting` holds.
    fn push_wait(&self, chunk: Chunk, keep_waiting: impl Fn() -> bool) -> bool {
        let mut items = lock(&self.items);
        while items.len() >= self.limit.load(Ordering::SeqCst) {
            if !keep_waiting() {
                return false;
            }
            items = self
                .space
                .wait_timeout(items, Duration::from_millis(20))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        items.push_back(chunk);
        self.ready.notify_one();
        true
    }

    /// Takes the next entry. Asking for it means the caller, the only
    /// consumer, has finished the previous one.
    fn pop_timeout(&self, timeout: Duration) -> Option<Chunk> {
        let mut items = lock(&self.items);
        if self.busy.swap(false, Ordering::SeqCst) {
            self.space.notify_all();
        }
        if items.is_empty() {
            items = self
                .ready
                .wait_timeout(items, timeout)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        let chunk = items.pop_front();
        if items.is_empty() && items.capacity() > IDLE_QUEUE_CAPACITY {
            items.shrink_to(IDLE_QUEUE_CAPACITY);
        }
        if chunk.is_some() {
            self.busy.store(true, Ordering::SeqCst);
            self.space.notify_all();
        }
        chunk
    }

    /// Waits until every entry was processed while `keep_waiting` holds.
    fn wait_processed(&self, keep_waiting: impl Fn() -> bool) -> bool {
        let mut items = lock(&self.items);
        while !items.is_empty() || self.busy.load(Ordering::SeqCst) {
            if !keep_waiting() {
                return false;
            }
            items = self
                .space
                .wait_timeout(items, Duration::from_millis(20))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    fn wake_all(&self) {
        self.ready.notify_all();
        self.space.notify_all();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        lock(&self.items).len()
    }
}

struct Shared {
    state: Mutex<StoreState>,
    epoch: AtomicU64,
    selected: AtomicUsize,
    active: AtomicU8,
    next_producer: AtomicU64,
    producers: [AtomicU64; 2],
    queue_dropped: AtomicU64,
    queue_dropped_samples: AtomicU64,
    /// Frames were dropped at the decode queue since the last frame chunk.
    frame_gap: AtomicBool,
    /// Live producer whose first frame is noted in `live_start`.
    live_started: AtomicU64,
    live_start: Mutex<Option<EventTimestamp>>,
    queue: DecodeQueue,
    shutdown: AtomicBool,
}

impl Shared {
    fn reset_locked(&self, state: &mut StoreState) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.queue_dropped.store(0, Ordering::SeqCst);
        self.queue_dropped_samples.store(0, Ordering::SeqCst);
        self.frame_gap.store(false, Ordering::SeqCst);
        state.reset_data();
    }

    fn reset(&self) {
        self.reset_locked(&mut lock(&self.state));
    }

    /// Start of the measurement of `producer`: its first frame, whether or
    /// not a signal was selected when it arrived.
    fn live_start(&self, producer: Producer) -> Option<EventTimestamp> {
        // The lock covers both values, see `note_start`.
        let start = lock(&self.live_start);
        start.filter(|_| self.live_started.load(Ordering::SeqCst) == producer.id)
    }

    fn owns(&self, origin: FeedOrigin, producer: Producer) -> bool {
        self.producers[origin as usize].load(Ordering::SeqCst) == producer.id
    }

    fn active_origin(&self, origin: FeedOrigin) -> bool {
        self.active.load(Ordering::SeqCst) == origin as u8
    }

    fn register(
        &self,
        origin: FeedOrigin,
        session: MeasurementSessionId,
    ) -> Result<Producer, String> {
        let mut state = lock(&self.state);
        if self.shutdown.load(Ordering::SeqCst) {
            return Err("Measurement store is closed".into());
        }
        let id = self
            .next_producer
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |id| id.checked_add(1))
            .map_err(|_| "Measurement producer identity exhausted".to_owned())?;
        self.producers[origin as usize].store(id, Ordering::SeqCst);
        if self.active_origin(origin) {
            self.reset_locked(&mut state);
        }
        Ok(Producer { id, session })
    }
}

/// Cheap handle used by an acquisition owner to deliver frames.
///
/// A hub issues an unbound template. Capture and replay owners must bind it
/// to their actual session before submitting. Clones retain that identity;
/// they never silently join a replacement session.
#[derive(Clone)]
pub struct SignalFeed {
    shared: Arc<Shared>,
    origin: FeedOrigin,
    producer: Option<Producer>,
}

impl SignalFeed {
    fn bind(&self, session: MeasurementSessionId) -> Result<Self, String> {
        if self.producer.is_some() {
            return Err("Measurement producer is already bound".into());
        }
        let producer = self.shared.register(self.origin, session)?;
        Ok(Self {
            shared: Arc::clone(&self.shared),
            origin: self.origin,
            producer: Some(producer),
        })
    }

    /// Binds a live producer to the actual service-owned capture session.
    pub fn bind_live(&self, session: SessionHandle) -> Result<Self, String> {
        if self.origin != FeedOrigin::Live {
            return Err("Live measurement requires a live feed".into());
        }
        self.bind(MeasurementSessionId::Live(session))
    }

    /// Binds a new passive replay owner without opening a hardware session.
    pub fn bind_replay(&self) -> Result<Self, String> {
        if self.origin != FeedOrigin::Replay {
            return Err("Replay measurement requires a replay feed".into());
        }
        let session = ReplaySessionId::allocate()
            .ok_or_else(|| "Replay measurement identity exhausted".to_owned())?;
        self.bind(MeasurementSessionId::Replay(session))
    }

    #[cfg(test)]
    pub(crate) fn bind_fixture(&self) -> Self {
        self.bind(MeasurementSessionId::Replay(
            ReplaySessionId::allocate().unwrap(),
        ))
        .unwrap()
    }

    /// Offers a delivered capture batch without copying or pinning it: the
    /// decoder reads the events while the capture's retained history still
    /// holds the batch (DEV-DEC-050). Never blocks. Only a batch that the
    /// history released before the decoder reached it is lost; that loss is
    /// counted and marked as a gap.
    pub fn submit_batch(&self, batch: &SharedBatch<CanFrame>) {
        self.note_start(batch.events().first());
        let Some((producer, epoch)) = self.admission() else {
            return;
        };
        let Some(first) = batch.events().first() else {
            return;
        };
        let input = Input::Batch {
            batch: batch.downgrade(),
            len: batch.len(),
            source: first.id.source,
        };
        self.push(producer, epoch, input, batch.len() as u64);
    }

    /// Notes the first frame of a live measurement as its time zero, so that
    /// signals selected later share the time axis of the Trace. After that it
    /// is one comparison per call.
    fn note_start(&self, first: Option<&Observed<CanFrame>>) {
        let (Some(producer), Some(first)) = (self.producer, first) else {
            return;
        };
        if self.origin != FeedOrigin::Live
            || self.shared.live_started.load(Ordering::SeqCst) == producer.id
            || first.timestamp.elapsed_ns().is_none()
            || !self.shared.owns(self.origin, producer)
        {
            return;
        }
        let mut start = lock(&self.shared.live_start);
        // Another channel of the same measurement may have been faster.
        if self.shared.live_started.load(Ordering::SeqCst) == producer.id {
            return;
        }
        *start = Some(first.timestamp);
        self.shared
            .live_started
            .store(producer.id, Ordering::SeqCst);
    }

    /// Waits up to `timeout` until the decoder has processed every queued entry,
    /// for example before a stopping capture releases its retained history.
    /// Returns false on timeout or hub shutdown; never call it on a path
    /// that must keep receiving.
    pub fn drain(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        self.shared.queue.wait_processed(|| {
            !self.shared.shutdown.load(Ordering::SeqCst) && Instant::now() < deadline
        })
    }

    /// Raises the decode queue bound to at least `entries` (capped at
    /// [`MAX_QUEUE_CHUNKS`]). A capture passes its retained batch count, so
    /// the decoder may lag by the whole retained history.
    pub fn reserve_queue(&self, entries: usize) {
        self.shared
            .queue
            .limit
            .fetch_max(entries.min(MAX_QUEUE_CHUNKS), Ordering::SeqCst);
    }

    /// Offers copied frames to the decoder. A live owner never blocks; a
    /// replay owner waits for queue space instead of dropping. Nothing is
    /// allocated when no signal is selected, another origin is active, or
    /// this owner is stale.
    pub fn submit(&self, events: &[Observed<CanFrame>]) {
        self.submit_iter(events.iter().copied());
    }

    /// Like [`submit`](Self::submit) for an iterator of frames.
    pub fn submit_iter(&self, events: impl Iterator<Item = Observed<CanFrame>>) {
        let mut events = events.peekable();
        self.note_start(events.peek());
        let Some((producer, epoch)) = self.admission() else {
            return;
        };
        while self.accepts(producer, epoch) && events.peek().is_some() {
            let mut chunk = Vec::with_capacity(events.size_hint().0.clamp(1, FRAMES_PER_CHUNK));
            chunk.extend(events.by_ref().take(FRAMES_PER_CHUNK));
            self.send(producer, epoch, chunk, None, Vec::new());
        }
    }

    /// Delivers replayed frames with their time in nanoseconds relative to
    /// the recording start, so the plot axis stays recording-relative
    /// across seeks.
    pub fn submit_timeline(&self, events: impl Iterator<Item = (Observed<CanFrame>, u64)>) {
        self.submit_timeline_with_gaps(events.map(|(event, time)| (event, time, false)));
    }

    /// Like [`submit_timeline`](Self::submit_timeline). The flag says that
    /// records directly before the frame are missing, so that no J1939
    /// multi-frame message is joined across them.
    pub fn submit_timeline_with_gaps(
        &self,
        events: impl Iterator<Item = (Observed<CanFrame>, u64, bool)>,
    ) {
        let Some((producer, epoch)) = self.admission() else {
            return;
        };
        let mut events = events.peekable();
        while self.accepts(producer, epoch) && events.peek().is_some() {
            let mut gaps = Vec::new();
            let (chunk, times): (Vec<_>, Vec<_>) = events
                .by_ref()
                .take(FRAMES_PER_CHUNK)
                .map(|(event, time, after_gap)| {
                    if after_gap {
                        gaps.push(event.id);
                    }
                    (event, time)
                })
                .unzip();
            self.send(producer, epoch, chunk, Some(times), gaps);
        }
    }

    fn accepts_owner(&self, producer: Producer, epoch: u64) -> bool {
        !self.shared.shutdown.load(Ordering::SeqCst)
            && self.shared.active_origin(self.origin)
            && self.shared.owns(self.origin, producer)
            && self.shared.epoch.load(Ordering::SeqCst) == epoch
    }

    fn accepts(&self, producer: Producer, epoch: u64) -> bool {
        self.shared.selected.load(Ordering::Relaxed) != 0 && self.accepts_owner(producer, epoch)
    }

    /// Offers a typed DAQ batch from the actual live session. Catalog
    /// discovery works even before a view selects a signal; no request is
    /// sent to the ECU and the producer never waits for the UI.
    pub fn submit_xcp(&self, batch: XcpBatch) {
        if self.origin == FeedOrigin::Live {
            self.send_xcp(batch, None);
        }
    }

    /// Delivers XCP samples decoded from replayed raw frames (DEV-DEC-049).
    /// `timeline_ns[i]` is the recording-relative time of `batch.samples[i]`
    /// on the same axis as [`submit_timeline`](Self::submit_timeline).
    /// A length mismatch is refused and counted as dropped input.
    pub fn submit_xcp_timeline(&self, batch: XcpBatch, timeline_ns: Vec<u64>) {
        if self.origin != FeedOrigin::Replay {
            return;
        }
        if timeline_ns.len() != batch.samples.len() {
            let count = (batch.samples.len() as u64).saturating_add(batch.dropped);
            self.shared
                .queue_dropped_samples
                .fetch_add(count, Ordering::Relaxed);
            return;
        }
        self.send_xcp(batch, Some(timeline_ns));
    }

    /// Queues `input`. Live input never waits; a full queue counts `count`
    /// as lost and marks a gap. Replay input waits until there is space or
    /// the owner is fenced, so offline decoding never loses data.
    fn push(&self, producer: Producer, epoch: u64, input: Input, count: u64) {
        let frames = matches!(input, Input::Frames { .. } | Input::Batch { .. });
        let chunk = Chunk {
            epoch,
            origin: self.origin,
            producer,
            input,
        };
        let queued = if self.origin == FeedOrigin::Replay {
            self.shared
                .queue
                .push_wait(chunk, || self.accepts_owner(producer, epoch))
        } else {
            self.shared.queue.try_push(chunk)
        };
        if !queued && self.accepts_owner(producer, epoch) {
            if frames {
                self.shared
                    .queue_dropped
                    .fetch_add(count, Ordering::Relaxed);
                self.shared.frame_gap.store(true, Ordering::SeqCst);
            } else {
                self.shared
                    .queue_dropped_samples
                    .fetch_add(count, Ordering::Relaxed);
            }
        }
    }

    fn send_xcp(&self, batch: XcpBatch, timeline_ns: Option<Vec<u64>>) {
        let Some(producer) = self.producer else {
            return;
        };
        let epoch = self.shared.epoch.load(Ordering::SeqCst);
        if !self.accepts_owner(producer, epoch) || !batch.acquisition.is_active() {
            return;
        }
        let count = (batch.samples.len() as u64).saturating_add(batch.dropped);
        if batch.samples.capacity() > XCP_PER_CHUNK {
            self.shared
                .queue_dropped_samples
                .fetch_add(count, Ordering::Relaxed);
            return;
        }
        self.push(producer, epoch, Input::Xcp { batch, timeline_ns }, count);
    }

    fn admission(&self) -> Option<(Producer, u64)> {
        let producer = self.producer?;
        let epoch = self.shared.epoch.load(Ordering::SeqCst);
        self.accepts(producer, epoch).then_some((producer, epoch))
    }

    /// Like [`Self::admission`], also while no signal is selected.
    fn owner_admission(&self) -> Option<(Producer, u64)> {
        let producer = self.producer?;
        let epoch = self.shared.epoch.load(Ordering::SeqCst);
        self.accepts_owner(producer, epoch)
            .then_some((producer, epoch))
    }

    fn send(
        &self,
        producer: Producer,
        epoch: u64,
        events: Vec<Observed<CanFrame>>,
        timeline_ns: Option<Vec<u64>>,
        gaps: Vec<RawEventId>,
    ) {
        if events.is_empty() || !self.accepts(producer, epoch) {
            return;
        }
        let count = events.len() as u64;
        self.push(
            producer,
            epoch,
            Input::Frames {
                events,
                timeline_ns,
                gaps,
            },
            count,
        );
    }

    /// Changes when samples of the selected signals are missing: after a
    /// reset, a replaced catalog or a newly selected signal. A paused replay
    /// then delivers its frames again. `None` if another origin or owner
    /// feeds the store.
    #[must_use]
    pub fn missing_since(&self) -> Option<(u64, u64)> {
        let producer = self.producer?;
        let state = lock(&self.shared.state);
        let epoch = self.shared.epoch.load(Ordering::SeqCst);
        self.accepts_owner(producer, epoch)
            .then_some((epoch, state.added))
    }

    /// Discards samples only if this acquisition owner is still active.
    pub fn reset(&self) {
        let Some(producer) = self.producer else {
            return;
        };
        let mut state = lock(&self.shared.state);
        if self.shared.active_origin(self.origin) && self.shared.owns(self.origin, producer) {
            self.shared.reset_locked(&mut state);
        }
    }

    /// Revokes an offline owner before its detached worker can submit again.
    pub fn retire(&self) {
        let Some(producer) = self.producer else {
            return;
        };
        let _ = self.shared.producers[self.origin as usize].compare_exchange(
            producer.id,
            0,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
}

/// Owner of the store and its decode thread.
pub struct SignalHub {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl SignalHub {
    /// Starts the decode thread with the default ring capacity.
    pub fn new() -> std::io::Result<Self> {
        Self::with_capacity(SAMPLE_CAPACITY)
    }

    /// Starts the decode thread with `capacity` samples per signal.
    pub fn with_capacity(capacity: usize) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(StoreState::new(capacity)),
            epoch: AtomicU64::new(0),
            selected: AtomicUsize::new(0),
            active: AtomicU8::new(FeedOrigin::Live as u8),
            next_producer: AtomicU64::new(1),
            producers: [AtomicU64::new(0), AtomicU64::new(0)],
            queue_dropped: AtomicU64::new(0),
            queue_dropped_samples: AtomicU64::new(0),
            frame_gap: AtomicBool::new(false),
            live_started: AtomicU64::new(0),
            live_start: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            queue: DecodeQueue::new(QUEUE_CHUNKS),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("signal-decode".into())
            .spawn(move || run_worker(&worker_shared))?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Creates a feed handle for an acquisition path.
    #[must_use]
    pub fn feed(&self, origin: FeedOrigin) -> SignalFeed {
        SignalFeed {
            shared: Arc::clone(&self.shared),
            origin,
            producer: None,
        }
    }

    /// Chooses which acquisition path is decoded; switching clears samples.
    /// Returns true when the origin changed.
    pub fn set_active_origin(&self, origin: FeedOrigin) -> bool {
        if self.shared.active_origin(origin) {
            return false;
        }
        let mut state = lock(&self.shared.state);
        let changed = self.shared.active.swap(origin as u8, Ordering::SeqCst) != origin as u8;
        if changed {
            self.shared.reset_locked(&mut state);
        }
        changed
    }

    /// Discards samples and counters (new capture or replay session).
    pub fn reset(&self) {
        self.shared.reset();
    }

    /// Runs `f` with the locked store. Keep it short: the decode thread waits.
    pub fn with_state<R>(&self, f: impl FnOnce(&mut StoreState) -> R) -> R {
        let mut state = lock(&self.shared.state);
        let generation = state.data_generation;
        let result = f(&mut state);
        if state.data_generation != generation {
            // In-flight frames from a retired catalog must not enter the
            // replacement interpretation context.
            self.shared.epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.shared
            .selected
            .store(state.selection.len(), Ordering::Relaxed);
        result
    }

    /// Counters including the queue drop count.
    #[must_use]
    pub fn counters(&self) -> Counters {
        let mut counters = lock(&self.shared.state).counters();
        counters.queue_dropped_frames = self.shared.queue_dropped.load(Ordering::Relaxed);
        counters.queue_dropped_samples = self.shared.queue_dropped_samples.load(Ordering::Relaxed);
        counters
    }
}

impl Drop for SignalHub {
    /// Stop and join the decoder, then release project resources even if
    /// retired feed handles survive in detached transport workers.
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.shared.queue.wake_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        *lock(&self.shared.state) = StoreState::new(1);
    }
}

fn run_worker(shared: &Shared) {
    let mut decoder = Decoder::default();
    let mut continuity = Continuity::default();
    while !shared.shutdown.load(Ordering::SeqCst) {
        let chunk = shared.queue.pop_timeout(Duration::from_millis(50));
        let mut state = lock(&shared.state);
        match chunk {
            Some(chunk) => run_chunk(shared, &mut state, &mut decoder, &mut continuity, chunk),
            None if state.computed_waits() => state.compute(true),
            None => {}
        }
        state.forward_watched();
    }
}

fn run_chunk(
    shared: &Shared,
    state: &mut StoreState,
    decoder: &mut Decoder,
    continuity: &mut Continuity,
    chunk: Chunk,
) {
    if shared.shutdown.load(Ordering::SeqCst)
        || chunk.epoch != shared.epoch.load(Ordering::SeqCst)
        || !shared.active_origin(chunk.origin)
        || !shared.owns(chunk.origin, chunk.producer)
    {
        return;
    }
    state.session = Some(chunk.producer.session);
    state.feeder = Some(chunk.producer.id);
    if chunk.origin == FeedOrigin::Live && state.origin.is_none() {
        if let Some(start) = shared.live_start(chunk.producer) {
            state.start_at(start);
        }
    }
    let (events, timeline_ns, gaps) = match chunk.input {
        Input::Xcp { batch, timeline_ns } => {
            state.process_xcp(batch, timeline_ns.as_deref());
            return;
        }
        Input::Script { sample, bus } => {
            state.process_script(sample, bus);
            return;
        }
        Input::ScriptEnded(signals) => {
            state.end_script(&signals);
            return;
        }
        Input::Frames {
            events,
            timeline_ns,
            gaps,
        } => (Frames::Copied(events), timeline_ns, gaps),
        Input::Batch { batch, len, source } => match batch.upgrade() {
            Some(batch) => (Frames::Shared(batch), None, Vec::new()),
            None => {
                // The retained history released this batch before the
                // decoder reached it: account it once as a gap.
                state.counters.retention_lost_frames = state
                    .counters
                    .retention_lost_frames
                    .saturating_add(len as u64);
                state.mark_gap(Some(source));
                decoder.transfers.interrupt(Some(source));
                continuity.next.remove(&source);
                return;
            }
        },
    };
    let events = events.as_slice();
    if shared.frame_gap.swap(false, Ordering::SeqCst) {
        state.mark_gap(None);
        decoder.transfers.interrupt(None);
        // Already marked: resynchronize instead of counting twice.
        continuity.next.clear();
    }
    let losses = if chunk.origin == FeedOrigin::Live {
        continuity.check(state, chunk.epoch, events)
    } else {
        gaps
    };
    decoder.transfers.note_losses(losses);
    decoder.process_timed(state, events, timeline_ns.as_deref());
}

/// Most live sources whose raw sequence continuity is tracked at once.
const TRACKED_SOURCES: usize = 64;

/// Raw sequence continuity of live input per source. A forward jump means
/// frames were lost before the decoder. Replay is not checked: a filtered
/// recording or a seek legitimately skips sequence numbers.
#[derive(Default)]
struct Continuity {
    epoch: u64,
    next: HashMap<SourceId, u64>,
}

impl Continuity {
    /// Marks the gaps and returns the first event after each.
    fn check(
        &mut self,
        state: &mut StoreState,
        epoch: u64,
        events: &[Observed<CanFrame>],
    ) -> Vec<RawEventId> {
        let mut losses = Vec::new();
        if self.epoch != epoch {
            self.epoch = epoch;
            self.next.clear();
        }
        for event in events {
            let source = event.id.source;
            if self.next.len() >= TRACKED_SOURCES && !self.next.contains_key(&source) {
                self.next.clear();
            }
            let following = event.id.sequence.saturating_add(1);
            match self.next.insert(source, following) {
                Some(expected) if event.id.sequence > expected => {
                    state.mark_gap(Some(source));
                    losses.push(event.id);
                }
                Some(expected) if event.id.sequence < expected => {
                    // Never move the expectation backwards.
                    self.next.insert(source, expected);
                }
                _ => {}
            }
        }
        losses
    }
}

/// Short type description such as `8-bit int` or `float32` (explorer column).
#[must_use]
pub fn type_label(signal: &DbcSignal) -> String {
    match signal.layout.value_type() {
        DbcValueType::Integer => format!("{}-bit int", signal.layout.bit_length()),
        DbcValueType::Float32 => "float32".to_owned(),
        DbcValueType::Float64 => "float64".to_owned(),
        #[allow(unreachable_patterns)]
        _ => "?".to_owned(),
    }
}

/// Deterministic virtual CAN input for headless and desktop tests.
pub mod test_support {
    use super::*;
    use crate::{
        event::{EventDirection, RawEventId},
        time::{EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
        virtual_can::fixtures,
    };

    pub const SRC: SourceId = SourceId::new(1);

    pub fn observed(frame: CanFrame, channel: u32, ms: u64, sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SRC,
                sequence,
            },
            channel: ChannelId::new(channel),
            timestamp: EventTimestamp::new(
                ms,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: frame,
        }
    }

    /// Virtual fixture frames on their own channels at 75 ms spacing, as the
    /// capture worker emits them.
    ///
    /// # Panics
    /// Panics if the fixture exceeds 16,384 frames.
    pub fn virtual_frames(rounds: u64) -> Vec<Observed<CanFrame>> {
        assert!(rounds <= 4096);
        let fixtures = fixtures::mixed_classic_fd();
        (0..rounds * 4)
            .map(|sequence| {
                let fixture = fixtures[(sequence % 4) as usize];
                observed(
                    fixture.frame,
                    fixture.channel.get(),
                    sequence * 75,
                    sequence,
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::catalog::{import_text, ChannelScope, DbcLibrary};
    use super::test_support::{observed, virtual_frames};
    use super::*;
    const DEMO_DBC: &str = include_str!("../../../canexus-studio/assets/demo.dbc");
    use crate::can::CanFrameFlags;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn demo_state(capacity: usize) -> (StoreState, DbcLibrary, Arc<DbcSet>) {
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let snapshot = library.snapshot();
        let mut state = StoreState::new(capacity);
        state.set_dbc(Arc::clone(&snapshot));
        (state, library, snapshot)
    }

    fn select(state: &mut StoreState, dbc: &DbcSet, can_id: CanId, name: &str) -> SignalKey {
        let slot = &dbc[0];
        let message = slot.entry.message(can_id).unwrap();
        let signal = message
            .message
            .signals
            .iter()
            .find(|signal| signal.name == name)
            .unwrap();
        let meta = SeriesMeta::new(slot.entry.id.get(), can_id, &message.message, signal);
        let key = meta.key.clone();
        state.select(meta).unwrap();
        key
    }

    fn series<'a>(state: &'a StoreState, key: &SignalKey) -> &'a Series {
        state.series.iter().find(|s| &s.meta.key == key).unwrap()
    }

    #[test]
    fn passive_views_share_one_timeline_and_reject_invalid_replacement() {
        let (mut state, _, dbc) = demo_state(2);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        let meta = state.selection().to_vec();
        let request = |owner, delivery| Request {
            key: key.clone(),
            owner: ConsumerId::Widget(owner),
            delivery,
            rate: RequestedRate::Passive,
            delivery_hz: None,
        };
        let latest = request(1, DeliveryMode::Latest);
        let history = request(2, DeliveryMode::History);
        state
            .replace_views(vec![latest.clone(), history.clone()], meta.clone())
            .unwrap();
        Decoder::default().process(&mut state, &virtual_frames(4));
        assert_eq!(state.series().len(), 1);
        let timeline = series(&state, &key);
        let id = timeline.subscribers()[0].id;
        assert_eq!(timeline.delivery_status(id).unwrap().coalesced, 3);
        assert_eq!(timeline.evicted(), 2);
        let value = *timeline.latest().unwrap();
        assert_eq!(state.take_view(id, 0), Some(value));
        assert_eq!(
            state.replace_views(vec![latest.clone(), latest], meta.clone()),
            Err(PlanError::Duplicate)
        );
        assert_eq!(series(&state, &key).subscribers()[0].id, id);
        state.replace_views(vec![history], meta).unwrap();
        assert_eq!(series(&state, &key).latest(), Some(&value));
        assert!(series(&state, &key).delivery_status(id).is_none());
        state.replace_views(vec![], vec![]).unwrap();
        assert!(state.series().is_empty());
    }

    #[test]
    fn demo_dbc_decodes_virtual_frames_into_expected_values() {
        let (mut state, _library, dbc) = demo_state(64);
        let std_id = CanId::standard(0x123).unwrap();
        let fd_id = CanId::extended(0x1abcde).unwrap();
        let throttle = select(&mut state, &dbc, std_id, "Throttle");
        let mode = select(&mut state, &dbc, std_id, "DriveMode");
        let temp = select(&mut state, &dbc, fd_id, "FdTemp");
        let other = select(&mut state, &dbc, fd_id, "FdOther");
        let word = select(&mut state, &dbc, fd_id, "FdWord");
        let selector = select(&mut state, &dbc, fd_id, "FdMuxSel");
        // The remote 0x456 frame in the fixture and the empty ID 0 frame are
        // never decoded; four fixture rounds give four frames per ID.
        let events = virtual_frames(4);
        Decoder::default().process(&mut state, &events);

        let throttle = series(&state, &throttle);
        let last_event = &events[12];
        assert_eq!(
            throttle.latest().unwrap().observation.timestamp,
            last_event.timestamp
        );
        assert_eq!(throttle.latest().unwrap().event_id(), Some(last_event.id));
        assert_eq!(throttle.len(), 4);
        let sample = throttle.latest().unwrap();
        assert_eq!(sample.value(), 9.0); // 0x12 * 0.5 %
        assert!(sample.valid());
        assert_eq!(
            sample.observation.reading.raw(),
            Some(MeasurementScalar::Unsigned(0x12))
        );
        assert_eq!(throttle.meta.unit, "%");
        assert_eq!(throttle.samples()[0].t, 0.0);

        let mode = series(&state, &mode);
        let sample = mode.latest().unwrap();
        assert_eq!(
            sample.observation.reading.raw(),
            Some(MeasurementScalar::Unsigned(0x34))
        );
        assert_eq!(mode.label_of(sample), Some("Sport"));

        let selector = series(&state, &selector);
        let sample = selector.latest().unwrap();
        assert_eq!(selector.label_of(sample), Some("Block A"));
        // Multiplexing: m165 is active for 0xA5, m3 is not.
        assert_eq!(series(&state, &temp).latest().unwrap().value(), 125.0);
        assert!(state.series().iter().all(|s| s.meta.key != other));
        assert_eq!(series(&state, &word).latest().unwrap().value(), 4240.5);
        // The FD frame is the second of each round, 75 ms after the first.
        assert_eq!(series(&state, &temp).samples()[0].t, 0.075);
        let counters = state.counters();
        assert_eq!(counters.decoded_samples, 20);
        assert_eq!(counters.decode_errors, 0);
        // Age is relative to the newest frame (last fixture of the last round).
        assert_eq!(state.newest_time(), Some(1.125));
    }

    #[test]
    fn truncated_payload_stores_an_invalid_sample_and_counts_it() {
        let (mut state, _library, dbc) = demo_state(8);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "DriveMode",
        );
        let short = CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[7],
        )
        .unwrap();
        Decoder::default().process(&mut state, &[observed(short, 0, 0, 0)]);
        let series = series(&state, &key);
        let sample = series.latest().unwrap();
        assert!(!sample.valid() && sample.value().is_nan());
        assert_eq!(sample.observation.reading, MeasurementReading::Invalid);
        assert_eq!(sample.observation.reading.raw(), None);
        assert_eq!(series.invalid(), 1);
        assert_eq!(state.counters().decode_errors, 1);
    }

    #[test]
    fn ring_is_bounded_and_eviction_is_counted() {
        let (mut state, _library, dbc) = demo_state(5);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        Decoder::default().process(&mut state, &virtual_frames(12));
        let series = series(&state, &key);
        assert_eq!(series.len(), 5);
        assert_eq!(series.evicted(), 7);
        assert_eq!(state.counters().evicted_samples, 7);
        assert_eq!(state.counters().decoded_samples, 12);
        // The ring keeps the newest samples.
        assert_eq!(series.samples().back().unwrap().t, 3.3);
        assert_eq!(series.samples().front().unwrap().t, 2.1);
    }

    #[test]
    fn older_frames_and_foreign_clocks_are_counted_not_stored() {
        let (mut state, _library, dbc) = demo_state(8);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        let frame = CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[1, 2],
        )
        .unwrap();
        let mut decoder = Decoder::default();
        let mut foreign = observed(frame, 0, 50, 3);
        foreign.timestamp.domain = ClockDomainId::new(9);
        decoder.process(
            &mut state,
            &[
                observed(frame, 0, 100, 0),
                observed(frame, 0, 50, 1),
                observed(frame, 0, 200, 2),
                foreign,
            ],
        );
        assert_eq!(series(&state, &key).len(), 2);
        let counters = state.counters();
        assert_eq!(counters.out_of_order, 1);
        assert_eq!(counters.clock_mismatch, 1);
    }

    #[test]
    fn j1939_senders_of_one_definition_are_separate_series() {
        const DBC: &str =
            "BO_ 2565866496 Eec1: 8 ECU\n SG_ Speed : 0|8@1+ (2,0) [0|500] \"rpm\" ECU\n\n\
            BA_DEF_ \"ProtocolType\" STRING ;\n\
            BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 10000;\n\
            BA_ \"ProtocolType\" \"J1939\";\n\
            BA_ \"GenMsgCycleTime\" BO_ 2565866496 100;\n";
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        let entry = import_text(id, "j1939".into(), None, DBC, false).unwrap();
        let ids = [0x18F0_0400, 0x18F0_0421, 0x18F0_0403].map(|id| CanId::extended(id).unwrap());
        let [defined, other, unselected] = ids;
        let definition = Arc::clone(&entry.message(defined).unwrap().message);
        library.add(entry, ChannelScope::All).unwrap();
        let mut state = StoreState::new(8);
        state.set_dbc(library.snapshot());
        let [own_key, other_key] = [defined, other].map(|frame| {
            let meta = SeriesMeta::new(id.get(), frame, &definition, &definition.signals[0]);
            let key = meta.key.clone();
            state.select(meta).unwrap();
            key
        });

        let frame = |id: CanId, value: u8, sequence: u64| {
            observed(
                CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &[value; 8]).unwrap(),
                0,
                sequence * 1_000,
                sequence,
            )
        };
        let events = [
            frame(defined, 1, 1),
            frame(other, 10, 2),
            frame(unselected, 100, 3),
            frame(other, 11, 4),
        ];
        Decoder::default().process(&mut state, &events);
        let values = |key: &SignalKey| -> Vec<f64> {
            let samples = series(&state, key).samples();
            samples.iter().map(|sample| sample.value()).collect()
        };
        assert_eq!(values(&own_key), [2.0]);
        assert_eq!(values(&other_key), [20.0, 22.0]);
        assert_eq!(
            state.series().len(),
            2,
            "no series for an unselected sender"
        );

        assert_eq!(state.signal_name(&own_key), "Speed");
        assert_eq!(state.signal_name(&other_key), "Speed (0x18F00421x)");
        let only = |key: SignalKey| move |candidate: &SignalKey| *candidate == key;
        assert!(state
            .time_for_selected_event(&events[1], only(other_key.clone()))
            .is_some());
        assert!(state
            .time_for_selected_event(&events[1], only(own_key))
            .is_none());

        // The cycle time of the definition also ages the other sender.
        assert_eq!(
            state.freshness(series(&state, &other_key)),
            Freshness::Fresh
        );
        state.last_frame = Instant::now().checked_sub(std::time::Duration::from_secs(5));
        assert_eq!(
            state.freshness(series(&state, &other_key)),
            Freshness::Stale
        );
    }

    #[test]
    fn selection_is_bounded_unique_and_reuses_palette_slots() {
        let (mut state, _library, dbc) = demo_state(4);
        let id = CanId::standard(0x123).unwrap();
        let first = select(&mut state, &dbc, id, "Throttle");
        let slot = &dbc[0];
        let message = slot.entry.message(id).unwrap();
        let signal = &message.message.signals[0];
        let again = SeriesMeta::new(slot.entry.id.get(), id, &message.message, signal);
        assert_eq!(state.select(again), Err(SelectError::Duplicate));
        select(&mut state, &dbc, id, "DriveMode");
        assert_eq!(state.selection()[1].color, 1);
        state.deselect(&first);
        select(
            &mut state,
            &dbc,
            CanId::standard(0x456).unwrap(),
            "BrakePressure",
        );
        assert_eq!(state.selection()[1].color, 0);
        let mut limit = StoreState::new(4);
        for index in 0..MAX_OBJECTS {
            let mut meta = state.selection()[0].clone();
            meta.key = SignalKey::dbc(DbcSourceId::new(1), id, format!("s{index}"));
            limit.select(meta).unwrap();
        }
        let mut meta = state.selection()[0].clone();
        meta.key = SignalKey::dbc(DbcSourceId::new(1), id, "extra".into());
        assert_eq!(limit.select(meta), Err(SelectError::LimitReached));
    }

    #[test]
    fn removing_one_dbc_preserves_other_provider_qualified_selections() {
        let (mut state, mut library, dbc) = demo_state(4);
        let id = CanId::standard(0x123).unwrap();
        let key = select(&mut state, &dbc, id, "Throttle");
        let other_id = library.allocate_id();
        library
            .add(
                import_text(other_id, "other".into(), None, DEMO_DBC, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        state.set_dbc(library.snapshot());
        let mut other = state.selection()[0].clone();
        other.key = SignalKey::dbc(other_id, id, "Throttle".into());
        let other_key = other.key.clone();
        state.select(other).unwrap();

        let mut decoder = Decoder::default();
        decoder.process(&mut state, &virtual_frames(1));
        assert_eq!(series(&state, &key).len(), 1);
        assert!(state.is_selected(&other_key));
        assert_eq!(state.series().len(), 1);

        // Only the higher-priority DBC was decoded. Removing it must not
        // discard the other selection or transfer the old samples to it.
        library.remove(dbc[0].entry.id);
        state.retain_dbcs(|id| id == other_id.get());
        state.set_dbc(library.snapshot());
        assert!(!state.is_selected(&key));
        assert!(state.is_selected(&other_key));
        assert!(state.series().is_empty());
        decoder.process(&mut state, &virtual_frames(2));
        assert_eq!(series(&state, &other_key).len(), 2);
        assert_eq!(series(&state, &other_key).latest().unwrap().value(), 9.0);
    }

    #[test]
    fn same_id_on_two_channels_makes_separate_series_without_interleaving() {
        let (mut state, _library, dbc) = demo_state(16);
        let id = CanId::standard(0x123).unwrap();
        let key = select(&mut state, &dbc, id, "Throttle");
        let frame = |byte| CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[byte, 0]).unwrap();
        // Channel 1 delivers a frame stamped earlier than the newest
        // channel 0 frame; per-channel series stay ordered.
        Decoder::default().process(
            &mut state,
            &[
                observed(frame(2), 0, 0, 0),
                observed(frame(4), 0, 100, 1),
                observed(frame(20), 1, 50, 2),
                observed(frame(6), 0, 200, 3),
                observed(frame(22), 1, 150, 4),
            ],
        );
        assert_eq!(state.counters().out_of_order, 0);
        let all: Vec<&Series> = state
            .series()
            .iter()
            .filter(|series| series.meta.key == key)
            .collect();
        assert_eq!(all.len(), 2);
        let ch = |channel| all.iter().find(|s| s.bus.channel == channel).unwrap();
        assert_eq!(ch(0).len(), 3);
        assert_eq!(ch(1).len(), 2);
        assert_eq!(ch(1).samples()[0].value(), 10.0);
        assert_ne!(ch(0).meta.color, ch(1).meta.color);
        // Deselecting removes both.
        state.deselect(&key);
        assert!(state.series().is_empty());
    }

    #[test]
    fn explicit_timeline_overrides_the_epoch_origin() {
        let (mut state, _library, dbc) = demo_state(16);
        let id = CanId::standard(0x123).unwrap();
        let key = select(&mut state, &dbc, id, "Throttle");
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[2, 0]).unwrap();
        // After a replay seek the first frame is 100 ms into the recording.
        Decoder::default().process_timed(
            &mut state,
            &[observed(frame, 0, 7_000, 0), observed(frame, 0, 7_010, 1)],
            Some(&[100_000_000, 110_000_000]),
        );
        let series = series(&state, &key);
        assert_eq!(series.samples()[0].t, 0.1);
        assert_eq!(series.samples()[1].t, 0.11);
        assert_eq!(state.newest_time(), Some(0.11));
    }

    #[test]
    fn any_frame_has_a_time_on_the_axis_of_the_samples() {
        let (mut state, _library, dbc) = demo_state(16);
        let id = CanId::standard(0x123).unwrap();
        select(&mut state, &dbc, id, "Throttle");
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[2, 0]).unwrap();
        let unknown = CanId::standard(0x7).unwrap();
        let unknown = CanFrame::new(unknown, CanFrameFlags::CLASSIC, 0, &[]).unwrap();
        let mut decoder = Decoder::default();
        assert_eq!(state.time_of_frame(&observed(unknown, 0, 5, 9)), None);
        decoder.process(&mut state, &[observed(frame, 0, 100, 0)]);
        let time = |state: &StoreState, channel, ms| {
            state.time_of_frame(&observed(unknown, channel, ms, 9))
        };
        assert_eq!(
            time(&state, 1, 350),
            Some(0.25),
            "one clock for all channels"
        );
        assert_eq!(time(&state, 0, 99), None, "before the start of the axis");

        // A recording: the axis is given for each frame.
        state.reset_data();
        assert_eq!(time(&state, 0, 7_005), None);
        let first = observed(frame, 0, 7_000, 0);
        let other = observed(unknown, 1, 7_000, 1);
        decoder.process_timed(
            &mut state,
            &[first, other],
            Some(&[100_000_000, 400_000_000]),
        );
        assert_eq!(time(&state, 0, 7_005), Some(0.105));
        assert_eq!(time(&state, 0, 6_950), Some(0.05), "earlier frames too");
        assert_eq!(time(&state, 1, 7_005), Some(0.405));
        assert_eq!(time(&state, 2, 7_005), None, "clock not seen yet");
        // The clock of channel 0 starts again, as in a joined file.
        decoder.process_timed(
            &mut state,
            &[observed(frame, 0, 10, 2)],
            Some(&[500_000_000]),
        );
        assert_eq!(time(&state, 0, 7_005), None);
        assert_eq!(time(&state, 1, 7_005), Some(0.405));
    }

    #[test]
    fn idle_source_makes_values_stale_by_wall_clock() {
        let (mut state, _library, dbc) = demo_state(4);
        let id = CanId::standard(0x123).unwrap();
        let key = select(&mut state, &dbc, id, "Throttle");
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[2, 0]).unwrap();
        Decoder::default().process(&mut state, &[observed(frame, 0, 0, 0)]);
        let fresh = state.effective_age(series(&state, &key)).unwrap();
        assert!(fresh < 1.0);
        state.last_frame = Some(Instant::now() - Duration::from_secs(3));
        assert!(state.effective_age(series(&state, &key)).unwrap() >= 3.0);
        assert_eq!(state.freshness(series(&state, &key)), Freshness::Stale);
    }

    #[test]
    fn replay_does_not_expire_when_playback_is_paused() {
        let (mut state, _, dbc) = demo_state(4);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        state.session = Some(MeasurementSessionId::Replay(
            ReplaySessionId::allocate().unwrap(),
        ));
        Decoder::default().process(&mut state, &virtual_frames(1));
        state.last_frame = Some(Instant::now() - Duration::from_secs(30));
        assert_eq!(state.freshness(series(&state, &key)), Freshness::Fresh);
        let mut oversized = state.selection()[0].clone();
        state.deselect(&key);
        oversized.unit = String::with_capacity(METADATA_BYTES + 1);
        assert_eq!(state.select(oversized), Err(SelectError::LimitReached));
        assert!(state.selection().is_empty());
    }

    #[test]
    fn aperiodic_dbc_has_no_cyclic_update_deadline() {
        let (mut state, _, dbc) = demo_state(4);
        let id = CanId::standard(0x456).unwrap();
        let key = select(&mut state, &dbc, id, "BrakePressure");
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &[0; 8]).unwrap();
        Decoder::default().process(&mut state, &[observed(frame, 0, 0, 1)]);
        state.last_frame = Some(Instant::now() - Duration::from_secs(30));
        assert_eq!(state.freshness(series(&state, &key)), Freshness::Fresh);
    }

    #[test]
    fn sample_lookup_uses_zero_order_hold() {
        let (mut state, _library, dbc) = demo_state(16);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        Decoder::default().process(&mut state, &virtual_frames(3));
        let series = series(&state, &key);
        assert!(series.sample_at(-1.0).is_none());
        assert_eq!(series.sample_at(0.0).unwrap().t, 0.0);
        assert_eq!(series.sample_at(0.29).unwrap().t, 0.0);
        assert_eq!(series.sample_at(0.31).unwrap().t, 0.3);
        assert_eq!(series.sample_at(1e6).unwrap().t, 0.6);
    }

    #[test]
    fn stale_and_fresh_classification() {
        assert_eq!(classify(None, 1.0), Freshness::NoData);
        assert_eq!(classify(Some(0.0), 1.0), Freshness::Fresh);
        assert_eq!(classify(Some(1.0), 1.0), Freshness::Fresh);
        assert_eq!(classify(Some(1.0001), 1.0), Freshness::Stale);

        // Age is measured against the newest frame of any message.
        let (mut state, _library, dbc) = demo_state(16);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        let frame = CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[1, 2],
        )
        .unwrap();
        let unrelated =
            CanFrame::new(CanId::standard(1).unwrap(), CanFrameFlags::CLASSIC, 0, &[]).unwrap();
        Decoder::default().process(
            &mut state,
            &[observed(frame, 0, 0, 0), observed(unrelated, 0, 2500, 1)],
        );
        let series = series(&state, &key);
        let age = state.age_of(series);
        assert_eq!(age, Some(2.5));
        assert_eq!(state.freshness(series), Freshness::Stale);
    }

    #[test]
    fn reset_clears_data_and_origin_but_keeps_selection() {
        let (mut state, _library, dbc) = demo_state(16);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        let mut decoder = Decoder::default();
        decoder.process(&mut state, &virtual_frames(2));
        state.reset_data();
        assert!(state.series().is_empty());
        assert!(state.is_selected(&key));
        assert_eq!(state.counters(), Counters::default());
        // A new epoch starts at t = 0 again, even with a later clock.
        let later: Vec<_> = virtual_frames(1)
            .into_iter()
            .map(|mut event| {
                event.timestamp.ticks += 10_000;
                event
            })
            .collect();
        decoder.process(&mut state, &later);
        assert_eq!(series(&state, &key).samples()[0].t, 0.0);
    }

    /// The Trace counts from the first frame of the measurement; a signal
    /// that is selected later has to use the same zero.
    #[test]
    fn a_signal_selected_later_keeps_the_start_of_the_measurement() {
        let hub = SignalHub::with_capacity(32).unwrap();
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let snapshot = library.snapshot();
        let later = |seconds: u64| -> Vec<_> {
            virtual_frames(1)
                .into_iter()
                .map(|mut event| {
                    event.timestamp.ticks += seconds * 1000;
                    event.id.sequence += seconds * 1000;
                    event
                })
                .collect()
        };
        let live = hub.feed(FeedOrigin::Live).bind_fixture();
        live.submit(&later(5));
        let key = hub.with_state(|state| {
            state.set_dbc(Arc::clone(&snapshot));
            select(
                state,
                &snapshot,
                CanId::standard(0x123).unwrap(),
                "Throttle",
            )
        });
        let first_time = |hub: &SignalHub| {
            assert!(live.drain(Duration::from_secs(5)));
            hub.with_state(|state| series(state, &key).samples()[0].t)
        };
        live.submit(&later(12));
        assert_eq!(first_time(&hub), 7.0);

        // The next measurement starts at zero again.
        let next = hub.feed(FeedOrigin::Live).bind_fixture();
        next.submit(&later(40));
        assert!(next.drain(Duration::from_secs(5)));
        assert_eq!(
            hub.with_state(|state| series(state, &key).samples()[0].t),
            0.0
        );
    }

    #[test]
    fn hub_decodes_off_thread_and_drops_are_counted() {
        let hub = SignalHub::with_capacity(32).unwrap();
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let snapshot = library.snapshot();
        let live = hub.feed(FeedOrigin::Live).bind_fixture();
        let replay = hub.feed(FeedOrigin::Replay).bind_replay().unwrap();
        // Nothing selected: submit is a no-op.
        live.submit(&virtual_frames(1));
        assert_eq!(hub.counters(), Counters::default());

        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&snapshot));
            select(
                state,
                &snapshot,
                CanId::standard(0x123).unwrap(),
                "Throttle",
            );
        });
        // The inactive origin is ignored.
        replay.submit(&virtual_frames(1));
        live.submit(&virtual_frames(2));
        let deadline = Instant::now() + Duration::from_secs(5);
        while hub.with_state(|state| state.series().first().map_or(0, Series::len)) < 2 {
            assert!(Instant::now() < deadline, "decoder did not run");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            hub.with_state(|state| state.series().first().map_or(0, Series::len)),
            2
        );

        // Switching the origin or resetting clears samples.
        hub.set_active_origin(FeedOrigin::Replay);
        assert_eq!(
            hub.with_state(|state| state.series().first().map_or(0, Series::len)),
            0
        );
        replay.submit(&virtual_frames(1));
        let deadline = Instant::now() + Duration::from_secs(5);
        while hub.with_state(|state| state.series().first().map_or(0, Series::len)) < 1 {
            assert!(Instant::now() < deadline, "replay not decoded");
            thread::sleep(Duration::from_millis(2));
        }
        hub.reset();
        assert_eq!(
            hub.with_state(|state| state.series().first().map_or(0, Series::len)),
            0
        );
    }

    #[test]
    fn resetting_through_state_fences_already_admitted_work() {
        let hub = SignalHub::with_capacity(2).unwrap();
        let (_, _, dbc) = demo_state(2);
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&dbc));
            select(state, &dbc, CanId::standard(0x123).unwrap(), "Throttle");
        });
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        let (producer, epoch) = feed.admission().unwrap();
        hub.with_state(StoreState::reset_data);
        assert!(!feed.accepts(producer, epoch));
        assert!(feed.admission().is_some());
    }

    #[test]
    fn delayed_xcp_lease_cannot_replace_a_reconnected_layout() {
        let mut state = StoreState::new(1);
        let old = Arc::new(XcpAcquisition::new(1, Arc::from([])));
        let current = Arc::new(XcpAcquisition::new(1, Arc::from([])));
        for acquisition in [&current, &old] {
            acquisition.activate();
            state.process_xcp(
                XcpBatch {
                    acquisition: Arc::clone(acquisition),
                    samples: vec![],
                    dropped: 1,
                },
                None,
            );
        }
        assert!(Arc::ptr_eq(state.xcp.as_ref().unwrap(), &current));
        assert_eq!(state.counters.provider_dropped_samples, 1);
    }

    #[test]
    fn a_new_acquisition_continues_series_with_the_same_meaning() {
        let (first, meta) = super::computed::tests::xcp();
        let with = |basis: &str| {
            let descriptor = first.descriptors()[0].clone().meaning_from(&basis);
            let acquisition = Arc::new(XcpAcquisition::new(1, Arc::from([descriptor])));
            acquisition.activate();
            acquisition
        };
        let mut state = StoreState::new(8);
        let session = MeasurementSessionId::Replay(ReplaySessionId::allocate().unwrap());
        state.session = Some(session);
        state.select(meta).unwrap();
        let send = |state: &mut StoreState, acquisition: &Arc<XcpAcquisition>, ms: u64| {
            let samples = super::computed::tests::xcp_samples(&[(ms, 1)]);
            let batch = XcpBatch {
                acquisition: Arc::clone(acquisition),
                samples,
                dropped: 0,
            };
            state.process_xcp(batch, None);
        };
        let values = |state: &StoreState| {
            let series = state.series();
            assert_eq!(series.len(), 1);
            (series[0].len(), series[0].serial)
        };
        send(&mut state, &with("build 1"), 1);
        let (_, serial) = values(&state);
        let again = with("build 1");
        send(&mut state, &again, 2);
        assert_eq!(values(&state), (3, serial), "two values and the gap");
        let key = state.series()[0].measurement_key().unwrap();
        assert_eq!(key.source.acquisition_lease, again.lease);
        assert_eq!(state.series()[0].invalid(), 0, "nothing was lost");

        // One without the signal keeps what was measured.
        let other = Arc::new(XcpAcquisition::new(2, Arc::from([])));
        other.activate();
        let empty = XcpBatch {
            acquisition: other,
            samples: Vec::new(),
            dropped: 0,
        };
        state.process_xcp(empty, None);
        assert_eq!(values(&state).0, 3);

        // Another build or conversion begins again.
        send(&mut state, &with("build 2"), 3);
        let (samples, new) = values(&state);
        assert_eq!(samples, 1);
        assert_ne!(new, serial);
    }

    #[test]
    fn replaced_producer_and_queued_old_epoch_cannot_enter_new_session() {
        let hub = SignalHub::with_capacity(8).unwrap();
        let (_, _, dbc) = demo_state(8);
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&dbc));
            select(state, &dbc, CanId::standard(0x123).unwrap(), "Throttle");
        });
        let template = hub.feed(FeedOrigin::Live);
        let old = template.bind_fixture();
        let (old_producer, old_epoch) = old.admission().unwrap();
        let fresh = template.bind_fixture();
        assert!(old.admission().is_none());
        let before = hub.with_state(|state| state.data_generation());
        old.reset();
        old.retire();
        assert_eq!(hub.with_state(|state| state.data_generation()), before);

        // Model a producer that passed admission immediately before replacement.
        assert!(
            old.shared.queue.try_push(Chunk {
                epoch: old_epoch,
                origin: FeedOrigin::Live,
                producer: old_producer,
                input: Input::Frames {
                    events: virtual_frames(2),
                    timeline_ns: None,
                    gaps: Vec::new(),
                },
            }),
            "fixture queue full"
        );
        fresh.submit(&virtual_frames(1));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let count = hub.with_state(|state| state.series().first().map_or(0, Series::len));
            if count != 0 {
                assert_eq!(count, 1);
                break;
            }
            assert!(Instant::now() < deadline, "decoder did not run");
            thread::sleep(Duration::from_millis(2));
        }
        hub.with_state(|state| {
            let series = &state.series()[0];
            let key = series.measurement_key().unwrap();
            assert_eq!(key.source.session, fresh.producer.unwrap().session);
            assert_eq!(key.source.data_generation, before);
        });
    }

    #[test]
    fn catalog_replacement_retires_old_series_and_changes_generation() {
        let (mut state, library, dbc) = demo_state(8);
        let key = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        let mut decoder = Decoder::default();
        decoder.process(&mut state, &virtual_frames(1));
        assert_eq!(series(&state, &key).len(), 1);
        let revision = state.artifact_revision;
        let generation = state.data_generation();
        state.set_dbc(Arc::clone(&dbc));
        assert_eq!(state.artifact_revision, revision);
        assert_eq!(series(&state, &key).len(), 1);
        state.set_dbc(library.snapshot());
        assert_ne!(state.artifact_revision, revision);
        assert_ne!(state.data_generation(), generation);
        assert!(state.series().is_empty());
        assert!(state.is_selected(&key));
    }

    /// ADR-008 acceptance case 11: frames lost before the decoder leave an
    /// explicit gap in each affected series; decoding then recovers.
    #[test]
    fn lost_input_frames_mark_a_gap_and_decoding_recovers() {
        let (mut state, _, dbc) = demo_state(64);
        let throttle = select(
            &mut state,
            &dbc,
            CanId::standard(0x123).unwrap(),
            "Throttle",
        );
        let mut decoder = Decoder::default();
        let mut continuity = Continuity::default();
        let frames = virtual_frames(6);
        // Rounds 2 and 3 (sequences 8..16) never reach the decoder.
        for chunk in [&frames[..8], &frames[16..]] {
            continuity.check(&mut state, 0, chunk);
            decoder.process(&mut state, chunk);
        }
        assert_eq!(state.counters().discontinuities, 1);
        let readings: Vec<_> = series(&state, &throttle)
            .samples()
            .iter()
            .map(|sample| (sample.t, sample.observation.reading))
            .collect();
        assert_eq!(readings.len(), 5);
        assert!(matches!(readings[1].1, MeasurementReading::Valid { .. }));
        // The gap carries the recovery frame's time, then the recovered value.
        assert_eq!(readings[2].1, MeasurementReading::Gap);
        assert_eq!(readings[2].0, readings[3].0);
        assert!(matches!(readings[3].1, MeasurementReading::Valid { .. }));
        assert!(series(&state, &throttle).latest().unwrap().valid());
        // Contiguous input, a repeated sequence and a new epoch add no gap.
        continuity.check(&mut state, 0, &frames[23..24]);
        continuity.check(&mut state, 1, &frames[2..3]);
        assert_eq!(state.counters().discontinuities, 1);
        // A decode-queue loss marks every DBC series once.
        state.mark_gap(None);
        decoder.process(&mut state, &frames[20..21]);
        let samples = series(&state, &throttle).samples();
        assert_eq!(samples.len(), 7);
        assert_eq!(samples[5].observation.reading, MeasurementReading::Gap);
        assert_eq!(state.counters().discontinuities, 2);
    }

    fn fixture_shared(limit: usize, origin: FeedOrigin) -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(StoreState::new(4)),
            epoch: AtomicU64::new(0),
            selected: AtomicUsize::new(1),
            active: AtomicU8::new(origin as u8),
            next_producer: AtomicU64::new(1),
            producers: [AtomicU64::new(0), AtomicU64::new(0)],
            queue_dropped: AtomicU64::new(0),
            queue_dropped_samples: AtomicU64::new(0),
            frame_gap: AtomicBool::new(false),
            live_started: AtomicU64::new(0),
            live_start: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            queue: DecodeQueue::new(limit),
        })
    }

    fn fixture_feed(shared: &Arc<Shared>, origin: FeedOrigin) -> SignalFeed {
        SignalFeed {
            shared: Arc::clone(shared),
            origin,
            producer: None,
        }
        .bind_fixture()
    }

    #[test]
    fn full_live_queue_drops_whole_chunks_without_blocking() {
        let shared = fixture_shared(1, FeedOrigin::Live);
        let feed = fixture_feed(&shared, FeedOrigin::Live);
        let frames = virtual_frames(1);
        feed.submit(&frames); // fills the single slot
        feed.submit(&frames);
        feed.submit(&frames);
        assert_eq!(shared.queue_dropped.load(Ordering::Relaxed), 8);
        assert!(shared.frame_gap.load(Ordering::SeqCst), "loss is marked");
        // A reset clears the drop counter and the pending gap.
        feed.reset();
        assert_eq!(shared.queue_dropped.load(Ordering::Relaxed), 0);
        assert!(!shared.frame_gap.load(Ordering::SeqCst));
        // Reserving raises the bound; it never shrinks it.
        feed.reserve_queue(3);
        feed.reserve_queue(2);
        feed.submit(&frames);
        feed.submit(&frames);
        assert_eq!(shared.queue.len(), 3);
        assert_eq!(shared.queue_dropped.load(Ordering::Relaxed), 0);
        feed.reserve_queue(usize::MAX);
        assert_eq!(shared.queue.limit.load(Ordering::SeqCst), MAX_QUEUE_CHUNKS);
    }

    /// DEV-DEC-050: replay waits for the decoder instead of dropping.
    #[test]
    fn replay_input_waits_for_queue_space_and_loses_nothing() {
        let shared = fixture_shared(1, FeedOrigin::Replay);
        let feed = fixture_feed(&shared, FeedOrigin::Replay);
        let frames = virtual_frames(1);
        let producer = {
            let feed = feed.clone();
            thread::spawn(move || {
                feed.submit_timeline((0..FRAMES_PER_CHUNK + 3).map(|i| (frames[0], i as u64)));
            })
        };
        let first = shared
            .queue
            .pop_timeout(Duration::from_secs(5))
            .expect("first chunk");
        let second = shared
            .queue
            .pop_timeout(Duration::from_secs(5))
            .expect("second chunk after waiting");
        producer.join().unwrap();
        let lengths: Vec<_> = [first, second]
            .into_iter()
            .map(|chunk| match chunk.input {
                Input::Frames {
                    events,
                    timeline_ns,
                    ..
                } => {
                    assert_eq!(timeline_ns.unwrap().len(), events.len());
                    events.len()
                }
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(lengths, [FRAMES_PER_CHUNK, 3]);
        // The consumer still works on the second chunk until it asks for more.
        assert!(
            !feed.drain(Duration::from_millis(30)),
            "taken but unprocessed input is not drained"
        );
        assert!(shared.queue.pop_timeout(Duration::ZERO).is_none());
        assert!(feed.drain(Duration::from_secs(1)), "empty queue drains");
        assert_eq!(shared.queue_dropped.load(Ordering::Relaxed), 0);
        // A fenced replay owner stops waiting.
        feed.submit(&virtual_frames(1));
        assert!(
            !feed.drain(Duration::from_millis(30)),
            "no decoder runs here"
        );
        feed.retire();
        let blocked = feed.clone();
        thread::spawn(move || blocked.submit(&virtual_frames(1)))
            .join()
            .unwrap();
        assert_eq!(shared.queue.len(), 1);
    }

    /// DEV-DEC-050: with the queue sized from retention, a decoder stalled
    /// during a burst far beyond the former fixed queue loses nothing.
    #[test]
    fn stalled_decoder_catches_up_on_a_large_live_burst() {
        use crate::ingest::{BoundedIngest, IngestConfig, OverflowPolicy as IngestOverflow};
        const BATCHES: usize = 20_000;
        let hub = SignalHub::with_capacity(64).unwrap();
        let (_, _, dbc) = demo_state(64);
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&dbc));
            select(state, &dbc, CanId::standard(0x123).unwrap(), "Throttle");
        });
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        feed.reserve_queue(BATCHES);
        let mut ingest =
            BoundedIngest::new(test_support::SRC, IngestConfig::new(4, BATCHES, 1).unwrap());
        let (_, receiver) = ingest
            .subscribe(IngestOverflow::DropNewest, BATCHES)
            .unwrap();
        ingest.start().unwrap();
        // 80,000 frames: 2.4 times the former 32,768-frame queue.
        let round = test_support::virtual_frames(1);
        for sequence in 0..(BATCHES as u64 * 4) {
            let template = round[(sequence % 4) as usize];
            ingest
                .push(test_support::observed(
                    template.value,
                    template.channel.get(),
                    sequence * 75,
                    sequence,
                ))
                .unwrap();
        }
        ingest.flush().unwrap();
        let retained: Vec<_> = receiver.try_iter().collect();
        assert_eq!(retained.len(), BATCHES);
        let decoder_paused = lock(&hub.shared.state);
        for batch in &retained {
            feed.submit_batch(batch);
        }
        drop(decoder_paused);
        assert!(feed.drain(Duration::from_secs(30)));
        let counters = hub.counters();
        assert_eq!(counters.decoded_samples, BATCHES as u64, "{counters:?}");
        assert_eq!(counters.queue_dropped_frames, 0);
        assert_eq!(counters.retention_lost_frames, 0);
        assert_eq!(counters.discontinuities, 0);
    }

    /// DEV-DEC-050: live batches are read from the retained history without
    /// pinning it; a batch released before decoding is a counted gap.
    #[test]
    fn live_batches_decode_from_retention_and_released_ones_become_gaps() {
        use crate::ingest::{BoundedIngest, IngestConfig, OverflowPolicy as IngestOverflow};
        let hub = SignalHub::with_capacity(64).unwrap();
        let (_, _, dbc) = demo_state(64);
        let key = hub.with_state(|state| {
            state.set_dbc(Arc::clone(&dbc));
            select(state, &dbc, CanId::standard(0x123).unwrap(), "Throttle")
        });
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        let mut ingest = BoundedIngest::new(test_support::SRC, IngestConfig::new(4, 8, 1).unwrap());
        let (_, receiver) = ingest.subscribe(IngestOverflow::DropNewest, 8).unwrap();
        ingest.start().unwrap();
        let frames = virtual_frames(3);
        let mut retained = Vec::new();
        for event in &frames {
            ingest.push(*event).unwrap();
        }
        ingest.flush().unwrap();
        while let Ok(batch) = receiver.try_recv() {
            retained.push(batch);
        }
        assert_eq!(retained.len(), 3);
        // The history releases the middle batch before the decoder runs.
        let decoder_paused = lock(&hub.shared.state);
        for batch in &retained {
            feed.submit_batch(batch);
        }
        retained.remove(1);
        drop(decoder_paused);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let done = hub.with_state(|state| state.counters().retention_lost_frames == 4);
            let samples = hub.with_state(|state| {
                state
                    .series()
                    .iter()
                    .find(|series| series.meta.key == key)
                    .map_or(0, Series::len)
            });
            if done && samples == 3 {
                break;
            }
            assert!(Instant::now() < deadline, "decoder did not finish");
            thread::sleep(Duration::from_millis(2));
        }
        hub.with_state(|state| {
            let series = state.series().iter().find(|s| s.meta.key == key).unwrap();
            let readings: Vec<_> = series
                .samples()
                .iter()
                .map(|s| s.observation.reading)
                .collect();
            assert!(matches!(readings[0], MeasurementReading::Valid { .. }));
            assert_eq!(readings[1], MeasurementReading::Gap);
            assert!(matches!(readings[2], MeasurementReading::Valid { .. }));
            assert_eq!(state.counters().discontinuities, 1);
        });
    }

    #[test]
    fn shutdown_cancels_busy_feed_and_releases_retained_snapshot() {
        let hub = SignalHub::with_capacity(2).unwrap();
        let (_, _, dbc) = demo_state(2);
        let snapshot = Arc::downgrade(&dbc);
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&dbc));
            select(state, &dbc, CanId::standard(0x123).unwrap(), "Throttle");
        });
        drop(dbc);
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        let worker_feed = feed.clone();
        let (started, ready) = mpsc::sync_channel(0);
        let producer = thread::spawn(move || {
            let frame = virtual_frames(1)[0];
            worker_feed.submit_iter((0..).map(|i| {
                if i == FRAMES_PER_CHUNK {
                    started.send(()).unwrap();
                }
                frame
            }));
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(hub);
        producer.join().unwrap();
        assert!(feed.admission().is_none());
        assert!(snapshot.upgrade().is_none());
    }

    #[test]
    fn type_labels_describe_widths() {
        let (_state, library, _snapshot) = demo_state(1);
        let slot = &library.slots()[0];
        let message = slot.entry.message(CanId::standard(0x123).unwrap()).unwrap();
        assert_eq!(type_label(&message.message.signals[0]), "8-bit int");
    }
}
