use crate::{
    bus_stats::{BusStatsCollector, BusStatsSnapshot, ChannelSetup, PublishOnDrop},
    canopen_live,
    hardware_source::{
        bus_off_active, fatal_text, AuthorizedHardware, BridgeChannel, ChannelRequest,
        HardwareRequest, HardwareStatus, RelayQueuePressure, TxBridge, VECTOR_BACKEND,
    },
    j1939_transport::{TransferCollector, TransferLog},
    recording_controller::{CaptureClock, RecordingTap, CLOCK_DOMAIN, RECORDING_HEADROOM_BATCHES},
    script_tx::ScriptTxQueue,
    send_engine::{
        GeneratorDefinition, JobRegistry, JobTable, RowDefinition, RowId, ScriptOwner, TxCommand,
        TxEngine, TxStatus, TxTarget,
    },
    service_link::{
        service_channel, LiveService, ScriptPort, ServiceEnds, ServiceLink, ServiceWorker,
        SharedService, Target,
    },
    signal_store::SignalFeed,
    trigger_actions::{dispatch, LoggingQueue, ScriptQueue},
    trigger_host::{
        values::MeasuredValues, LoggingRequest, ScriptRequest, TriggerCommand, TriggerHost,
        TriggerStatus,
    },
    tx_service::{
        project_facts, DesktopProjectInfo, DesktopTraceProvider, DesktopTxAuthority, GateShared,
        ServiceStartGate, TraceView, TxGate,
    },
};
use canexus_core::{
    app_service::{
        AppService, Command, Origin, Permission, PhysicalStartError, PhysicalStartRequest,
        PhysicalStarter, ProjectHandle, Reply, Scope, ServiceError, SessionHandle, TxEndpoint,
        SERVICE_VERSION,
    },
    can::{
        bus_event::{BusEventRing, BusEventSet},
        CanFrame,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{
        BatchBudget, BoundedIngest, IngestConfig, IngestError, MemoryProfile, ResourceManager,
    },
    recording::pcapng::{PcapNgClock, PcapNgInterface},
    script_ipc::ScriptTxAction,
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider, Transport},
        CaptureSession, FlushClock, Generation, SessionConfig, SessionError, SessionStatus,
        Subscription, TypedCaptureInput,
    },
    statistics::bus_load::BusBitrates,
    time::{ClockDomainId, TimestampResolution},
    trace_history::{HistoryLimits, SequenceAnchor, TraceHistory},
    trace_spill::{SpillConfig, SpillGap, TraceSpill},
    transmit::{DisposeReason, TxFailure},
    virtual_can::{fixtures, VirtualCanAdapter, VirtualCanFixture},
    SourceId,
};
use canexus_hardware::worker::{CaptureWorker, Phase, WorkerConfig};
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc, Arc, Mutex, MutexGuard, PoisonError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) const SOURCE: SourceId = SourceId::new(1);
pub const ROW_LIMIT: usize = 2048;
const PERIOD: Duration = Duration::from_millis(75);
const CAPTURE_QUEUE_BATCHES: usize = 128;
/// Longest wait for the signal decoder when a capture stops.
const SIGNAL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Batches one script channel may fall behind before frames are dropped and
/// counted for that script only.
pub(crate) const SCRIPT_QUEUE_BATCHES: usize = 128;
/// Script receivers next to the capture worker.
const SCRIPT_CONSUMERS: usize = canexus_core::script_engine::MAX_SCRIPT_SESSIONS
    * canexus_core::script_ipc::MAX_SCRIPT_CAN_CHANNELS;
/// Batches the spill writer may queue; reserved in the RAM headroom.
const SPILL_QUEUE_BATCHES: usize = 8;
/// Longest wait for the spill writer to drain and seal at capture stop.
const SPILL_STOP_WAIT: Duration = Duration::from_secs(5);
/// Longest wait for the disk writer to let go of its file on a discard.
const SPILL_CLEAR_WAIT: Duration = Duration::from_secs(10);
/// Commands the UI may queue for the transmit engine; the UI never blocks.
const TX_COMMAND_QUEUE: usize = 64;
/// Commands the UI may queue for the trigger host; the UI never blocks.
const TRIGGER_COMMAND_QUEUE: usize = 64;
/// Send rows the worker-side job registry keeps.
pub const MAX_JOB_ROWS: usize = crate::send_model::MAX_ROWS;
/// Trigger commands applied per worker iteration.
const TRIGGER_COMMAND_BATCH: usize = 64;
/// Delivered batches the trigger host evaluates per worker iteration.
const TRIGGER_BATCHES_PER_PASS: usize = 64;
/// Time budget of the trigger evaluation per worker iteration.
const TRIGGER_TIME_BUDGET: Duration = Duration::from_millis(2);
/// Batches waiting for trigger evaluation before the oldest are shed.
const TRIGGER_BACKLOG_LIMIT: usize = 512;
/// Longest idle wait of the worker, bounding stop and command latency.
const MAX_WAIT: Duration = Duration::from_millis(10);
/// Delay between a new observation and the next Trace publication.
const PUBLISH_DELAY: Duration = Duration::from_millis(20);
/// Bus events retained per session (error frames and state transitions are
/// rare next to frames; a storm overwrites the oldest and is counted).
pub const BUS_EVENT_RING_CAPACITY: usize = 4096;
/// Bus events moved from one worker per loop pass.
const BUS_EVENT_DRAIN: usize = 256;
/// Transmit frames emitted per worker iteration.
const TX_BATCH: usize = 16;
/// Most frames of the simulated ECUs in one worker pass, so that a long
/// response never crowds out the other senders of the virtual bus.
const ECU_FRAMES_PER_PASS: usize = 16;
/// Minimum spacing of published transmit status snapshots.
const STATUS_INTERVAL: Duration = Duration::from_millis(20);
/// Upper bound for waiting on the previous archive before reporting an error.
const RELEASE_WAIT: Duration = Duration::from_secs(30);
const MIB: usize = 1024 * 1024;
const DEFAULT_RAM_MIB: usize = 1024;
const MIN_RAM_MIB: usize = 16;
pub type PageRequests = [SequenceAnchor; 2];

/// Uses an explicit machine-local environment override, or an available-memory
/// estimate on Linux. Windows uses a conservative default pending OS telemetry.
pub fn configured_manager() -> Result<ResourceManager, String> {
    let profile = match std::env::var("CANEXUS_RAM_MIB") {
        Ok(value) => {
            let mib = value
                .parse::<usize>()
                .map_err(|_| "CANEXUS_RAM_MIB must be a positive integer".to_owned())?;
            manual_profile(mib)?
        }
        Err(std::env::VarError::NotPresent) => automatic_profile(available_ram_bytes())?,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("CANEXUS_RAM_MIB is not valid Unicode".to_owned());
        }
    };
    Ok(ResourceManager::new(profile))
}

/// Test-only environment variable that caps Trace retention to this many
/// ingest batches (acceptance tests of visible eviction, REQ-TRACE-024/050).
/// Not a product setting: it is undocumented in the UI, only ever lowers the
/// budget, and an invalid or zero value is ignored.
pub(crate) const RETENTION_TEST_ENV: &str = "CANEXUS_TEST_RETENTION_BATCHES";

/// Status text while the test-only retention cap is set, so a stray
/// environment variable is visible in the UI. Read once per process.
pub(crate) fn retention_test_cap_label() -> Option<&'static str> {
    static LABEL: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LABEL
        .get_or_init(|| {
            let value = std::env::var(RETENTION_TEST_ENV).ok()?;
            (apply_retention_test_cap(usize::MAX, 1, Some(&value)) != usize::MAX)
                .then(|| format!("Test retention cap active: {value} batches"))
        })
        .as_deref()
}

/// Lowers `retention_bytes` to `batches` ingest batches when `value` parses
/// to a positive count; otherwise returns it unchanged.
pub(crate) fn apply_retention_test_cap(
    retention_bytes: usize,
    batch_bytes: usize,
    value: Option<&str>,
) -> usize {
    value
        .and_then(|text| text.trim().parse::<usize>().ok())
        .filter(|batches| *batches > 0)
        .and_then(|batches| batches.checked_mul(batch_bytes))
        .map_or(retention_bytes, |cap| cap.min(retention_bytes))
}

fn automatic_profile(headroom: Option<usize>) -> Result<MemoryProfile, String> {
    let Some(bytes) = headroom else {
        return manual_profile(DEFAULT_RAM_MIB);
    };
    MemoryProfile::automatic(bytes)
        .filter(|profile| profile.total_bytes() >= MIN_RAM_MIB * MIB)
        .ok_or_else(|| {
            format!(
                "Available headroom ({} MiB) is too small for the minimum {MIN_RAM_MIB} MiB managed RAM profile",
                bytes / MIB
            )
        })
}

pub(crate) fn manual_profile(mib: usize) -> Result<MemoryProfile, String> {
    let total = mib
        .checked_mul(MIB)
        .filter(|_| mib >= MIN_RAM_MIB)
        .ok_or("Managed RAM must be at least 16 MiB and fit the address space")?;
    MemoryProfile::new(total, total / 16, total / 16)
        .ok_or_else(|| "Invalid managed RAM profile".to_owned())
}

#[cfg(target_os = "linux")]
fn available_ram_bytes() -> Option<usize> {
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|meminfo| meminfo_available_bytes(&meminfo));
    match (host, current_cgroup_headroom()) {
        (Some(host), Some(cgroup)) => Some(host.min(cgroup)),
        (Some(host), None) => Some(host),
        (None, Some(cgroup)) => Some(cgroup),
        (None, None) => None,
    }
}

#[cfg(target_os = "linux")]
fn meminfo_available_bytes(meminfo: &str) -> Option<usize> {
    let kib = meminfo.lines().find_map(|line| {
        let value = line.strip_prefix("MemAvailable:")?;
        value.split_whitespace().next()?.parse::<usize>().ok()
    })?;
    kib.checked_mul(1024)
}

#[cfg(target_os = "linux")]
fn current_cgroup_headroom() -> Option<usize> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let relative = cgroup.lines().find_map(|line| {
        let (controllers, path) = line.split_once(':')?.1.split_once(':')?;
        (controllers.is_empty() && path.starts_with('/')).then_some(path)
    })?;
    let (root, mount) = mountinfo.lines().find_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        if !after.starts_with("cgroup2 ") {
            return None;
        }
        let mut fields = before.split_whitespace();
        Some((fields.nth(3)?, fields.next()?))
    })?;
    let root = std::path::Path::new(root);
    let mount = std::path::Path::new(mount);
    let relative_path = std::path::Path::new(relative);
    let suffix = relative_path.strip_prefix(root).ok()?;
    // Components from procfs are untrusted input. Never allow traversal out of
    // the discovered cgroup mount.
    if suffix
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    cgroup_headroom_at(&mount.join(suffix), mount)
}

#[cfg(target_os = "linux")]
fn cgroup_headroom_at(current: &std::path::Path, mount: &std::path::Path) -> Option<usize> {
    let mut path = current;
    let mut minimum = None;
    loop {
        if let (Ok(limit), Ok(usage)) = (
            std::fs::read_to_string(path.join("memory.max")),
            std::fs::read_to_string(path.join("memory.current")),
        ) {
            if let (Ok(limit), Ok(usage)) =
                (limit.trim().parse::<usize>(), usage.trim().parse::<usize>())
            {
                let headroom = limit.saturating_sub(usage);
                minimum = Some(minimum.map_or(headroom, |value: usize| value.min(headroom)));
            }
        }
        if path == mount {
            break;
        }
        path = path.parent()?;
        if !path.starts_with(mount) {
            return None;
        }
    }
    minimum
}

#[cfg(not(target_os = "linux"))]
fn available_ram_bytes() -> Option<usize> {
    None
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub rows: Arc<[Observed<CanFrame>]>,
    pub(crate) comparison_rows: Arc<[Observed<CanFrame>]>,
    pub anchors: PageRequests,
    pub retained: usize,
    pub oldest: Option<u64>,
    pub newest: Option<u64>,
    pub(crate) archive: Option<Arc<StoppedHistory>>,
    pub accepted: u64,
    pub rejected: u64,
    pub receiver_loss: u64,
    /// Latest producer admission rejection, with source and observed ID bounds.
    pub last_rejection: Option<canexus_core::ingest::BatchLoss>,
    /// Latest receiver delivery loss with original observation timestamps.
    pub last_receiver_loss: Option<canexus_core::ingest::BatchLoss>,
    pub evicted: u64,
    /// Events ever admitted to the RAM history of this session; 0 when the
    /// producer does not count them.
    pub admitted: u64,
    /// RAM events this view hides because the user cleared it; included in
    /// neither `retained` nor `rows`.
    pub(crate) cleared: usize,
    /// Capture queue and shared backing high-water marks from the worker.
    pub pressure: Option<CapturePressure>,
    pub error: Option<String>,
    /// Capture-worker generation, or replay window generation after a seek/range
    /// change. Lets views invalidate pending pages and transient selections.
    pub epoch: u64,
    /// Set while a new capture waits for the previous archive's memory release.
    pub waiting_for_release: bool,
    /// Temporary disk history of this session (REQ-LOG-006), if enabled. The
    /// segments stay queryable after Stop until the next capture replaces
    /// this snapshot or the application exits.
    pub(crate) spill: Option<Arc<TraceSpill>>,
    /// Unavailable ranges of the spilled page shown by each Trace view.
    pub(crate) gaps: [Arc<[SpillGap]>; 2],
    /// Hand-off for whole-history Trace queries of a running capture; the
    /// worker answers it between loop passes. `None` for a stopped capture.
    pub(crate) probe: Option<canexus_core::trace_query::HistoryProbe<CanFrame>>,
    /// The frames come from an opened recording, not from a measurement.
    /// `probe` then covers those shown since the last jump, and this finds
    /// frames in the whole recording.
    pub(crate) replay: Option<crate::replay_find::Finder>,
    /// Of a recording: what is known about the numbers of its frames.
    pub(crate) replay_order: crate::timing_section::ReplayOrder,
    /// Whole-history query state of each Trace view, set per frame by
    /// `trace_query_view::ViewQuery::sync`; never produced by a worker.
    pub(crate) query: [Option<Arc<crate::trace_query_view::QueryView>>; 2],
    /// First-frame timestamp per clock, fixed for the capture (REQ-TRACE-015).
    pub(crate) time_origins: crate::trace_format::TimeOrigins,
    /// Original MDF4 source metadata for frames retained by offline replay.
    pub(crate) original_provenance: crate::replay_window::Provenances,
    /// Validated MDF4 calibration results for retained recorded bus events.
    pub(crate) bus_event_correlations: Arc<
        std::collections::HashMap<
            (RawEventId, ChannelId),
            canexus_core::time::correlation::CorrelatedTimestamp,
        >,
    >,
    /// Bus error frames and controller state transitions of this session,
    /// ordered by hardware time (REQ-TRACE-019). Kept beside, never inside,
    /// the frame history. Direct Vector capture also submits these events to
    /// the separate native recording companion; unsupported routes stay independent.
    pub bus_events: BusEventSet,
    /// J1939 multi-frame messages of this session, linked to their frames.
    pub(crate) transfers: TransferLog,
}

impl Snapshot {
    pub fn comparison_view(&self) -> Self {
        Self {
            rows: Arc::clone(&self.comparison_rows),
            ..self.clone()
        }
    }

    /// The stopped history is immutable. A bounded indexed page does not
    /// scan the complete archive or wait for a capture worker.
    pub fn refresh_archive_pages(&mut self, anchors: PageRequests) -> Result<bool, String> {
        if self.anchors == anchors {
            return Ok(false);
        }
        let Some(history) = &self.archive else {
            return Ok(false);
        };
        (self.rows, self.comparison_rows) = project_pages(history.history(), anchors)?;
        self.anchors = anchors;
        Ok(true)
    }
}

/// Owns the stopped measurement. Free large histories away from the GUI
/// when the last snapshot owner releases the archive.
pub(crate) struct StoppedHistory {
    history: Option<TraceHistory<CanFrame>>,
}

impl StoppedHistory {
    pub(crate) fn history(&self) -> &TraceHistory<CanFrame> {
        self.history.as_ref().expect("live archive")
    }
}

#[cfg(test)]
impl StoppedHistory {
    /// Wraps a history built by a test fixture.
    pub(crate) fn for_test(history: TraceHistory<CanFrame>) -> Self {
        Self {
            history: Some(history),
        }
    }
}

impl Drop for StoppedHistory {
    fn drop(&mut self) {
        if let Some(history) = self.history.take() {
            // If spawning fails, Rust drops the moved closure and its history.
            let _ = thread::Builder::new()
                .name("trace-release".into())
                .spawn(move || drop(history));
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapturePressure {
    pub queue_pending_batches: usize,
    pub queue_pending_events: u64,
    pub queue_overflow_events: u64,
    pub queue_peak_batches: usize,
    pub queue_capacity_batches: usize,
    pub shared_batch_target_bytes: usize,
    pub shared_batch_limit_bytes: usize,
    pub shared_batch_peak_bytes: usize,
}

/// Why a transmit command could not be queued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxSendError {
    /// The bounded command queue is full; try again.
    QueueFull,
    /// The capture worker has ended.
    Closed,
}

/// UI-side handle to the transmit engine of one capture session.
///
/// Sending never blocks; the status is a snapshot published by the worker.
#[derive(Clone)]
pub struct TxLink {
    commands: mpsc::SyncSender<TxCommand>,
    status: Arc<Mutex<TxStatus>>,
    /// Send row definitions for trigger-initiated starts (see
    /// [`Self::publish_jobs`]).
    jobs: JobRegistry,
    /// Safety requests that must never be lost to a full command queue.
    safety: Arc<AtomicU8>,
    /// Where this session transmits.
    target: TxTarget,
    /// The adapters' transmit handles once the hardware workers run (one per
    /// channel). Disarming through them is an atomic store plus a thread wake
    /// (never a driver call), so the UI thread may do it directly.
    adapters: Arc<Mutex<Vec<canexus_hardware::worker::TxHandle>>>,
}

/// Safety flag: stop every job.
const SAFETY_STOP_ALL: u8 = 1;
/// Safety flag: disarm (which also stops every job).
const SAFETY_DISARM: u8 = 2;

impl TxLink {
    /// Queues a command without blocking.
    pub fn send(&self, command: TxCommand) -> Result<(), TxSendError> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => TxSendError::QueueFull,
                mpsc::TrySendError::Disconnected(_) => TxSendError::Closed,
            })
    }

    /// Marks the Send rows as edited and returns the new edit generation.
    /// Until [`Self::publish_jobs_at`] stores that generation the worker
    /// refuses trigger-initiated starts (registry stale).
    pub fn mark_rows_edited(&self) -> u64 {
        self.jobs.rows.mark_edited()
    }

    /// Publishes the Send row definitions of edit generation `generation`
    /// (at most [`MAX_JOB_ROWS`] rows). Never blocks: `false` means the
    /// worker was reading at that moment and the caller retries next frame.
    pub fn publish_jobs_at(&self, rows: BTreeMap<RowId, RowDefinition>, generation: u64) -> bool {
        let mut rows = rows;
        while rows.len() > MAX_JOB_ROWS {
            rows.pop_last();
        }
        self.jobs.rows.replace(rows, generation)
    }

    /// Generator rows and sequences that triggers may start.
    pub(crate) fn generator_jobs(&self) -> &JobTable<GeneratorDefinition> {
        &self.jobs.generators
    }

    /// Marks an edit and publishes `rows` in one step (tests and callers
    /// that have no pending retry).
    #[cfg(test)]
    pub fn publish_jobs(&self, rows: BTreeMap<RowId, RowDefinition>) -> bool {
        let generation = self.mark_rows_edited();
        self.publish_jobs_at(rows, generation)
    }

    /// Requests the central stop. Never lost: it is a flag the worker checks
    /// every loop, independent of the bounded command queue.
    pub fn request_stop_all(&self) {
        self.safety.fetch_or(SAFETY_STOP_ALL, Ordering::SeqCst);
    }

    /// Requests disarming (and stopping every job). Never lost, see
    /// [`Self::request_stop_all`].
    pub fn request_disarm(&self) {
        // Stop every adapter first: frames already queued are reported
        // `Disarmed` without being sent, before the capture thread reacts.
        for handle in self
            .adapters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            handle.disarm();
        }
        self.safety.fetch_or(SAFETY_DISARM, Ordering::SeqCst);
    }

    /// Pending safety flags of a detached link, for tests.
    #[cfg(test)]
    pub(crate) fn pending_safety(&self) -> u8 {
        self.safety.load(Ordering::SeqCst)
    }

    /// The job registry, for tests.
    #[cfg(test)]
    pub(crate) fn job_table(&self) -> &crate::send_engine::JobTable {
        &self.jobs.rows
    }

    /// All rows a trigger can start, for tests.
    #[cfg(test)]
    pub(crate) fn job_registry(&self) -> &JobRegistry {
        &self.jobs
    }

    /// The registered definition of a row, for tests.
    #[cfg(test)]
    pub(crate) fn registered_job(&self, row: RowId) -> Option<RowDefinition> {
        self.jobs.rows.get(row)
    }

    /// A link without a worker, for tests: returns the command receiver.
    #[cfg(test)]
    pub(crate) fn detached() -> (Self, mpsc::Receiver<TxCommand>) {
        let (commands, receiver) = mpsc::sync_channel(TX_COMMAND_QUEUE);
        let link = Self {
            commands,
            status: Arc::new(Mutex::new(TxStatus::default())),
            jobs: JobRegistry::default(),
            safety: Arc::new(AtomicU8::new(0)),
            target: TxTarget::Virtual,
            adapters: Arc::default(),
        };
        (link, receiver)
    }

    /// The transmit target of this session (virtual demo or one physical
    /// hardware channel).
    #[must_use]
    pub const fn target(&self) -> &TxTarget {
        &self.target
    }

    /// Current central TX arm state (not an independent SDO permission).
    pub(crate) fn canopen_armed(&self) -> bool {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .armed
    }

    /// Snapshot of the physical SDO operation, without cloning Send rows.
    pub(crate) fn canopen_status(&self) -> crate::send_engine::canopen::SdoStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .canopen
            .clone()
    }

    /// Live TX readiness and latest XCP link check for this capture.
    pub(crate) fn probe_status(&self) -> (bool, crate::send_engine::xcp::Status) {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        (status.armed && !status.disposed, status.xcp.clone())
    }

    /// Number of running rows and sequences of the Transmit widget.
    pub(crate) fn transmit_jobs(&self) -> usize {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        status.transmit_jobs()
    }

    /// Readiness and Interactive Generator state, without cloning Send rows.
    pub(crate) fn interactive_status(
        &self,
    ) -> (
        bool,
        Option<canexus_core::transmit::interactive::InteractiveSnapshot>,
    ) {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        (status.armed && !status.disposed, status.interactive.clone())
    }

    /// State of all running and recent sequences.
    pub(crate) fn sequence_status(&self) -> crate::send_engine::SeqStatusMap {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        status.sequences.clone()
    }

    /// Latest NMT operation without cloning the ordinary Send state.
    pub(crate) fn nmt_status(&self) -> crate::send_engine::nmt::Status {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nmt
            .clone()
    }

    /// Latest UDS request, without cloning Send rows.
    pub(crate) fn uds_status(&self) -> (bool, crate::send_engine::uds::Status) {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        (status.armed && !status.disposed, status.uds.clone())
    }

    /// Running and latest J1939 requests, without cloning Send rows.
    pub(crate) fn j1939_status(&self) -> (bool, crate::send_engine::j1939::Status) {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        (status.armed && !status.disposed, status.j1939.clone())
    }

    /// Unbound route selection. The capture worker assigns the generation.
    pub(crate) fn canopen_endpoint(
        channel: ChannelId,
        node: canexus_plugin_canopen::canopen::NodeId,
    ) -> canexus_plugin_canopen::canopen::sdo::client::Endpoint {
        canexus_plugin_canopen::canopen::sdo::client::Endpoint {
            source: SOURCE,
            channel,
            node,
            generation: 0,
        }
    }

    /// Latest published transmit status.
    #[must_use]
    pub fn status(&self) -> TxStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Where a capture session gets its frames.
#[derive(Clone, Debug, Default)]
pub enum CaptureSource {
    /// The built-in demo traffic with loop-back transmission.
    #[default]
    Virtual,
    /// The simulated demo vehicle: periodic DBC-described messages on two
    /// virtual channels (see [`crate::vehicle_sim`]) with loop-back
    /// transmission and the simulated XCP ECU.
    VirtualVehicle,
    /// A real adapter channel (Vector XL), opened by the capture worker.
    Hardware(HardwareRequest),
}

/// Source of capture-session identifiers (never reused within a process).
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Source of snapshot epochs, one per capture worker run (never reused).
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Why a trigger command could not be queued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriggerSendError {
    /// The bounded command queue is full; try again.
    QueueFull,
    /// The capture worker has ended.
    Closed,
}

/// UI-side handle to the trigger engine of one capture session.
///
/// Sending never blocks; the status is a snapshot published by the worker.
/// Each capture session has its own engine, so a new session starts without
/// triggers, counters, bookmarks or snapshots.
#[derive(Clone)]
pub struct TriggerLink {
    commands: mpsc::SyncSender<TriggerCommand>,
    status: Arc<Mutex<Arc<TriggerStatus>>>,
    /// Logging requests for the UI thread.
    logging: LoggingQueue,
    /// Script requests for the UI thread.
    scripts: ScriptQueue,
    session: u64,
}

impl TriggerLink {
    /// Queues a command without blocking.
    pub fn send(&self, command: TriggerCommand) -> Result<(), TriggerSendError> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => TriggerSendError::QueueFull,
                mpsc::TrySendError::Disconnected(_) => TriggerSendError::Closed,
            })
    }

    /// Latest published status (a cheap reference-counted snapshot).
    #[must_use]
    pub fn status(&self) -> Arc<TriggerStatus> {
        Arc::clone(&self.status.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Takes the logging requests that firing triggers forwarded (at most
    /// [`crate::trigger_actions::LOGGING_QUEUE_LIMIT`]). The UI applies them on its next frame, so
    /// the latency of StartLogging/StopLogging is one UI frame.
    #[must_use]
    pub fn take_logging(&self) -> Vec<LoggingRequest> {
        self.logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    /// Takes the script requests that firing triggers forwarded (at most
    /// [`crate::trigger_actions::SCRIPT_QUEUE_LIMIT`]); the UI hands them to
    /// the Script Manager on its next frame.
    #[must_use]
    pub fn take_scripts(&self) -> Vec<ScriptRequest> {
        self.scripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    /// Identifier of the capture session this link belongs to.
    #[must_use]
    pub const fn session(&self) -> u64 {
        self.session
    }

    /// A link whose trigger host runs outside the capture worker (offline
    /// replay, DEV-041). Each call is a new trigger session, so the panel
    /// re-sends its definitions. Logging requests are never forwarded.
    pub(crate) fn hosted_elsewhere() -> (Self, TriggerEnds) {
        let (commands, receiver) = mpsc::sync_channel(TRIGGER_COMMAND_QUEUE);
        let status = Arc::new(Mutex::new(Arc::new(TriggerStatus::default())));
        let scripts = ScriptQueue::default();
        let ends = TriggerEnds {
            commands: receiver,
            status: Arc::clone(&status),
            scripts: Arc::clone(&scripts),
        };
        let link = Self {
            commands,
            status,
            logging: LoggingQueue::default(),
            scripts,
            session: NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
        };
        (link, ends)
    }

    /// Replaces the published status, for tests of a detached link.
    #[cfg(test)]
    pub(crate) fn publish_for_test(&self, status: TriggerStatus) {
        *self.status.lock().unwrap() = Arc::new(status);
    }

    /// A link without a worker, for tests: returns the command receiver.
    #[cfg(test)]
    pub(crate) fn detached(session: u64) -> (Self, mpsc::Receiver<TriggerCommand>) {
        let (commands, receiver) = mpsc::sync_channel(TRIGGER_COMMAND_QUEUE);
        let link = Self {
            commands,
            status: Arc::new(Mutex::new(Arc::new(TriggerStatus::default()))),
            logging: LoggingQueue::default(),
            scripts: ScriptQueue::default(),
            session,
        };
        (link, receiver)
    }
}

/// Host-side ends of a [`TriggerLink::hosted_elsewhere`] link.
pub(crate) struct TriggerEnds {
    /// Commands from the panel.
    pub commands: mpsc::Receiver<TriggerCommand>,
    /// Status slot the host publishes into.
    pub status: Arc<Mutex<Arc<TriggerStatus>>>,
    /// Script requests for the UI thread.
    pub scripts: ScriptQueue,
}

pub struct Capture {
    stop: Option<mpsc::SyncSender<()>>,
    /// Also seen by a device open that is still waiting (see `start_hardware`).
    stop_flag: Arc<AtomicBool>,
    /// Pending discard request, see [`Capture::discard_through`].
    discard: Arc<AtomicU64>,
    thread: JoinHandle<()>,
    tx: TxLink,
    triggers: TriggerLink,
    hardware: Arc<Mutex<Vec<HardwareStatus>>>,
    bus_stats: Arc<Mutex<BusStatsSnapshot>>,
    /// DBC message timing configuration for the capture thread (DEV-032).
    timing: crate::msg_timing::TimingRequest,
    canopen_live: Arc<Mutex<canopen_live::Snapshot>>,
    service: ServiceLink,
}

impl Capture {
    #[cfg(test)]
    pub fn start(
        output: Arc<Mutex<Snapshot>>,
        manager: ResourceManager,
        pages: Arc<Mutex<PageRequests>>,
        tap: Arc<RecordingTap>,
        signals: Option<SignalFeed>,
    ) -> io::Result<Self> {
        Self::start_with_spill(output, manager, pages, tap, signals, None)
    }

    /// Starts a capture, optionally with the temporary disk history of
    /// REQ-LOG-006. `None` creates no cache directory and no files.
    #[cfg(test)]
    pub fn start_with_spill(
        output: Arc<Mutex<Snapshot>>,
        manager: ResourceManager,
        pages: Arc<Mutex<PageRequests>>,
        tap: Arc<RecordingTap>,
        signals: Option<SignalFeed>,
        spill: Option<SpillRequest>,
    ) -> io::Result<Self> {
        Self::start_with_source(
            output,
            manager,
            pages,
            tap,
            signals,
            spill,
            CaptureSource::Virtual,
        )
    }

    /// Starts a capture from `source`. A hardware source is opened by the
    /// worker thread, never by the caller; open failures arrive as the
    /// snapshot error.
    pub fn start_with_source(
        output: Arc<Mutex<Snapshot>>,
        manager: ResourceManager,
        pages: Arc<Mutex<PageRequests>>,
        tap: Arc<RecordingTap>,
        signals: Option<SignalFeed>,
        spill: Option<SpillRequest>,
        source: CaptureSource,
    ) -> io::Result<Self> {
        let target = match &source {
            CaptureSource::Virtual | CaptureSource::VirtualVehicle => TxTarget::Virtual,
            CaptureSource::Hardware(request) => request.target(),
        };
        let worker_target = target.clone();
        let adapter_slot: Arc<Mutex<Vec<canexus_hardware::worker::TxHandle>>> = Arc::default();
        let worker_adapter = Arc::clone(&adapter_slot);
        let hardware = Arc::new(Mutex::new(Vec::new()));
        let worker_hardware = Arc::clone(&hardware);
        let bus_stats = Arc::new(Mutex::new(BusStatsSnapshot::default()));
        let worker_bus_stats = Arc::clone(&bus_stats);
        let timing = crate::msg_timing::TimingRequest::default();
        let worker_timing = timing.clone();
        let canopen_live = Arc::new(Mutex::new(canopen_live::Snapshot::default()));
        let worker_canopen_live = Arc::clone(&canopen_live);
        let (stop, command) = mpsc::sync_channel(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop_flag = Arc::clone(&stop_flag);
        let discard = Arc::new(AtomicU64::new(0));
        let worker_discard = Arc::clone(&discard);
        let (tx_commands, tx_receiver) = mpsc::sync_channel(TX_COMMAND_QUEUE);
        let script_tx = Arc::new(ScriptTxQueue::new(tx_commands.clone()));
        let tx_status = Arc::new(Mutex::new(TxStatus::default()));
        let worker_status = Arc::clone(&tx_status);
        let safety = Arc::new(AtomicU8::new(0));
        let worker_safety = Arc::clone(&safety);
        let (trigger_commands, trigger_receiver) = mpsc::sync_channel(TRIGGER_COMMAND_QUEUE);
        let trigger_status = Arc::new(Mutex::new(Arc::new(TriggerStatus::default())));
        let worker_trigger_status = Arc::clone(&trigger_status);
        let jobs = JobRegistry::default();
        let worker_jobs = Arc::clone(&jobs);
        let logging = LoggingQueue::default();
        let worker_logging = Arc::clone(&logging);
        let scripts = ScriptQueue::default();
        let worker_scripts = Arc::clone(&scripts);
        let (service_link, service_ends) = service_channel();
        tap.reset_epoch();
        #[cfg(test)]
        let daq_room = crate::virtual_xcp::DAQ_ROOM.get();
        let thread = thread::Builder::new()
            .name("virtual-can".into())
            .spawn(move || {
                #[cfg(test)]
                crate::virtual_xcp::DAQ_ROOM.set(daq_room);
                let tx = TxPort {
                    commands: &tx_receiver,
                    status: &worker_status,
                    safety: &worker_safety,
                    jobs: &worker_jobs,
                    adapters: &worker_adapter,
                    scripts: &script_tx,
                };
                let triggers = TriggerPort {
                    commands: &trigger_receiver,
                    status: &worker_trigger_status,
                    logging: &worker_logging,
                    scripts: &worker_scripts,
                };
                let _close_scripts = CloseScriptsOnDrop(Arc::clone(&script_tx));
                let result = run(
                    &source,
                    &worker_target,
                    &worker_hardware,
                    &worker_bus_stats,
                    &worker_timing,
                    &worker_canopen_live,
                    &command,
                    &worker_stop_flag,
                    &worker_discard,
                    &output,
                    &manager,
                    &pages,
                    &tap,
                    signals.as_ref(),
                    &tx,
                    &triggers,
                    spill.as_ref(),
                    service_ends,
                );
                if let Err(error) = result {
                    tap.note_capture_failure(&error);
                    output.lock().expect("trace snapshot").error = Some(error);
                }
                tap.reset_epoch();
            })?;
        Ok(Self {
            stop: Some(stop),
            stop_flag,
            discard,
            thread,
            tx: TxLink {
                commands: tx_commands,
                status: tx_status,
                jobs,
                safety,
                target,
                adapters: adapter_slot,
            },
            hardware,
            bus_stats,
            timing,
            canopen_live,
            service: service_link,
            triggers: TriggerLink {
                commands: trigger_commands,
                status: trigger_status,
                logging,
                scripts,
                session: NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
            },
        })
    }

    /// Handle for driving the transmit engine of this session.
    #[must_use]
    pub fn tx(&self) -> TxLink {
        self.tx.clone()
    }

    /// Latest health of the first hardware channel, if this session captures
    /// from an adapter.
    #[cfg(test)]
    #[must_use]
    pub fn hardware_status(&self) -> Option<HardwareStatus> {
        self.hardware_statuses().into_iter().next()
    }

    /// Latest health of every hardware channel (empty for a virtual session),
    /// in assignment order.
    #[must_use]
    pub fn hardware_statuses(&self) -> Vec<HardwareStatus> {
        self.hardware
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Latest per-channel bus statistics of this session (REQ-CAN-013),
    /// published about twice a second by the capture thread.
    #[must_use]
    pub fn bus_statistics(&self) -> BusStatsSnapshot {
        self.bus_stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Publishes the DBC priority set and timeout choice for live message
    /// timing (DEV-032); only a change starts new monitors. Cheap per frame.
    pub fn configure_message_timing(
        &self,
        dbc: &[crate::dbc_library::DbcSlot],
        choice: crate::msg_timing::TimeoutChoice,
    ) {
        self.timing.offer(dbc, choice);
    }

    /// Passive CANopen snapshot independent of the visible Trace page.
    pub(crate) fn canopen_snapshot(&self) -> canopen_live::Snapshot {
        self.canopen_live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Handle for the hidden Access & Audit panel and for entry points that
    /// share this capture's service.
    #[must_use]
    pub fn service(&self) -> ServiceLink {
        self.service.clone()
    }

    /// The running capture's service session for non-blocking entry points
    /// (the CANopen SDO gate); `None` before the capture is up and after it.
    #[must_use]
    pub fn live_service(&self) -> Option<LiveService> {
        self.service.live()
    }

    /// Handle for driving the trigger engine of this session.
    #[must_use]
    pub fn triggers(&self) -> TriggerLink {
        self.triggers.clone()
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(stop) = self.stop.take() {
            self.tx.request_disarm();
            let _ = stop.try_send(());
        }
    }

    /// Asks the worker to release the captured events up to and including
    /// `sequence` from RAM and to delete the temporary disk history. Capture,
    /// recording and transmission continue.
    pub(crate) fn discard_through(&self, sequence: u64) {
        self.discard
            .fetch_max(sequence.saturating_add(1), Ordering::SeqCst);
    }

    pub fn is_stopping(&self) -> bool {
        self.stop.is_none()
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Refuses script frames as soon as the worker ends, on every exit path.
struct CloseScriptsOnDrop(Arc<ScriptTxQueue>);

impl Drop for CloseScriptsOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Worker-side ends of the transmit channel and status slot.
struct TxPort<'a> {
    scripts: &'a Arc<ScriptTxQueue>,
    commands: &'a mpsc::Receiver<TxCommand>,
    status: &'a Mutex<TxStatus>,
    safety: &'a AtomicU8,
    jobs: &'a JobRegistry,
    adapters: &'a Mutex<Vec<canexus_hardware::worker::TxHandle>>,
}

/// Worker-side ends of the trigger channel and status slot.
struct TriggerPort<'a> {
    commands: &'a mpsc::Receiver<TriggerCommand>,
    status: &'a Mutex<Arc<TriggerStatus>>,
    logging: &'a LoggingQueue,
    scripts: &'a ScriptQueue,
}

/// Owns the trigger host for the worker's lifetime. The host sees the
/// unfiltered delivered stream, before any UI filtering or paging. Dropping
/// it completes pending snapshots as incomplete and publishes a final status.
struct TriggerRuntime<'a> {
    host: TriggerHost,
    port: &'a TriggerPort<'a>,
    last_status: Option<Duration>,
    /// Delivered batches not yet evaluated, in order. Evaluation is bounded
    /// per worker iteration so a busy trigger cannot delay transmit polling.
    backlog: VecDeque<TriggerInput>,
    /// Bus events that wait for the frames received before them.
    bus_events: Vec<BusObservation>,
    /// Values of signals that conditions name.
    values: MeasuredValues,
}

/// One item of the trigger backlog.
enum TriggerInput {
    Frames(canexus_core::ingest::SharedBatch<CanFrame>),
    Bus(Vec<BusObservation>),
}

impl TriggerInput {
    fn evaluate(&self, host: &mut TriggerHost, wall: Duration) {
        match self {
            Self::Frames(batch) => host.feed(batch.events(), wall),
            Self::Bus(events) => host.feed_bus(events, wall),
        }
    }
}

impl TriggerRuntime<'_> {
    /// Applies queued UI commands and evaluates a bounded part of the
    /// backlog. The caller dispatches the resulting effects and then calls
    /// [`Self::publish`].
    fn pump(&mut self, now: Duration) {
        for _ in 0..TRIGGER_COMMAND_BATCH {
            match self.port.commands.try_recv() {
                Ok(command) => self.host.apply(command),
                Err(_) => break,
            }
        }
        let began = Instant::now();
        for _ in 0..TRIGGER_BATCHES_PER_PASS {
            let Some(input) = self.backlog.pop_front() else {
                break;
            };
            input.evaluate(&mut self.host, now);
            if began.elapsed() >= TRIGGER_TIME_BUDGET {
                break;
            }
        }
        self.values.follow(&self.host, true);
        // Values are decoded from frames that were queued here before, and
        // time conditions advance between frames only when none waits.
        if self.backlog.is_empty() {
            self.values.pump(&mut self.host, now);
            self.host.tick(now);
        }
    }

    /// Queues a delivered batch for evaluation. The rest is deferred, not
    /// dropped; only a backlog beyond [`TRIGGER_BACKLOG_LIMIT`] sheds its
    /// oldest batches, which the engine then sees as sequence gaps.
    fn feed(&mut self, batch: &canexus_core::ingest::SharedBatch<CanFrame>) {
        self.queue(TriggerInput::Frames(batch.clone()));
    }

    /// Takes a bus event from the hardware. Frames received before it may
    /// not be delivered yet, so it waits for [`Self::queue_bus`].
    fn hold_bus(&mut self, event: BusObservation) {
        if self.bus_events.len() < BUS_EVENT_RING_CAPACITY {
            self.bus_events.push(event);
        } else {
            self.host.shed_bus(1);
        }
    }

    /// Queues the held bus events behind the frames delivered so far.
    fn queue_bus(&mut self) {
        if !self.bus_events.is_empty() {
            let events = std::mem::take(&mut self.bus_events);
            self.queue(TriggerInput::Bus(events));
        }
    }

    fn queue(&mut self, input: TriggerInput) {
        if self.backlog.len() >= TRIGGER_BACKLOG_LIMIT {
            match self.backlog.pop_front() {
                Some(TriggerInput::Frames(shed)) => self.host.shed(shed.len()),
                Some(TriggerInput::Bus(shed)) => self.host.shed_bus(shed.len()),
                None => {}
            }
            self.host.note(
                "Trigger evaluation fell behind the capture; some frames were skipped \
                 (counted as missing events)",
            );
        }
        self.backlog.push_back(input);
    }

    fn publish(&mut self, now: Duration, force: bool) {
        if !force
            && self
                .last_status
                .is_some_and(|last| now < last + STATUS_INTERVAL)
        {
            return;
        }
        if !self.host.take_dirty() && !force {
            return;
        }
        self.last_status = Some(now);
        *self
            .port
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self.host.status();
    }
}

impl Drop for TriggerRuntime<'_> {
    fn drop(&mut self) {
        // Shutdown: evaluate everything still queued before the final flush.
        while let Some(input) = self.backlog.pop_front() {
            input.evaluate(&mut self.host, Duration::ZERO);
        }
        self.host.feed_bus(&self.bus_events, Duration::ZERO);
        self.values.pump(&mut self.host, Duration::ZERO);
        self.host.flush();
        *self
            .port
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self.host.status();
    }
}

/// Owns the engine for the worker's lifetime. Dropping it, on every exit
/// path, disposes all jobs and publishes the final disarmed status
/// (REQ-TX-009).
struct TxRuntime<'a> {
    engine: TxEngine,
    status: &'a Mutex<TxStatus>,
    last_status: Duration,
}

impl TxRuntime<'_> {
    /// Publishes a snapshot when the engine changed, at most once per
    /// [`STATUS_INTERVAL`] unless `force` is set.
    fn publish(&mut self, now: Duration, force: bool) {
        if !force && now < self.last_status + STATUS_INTERVAL {
            return;
        }
        if !self.engine.take_dirty() && !force {
            return;
        }
        self.last_status = now;
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = self.engine.snapshot();
    }
}

impl Drop for TxRuntime<'_> {
    fn drop(&mut self) {
        self.engine.dispose(DisposeReason::AdapterDisconnected);
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = self.engine.snapshot();
    }
}

/// Builds one observation through the virtual adapter, as fixtures do.
fn virtual_event(fixture: VirtualCanFixture, sequence: u64) -> Result<Observed<CanFrame>, String> {
    let resolution =
        TimestampResolution::new(1_000_000, 1).ok_or("Invalid virtual timestamp resolution")?;
    let mut adapter = VirtualCanAdapter::new(
        SOURCE,
        ClockDomainId::new(1),
        resolution,
        std::slice::from_ref(&fixture),
    )
    .map_err(|error| format!("Virtual adapter: {error:?}"))?;
    adapter
        .start()
        .and_then(|()| adapter.advance_to(fixture.at_tick))
        .map_err(|error| format!("Virtual adapter: {error:?}"))?;
    let mut event = adapter
        .next_due()
        .map_err(|error| format!("Virtual adapter: {error:?}"))?
        .ok_or("Virtual adapter produced no event")?;
    event.id.sequence = sequence;
    Ok(event)
}

/// Drain evidence of the simulated XCP ECU's virtual channel, the virtual
/// counterpart of a hardware worker's receive health. The channel counts as
/// drained once every route-relevant frame (local transmissions and simulated
/// ECU responses) submitted on it was delivered to the TX engine; periodic
/// background traffic on other IDs never holds the barrier open, so a busy
/// simulated bus still reaches a drained state between XCP exchanges.
#[derive(Default)]
struct VirtualEvidence {
    /// Last route-relevant submission on the XCP channel.
    relevant: Option<u64>,
    delivered: Option<u64>,
    empty_polls: u64,
}

impl VirtualEvidence {
    /// Records a submission; only route-relevant frames gate the drain.
    fn submitted(&mut self, channel: ChannelId, sequence: u64, relevant: bool) {
        if channel == crate::virtual_xcp::CHANNEL && relevant {
            self.relevant = Some(sequence);
        }
    }

    fn delivered(&mut self, events: &[Observed<CanFrame>]) {
        if let Some(last) = events
            .iter()
            .rev()
            .find(|event| event.channel == crate::virtual_xcp::CHANNEL)
        {
            self.delivered = Some(last.id.sequence);
        }
    }

    fn context(
        &mut self,
        generation: u64,
        armed: bool,
        capture_loss: u64,
    ) -> crate::send_engine::canopen::Context {
        use canexus_hardware::{worker, BusHealth, BusState, ChannelCaps};
        let drained = match (self.relevant, self.delivered) {
            (None, _) => true,
            (Some(relevant), Some(delivered)) => relevant <= delivered,
            (Some(_), None) => false,
        };
        if drained {
            self.empty_polls = self.empty_polls.saturating_add(1);
        }
        let mut health = worker::Health {
            phase: worker::Phase::Running,
            caps: Some(ChannelCaps {
                transmit: true,
                shared_without_init: false,
            }),
            tx_armed: armed,
            bus: BusHealth {
                state: BusState::ErrorActive,
                chip_state_reports: 1,
                ..BusHealth::default()
            },
            last_received_sequence: self.delivered,
            ..worker::Health::default()
        };
        health.rx_drain.empty_polls = self.empty_polls;
        health.rx_drain.through_sequence = if drained { self.delivered } else { None };
        crate::send_engine::canopen::Context {
            source: SOURCE,
            channel: crate::virtual_xcp::CHANNEL,
            generation,
            health,
            capture_loss,
            virtual_bus: true,
            relay: false,
        }
    }
}

/// Submits one frame of the simulated XCP ECU as a virtual Rx observation.
/// Only command responses gate the drain barrier: periodic DTOs keep
/// streaming while later lists are configured or stopped, like background
/// traffic, and a hardware worker also polls empty between them.
fn submit_virtual_rx(
    input: &TypedCaptureInput<CanFrame>,
    evidence: &mut VirtualEvidence,
    sequence: &mut u64,
    tick: u64,
    frame: CanFrame,
    response: bool,
) -> Result<(), String> {
    let fixture = VirtualCanFixture {
        at_tick: tick,
        channel: crate::virtual_xcp::CHANNEL,
        direction: EventDirection::Rx,
        frame,
    };
    let event = virtual_event(fixture, *sequence)?;
    match input.submit(input.generation(), event) {
        Ok(()) => {
            evidence.submitted(crate::virtual_xcp::CHANNEL, *sequence, response);
            *sequence = sequence
                .checked_add(1)
                .ok_or("Virtual sequence exhausted")?;
            Ok(())
        }
        // A dropped response surfaces as capture loss and an XCP timeout.
        Err(SessionError::Ingest(IngestError::BatchBudgetExhausted)) => Ok(()),
        Err(error) => Err(format!("Capture input failed: {error:?}")),
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Validated machine-local request for the temporary disk history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SpillRequest {
    /// Cache directory; never a project directory.
    pub(crate) directory: PathBuf,
    /// Byte quota for all cache segments.
    pub(crate) quota_bytes: u64,
}

/// Segment size for a quota: an eighth, between 1 and 64 MiB.
fn segment_bytes(quota_bytes: u64) -> u64 {
    (quota_bytes / 8).clamp(1 << 20, 64 << 20)
}

fn start_spill(
    request: &SpillRequest,
    anchor_unix_ns: u64,
    capture_clock: CaptureClock,
    channels: &[u32],
) -> Result<TraceSpill, String> {
    let clock = PcapNgClock {
        domain: CLOCK_DOMAIN,
        resolution: capture_clock.resolution,
        anchor_ticks: capture_clock.anchor_ticks,
        anchor_unix_ns,
    };
    TraceSpill::start(SpillConfig {
        directory: request.directory.clone(),
        source: SOURCE,
        interfaces: channels
            .iter()
            .map(|&channel| PcapNgInterface {
                source: SOURCE,
                channel: ChannelId::new(channel),
                clock,
            })
            .collect(),
        quota_bytes: request.quota_bytes,
        segment_bytes: segment_bytes(request.quota_bytes),
        queue_batches: SPILL_QUEUE_BATCHES,
        max_page_rows: ROW_LIMIT,
    })
    .map_err(|error| {
        format!(
            "Cannot start temporary disk history in {}: {error:?}",
            request.directory.display()
        )
    })
}

/// Source ids of the per-channel relay sessions of a multi-channel hardware
/// capture (the main session keeps [`SOURCE`]).
const RELAY_SOURCE_BASE: u64 = 100;
/// Longest wait for one channel to open before the start is abandoned.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// Poll period while waiting for a channel to open.
const OPEN_POLL: Duration = Duration::from_millis(2);
/// Flush period of a relay session (the main session adds its own).
const RELAY_FLUSH: Duration = Duration::from_millis(3);

/// One hardware channel of a session (worker-thread owned).
struct ChannelRuntime {
    worker: CaptureWorker,
    request: ChannelRequest,
    /// Receiver side of this channel's relay session; `None` when the worker
    /// feeds the main session directly (single channel).
    relay: Option<RelayLeg>,
    bus_reports: u64,
    evidence: RelayEvidence,
}

/// Maps a channel's frames in the main session back to the sequence numbers
/// of its own worker, which are what the driver's drain reports refer to.
#[derive(Clone, Copy, Debug, Default)]
struct RelayEvidence {
    /// Frames relayed into the merge; equals the worker sequence expected next.
    relayed: u64,
    /// A worker sequence was missing, so counting no longer identifies frames.
    gap: bool,
    /// Frames of the channel the capture thread took from the main session.
    delivered: u64,
}

impl RelayEvidence {
    fn relay(&mut self, events: &[Observed<CanFrame>]) {
        for event in events {
            self.gap |= event.id.sequence != self.relayed;
            self.relayed = self.relayed.saturating_add(1);
        }
    }

    /// Newest delivered worker sequence. The merge keeps the order within a
    /// channel; callers separately require that no queue lost frames.
    fn delivered(self) -> Option<u64> {
        self.delivered.checked_sub(1)
    }
}

impl ChannelRuntime {
    fn status(&self, health: canexus_hardware::worker::Health) -> HardwareStatus {
        HardwareStatus {
            health,
            bus_event_queue: self.worker.bus_event_queue_pressure(),
            relay_queue: self.relay.as_ref().and_then(|relay| {
                let (status, pending_batches) = relay.receiver.status_and_pending_batches()?;
                Some(RelayQueuePressure {
                    pending_batches,
                    capacity_batches: CAPTURE_QUEUE_BATCHES,
                    peak_batches: status.peak_pending_batches,
                    overflow_events: status.overflow_events,
                })
            }),
            mode: self.request.mode,
            label: self.request.device_label(),
            desktop_channel: self.request.desktop_channel,
        }
    }
}

/// A private capture session of one channel of a multi-channel capture. The
/// vendor sequence numbers of channels are independent and the trace history
/// accepts one monotonic sequence per source, so the capture thread merges
/// the channels into the main session with fresh sequence numbers.
struct RelayLeg {
    session: CaptureSession,
    receiver: Subscription,
}

/// Longest time a relayed event waits for a quieter channel. A channel that
/// delivered nothing for this long no longer holds back the others, so the
/// added latency of a busy channel is bounded by it.
const RELAY_HOLD: Duration = Duration::from_millis(8);
/// Most relayed events held back at once; beyond it the oldest are released
/// early (never dropped).
const RELAY_HELD_CAP: usize = 4096;

/// Progress of one channel of the relay merge.
#[derive(Clone, Copy)]
struct LegClock {
    /// Newest hardware tick delivered by the channel.
    watermark: Option<u64>,
    /// Worker time of the channel's latest delivery (or of the start).
    active_at: Duration,
}

/// Merges the events of several channels of one adapter (one hardware clock)
/// into timestamp order with bounded delay: an event is released once every
/// channel that delivered within [`RELAY_HOLD`] has reached its timestamp.
/// An event arriving later than the hold can still be out of order
/// (inversion bounded by the hold); nothing is ever dropped.
struct RelayMerge {
    held: Vec<Observed<CanFrame>>,
    legs: Vec<LegClock>,
}

impl RelayMerge {
    fn new(legs: usize, now: Duration) -> Self {
        Self {
            held: Vec::new(),
            legs: vec![
                LegClock {
                    watermark: None,
                    active_at: now,
                };
                legs
            ],
        }
    }

    /// Adds events delivered by channel `leg` at worker time `now`.
    fn push(&mut self, leg: usize, events: &[Observed<CanFrame>], now: Duration) {
        let Some(clock) = self.legs.get_mut(leg) else {
            return;
        };
        let Some(newest) = events.iter().map(|e| e.timestamp.ticks).max() else {
            return;
        };
        clock.watermark = Some(clock.watermark.map_or(newest, |w| w.max(newest)));
        clock.active_at = now;
        self.held.extend_from_slice(events);
        // Stable: equal ticks keep their delivery order.
        self.held.sort_by_key(|e| e.timestamp.ticks);
    }

    /// Events that may be submitted now, in timestamp order.
    fn release(&mut self, now: Duration) -> Vec<Observed<CanFrame>> {
        let cutoff = self
            .legs
            .iter()
            .filter(|l| now.saturating_sub(l.active_at) < RELAY_HOLD)
            .map(|l| l.watermark.unwrap_or(0))
            .min();
        let mut count = match cutoff {
            Some(cutoff) => self.held.partition_point(|e| e.timestamp.ticks <= cutoff),
            None => self.held.len(),
        };
        count = count.max(self.held.len().saturating_sub(RELAY_HELD_CAP));
        self.held.drain(..count).collect()
    }

    /// Everything still held, in timestamp order (capture stop).
    fn drain_all(&mut self) -> Vec<Observed<CanFrame>> {
        std::mem::take(&mut self.held)
    }
}

/// Renumbers `events` into the main session. Returns how many the session
/// refused for budget reasons; those are already counted by the session's own
/// ingest statistics, so they are reported once, there.
fn submit_relayed(
    input: &canexus_core::session::TypedCaptureInput<CanFrame>,
    sequence: &mut u64,
    events: Vec<Observed<CanFrame>>,
) -> Result<u64, String> {
    let mut refused = 0_u64;
    for mut event in events {
        event.id.source = SOURCE;
        event.id.sequence = *sequence;
        *sequence = sequence
            .checked_add(1)
            .ok_or("Capture sequence exhausted")?;
        match input.submit(input.generation(), event) {
            Ok(()) => {}
            Err(SessionError::Ingest(
                IngestError::BatchBudgetExhausted | IngestError::BatchAllocationFailed,
            )) => refused += 1,
            Err(error) => return Err(format!("Capture input failed: {error:?}")),
        }
    }
    Ok(refused)
}

/// The running hardware channels of a session (worker-thread owned).
struct HardwareRuntime {
    channels: Vec<ChannelRuntime>,
    bridge: TxBridge<canexus_hardware::worker::TxHandle>,
    /// Next sequence number of the main session (relay mode only).
    relay_sequence: u64,
    /// Cross-channel timestamp merge of the relayed events.
    merge: RelayMerge,
    /// Frames received by all channels at the last publication.
    seen_total: u64,
    last_publish: Duration,
}

/// Why opening the hardware channels failed.
fn start_failure(channel: &ChannelRequest, reason: &str, closed: usize) -> String {
    if closed == 0 {
        format!("{}: {reason}", channel.label())
    } else {
        format!(
            "{}: {reason}. The {closed} channel(s) opened before it were closed again; \
             nothing was captured",
            channel.label()
        )
    }
}

/// Creates the private session of one channel of a multi-channel capture.
fn relay_leg(
    config: &SessionConfig,
    budget: &BatchBudget,
    source: SourceId,
) -> Result<RelayLeg, String> {
    let relay_config = SessionConfig {
        flush_after: RELAY_FLUSH,
        ..*config
    };
    let session = CaptureSession::start(relay_config, budget.clone(), &[source])
        .map_err(|error| format!("Cannot start the channel's capture queue: {error:?}"))?;
    let receiver = session
        .subscribe(source, CAPTURE_QUEUE_BATCHES)
        .map_err(|error| format!("Cannot start the channel's capture queue: {error:?}"))?;
    Ok(RelayLeg { session, receiver })
}

/// Stops (and joins) every worker started so far. Used by the all-or-nothing
/// start, so no channel stays open after a failed start.
fn close_all(started: &mut [ChannelRuntime]) {
    for channel in started.iter() {
        channel.worker.request_stop();
    }
    for channel in started.iter_mut() {
        let _ = channel.worker.stop();
    }
}

/// Why waiting for a channel to open ended without an open channel.
enum OpenEnd {
    /// The user stopped the capture meanwhile: a normal stop, not an error.
    Stopped,
    /// The open failed (vendor reason) or timed out.
    Failed(String),
}

/// Waits until the worker has opened its channel.
fn wait_open(worker: &CaptureWorker, stop: &AtomicBool) -> Result<(), OpenEnd> {
    let began = Instant::now();
    loop {
        let health = worker.health();
        // The capabilities are published only by a successful open.
        if health.caps.is_some() {
            return Ok(());
        }
        if health.phase != Phase::Starting {
            return Err(OpenEnd::Failed(
                fatal_text(&health).unwrap_or_else(|| "the channel did not open".into()),
            ));
        }
        thread::sleep(OPEN_POLL);
        if stop.load(Ordering::SeqCst) {
            return Err(OpenEnd::Stopped);
        }
        if began.elapsed() >= OPEN_TIMEOUT {
            return Err(OpenEnd::Failed(format!(
                "the driver did not open the channel within {} s",
                OPEN_TIMEOUT.as_secs()
            )));
        }
    }
}

/// Loads the driver, rediscovers every channel by identity and starts one
/// hardware worker per channel, one after the other. All-or-nothing: when a
/// channel fails to open, the ones already opened are closed again and the
/// error names the failed channel and the reason. Runs on the capture
/// thread; the UI never waits for it.
fn start_hardware(
    authorized: &AuthorizedHardware,
    input: &canexus_core::session::TypedCaptureInput<CanFrame>,
    config: &SessionConfig,
    budget: &BatchBudget,
    stop: &AtomicBool,
) -> Result<Option<HardwareRuntime>, String> {
    let request = authorized.request();
    request.validate()?;
    let first = request.driver.load()?;
    let devices = first
        .discover()
        .map_err(|error| crate::hardware_source::describe_error(&error))?;
    // Resolve every identity before anything is opened.
    let mut resolved = Vec::with_capacity(request.channels.len());
    for channel in &request.channels {
        let device = devices
            .iter()
            .copied()
            .find(|d| {
                d.channel == channel.device.channel
                    && d.device_id == channel.device.device_id
                    && d.controller == channel.device.controller
            })
            .ok_or_else(|| {
                start_failure(
                    channel,
                    &crate::hardware_source::describe_status(canexus_hardware::status::NOT_FOUND),
                    0,
                )
            })?;
        resolved.push(device);
    }
    let relay = request.channels.len() > 1;
    let mut adapter = Some(first);
    let mut started: Vec<ChannelRuntime> = Vec::with_capacity(request.channels.len());
    for (index, (channel, device)) in request.channels.iter().zip(resolved).enumerate() {
        let opened = started.len();
        let adapter = match adapter.take() {
            Some(adapter) => adapter,
            None => match request.driver.load() {
                Ok(adapter) => adapter,
                Err(reason) => {
                    close_all(&mut started);
                    return Err(start_failure(channel, &reason, opened));
                }
            },
        };
        let (leg, worker_input, source) = if relay {
            let source = SourceId::new(RELAY_SOURCE_BASE + u64::try_from(index).unwrap_or(0));
            match relay_leg(config, budget, source) {
                Ok(leg) => {
                    let worker_input = leg.session.input();
                    (Some(leg), worker_input, source)
                }
                Err(reason) => {
                    close_all(&mut started);
                    return Err(start_failure(channel, &reason, opened));
                }
            }
        } else {
            (None, input.clone(), SOURCE)
        };
        let worker_config = WorkerConfig {
            device,
            timing: channel.timing,
            mode: channel.mode,
            source,
            channel: ChannelId::new(channel.desktop_channel),
            domain: CLOCK_DOMAIN,
        };
        let worker = match CaptureWorker::start(adapter, worker_config, worker_input) {
            Ok(worker) => worker,
            Err(error) => {
                close_all(&mut started);
                return Err(start_failure(
                    channel,
                    &format!("Cannot start the hardware worker: {error}"),
                    opened,
                ));
            }
        };
        if let Err(end) = wait_open(&worker, stop) {
            let mut worker = worker;
            let _ = worker.stop();
            close_all(&mut started);
            return match end {
                OpenEnd::Stopped => Ok(None),
                OpenEnd::Failed(reason) => Err(start_failure(channel, &reason, opened)),
            };
        }
        started.push(ChannelRuntime {
            worker,
            request: *channel,
            relay: leg,
            bus_reports: 0,
            evidence: RelayEvidence::default(),
        });
    }
    let bridge = TxBridge::with_channels(
        started
            .iter()
            .map(|c| BridgeChannel {
                channel: c.request.desktop_channel,
                label: c.request.device_label(),
                transmit: c.request.transmit(),
                backend: c.worker.tx(),
            })
            .collect(),
    );
    let legs = started.len();
    Ok(Some(HardwareRuntime {
        channels: started,
        bridge,
        relay_sequence: 0,
        merge: RelayMerge::new(legs, Duration::ZERO),
        seen_total: 0,
        last_publish: Duration::ZERO,
    }))
}

impl HardwareRuntime {
    /// Whether the channels feed the main session through relay sessions.
    fn relays(&self) -> bool {
        self.channels.iter().any(|c| c.relay.is_some())
    }

    /// Events lost inside the relay queues (relay mode). Refusals by the main
    /// session are not included: its own ingest statistics count them.
    fn relay_loss(&self) -> u64 {
        self.channels
            .iter()
            .filter_map(|c| c.relay.as_ref())
            .fold(0, |total, leg| {
                total
                    .saturating_add(
                        leg.session
                            .status()
                            .sources
                            .first()
                            .map_or(0, |source| source.ingest.rejected_events),
                    )
                    .saturating_add(
                        leg.receiver
                            .status()
                            .map_or(0, |status| status.delivery.dropped_events),
                    )
            })
    }

    /// Moves the events the relay sessions published into the main session in
    /// timestamp order (see [`RelayMerge`]). Bounded by the relay queues and
    /// the held cap; never blocks.
    fn pump_relay(
        &mut self,
        input: &canexus_core::session::TypedCaptureInput<CanFrame>,
        now: Duration,
    ) -> Result<(), String> {
        for (index, channel) in self.channels.iter_mut().enumerate() {
            let Some(leg) = channel.relay.as_ref() else {
                continue;
            };
            let mut events: Vec<Observed<CanFrame>> = Vec::new();
            while let Ok(delivery) = leg.receiver.recv_timeout(Duration::ZERO) {
                events.extend_from_slice(delivery.batch.events());
            }
            channel.evidence.relay(&events);
            self.merge.push(index, &events, now);
        }
        let ready = self.merge.release(now);
        submit_relayed(input, &mut self.relay_sequence, ready).map(drop)
    }

    /// Joins every worker (closing the channels) and drains the relay
    /// sessions into the main session. The main session must outlive this.
    fn stop(
        &mut self,
        input: &canexus_core::session::TypedCaptureInput<CanFrame>,
        grace: Duration,
    ) -> Result<(), String> {
        for channel in &self.channels {
            channel.worker.request_stop();
        }
        for channel in &mut self.channels {
            let _ = channel.worker.stop();
        }
        for index in 0..self.channels.len() {
            let Some(leg) = self.channels[index].relay.take() else {
                continue;
            };
            let mut events: Vec<Observed<CanFrame>> = Vec::new();
            thread::scope(|scope| {
                scope.spawn(|| leg.session.stop());
                while let Ok(delivery) = leg.receiver.recv_timeout(grace) {
                    events.extend_from_slice(delivery.batch.events());
                }
            });
            self.merge.push(index, &events, Duration::ZERO);
            self.channels[index].relay = Some(leg);
        }
        // All legs collected: one timestamp-ordered submission.
        let rest = self.merge.drain_all();
        submit_relayed(input, &mut self.relay_sequence, rest).map(drop)
    }

    /// Counts the frames of each relayed channel taken from the main session.
    fn note_delivered(&mut self, events: &[Observed<CanFrame>]) {
        for event in events {
            if let Some(channel) = self
                .channels
                .iter_mut()
                .find(|c| c.request.desktop_channel == event.channel.get())
            {
                channel.evidence.delivered = channel.evidence.delivered.saturating_add(1);
            }
        }
    }

    /// The actual state of one channel of a multi-channel capture and its
    /// newest delivered worker sequence. The engine needs both before it
    /// admits or continues an XCP session or an SDO operation there.
    fn channel_evidence(
        &self,
        channel: ChannelId,
        epoch: u64,
        upstream: u64,
    ) -> Option<(crate::send_engine::canopen::Context, Option<u64>)> {
        let runtime = self
            .channels
            .iter()
            .find(|c| c.request.desktop_channel == channel.get())?;
        let context = crate::send_engine::canopen::Context {
            source: SOURCE,
            channel,
            generation: epoch,
            health: runtime.worker.health(),
            capture_loss: upstream
                .saturating_add(self.relay_loss())
                .saturating_add(u64::from(runtime.evidence.gap)),
            virtual_bus: false,
            relay: true,
        };
        Some((context, runtime.evidence.delivered()))
    }

    /// Latest health of every channel.
    fn statuses(&self) -> Vec<HardwareStatus> {
        self.channels
            .iter()
            .map(|c| c.status(c.worker.health()))
            .collect()
    }
}

/// Hardware timestamps are raw driver ticks: anchor the recording and spill
/// clocks at the first delivered frame (approximate wall clock, documented).
fn adopt_hardware_clock(
    batch: &canexus_core::ingest::SharedBatch<CanFrame>,
    tap: &RecordingTap,
    spill_request: Option<&SpillRequest>,
    history: &mut TraceHistory<CanFrame>,
    spill: &mut Option<Arc<TraceSpill>>,
) -> Result<bool, String> {
    let Some(first) = batch.events().first() else {
        return Ok(false);
    };
    tap.set_clock(CaptureClock {
        anchor_ticks: first.timestamp.ticks,
        resolution: first.timestamp.resolution,
    });
    tap.mark_epoch_now();
    tap.set_awaiting_first_frame(false);
    if let Some(request) = spill_request {
        let started = Arc::new(start_spill(
            request,
            tap.epoch().unwrap_or(0),
            tap.clock(),
            &tap.channels(),
        )?);
        history.set_eviction_sink(Some(started.sink().into_eviction_sink()));
        history.set_pressure_loss_sink(Some(started.sink().into_pressure_sink()));
        *spill = Some(started);
    }
    Ok(true)
}

/// Applies a UI command, routing arm/disarm through the adapter bridge for a
/// hardware session.
fn apply_command(
    hw: Option<&HardwareRuntime>,
    engine: &mut TxEngine,
    command: TxCommand,
    now: Duration,
) {
    match hw {
        Some(hw) => hw.bridge.apply(engine, command, now),
        None => engine.apply(command, now),
    }
}

/// Wait granularity of a hardware session (reports and health).
const HARDWARE_WAIT: Duration = Duration::from_millis(2);

/// Message of the start error that means "stopped while the channels were
/// opening": a normal stop, not a failure.
const STOPPED_WHILE_OPENING: &str = "Capture stopped while the channels were opening";

/// Opens the hardware channels of an authorized request. The production
/// opener is [`start_hardware`]; tests pass a fake that opens no driver.
type DeviceOpener = Arc<
    dyn Fn(
            &AuthorizedHardware,
            &TypedCaptureInput<CanFrame>,
            &SessionConfig,
            &BatchBudget,
            &AtomicBool,
        ) -> Result<Option<HardwareRuntime>, String>
        + Send
        + Sync,
>;

/// The opener that loads the Vector driver (see [`start_hardware`]).
fn vector_opener() -> DeviceOpener {
    Arc::new(start_hardware)
}

/// The open device of one physical capture: the driver handle, the channel
/// workers and the relay sessions.
///
/// Only the service's start hook creates it (after authorization and audit)
/// and only the hook's `release` closes it, when the service stops or closes
/// the session. The worker thread merely borrows the running channels through
/// [`Self::lock`]; it never owns the handle.
struct DriverSession {
    runtime: Mutex<Option<HardwareRuntime>>,
    /// Input of the main session, for the relay drain at close.
    input: TypedCaptureInput<CanFrame>,
    grace: Duration,
    /// Subscription created before the device opened, so no early frame is
    /// missed.
    receiver: Mutex<Option<Subscription>>,
    closed: AtomicBool,
    close_error: Mutex<Option<String>>,
    shared: Arc<GateShared>,
}

impl DriverSession {
    /// Borrows the running channels. Must not be held while the service
    /// stops the session.
    fn lock(&self) -> MutexGuard<'_, Option<HardwareRuntime>> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the channels were closed.
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Disarms and closes every channel and drains the relays into the main
    /// session. Idempotent.
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut guard = self.lock();
        if let Some(hw) = guard.as_mut() {
            hw.bridge.disarm();
            if let Err(error) = hw.stop(&self.input, self.grace) {
                *self
                    .close_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(error);
            }
        }
        self.shared.clear_ports();
    }

    fn take_close_error(&self) -> Option<String> {
        self.close_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

type DriverSlot = Arc<Mutex<Option<Arc<DriverSession>>>>;

/// Start hook of the Vector XL backend for the application service.
///
/// Under the service's authorization (exact endpoints, audited) it binds the
/// request 1:1 to the authorized endpoints (fail closed, before any session
/// exists), creates the typed capture session, subscribes, and only then
/// loads the driver and opens the channels. The resulting [`DriverSession`]
/// belongs to this hook, which closes it in [`PhysicalStarter::release`]
/// before the service stops the session. No device is probed implicitly.
struct VectorStarter {
    request: HardwareRequest,
    opener: DeviceOpener,
    /// Set when the user stops the capture (aborts a pending open).
    stop: Arc<AtomicBool>,
    shared: Arc<GateShared>,
    slot: DriverSlot,
}

impl PhysicalStarter for VectorStarter {
    fn backend(&self) -> &'static str {
        VECTOR_BACKEND
    }

    fn transport(&self) -> Transport {
        Transport::Can
    }

    fn start(
        &self,
        request: PhysicalStartRequest<'_>,
    ) -> Result<StartedProvider, PhysicalStartError> {
        let bound = self
            .request
            .bind(request.endpoints)
            .map_err(PhysicalStartError)?;
        let session =
            CaptureSession::start(request.config, request.budget.clone(), request.sources)
                .map_err(|error| PhysicalStartError(format!("Cannot start capture: {error:?}")))?;
        let receiver = match session.subscribe(SOURCE, CAPTURE_QUEUE_BATCHES) {
            Ok(receiver) => receiver,
            Err(error) => {
                session.stop();
                return Err(PhysicalStartError(format!(
                    "Cannot subscribe to the capture: {error:?}"
                )));
            }
        };
        let input = session.input();
        match (self.opener)(&bound, &input, &request.config, &request.budget, &self.stop) {
            Ok(Some(hw)) => {
                for channel in hw.channels.iter().filter(|c| c.request.transmit()) {
                    self.shared.add_port(
                        TxEndpoint::Physical(channel.request.endpoint()),
                        Arc::new(channel.worker.tx()),
                    );
                }
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(Arc::new(DriverSession {
                        runtime: Mutex::new(Some(hw)),
                        input,
                        grace: request.config.stop_grace,
                        receiver: Mutex::new(Some(receiver)),
                        closed: AtomicBool::new(false),
                        close_error: Mutex::new(None),
                        shared: Arc::clone(&self.shared),
                    }));
                Ok(StartedProvider::Can(session))
            }
            Ok(None) => {
                session.stop();
                Err(PhysicalStartError(STOPPED_WHILE_OPENING.to_owned()))
            }
            Err(reason) => {
                session.stop();
                Err(PhysicalStartError(reason))
            }
        }
    }

    fn release(&self, _session: SessionHandle) {
        let driver = self
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(driver) = driver {
            driver.close();
        }
    }
}

/// Owns the capture session behind the application service. Both the virtual
/// fixture and physical Vector capture start through an exact, audited GUI
/// grant. Measurement readiness is established through the trusted GUI
/// client ([`TxGate`]); the scheduler and hardware bridge remain a second
/// gate (DEV-DEC-027). A physical device is opened and closed under the
/// service session (see [`DriverSession`]).
struct CaptureRuntime {
    service: SharedService,
    handle: SessionHandle,
    project: ProjectHandle,
    /// The open device of a physical capture (owned by the start hook).
    driver: Option<Arc<DriverSession>>,
    gate: TxGate,
    trace_view: TraceView,
}

impl CaptureRuntime {
    fn start(
        source: &CaptureSource,
        config: SessionConfig,
        budget: BatchBudget,
        stop: &Arc<AtomicBool>,
        opener: &DeviceOpener,
    ) -> Result<Self, String> {
        let mut service = Box::new(AppService::new(
            CaptureProviders::new(false),
            config,
            budget,
        ));
        let shared = Arc::new(GateShared::default());
        let trace_view = TraceView::default();
        service.set_tx_authority(Box::new(DesktopTxAuthority::new(Arc::clone(&shared))));
        service.set_trace_provider(Box::new(DesktopTraceProvider::new(trace_view.clone())));
        service.set_project_info_provider(Box::new(DesktopProjectInfo::new(project_facts())));
        let slot: DriverSlot = Arc::default();
        if let CaptureSource::Hardware(request) = source {
            service
                .register_physical(Box::new(VectorStarter {
                    request: request.clone(),
                    opener: Arc::clone(opener),
                    stop: Arc::clone(stop),
                    shared: Arc::clone(&shared),
                    slot: Arc::clone(&slot),
                }))
                .map_err(|error| format!("Cannot register hardware backend: {error:?}"))?;
        }
        let project = service
            .open_project(&[SOURCE])
            .map_err(|error| format!("Cannot bind capture project: {error:?}"))?;
        let client = service
            .connect(
                project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .map_err(|error| format!("Cannot bind capture client: {error:?}"))?;
        // The local GUI explicitly requested this capture. A grant covers the
        // exact provider or each selected device channel and its open mode;
        // TX readiness is established separately after successful setup.
        let command = match source {
            CaptureSource::Virtual | CaptureSource::VirtualVehicle => {
                service
                    .grant(
                        client,
                        Scope::Project(project),
                        Permission::StartCapture(ProviderId::VirtualCan),
                    )
                    .map_err(|error| format!("Cannot authorize virtual capture: {error:?}"))?;
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                }
            }
            CaptureSource::Hardware(request) => {
                let selection = request.selection()?;
                for endpoint in selection.endpoints() {
                    service
                        .grant(
                            client,
                            Scope::Project(project),
                            Permission::StartPhysical(*endpoint),
                        )
                        .map_err(|error| format!("Cannot authorize capture: {error:?}"))?;
                }
                Command::StartPhysical { project, selection }
            }
        };
        let started = service.dispatch(client, SERVICE_VERSION, command);
        // The start client is not a long-lived remote client: it ends here,
        // whatever the result. The worker's safety stop is the owner's.
        service.disconnect(client);
        let Reply::Started(handle) = started.map_err(|error| match error {
            ServiceError::Physical(PhysicalStartError(message)) => message,
            error => format!("Cannot start capture: {error:?}"),
        })?
        else {
            return Err("Capture start returned unexpected service reply".into());
        };
        let driver = slot.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if matches!(source, CaptureSource::Hardware(_)) && driver.is_none() {
            let _ = service.stop_capture(handle);
            return Err("Capture start did not open the hardware channels".into());
        }
        let (target, request) = match source {
            CaptureSource::Virtual | CaptureSource::VirtualVehicle => (TxTarget::Virtual, None),
            CaptureSource::Hardware(request) => (request.target(), Some(request)),
        };
        let gate = TxGate::new(project, handle, &target, request, shared);
        Ok(Self {
            service: SharedService::new(*service),
            handle,
            project,
            driver,
            gate,
            trace_view,
        })
    }

    /// Runs `call` on the running CAN session. The lock is held only for the
    /// call, so UI-side entry points are never kept waiting.
    fn with_session<R>(&self, call: impl FnOnce(&CaptureSession) -> R) -> R {
        let service = self.service.lock();
        let Some(StartedProvider::Can(session)) = service.capture(self.handle) else {
            unreachable!("running CAN capture session")
        };
        call(session)
    }

    fn input(&self) -> TypedCaptureInput<CanFrame> {
        self.with_session(CaptureSession::input)
    }

    fn status(&self) -> SessionStatus {
        self.with_session(CaptureSession::status)
    }

    /// The receiver of the main session. A physical capture subscribed before
    /// its device opened.
    fn subscribe(&self) -> Result<Subscription, String> {
        match &self.driver {
            Some(driver) => driver
                .receiver
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or_else(|| "The capture receiver was already taken".to_owned()),
            None => self
                .with_session(|session| session.subscribe(SOURCE, CAPTURE_QUEUE_BATCHES))
                .map_err(|error| format!("Cannot subscribe to the capture: {error:?}")),
        }
    }

    /// Receiver queue drops plus ingest refusals of the main session.
    fn upstream_loss(&self, receiver: &Subscription) -> u64 {
        self.with_session(|session| upstream_loss(session, receiver))
    }

    /// Establishes ordinary TX readiness once, after successful measurement
    /// setup. This grants no protected operation and starts no scheduler job.
    fn establish_tx_readiness(&mut self, engine: &mut TxEngine, now: Duration) {
        match self.gate.arm(&mut self.service.lock()) {
            Ok(()) => engine.apply(TxCommand::Arm(true), now),
            Err(reason) => engine.refuse_arm(&reason),
        }
    }

    /// Applies one command from the UI queue. Starts are checked against
    /// the service approval at dispatch.
    fn apply_tx(
        &mut self,
        hw: Option<&HardwareRuntime>,
        engine: &mut TxEngine,
        command: TxCommand,
        now: Duration,
        nmt_ready: bool,
    ) {
        match command {
            TxCommand::XcpProbe(probe) | TxCommand::XcpDynamic(probe, _) => {
                // One session at a time. A finished session (verified or
                // failed) allows a new, separately authorized attempt in the
                // same capture (opted-in retry, xcp-session-lifecycle.md).
                if engine.probe_status().busy() {
                    return;
                }
                let mut service = self.service.lock();
                match self.gate.begin_probe(&mut service, probe) {
                    Ok(()) => match command {
                        TxCommand::XcpDynamic(_, plan) => engine.begin_dynamic(probe, plan, now),
                        _ => engine.begin_probe(probe, now),
                    },
                    Err(reason) => engine.refuse_probe(probe, &reason),
                }
                self.gate.reconcile_probe(&mut service, engine, now);
            }
            TxCommand::CanopenNmt(request) => {
                if engine.nmt_status().busy() {
                    return;
                }
                if !nmt_ready || !engine.is_armed() {
                    engine.refuse_nmt(request, "NMT requires a running, healthy authorized CANopen channel and fresh selected-node heartbeat");
                    return;
                }
                match self.gate.begin_nmt(&mut self.service.lock(), request) {
                    Ok(()) => engine.begin_nmt(request, SOURCE, now),
                    Err(reason) => engine.refuse_nmt(request, &reason),
                }
                self.gate.finish_nmt(&mut self.service.lock(), engine);
            }
            TxCommand::Uds(request) => {
                if engine.uds_status().busy() {
                    engine.note("A UDS request is still running");
                    return;
                }
                let mut service = self.service.lock();
                self.gate.reconcile_uds(&mut service, engine);
                let channel = request.route.channel.get();
                match self.gate.begin_uds(&mut service, channel) {
                    Ok(()) => engine.begin_uds(*request, now),
                    Err(reason) => engine.refuse_uds(request.ticket, &reason),
                }
                self.gate.reconcile_uds(&mut service, engine);
            }
            TxCommand::J1939(request) => {
                let mut service = self.service.lock();
                self.gate.reconcile_j1939(&mut service, engine);
                match self.gate.begin_j1939(&mut service, request.channel.get()) {
                    Ok(()) => engine.begin_j1939(request, now),
                    Err(reason) => engine.refuse_j1939(request.ticket, &reason),
                }
                self.gate.reconcile_j1939(&mut service, engine);
            }
            TxCommand::UdsKeepAlive(Some((route, format))) => {
                let mut service = self.service.lock();
                match self
                    .gate
                    .begin_uds_session(&mut service, route.channel.get())
                {
                    Ok(()) => engine.keep_uds_session(route, format, now),
                    Err(reason) => engine.end_uds_keep_alive(&reason),
                }
                self.gate.reconcile_uds(&mut service, engine);
            }
            TxCommand::CanopenSdo(request) => {
                if engine.canopen_busy() {
                    engine.note("An SDO operation is still running");
                    return;
                }
                match self.gate.begin_canopen(&mut self.service.lock(), request) {
                    Ok(()) => engine.apply(TxCommand::CanopenSdo(request), now),
                    Err(reason) => engine.refuse_canopen(&reason),
                }
                self.gate.finish_canopen(&mut self.service.lock(), engine);
            }
            TxCommand::Arm(true) => {
                engine.note("TX readiness is established only at measurement start");
            }
            TxCommand::StopAll => {
                apply_command(hw, engine, TxCommand::StopAll, now);
                self.record_stop_all(engine);
            }
            TxCommand::Arm(false) => {
                apply_command(hw, engine, TxCommand::Arm(false), now);
                self.gate.disarm(&mut self.service.lock());
            }
            command @ (TxCommand::Start { .. } | TxCommand::SeqStart { .. })
                if engine.is_armed() =>
            {
                let channels = crate::send_engine::start_channels(&command);
                match self.gate.check_start(&self.service.lock(), &channels) {
                    Ok(()) => apply_command(hw, engine, command, now),
                    Err(reason) => match command {
                        TxCommand::Start { row, .. } => engine.refuse_row(row, &reason),
                        TxCommand::SeqStart { id, .. } => engine.refuse_sequence(id, &reason),
                        _ => {}
                    },
                }
            }
            TxCommand::ResumeGenerator(row, id) => {
                if let Some(channel) = engine.generator_channel(row, id) {
                    match self
                        .gate
                        .check_start(&self.service.lock(), &[channel.get()])
                    {
                        Ok(()) => {
                            apply_command(hw, engine, TxCommand::ResumeGenerator(row, id), now)
                        }
                        Err(reason) => engine.note(&reason),
                    }
                }
            }
            TxCommand::GeneratorSignal(
                row,
                id,
                index,
                action @ (canexus_core::transmit::generator::SignalAction::Start
                | canexus_core::transmit::generator::SignalAction::Resume),
            ) => {
                if let Some(channel) = engine.generator_channel(row, id) {
                    match self
                        .gate
                        .check_start(&self.service.lock(), &[channel.get()])
                    {
                        Ok(()) => apply_command(
                            hw,
                            engine,
                            TxCommand::GeneratorSignal(row, id, index, action),
                            now,
                        ),
                        Err(reason) => engine.note(&reason),
                    }
                }
            }
            // Live edits retain their job but still require current endpoint approval.
            TxCommand::Interactive(request) => {
                let serial = request.serial;
                let allowed = engine.interactive_channels(&request).and_then(|channels| {
                    if channels.is_empty() {
                        Ok(())
                    } else {
                        self.gate
                            .check_start(&self.service.lock(), &channels)
                            .map_err(
                                canexus_core::transmit::interactive::InteractiveError::HostDenied,
                            )
                    }
                });
                match allowed {
                    Ok(()) => apply_command(hw, engine, TxCommand::Interactive(request), now),
                    Err(error) => engine.refuse_interactive(serial, error),
                }
            }
            TxCommand::SetSignals { row, values } if engine.is_armed() => {
                let approved = match engine.dbc_row_channel(row) {
                    Some(channel) => self.gate.check_start(&self.service.lock(), &[channel]),
                    None => Ok(()),
                };
                match approved {
                    Ok(()) => apply_command(hw, engine, TxCommand::SetSignals { row, values }, now),
                    Err(reason) => engine.refuse_row(row, &reason),
                }
            }
            other => apply_command(hw, engine, other, now),
        }
    }

    fn record_stop_all(&mut self, engine: &mut TxEngine) {
        let mut service = self.service.lock();
        self.gate.finish_canopen(&mut service, engine);
        self.gate.finish_nmt(&mut service, engine);
        self.gate.reconcile_requests(&mut service, engine);
        service.stop_measurement_tx_jobs(self.handle);
        // A free-running script would simply send its next frame.
        service.revoke_script_transmit(self.handle);
    }

    /// Mirrors safety requests after the scheduler and adapter queues have
    /// been stopped. Ordinary Stop all does not revoke channel readiness.
    fn apply_safety(&mut self, flags: u8, engine: &mut TxEngine) {
        if flags & SAFETY_DISARM != 0 {
            self.gate.disarm(&mut self.service.lock());
        }
        if flags & SAFETY_STOP_ALL != 0 {
            self.record_stop_all(engine);
        }
    }

    /// Keeps the engine and the service in step once per worker pass.
    fn reconcile(&mut self, engine: &mut TxEngine, now: Duration) {
        let mut service = self.service.lock();
        self.gate.reconcile(&mut service, engine, now);
        self.gate.reconcile_canopen(&mut service, engine, now);
        self.gate.reconcile_nmt(&mut service, engine);
        self.gate.reconcile_requests(&mut service, engine);
        self.gate.reconcile_probe(&mut service, engine, now);
    }

    fn stop(&mut self) -> Result<Arc<SessionStatus>, String> {
        self.service
            .lock()
            .stop_capture(self.handle)
            .map_err(|error| format!("Cannot stop capture: {error:?}"))
    }

    /// Ends the GUI client before the session stops (capture end).
    fn close_gate(&mut self) {
        self.gate.close(&mut self.service.lock());
    }

    /// What the Access & Audit worker lends for one pass: the shared service
    /// and the retained history for `QueryTrace`.
    fn service_target<'a>(&'a self, history: &'a TraceHistory<CanFrame>) -> Target<'a> {
        Target {
            service: &self.service,
            project: self.project,
            session: self.handle,
            trace_view: &self.trace_view,
            history,
        }
    }

    /// Starts what approved scripts queued and keeps their cyclic messages in
    /// step. Everything is checked against the approval of its own script, so
    /// nothing is sent after a Stop all, disarm or script end.
    fn send_scripts(&self, queue: &ScriptTxQueue, engine: &mut TxEngine, now: Duration) {
        queue.take_changed();
        let requests = queue.take(crate::send_engine::SCRIPT_JOBS);
        if requests.is_empty() && !engine.has_script_jobs() {
            return;
        }
        let service = self.service.lock();
        let approved = |owner: ScriptOwner| {
            self.gate.endpoint_of(owner.channel.get()) == Some(owner.endpoint)
                && service
                    .verify_approval(
                        owner.client,
                        self.handle,
                        Permission::Transmit(owner.endpoint),
                    )
                    .is_ok()
        };
        for request in requests {
            let owner = ScriptOwner {
                client: request.client,
                endpoint: request.endpoint,
                channel: request.channel,
            };
            if request.session != self.handle || !approved(owner) {
                continue;
            }
            let started = match request.action {
                ScriptTxAction::Frame(frame) => engine.send_script(owner.channel, frame, now),
                ScriptTxAction::Cyclic(cyclic) => engine.start_script_cyclic(owner, cyclic, now),
                ScriptTxAction::Sequence(sequence) => {
                    engine.begin_script_sequence(owner, sequence, now);
                    Ok(())
                }
                ScriptTxAction::Uds(request) => {
                    engine.begin_script_uds(owner, request, now);
                    Ok(())
                }
            };
            if let Err(reason) = started {
                engine.note(&format!(
                    "Script frame on CAN {} not sent: {reason}",
                    owner.channel.get() + 1
                ));
            }
        }
        engine.reconcile_scripts(approved, now);
    }

    /// The service session entry points may share. Only a virtual capture
    /// exposes a virtual endpoint (the explorer never arms a real bus).
    fn live_service(&self, source: &CaptureSource, scripts: &Arc<ScriptTxQueue>) -> LiveService {
        let virtual_capture = !matches!(source, CaptureSource::Hardware(_));
        let channels = match source {
            CaptureSource::Hardware(request) => request
                .channels
                .iter()
                .map(|channel| channel.desktop_channel)
                .collect(),
            CaptureSource::Virtual | CaptureSource::VirtualVehicle => {
                crate::send_engine::VIRTUAL_CHANNELS.to_vec()
            }
        };
        LiveService::new(
            &self.service,
            self.project,
            self.handle,
            virtual_capture.then_some(TxEndpoint::Virtual(0)),
        )
        .with_scripts(ScriptPort {
            channels: channels
                .into_iter()
                .map(|channel| (channel, self.gate.endpoint_of(channel)))
                .collect(),
            transmit: Arc::clone(scripts),
            status: Arc::clone(&scripts.status),
            queue_batches: SCRIPT_QUEUE_BATCHES,
        })
    }
}

/// Capture worker. The arguments are the worker-side ends of the UI channels.
#[allow(clippy::too_many_arguments)]
fn run(
    source: &CaptureSource,
    target: &TxTarget,
    hardware_status: &Mutex<Vec<HardwareStatus>>,
    bus_stats_output: &Mutex<BusStatsSnapshot>,
    timing: &crate::msg_timing::TimingRequest,
    canopen_output: &Mutex<canopen_live::Snapshot>,
    command: &mpsc::Receiver<()>,
    stop_flag: &Arc<AtomicBool>,
    discard: &AtomicU64,
    output: &Mutex<Snapshot>,
    manager: &ResourceManager,
    pages: &Mutex<PageRequests>,
    tap: &RecordingTap,
    signals: Option<&SignalFeed>,
    tx: &TxPort<'_>,
    triggers: &TriggerPort<'_>,
    spill_request: Option<&SpillRequest>,
    service_ends: ServiceEnds,
) -> Result<(), String> {
    let config = SessionConfig {
        ingest: IngestConfig::new(4, CAPTURE_QUEUE_BATCHES, 1 + SCRIPT_CONSUMERS)
            .expect("fixed ingest limits"),
        flush_after: Duration::from_millis(15),
        stop_grace: Duration::from_millis(300),
        clock: FlushClock::RealTime,
    };
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config.ingest)
        .map_err(|error| format!("Cannot size capture queue: {error:?}"))?;
    let budget = manager.capture_budget();
    // The preview has one capture session. A previous stopped archive can
    // still be releasing its leases after the GUI has replaced the snapshot.
    // Do not admit new capture work until that domain has been drained.
    if !wait_for_release(command, output, || budget.live_bytes(), RELEASE_WAIT)? {
        return Ok(());
    }
    // Batches queued for the spill writer stay charged to the budget until
    // written, so reserve them next to the capture queue.
    let spill_batches = if spill_request.is_some() {
        SPILL_QUEUE_BATCHES
    } else {
        0
    };
    // Every channel of a multi-channel capture owns a relay queue that
    // charges the same budget.
    let relay_batches = match source {
        CaptureSource::Hardware(request) if request.channels.len() > 1 => {
            request.channels.len() * (CAPTURE_QUEUE_BATCHES + 2)
        }
        _ => 0,
    };
    let headroom = (CAPTURE_QUEUE_BATCHES
        + 2
        + spill_batches
        // One script's channel queues; more slow scripts shorten the retained
        // Trace history (trim_for_headroom), never the capture.
        + canexus_core::script_ipc::MAX_SCRIPT_CAN_CHANNELS * SCRIPT_QUEUE_BATCHES
        + relay_batches
        + RECORDING_HEADROOM_BATCHES)
        .checked_mul(batch_bytes)
        .ok_or("Capture queue headroom overflow")?;
    let retention_bytes = budget
        .target_bytes()
        .checked_sub(headroom)
        .ok_or("Managed RAM profile cannot cover capture headroom")?;
    let retention_bytes = apply_retention_test_cap(
        retention_bytes,
        batch_bytes,
        std::env::var(RETENTION_TEST_ENV).ok().as_deref(),
    );
    let epoch = NEXT_EPOCH.fetch_add(1, Ordering::Relaxed);
    // A physical device is opened by the service's start hook (after the
    // authorization) and stays owned by the service session.
    let mut capture_runtime =
        match CaptureRuntime::start(source, config, budget.clone(), stop_flag, &vector_opener()) {
            Ok(runtime) => runtime,
            Err(reason) if reason == STOPPED_WHILE_OPENING => return Ok(()),
            Err(reason) => return Err(reason),
        };
    let bound_signals = match signals.map(|feed| feed.bind_live(capture_runtime.handle)) {
        Some(Ok(feed)) => Some(feed),
        Some(Err(error)) => {
            capture_runtime.close_gate();
            let _ = capture_runtime.stop();
            return Err(error);
        }
        None => None,
    };
    let signals = bound_signals.as_ref();
    let first_channel = match source {
        CaptureSource::Hardware(request) => {
            let mut channels = request.channels.iter();
            channels.next().map(|channel| channel.desktop_channel)
        }
        _ => crate::send_engine::VIRTUAL_CHANNELS.first().copied(),
    };
    if let Some((feed, channel)) = signals.zip(first_channel) {
        let (status, channel) = (&tx.scripts.status, ChannelId::new(channel));
        status.set_signal_output(feed.clone(), SOURCE, channel, 0);
    }
    let receiver = capture_runtime.subscribe()?;
    let mut service_worker = ServiceWorker::new(service_ends);
    let limits =
        HistoryLimits::from_ingest_budget::<CanFrame>(retention_bytes, config.ingest, ROW_LIMIT)
            .map_err(|error| format!("Cannot size Trace retention: {error:?}"))?;
    let mut history = TraceHistory::new(SOURCE, limits);
    if let Some(feed) = signals {
        // The decoder may lag by everything the history and the capture
        // queue still hold (DEV-DEC-050).
        feed.reserve_queue(limits.max_batches().saturating_add(CAPTURE_QUEUE_BATCHES));
    }
    let mut time_origins = crate::trace_format::TimeOrigins::default();
    let fixtures = fixtures::mixed_classic_fd();
    let input = capture_runtime.input();
    tap.set_generation(input.generation());
    tap.set_spill_directory(spill_request.map(|request| request.directory.clone()));
    // The worker only borrows the running channels; the service session owns
    // them and closes them when it stops.
    let driver = capture_runtime.driver.clone();
    let mut hw_guard = driver.as_ref().map(|driver| driver.lock());
    let mut hw: Option<&mut HardwareRuntime> = hw_guard.as_mut().and_then(|guard| guard.as_mut());
    if let Some(hw) = hw.as_deref() {
        *tx.adapters.lock().unwrap_or_else(PoisonError::into_inner) = hw.bridge.backend_handles();
        tap.set_channels(
            hw.channels
                .iter()
                .map(|c| c.request.desktop_channel)
                .collect(),
        );
        tap.set_awaiting_first_frame(true);
    }
    let mut hw_error: Option<String> = None;
    let mut bus_store = BusEventStore::new();
    let mut clock_ready = hw.is_none();
    // Fresh per session, so a new capture never inherits counts.
    let mut bus_stats = PublishOnDrop::new(
        BusStatsCollector::new(
            match source {
                CaptureSource::Virtual | CaptureSource::VirtualVehicle => Vec::new(),
                CaptureSource::Hardware(request) => request
                    .channels
                    .iter()
                    .map(|c| ChannelSetup {
                        channel: c.desktop_channel,
                        label: c.device_label(),
                        rates: Some(BusBitrates {
                            nominal: c.timing.nominal_bitrate,
                            data: Some(c.timing.data_bitrate).filter(|rate| *rate != 0),
                        }),
                    })
                    .collect(),
            },
            Duration::ZERO,
        )
        .with_timing(timing.clone()),
        bus_stats_output,
    );
    let mut transfers = TransferCollector::default();
    let uds_channels: Vec<u32> = match source {
        CaptureSource::Hardware(request) => {
            request.channels.iter().map(|c| c.desktop_channel).collect()
        }
        _ => crate::send_engine::VIRTUAL_CHANNELS.to_vec(),
    };
    let mut uds = crate::uds_capture::Collector::new(
        input.generation(),
        SOURCE,
        uds_channels.into_iter().map(ChannelId::new),
        transfers.log().uds.clone(),
    )
    .map(|collector| {
        collector.with_listener(crate::script_modules::uds_listener(&tx.scripts.status))
    });
    let mut script_canopen = crate::script_modules::CanopenEvents::new(&tx.scripts.status);
    let mut canopen = canopen_live::Collector::new(
        SOURCE,
        match source {
            CaptureSource::Virtual | CaptureSource::VirtualVehicle => Vec::new(),
            CaptureSource::Hardware(request) => request
                .channels
                .iter()
                .map(|c| (ChannelId::new(c.desktop_channel), c.device_label()))
                .collect(),
        },
        canopen_output,
    );
    let mut runtime = TxRuntime {
        engine: TxEngine::with_target(target),
        status: tx.status,
        last_status: Duration::ZERO,
    };
    if let Some(hw) = hw.as_deref() {
        if let [channel] = hw.channels.as_slice() {
            runtime
                .engine
                .update_canopen_context(crate::send_engine::canopen::Context {
                    source: SOURCE,
                    channel: ChannelId::new(channel.request.desktop_channel),
                    generation: epoch,
                    health: channel.worker.health(),
                    capture_loss: 0,
                    virtual_bus: false,
                    relay: false,
                });
        }
    }
    let mut trigger_runtime = TriggerRuntime {
        host: TriggerHost::new(),
        port: triggers,
        last_status: None,
        backlog: VecDeque::new(),
        bus_events: Vec::new(),
        values: MeasuredValues::new(signals.and_then(SignalFeed::watch)),
    };
    trigger_runtime.publish(Duration::ZERO, true);
    // The virtual bus hosts one simulated XCP ECU; a hardware capture never.
    let mut virtual_xcp = match (source, hw.is_none()) {
        (CaptureSource::Virtual | CaptureSource::VirtualVehicle, true) => {
            crate::virtual_xcp::VirtualXcpEcu::new().ok()
        }
        _ => None,
    };
    // It also answers UDS on 7E0/7E8, so diagnostics work without hardware.
    let mut virtual_uds = match hw.is_none() {
        true => crate::diagnostics::virtual_bus_ecu(),
        false => None,
    };
    // It also answers J1939 requests at address 0x00 and is silent otherwise.
    let mut virtual_j1939 = hw.is_none().then(crate::j1939_widgets::virtual_ecu);
    // The demo vehicle replaces the fixed fixture traffic.
    let mut vehicle = match (source, hw.is_none()) {
        (CaptureSource::VirtualVehicle, true) => Some(crate::vehicle_sim::VehicleBus::new()),
        _ => None,
    };
    let mut virtual_evidence = VirtualEvidence::default();
    let mut commands_open = true;
    let mut sequence = 0_u64;
    let mut rx_index = 0_u64;
    // Millisecond ticks of the synthetic domain never move backwards, so
    // transmit observations interleave with the fixture traffic in order.
    let mut last_tick = 0_u64;
    let mut next_rx = Duration::ZERO;
    let mut publish_at: Option<Duration> = None;
    // The worker clock drives the fixture cadence and the TX scheduler.
    let clock = Instant::now();
    // Tick 0 of the synthetic clock maps to this instant in recordings. A
    // hardware session anchors its clock at the first frame instead.
    let mut spill = None;
    if hw.is_none() {
        tap.mark_epoch_now();
        if let Some(request) = spill_request {
            spill = Some(Arc::new(start_spill(
                request,
                tap.epoch().unwrap_or(0),
                tap.clock(),
                &tap.channels(),
            )?));
        }
    }
    if let Some(spill) = &spill {
        history.set_eviction_sink(Some(spill.sink().into_eviction_sink()));
        history.set_pressure_loss_sink(Some(spill.sink().into_pressure_sink()));
    }
    // Whole-history Trace queries ask for the retained batches through this
    // probe; answering is a batch-handle clone, never a wait for the reader.
    let probe = canexus_core::trace_query::HistoryProbe::<CanFrame>::new();
    let _probe_guard = CloseProbeOnDrop(probe.clone());
    runtime
        .engine
        .bind_interactive(capture_runtime.handle.generation());
    // All channels have opened, the scheduler is empty and the capture
    // resources are ready. Never enable TX on a stopped or faulted startup.
    if target.can_arm() && !stop_flag.load(Ordering::Acquire) {
        let faulted = hw.as_deref().is_some_and(|hw| {
            hw.channels.iter().any(|channel| {
                let health = channel.worker.health();
                fatal_text(&health).is_some() || bus_off_active(&health, 0)
            })
        });
        if faulted {
            runtime
                .engine
                .refuse_arm("Hardware fault at measurement start");
        } else {
            capture_runtime.establish_tx_readiness(&mut runtime.engine, clock.elapsed());
        }
    }
    runtime.publish(clock.elapsed(), true);
    // Without this, a silent bus would leave the snapshot without an epoch
    // and nothing bound to the running capture, such as XCP, could start.
    publish(
        output,
        &history,
        &capture_runtime.status(),
        &receiver,
        &budget,
        pages,
        epoch,
        spill.as_ref(),
        &time_origins,
        bus_store.current(),
        &probe,
        transfers.log(),
    )?;
    // Published after TX readiness, so a script that starts with the
    // measurement can send its first frame.
    service_worker.set_live(Some(capture_runtime.live_service(source, tx.scripts)));
    while let Err(mpsc::TryRecvError::Empty) = command.try_recv() {
        let now = clock.elapsed();
        if probe.has_request() {
            probe.serve(&history);
        }
        probe.serve_pages(&history);
        if apply_discard(discard, &mut history, spill.as_ref())? {
            publish_at.get_or_insert(now);
        }
        if let Some(bus) = vehicle.as_mut() {
            let fan_on_c = virtual_xcp.as_ref().map_or(
                crate::virtual_xcp::DEFAULT_FAN_ON_C,
                crate::virtual_xcp::VirtualXcpEcu::fan_on_c,
            );
            let mut frames = Vec::new();
            bus.poll(now, fan_on_c, |at, channel, frame| {
                frames.push((at, channel, frame));
            });
            for (at, channel, frame) in frames {
                last_tick = last_tick.max(at);
                let fixture = VirtualCanFixture {
                    at_tick: last_tick,
                    channel,
                    direction: EventDirection::Rx,
                    frame,
                };
                let event = virtual_event(fixture, sequence)?;
                match input.submit(input.generation(), event) {
                    Ok(()) => virtual_evidence.submitted(channel, sequence, false),
                    Err(SessionError::Ingest(IngestError::BatchBudgetExhausted)) => {}
                    Err(error) => return Err(format!("Capture input failed: {error:?}")),
                }
                sequence = sequence
                    .checked_add(1)
                    .ok_or("Virtual sequence exhausted")?;
                publish_at.get_or_insert(now + PUBLISH_DELAY);
            }
        } else if hw.is_none() && now >= next_rx {
            let mut fixture = fixtures[(rx_index % fixtures.len() as u64) as usize];
            let scheduled = rx_index
                .checked_mul(PERIOD.as_millis() as u64)
                .ok_or("Virtual clock exhausted")?;
            last_tick = last_tick.max(scheduled);
            fixture.at_tick = last_tick;
            let fixture = crate::demo_traffic::animate(fixture);
            let event = virtual_event(fixture, sequence)?;
            let channel = event.channel;
            match input.submit(input.generation(), event) {
                Ok(()) => virtual_evidence.submitted(channel, sequence, false),
                Err(SessionError::Ingest(IngestError::BatchBudgetExhausted)) => {}
                Err(error) => return Err(format!("Capture input failed: {error:?}")),
            }
            sequence = sequence
                .checked_add(1)
                .ok_or("Virtual sequence exhausted")?;
            rx_index = rx_index
                .checked_add(1)
                .ok_or("Virtual sequence exhausted")?;
            next_rx = PERIOD
                .checked_mul(u32::try_from(rx_index).unwrap_or(u32::MAX))
                .unwrap_or(Duration::MAX);
            publish_at.get_or_insert(now + PUBLISH_DELAY);
        }
        // Safety requests first: they cannot be lost to a full queue. Queued
        // starts are discarded so nothing restarts after a central stop.
        let safety_flags = apply_safety_flags(
            tx,
            &mut runtime.engine,
            hw.as_deref().map(|hw| &hw.bridge),
            now,
        );
        let stop_requested = safety_flags != 0;
        if stop_requested {
            tx.scripts.clear();
            capture_runtime.apply_safety(safety_flags, &mut runtime.engine);
        }
        // Apply queued revocations before checking either TX gate and emitting.
        service_worker.pump(&capture_runtime.service_target(&history), now);
        capture_runtime.reconcile(&mut runtime.engine, now);
        // Evaluate triggers and dispatch their TX and logging actions on this
        // thread, after the safety flags above, so a disarm or Stop all
        // requested by the UI always wins over a start in the same pass.
        trigger_runtime.pump(now);
        // After the commands above, so Stop all wins over a queued resume.
        if runtime.engine.take_stop_all() {
            trigger_runtime.host.pause_tx();
        }
        let effects = trigger_runtime.host.take_effects();
        if !effects.is_empty() {
            let service = capture_runtime.service.lock();
            dispatch(
                &mut trigger_runtime.host,
                effects,
                &mut runtime.engine,
                tx.jobs,
                triggers.logging,
                triggers.scripts,
                stop_requested,
                &mut ServiceStartGate {
                    gate: &capture_runtime.gate,
                    service: &service,
                },
                now,
            );
        }
        trigger_runtime.publish(now, false);
        if runtime.engine.canopen_busy() || runtime.engine.probe_status().busy() {
            if let Some(hw) = hw.as_deref() {
                if hw.relays() {
                    let upstream = capture_runtime.upstream_loss(&receiver);
                    let status = runtime.engine.probe_status();
                    if let Some((context, delivered)) = status
                        .probe
                        .filter(|_| status.busy())
                        .and_then(|probe| hw.channel_evidence(probe.channel, epoch, upstream))
                    {
                        runtime.engine.update_xcp_relay(context, delivered);
                    }
                    if let Some((context, delivered)) = runtime
                        .engine
                        .canopen_status()
                        .plan
                        .filter(|_| runtime.engine.canopen_busy())
                        .and_then(|plan| {
                            hw.channel_evidence(plan.endpoint().channel, epoch, upstream)
                        })
                    {
                        runtime.engine.update_canopen_relay(context, delivered);
                    }
                }
                if let [channel] = hw.channels.as_slice() {
                    runtime
                        .engine
                        .update_canopen_context(crate::send_engine::canopen::Context {
                            source: SOURCE,
                            channel: ChannelId::new(channel.request.desktop_channel),
                            generation: epoch,
                            health: channel.worker.health(),
                            capture_loss: capture_runtime.upstream_loss(&receiver),
                            virtual_bus: false,
                            relay: false,
                        });
                }
            }
        }
        // Recheck actual channel health and upstream loss before NMT dispatch.
        if runtime.engine.nmt_status().busy() {
            let request = runtime
                .engine
                .nmt_status()
                .request
                .expect("pending NMT request");
            let healthy = hw.as_deref().is_some_and(|hw| {
                hw.channels.iter().any(|channel| {
                    channel.request.desktop_channel == request.channel.get()
                        && crate::send_engine::nmt::healthy(&channel.worker.health())
                }) && hw.relay_loss() == 0
            });
            if !healthy || capture_runtime.upstream_loss(&receiver) != 0 {
                runtime
                    .engine
                    .cancel_nmt("NMT channel health or capture evidence lost");
            }
        }
        if virtual_xcp.is_some() {
            runtime
                .engine
                .update_canopen_context(virtual_evidence.context(
                    epoch,
                    runtime.engine.is_armed(),
                    capture_runtime.upstream_loss(&receiver),
                ));
        }
        tx.scripts.status.set_recording(tap.is_recording());
        capture_runtime.send_scripts(tx.scripts, &mut runtime.engine, now);
        // Execute due transmit requests on the virtual adapter and loop them
        // back as Tx observations through the same ingest path.
        let emissions = runtime.engine.step(now, TX_BATCH);
        if let Some(batch) = runtime.engine.take_xcp_measurements() {
            tx.scripts.status.push_values(&batch);
            if let Some(feed) = signals {
                feed.submit_xcp(batch);
            }
        }
        if let Some(news) = runtime.engine.take_xcp_context() {
            tap.note_xcp(news);
        }
        let emissions = match hw.as_deref() {
            Some(hw) => {
                hw.bridge.execute(&mut runtime.engine, emissions, now);
                Vec::new()
            }
            None => emissions,
        };
        for emission in emissions {
            last_tick = last_tick.max(millis(now));
            let fixture = VirtualCanFixture {
                at_tick: last_tick,
                channel: emission.channel,
                direction: EventDirection::Tx,
                frame: emission.frame,
            };
            let event = virtual_event(fixture, sequence)?;
            match input.submit(input.generation(), event) {
                Ok(()) => {
                    // Rows that send on other IDs do not hold XCP back.
                    let request = !emission.frame.id().is_extended()
                        && emission.frame.id().raw() == u32::from(crate::virtual_xcp::MASTER_ID);
                    virtual_evidence.submitted(emission.channel, sequence, request);
                    sequence = sequence
                        .checked_add(1)
                        .ok_or("Virtual sequence exhausted")?;
                    runtime.engine.confirm(emission.request, now);
                    publish_at.get_or_insert(now + PUBLISH_DELAY);
                    if let Some(ecu) = virtual_uds
                        .as_mut()
                        .filter(|_| emission.channel == crate::virtual_xcp::CHANNEL)
                    {
                        ecu.on_frame(&emission.frame, now);
                    }
                    if let Some(ecu) = virtual_j1939
                        .as_mut()
                        .filter(|_| emission.channel == crate::virtual_xcp::CHANNEL)
                    {
                        ecu.on_frame(&emission.frame, now);
                    }
                    let reply = virtual_xcp
                        .as_mut()
                        .and_then(|ecu| ecu.on_tx(emission.channel, &emission.frame, now));
                    if let Some(frame) = reply {
                        submit_virtual_rx(
                            &input,
                            &mut virtual_evidence,
                            &mut sequence,
                            last_tick,
                            frame,
                            true,
                        )?;
                    }
                }
                Err(SessionError::Ingest(IngestError::BatchBudgetExhausted)) => {
                    runtime.engine.fail(emission.request, TxFailure::Rejected);
                }
                Err(error) => return Err(format!("Capture input failed: {error:?}")),
            }
        }
        if hw.is_none() {
            for _ in 0..ECU_FRAMES_PER_PASS {
                let frame = virtual_uds.as_mut().and_then(|ecu| ecu.poll(now));
                let frame = frame.or_else(|| virtual_j1939.as_mut()?.poll(now));
                let Some(frame) = frame else { break };
                last_tick = last_tick.max(millis(now));
                submit_virtual_rx(
                    &input,
                    &mut virtual_evidence,
                    &mut sequence,
                    last_tick,
                    frame,
                    false,
                )?;
                publish_at.get_or_insert(now + PUBLISH_DELAY);
            }
        }
        if let Some(ecu) = virtual_xcp.as_mut() {
            let mut dtos = Vec::new();
            ecu.tick(now, |frame| dtos.push(frame));
            if !dtos.is_empty() {
                last_tick = last_tick.max(millis(now));
                for frame in dtos {
                    submit_virtual_rx(
                        &input,
                        &mut virtual_evidence,
                        &mut sequence,
                        last_tick,
                        frame,
                        false,
                    )?;
                }
                publish_at.get_or_insert(now + PUBLISH_DELAY);
            }
        }
        if let Some(hw) = hw.as_deref_mut() {
            hw.bridge.pump_reports(&mut runtime.engine, now);
            hw.bridge.reconcile(&mut runtime.engine, now);
            let receipt_boundary = history
                .newest()
                .map_or(0, |id| id.sequence.saturating_add(1));
            let hold = |event| {
                note_channel_state(tx.scripts, &event);
                trigger_runtime.hold_bus(event);
            };
            if bus_store.drain(hw, tap, input.generation(), receipt_boundary, hold) {
                publish_at.get_or_insert(now + PUBLISH_DELAY);
            }
            if hw.relays() {
                hw.pump_relay(&input, now)?;
            }
            if now >= hw.last_publish + STATUS_INTERVAL {
                hw.last_publish = now;
                let mut fatal = None;
                let mut received = 0_u64;
                let mut statuses = Vec::with_capacity(hw.channels.len());
                let mut bus_off = None;
                for channel in &mut hw.channels {
                    let health = channel.worker.health();
                    bus_stats.set_hardware(channel.request.desktop_channel, &health);
                    canopen.health(ChannelId::new(channel.request.desktop_channel), &health);
                    received = received.saturating_add(health.received_frames);
                    if fatal.is_none() {
                        fatal = fatal_text(&health)
                            .map(|text| format!("{}: {text}", channel.request.label()));
                    }
                    if bus_off_active(&health, channel.bus_reports) {
                        bus_off.get_or_insert(channel.request.desktop_channel);
                    }
                    channel.bus_reports = health.bus_status_reports;
                    statuses.push(channel.status(health));
                }
                if let Some(channel) = bus_off {
                    hw.bridge.bus_off(&mut runtime.engine, channel, now);
                }
                let received_changed = received != hw.seen_total;
                hw.seen_total = received;
                schedule_hardware_publish(&receiver, received_changed, now, &mut publish_at);
                *hardware_status
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = statuses;
                if let Some(text) = fatal {
                    // A fault on any channel ends the capture and, through
                    // the disarm below, all transmission.
                    hw_error = Some(text);
                    break;
                }
            }
        }
        capture_runtime
            .gate
            .finish_canopen(&mut capture_runtime.service.lock(), &mut runtime.engine);
        capture_runtime
            .gate
            .finish_nmt(&mut capture_runtime.service.lock(), &mut runtime.engine);
        capture_runtime
            .gate
            .reconcile_requests(&mut capture_runtime.service.lock(), &mut runtime.engine);
        capture_runtime.gate.reconcile_probe(
            &mut capture_runtime.service.lock(),
            &mut runtime.engine,
            clock.elapsed(),
        );
        runtime.publish(now, false);
        bus_stats.publish_tick(now);
        if publish_at.is_some_and(|due| now >= due) {
            publish_at = None;
            // Loss reported so far fences message timing before the next
            // observations; its exact position in the stream is unknown.
            let loss = capture_runtime
                .upstream_loss(&receiver)
                .saturating_add(hw.as_deref().map_or(0, HardwareRuntime::relay_loss));
            bus_stats.note_loss(loss);
            transfers.note_loss(loss);
            if let Some(collector) = &mut uds {
                collector.note_loss(loss);
            }
            while let Ok(delivery) = receiver.recv_timeout(Duration::ZERO) {
                if !clock_ready {
                    clock_ready = adopt_hardware_clock(
                        &delivery.batch,
                        tap,
                        spill_request,
                        &mut history,
                        &mut spill,
                    )?;
                }
                tap.submit(&delivery);
                submit_signals(signals, &delivery.batch);
                bus_stats.observe(delivery.batch.events());
                transfers.observe(delivery.batch.events());
                script_canopen.observe(&transfers.log().canopen, delivery.batch.events());
                if let Some(collector) = &mut uds {
                    collector.observe(delivery.batch.events(), clock.elapsed());
                }
                canopen.observe(delivery.batch.events(), clock.elapsed());
                trigger_runtime.feed(&delivery.batch);
                let checking = runtime.engine.probe_status().busy();
                virtual_evidence.delivered(delivery.batch.events());
                if let Some(hw) = hw.as_deref_mut().filter(|hw| hw.relays()) {
                    hw.note_delivered(delivery.batch.events());
                }
                runtime.engine.feed_frames(delivery.batch.events(), now);
                if checking && !runtime.engine.probe_status().busy() {
                    if let Some(hw) = hw.as_deref() {
                        hw.bridge.withdraw_stale(&runtime.engine);
                    }
                }
                append(&mut history, &mut time_origins, delivery.batch)?;
            }
            trigger_runtime.queue_bus();
            let loss = capture_runtime
                .upstream_loss(&receiver)
                .saturating_add(hw.as_deref().map_or(0, HardwareRuntime::relay_loss));
            bus_stats.note_loss(loss);
            transfers.note_loss(loss);
            if let Some(collector) = &mut uds {
                collector.note_loss(loss);
            }
            tap.note_loss(input.generation(), loss);
            history
                .trim_for_headroom(
                    &budget,
                    headroom,
                    NonZeroUsize::new(CAPTURE_QUEUE_BATCHES).expect("positive queue limit"),
                )
                .map_err(|error| format!("Trace pressure relief: {error:?}"))?;
            publish(
                output,
                &history,
                &capture_runtime.status(),
                &receiver,
                &budget,
                pages,
                epoch,
                spill.as_ref(),
                &time_origins,
                bus_store.current(),
                &probe,
                transfers.log(),
            )?;
        }
        // No frames wait for delivery, so silence is silence of the ECU.
        if let Some(collector) = uds.as_mut().filter(|_| publish_at.is_none()) {
            collector.tick(clock.elapsed());
        }
        let canopen_now = clock.elapsed();
        if canopen.due(canopen_now) {
            canopen.tick(
                canopen_now,
                capture_runtime
                    .upstream_loss(&receiver)
                    .saturating_add(hw.as_deref().map_or(0, HardwareRuntime::relay_loss)),
            );
        }
        match command.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {}
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
        }
        let mut wake = if hw.is_some() {
            now + HARDWARE_WAIT
        } else if let Some(bus) = vehicle.as_ref() {
            bus.next_due().min(now + MAX_WAIT)
        } else {
            next_rx.min(now + MAX_WAIT)
        };
        if let Some(due) = publish_at {
            wake = wake.min(due);
        }
        if let Some(due) = runtime.engine.next_wake() {
            wake = wake.min(due);
        }
        if let Some(due) = virtual_xcp.as_ref().and_then(|ecu| ecu.next_wake()) {
            wake = wake.min(due);
        }
        if virtual_uds.as_ref().is_some_and(|ecu| ecu.busy())
            || virtual_j1939.as_ref().is_some_and(|ecu| ecu.busy())
        {
            wake = wake.min(now + HARDWARE_WAIT);
        }
        if !tx.scripts.is_empty() {
            wake = now;
        }
        let wait = wake.saturating_sub(clock.elapsed());
        if commands_open {
            match tx.commands.recv_timeout(wait) {
                Ok(request) => {
                    let nmt_ready = if let TxCommand::CanopenNmt(nmt) = &request {
                        !stop_flag.load(Ordering::SeqCst)
                            && capture_runtime.upstream_loss(&receiver) == 0
                            && hw.as_deref().is_some_and(|hw| {
                                hw.relay_loss() == 0
                                    && hw.channels.iter().any(|channel| {
                                        channel.request.desktop_channel == nmt.channel.get()
                                            && crate::send_engine::nmt::healthy(
                                                &channel.worker.health(),
                                            )
                                    })
                            })
                            && canopen.nmt_ready(*nmt, clock.elapsed())
                    } else {
                        false
                    };
                    if let Some(hw) = hw.as_deref().filter(|hw| hw.relays()) {
                        // A command during an operation never replaces its evidence.
                        let upstream = capture_runtime.upstream_loss(&receiver);
                        match &request {
                            TxCommand::XcpProbe(probe) | TxCommand::XcpDynamic(probe, _)
                                if !runtime.engine.probe_status().busy() =>
                            {
                                if let Some((context, delivered)) =
                                    hw.channel_evidence(probe.channel, epoch, upstream)
                                {
                                    runtime.engine.update_xcp_relay(context, delivered);
                                }
                            }
                            TxCommand::CanopenSdo(sdo) if !runtime.engine.canopen_busy() => {
                                let channel = sdo.plan.endpoint().channel;
                                if let Some((context, delivered)) =
                                    hw.channel_evidence(channel, epoch, upstream)
                                {
                                    runtime.engine.update_canopen_relay(context, delivered);
                                }
                            }
                            _ => {}
                        }
                    }
                    capture_runtime.apply_tx(
                        hw.as_deref(),
                        &mut runtime.engine,
                        request,
                        clock.elapsed(),
                        nmt_ready,
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    commands_open = false;
                }
            }
        } else {
            thread::sleep(wait);
        }
    }
    // Capture stop ends every transmit job before the session drains. The
    // adapter is disarmed first, so nothing queued can still be sent.
    if let Some(hw) = hw.as_deref() {
        hw.bridge.disarm();
    }
    // Release the borrow of the channels: the service closes them (and
    // drains the relays into the still-live main session) when it stops the
    // session below.
    drop(hw_guard);
    runtime.engine.cancel_probe("Capture stopped");
    capture_runtime.gate.reconcile_probe(
        &mut capture_runtime.service.lock(),
        &mut runtime.engine,
        clock.elapsed(),
    );
    if runtime.engine.canopen_busy() {
        runtime
            .engine
            .refuse_canopen("Capture stopped before final SDO verification");
    }
    capture_runtime
        .gate
        .finish_canopen(&mut capture_runtime.service.lock(), &mut runtime.engine);
    runtime
        .engine
        .cancel_nmt("Capture stopped before NMT confirmation");
    capture_runtime
        .gate
        .finish_nmt(&mut capture_runtime.service.lock(), &mut runtime.engine);
    runtime.engine.cancel_uds("Measurement stopped");
    runtime.engine.cancel_j1939("Measurement stopped");
    capture_runtime
        .gate
        .reconcile_requests(&mut capture_runtime.service.lock(), &mut runtime.engine);
    drop(runtime);
    // Entry points sharing the service lose it before the session stops.
    service_worker.close(&capture_runtime.service);
    capture_runtime.close_gate();
    let final_status = thread::scope(|scope| {
        let stop = scope.spawn(|| capture_runtime.stop());
        while let Ok(delivery) = receiver.recv_timeout(config.stop_grace) {
            if !clock_ready {
                clock_ready = adopt_hardware_clock(
                    &delivery.batch,
                    tap,
                    spill_request,
                    &mut history,
                    &mut spill,
                )?;
            }
            tap.submit(&delivery);
            submit_signals(signals, &delivery.batch);
            bus_stats.observe(delivery.batch.events());
            transfers.observe(delivery.batch.events());
            script_canopen.observe(&transfers.log().canopen, delivery.batch.events());
            if let Some(collector) = &mut uds {
                collector.observe(delivery.batch.events(), clock.elapsed());
            }
            canopen.observe(delivery.batch.events(), clock.elapsed());
            trigger_runtime.feed(&delivery.batch);
            append(&mut history, &mut time_origins, delivery.batch)?;
        }
        stop.join()
            .map_err(|_| "Capture stop worker panicked".to_owned())?
    })?;
    if let Some(feed) = signals {
        // Let the decoder read the final batches before the history that
        // holds them is released (DEV-DEC-050).
        feed.drain(SIGNAL_DRAIN_TIMEOUT);
    }
    let mut final_relay_loss = 0;
    if let Some(driver) = &driver {
        debug_assert!(driver.is_closed(), "the service closed the device");
        {
            let mut guard = driver.lock();
            if let Some(hw) = guard.as_mut() {
                final_relay_loss = hw.relay_loss();
                canopen.note_loss(final_relay_loss);
                for channel in &hw.channels {
                    canopen.health(
                        ChannelId::new(channel.request.desktop_channel),
                        &channel.worker.health(),
                    );
                }
                // Events queued between the last pass and the join.
                let receipt_boundary = history
                    .newest()
                    .map_or(0, |id| id.sequence.saturating_add(1));
                let hold = |event| {
                    note_channel_state(tx.scripts, &event);
                    trigger_runtime.hold_bus(event);
                };
                bus_store.drain(hw, tap, input.generation(), receipt_boundary, hold);
                *hardware_status
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = hw.statuses();
            }
        }
        if let Some(error) = driver.take_close_error() {
            return Err(error);
        }
    }
    // Final (not live) snapshot; an early error return publishes it on drop.
    drop(bus_stats);
    let final_loss = final_status
        .sources
        .first()
        .map_or(0, |source| source.ingest.rejected_events)
        .saturating_add(
            receiver
                .status()
                .map_or(0, |status| status.delivery.dropped_events),
        );
    tap.note_loss(
        input.generation(),
        final_loss.saturating_add(final_relay_loss),
    );
    if let Some(error) = &hw_error {
        tap.note_capture_failure(error);
    }
    canopen.tick(clock.elapsed(), final_loss);
    drop(canopen);
    if let Some(spill) = &spill {
        // Bounded: a stuck disk must not keep the worker from finishing. The
        // timeout is reported by the health counters.
        spill.stop(SPILL_STOP_WAIT);
    }
    // A discard requested just before Stop still applies.
    apply_discard(discard, &mut history, spill.as_ref())?;
    publish(
        output,
        &history,
        &final_status,
        &receiver,
        &budget,
        pages,
        epoch,
        spill.as_ref(),
        &time_origins,
        bus_store.current(),
        &probe,
        transfers.log(),
    )?;
    {
        let mut snapshot = output.lock().expect("trace snapshot");
        snapshot.archive = Some(Arc::new(StoppedHistory {
            history: Some(history),
        }));
        if hw_error.is_some() {
            snapshot.error = hw_error;
        }
    }
    Ok(())
}

/// Serves a pending [`Capture::discard_through`] request. The batches and the
/// disk segments are released on their own thread: freeing a large history or
/// waiting for the disk must not delay capture. Returns whether one was served.
fn apply_discard(
    request: &AtomicU64,
    history: &mut TraceHistory<CanFrame>,
    spill: Option<&Arc<TraceSpill>>,
) -> Result<bool, String> {
    let Some(sequence) = request.swap(0, Ordering::SeqCst).checked_sub(1) else {
        return Ok(false);
    };
    let released = history
        .discard_through(sequence)
        .map_err(|error| format!("Trace discard: {error:?}"))?;
    let spill = spill.cloned();
    // If spawning fails, Rust drops the moved closure and its batches. A disk
    // error is counted by the health counters of the disk history.
    let _ = thread::Builder::new()
        .name("trace-release".into())
        .spawn(move || {
            drop(released);
            if let Some(spill) = spill {
                let _ = spill.clear(SPILL_CLEAR_WAIT);
            }
        });
    Ok(true)
}

/// Releases waiting queries when the worker ends, also on an early error.
struct CloseProbeOnDrop(canexus_core::trace_query::HistoryProbe<CanFrame>);

impl Drop for CloseProbeOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Applies the UI's never-lost safety requests (Stop all, disarm) to the TX
/// engine and discards queued starts. The worker runs this before trigger
/// actions are dispatched in the same pass, so a pending disarm or Stop all
/// always wins over a trigger-initiated start. Returns whether a safety
/// request was handled; the caller then blocks trigger starts for this pass.
fn apply_safety_flags(
    tx: &TxPort<'_>,
    engine: &mut TxEngine,
    bridge: Option<&TxBridge<canexus_hardware::worker::TxHandle>>,
    now: Duration,
) -> u8 {
    let flags = tx.safety.swap(0, Ordering::SeqCst);
    if flags == 0 {
        return 0;
    }
    while let Ok(request) = tx.commands.try_recv() {
        if !matches!(
            request,
            TxCommand::Start { .. }
                | TxCommand::SeqStart { .. }
                | TxCommand::CanopenSdo(_)
                | TxCommand::XcpProbe(_)
                | TxCommand::XcpDynamic(..)
                | TxCommand::CanopenNmt(_)
                | TxCommand::Uds(_)
                | TxCommand::J1939(_)
                | TxCommand::UdsKeepAlive(Some(_))
                | TxCommand::Interactive(_)
                | TxCommand::Arm(true)
        ) {
            match bridge {
                Some(bridge) => bridge.apply(engine, request, now),
                None => engine.apply(request, now),
            }
        } else if let TxCommand::Uds(request) = request {
            engine.refuse_uds(request.ticket, "Stopped by the user");
        } else if let TxCommand::J1939(request) = request {
            engine.refuse_j1939(request.ticket, "Stopped by the user");
        } else if let TxCommand::Interactive(request) = request {
            // Report the discarded command, or its widget waits forever.
            engine.refuse_interactive(
                request.serial,
                canexus_core::transmit::interactive::InteractiveError::HostDenied(
                    "Stop all was requested".into(),
                ),
            );
        } else if let TxCommand::SeqStart { id, .. } = request {
            engine.refuse_sequence(id, "Stop all was requested");
        }
    }
    if flags & SAFETY_DISARM != 0 {
        match bridge {
            Some(bridge) => bridge.apply(engine, TxCommand::Arm(false), now),
            None => engine.apply(TxCommand::Arm(false), now),
        }
    }
    if flags & SAFETY_STOP_ALL != 0 {
        match bridge {
            Some(bridge) => bridge.apply(engine, TxCommand::StopAll, now),
            None => engine.apply(TxCommand::StopAll, now),
        }
    }
    flags
}

/// Offers a delivered batch to the signal decoder without ever blocking or
/// copying it. The decoder reads it from the retained Trace history
/// (DEV-DEC-050), so call this before the history admits the batch.
fn submit_signals(
    signals: Option<&SignalFeed>,
    batch: &canexus_core::ingest::SharedBatch<CanFrame>,
) {
    if let Some(feed) = signals {
        feed.submit_batch(batch);
    }
}

/// Schedule a publication on hardware progress or actual queued delivery.
/// A driver counter can advance before a relay or main-session timer
/// publishes its batch. If the first deadline drains an empty queue, the
/// next status tick must notice late data even without further bus traffic.
fn schedule_hardware_publish(
    receiver: &Subscription,
    received_changed: bool,
    now: Duration,
    publish_at: &mut Option<Duration>,
) {
    if received_changed
        || receiver
            .status()
            .is_some_and(|status| status.pending_events > 0)
    {
        publish_at.get_or_insert(now + PUBLISH_DELAY);
    }
}

/// Events lost before they reached a recorder: ingest rejections plus
/// receiver queue drops (monotonic totals).
fn upstream_loss(session: &CaptureSession, receiver: &Subscription) -> u64 {
    let rejected = session
        .status()
        .sources
        .first()
        .map_or(0, |source| source.ingest.rejected_events);
    let dropped = receiver
        .status()
        .map_or(0, |status| status.delivery.dropped_events);
    rejected.saturating_add(dropped)
}

/// Waits until `live_bytes` is zero, publishing `waiting_for_release` meanwhile.
/// Returns `Ok(false)` if stopped first, and an error once `limit` elapses.
fn wait_for_release(
    command: &mpsc::Receiver<()>,
    output: &Mutex<Snapshot>,
    live_bytes: impl Fn() -> usize,
    limit: Duration,
) -> Result<bool, String> {
    if live_bytes() == 0 {
        return Ok(true);
    }
    output.lock().expect("trace snapshot").waiting_for_release = true;
    let began = std::time::Instant::now();
    let result = loop {
        match command.recv_timeout(Duration::from_millis(10)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(false),
        }
        if live_bytes() == 0 {
            break Ok(true);
        }
        if began.elapsed() >= limit {
            break Err("Previous capture memory was not released in time".to_owned());
        }
    };
    output.lock().expect("trace snapshot").waiting_for_release = false;
    result
}

fn append(
    history: &mut TraceHistory<CanFrame>,
    origins: &mut crate::trace_format::TimeOrigins,
    batch: canexus_core::ingest::SharedBatch<CanFrame>,
) -> Result<(), String> {
    // The host clock is read once per newly seen clock domain, right as the
    // worker takes the batch: the closest point the Trace path has to the
    // frame's arrival. Frames of known clocks never call it.
    origins.record_first_with(batch.events(), &mut |ts| {
        crate::trace_format::WallClock::host_receive(ts, std::time::SystemTime::now())
    });
    history
        .append(batch)
        .map_err(|error| format!("Trace history: {error:?}"))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn publish(
    output: &Mutex<Snapshot>,
    history: &TraceHistory<CanFrame>,
    status: &SessionStatus,
    receiver: &Subscription,
    budget: &BatchBudget,
    pages: &Mutex<PageRequests>,
    epoch: u64,
    spill: Option<&Arc<TraceSpill>>,
    time_origins: &crate::trace_format::TimeOrigins,
    bus_events: BusEventSet,
    probe: &canexus_core::trace_query::HistoryProbe<CanFrame>,
    transfers: &TransferLog,
) -> Result<(), String> {
    let (receiver_status, pending_batches) = receiver
        .status_and_pending_batches()
        .expect("attached receiver");
    let anchors = *pages.lock().expect("Trace page requests");
    let (rows, comparison_rows) = project_pages(history, anchors)?;
    *output.lock().expect("trace snapshot") = Snapshot {
        rows,
        comparison_rows,
        original_provenance: Default::default(),
        bus_event_correlations: Arc::default(),
        anchors,
        retained: history.stats().retained_events,
        oldest: history.oldest().map(|id| id.sequence),
        newest: history.newest().map(|id| id.sequence),
        archive: None,
        accepted: status.sources[0].ingest.accepted_events,
        rejected: status.sources[0].ingest.rejected_events,
        receiver_loss: receiver_status.delivery.dropped_events,
        last_rejection: status.sources[0].ingest.last_rejection,
        last_receiver_loss: receiver_status.delivery.last_loss,
        evicted: history.stats().evicted_events,
        admitted: history.stats().admitted_events,
        cleared: 0,
        pressure: Some(CapturePressure {
            queue_pending_batches: pending_batches,
            queue_pending_events: receiver_status.pending_events,
            queue_overflow_events: receiver_status.overflow_events,
            queue_peak_batches: receiver_status.peak_pending_batches,
            queue_capacity_batches: CAPTURE_QUEUE_BATCHES,
            shared_batch_target_bytes: budget.target_bytes(),
            shared_batch_limit_bytes: budget.limit_bytes(),
            shared_batch_peak_bytes: budget.peak_bytes(),
        }),
        error: None,
        epoch,
        waiting_for_release: false,
        spill: spill.cloned(),
        gaps: Default::default(),
        probe: Some(probe.clone()),
        replay: None,
        replay_order: Default::default(),
        query: Default::default(),
        time_origins: time_origins.clone(),
        bus_events,
        transfers: transfers.clone(),
    };
    Ok(())
}

type BusObservation = Observed<canexus_core::can::bus_event::CanBusEvent>;

/// Tells scripts the error state a controller reported.
fn note_channel_state(scripts: &ScriptTxQueue, event: &BusObservation) {
    if let canexus_core::can::bus_event::CanBusEvent::StateChange { state, .. } = event.value {
        scripts.status.set_channel(event.channel, state);
    }
}

/// The session's bounded bus-event ring plus a cached immutable copy for the
/// snapshot, rebuilt only when the ring changed.
struct BusEventStore {
    ring: BusEventRing,
    published: Option<u64>,
    set: BusEventSet,
    receipt_boundary: u64,
}

impl BusEventStore {
    fn new() -> Self {
        Self {
            ring: BusEventRing::new(BUS_EVENT_RING_CAPACITY),
            published: None,
            set: BusEventSet::default(),
            receipt_boundary: 0,
        }
    }

    /// Moves pending events of every hardware channel into the ring; returns
    /// whether anything arrived.
    fn drain(
        &mut self,
        hw: &HardwareRuntime,
        tap: &RecordingTap,
        generation: Generation,
        receipt_boundary: u64,
        mut seen: impl FnMut(BusObservation),
    ) -> bool {
        self.receipt_boundary = self.receipt_boundary.max(receipt_boundary);
        let before = self.ring.version();
        let mut upstream = 0_u64;
        for channel in &hw.channels {
            self.absorb(|max, sink| {
                channel.worker.drain_bus_events(max, |event| {
                    tap.submit_bus(generation, event);
                    seen(event);
                    sink(event);
                });
            });
            upstream = upstream.saturating_add(channel.worker.bus_events_dropped());
        }
        tap.note_bus_loss(generation, upstream);
        self.ring.set_upstream_dropped(upstream);
        self.ring.version() != before
    }

    /// Pulls from one source in chunks of `BUS_EVENT_DRAIN` until it is empty,
    /// so a full worker queue (`BUS_EVENT_CAPACITY`) is taken completely, for
    /// example at stop. The pass count is bounded so a source that keeps
    /// producing cannot hold the capture thread.
    fn absorb(&mut self, mut take: impl FnMut(usize, &mut dyn FnMut(BusObservation))) {
        const MAX_PASSES: usize =
            canexus_hardware::worker::BUS_EVENT_CAPACITY / BUS_EVENT_DRAIN + 2;
        for _ in 0..MAX_PASSES {
            let mut taken = 0;
            take(BUS_EVENT_DRAIN, &mut |event| {
                self.ring
                    .push_at_receipt_boundary(event, self.receipt_boundary);
                taken += 1;
            });
            if taken < BUS_EVENT_DRAIN {
                break;
            }
        }
    }

    /// Cheap clone of the current set (`Arc` bump unless the ring changed).
    fn current(&mut self) -> BusEventSet {
        let version = self.ring.version();
        if self.published != Some(version) {
            self.set = self.ring.snapshot();
            self.published = Some(version);
        }
        self.set.clone()
    }
}

type ProjectedRows = Arc<[Observed<CanFrame>]>;

fn project_pages(
    history: &TraceHistory<CanFrame>,
    anchors: PageRequests,
) -> Result<(ProjectedRows, ProjectedRows), String> {
    let page = |anchor| -> Result<ProjectedRows, String> {
        Ok(history
            .sequence_page(anchor, ROW_LIMIT)
            .map_err(|error| format!("Trace page: {error:?}"))?
            .into_iter()
            .copied()
            .collect())
    };
    let primary = page(anchors[0])?;
    let comparison = if anchors[0] == anchors[1] {
        Arc::clone(&primary)
    } else {
        page(anchors[1])?
    };
    Ok((primary, comparison))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_link::ServiceRequest;
    use canexus_core::app_service::{AuditAction, PhysicalEndpoint, PhysicalSelection};
    use canexus_core::can::CanFormat;
    use std::fs;
    use std::time::Instant;

    #[test]
    fn release_wait_publishes_status_and_honours_stop_and_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let output = Mutex::new(Snapshot::default());
        let (stop, command) = mpsc::sync_channel(1);
        let live = AtomicUsize::new(0);
        assert_eq!(
            wait_for_release(
                &command,
                &output,
                || live.load(Ordering::SeqCst),
                RELEASE_WAIT
            ),
            Ok(true)
        );
        live.store(8, Ordering::SeqCst);
        let command = thread::scope(|scope| {
            let (output, live, command) = (&output, &live, command);
            let waiter = scope.spawn(move || {
                let result = wait_for_release(
                    &command,
                    output,
                    || live.load(Ordering::SeqCst),
                    RELEASE_WAIT,
                );
                (result, command)
            });
            let began = Instant::now();
            while !output.lock().unwrap().waiting_for_release {
                assert!(began.elapsed() < Duration::from_secs(5));
                thread::yield_now();
            }
            live.store(0, Ordering::SeqCst);
            let (result, returned) = waiter.join().unwrap();
            assert_eq!(result, Ok(true));
            returned
        });
        assert!(!output.lock().unwrap().waiting_for_release);
        live.store(8, Ordering::SeqCst);
        stop.send(()).unwrap();
        assert_eq!(
            wait_for_release(
                &command,
                &output,
                || live.load(Ordering::SeqCst),
                RELEASE_WAIT
            ),
            Ok(false)
        );
        assert_eq!(
            wait_for_release(
                &command,
                &output,
                || live.load(Ordering::SeqCst),
                Duration::ZERO
            )
            .unwrap_err(),
            "Previous capture memory was not released in time"
        );
        assert!(!output.lock().unwrap().waiting_for_release);
    }

    #[cfg(target_os = "linux")]
    fn write_cgroup(path: &std::path::Path, limit: &str, usage: &str) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("memory.max"), limit).unwrap();
        fs::write(path.join("memory.current"), usage).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom_uses_finite_current_and_tightest_parent() {
        let root = std::env::temp_dir().join(format!("canexus-cgroup-{}", std::process::id()));
        let mount = root.join("mount");
        let parent = mount.join("parent");
        let child = parent.join("child");
        write_cgroup(&mount, "1000", "350");
        write_cgroup(&parent, "550", "300");
        write_cgroup(&child, "500", "150");
        assert_eq!(cgroup_headroom_at(&child, &mount), Some(250));
        write_cgroup(&child, "200", "150");
        assert_eq!(cgroup_headroom_at(&child, &mount), Some(50));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_max_and_missing_or_invalid_files_are_ignored() {
        let root = std::env::temp_dir().join(format!("canexus-cgroup-max-{}", std::process::id()));
        let mount = root.join("mount");
        write_cgroup(&mount, "max", "0");
        write_cgroup(&mount.join("child"), "not-a-limit", "not-usage");
        assert_eq!(cgroup_headroom_at(&mount.join("child"), &mount), None);
        write_cgroup(&mount.join("child"), "max", "0");
        assert_eq!(cgroup_headroom_at(&mount.join("child"), &mount), None);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn known_exhausted_limit_is_zero_headroom() {
        let root = std::env::temp_dir().join(format!("canexus-cgroup-zero-{}", std::process::id()));
        let mount = root.join("mount");
        write_cgroup(&mount, "100", "100");
        assert_eq!(cgroup_headroom_at(&mount, &mount), Some(0));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn meminfo_parser_uses_available_and_valid_units() {
        assert_eq!(
            meminfo_available_bytes("MemTotal: 42 kB\nMemAvailable: 8 kB\n"),
            Some(8192)
        );
        assert_eq!(meminfo_available_bytes("MemAvailable: invalid kB"), None);
    }

    #[test]
    fn automatic_profile_falls_back_only_without_telemetry() {
        assert_eq!(
            automatic_profile(None).unwrap().total_bytes(),
            DEFAULT_RAM_MIB * MIB
        );
        let minimum_headroom = 2 * MIN_RAM_MIB * MIB;
        let error = automatic_profile(Some(minimum_headroom - 1)).unwrap_err();
        assert!(error.contains("minimum 16 MiB"));
        assert_eq!(
            automatic_profile(Some(minimum_headroom))
                .unwrap()
                .total_bytes(),
            MIN_RAM_MIB * MIB
        );
    }

    #[test]
    fn retention_test_cap_only_lowers_and_ignores_invalid_values() {
        assert_eq!(apply_retention_test_cap(1000, 100, None), 1000);
        assert_eq!(apply_retention_test_cap(1000, 100, Some("4")), 400);
        assert_eq!(apply_retention_test_cap(1000, 100, Some(" 4 ")), 400);
        assert_eq!(apply_retention_test_cap(1000, 100, Some("50")), 1000);
        for bad in ["0", "-1", "x", "", "99999999999999999999999"] {
            assert_eq!(
                apply_retention_test_cap(1000, 100, Some(bad)),
                1000,
                "{bad}"
            );
        }
        assert_eq!(apply_retention_test_cap(1000, usize::MAX, Some("2")), 1000);
    }

    fn run_to_stop(spill: Option<SpillRequest>) -> Snapshot {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let mut capture = Capture::start_with_spill(
            Arc::clone(&snapshot),
            manager,
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
            spill,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while snapshot.lock().unwrap().rows.is_empty() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        capture.stop();
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let result = snapshot.lock().unwrap().clone();
        assert!(result.error.is_none(), "{:?}", result.error);
        result
    }

    #[test]
    fn snapshot_publishes_the_first_frame_as_a_stable_time_origin() {
        let result = run_to_stop(None);
        let first = result.rows.first().expect("rows").timestamp;
        let ctx = crate::trace_format::ViewContext {
            origins: Some(&result.time_origins),
            ..Default::default()
        };
        // The first retained frame is at or after the origin and is exact.
        assert!(ctx.relative_ms(&first).is_some());
    }

    #[test]
    fn live_capture_records_one_host_wall_reading_per_clock_domain() {
        use crate::trace_format::{TimeMode, WallSource, Zone};
        let before = std::time::SystemTime::now();
        let result = run_to_stop(None);
        let after = std::time::SystemTime::now();
        let rows = &result.rows;
        let first = rows.first().expect("rows").timestamp;
        let wall = result
            .time_origins
            .wall_clock(&first)
            .expect("wall reading of the capture clock");
        assert_eq!(wall.source, WallSource::HostReceive);
        let unix = |t| crate::trace_format::system_time_unix_ns(t).unwrap();
        assert!((unix(before)..=unix(after)).contains(&wall.anchor_unix_ns));
        // Every later frame of the same clock maps through that one reading.
        let ctx = crate::trace_format::ViewContext {
            origins: Some(&result.time_origins),
            time_mode: TimeMode::Absolute,
            zone: Zone::Utc,
            ..Default::default()
        };
        let last = rows.last().unwrap().timestamp;
        assert_ne!(ctx.time_cell(&first), "n/a");
        let (a, _) = result.time_origins.wall_unix_ns(&first).unwrap();
        let (b, _) = result.time_origins.wall_unix_ns(&last).unwrap();
        assert_eq!(
            b - a,
            crate::trace_format::ticks_to_ns(
                i128::from(last.ticks) - i128::from(first.ticks),
                last.resolution,
            )
        );
    }

    #[test]
    fn spill_off_creates_no_cache_files() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let result = run_to_stop(None);
        assert!(result.spill.is_none());
        assert!(!cache.exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn spill_on_creates_a_session_cache_and_seals_it_at_stop() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let result = run_to_stop(Some(SpillRequest {
            directory: cache.clone(),
            quota_bytes: 64 << 20,
        }));
        let spill = result.spill.expect("spill handle in the final snapshot");
        assert!(spill.directory().starts_with(&cache));
        assert!(spill.directory().is_dir());
        let stats = spill.stats();
        assert_eq!(stats.quota_bytes, 64 << 20);
        assert!(!stats.stop_timed_out);
        assert_eq!(stats.dropped_events, 0);
        // The archive keeps the segments queryable until the snapshot is dropped.
        drop(spill);
    }

    #[test]
    fn spill_start_failure_is_reported_and_stops_the_worker() {
        let root = tempfile::tempdir().unwrap();
        let blocker = root.path().join("file");
        fs::write(&blocker, b"x").unwrap();
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let capture = Capture::start_with_spill(
            Arc::clone(&snapshot),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
            Some(SpillRequest {
                directory: blocker.join("cache"),
                quota_bytes: 64 << 20,
            }),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let error = snapshot.lock().unwrap().error.clone().expect("error");
        assert!(error.contains("temporary disk history"), "{error}");
    }

    #[test]
    fn virtual_capture_times_demo_dbc_messages_against_their_cycle_time() {
        use crate::dbc_library::{import_text, ChannelScope, DbcSlot, DEMO_DBC};
        use crate::msg_timing::TimeoutChoice;
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let mut capture = Capture::start(
            snapshot,
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        let demo = DbcSlot {
            entry: Arc::new(
                import_text(
                    canexus_core::dbc::DbcSourceId::new(1),
                    "demo".into(),
                    None,
                    DEMO_DBC,
                    false,
                )
                .unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        };
        capture.configure_message_timing(&[demo], TimeoutChoice::Cycles200);
        let deadline = Instant::now() + Duration::from_secs(20);
        let timed = loop {
            let timing = capture.bus_statistics().timing;
            let seen = timing
                .rows
                .iter()
                .filter(|row| row.periods.is_some_and(|periods| periods.count >= 2))
                .count();
            // Both messages of the DBC and the one it does not have.
            if seen == 3 {
                break timing;
            }
            assert!(Instant::now() < deadline, "no message timing: {timing:?}");
            thread::sleep(Duration::from_millis(50));
        };
        // Both demo messages repeat every 4 x 75 ms on the synthetic clock.
        // The DBC applies to all channels, so each channel lists both; the
        // message the channel does not carry stays "not seen", never a
        // timeout.
        assert_eq!(timed.cycle_messages, 2);
        assert_eq!(timed.rows.len(), 5);
        let unseen = canexus_core::statistics::message_timing::TimeoutState::Unknown;
        for row in timed.rows.iter().filter(|row| row.observations == 0) {
            assert_eq!(row.state, unseen);
        }
        for row in timed.rows.iter().filter(|row| row.observations > 0) {
            let periods = row.periods.unwrap();
            assert!((periods.mean_ns - 300e6).abs() < 1.0, "{row:?}");
            if row.expected.is_none() {
                assert!(row.name.is_empty() && row.timeout.is_none());
                continue;
            }
            assert!(
                row.mean_error_ns(crate::msg_timing::Period::Start)
                    .unwrap()
                    .abs()
                    < 1.0
            );
            assert_eq!(row.timeout, Some(Duration::from_millis(600)));
            assert_ne!(
                row.state,
                canexus_core::statistics::message_timing::TimeoutState::Exceeded
            );
        }
        capture.stop();
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let last = capture.bus_statistics().timing;
        assert_eq!(
            last.rows.iter().filter(|row| row.observations >= 3).count(),
            3
        );
    }

    /// DEV-DEC-050: a stalled decoder catches up from the retained history
    /// and decodes every frame, including those delivered while stopping.
    #[test]
    fn stalled_decoder_loses_no_live_frames() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcLibrary, DEMO_DBC},
            signal_store::{FeedOrigin, SeriesMeta, SignalHub},
        };
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let slots = library.snapshot();
        let hub = SignalHub::with_capacity(4096).unwrap();
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&slots));
            let can_id = canexus_core::can::CanId::standard(0x123).unwrap();
            let message = slots[0].entry.message(can_id).unwrap();
            let signal = message
                .message
                .signals
                .iter()
                .find(|signal| signal.name == "Throttle")
                .unwrap();
            state
                .select(SeriesMeta::new(id.get(), can_id, &message.message, signal))
                .unwrap();
        });
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let mut capture = Capture::start(
            Arc::clone(&snapshot),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            Some(hub.feed(FeedOrigin::Live)),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while snapshot.lock().unwrap().accepted < 8 {
            assert!(Instant::now() < deadline, "no frames");
            thread::sleep(Duration::from_millis(10));
        }
        // A trigger takes its values from the same decoder.
        let throttle = hub.with_state(|state| state.series()[0].meta.clone());
        let test = canexus_core::trigger::SignalTest::Compare(CompareOp::Ge, 0.0);
        let value = Condition::value(ValueCondition::new(throttle, test).unwrap());
        let link = capture.triggers();
        link.send(TriggerCommand::Add {
            config: TriggerBuilder::new(TriggerId(1), value)
                .rearm(RearmPolicy::Every)
                .action(TriggerAction::bookmark("Throttle"))
                .build(),
            enabled: true,
        })
        .unwrap();
        wait_until("a trigger on a measured value", || {
            !link.status().bookmarks.is_empty()
        });
        let named = link.status().bookmarks[0].sequence.unwrap();
        assert_eq!(named % 4, 0, "the message that carried the value");
        // Stall the decoder while frames keep arriving, then stop.
        hub.with_state(|_| thread::sleep(Duration::from_secs(1)));
        capture.stop();
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let accepted = snapshot.lock().unwrap().accepted;
        // Frame i of the virtual fixture is ID 0x123 when i % 4 == 0.
        let expected = accepted.div_ceil(4) as usize;
        let decoded = loop {
            let decoded = hub.with_state(|state| state.series().first().map_or(0, |s| s.len()));
            if decoded >= expected || Instant::now() >= deadline {
                break decoded;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let counters = hub.counters();
        assert_eq!(decoded, expected, "{counters:?}");
        assert_eq!(counters.queue_dropped_frames, 0);
        assert_eq!(counters.retention_lost_frames, 0);
        assert_eq!(counters.discontinuities, 0);
    }

    #[test]
    fn virtual_capture_publishes_rates_only_bus_statistics_and_keeps_totals_after_stop() {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let mut capture = Capture::start(
            snapshot,
            manager,
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let live = loop {
            let stats = capture.bus_statistics();
            if stats.live && stats.channels.iter().any(|c| c.rx_fps > 0.0) {
                break stats;
            }
            assert!(Instant::now() < deadline, "no statistics published");
            thread::sleep(Duration::from_millis(20));
        };
        // Demo traffic has no bit rate or controller: rates only.
        for row in &live.channels {
            assert_eq!(row.bus_load_percent, None);
            assert_eq!(row.controller, None);
        }
        capture.stop();
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let last = capture.bus_statistics();
        assert!(!last.live);
        assert!(last.channels.iter().all(|c| c.rx_fps == 0.0));
        assert!(
            last.channels
                .iter()
                .map(|c| c.rx_total + c.tx_total)
                .sum::<u64>()
                > 0
        );
    }

    fn bus_event(ticks: u64, sequence: u64) -> Observed<canexus_core::can::bus_event::CanBusEvent> {
        use canexus_core::{
            can::bus_event::{CanBusEvent, CanErrorKind},
            event::RawEventId,
            time::{EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
        };
        Observed {
            id: RawEventId {
                source: SOURCE,
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                ticks,
                CLOCK_DOMAIN,
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanBusEvent::ErrorFrame {
                kind: CanErrorKind::Crc,
            },
        }
    }

    #[test]
    fn scripts_get_reported_controller_states_but_no_error_frames() {
        use canexus_core::can::bus_event::{CanBusEvent, CanBusState};
        let scripts = ScriptTxQueue::new(mpsc::sync_channel(1).0);
        let mut event = bus_event(1, 0);
        event.channel = ChannelId::new(2);
        note_channel_state(&scripts, &event);
        let state = |channel| scripts.status.channel(ChannelId::new(channel));
        assert_eq!(state(2), CanBusState::ErrorActive);
        event.value = CanBusEvent::StateChange {
            state: CanBusState::BusOff,
            tec: 0,
            rec: 0,
        };
        note_channel_state(&scripts, &event);
        assert_eq!(state(2), CanBusState::BusOff);
        assert_eq!(state(1), CanBusState::ErrorActive);
    }

    #[test]
    fn bus_event_store_is_bounded_counts_overflow_and_reuses_unchanged_copies() {
        let mut store = BusEventStore::new();
        let empty = store.current();
        assert!(empty.events.is_empty() && empty.dropped == 0);
        let total = BUS_EVENT_RING_CAPACITY as u64 + 10;
        for index in 0..total {
            store.ring.push(bus_event(index, index));
        }
        let first = store.current();
        assert_eq!(first.events.len(), BUS_EVENT_RING_CAPACITY);
        assert_eq!(first.dropped, 10);
        assert_eq!(first.events[0].timestamp.ticks, 10);
        // Unchanged ring: the published copy is shared, not rebuilt.
        assert!(Arc::ptr_eq(&first.events, &store.current().events));
        store.ring.push(bus_event(total, total));
        let next = store.current();
        assert!(!Arc::ptr_eq(&first.events, &next.events));
        assert_eq!(next.dropped, 11);
        // The earlier snapshot is immutable.
        assert_eq!(first.dropped, 10);
    }

    #[test]
    fn stop_path_absorbs_a_full_worker_queue_not_just_one_chunk() {
        let total = canexus_hardware::worker::BUS_EVENT_CAPACITY;
        let mut pending: VecDeque<_> = (0..total as u64).map(|i| bus_event(i, i)).collect();
        let mut store = BusEventStore::new();
        store.absorb(|max, sink| {
            for _ in 0..max {
                match pending.pop_front() {
                    Some(event) => sink(event),
                    None => break,
                }
            }
        });
        assert!(pending.is_empty());
        assert_eq!(store.ring.len(), total);
        assert_eq!(store.ring.dropped(), 0);
        assert_eq!(store.current().receipt_boundaries.len(), total);
    }

    #[test]
    fn a_virtual_capture_has_no_bus_events() {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let mut capture = Capture::start(
            Arc::clone(&snapshot),
            manager,
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while snapshot.lock().unwrap().rows.is_empty() {
            assert!(Instant::now() < deadline, "no frames published");
            thread::sleep(Duration::from_millis(10));
        }
        capture.stop();
        let end = Instant::now() + Duration::from_secs(5);
        while !capture.is_finished() {
            assert!(Instant::now() < end, "capture did not stop");
            thread::sleep(Duration::from_millis(10));
        }
        let published = snapshot.lock().unwrap().bus_events.clone();
        assert!(published.events.is_empty());
        assert_eq!(published.dropped, 0);
    }

    #[test]
    fn running_worker_publishes_classic_and_fd_then_drains() {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let pages = Arc::new(Mutex::new(PageRequests::default()));
        let mut capture = Capture::start(
            Arc::clone(&snapshot),
            manager.clone(),
            Arc::clone(&pages),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let current = snapshot.lock().unwrap().clone();
            assert!(current.error.is_none(), "{:?}", current.error);
            if current
                .rows
                .iter()
                .any(|event| event.value.flags().format == CanFormat::Fd)
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        capture.stop();
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let result = snapshot.lock().unwrap();
        assert!(result.error.is_none());
        assert!(result
            .rows
            .iter()
            .any(|event| event.value.flags().format == CanFormat::Classic));
        assert_eq!(result.accepted, result.rows.len() as u64);
        assert_eq!(result.receiver_loss, 0);
        assert_eq!(result.retained, result.rows.len());
        assert!(result.archive.is_some());
        assert!(manager.capture_budget().live_bytes() > 0);
        assert!(Arc::ptr_eq(&result.rows, &result.comparison_rows));
        let pressure = result
            .pressure
            .expect("worker publishes pressure diagnostics");
        assert!(pressure.queue_capacity_batches > 0);
        assert!(pressure.queue_peak_batches > 0);
        assert!(pressure.queue_peak_batches <= pressure.queue_capacity_batches);
        assert!(pressure.shared_batch_target_bytes > 0);
        assert!(pressure.shared_batch_target_bytes <= pressure.shared_batch_limit_bytes);
        assert!(pressure.shared_batch_peak_bytes > 0);
        assert!(pressure.shared_batch_peak_bytes <= pressure.shared_batch_limit_bytes);
        assert!(result
            .rows
            .windows(2)
            .all(|pair| pair[0].id.sequence + 1 == pair[1].id.sequence));
        let newest = result.newest.unwrap();
        let mut earlier = result.clone();
        assert!(earlier
            .refresh_archive_pages([SequenceAnchor::Before(newest), SequenceAnchor::Latest])
            .unwrap());
        assert_eq!(earlier.rows.last().unwrap().id.sequence, newest - 1);
        assert_eq!(
            earlier.comparison_view().rows.last().unwrap().id.sequence,
            newest
        );
        assert_eq!(earlier.retained, result.retained);
        drop(result);
        drop((earlier, snapshot));
        let release_deadline = Instant::now() + Duration::from_secs(3);
        while manager.usage().live_bytes() != 0 {
            assert!(Instant::now() < release_deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn manual_profiles_validate_units_and_address_space() {
        assert!(manual_profile(15).is_err());
        assert!(manual_profile(usize::MAX).is_err());
        let profile = manual_profile(1024).unwrap();
        assert_eq!(profile.total_bytes(), 1024 * MIB);
        assert_eq!(profile.capture_reserve_bytes(), 64 * MIB);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(manual_profile(65536).unwrap().total_bytes(), 65536 * MIB);
    }

    // ---- Transmit path (DEV-012 Send panel) ----

    use crate::send_engine::{RowJob, RowState, Schedule};
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection},
        time::TimestampOrigin,
    };

    const TEST_ID: u16 = 0x7a5;

    fn test_job(schedule: Schedule) -> RowJob {
        RowJob::Frame {
            channel: ChannelId::new(1),
            frame: CanFrame::new(
                CanId::standard(TEST_ID).unwrap(),
                CanFrameFlags::CLASSIC,
                3,
                &[1, 2, 3],
            )
            .unwrap(),
            schedule,
        }
    }

    struct Harness {
        capture: Capture,
        snapshot: Arc<Mutex<Snapshot>>,
        tx: TxLink,
    }

    impl Harness {
        fn start() -> Self {
            let snapshot = Arc::new(Mutex::new(Snapshot::default()));
            let capture = Capture::start(
                Arc::clone(&snapshot),
                ResourceManager::new(manual_profile(16).unwrap()),
                Arc::new(Mutex::new(PageRequests::default())),
                RecordingTap::new(),
                None,
            )
            .unwrap();
            let tx = capture.tx();
            Self {
                capture,
                snapshot,
                tx,
            }
        }

        fn test_frames(&self) -> Vec<Observed<CanFrame>> {
            self.snapshot
                .lock()
                .unwrap()
                .rows
                .iter()
                .filter(|row| row.value.id().raw() == u32::from(TEST_ID))
                .copied()
                .collect()
        }

        fn wait_for(&self, what: &str, condition: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !condition(self) {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn finish(&mut self) {
            self.capture.stop();
            self.wait_for("capture end", |h| h.capture.is_finished());
        }
    }

    #[test]
    fn interactive_worker_requires_current_measurement_readiness() {
        use canexus_core::transmit::{
            interactive::{
                GeneratorId, InteractiveAction, InteractiveError, InteractiveRequest, MessageId,
                MessageKey, MessagePlan, StartMessage,
            },
            TxJobSpec,
        };

        let mut harness = Harness::start();
        harness.wait_for("interactive readiness", |h| {
            let status = h.tx.status();
            status.armed && status.interactive.is_some()
        });
        let generation = harness.tx.status().interactive.unwrap().generation;
        let key = MessageKey {
            generator: GeneratorId(1),
            message: MessageId(1),
        };
        let request = |serial| {
            TxCommand::Interactive(Box::new(InteractiveRequest {
                generation,
                serial,
                action: InteractiveAction::Start(StartMessage {
                    key,
                    group: None,
                    enabled: true,
                    plan: MessagePlan::Scheduled(TxJobSpec::OneShot {
                        channel: ChannelId::new(1),
                        frame: CanFrame::new(
                            CanId::standard(TEST_ID).unwrap(),
                            CanFrameFlags::CLASSIC,
                            3,
                            &[1, 2, 3],
                        )
                        .unwrap(),
                    }),
                    source_address: None,
                }),
            }))
        };

        harness.tx.send(request(1)).unwrap();
        harness.wait_for("interactive TX", |h| !h.test_frames().is_empty());
        harness.tx.request_disarm();
        harness.wait_for("disarmed", |h| !h.tx.status().armed);
        harness.tx.send(request(2)).unwrap();
        harness.wait_for("interactive refusal", |h| {
            matches!(
                h.tx.status().interactive.unwrap().last_result,
                Some((2, Err(InteractiveError::HostDenied(_))))
            )
        });
        harness.finish();
    }

    /// Sending belongs to the capture worker. Nothing is drawn or polled here
    /// between the commands, as with a hidden, minimized or stalled window.
    #[test]
    fn generator_frames_are_sent_and_stopped_without_the_gui() {
        use canexus_project::interactive_generator::{GeneratorConfig, MessageConfig, SendMode};
        use canexus_studio::interactive_generator_host::MeasurementIdentities;

        let mut config = GeneratorConfig::default();
        config.messages.push(MessageConfig {
            id: "row".into(),
            name: "Frame".into(),
            group: None,
            enabled: true,
            channel: "body".into(),
            can_id: u32::from(TEST_ID),
            extended: false,
            fd: false,
            brs: false,
            payload: vec![1, 2, 3],
            mode: SendMode::Cyclic,
            period_ms: 5,
            delay_ms: 0,
            repetitions: 0,
            dbc: None,
            waveform: None,
            requested_pgn: None,
        });
        let channels = std::collections::BTreeMap::from([("body".to_owned(), ChannelId::new(1))]);
        let mut harness = Harness::start();
        harness.wait_for("readiness", |h| {
            let (ready, snapshot) = h.tx.interactive_status();
            ready && snapshot.is_some()
        });
        let tx = harness.tx.clone();
        let send = |request| {
            tx.send(TxCommand::Interactive(Box::new(request)))
                .map_err(|error| format!("{error:?}"))
        };
        let snapshot = tx.interactive_status().1.unwrap();
        let mut ids = MeasurementIdentities::new(snapshot.generation);
        ids.register("widget", &config).unwrap();
        thread::sleep(Duration::from_millis(30));
        assert!(harness.test_frames().is_empty(), "readiness sends nothing");

        let rows = ["row".to_owned()];
        ids.start(
            &snapshot,
            "widget",
            &config,
            &rows,
            &channels,
            |_| None,
            send,
        )
        .unwrap();
        // Longer than the two seconds after which a late look at the result
        // used to stop every transmission of the measurement.
        thread::sleep(Duration::from_millis(2_200));
        let before = tx.status().totals;
        harness.wait_for("cyclic frames", |h| h.test_frames().len() > 5);
        let snapshot = tx.interactive_status().1.unwrap();
        ids.reconcile(&snapshot);
        assert_eq!(ids.notice("widget", "row"), None);
        harness.wait_for("more frames", |h| h.tx.status().totals != before);
        let snapshot = tx.interactive_status().1.unwrap();
        assert_eq!(ids.active_jobs(&snapshot, "widget"), 1);
        assert_eq!(ids.active_jobs(&snapshot, "other"), 0);
        assert_eq!(tx.transmit_jobs(), 0, "not a row of the Transmit widget");

        config.messages[0].payload = vec![9, 9, 9];
        ids.update_running(&snapshot, "widget", &config, |_| None, send)
            .unwrap();
        harness.wait_for("changed payload", |h| {
            h.test_frames()
                .iter()
                .any(|frame| frame.value.data() == [9, 9, 9])
        });
        ids.stop_removed(&snapshot, |_| false, send).unwrap();
        harness.wait_for("stop", |h| {
            h.tx.interactive_status()
                .1
                .unwrap()
                .messages
                .values()
                .all(|status| {
                    status.state == canexus_core::transmit::interactive::MessageState::Stopped
                })
        });
        let snapshot = tx.interactive_status().1.unwrap();
        assert_eq!(ids.active_jobs(&snapshot, "widget"), 0);
        assert!(tx.status().armed, "only the widget's frames are stopped");
        harness.finish();
    }

    #[test]
    fn revoked_measurement_readiness_refuses_a_queued_start() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness.tx.request_disarm();
        harness.wait_for("revoked", |h| !h.tx.status().armed);
        harness
            .tx
            .send(TxCommand::Start {
                row: 1,
                job: test_job(Schedule::OneShot),
            })
            .unwrap();
        harness.wait_for("refusal", |h| {
            h.tx.status().rows.get(&1).map(|r| r.state) == Some(RowState::Rejected)
        });
        // Several fixture periods pass without any transmit observation.
        thread::sleep(Duration::from_millis(300));
        assert!(harness.test_frames().is_empty());
        assert!(!harness.tx.status().armed);
        harness.finish();
        assert!(harness
            .snapshot
            .lock()
            .unwrap()
            .rows
            .iter()
            .all(|row| row.value.id().raw() != u32::from(TEST_ID)));
    }

    #[test]
    fn generator_produces_confirmed_virtual_tx_samples_after_start() {
        use canexus_core::{
            dbc::{import::parse_dbc_source, DbcSourceId},
            transmit::generator::{
                CompiledGenerator, GeneratorRun, GeneratorTarget, SignalWaveform, Waveform,
            },
        };
        use std::num::NonZeroU32;

        let dbc = "BO_ 1957 Wave: 1 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" ECU\n";
        let source = parse_dbc_source(DbcSourceId::new(1), true, dbc).unwrap();
        let id = CanId::standard(TEST_ID).unwrap();
        let program = CompiledGenerator::compile(
            GeneratorTarget {
                channel: ChannelId::new(1),
                id,
                flags: CanFrameFlags::CLASSIC,
                message: source.message(id).unwrap(),
            },
            Duration::from_millis(150),
            3,
            &[SignalWaveform {
                name: "A".to_owned(),
                waveform: Waveform::Ramp {
                    start: 1.0,
                    end: 3.0,
                },
                phase_slots: 0,
            }],
        )
        .unwrap();
        let start = || TxCommand::Start {
            row: 1,
            job: RowJob::Generator {
                program: program.clone(),
                run: GeneratorRun {
                    initial_delay: Duration::from_millis(100),
                    cycles: NonZeroU32::new(1),
                },
            },
        };
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        assert!(harness.test_frames().is_empty());
        harness.tx.send(start()).unwrap();
        harness.wait_for("generated frames", |h| h.test_frames().len() >= 3);
        harness.wait_for("generator completion", |h| {
            h.tx.status().rows.get(&1).map(|r| (r.state, r.confirmed))
                == Some((RowState::Completed, 3))
        });
        thread::sleep(Duration::from_millis(300));
        let frames = harness.test_frames();
        assert_eq!(frames.len(), 3);
        for (frame, expected) in frames.iter().zip([1, 2, 3]) {
            assert_eq!(frame.direction, EventDirection::Tx);
            assert_eq!(frame.channel, ChannelId::new(1));
            assert_eq!(frame.value.data(), &[expected]);
            assert_eq!(frame.timestamp.origin, TimestampOrigin::Synthetic);
        }
        harness.finish();
    }

    #[test]
    fn measurement_start_enables_one_shot_without_arming() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        thread::sleep(Duration::from_millis(100));
        assert!(harness.test_frames().is_empty());
        harness
            .tx
            .send(TxCommand::Start {
                row: 1,
                job: test_job(Schedule::OneShot),
            })
            .unwrap();
        harness.wait_for("tx frame", |h| !h.test_frames().is_empty());
        harness.wait_for("completion", |h| {
            h.tx.status().rows.get(&1).map(|r| r.state) == Some(RowState::Completed)
        });
        // Let more fixture traffic pass; there must still be a single frame.
        thread::sleep(Duration::from_millis(300));
        let frames = harness.test_frames();
        assert_eq!(frames.len(), 1);
        let frame = frames[0];
        assert_eq!(frame.direction, EventDirection::Tx);
        assert_eq!(frame.channel, ChannelId::new(1));
        assert_eq!(frame.value.data(), &[1, 2, 3]);
        assert_eq!(frame.timestamp.origin, TimestampOrigin::Synthetic);
        let status = harness.tx.status();
        assert!(status.armed);
        assert_eq!(status.rows[&1].confirmed, 1);
        assert_eq!(status.rows[&1].requested, 1);
        harness.finish();
    }

    #[test]
    fn tx_observations_interleave_in_order_with_consecutive_sequences() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness
            .tx
            .send(TxCommand::Start {
                row: 1,
                job: test_job(Schedule::Cyclic {
                    initial_delay: Duration::ZERO,
                    period: Duration::from_millis(20),
                    repetitions: Some(6),
                }),
            })
            .unwrap();
        harness.wait_for("six frames", |h| h.test_frames().len() == 6);
        harness.finish();
        let result = harness.snapshot.lock().unwrap();
        assert!(result
            .rows
            .windows(2)
            .all(|pair| pair[0].id.sequence + 1 == pair[1].id.sequence
                && pair[0].timestamp.ticks <= pair[1].timestamp.ticks));
        assert_eq!(result.rejected, 0);
    }

    #[test]
    fn a_live_multi_frame_message_is_linked_to_its_frames() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        let sent = crate::j1939_transport::tests::broadcast(1, 0);
        let find = |h: &Harness, frame: CanFrame| {
            let snapshot = h.snapshot.lock().unwrap();
            let found = snapshot.rows.iter().find(|row| row.value == frame).copied();
            found
        };
        for (row, event) in (1..).zip(sent) {
            let job = RowJob::Frame {
                channel: ChannelId::new(1),
                frame: event.value,
                schedule: Schedule::OneShot,
            };
            harness.tx.send(TxCommand::Start { row, job }).unwrap();
            harness.wait_for("frame", |h| find(h, event.value).is_some());
        }
        let last = find(&harness, sent[2].value).unwrap();
        let slots = [crate::j1939_transport::tests::config_dbc(1)];
        let name = |h: &Harness| {
            let transfers = h.snapshot.lock().unwrap().transfers.clone();
            crate::trace_format::dbc_message_name(&slots, Some(&transfers), &last)
                .map(ToOwned::to_owned)
        };
        assert_eq!(name(&harness).as_deref(), Some("EngineConfig"));
        harness.finish();
        assert_eq!(name(&harness).as_deref(), Some("EngineConfig"));
    }

    #[test]
    fn capture_stop_disposes_running_jobs_and_closes_the_link() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness
            .tx
            .send(TxCommand::Start {
                row: 1,
                job: test_job(Schedule::Cyclic {
                    initial_delay: Duration::ZERO,
                    period: Duration::from_millis(15),
                    repetitions: None,
                }),
            })
            .unwrap();
        harness.wait_for("cyclic traffic", |h| h.test_frames().len() >= 2);
        assert_eq!(harness.tx.status().active.len(), 1);
        harness.finish();
        let status = harness.tx.status();
        assert!(status.disposed && !status.armed);
        assert!(status.active.is_empty());
        assert_eq!(status.rows[&1].state, RowState::Stopped);
        assert_eq!(status.totals.pending, 0);
        let sent = harness.test_frames().len();
        assert!(sent >= 2);
        // No job survives the session and no command is accepted any more.
        assert!(harness.tx.send(TxCommand::Arm(true)).is_err());
        thread::sleep(Duration::from_millis(100));
        assert_eq!(harness.test_frames().len(), sent);
    }

    #[test]
    fn script_frames_need_their_own_live_approval() {
        use canexus_core::app_service::{Origin, Scope};
        use canexus_core::script_ipc::{
            CyclicState, ScriptTransmit, ScriptTxRefusal, ScriptTxRequest,
        };

        let mut harness = Harness::start();
        harness.wait_for("live service", |h| h.capture.live_service().is_some());
        let live = harness.capture.live_service().unwrap();
        let port = live.scripts.clone().expect("scripts are bound");
        let (channel, endpoint) = port.channels[0];
        let endpoint = endpoint.expect("the virtual channels transmit");
        let state = live.service.upgrade().unwrap();
        let service = state.app();
        let connect = |granted| {
            let mut service = service.lock().unwrap();
            let lease = Instant::now() + Duration::from_secs(60);
            let client = service
                .connect(live.project, Origin::Script, lease)
                .unwrap();
            if granted {
                let scope = Scope::Session(live.session);
                let permission = Permission::Transmit(endpoint);
                service.grant(client, scope, permission).unwrap();
            }
            client
        };
        let request = |client, byte| ScriptTxRequest {
            client,
            session: live.session,
            endpoint,
            channel: ChannelId::new(channel),
            action: ScriptTxAction::Frame(
                CanFrame::new(
                    CanId::standard(TEST_ID).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[byte],
                )
                .unwrap(),
            ),
        };
        let (stranger, script) = (connect(false), connect(true));
        port.transmit.submit(request(stranger, 1)).unwrap();
        port.transmit.submit(request(script, 2)).unwrap();
        harness.wait_for("approved frame", |h| !h.test_frames().is_empty());
        assert!(harness.test_frames().iter().all(|f| f.value.data() == [2]));
        // Stop all withdraws the approval; readiness of the panel stays.
        harness.tx.request_stop_all();
        harness.wait_for("withdrawn approval", |h| {
            let permission = Permission::Transmit(endpoint);
            h.tx.status().armed
                && service
                    .lock()
                    .unwrap()
                    .verify_approval(script, live.session, permission)
                    .is_err()
        });
        port.transmit.submit(request(script, 3)).unwrap();
        harness.wait_for("drained queue", |_| port.transmit.is_empty());
        thread::sleep(Duration::from_millis(100));
        assert!(harness.test_frames().iter().all(|f| f.value.data() == [2]));
        // A cyclic message needs the approval for as long as it runs.
        let script = connect(true);
        let (control, lease) = canexus_core::script_ipc::cyclic_link();
        let ScriptTxAction::Frame(frame) = request(script, 5).action else {
            unreachable!()
        };
        let mut cyclic = request(script, 5);
        cyclic.action = ScriptTxAction::Cyclic(canexus_core::script_ipc::ScriptCyclic {
            frame,
            initial_delay: Duration::ZERO,
            period: Duration::from_millis(20),
            repetitions: None,
            lease,
        });
        port.transmit.submit(cyclic).unwrap();
        let count = |h: &Harness| {
            let frames = h.test_frames();
            frames.iter().filter(|f| f.value.data() == [5]).count()
        };
        harness.wait_for("cyclic frames", |h| count(h) >= 3);
        service.lock().unwrap().disconnect(script);
        harness.wait_for("end with the script", |_| {
            control.state() == CyclicState::Stopped
        });
        // Frames appear in their order, so a marker shows that none is missing,
        // however long the capture thread was held up.
        let marker = |row: u8| {
            let frame = CanFrame::new(
                CanId::standard(TEST_ID).unwrap(),
                CanFrameFlags::CLASSIC,
                2,
                &[0xff, row],
            )
            .unwrap();
            let job = RowJob::Frame {
                channel: ChannelId::new(channel),
                frame,
                schedule: Schedule::OneShot,
            };
            let row = row.into();
            harness.tx.send(TxCommand::Start { row, job }).unwrap();
            harness.wait_for("marker", |h| {
                h.test_frames().iter().any(|shown| shown.value == frame)
            });
        };
        marker(1);
        let sent = count(&harness);
        thread::sleep(Duration::from_millis(100));
        marker(2);
        assert_eq!(count(&harness), sent);
        harness.finish();
        assert_eq!(
            port.transmit.submit(request(script, 4)),
            Err(ScriptTxRefusal::Closed)
        );
    }

    #[test]
    fn stop_all_cancels_jobs_but_preserves_measurement_readiness() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness
            .tx
            .send(TxCommand::Start {
                row: 1,
                job: test_job(Schedule::Cyclic {
                    initial_delay: Duration::ZERO,
                    period: Duration::from_millis(15),
                    repetitions: None,
                }),
            })
            .unwrap();
        harness.wait_for("cyclic traffic", |h| h.test_frames().len() >= 2);
        harness.tx.request_stop_all();
        harness.wait_for("stopped and ready", |h| {
            let status = h.tx.status();
            status.armed && status.active.is_empty()
        });
        // The virtual adapter confirms synchronously, but Trace publishes
        // independently. Fence on the actual confirmed count, not a quiet
        // interval that could expire before a delayed publication.
        let stopped = harness.tx.status().rows[&1].clone();
        assert_eq!(stopped.state, RowState::Stopped);
        assert!(stopped.confirmed >= 2);
        let settled = usize::try_from(stopped.confirmed).unwrap();
        harness.wait_for("confirmed frames published", |h| {
            h.test_frames().len() == settled
        });
        thread::sleep(Duration::from_millis(200));
        let status = harness.tx.status();
        assert_eq!(status.rows[&1].requested, stopped.requested);
        assert_eq!(status.rows[&1].confirmed, stopped.confirmed);
        assert_eq!(harness.test_frames().len(), settled);
        harness
            .tx
            .send(TxCommand::Start {
                row: 2,
                job: test_job(Schedule::OneShot),
            })
            .unwrap();
        harness.wait_for("new explicit send", |h| {
            h.tx.status().rows.get(&2).map(|row| row.confirmed) == Some(1)
                && h.test_frames().len() == settled + 1
        });
        assert!(harness.tx.status().armed);
        harness.finish();
        let status = harness.tx.status();
        assert_eq!(status.rows[&1].requested, stopped.requested);
        assert_eq!(status.rows[&1].confirmed, stopped.confirmed);
        assert_eq!(status.rows[&2].confirmed, 1);
        assert_eq!(harness.test_frames().len(), settled + 1);
    }

    #[test]
    fn dropping_the_capture_stops_jobs_like_closing_the_app() {
        let harness = Harness::start();
        let Harness {
            capture,
            snapshot: _snapshot,
            tx,
        } = harness;
        tx.send(TxCommand::Start {
            row: 1,
            job: test_job(Schedule::Cyclic {
                initial_delay: Duration::ZERO,
                period: Duration::from_millis(15),
                repetitions: None,
            }),
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while tx.status().active.is_empty() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        drop(capture);
        while !tx.status().disposed {
            assert!(Instant::now() < deadline, "jobs outlived the capture");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(tx.status().active.is_empty());
    }

    #[test]
    fn stop_all_command_ends_cyclic_traffic() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness
            .tx
            .send(TxCommand::Start {
                row: 1,
                job: test_job(Schedule::Cyclic {
                    initial_delay: Duration::ZERO,
                    period: Duration::from_millis(15),
                    repetitions: None,
                }),
            })
            .unwrap();
        harness.wait_for("traffic", |h| h.test_frames().len() >= 2);
        harness.tx.send(TxCommand::StopAll).unwrap();
        harness.wait_for("stop", |h| h.tx.status().active.is_empty());
        // Fence on the confirmed count: Trace publishes after the status.
        let stopped = harness.tx.status().rows[&1].clone();
        let settled = usize::try_from(stopped.confirmed).unwrap();
        assert!(settled >= 2);
        harness.wait_for("confirmed frames published", |h| {
            h.test_frames().len() >= settled
        });
        thread::sleep(Duration::from_millis(250));
        assert_eq!(harness.tx.status().rows[&1].confirmed, stopped.confirmed);
        assert_eq!(harness.test_frames().len(), settled);
        harness.finish();
    }

    // ---- Sequences hosted on the worker (DEV-012 sequence panel) ----

    use crate::{send_engine::TxStatus, sequence_host::SeqState};
    use canexus_core::transmit::sequence::{
        SequenceDefinition, SequenceLimits, SequenceStep, SequenceTimeout,
    };

    fn seq_send(id: u16) -> SequenceStep {
        SequenceStep::Send {
            channel: ChannelId::new(0),
            frame: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                1,
                &[7],
            )
            .unwrap(),
        }
    }

    fn seq_start(steps: Vec<SequenceStep>) -> TxCommand {
        TxCommand::SeqStart {
            id: 1,
            def: Box::new(SequenceDefinition::new(steps, &SequenceLimits::default()).unwrap()),
        }
    }

    fn frames_with_id(harness: &Harness, id: u16) -> Vec<Observed<CanFrame>> {
        harness
            .snapshot
            .lock()
            .unwrap()
            .rows
            .iter()
            .filter(|row| row.value.id().raw() == u32::from(id))
            .copied()
            .collect()
    }

    fn seq_state(status: &TxStatus) -> Option<SeqState> {
        status.sequences.get(&1).map(|status| status.state)
    }

    #[test]
    fn sequence_request_response_over_the_virtual_channel() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        // Request, wait for the fixture's 0x123 reply, then send the follow-up.
        let reply = Condition::frame(
            FrameCondition::any().with_id(IdMatch::exact(CanId::standard(0x123).unwrap())),
        );
        harness
            .tx
            .send(seq_start(vec![
                seq_send(0x7a5),
                SequenceStep::WaitFor {
                    condition: reply,
                    timeout: Duration::from_secs(3),
                    on_timeout: SequenceTimeout::Fail,
                },
                seq_send(0x7a6),
            ]))
            .unwrap();
        harness.wait_for("the follow-up frame", |h| {
            !frames_with_id(h, 0x7a6).is_empty()
        });
        harness.wait_for("completion", |h| {
            seq_state(&h.tx.status()) == Some(SeqState::Completed)
        });
        let request = frames_with_id(&harness, 0x7a5);
        let follow_up = frames_with_id(&harness, 0x7a6);
        assert_eq!((request.len(), follow_up.len()), (1, 1));
        assert!(request[0].id.sequence < follow_up[0].id.sequence);
        // A reply frame arrived between the request and the follow-up.
        let rows = harness.snapshot.lock().unwrap().rows.clone();
        assert!(rows.iter().any(|row| {
            row.value.id().raw() == 0x123
                && row.direction == EventDirection::Rx
                && row.id.sequence > request[0].id.sequence
                && row.id.sequence < follow_up[0].id.sequence
        }));
        let status = harness.tx.status();
        assert_eq!(status.sequences[&1].sent, 2);
        harness.finish();
    }

    #[test]
    fn revoked_readiness_refuses_sequence_start() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness.tx.request_disarm();
        harness.wait_for("revoked", |h| !h.tx.status().armed);
        harness.tx.send(seq_start(vec![seq_send(0x7a5)])).unwrap();
        harness.wait_for("refusal", |h| {
            seq_state(&h.tx.status()) == Some(SeqState::Refused)
        });
        thread::sleep(Duration::from_millis(300));
        assert!(frames_with_id(&harness, 0x7a5).is_empty());
        let status = harness.tx.status();
        assert_eq!(
            status.sequences[&1].message.as_deref(),
            Some("Transmission is not armed")
        );
        harness.finish();
    }

    #[test]
    fn disarm_cancels_a_looping_sequence_without_the_command_queue() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness
            .tx
            .send(seq_start(vec![
                seq_send(0x7a5),
                SequenceStep::Wait(Duration::from_millis(20)),
                SequenceStep::Goto {
                    target: 0,
                    max_iterations: 10_000,
                },
            ]))
            .unwrap();
        harness.wait_for("repeated frames", |h| frames_with_id(h, 0x7a5).len() >= 2);
        harness.tx.request_disarm();
        harness.wait_for("cancel", |h| {
            seq_state(&h.tx.status()) == Some(SeqState::Cancelled)
        });
        // The status is published at once, but a frame executed just before
        // the cancel reaches the Trace snapshot only after ingest and the
        // publication delay. Wait for exactly the frames the engine executed
        // instead of a fixed settle time, which is too short on slow runners.
        let executed = |status: &TxStatus| {
            let totals = &status.totals;
            assert_eq!(
                totals.pending, 0,
                "nothing awaits execution after the cancel"
            );
            totals.requested - totals.failed - totals.cancelled
        };
        let at_cancel = harness.tx.status();
        let expected = executed(&at_cancel) as usize;
        harness.wait_for("executed frames in the Trace", |h| {
            frames_with_id(h, 0x7a5).len() >= expected
        });
        thread::sleep(Duration::from_millis(250));
        // Nothing was requested or sent after the cancel.
        let later = harness.tx.status();
        assert_eq!(later.totals, at_cancel.totals);
        assert_eq!(later.sequences[&1].sent, at_cancel.sequences[&1].sent);
        assert_eq!(frames_with_id(&harness, 0x7a5).len(), expected);
        harness.finish();
    }

    #[test]
    fn stop_all_cancels_a_waiting_sequence() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness
            .tx
            .send(seq_start(vec![
                SequenceStep::Wait(Duration::from_secs(30)),
                seq_send(0x7a5),
            ]))
            .unwrap();
        harness.wait_for("waiting", |h| {
            seq_state(&h.tx.status()) == Some(SeqState::Waiting)
        });
        harness.tx.request_stop_all();
        harness.wait_for("cancel", |h| {
            seq_state(&h.tx.status()) == Some(SeqState::Cancelled)
        });
        assert!(frames_with_id(&harness, 0x7a5).is_empty());
        harness.finish();
    }

    #[test]
    fn safety_flags_stop_and_disarm_without_using_the_command_queue() {
        let mut harness = Harness::start();
        harness.wait_for("ready", |h| h.tx.status().armed);
        harness
            .tx
            .send(TxCommand::Start {
                row: 1,
                job: test_job(Schedule::Cyclic {
                    initial_delay: Duration::ZERO,
                    period: Duration::from_millis(15),
                    repetitions: None,
                }),
            })
            .unwrap();
        harness.wait_for("traffic", |h| h.test_frames().len() >= 2);
        harness.tx.request_disarm();
        harness.wait_for("disarm", |h| {
            let status = h.tx.status();
            !status.armed && status.active.is_empty()
        });
        harness.tx.request_stop_all();
        harness.finish();
    }

    // ---- Trigger path (DEV-041 Trigger panel) ----

    use crate::{trigger_model::TriggerDraft, trigger_panel::TriggerPanel};
    use canexus_core::trigger::{
        CaptureConfig, CompareOp, Condition, FrameCondition, IdMatch, RearmPolicy, TriggerAction,
        TriggerBuilder, TriggerId, ValueCondition,
    };

    /// A frame trigger on the demo traffic identifier 0x123 (every 300 ms).
    fn on_demo_id(id: u32, rearm: RearmPolicy) -> TriggerBuilder {
        TriggerBuilder::new(
            TriggerId(id),
            Condition::frame(
                FrameCondition::any().with_id(IdMatch::exact(CanId::standard(0x123).unwrap())),
            ),
        )
        .rearm(rearm)
    }

    fn on_error(id: u32, rearm: RearmPolicy) -> TriggerBuilder {
        use canexus_core::trigger::{BusCondition, BusEventMatch};
        let error = Condition::bus(BusCondition::new(BusEventMatch::ErrorFrame));
        TriggerBuilder::new(TriggerId(id), error)
            .rearm(rearm)
            .action(canexus_core::trigger::TriggerAction::bookmark("Error"))
    }

    #[test]
    fn bus_events_wait_for_earlier_frames_and_are_counted_when_shed() {
        let (_commands, receiver) = mpsc::sync_channel(1);
        let status = Mutex::default();
        let port = TriggerPort {
            commands: &receiver,
            status: &status,
            logging: &LoggingQueue::default(),
            scripts: &ScriptQueue::default(),
        };
        let mut runtime = TriggerRuntime {
            host: TriggerHost::new(),
            port: &port,
            last_status: None,
            backlog: VecDeque::new(),
            bus_events: Vec::new(),
            values: MeasuredValues::default(),
        };
        runtime.host.apply(TriggerCommand::Add {
            config: on_error(1, RearmPolicy::Every).build(),
            enabled: true,
        });
        let fires = |runtime: &TriggerRuntime| runtime.host.status().rows[0].stats.fires;
        runtime.hold_bus(bus_event(1, 0));
        runtime.pump(Duration::ZERO);
        assert_eq!(fires(&runtime), 0, "frames before it may still arrive");
        runtime.queue_bus();
        runtime.pump(Duration::ZERO);
        assert_eq!(fires(&runtime), 1);

        // Neither the held events nor the backlog grow without a bound.
        for tick in 0..=BUS_EVENT_RING_CAPACITY as u64 {
            runtime.hold_bus(bus_event(2 + tick, tick));
        }
        assert_eq!(runtime.host.status().bus_events_shed, 1);
        for tick in 0..=TRIGGER_BACKLOG_LIMIT as u64 {
            runtime.queue_bus();
            runtime.hold_bus(bus_event(10_000 + tick, tick));
        }
        assert_eq!(runtime.backlog.len(), TRIGGER_BACKLOG_LIMIT);
        let shed = 1 + BUS_EVENT_RING_CAPACITY as u64;
        assert_eq!(runtime.host.status().bus_events_shed, shed);
        // The rest is evaluated when the capture ends.
        drop(runtime);
        let last = status.lock().unwrap().rows[0].stats.fires;
        assert_eq!(last, 1 + TRIGGER_BACKLOG_LIMIT as u64 + 1);
    }

    fn start_capture() -> (Capture, Arc<Mutex<Snapshot>>) {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let capture = Capture::start(
            Arc::clone(&snapshot),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        (capture, snapshot)
    }

    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn stop_and_wait(capture: &mut Capture) {
        capture.stop();
        wait_until("capture end", || capture.is_finished());
    }

    #[test]
    fn frame_trigger_fires_on_the_virtual_stream_with_bookmark_notify_and_snapshots() {
        let (mut capture, snapshot) = start_capture();
        let link = capture.triggers();
        let config = on_demo_id(1, RearmPolicy::Every)
            .action(TriggerAction::bookmark("seen"))
            .action(TriggerAction::notify("note"))
            .capture(CaptureConfig::new(2, 1))
            .build();
        link.send(TriggerCommand::Add {
            config,
            enabled: true,
        })
        .unwrap();
        // Never completes on its own (1000 post frames): stop must flush it.
        let long = on_demo_id(2, RearmPolicy::Once)
            .capture(CaptureConfig::new(1, 1000))
            .build();
        link.send(TriggerCommand::Add {
            config: long,
            enabled: true,
        })
        .unwrap();
        wait_until("two firings and a snapshot", || {
            let status = link.status();
            status.rows.first().is_some_and(|row| row.stats.fires >= 2)
                && status.snapshots.iter().any(|s| s.trigger == TriggerId(1))
        });
        let status = link.status();
        assert!(status.bookmarks.len() >= 2 && status.notifications.len() >= 2);
        let rows = snapshot.lock().unwrap().rows.clone();
        let bookmark = &status.bookmarks[0];
        let sequence = bookmark.sequence.expect("frame-driven firing");
        let traced = rows.iter().find(|row| row.id.sequence == sequence);
        // The bookmark names a 0x123 frame that is (or was) in the Trace.
        assert!(traced.is_none_or(|row| row.value.id().raw() == 0x123));
        // The very first 0x123 frame starts the stream: no pre history yet.
        let first = status
            .snapshots
            .iter()
            .find(|s| s.trigger == TriggerId(1))
            .unwrap();
        assert!(first.flags.pre_history_short);
        assert_eq!(first.trigger_frame.map(|f| f.value.id().raw()), Some(0x123));
        assert_eq!(first.post.len(), 1);
        stop_and_wait(&mut capture);
        let last = link.status();
        let flushed = last
            .snapshots
            .iter()
            .find(|s| s.trigger == TriggerId(2))
            .expect("pending snapshot is flushed at capture stop");
        assert!(flushed.flags.post_incomplete);
        assert!(flushed.post.len() < 1000);
    }

    #[test]
    fn once_and_holdoff_behaviour_is_visible_in_the_worker_status() {
        let (mut capture, _snapshot) = start_capture();
        let link = capture.triggers();
        for config in [
            on_demo_id(1, RearmPolicy::Once).build(),
            on_demo_id(2, RearmPolicy::Holdoff(Duration::from_secs(1))).build(),
        ] {
            link.send(TriggerCommand::Add {
                config,
                enabled: true,
            })
            .unwrap();
        }
        wait_until("suppression", || {
            let status = link.status();
            status.rows.len() == 2
                && status.rows[0].stats.suppressed_once >= 1
                && status.rows[1].stats.suppressed_holdoff >= 1
        });
        let status = link.status();
        assert_eq!(status.rows[0].stats.fires, 1);
        assert!(status.rows[0].disarmed);
        assert!(status.rows[1].stats.fires >= 1);
        link.send(TriggerCommand::Rearm(TriggerId(1))).unwrap();
        wait_until("re-armed once trigger fires again", || {
            let status = link.status();
            !status.rows[0].disarmed || status.rows[0].stats.fires >= 2
        });
        stop_and_wait(&mut capture);
    }

    #[test]
    fn disabled_triggers_do_not_fire_on_the_worker() {
        let (mut capture, _snapshot) = start_capture();
        let link = capture.triggers();
        for (id, enabled) in [(1, false), (2, true)] {
            link.send(TriggerCommand::Add {
                config: on_demo_id(id, RearmPolicy::Every).build(),
                enabled,
            })
            .unwrap();
        }
        wait_until("the enabled trigger fires twice", || {
            link.status()
                .rows
                .get(1)
                .is_some_and(|r| r.stats.fires >= 2)
        });
        let status = link.status();
        assert!(!status.rows[0].enabled);
        assert_eq!(status.rows[0].stats.fires, 0);
        stop_and_wait(&mut capture);
    }

    #[test]
    fn capture_restart_resets_counts_but_keeps_definitions() {
        let mut panel = TriggerPanel::new();
        let mut draft = TriggerDraft::new("T");
        draft.leaves = vec![crate::trigger_model::LeafDraft::Frame(
            crate::trigger_model::FrameDraft {
                id_text: "123".to_owned(),
                ..Default::default()
            },
        )];
        panel.add_definition(draft).unwrap();

        let (mut first, _snapshot) = start_capture();
        let link = first.triggers();
        let mut old_fires = 0;
        wait_until("three firings", || {
            panel.sync(Some(&link), Some(&link));
            old_fires = panel.status().rows.first().map_or(0, |row| row.stats.fires);
            old_fires >= 3
        });
        stop_and_wait(&mut first);
        panel.sync(None, Some(&link));
        assert_eq!(
            panel.status().rows[0].stats.fires,
            old_fires.max(panel.status().rows[0].stats.fires),
            "the last status stays visible after capture stops"
        );

        let (mut second, _snapshot) = start_capture();
        let link = second.triggers();
        assert_ne!(link.session(), first.triggers().session());
        panel.sync(Some(&link), Some(&link));
        assert!(panel.status().rows.is_empty(), "counters start from zero");
        assert!(panel.status().bookmarks.is_empty());
        assert_eq!(panel.definition_count(), 1, "definitions are kept");
        let mut new_fires = 0;
        wait_until("the restarted engine fires", || {
            panel.sync(Some(&link), Some(&link));
            new_fires = panel.status().rows.first().map_or(0, |row| row.stats.fires);
            new_fires >= 1
        });
        assert!(new_fires < old_fires, "{new_fires} < {old_fires}");
        stop_and_wait(&mut second);
    }

    #[test]
    fn the_final_status_reaches_the_panel_after_the_capture_ended() {
        let mut panel = TriggerPanel::new();
        let mut draft = TriggerDraft::new("T");
        draft.leaves = vec![crate::trigger_model::LeafDraft::Frame(
            crate::trigger_model::FrameDraft {
                id_text: "123".to_owned(),
                ..Default::default()
            },
        )];
        // The snapshot never fills (1000 post frames): only the stop flush
        // can complete it, as incomplete.
        draft.pre_frames = 0;
        draft.post_frames = 1000;
        panel.add_definition(draft).unwrap();
        let (mut capture, _snapshot) = start_capture();
        let live = capture.triggers();
        wait_until("a firing", || {
            panel.sync(Some(&live), Some(&live));
            panel
                .status()
                .rows
                .first()
                .is_some_and(|r| r.stats.fires >= 1)
        });
        assert!(
            panel.status().snapshots.is_empty(),
            "nothing completed while running"
        );
        stop_and_wait(&mut capture);
        // The App drops the capture and keeps only the last link.
        drop(capture);
        panel.sync(None, Some(&live));
        let status = panel.status();
        let flushed = status.snapshots.back().expect("flushed snapshot is shown");
        assert!(flushed.flags.post_incomplete);
        assert!(status.rows[0].stats.snapshots_completed >= 1);
    }

    // ---- Trigger actions: StartTx/StopTx/StartLogging/StopLogging ----

    use crate::{
        recording_ui::RecordingUi,
        send_engine::RowDefinition,
        trigger_host::{LoggingKind, LoggingOutcome},
    };
    use canexus_core::trigger::TxJobRef;

    fn publish_test_row(tx: &TxLink, schedule: Schedule) {
        let mut rows = BTreeMap::new();
        rows.insert(
            1,
            RowDefinition {
                name: "Row A".to_owned(),
                job: Ok(test_job(schedule)),
            },
        );
        assert!(tx.publish_jobs(rows));
    }

    fn cyclic() -> Schedule {
        Schedule::Cyclic {
            initial_delay: Duration::ZERO,
            period: Duration::from_millis(15),
            repetitions: None,
        }
    }

    fn add_trigger(link: &TriggerLink, config: canexus_core::trigger::TriggerConfig) {
        link.send(TriggerCommand::Add {
            config,
            enabled: true,
        })
        .unwrap();
    }

    /// Waits until Trace shows every frame the stopped row 1 confirmed, then
    /// checks over a quiet interval that nothing more is confirmed. The TX
    /// status is published before Trace, so a fixed settle time can expire
    /// before a delayed publication on a slow runner. Returns the count.
    fn settle_on_confirmed(tx: &TxLink, snapshot: &Mutex<Snapshot>) -> usize {
        let confirmed = tx.status().rows[&1].confirmed;
        let settled = usize::try_from(confirmed).unwrap();
        wait_until("confirmed frames published", || {
            tx_frames(snapshot) >= settled
        });
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            tx.status().rows[&1].confirmed,
            confirmed,
            "no frames after the stop"
        );
        settled
    }

    fn tx_frames(snapshot: &Mutex<Snapshot>) -> usize {
        snapshot
            .lock()
            .unwrap()
            .rows
            .iter()
            .filter(|row| {
                row.value.id().raw() == u32::from(TEST_ID) && row.direction == EventDirection::Tx
            })
            .count()
    }

    #[test]
    fn start_tx_on_a_disarmed_session_sends_nothing_and_counts_a_refusal() {
        let (mut capture, snapshot) = start_capture();
        let (link, tx) = (capture.triggers(), capture.tx());
        wait_until("ready", || tx.status().armed);
        tx.request_disarm();
        wait_until("revoked", || !tx.status().armed);
        publish_test_row(&tx, Schedule::OneShot);
        add_trigger(
            &link,
            on_demo_id(1, RearmPolicy::Every)
                .action(TriggerAction::start_tx(TxJobRef(1)))
                .build(),
        );
        wait_until("a refusal", || {
            link.status().actions.tx_refused_disarmed >= 1
        });
        thread::sleep(Duration::from_millis(100));
        let status = link.status();
        assert_eq!(status.actions.tx_started, 0);
        assert!(status
            .notifications
            .iter()
            .any(|note| note.text.contains("not armed") && note.text.contains("Row A")));
        assert!(!tx.status().armed, "a trigger never arms transmission");
        assert_eq!(tx_frames(&snapshot), 0);
        assert!(tx.status().rows.is_empty(), "no row was touched");
        stop_and_wait(&mut capture);
    }

    #[test]
    fn start_tx_on_an_armed_session_starts_the_job() {
        let (mut capture, snapshot) = start_capture();
        let (link, tx) = (capture.triggers(), capture.tx());
        publish_test_row(&tx, Schedule::OneShot);
        wait_until("ready", || tx.status().armed);
        add_trigger(
            &link,
            on_demo_id(1, RearmPolicy::Once)
                .action(TriggerAction::start_tx(TxJobRef(1)))
                .build(),
        );
        wait_until("a Tx frame", || tx_frames(&snapshot) >= 1);
        wait_until("the start to be counted", || {
            link.status().actions.tx_started == 1
        });
        assert_eq!(link.status().actions.tx_refused_disarmed, 0);
        stop_and_wait(&mut capture);
    }

    #[test]
    fn stop_all_holds_until_trigger_starts_are_resumed() {
        let (mut capture, _snapshot) = start_capture();
        let (link, tx) = (capture.triggers(), capture.tx());
        publish_test_row(&tx, cyclic());
        wait_until("ready", || tx.status().armed);
        add_trigger(
            &link,
            on_demo_id(1, RearmPolicy::Every)
                .action(TriggerAction::start_tx(TxJobRef(1)))
                .build(),
        );
        wait_until("a start", || link.status().actions.tx_started == 1);
        tx.request_stop_all();
        wait_until("the pause", || link.status().tx_paused);
        // Later matches of the same trigger do not undo it.
        let refused = link.status().actions.tx_rejected;
        wait_until("two more matches", || {
            link.status().actions.tx_rejected >= refused + 2
        });
        assert_eq!(link.status().actions.tx_started, 1);
        assert_eq!(tx.transmit_jobs(), 0);
        assert!(tx.status().armed, "other sending stays possible");

        link.send(TriggerCommand::ResumeTx).unwrap();
        wait_until("another start", || link.status().actions.tx_started == 2);
        assert!(!link.status().tx_paused);
        stop_and_wait(&mut capture);
    }

    #[test]
    fn a_missing_row_is_refused_and_counted() {
        let (mut capture, snapshot) = start_capture();
        let (link, tx) = (capture.triggers(), capture.tx());
        wait_until("ready", || tx.status().armed);
        add_trigger(
            &link,
            on_demo_id(1, RearmPolicy::Once)
                .action(TriggerAction::start_tx(TxJobRef(42)))
                .build(),
        );
        wait_until("a refusal", || {
            link.status().actions.tx_refused_missing_row == 1
        });
        assert_eq!(tx_frames(&snapshot), 0);
        stop_and_wait(&mut capture);
    }

    #[test]
    fn stop_tx_stops_a_trigger_started_job_and_is_ungated() {
        let (mut capture, snapshot) = start_capture();
        let (link, tx) = (capture.triggers(), capture.tx());
        publish_test_row(&tx, cyclic());
        wait_until("ready", || tx.status().armed);
        // Starts on the demo frame; the second trigger stops the job as soon
        // as its own Tx frames are observed.
        add_trigger(
            &link,
            on_demo_id(1, RearmPolicy::Once)
                .action(TriggerAction::start_tx(TxJobRef(1)))
                .build(),
        );
        let on_tx_frame = TriggerBuilder::new(
            TriggerId(2),
            Condition::frame(
                FrameCondition::any().with_id(IdMatch::exact(CanId::standard(TEST_ID).unwrap())),
            ),
        )
        .rearm(RearmPolicy::Once)
        .action(TriggerAction::StopTx { job: TxJobRef(1) })
        .build();
        add_trigger(&link, on_tx_frame);
        wait_until("the stop", || link.status().actions.tx_stopped == 1);
        wait_until("the job to end", || tx.status().active.is_empty());
        let settled = settle_on_confirmed(&tx, &snapshot);
        assert!(settled >= 1);
        assert_eq!(tx_frames(&snapshot), settled, "no frames after the stop");
        stop_and_wait(&mut capture);
    }

    #[test]
    fn disarming_stops_a_trigger_started_job() {
        let (mut capture, snapshot) = start_capture();
        let (link, tx) = (capture.triggers(), capture.tx());
        publish_test_row(&tx, cyclic());
        wait_until("ready", || tx.status().armed);
        add_trigger(
            &link,
            on_demo_id(1, RearmPolicy::Once)
                .action(TriggerAction::start_tx(TxJobRef(1)))
                .build(),
        );
        wait_until("traffic", || tx_frames(&snapshot) >= 2);
        tx.request_disarm();
        wait_until("disarm", || {
            let status = tx.status();
            !status.armed && status.active.is_empty()
        });
        let settled = settle_on_confirmed(&tx, &snapshot);
        assert!(settled >= 2);
        assert_eq!(tx_frames(&snapshot), settled);
        stop_and_wait(&mut capture);
    }

    #[test]
    fn start_logging_trigger_starts_a_recording_and_the_outcome_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let mut recording = RecordingUi::new();
        recording.set_directory(&dir.path().display().to_string());
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let mut capture = Capture::start(
            Arc::clone(&snapshot),
            manager.clone(),
            Arc::new(Mutex::new(PageRequests::default())),
            recording.tap(),
            None,
        )
        .unwrap();
        let link = capture.triggers();
        add_trigger(
            &link,
            on_demo_id(1, RearmPolicy::Every)
                .action(TriggerAction::StartLogging {
                    target: crate::trigger_host::LOGGING_TARGET,
                })
                .build(),
        );
        // The App's per-frame step: take requests, apply, report back.
        let mut applied = Vec::new();
        wait_until("recording started", || {
            for request in link.take_logging() {
                let outcome = match request.kind {
                    LoggingKind::Start => recording.trigger_start(
                        true,
                        Some(manager.recorder_budget()),
                        request.origin.at,
                    ),
                    LoggingKind::Stop => recording.trigger_stop(),
                };
                link.send(TriggerCommand::LoggingOutcome { request, outcome })
                    .unwrap();
                applied.push(outcome);
            }
            let _ = recording.tick(true);
            recording.is_recording()
        });
        // A later firing while recording is ignored with a note.
        wait_until("an ignored second start", || {
            for request in link.take_logging() {
                let outcome = recording.trigger_start(
                    true,
                    Some(manager.recorder_budget()),
                    request.origin.at,
                );
                link.send(TriggerCommand::LoggingOutcome { request, outcome })
                    .unwrap();
                applied.push(outcome);
            }
            let _ = recording.tick(true);
            link.status().actions.logging_ignored >= 1
        });
        assert_eq!(applied[0], LoggingOutcome::StartRequested);
        assert!(applied[1..]
            .iter()
            .all(|outcome| *outcome == LoggingOutcome::AlreadyRecording));
        let stats = link.status().actions;
        assert_eq!(stats.logging_start_requested, 1);
        assert!(recording.is_recording());
        // StopLogging is applied by the same path and ignored when idle.
        assert_eq!(recording.trigger_stop(), LoggingOutcome::StopRequested);
        stop_and_wait(&mut capture);
        for _ in 0..200 {
            let _ = recording.tick(false);
            if !recording.is_active() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(recording.trigger_stop(), LoggingOutcome::NotRecording);
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_some(),
            "a recording directory was created"
        );
    }

    #[test]
    fn a_pending_disarm_or_stop_all_wins_over_a_trigger_start_in_the_same_pass() {
        use crate::trigger_actions::dispatch;
        for flag in [SAFETY_DISARM, SAFETY_STOP_ALL] {
            let (link, receiver) = TxLink::detached();
            let status = Mutex::new(TxStatus::default());
            let port = TxPort {
                commands: &receiver,
                status: &status,
                safety: &link.safety,
                jobs: &link.jobs,
                adapters: &link.adapters,
                scripts: &Arc::new(ScriptTxQueue::new(link.commands.clone())),
            };
            publish_test_row(&link, Schedule::OneShot);
            let mut engine = TxEngine::new();
            engine.apply(TxCommand::Arm(true), Duration::ZERO);
            // A running job and a firing that wants to (re)start another one.
            link.safety.fetch_or(flag, Ordering::SeqCst);
            let mut host = TriggerHost::new();
            let origin = crate::trigger_host::ActionOrigin {
                trigger: TriggerId(1),
                firing: 1,
                at: Duration::ZERO,
            };
            let effect = crate::trigger_host::Effect {
                origin,
                kind: crate::trigger_host::EffectKind::StartTx(TxJobRef(1)),
            };
            // The worker's order inside one pass: safety flags, then dispatch.
            let blocked = apply_safety_flags(&port, &mut engine, None, Duration::ZERO) != 0;
            assert!(blocked);
            struct Allow;
            impl crate::tx_service::StartGate for Allow {
                fn allow(&mut self, _channels: &[u32]) -> Result<(), String> {
                    Ok(())
                }
            }
            dispatch(
                &mut host,
                vec![effect],
                &mut engine,
                &link.jobs,
                &LoggingQueue::default(),
                &ScriptQueue::default(),
                blocked,
                &mut Allow,
                Duration::ZERO,
            );
            assert!(!engine.is_running(1));
            assert!(engine.step(Duration::from_secs(1), 16).is_empty());
            if flag == SAFETY_DISARM {
                assert_eq!(host.status().actions.tx_refused_disarmed, 1);
            } else {
                // Stop all keeps the session armed, yet nothing starts.
                assert!(engine.is_armed());
                assert_eq!(host.status().actions.tx_rejected, 1);
            }
        }
    }

    #[test]
    fn a_sequence_start_discarded_by_stop_all_is_reported() {
        let (link, receiver) = TxLink::detached();
        let port = TxPort {
            commands: &receiver,
            status: &Mutex::new(TxStatus::default()),
            safety: &link.safety,
            jobs: &link.jobs,
            adapters: &link.adapters,
            scripts: &Arc::new(ScriptTxQueue::new(link.commands.clone())),
        };
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        link.send(seq_start(vec![seq_send(0x7a5)])).unwrap();
        link.request_stop_all();
        apply_safety_flags(&port, &mut engine, None, Duration::ZERO);
        // Otherwise its widget would wait for the start for ever.
        assert_eq!(seq_state(&engine.snapshot()), Some(SeqState::Refused));
        assert!(engine.step(Duration::from_secs(1), 16).is_empty());
    }

    #[test]
    fn stop_logging_during_the_recorder_start_ends_the_recording() {
        let dir = tempfile::tempdir().unwrap();
        let mut recording = RecordingUi::new();
        recording.set_directory(&dir.path().display().to_string());
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let mut capture = Capture::start(
            Arc::new(Mutex::new(Snapshot::default())),
            manager.clone(),
            Arc::new(Mutex::new(PageRequests::default())),
            recording.tap(),
            None,
        )
        .unwrap();
        wait_until("capture epoch", || recording.tap().epoch().is_some());
        assert_eq!(
            recording.trigger_start(true, Some(manager.recorder_budget()), Duration::ZERO),
            LoggingOutcome::StartRequested
        );
        // No tick yet: the recorder is still starting.
        assert_eq!(recording.trigger_stop(), LoggingOutcome::StopRequested);
        wait_until("the recording to finish", || {
            let _ = recording.tick(true);
            !recording.is_active() && !recording.is_recording()
        });
        assert!(!recording.is_recording(), "the recording did not run on");
        stop_and_wait(&mut capture);
    }

    // ---- Hardware path against the mock shim (CANEXUS_TEST_SHIM) ----

    use crate::hardware_source::{ChannelRequest, HARDWARE_CHANNEL};
    use canexus_hardware::{worker::Phase, Device, OpenMode, Timing};

    /// One mock channel per mode; the mock lists a single device, which the
    /// test opens once per desktop channel (CAN 1, CAN 2, ...).
    fn mock_request(modes: &[OpenMode]) -> HardwareRequest {
        let shim = std::env::var_os("CANEXUS_TEST_SHIM")
            .map(PathBuf::from)
            .expect("CANEXUS_TEST_SHIM names the mock shim");
        mock_request_with(shim, modes)
    }

    fn mock_request_with(shim: PathBuf, modes: &[OpenMode]) -> HardwareRequest {
        HardwareRequest {
            driver: crate::hardware_source::DriverSource::Shim(shim),
            channels: modes
                .iter()
                .zip(0_u32..)
                .map(|(&mode, desktop_channel)| ChannelRequest {
                    device: Device {
                        channel: 42,
                        device_id: 123,
                        controller: 1,
                        capabilities: 1,
                    },
                    timing: Timing {
                        nominal_bitrate: 500_000,
                        ..Timing::default()
                    },
                    mode,
                    desktop_channel,
                })
                .collect(),
        }
    }

    fn pure_hardware_request(modes: &[OpenMode]) -> HardwareRequest {
        // The tests below open the device through a fake opener, so no shim
        // is needed.
        let mut request = mock_request_with(PathBuf::from("unused-shim"), modes);
        for (index, channel) in request.channels.iter_mut().enumerate() {
            channel.device.channel = 42 + u32::try_from(index).unwrap();
        }
        request
    }

    fn runtime_config() -> SessionConfig {
        SessionConfig {
            ingest: IngestConfig::new(4, CAPTURE_QUEUE_BATCHES, 1).unwrap(),
            flush_after: Duration::from_millis(15),
            stop_grace: Duration::ZERO,
            clock: FlushClock::RealTime,
        }
    }

    /// An opener that opens no driver and counts its calls. The fake device
    /// has no channel workers, so it can be closed and inspected anywhere.
    fn counting_opener(calls: &Arc<std::sync::atomic::AtomicUsize>) -> DeviceOpener {
        let calls = Arc::clone(calls);
        Arc::new(move |_authorized, _input, _config, _budget, _stop| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(HardwareRuntime {
                channels: Vec::new(),
                bridge: TxBridge::with_channels(Vec::new()),
                relay_sequence: 0,
                merge: RelayMerge::new(0, Duration::ZERO),
                seen_total: 0,
                last_publish: Duration::ZERO,
            }))
        })
    }

    fn start_runtime(
        source: &CaptureSource,
        opener: &DeviceOpener,
    ) -> Result<CaptureRuntime, String> {
        CaptureRuntime::start(
            source,
            runtime_config(),
            BatchBudget::new(1 << 20),
            &Arc::new(AtomicBool::new(false)),
            opener,
        )
    }

    /// Delivered frames of a relayed channel map to its worker sequence; a
    /// missing worker frame ends that mapping.
    #[test]
    fn relay_evidence_follows_the_worker_sequence_and_reports_gaps() {
        let frames = |sequences: &[u64]| -> Vec<Observed<CanFrame>> {
            sequences
                .iter()
                .map(|&sequence| Observed {
                    id: canexus_core::event::RawEventId {
                        source: SOURCE,
                        sequence,
                    },
                    channel: ChannelId::new(4),
                    timestamp: canexus_core::time::EventTimestamp::new(
                        0,
                        canexus_core::time::ClockDomainId::new(1),
                        canexus_core::time::TimestampResolution::new(1_000_000, 1).unwrap(),
                        canexus_core::time::TimestampOrigin::Hardware,
                        canexus_core::time::TimestampQuality::Uncorrelated,
                    ),
                    direction: canexus_core::event::EventDirection::Rx,
                    value: CanFrame::new(
                        CanId::standard(1).unwrap(),
                        CanFrameFlags::CLASSIC,
                        0,
                        &[],
                    )
                    .unwrap(),
                })
                .collect()
        };
        let mut evidence = RelayEvidence::default();
        assert_eq!(evidence.delivered(), None);
        evidence.relay(&frames(&[0, 1, 2]));
        evidence.delivered = 2;
        assert_eq!((evidence.delivered(), evidence.gap), (Some(1), false));
        evidence.relay(&frames(&[4]));
        assert!(evidence.gap);
    }

    #[test]
    fn hardware_start_goes_through_the_service_hook_and_is_audited() {
        let request = pure_hardware_request(&[OpenMode::ListenOnly, OpenMode::Transmit]);
        let selection = request.selection().unwrap();
        assert_eq!(selection.endpoints().len(), 2);
        assert!(!selection.endpoints()[0].transmit_capable);
        assert!(selection.endpoints()[1].transmit_capable);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut runtime =
            start_runtime(&CaptureSource::Hardware(request), &counting_opener(&calls)).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the device opened once");
        let handle = runtime.handle;
        let mut grants = 0;
        let mut started = false;
        let service = runtime.service.lock();
        for entry in service.audit() {
            assert_eq!(entry.outcome, Ok(()));
            match entry.action {
                AuditAction::Grant(_, Permission::StartPhysical(e)) => {
                    assert_eq!(e.backend, VECTOR_BACKEND);
                    grants += 1;
                }
                AuditAction::Command(Command::StartPhysical { .. }) => {
                    assert_eq!(entry.origin, Some(Origin::Gui));
                    assert_eq!(entry.session, Some(handle));
                    started = true;
                }
                AuditAction::Disconnect | AuditAction::Connect(_) => {}
                other => panic!("unexpected audit action {other:?}"),
            }
        }
        assert_eq!(grants, 2, "one grant per endpoint");
        assert!(started);
        drop(service);
        // The typed session is live and stops through the audited owner path.
        let _ = runtime.input();
        runtime.stop().unwrap();
        assert!(runtime
            .service
            .lock()
            .audit()
            .any(|e| e.action == AuditAction::OwnerStop(handle) && e.outcome == Ok(())));
        assert_eq!(
            runtime.stop().unwrap_err(),
            "Cannot stop capture: Rejected(StaleHandle)"
        );
    }

    #[test]
    fn trace_query_through_the_service_returns_bounded_pages_of_the_retained_history() {
        use canexus_core::app_service::{TraceQuery, TraceSelector, MAX_TRACE_PAGE};
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut runtime = start_runtime(&CaptureSource::Virtual, &counting_opener(&calls)).unwrap();
        let receiver = runtime.subscribe().unwrap();
        let input = runtime.input();
        let fixtures = fixtures::mixed_classic_fd();
        let count = u64::try_from(fixtures.len()).unwrap();
        for (sequence, fixture) in (0_u64..).zip(fixtures.iter().copied()) {
            let event = virtual_event(fixture, sequence).unwrap();
            input.submit(input.generation(), event).unwrap();
        }
        let ingest = IngestConfig::new(4, CAPTURE_QUEUE_BATCHES, 1).unwrap();
        let limits =
            HistoryLimits::from_ingest_budget::<CanFrame>(1 << 19, ingest, ROW_LIMIT).unwrap();
        let mut history = TraceHistory::new(SOURCE, limits);
        let mut origins = crate::trace_format::TimeOrigins::default();
        let mut seen = 0_u64;
        while seen < count {
            let delivery = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
            seen += u64::try_from(delivery.batch.events().len()).unwrap();
            append(&mut history, &mut origins, delivery.batch).unwrap();
        }
        let (link, ends) = service_channel();
        let mut worker = ServiceWorker::new(ends);
        let mut ask = |runtime: &CaptureRuntime, query: TraceQuery| {
            assert!(link.request(ServiceRequest::Trace(query)));
            worker.pump(&runtime.service_target(&history), Duration::ZERO);
            link.snapshot()
                .trace
                .clone()
                .expect("a trace result")
                .expect("the query succeeded")
        };
        let page = ask(
            &runtime,
            TraceQuery {
                selector: TraceSelector::Newest,
                limit: 3,
            },
        );
        assert_eq!(page.generation, runtime.handle.generation().get());
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[2].sequence, count - 1, "newest rows, ascending");
        assert!(page.rows.windows(2).all(|w| w[0].sequence < w[1].sequence));
        let next = ask(
            &runtime,
            TraceQuery {
                selector: TraceSelector::After { anchor: 1 },
                limit: 2,
            },
        );
        assert_eq!(
            next.rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(next.next_after, Some(3), "cursor for the next page");
        // The page never exceeds the service bound, whatever the client asks.
        let all = ask(
            &runtime,
            TraceQuery {
                selector: TraceSelector::Range {
                    first: 0,
                    last: u64::MAX,
                },
                limit: u32::MAX,
            },
        );
        assert!(all.rows.len() <= MAX_TRACE_PAGE);
        assert_eq!(all.rows.len(), usize::try_from(count).unwrap());
        // The retained view is not pinned after the call.
        let denied = {
            let mut service = runtime.service.lock();
            let client = service
                .connect(
                    runtime.project,
                    Origin::Gui,
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap();
            service
                .grant(
                    client,
                    Scope::Session(runtime.handle),
                    Permission::QueryTrace,
                )
                .unwrap();
            service.dispatch(
                client,
                SERVICE_VERSION,
                Command::QueryTrace {
                    session: runtime.handle,
                    query: TraceQuery {
                        selector: TraceSelector::Newest,
                        limit: 1,
                    },
                },
            )
        };
        assert!(matches!(denied, Err(ServiceError::Host(_))));
        runtime.stop().unwrap();
    }

    #[test]
    fn the_device_is_owned_by_the_service_session_and_closed_on_stop() {
        let request = pure_hardware_request(&[OpenMode::Transmit]);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut runtime =
            start_runtime(&CaptureSource::Hardware(request), &counting_opener(&calls)).unwrap();
        let driver = runtime
            .driver
            .clone()
            .expect("the service session owns the device");
        assert!(!driver.is_closed());
        // The worker only borrows the channels; nothing but the service
        // session's hook closes them.
        drop(driver.lock());
        assert!(!driver.is_closed());
        runtime.stop().unwrap();
        assert!(driver.is_closed(), "StopCapture closed the device");
        // Closing is idempotent and a second stop is refused as stale.
        driver.close();
        assert!(runtime.stop().is_err());
    }

    #[test]
    fn closing_the_project_also_closes_the_device() {
        let request = pure_hardware_request(&[OpenMode::ListenOnly]);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runtime =
            start_runtime(&CaptureSource::Hardware(request), &counting_opener(&calls)).unwrap();
        let driver = runtime.driver.clone().unwrap();
        runtime.service.lock().close_project(runtime.project);
        assert!(driver.is_closed());
    }

    #[test]
    fn a_failed_open_leaves_no_session_and_no_device() {
        let request = pure_hardware_request(&[OpenMode::Transmit]);
        let failing: DeviceOpener =
            Arc::new(|_, _, _, _, _| Err("CAN 1: the channel did not open".to_owned()));
        let error = start_runtime(&CaptureSource::Hardware(request.clone()), &failing)
            .err()
            .expect("start refused");
        assert!(error.contains("did not open"), "{error}");
        let stopped: DeviceOpener = Arc::new(|_, _, _, _, _| Ok(None));
        assert_eq!(
            start_runtime(&CaptureSource::Hardware(request), &stopped)
                .err()
                .as_deref(),
            Some(STOPPED_WHILE_OPENING)
        );
    }

    #[test]
    fn invalid_hardware_selection_is_refused_before_any_session_exists() {
        let mut request = pure_hardware_request(&[OpenMode::ListenOnly]);
        request.channels.clear();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(
            start_runtime(&CaptureSource::Hardware(request), &counting_opener(&calls)).is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // Two desktop channels on one device channel need one grant.
        let mut shared = pure_hardware_request(&[OpenMode::ListenOnly, OpenMode::ListenOnly]);
        shared.channels[1].device = shared.channels[0].device;
        assert_eq!(shared.selection().unwrap().endpoints().len(), 1);
    }

    /// Dispatches `StartPhysical` for `granted` against a starter built from
    /// `request`, as a mismatched host would. Returns how often the device
    /// opened.
    fn start_with_granted(
        request: &HardwareRequest,
        granted: &[PhysicalEndpoint],
    ) -> (
        Result<Reply, ServiceError>,
        AppService,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut service = AppService::new(
            CaptureProviders::new(false),
            runtime_config(),
            BatchBudget::new(1 << 20),
        );
        service
            .register_physical(Box::new(VectorStarter {
                request: request.clone(),
                opener: counting_opener(&calls),
                stop: Arc::new(AtomicBool::new(false)),
                shared: Arc::default(),
                slot: Arc::default(),
            }))
            .unwrap();
        let project = service.open_project(&[SOURCE]).unwrap();
        let client = service
            .connect(
                project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        for endpoint in granted {
            service
                .grant(
                    client,
                    Scope::Project(project),
                    Permission::StartPhysical(*endpoint),
                )
                .unwrap();
        }
        let selection = PhysicalSelection::new(granted).unwrap();
        let reply = service.dispatch(
            client,
            SERVICE_VERSION,
            Command::StartPhysical { project, selection },
        );
        (reply, service, calls)
    }

    #[test]
    fn mismatched_authorized_selection_is_refused_before_any_session() {
        let request = pure_hardware_request(&[OpenMode::ListenOnly]);
        let mut other = request.clone();
        other.channels[0].device.channel += 1;
        let (reply, service, calls) = start_with_granted(&request, &[other.channels[0].endpoint()]);
        assert!(matches!(reply, Err(ServiceError::Physical(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no device was opened");
        assert_eq!(
            service
                .audit()
                .filter(|e| e.outcome.is_ok() && matches!(e.action, AuditAction::Command(_)))
                .count(),
            0
        );
        // The matching grant binds, opens and starts.
        let (reply, _service, calls) =
            start_with_granted(&request, &[request.channels[0].endpoint()]);
        assert!(matches!(reply, Ok(Reply::Started(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn listen_only_grant_cannot_open_transmit_capable() {
        let listen = pure_hardware_request(&[OpenMode::ListenOnly]);
        let mut transmit = listen.clone();
        transmit.channels[0].mode = OpenMode::Transmit;
        assert!(transmit.bind(&[listen.channels[0].endpoint()]).is_err());
        assert!(listen.bind(&[transmit.channels[0].endpoint()]).is_err());
        let (reply, _service, calls) =
            start_with_granted(&transmit, &[listen.channels[0].endpoint()]);
        assert!(matches!(reply, Err(ServiceError::Physical(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no device was opened");
        // Extra or missing endpoints are not 1:1 either.
        let two = pure_hardware_request(&[OpenMode::ListenOnly, OpenMode::ListenOnly]);
        assert!(two.bind(&[two.channels[0].endpoint()]).is_err());
        assert!(listen
            .bind(&[two.channels[0].endpoint(), two.channels[1].endpoint()])
            .is_err());
    }

    fn start_hardware_capture(mode: OpenMode) -> (Capture, Arc<Mutex<Snapshot>>) {
        start_multi_capture(&[mode])
    }

    fn start_multi_capture(modes: &[OpenMode]) -> (Capture, Arc<Mutex<Snapshot>>) {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let capture = Capture::start_with_source(
            Arc::clone(&snapshot),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
            None,
            CaptureSource::Hardware(mock_request(modes)),
        )
        .unwrap();
        (capture, snapshot)
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn uds_listen_only_hardware_trace() {
        use crate::{
            trace_controls::ModeControls, trace_format::ViewContext, trace_projection::TraceRow,
        };
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let mut request = mock_request(&[OpenMode::ListenOnly]);
        request.channels[0].timing.nominal_bitrate = 222_222;
        let capture = Capture::start_with_source(
            Arc::clone(&snapshot),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
            None,
            CaptureSource::Hardware(request),
        )
        .unwrap();
        wait_until("the mock UDS script to finish", || capture.is_finished());
        let snapshot = snapshot.lock().unwrap();
        let ctx = ViewContext {
            transfers: Some(&snapshot.transfers),
            ..ViewContext::default()
        };
        assert_eq!(snapshot.rows.len(), 6);
        assert!(snapshot
            .rows
            .iter()
            .all(|row| row.direction == EventDirection::Rx
                && row.timestamp.origin == TimestampOrigin::Hardware));
        let labels: Vec<_> = snapshot
            .rows
            .iter()
            .map(|row| ctx.frame_name(row).unwrap().to_string())
            .collect();
        assert_eq!(
            labels,
            [
                "UDS ReadDataByIdentifier request DID 0xF190",
                "UDS ReadDataByIdentifier NRC 0x78 ResponsePending",
                "UDS ReadDataByIdentifier response DID 0xF190 (ISO-TP FF)",
                "ISO-TP FC CTS",
                "ISO-TP CF #1",
                "UDS ReadDataByIdentifier response DID 0xF190 (ISO-TP complete)",
            ]
        );
        let filters = ModeControls {
            name: "iso-tp complete".into(),
            ..ModeControls::default()
        }
        .parse_filters_with(&[])
        .unwrap();
        assert!(filters.matches(&TraceRow::new(&snapshot.rows[5]), &ctx));
        for row in snapshot.rows.iter() {
            let x = snapshot.transfers.uds.exchange(row).unwrap();
            assert_eq!(x.pending, 1);
            assert_eq!(x.frames.len(), 6);
            assert_eq!(x.value.as_deref(), Some("VIN · ABCDEFGHJKLMNPRST"));
            assert!(crate::trace_observers::detail(&ctx, row)
                .unwrap()
                .contains("VIN"));
        }
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn hardware_receive_reaches_trace_with_hardware_timestamps_and_reports_the_fault() {
        let (capture, snapshot) = start_hardware_capture(OpenMode::ListenOnly);
        // The mock script ends with a driver fault: the capture stops itself.
        wait_until("the capture to end", || capture.is_finished());
        let snapshot = snapshot.lock().unwrap().clone();
        assert_eq!(
            snapshot.rows.len(),
            3,
            "two Classic frames and one FD frame"
        );
        assert!(snapshot
            .rows
            .iter()
            .all(|row| row.timestamp.origin == TimestampOrigin::Hardware
                && row.channel == ChannelId::new(HARDWARE_CHANNEL)));
        assert!(snapshot.error.as_deref().is_some_and(|e| e.contains("99")));
        let status = capture.hardware_status().expect("health was published");
        assert_eq!(status.health.phase, Phase::Faulted);
        let live = capture.canopen_snapshot();
        assert!(live.has_hardware_channel(ChannelId::new(HARDWARE_CHANNEL)));
        assert!(live.is_final_faulted(ChannelId::new(HARDWARE_CHANNEL)));
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn uds_request_runs_once_through_authorized_mock_channel() {
        use crate::send_engine::uds::{Phase, Request};
        use canexus_core::uds::{self, Authorization, ReadDtc};
        use canexus_plugin_uds::{session::Failure, Route};
        let (mut capture, snapshot) = start_hardware_capture(OpenMode::Transmit);
        let tx = capture.tx();
        wait_until("mock TX armed", || tx.status().armed);
        let route = Route::conventional(ChannelId::new(HARDWARE_CHANNEL), 0).unwrap();
        let send = |ticket, route| {
            tx.send(TxCommand::Uds(Box::new(Request {
                ticket,
                route,
                format: canexus_plugin_uds::session::Format::Classic,
                request: uds::Request::ReadDtcInformation(ReadDtc::NumberByStatusMask {
                    mask: 0xff,
                }),
                authorization: Authorization::read_only(),
                timeout: Duration::from_millis(100),
            })))
        };
        let phase = |ticket| {
            let (_, status) = tx.uds_status();
            (status.ticket == ticket).then_some(status.phase)
        };
        let other = Route {
            channel: ChannelId::new(HARDWARE_CHANNEL + 1),
            ..route
        };
        send(1, other).unwrap();
        wait_until("refused channel", || {
            matches!(phase(1), Some(Phase::Refused(_)))
        });
        let echoes = || {
            snapshot
                .lock()
                .unwrap()
                .rows
                .iter()
                .filter(|row| {
                    row.direction == EventDirection::Tx
                        && row.channel == route.channel
                        && row.value.id() == route.request
                        && row.value.data()[..4] == [3, 0x19, 1, 0xff]
                })
                .count()
        };
        send(2, route).unwrap();
        wait_until("the timeout", || matches!(phase(2), Some(Phase::Done(_))));
        let Some(Phase::Done(reports)) = phase(2) else {
            unreachable!()
        };
        let report = &reports[0];
        // The mock has no ECU: the request was on the bus, nobody answered.
        assert!(
            matches!(report.result, Err(Failure::Uds(uds::UdsError::P2Timeout))),
            "{:?}",
            report.result
        );
        wait_until("one UDS echo", || echoes() == 1);
        tx.request_disarm();
        wait_until("mock disarm", || !tx.status().armed);
        let _ = send(3, route);
        stop_and_wait(&mut capture);
        assert_eq!(echoes(), 1);
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn an_error_frame_of_the_adapter_fires_a_trigger_without_any_frame() {
        use canexus_core::can::bus_event::{CanBusEvent, CanErrorKind};
        /// The mock answers this identifier with an error frame.
        const ERROR_ID: u16 = 0x7fc;
        let (mut capture, snapshot) = start_hardware_capture(OpenMode::Transmit);
        let tx = capture.tx();
        let link = capture.triggers();
        add_trigger(&link, on_error(1, RearmPolicy::Every).build());
        wait_until("the trigger", || link.status().rows.len() == 1);
        wait_until("ready after open", || tx.status().armed);
        let id = CanId::standard(ERROR_ID).unwrap();
        tx.send(TxCommand::Start {
            row: 1,
            job: RowJob::Frame {
                channel: ChannelId::new(HARDWARE_CHANNEL),
                frame: CanFrame::new(id, CanFrameFlags::CLASSIC, 0, &[]).unwrap(),
                schedule: Schedule::OneShot,
            },
        })
        .unwrap();
        wait_until("the bookmark", || !link.status().bookmarks.is_empty());
        let status = link.status();
        assert_eq!((status.engine.frames, status.engine.bus_events), (0, 1));
        assert_eq!(status.bookmarks[0].sequence, None);
        let kind = CanErrorKind::Form;
        let cause = Some(CanBusEvent::ErrorFrame { kind });
        assert_eq!(status.bookmarks[0].bus_event, cause);
        assert_eq!(tx_frames(&snapshot), 0);
        stop_and_wait(&mut capture);
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn hardware_transmit_is_ready_after_open_and_revoked_on_stop() {
        let (mut capture, snapshot) = start_hardware_capture(OpenMode::Transmit);
        let tx = capture.tx();
        assert!(tx.target().is_physical() && tx.target().can_arm());
        let start = |row: RowId, channel: u32| TxCommand::Start {
            row,
            job: RowJob::Frame {
                channel: ChannelId::new(channel),
                frame: CanFrame::new(
                    CanId::standard(TEST_ID).unwrap(),
                    CanFrameFlags::CLASSIC,
                    3,
                    &[1, 2, 3],
                )
                .unwrap(),
                schedule: Schedule::OneShot,
            },
        };
        wait_until("ready after open", || tx.status().armed);
        assert_eq!(tx_frames(&snapshot), 0);
        wait_until("adapter armed", || {
            capture
                .hardware_status()
                .is_some_and(|status| status.health.tx_armed)
        });
        tx.send(start(2, HARDWARE_CHANNEL)).unwrap();
        wait_until("the Tx echo", || tx_frames(&snapshot) >= 1);
        wait_until("accepted", || {
            capture
                .hardware_status()
                .is_some_and(|status| status.health.tx_accepted >= 1)
        });
        // A channel that does not exist on this capture is refused per row.
        tx.send(start(3, 1)).unwrap();
        wait_until("the row refusal", || {
            tx.status()
                .rows
                .get(&3)
                .is_some_and(|row| row.error.is_some())
        });
        // The UI-side disarm reaches the adapter at once (no capture-thread
        // round trip): the handle is disarmed before the call returns.
        let handle = tx
            .adapters
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("adapter handle");
        assert!(handle.is_armed());
        tx.request_disarm();
        assert!(!handle.is_armed(), "adapter disarmed synchronously");
        // Disarm flag: engine follows on the capture thread.
        wait_until("disarm", || !tx.status().armed);
        wait_until("adapter disarmed", || {
            capture
                .hardware_status()
                .is_some_and(|status| !status.health.tx_armed)
        });
        // A stale arm request cannot restore readiness after revocation.
        tx.send(TxCommand::Arm(true)).unwrap();
        tx.send(start(4, HARDWARE_CHANNEL)).unwrap();
        wait_until("new request refused", || {
            tx.status()
                .rows
                .get(&4)
                .is_some_and(|row| row.error.is_some())
        });
        assert!(!tx.status().armed);
        stop_and_wait(&mut capture);
        let status = capture.hardware_status().unwrap();
        assert!(!status.health.tx_armed);
        assert!(tx.status().disposed && !tx.status().armed);
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn hardware_dbc_generator_submits_and_echoes_on_assigned_channel() {
        use canexus_core::{
            dbc::{import::parse_dbc_source, DbcSourceId},
            transmit::generator::{
                CompiledGenerator, GeneratorRun, GeneratorTarget, SignalWaveform, Waveform,
            },
        };
        use std::num::NonZeroU32;

        let dbc = "BO_ 1957 Wave: 1 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" ECU\n";
        let source = parse_dbc_source(DbcSourceId::new(1), true, dbc).unwrap();
        let id = CanId::standard(TEST_ID).unwrap();
        let program = CompiledGenerator::compile(
            GeneratorTarget {
                channel: ChannelId::new(1),
                id,
                flags: CanFrameFlags::CLASSIC,
                message: source.message(id).unwrap(),
            },
            Duration::from_millis(100),
            1,
            &[SignalWaveform {
                name: "A".to_owned(),
                waveform: Waveform::Constant(42.0),
                phase_slots: 0,
            }],
        )
        .unwrap();
        let (mut capture, snapshot) =
            start_multi_capture(&[OpenMode::Transmit, OpenMode::Transmit]);
        let tx = capture.tx();
        wait_until("hardware generator readiness", || tx.status().armed);
        tx.send(TxCommand::Start {
            row: 1,
            job: RowJob::Generator {
                program,
                run: GeneratorRun {
                    initial_delay: Duration::ZERO,
                    cycles: NonZeroU32::new(1),
                },
            },
        })
        .unwrap();
        wait_until("hardware generator echo", || {
            snapshot.lock().unwrap().rows.iter().any(|row| {
                row.direction == EventDirection::Tx
                    && row.channel == ChannelId::new(1)
                    && row.value.id() == id
                    && row.value.data() == [42]
            })
        });
        wait_until("hardware generator completion", || {
            tx.status()
                .rows
                .get(&1)
                .is_some_and(|row| row.confirmed == 1)
        });
        assert_eq!(tx_frames(&snapshot), 1);
        stop_and_wait(&mut capture);
        assert!(tx.status().disposed && !tx.status().armed);
    }

    fn frame_start(row: RowId, channel: u32) -> TxCommand {
        TxCommand::Start {
            row,
            job: RowJob::Frame {
                channel: ChannelId::new(channel),
                frame: CanFrame::new(
                    CanId::standard(TEST_ID).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[7],
                )
                .unwrap(),
                schedule: Schedule::OneShot,
            },
        }
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn two_channels_round_trip_with_measurement_readiness() {
        let (mut capture, snapshot) =
            start_multi_capture(&[OpenMode::Transmit, OpenMode::Transmit]);
        let tx = capture.tx();
        assert_eq!(tx.target().channels(), vec![0, 1]);
        assert_eq!(capture.hardware_statuses().len().max(2), 2);
        // Measurement start establishes readiness for both channels.
        wait_until("armed", || tx.status().armed);
        wait_until("both adapters armed", || {
            let statuses = capture.hardware_statuses();
            statuses.len() == 2 && statuses.iter().all(|s| s.health.tx_armed)
        });
        tx.send(frame_start(1, 0)).unwrap();
        tx.send(frame_start(2, 1)).unwrap();
        // Each echo carries the channel of its row.
        wait_until("an echo on each channel", || {
            let snapshot = snapshot.lock().unwrap();
            [0_u32, 1].iter().all(|channel| {
                snapshot.rows.iter().any(|row| {
                    row.direction == EventDirection::Tx && row.channel == ChannelId::new(*channel)
                })
            })
        });
        // A channel without hardware has no service endpoint: refused per row
        // at dispatch (the bridge would refuse it as a second gate).
        tx.send(frame_start(3, 2)).unwrap();
        wait_until("the row refusal", || {
            tx.status()
                .rows
                .get(&3)
                .and_then(|row| row.error.clone())
                .is_some_and(|error| error.contains("no transmit endpoint"))
        });
        // The UI-side disarm reaches every adapter before the call returns.
        let handles = tx.adapters.lock().unwrap().clone();
        assert_eq!(handles.len(), 2);
        assert!(handles.iter().all(|h| h.is_armed()));
        tx.request_disarm();
        assert!(handles.iter().all(|h| !h.is_armed()));
        stop_and_wait(&mut capture);
    }

    /// A connection test reaches the health check of the second channel on a
    /// silent bus, where the capture has not received a single frame. The mock
    /// driver never reports a controller state, so nothing may be sent.
    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn xcp_on_the_second_channel_of_a_silent_bus_requires_a_controller_state() {
        use crate::send_engine::xcp::{Mode, Phase as XcpPhase, Probe};
        let (mut capture, snapshot) =
            start_multi_capture(&[OpenMode::Transmit, OpenMode::Transmit]);
        let tx = capture.tx();
        wait_until("armed", || {
            tx.status().armed && snapshot.lock().unwrap().epoch != 0
        });
        let probe = Probe {
            mode: Mode::Check,
            identity: None,
            generation: snapshot.lock().unwrap().epoch,
            source: SOURCE,
            channel: ChannelId::new(1),
            master: CanId::extended(0x7FD).unwrap(),
            slave: CanId::extended(0x7FE).unwrap(),
            exclusive_confirmed: true,
            allocation_confirmed: false,
        };
        tx.send(TxCommand::XcpProbe(probe)).unwrap();
        let mut last = XcpPhase::Idle;
        wait_until("the test result", || {
            last = tx.probe_status().1.phase;
            matches!(last, XcpPhase::Failed(_))
        });
        assert!(
            matches!(&last, XcpPhase::Failed(reason) if reason.contains("controller state is not known")),
            "{last:?}"
        );
        assert!(snapshot.lock().unwrap().rows.is_empty());
        stop_and_wait(&mut capture);
    }

    /// SDO reaches the second channel of a multi-channel capture. The mock
    /// adapter reports no controller state, so nothing may be sent.
    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn sdo_on_the_second_channel_requires_a_controller_state() {
        use crate::send_engine::canopen::{SdoPhase, SdoRequest};
        use canexus_plugin_canopen::canopen::{
            dictionary::Address, tools::live_read::ReadPlan, NodeId,
        };
        let (mut capture, snapshot) =
            start_multi_capture(&[OpenMode::Transmit, OpenMode::Transmit]);
        let tx = capture.tx();
        wait_until("armed", || {
            tx.status().armed && snapshot.lock().unwrap().epoch != 0
        });
        let endpoint = TxLink::canopen_endpoint(ChannelId::new(1), NodeId::new(3).unwrap());
        let plan = ReadPlan::raw(endpoint, Address::new(0x2000, 0)).unwrap();
        tx.send(TxCommand::CanopenSdo(SdoRequest {
            plan: plan.into(),
            heartbeat_timeout: Duration::from_secs(1),
            exclusive_bench: true,
            write_confirmed: false,
        }))
        .unwrap();
        let mut last = SdoPhase::Idle;
        wait_until("the SDO result", || {
            last = tx.status().canopen.phase;
            matches!(last, SdoPhase::Failed(_))
        });
        assert!(
            matches!(&last, SdoPhase::Failed(reason) if reason.contains("controller state is not known")),
            "{last:?}"
        );
        assert!(tx.status().armed);
        assert!(snapshot.lock().unwrap().rows.is_empty());
        stop_and_wait(&mut capture);
    }

    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn failed_open_of_a_later_channel_rolls_everything_back() {
        let mut request = mock_request(&[OpenMode::ListenOnly, OpenMode::ListenOnly]);
        // The mock refuses unknown identities when opening.
        request.channels[1].device.channel = 7;
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let capture = Capture::start_with_source(
            Arc::clone(&snapshot),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
            None,
            CaptureSource::Hardware(request),
        )
        .unwrap();
        wait_until("the capture to end", || capture.is_finished());
        let error = snapshot.lock().unwrap().error.clone().unwrap();
        assert!(error.contains("CAN 2"), "{error}");
        assert!(snapshot.lock().unwrap().rows.is_empty());
    }

    // ---- Relay merge of a multi-channel capture ----

    fn relayed(channel: u32, ticks: u64) -> Observed<CanFrame> {
        use canexus_core::{
            event::RawEventId,
            time::{EventTimestamp, TimestampOrigin, TimestampQuality},
        };
        Observed {
            id: RawEventId {
                source: SourceId::new(RELAY_SOURCE_BASE + u64::from(channel)),
                sequence: ticks,
            },
            channel: ChannelId::new(channel),
            timestamp: EventTimestamp::new(
                ticks,
                CLOCK_DOMAIN,
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x100).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
            .unwrap(),
        }
    }

    fn ticks(events: &[Observed<CanFrame>]) -> Vec<u64> {
        events.iter().map(|e| e.timestamp.ticks).collect()
    }

    #[test]
    fn relay_merge_orders_across_channels_without_inversion() {
        let ms = Duration::from_millis;
        let mut merge = RelayMerge::new(2, ms(0));
        merge.push(0, &[relayed(0, 100), relayed(0, 300)], ms(1));
        // The quiet channel's older frame arrives after the busy one's newer.
        merge.push(1, &[relayed(1, 200)], ms(2));
        let mut out = ticks(&merge.release(ms(2)));
        merge.push(0, &[relayed(0, 500)], ms(3));
        merge.push(1, &[relayed(1, 400)], ms(3));
        out.extend(ticks(&merge.release(ms(3))));
        out.extend(ticks(&merge.drain_all()));
        assert_eq!(out, vec![100, 200, 300, 400, 500]);
    }

    #[test]
    fn relay_merge_never_holds_a_busy_channel_longer_than_the_hold() {
        let ms = Duration::from_millis;
        let mut merge = RelayMerge::new(2, ms(0));
        // Channel 1 stays silent; channel 0 is busy.
        let mut first_release = None;
        for step in 1..=40_u64 {
            let now = ms(step);
            merge.push(0, &[relayed(0, step * 10)], now);
            let released = merge.release(now);
            if !released.is_empty() && first_release.is_none() {
                first_release = Some(now);
                // Oldest event is 10 ticks (arrived at 1 ms): bounded delay.
                assert!(now - ms(1) <= RELAY_HOLD, "{now:?}");
                assert_eq!(released[0].timestamp.ticks, 10);
            }
        }
        assert!(
            first_release.is_some(),
            "the silent channel blocked forever"
        );
        // After the hold, every pass releases the busy channel immediately.
        merge.push(0, &[relayed(0, 1000)], ms(41));
        assert_eq!(ticks(&merge.release(ms(41))), vec![1000]);
    }

    #[test]
    fn relay_merge_caps_held_events_without_loss() {
        let ms = Duration::from_millis;
        let mut merge = RelayMerge::new(2, ms(0));
        let total = RELAY_HELD_CAP + 50;
        let events: Vec<_> = (0..total as u64).map(|t| relayed(0, t + 1)).collect();
        merge.push(0, &events, ms(1));
        let early = merge.release(ms(1));
        assert_eq!(early.len(), 50, "oldest overflow released early");
        assert_eq!(merge.held.len(), RELAY_HELD_CAP);
        let rest = merge.drain_all();
        assert_eq!(early.len() + rest.len(), total);
        assert_eq!(early[0].timestamp.ticks, 1);
    }

    #[test]
    fn late_relay_delivery_reschedules_publication_without_driver_progress() {
        let config = SessionConfig {
            ingest: IngestConfig::new(1, 4, 1).unwrap(),
            flush_after: Duration::from_millis(15),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        };
        let session = CaptureSession::start(config, BatchBudget::new(4096), &[SOURCE]).unwrap();
        let receiver = session.subscribe(SOURCE, 4).unwrap();
        let input = session.input();
        let mut publish_at = None;

        // Driver health changes before the relay publishes to the main queue.
        schedule_hardware_publish(&receiver, true, Duration::ZERO, &mut publish_at);
        assert_eq!(publish_at.take(), Some(PUBLISH_DELAY));
        assert!(receiver.recv_timeout(Duration::ZERO).is_err());
        let later = PUBLISH_DELAY + STATUS_INTERVAL;
        schedule_hardware_publish(&receiver, false, later, &mut publish_at);
        assert_eq!(publish_at, None);

        // A late relay batch arrives after the original publication. No new
        // driver receive count is needed to schedule another publication.
        let mut sequence = 0;
        assert_eq!(
            submit_relayed(&input, &mut sequence, vec![relayed(1, 100)]).unwrap(),
            0
        );
        schedule_hardware_publish(&receiver, false, later, &mut publish_at);
        let deadline = later + PUBLISH_DELAY;
        assert_eq!(publish_at, Some(deadline));
        schedule_hardware_publish(&receiver, false, later + STATUS_INTERVAL, &mut publish_at);
        assert_eq!(publish_at.take(), Some(deadline));

        let delivery = receiver.recv_timeout(Duration::ZERO).unwrap();
        assert_eq!(delivery.batch.events()[0].channel, ChannelId::new(1));
        schedule_hardware_publish(&receiver, false, deadline, &mut publish_at);
        assert_eq!(publish_at, None);
    }

    #[test]
    fn relay_refusals_are_counted_once_by_the_main_session() {
        let config = SessionConfig {
            ingest: IngestConfig::new(4, 4, 1).unwrap(),
            flush_after: Duration::from_millis(15),
            stop_grace: Duration::from_millis(300),
            clock: FlushClock::RealTime,
        };
        let batch = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
        let session = CaptureSession::start(config, BatchBudget::new(batch), &[SOURCE]).unwrap();
        let receiver = session.subscribe(SOURCE, 1).unwrap();
        let input = session.input();
        let mut sequence = 0;
        let events: Vec<_> = (0..64).map(|t| relayed(0, t)).collect();
        let refused = submit_relayed(&input, &mut sequence, events).unwrap();
        assert!(refused > 0, "the tiny budget must refuse events");
        assert_eq!(
            sequence, 64,
            "refused events still consume a sequence number"
        );
        // The session's own statistics count each refusal; the relay adds none.
        let counted = session.status().sources[0].ingest.rejected_events;
        assert_eq!(counted, refused);
        assert_eq!(upstream_loss(&session, &receiver), counted);
    }
}
