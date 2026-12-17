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

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::SessionHandle,
    can::{CanFrame, CanId},
    dbc::{
        import::{DbcMessage, DbcSignal, DbcValueEntry},
        signal::DbcValueType,
        DbcCatalog, DbcSourceId,
    },
    event::{ChannelId, Observed, RawEventId},
    measurement::{
        history::{fair_capacity, HistorySample, LiveHistory, PushOutcome, DEFAULT_HISTORY_BYTES},
        xcp::{XcpAcquisition, XcpBatch},
        MeasurementKey, MeasurementObjectKey as SignalKey, MeasurementObservation,
        MeasurementReading, MeasurementSample, MeasurementScalar, MeasurementSessionId,
        MeasurementSourceId, ReplaySessionId, SampleProvenance,
    },
    time::{ClockDomainId, EventTimestamp},
    SourceId,
};

use crate::dbc_library::{build_catalog, DbcSet};

/// Samples retained per signal; older samples are overwritten and counted.
pub const SAMPLE_CAPACITY: usize = 16_384;
/// Signals that can be decoded and plotted at once.
pub const MAX_SELECTED: usize = 16;
/// Pending frame chunks between acquisition and the decode thread.
pub const QUEUE_CHUNKS: usize = 64;
/// A value older than this (data time) is classified as stale.
pub const STALE_AFTER_S: f64 = 1.0;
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
#[derive(Clone, Debug)]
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
    history: LiveHistory<Sample>,
}

impl Series {
    /// Creates an empty ring of `capacity` samples (at least one).
    #[must_use]
    fn new(meta: SeriesMeta, bus: Bus, capacity: usize, key: Option<MeasurementKey>) -> Self {
        Self {
            meta,
            bus,
            key,
            history: LiveHistory::new(capacity),
        }
    }

    /// The qualified identity assigned by the active acquisition owner.
    #[must_use]
    pub fn measurement_key(&self) -> Option<&MeasurementKey> {
        self.key.as_ref()
    }

    /// Appends a sample, keeping the ring bounded and time-ordered.
    pub fn push(&mut self, sample: Sample) -> PushOutcome {
        self.history.push(sample)
    }

    /// Independent most recent sample, valid or not.
    #[must_use]
    pub fn latest(&self) -> Option<&Sample> {
        self.history.latest()
    }

    /// Samples evicted from this series, not capture loss.
    #[must_use]
    pub fn evicted(&self) -> u64 {
        self.history.evicted()
    }

    /// Invalid samples admitted so far.
    #[must_use]
    pub fn invalid(&self) -> u64 {
        self.history.invalid()
    }

    /// Retained samples in time order.
    #[must_use]
    pub fn samples(&self) -> &VecDeque<Sample> {
        self.history.samples()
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
        self.history.time_range()
    }

    /// Last sample at or before `t` (zero-order hold).
    #[must_use]
    pub fn sample_at(&self, t: f64) -> Option<&Sample> {
        self.history.sample_at(t)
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
}

/// Why a signal could not be selected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectError {
    /// Already selected.
    Duplicate,
    /// [`MAX_SELECTED`] reached.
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
    /// Short label such as `src1/ch0`.
    #[must_use]
    pub fn label(self) -> String {
        format!("src{}/ch{}", self.source, self.channel)
    }
}

/// Upper bound on series (selected signals times observed buses).
pub const MAX_SERIES: usize = 64;

/// Mutable store contents guarded by the hub's mutex.
///
/// The *selection* names signals (DBC, message, name). A series is created
/// lazily for every `(source, channel)` on which a selected signal is
/// observed, so frames of different channels never interleave
/// (REQ-DBC-008).
#[derive(Debug)]
pub struct StoreState {
    selection: Vec<SeriesMeta>,
    series: Vec<Series>,
    capacity: usize,
    counters: Counters,
    origin: Option<(ClockDomainId, u64)>,
    newest_t: Option<f64>,
    last_frame: Option<Instant>,
    revision: u64,
    data_generation: u64,
    artifact_revision: u64,
    session: Option<MeasurementSessionId>,
    xcp: Option<Arc<XcpAcquisition>>,
    dbc: Arc<DbcSet>,
}

impl StoreState {
    /// Creates an empty store with `capacity` samples per series.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            selection: Vec::new(),
            series: Vec::new(),
            capacity: fair_capacity::<Sample>(DEFAULT_HISTORY_BYTES, MAX_SERIES, capacity)
                .expect("default history budget covers the bounded series count"),
            counters: Counters::default(),
            origin: None,
            newest_t: None,
            last_frame: None,
            revision: 0,
            data_generation: 0,
            artifact_revision: 0,
            session: None,
            xcp: None,
            dbc: Arc::new(Vec::new()),
        }
    }

    /// Observed series (selected signal x bus), in creation order.
    #[must_use]
    pub fn series(&self) -> &[Series] {
        &self.series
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
                    labels: Vec::new(),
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

    /// The latest-value freshness, including provider retirement.
    #[must_use]
    pub fn freshness(&self, series: &Series) -> Freshness {
        if self.object_available(&series.meta.key) {
            classify(self.effective_age(series), STALE_AFTER_S)
        } else {
            Freshness::Unavailable
        }
    }

    /// Selected signals, whether or not data has been observed yet.
    #[must_use]
    pub fn selection(&self) -> &[SeriesMeta] {
        &self.selection
    }

    /// Time of an exact retained decoded event, restricted to its message and bus.
    /// No time-domain inference is used; unavailable events return `None`.
    #[must_use]
    pub fn time_for_event(&self, event: &Observed<CanFrame>) -> Option<f64> {
        self.time_for_selected_event(event, |_| true)
    }

    /// Restricts exact-event lookup to the requesting view's subscriptions.
    pub(crate) fn time_for_selected_event(
        &self,
        event: &Observed<CanFrame>,
        includes: impl Fn(&SignalKey) -> bool,
    ) -> Option<f64> {
        self.series
            .iter()
            .filter(|series| {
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
                            .is_some_and(|key| key.response_id() == event.value.id()))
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

    /// Counters excluding the queue drop count (owned by the hub).
    #[must_use]
    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// Data time of the newest frame seen since the epoch start.
    #[must_use]
    pub fn newest_time(&self) -> Option<f64> {
        self.newest_t
    }

    /// Whether `key` is selected.
    #[must_use]
    pub fn is_selected(&self, key: &SignalKey) -> bool {
        self.selection.iter().any(|meta| &meta.key == key)
    }

    /// Age of the latest sample of `series` relative to the newest frame
    /// (data time only).
    #[must_use]
    pub fn age_of(&self, series: &Series) -> Option<f64> {
        let latest = series.latest()?;
        Some((self.newest_t? - latest.t).max(0.0))
    }

    /// Wall-clock seconds since the decoder last saw any frame.
    #[must_use]
    pub fn idle_s(&self) -> f64 {
        self.last_frame.map_or(0.0, |at| at.elapsed().as_secs_f64())
    }

    /// Data-time age plus idle time, so a silent source also goes stale.
    #[must_use]
    pub fn effective_age(&self, series: &Series) -> Option<f64> {
        if !self.object_available(&series.meta.key) {
            return None;
        }
        self.age_of(series).map(|age| age + self.idle_s())
    }

    /// Selects a signal for decoding.
    pub fn select(&mut self, mut meta: SeriesMeta) -> Result<(), SelectError> {
        if self.is_selected(&meta.key) {
            return Err(SelectError::Duplicate);
        }
        if self.selection.len() >= MAX_SELECTED {
            return Err(SelectError::LimitReached);
        }
        meta.color = (0..MAX_SELECTED)
            .find(|slot| self.selection.iter().all(|other| other.color != *slot))
            .unwrap_or(0);
        self.selection.push(meta);
        self.revision += 1;
        Ok(())
    }

    /// Removes a signal with all its per-bus series.
    pub fn deselect(&mut self, key: &SignalKey) {
        let before = self.selection.len();
        self.selection.retain(|meta| &meta.key != key);
        self.series.retain(|series| &series.meta.key != key);
        if self.selection.len() != before {
            self.revision += 1;
        }
    }

    /// Removes every signal of a DBC that is no longer loaded.
    pub fn retain_dbcs(&mut self, loaded: impl Fn(u64) -> bool) {
        let before = self.selection.len();
        let keep = |key: &SignalKey| key.dbc_source().is_none_or(|id| loaded(id.get()));
        self.selection.retain(|meta| keep(&meta.key));
        self.series.retain(|series| keep(&series.meta.key));
        if self.selection.len() != before {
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

    /// Clears samples, series, counters and the time origin; keeps selection.
    pub fn reset_data(&mut self) {
        self.data_generation = self.data_generation.wrapping_add(1);
        self.series.clear();
        self.session = None;
        self.xcp = None;
        self.counters = Counters::default();
        self.origin = None;
        self.newest_t = None;
        self.last_frame = None;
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
            meta.color = (0..MAX_SERIES)
                .find(|slot| self.series.iter().all(|series| series.meta.color != *slot))
                .unwrap_or(0);
        }
        let artifact_revision = if key.as_xcp().is_some() {
            self.xcp.as_ref()?.generation()
        } else {
            self.artifact_revision
        };
        let qualified = self.session.map(|session| MeasurementKey {
            source: MeasurementSourceId {
                session,
                source: SourceId::new(bus.source),
                channel: ChannelId::new(bus.channel),
                artifact_revision,
                data_generation: self.data_generation,
            },
            object: key.clone(),
        });
        self.series
            .push(Series::new(meta, bus, self.capacity, qualified));
        Some(self.series.len() - 1)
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
    fn process_xcp(&mut self, batch: XcpBatch) {
        self.counters.provider_dropped_samples += batch.dropped;
        if !batch.acquisition.is_active() {
            self.counters.foreign_samples += batch.samples.len() as u64;
            return;
        }
        if self
            .xcp
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &batch.acquisition))
        {
            self.series
                .retain(|series| series.meta.key.as_xcp().is_none());
            self.xcp = Some(Arc::clone(&batch.acquisition));
        }
        let Some(session) = self.session else {
            return;
        };
        for (index, observation) in batch.samples {
            let Some(descriptor) = batch.acquisition.descriptors().get(index) else {
                self.counters.foreign_samples += 1;
                continue;
            };
            let SampleProvenance::XcpDaq {
                event_id,
                channel,
                origin,
                message,
            } = observation.provenance
            else {
                self.counters.foreign_samples += 1;
                continue;
            };
            if origin.signal != index as u64 + 1
                || channel != descriptor.key.channel()
                || message != descriptor.key.response_id()
            {
                self.counters.foreign_samples += 1;
                continue;
            }
            let Some(selection) = self
                .selection
                .iter()
                .position(|meta| meta.key.as_xcp() == Some(&descriptor.key))
            else {
                continue;
            };
            let Some(t) = self.project_time(observation.timestamp) else {
                continue;
            };
            self.newest_t = Some(self.newest_t.map_or(t, |newest| newest.max(t)));
            self.last_frame = Some(Instant::now());
            let bus = Bus {
                source: event_id.source.get(),
                channel: channel.get(),
            };
            let source = MeasurementSourceId {
                session,
                source: event_id.source,
                channel,
                artifact_revision: batch.acquisition.generation(),
                data_generation: self.data_generation,
            };
            let Some(series_index) = self.series_index_from_selection(selection, bus) else {
                continue;
            };
            let series = &mut self.series[series_index];
            if series.measurement_key().is_none_or(|expected| {
                expected.source != source
                    || expected.object.as_xcp() != Some(&descriptor.key)
                    || MeasurementSample::bind(expected, expected, &observation).is_none()
            }) {
                self.counters.foreign_samples += 1;
                continue;
            }
            let sample = Sample {
                observation,
                t,
                label: NO_LABEL,
            };
            if !sample.valid() {
                self.counters.decode_errors += 1;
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
    }
}

/// Decodes frames into a [`StoreState`]; owned by the decode thread.
#[derive(Default)]
pub struct Decoder {
    revision: Option<u64>,
    dbc: Option<Arc<DbcSet>>,
    catalogs: HashMap<(SourceId, ChannelId), Option<DbcCatalog<Arc<DbcMessage>>>>,
    wanted: HashMap<CanId, Vec<SignalKey>>,
}

impl Decoder {
    fn refresh(&mut self, state: &StoreState) {
        if self.revision == Some(state.revision) {
            return;
        }
        self.revision = Some(state.revision);
        if !self
            .dbc
            .as_ref()
            .is_some_and(|dbc| Arc::ptr_eq(dbc, &state.dbc))
        {
            self.catalogs.clear();
            self.dbc = Some(Arc::clone(&state.dbc));
        }
        self.wanted.clear();
        for meta in &state.selection {
            if let Some(key) = meta.key.as_dbc() {
                self.wanted
                    .entry(key.message)
                    .or_default()
                    .push(meta.key.clone());
            }
        }
    }

    #[cfg(test)]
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
        if !events.is_empty() {
            state.last_frame = Some(Instant::now());
        }
        for (position, event) in events.iter().enumerate() {
            let t = if let Some(ns) = timeline_ns.and_then(|times| times.get(position)) {
                *ns as f64 / 1e9
            } else {
                let Some(t) = state.project_time(event.timestamp) else {
                    continue;
                };
                t
            };
            state.newest_t = Some(state.newest_t.map_or(t, |newest| newest.max(t)));
            let frame = &event.value;
            if frame.flags().remote {
                continue;
            }
            let Some(targets) = self.wanted.get(&frame.id()) else {
                continue;
            };
            let key = (event.id.source, event.channel);
            let dbc = &self.dbc;
            let catalog = self.catalogs.entry(key).or_insert_with(|| {
                dbc.as_ref()
                    .and_then(|set| build_catalog(set, key.0, key.1).ok())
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
            let bus = Bus {
                source: event.id.source.get(),
                channel: event.channel.get(),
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
                            let reading = MeasurementReading::dbc(value.raw, value.physical);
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
                            let observation =
                                MeasurementObservation::from_dbc_frame(event, reading);
                            Sample {
                                observation,
                                t,
                                label,
                            }
                        }
                        Err(_) => {
                            state.counters.decode_errors += 1;
                            Sample {
                                observation: MeasurementObservation::from_dbc_frame(
                                    event,
                                    MeasurementReading::Invalid,
                                ),
                                t,
                                label: NO_LABEL,
                            }
                        }
                    };
                    // Production chunks are owner-qualified before decoding;
                    // retain only observations matching that series' source.
                    if series.measurement_key().is_some_and(|key| {
                        MeasurementSample::bind(key, key, &sample.observation).is_none()
                    }) {
                        state.counters.foreign_samples += 1;
                        continue;
                    }
                    match series.push(sample) {
                        PushOutcome::Stored => state.counters.decoded_samples += 1,
                        PushOutcome::Evicted => {
                            state.counters.decoded_samples += 1;
                            state.counters.evicted_samples += 1;
                        }
                        PushOutcome::OutOfOrder => state.counters.out_of_order += 1,
                    }
                }
            }
        }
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
    events: Vec<Observed<CanFrame>>,
    /// Optional caller-defined time axis in nanoseconds, one per event.
    timeline_ns: Option<Vec<u64>>,
    xcp: Option<XcpBatch>,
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
    shutdown: AtomicBool,
}

impl Shared {
    fn reset_locked(&self, state: &mut StoreState) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.queue_dropped.store(0, Ordering::SeqCst);
        self.queue_dropped_samples.store(0, Ordering::SeqCst);
        state.reset_data();
    }

    fn reset(&self) {
        self.reset_locked(&mut lock(&self.state));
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
    sender: SyncSender<Chunk>,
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
            sender: self.sender.clone(),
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

    /// Offers frames to the decoder; never blocks and never allocates when no
    /// signal is selected, another origin is active, or this owner is stale.
    pub fn submit(&self, events: &[Observed<CanFrame>]) {
        self.submit_iter(events.iter().copied());
    }

    /// Like [`submit`](Self::submit) for an iterator of frames.
    pub fn submit_iter(&self, events: impl Iterator<Item = Observed<CanFrame>>) {
        let Some((producer, epoch)) = self.admission() else {
            return;
        };
        self.send(producer, epoch, events.collect(), None);
    }

    /// Delivers replayed frames with their time in nanoseconds relative to
    /// the recording start, so the plot axis stays recording-relative
    /// across seeks.
    pub fn submit_timeline(&self, events: impl Iterator<Item = (Observed<CanFrame>, u64)>) {
        let Some((producer, epoch)) = self.admission() else {
            return;
        };
        let (events, times): (Vec<_>, Vec<_>) = events.unzip();
        self.send(producer, epoch, events, Some(times));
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
        let Some(producer) = self.producer else {
            return;
        };
        let epoch = self.shared.epoch.load(Ordering::SeqCst);
        if self.origin != FeedOrigin::Live
            || !self.accepts_owner(producer, epoch)
            || !batch.acquisition.is_active()
        {
            return;
        }
        let count = (batch.samples.len() as u64).saturating_add(batch.dropped);
        let chunk = Chunk {
            epoch,
            origin: self.origin,
            producer,
            events: Vec::new(),
            timeline_ns: None,
            xcp: Some(batch),
        };
        if self.sender.try_send(chunk).is_err() && self.accepts_owner(producer, epoch) {
            self.shared
                .queue_dropped_samples
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    fn admission(&self) -> Option<(Producer, u64)> {
        let producer = self.producer?;
        let epoch = self.shared.epoch.load(Ordering::SeqCst);
        self.accepts(producer, epoch).then_some((producer, epoch))
    }

    fn send(
        &self,
        producer: Producer,
        epoch: u64,
        events: Vec<Observed<CanFrame>>,
        timeline_ns: Option<Vec<u64>>,
    ) {
        if events.is_empty() || !self.accepts(producer, epoch) {
            return;
        }
        let count = events.len() as u64;
        let chunk = Chunk {
            epoch,
            origin: self.origin,
            producer,
            events,
            timeline_ns,
            xcp: None,
        };
        match self.sender.try_send(chunk) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                if self.accepts(producer, epoch) {
                    self.shared
                        .queue_dropped
                        .fetch_add(count, Ordering::Relaxed);
                }
            }
        }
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
    sender: SyncSender<Chunk>,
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
            shutdown: AtomicBool::new(false),
        });
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CHUNKS);
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("signal-decode".into())
            .spawn(move || run_worker(&worker_shared, &receiver))?;
        Ok(Self {
            shared,
            sender,
            worker: Some(worker),
        })
    }

    /// Creates a feed handle for an acquisition path.
    #[must_use]
    pub fn feed(&self, origin: FeedOrigin) -> SignalFeed {
        SignalFeed {
            shared: Arc::clone(&self.shared),
            sender: self.sender.clone(),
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
        let artifact_revision = state.artifact_revision;
        let result = f(&mut state);
        if state.artifact_revision != artifact_revision {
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
    /// Stops and joins the decode thread. Feeds that outlive the hub keep
    /// working as no-ops: their queue has no receiver and drops are counted.
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(shared: &Shared, receiver: &Receiver<Chunk>) {
    let mut decoder = Decoder::default();
    while !shared.shutdown.load(Ordering::SeqCst) {
        let chunk = match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(chunk) => chunk,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let mut state = lock(&shared.state);
        if chunk.epoch != shared.epoch.load(Ordering::SeqCst)
            || !shared.active_origin(chunk.origin)
            || !shared.owns(chunk.origin, chunk.producer)
        {
            continue;
        }
        state.session = Some(chunk.producer.session);
        if let Some(batch) = chunk.xcp {
            state.process_xcp(batch);
        } else {
            decoder.process_timed(&mut state, &chunk.events, chunk.timeline_ns.as_deref());
        }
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

/// Helpers shared by the headless tests of the signal modules.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use canexus_core::{
        event::{EventDirection, RawEventId},
        time::{EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
        virtual_can::fixtures,
    };

    pub(crate) const SRC: SourceId = SourceId::new(1);

    pub(crate) fn observed(
        frame: CanFrame,
        channel: u32,
        ms: u64,
        sequence: u64,
    ) -> Observed<CanFrame> {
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
    pub(crate) fn virtual_frames(rounds: u64) -> Vec<Observed<CanFrame>> {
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
    use super::test_support::{observed, virtual_frames};
    use super::*;
    use crate::dbc_library::{import_text, ChannelScope, DbcLibrary, DEMO_DBC};
    use canexus_core::can::CanFrameFlags;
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
        for index in 0..MAX_SELECTED {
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
    fn idle_source_makes_values_stale_by_wall_clock() {
        let (mut state, _library, dbc) = demo_state(4);
        let id = CanId::standard(0x123).unwrap();
        let key = select(&mut state, &dbc, id, "Throttle");
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[2, 0]).unwrap();
        Decoder::default().process(&mut state, &[observed(frame, 0, 0, 0)]);
        let fresh = state.effective_age(series(&state, &key)).unwrap();
        assert!(fresh < 1.0);
        state.last_frame = Some(Instant::now() - Duration::from_secs(3));
        let age = state.effective_age(series(&state, &key)).unwrap();
        assert_eq!(classify(Some(age), STALE_AFTER_S), Freshness::Stale);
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
        assert_eq!(classify(None, STALE_AFTER_S), Freshness::NoData);
        assert_eq!(classify(Some(0.0), STALE_AFTER_S), Freshness::Fresh);
        assert_eq!(classify(Some(1.0), STALE_AFTER_S), Freshness::Fresh);
        assert_eq!(classify(Some(1.0001), STALE_AFTER_S), Freshness::Stale);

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
        assert_eq!(classify(age, STALE_AFTER_S), Freshness::Stale);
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
        old.sender
            .try_send(Chunk {
                epoch: old_epoch,
                origin: FeedOrigin::Live,
                producer: old_producer,
                events: virtual_frames(2),
                timeline_ns: None,
                xcp: None,
            })
            .unwrap_or_else(|_| panic!("fixture queue full"));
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

    #[test]
    fn full_queue_drops_whole_chunks_without_blocking() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(StoreState::new(4)),
            epoch: AtomicU64::new(0),
            selected: AtomicUsize::new(1),
            active: AtomicU8::new(FeedOrigin::Live as u8),
            next_producer: AtomicU64::new(1),
            producers: [AtomicU64::new(0), AtomicU64::new(0)],
            queue_dropped: AtomicU64::new(0),
            queue_dropped_samples: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        });
        let feed = SignalFeed {
            shared: Arc::clone(&shared),
            sender,
            origin: FeedOrigin::Live,
            producer: None,
        }
        .bind_fixture();
        let frames = virtual_frames(1);
        feed.submit(&frames); // fills the single slot
        feed.submit(&frames);
        feed.submit(&frames);
        assert_eq!(shared.queue_dropped.load(Ordering::Relaxed), 8);
        // A reset clears the drop counter.
        feed.reset();
        assert_eq!(shared.queue_dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn type_labels_describe_widths() {
        let (_state, library, _snapshot) = demo_state(1);
        let slot = &library.slots()[0];
        let message = slot.entry.message(CanId::standard(0x123).unwrap()).unwrap();
        assert_eq!(type_label(&message.message.signals[0]), "8-bit int");
    }
}
