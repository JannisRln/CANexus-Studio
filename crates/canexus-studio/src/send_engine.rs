//! Toolkit-independent transmit engine of the desktop Send panel (DEV-012).
//!
//! The engine wraps the sans-IO [`TxScheduler`] and owns everything the
//! capture worker needs to run it: the explicit arming state,
//! row-to-job bookkeeping, an outbox of requests that were polled but not yet
//! executed, per-row counters and a bounded event log. It never touches a
//! clock, thread or channel: the worker passes monotonic `Duration` time in,
//! executes the returned [`TxEmission`]s on the selected adapter and reports
//! them back through [`TxEngine::confirm`] / [`TxEngine::fail`].
//!
//! # Safety posture (REQ-TX-007/008/009/017; authorization defaults OPEN)
//!
//! The strictest behaviour is implemented. A fresh engine is disarmed and has
//! no jobs. [`TxCommand::Start`] is refused while disarmed; the scheduler
//! never even sees the request. Arming is per engine (per capture session),
//! is never persisted, and disarming stops every job. Only transmit-capable
//! channels of the selected measurement are registered with the scheduler.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use canexus_plugin_uds::session::Format as UdsFormat;

use canexus_studio::interactive_generator_host::describe;

use crate::sequence_host::{
    address_conflict, trigger_run, SeqId, SeqLogEntry, SeqStatus, SequenceHost, FIRST_GENERATOR_RUN,
};

pub(crate) mod canopen;
pub(crate) mod j1939;
pub(crate) mod nmt;
mod script_sequences;
mod script_uds;
pub(crate) mod uds;
pub(crate) mod xcp;

use canexus_core::{
    app_service::{ClientHandle, TxEndpoint},
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    dbc::import::DbcMessage,
    event::{ChannelId, EventDirection, Observed},
    script_ipc::{CyclicLease, ScriptCyclic, ScriptSequence, ScriptUds, SequenceEnd},
    session::Generation,
    time::TimestampOrigin,
    transmit::{
        generator::{CompiledGenerator, GeneratorRun, SignalAction, SignalStatus},
        interactive::{
            InteractiveError, InteractiveRequest, InteractiveRuntime, InteractiveSnapshot,
            MessageKey, StartMessage,
        },
        sequence::{SequenceDefinition, SequenceStep},
        DisposeReason, FrameUpdateError, JobId, RequestId, TargetKind, TxAuthorization, TxConfig,
        TxEvent, TxEventKind, TxFailure, TxJobKind, TxJobSpec, TxRequest, TxScheduler,
        TxTimestampKind,
    },
};

/// Virtual channels the desktop capture exposes as transmit targets.
pub const VIRTUAL_CHANNELS: [u32; 2] = [0, 1];

/// Upper bound of desktop channel ids a physical capture can assign
/// (CAN 1..CAN 8).
pub const MAX_DESKTOP_CHANNELS: u32 = 8;

/// One hardware channel of a physical transmit target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhysicalChannel {
    /// Desktop channel id the hardware channel is mapped to.
    pub channel: u32,
    /// Human-readable device description for the arm indicator and refusals.
    pub label: String,
    /// Whether the channel was opened receive+transmit capable. A
    /// listen-only channel can never be armed or addressed by a row.
    pub transmit: bool,
    /// Whether the channel was opened for CAN FD.
    pub fd: bool,
}

/// Where the transmit engine sends: the virtual demo channels or the real
/// adapter channels of one capture (DEV-DEC-016: physical needs the explicit
/// per-session arm, which covers every transmit-capable channel at once).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TxTarget {
    /// The virtual demo channels [`VIRTUAL_CHANNELS`].
    Virtual,
    /// One or more physical hardware channels with distinct desktop ids.
    Physical {
        /// The assigned hardware channels, in assignment order.
        channels: Vec<PhysicalChannel>,
    },
}

impl TxTarget {
    /// Desktop channel ids that exist for this target (listen-only included).
    #[must_use]
    pub fn channels(&self) -> Vec<u32> {
        match self {
            Self::Virtual => VIRTUAL_CHANNELS.to_vec(),
            Self::Physical { channels } => channels.iter().map(|c| c.channel).collect(),
        }
    }

    /// Desktop channel ids that can transmit once armed.
    #[must_use]
    pub fn transmit_channels(&self) -> Vec<u32> {
        match self {
            Self::Virtual => VIRTUAL_CHANNELS.to_vec(),
            Self::Physical { channels } => channels
                .iter()
                .filter(|c| c.transmit)
                .map(|c| c.channel)
                .collect(),
        }
    }

    /// Whether frames reach a real bus.
    #[must_use]
    pub const fn is_physical(&self) -> bool {
        matches!(self, Self::Physical { .. })
    }

    /// Whether arming can ever succeed for this target (at least one
    /// transmit-capable channel).
    #[must_use]
    pub fn can_arm(&self) -> bool {
        match self {
            Self::Virtual => true,
            Self::Physical { channels } => channels.iter().any(|c| c.transmit),
        }
    }

    /// Short description of the real devices for the arm indicator.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Virtual => "virtual channels".to_owned(),
            Self::Physical { channels } => channels
                .iter()
                .filter(|c| c.transmit)
                .map(|c| format!("CAN {} {}", c.channel + 1, c.label))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// Why a row or step addressing `channel` cannot transmit on this target,
    /// or `None` when the channel can send once armed.
    #[must_use]
    pub fn channel_problem(&self, channel: u32) -> Option<String> {
        match self {
            Self::Virtual => (!VIRTUAL_CHANNELS.contains(&channel)).then(|| {
                format!(
                    "CAN {} does not exist on this capture; choose CAN 1",
                    channel + 1
                )
            }),
            Self::Physical { channels } => match channels.iter().find(|c| c.channel == channel) {
                None => Some(format!(
                    "CAN {} is not assigned to a hardware channel in this capture",
                    channel + 1
                )),
                Some(c) if !c.transmit => Some(format!(
                    "CAN {} ({}) is listen-only; restart the capture with Receive + Transmit \
                     on that channel to send",
                    channel + 1,
                    c.label
                )),
                Some(_) => None,
            },
        }
    }

    /// Why `channel` cannot send CAN FD frames, or `None` if it can.
    #[must_use]
    pub fn fd_problem(&self, channel: u32) -> Option<String> {
        match self {
            Self::Virtual => None,
            Self::Physical { channels } => channels
                .iter()
                .any(|c| c.channel == channel && !c.fd)
                .then(|| {
                    format!(
                        "CAN {} runs as Classic CAN in this measurement; turn off CAN FD",
                        channel + 1
                    )
                }),
        }
    }
}

/// Retained entries of the TX event log.
pub const LOG_LIMIT: usize = 64;
/// Retained per-row status entries; older inactive rows are forgotten first.
pub const STATUS_ROW_LIMIT: usize = 256;
/// Retained job-to-row mappings for completed jobs awaiting confirmations.
const JOB_MAP_LIMIT: usize = 1024;
/// Lateness up to this value is not counted as late (host loop granularity).
pub const LATE_TOLERANCE: Duration = Duration::from_millis(5);
/// Script one-shots admitted per worker pass.
pub const SCRIPT_JOBS: usize = 16;
/// Cyclic messages of all scripts together.
pub const SCRIPT_CYCLIC_JOBS: usize = 64;
/// Maximum scheduler events consumed per collection pass.
const EVENT_BATCH: usize = 256;

/// Identifier of one Send panel row, chosen by the UI.
pub type RowId = u64;

/// When a row transmits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Schedule {
    /// One frame, immediately.
    OneShot,
    /// Periodic frames (REQ-TX-003).
    Cyclic {
        /// Delay before the first frame.
        initial_delay: Duration,
        /// Period between frames; must be non-zero.
        period: Duration,
        /// Number of frames, or unbounded.
        repetitions: Option<u32>,
    },
}

/// What a row transmits.
#[derive(Clone, Debug)]
pub enum RowJob {
    /// A literal frame.
    Frame {
        /// Target virtual channel.
        channel: ChannelId,
        /// Frame to send.
        frame: CanFrame,
        /// Timing.
        schedule: Schedule,
    },
    /// A frame encoded from DBC physical values (REQ-TX-005).
    Dbc {
        /// Target virtual channel.
        channel: ChannelId,
        /// Frame identifier.
        id: CanId,
        /// Frame flags (format, bit-rate switch).
        flags: CanFrameFlags,
        /// Message definition.
        message: Arc<DbcMessage>,
        /// Physical values of the active signals.
        values: Vec<(String, f64)>,
        /// Timing.
        schedule: Schedule,
    },
    /// A prevalidated signal generator; samples are shared without copying.
    Generator {
        /// Immutable DBC-encoded pattern and preview.
        program: CompiledGenerator,
        /// Run timing and cycle count.
        run: GeneratorRun,
    },
}

/// What the worker knows about one Send row: the data a trigger needs to
/// start the row's job without a UI round trip.
#[derive(Clone, Debug)]
pub struct RowDefinition {
    /// Row name shown in notifications.
    pub name: String,
    /// The job the row would start now, or why it cannot start.
    pub job: Result<RowJob, String>,
}

/// Worker-side registry of Send row definitions, keyed by row id.
///
/// The UI replaces it wholesale (at most [`crate::send_model::MAX_ROWS`]
/// entries, so it is bounded by construction); the capture worker only reads
/// one entry at the moment a trigger fires. A row that was deleted is gone,
/// so a trigger referencing it is refused.
///
/// Edits are versioned: the UI bumps the *edit generation* synchronously
/// when a row changes ([`Self::mark_edited`]) and stores the generation it
/// published ([`Self::replace`]). While `published < edit` the registry is
/// [stale](Self::is_stale) and the worker refuses trigger starts instead of
/// sending an old definition.
#[derive(Debug)]
pub struct JobTable<D = RowDefinition> {
    rows: std::sync::Mutex<BTreeMap<RowId, D>>,
    edit_generation: std::sync::atomic::AtomicU64,
    published_generation: std::sync::atomic::AtomicU64,
}

impl<D> Default for JobTable<D> {
    fn default() -> Self {
        Self {
            rows: std::sync::Mutex::default(),
            edit_generation: std::sync::atomic::AtomicU64::new(0),
            published_generation: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl<D: Clone> JobTable<D> {
    /// Records that a row changed; returns the new edit generation.
    pub fn mark_edited(&self) -> u64 {
        self.edit_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    /// Whether an edit has not been published yet.
    #[must_use]
    pub fn is_stale(&self) -> bool {
        self.published_generation
            .load(std::sync::atomic::Ordering::SeqCst)
            < self
                .edit_generation
                .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Replaces the rows with the state of edit generation `generation`
    /// without blocking. Returns `false` (nothing changed) if the worker is
    /// reading right now; the caller retries on the next frame. The previous
    /// map is dropped after the lock is released.
    pub fn replace(&self, rows: BTreeMap<RowId, D>, generation: u64) -> bool {
        let old = match self.rows.try_lock() {
            Ok(mut guard) => std::mem::replace(&mut *guard, rows),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                std::mem::replace(&mut *poisoned.into_inner(), rows)
            }
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        self.published_generation
            .fetch_max(generation, std::sync::atomic::Ordering::SeqCst);
        drop(old);
        true
    }

    /// The current edit generation.
    pub(crate) fn edit_generation(&self) -> u64 {
        self.edit_generation
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Holds the row lock like a reading worker, for tests.
    #[cfg(test)]
    pub(crate) fn hold_lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<RowId, D>> {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The definition of one row (worker side; clones a single entry).
    #[must_use]
    pub fn get(&self, row: RowId) -> Option<D> {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&row)
            .cloned()
    }
}

/// First number of the generator rows; Send rows count up from 1. All numbers
/// fit into the 32 bits of a trigger's job reference.
pub const FIRST_GENERATOR_ROW: RowId = 1 << 31;
/// First number of the generator sequences; the rows end before it.
pub const FIRST_GENERATOR_SEQUENCE: RowId = 3 << 30;

/// What the worker knows about one row or sequence of an Interactive Generator
/// that a trigger uses.
#[derive(Clone, Debug)]
pub struct GeneratorDefinition {
    /// Widget and row name shown in notifications.
    pub name: String,
    /// What a trigger starts and stops.
    pub job: GeneratorJob,
}

/// A start holds what is sent now, or why it cannot start.
#[derive(Clone, Debug)]
pub enum GeneratorJob {
    /// A row.
    Row {
        /// Identity in this measurement, needed to stop it.
        key: Option<MessageKey>,
        /// Start of the row.
        start: Result<Box<StartMessage>, String>,
    },
    /// A sequence.
    Sequence(Result<Box<SequenceDefinition>, String>),
}

/// Jobs a trigger can start or stop.
#[derive(Debug)]
pub struct TriggerJobs {
    /// Rows of the Transmit widget.
    pub rows: JobTable,
    /// Rows and sequences of the Interactive Generators, from
    /// [`FIRST_GENERATOR_ROW`] on.
    pub generators: JobTable<GeneratorDefinition>,
}

impl Default for TriggerJobs {
    fn default() -> Self {
        let generators = JobTable::default();
        // Until the first publish a row is unknown, not deleted.
        generators.mark_edited();
        Self {
            rows: JobTable::default(),
            generators,
        }
    }
}

/// Shared handle to the [`TriggerJobs`].
pub type JobRegistry = std::sync::Arc<TriggerJobs>;

/// A request from the UI thread to the transmit engine.
#[derive(Clone, Debug)]
pub enum TxCommand {
    /// Arms (`true`) or disarms (`false`) transmission. Disarming also stops
    /// every job.
    Arm(bool),
    /// Starts the job of one row. Refused unless armed.
    Start {
        /// Row that owns the job.
        row: RowId,
        /// Job description.
        job: RowJob,
    },
    /// Stops the job of one row.
    Stop(RowId),
    /// Pause a specific generator run (row and scheduler job number).
    PauseGenerator(RowId, u64),
    /// Resume that same run after endpoint authorization.
    ResumeGenerator(RowId, u64),
    /// Control one signal in a specific compiled generator run.
    GeneratorSignal(RowId, u64, usize, SignalAction),
    /// Central stop (REQ-TX-007).
    StopAll,
    /// Atomically replaces the active signal set of a running DBC row.
    SetSignals {
        /// Row.
        row: RowId,
        /// Physical values of the now-active signals.
        values: Vec<(String, f64)>,
    },
    /// Starts a validated sequence (REQ-TX-001/004). Refused unless armed;
    /// every send step uses the scheduler's authorization path.
    SeqStart {
        /// Sequence identity chosen by the UI.
        id: SeqId,
        /// Definition snapshot taken when the user pressed Start.
        def: Box<SequenceDefinition>,
    },
    /// Cancels one running sequence.
    SeqStop(SeqId),
    /// Starts an explicitly confirmed physical CANopen SDO operation.
    CanopenSdo(canopen::SdoRequest),
    /// Explicit physical CANopen NMT command; worker admission required.
    CanopenNmt(nmt::Request),
    /// One explicit UDS request of the Diagnostics panel. Requires worker
    /// admission.
    Uds(Box<uds::Request>),
    /// Keeps the session of one ECU active, or ends that with `None`.
    UdsKeepAlive(Option<(canexus_plugin_uds::Route, UdsFormat)>),
    /// One explicit J1939 request of a widget. Requires worker admission.
    J1939(j1939::Request),
    /// Explicit physical Classic CAN link check. Requires worker admission.
    XcpProbe(xcp::Probe),
    /// Explicit exclusive DAQ allocation with a revision-bound symbol plan.
    XcpDynamic(xcp::Probe, std::sync::Arc<xcp::DynamicPlan>),
    /// Graceful stop bound to the exact active operation.
    XcpEnd(xcp::Probe),
    /// Script frames wait in their own queue; only ends the worker's wait.
    ScriptWake,
    /// Write one calibration value in exactly this measuring session.
    XcpWrite(xcp::Probe, xcp::WriteRequest),
    /// Read or write an array or data block in exactly this session.
    XcpBlock(xcp::Probe, xcp::BlockRequest),
    /// Clear the shown result of a finished XCP session. Sends nothing.
    XcpForget(xcp::Probe),
    /// Measurement-scoped Interactive Generator command, supplied by its widget.
    #[cfg_attr(not(test), allow(dead_code))] // Public integration surface for the renderer PR.
    Interactive(Box<InteractiveRequest>),
}

/// A frame the virtual adapter must emit as a Tx observation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TxEmission {
    /// Request to confirm or fail afterwards.
    pub request: RequestId,
    /// Target channel.
    pub channel: ChannelId,
    /// Frame.
    pub frame: CanFrame,
    /// Scheduler time at which the request was made.
    pub requested_at: Duration,
}

/// Lifecycle of a row's job.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RowState {
    /// Never started in this session.
    #[default]
    Idle,
    /// The job is active.
    Running,
    /// The job sent everything it was asked to.
    Completed,
    /// The job was stopped (row stop, Stop all, disarm, capture stop).
    Stopped,
    /// Start was refused.
    Rejected,
}

/// Counters and state of one row (REQ-TX-003 scheduling status).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowStatus {
    /// Job state.
    pub state: RowState,
    /// Frames requested from the adapter.
    pub requested: u64,
    /// Frames the virtual adapter confirmed.
    pub confirmed: u64,
    /// Requests later than [`LATE_TOLERANCE`].
    pub late: u64,
    /// Requests the adapter failed.
    pub failed: u64,
    /// Cyclic slots skipped after a stall.
    pub missed: u64,
    /// Last error, if any.
    pub error: Option<String>,
    /// Adapter time of the last confirmation.
    pub last_confirmed: Option<Duration>,
}

/// One running job as listed in the Send panel (REQ-TX-007).
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveRow {
    /// Original channel, retained even if the draft row is edited.
    pub channel: u32,
    /// Scheduler job number within the measurement.
    pub id: u64,
    /// The generator retains its phase and owns the row while paused.
    pub paused: bool,
    /// Owning row.
    pub row: RowId,
    /// Job category.
    pub kind: TxJobKind,
    /// Whether this cyclic job is a compiled signal generator.
    pub generator: bool,
    /// Current independently controlled signal states for generator jobs.
    pub signals: Vec<SignalStatus>,
    /// Frames requested so far.
    pub frames_requested: u64,
    /// Time remaining until the next slot (zero when due).
    pub next_due: Duration,
}

/// One TX event for display (REQ-TX-010).
#[derive(Clone, Debug, PartialEq)]
pub struct LogEntry {
    /// Event time in the engine's time base.
    pub at: Duration,
    /// Whether `at` is a request time, a confirmation or a report.
    pub timestamp: TxTimestampKind,
    /// Row concerned, when known.
    pub row: Option<RowId>,
    /// Human readable text.
    pub text: String,
}

/// Aggregate counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Totals {
    /// Frames requested.
    pub requested: u64,
    /// Late requests.
    pub late: u64,
    /// Skipped cyclic slots.
    pub missed_slots: u64,
    /// Failed requests.
    pub failed: u64,
    /// Scheduler events dropped by its bounded queue.
    pub events_dropped: u64,
    /// Requests withdrawn before execution.
    pub cancelled: u64,
    /// Requests awaiting execution or confirmation.
    pub pending: usize,
}

/// Per-sequence status map of a snapshot.
pub type SeqStatusMap = BTreeMap<SeqId, SeqStatus>;

/// Snapshot published to the UI.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TxStatus {
    /// Whether transmission is currently armed.
    pub armed: bool,
    /// The engine was disposed (capture stopped); nothing can start.
    pub disposed: bool,
    /// Per-row state.
    pub rows: BTreeMap<RowId, RowStatus>,
    /// Running jobs.
    pub active: Vec<ActiveRow>,
    /// Most recent events, oldest first.
    pub log: Vec<LogEntry>,
    /// Last command-level message (not tied to one row).
    pub notice: Option<String>,
    /// Aggregate counters.
    pub totals: Totals,
    /// Number of times the worker forced a disarm (hardware fault, bus-off,
    /// disconnect). The panel compares it to drop its own armed flag.
    pub forced_disarms: u32,
    /// Number of arm requests the adapter refused (for example listen-only).
    pub refused_arms: u32,
    /// Per-sequence state (bounded).
    pub sequences: SeqStatusMap,
    /// Most recent sequence events, oldest first.
    pub sequence_log: Vec<SeqLogEntry>,
    /// Physical CANopen operation owned by this transmit session.
    pub(crate) canopen: canopen::SdoStatus,
    pub(crate) nmt: nmt::Status,
    pub(crate) uds: uds::Status,
    pub(crate) j1939: j1939::Status,
    pub(crate) xcp: xcp::Status,
    /// Independent Interactive Generator message state in this measurement.
    pub interactive: Option<InteractiveSnapshot>,
}

impl TxStatus {
    /// Number of running rows and sequences, as listed in the Transmit widget.
    pub(crate) fn transmit_jobs(&self) -> usize {
        let sequences = self.sequences.range(..FIRST_GENERATOR_RUN);
        self.active.len()
            + sequences
                .filter(|(_, sequence)| !sequence.state.is_final())
                .count()
    }
}

/// Immutable DBC job routing needed by the service's update authorization.
struct DbcRun {
    channel: ChannelId,
}

/// One cyclic message of a script and the approval it depends on.
struct ScriptJob {
    owner: ScriptOwner,
    lease: CyclicLease,
}

/// The approval under which a script transmits.
#[derive(Clone, Copy, Debug)]
pub struct ScriptOwner {
    pub client: ClientHandle,
    pub endpoint: TxEndpoint,
    pub channel: ChannelId,
}

struct Running {
    channel: ChannelId,
    job: JobId,
    dbc: Option<DbcRun>,
}

/// The transmit engine. See the module documentation.
pub struct TxEngine {
    scheduler: TxScheduler,
    armed: bool,
    disposed: bool,
    outbox: VecDeque<TxRequest>,
    poll_batch: Vec<TxRequest>,
    interactive: Option<InteractiveRuntime>,
    /// A Stop all ran since [`TxEngine::take_stop_all`].
    stop_all_seen: bool,
    running: HashMap<RowId, Running>,
    job_rows: BTreeMap<JobId, RowId>,
    rows: BTreeMap<RowId, RowStatus>,
    log: VecDeque<LogEntry>,
    notice: Option<String>,
    dirty: bool,
    now: Duration,
    sequences: SequenceHost,
    canopen: canopen::Controller,
    nmt: nmt::Controller,
    uds: uds::Controller,
    j1939: j1939::Controller,
    xcp: xcp::Controller,
    /// Whether the registered channels are physical.
    physical: bool,
    /// The target of this engine, for per-row channel refusals.
    target: TxTarget,
    /// Cyclic messages of scripts; they have no row of the Transmit widget.
    script_jobs: BTreeMap<JobId, ScriptJob>,
    script_sequences: script_sequences::Controller,
    /// Diagnostic requests of scripts.
    script_uds: script_uds::Controller,
    forced_disarms: u32,
    refused_arms: u32,
}

impl Default for TxEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl TxEngine {
    /// Creates a disarmed engine with the virtual channels registered.
    ///
    /// # Panics
    ///
    /// Never in practice: the fixed configuration is valid and the channel
    /// count is below the scheduler's limit.
    #[must_use]
    pub fn new() -> Self {
        Self::with_target(&TxTarget::Virtual)
    }

    /// Creates a disarmed engine for `target`. A physical target registers
    /// its channel as [`TargetKind::Physical`], so the scheduler itself
    /// refuses it unless the engine is armed.
    ///
    /// # Panics
    ///
    /// Never in practice: the configuration is fixed and the channel count
    /// is below the scheduler's limit.
    #[must_use]
    pub fn with_target(target: &TxTarget) -> Self {
        let physical = target.is_physical();
        let kind = if physical {
            TargetKind::Physical
        } else {
            TargetKind::Virtual
        };
        // Listen-only channels are never registered: nothing can address them.
        let channels: Vec<ChannelId> = target
            .transmit_channels()
            .into_iter()
            .map(ChannelId::new)
            .collect();
        let config = TxConfig {
            late_tolerance: LATE_TOLERANCE,
            // Script frames never compete with the rows for the last job.
            max_jobs: TxConfig::default().max_jobs
                + SCRIPT_JOBS
                + SCRIPT_CYCLIC_JOBS
                + script_uds::MAX_REQUESTS
                + script_sequences::JOBS_PER_PASS,
            ..TxConfig::default()
        };
        let mut scheduler = TxScheduler::new(config).expect("fixed scheduler configuration");
        for channel in &channels {
            scheduler
                .register_channel(*channel, kind)
                .expect("fixed transmit channels");
        }
        let mut sequences = SequenceHost::new();
        sequences.set_target(channels.clone(), physical);
        Self {
            scheduler,
            armed: false,
            disposed: false,
            outbox: VecDeque::with_capacity(config.max_pending),
            poll_batch: Vec::with_capacity(config.max_batch),
            interactive: None,
            stop_all_seen: false,
            running: HashMap::new(),
            job_rows: BTreeMap::new(),
            rows: BTreeMap::new(),
            log: VecDeque::new(),
            notice: None,
            dirty: true,
            now: Duration::ZERO,
            sequences,
            canopen: canopen::Controller::default(),
            nmt: nmt::Controller::default(),
            uds: uds::Controller::default(),
            j1939: j1939::Controller::default(),
            xcp: xcp::Controller::default(),
            physical,
            target: target.clone(),
            script_jobs: BTreeMap::new(),
            script_sequences: script_sequences::Controller::default(),
            script_uds: script_uds::Controller::default(),
            forced_disarms: 0,
            refused_arms: 0,
        }
    }

    /// Binds the generator registry once to the capture worker's generation.
    pub fn bind_interactive(&mut self, generation: Generation) {
        if self.interactive.is_none() && !self.disposed {
            self.interactive = Some(InteractiveRuntime::new(generation));
            self.dirty = true;
        }
    }

    /// The service checks exactly these channels before any active operation.
    pub fn interactive_channels(
        &self,
        request: &InteractiveRequest,
    ) -> Result<Vec<u32>, InteractiveError> {
        self.interactive
            .as_ref()
            .ok_or(InteractiveError::Closed)?
            .channels(request)
            .map(|channels| channels.into_iter().map(ChannelId::get).collect())
    }

    /// Exposes a gate refusal in the command result without admitting work.
    pub fn refuse_interactive(&mut self, serial: u64, error: InteractiveError) {
        self.dirty = true;
        if let Some(runtime) = &mut self.interactive {
            runtime.refuse(serial, error);
        } else {
            self.notice = Some(format!("Interactive Generator: {error:?}"));
        }
    }

    fn apply_interactive(&mut self, request: InteractiveRequest, now: Duration) {
        let serial = request.serial;
        let channels = match self.interactive_channels(&request) {
            Ok(channels) => channels,
            Err(error) => {
                self.refuse_interactive(serial, error);
                return;
            }
        };
        let refusal = if !channels.is_empty() && !self.is_armed() {
            Some("Measurement TX is not ready")
        } else {
            None
        };
        if let Some(reason) = refusal {
            self.refuse_interactive(serial, InteractiveError::HostDenied(reason.into()));
            return;
        }
        let auth = TxAuthorization::new(channels.into_iter().map(ChannelId::new))
            .with_allow_physical(self.physical);
        if let Some(runtime) = &mut self.interactive {
            let _ = runtime.apply(&mut self.scheduler, request, &auth, now);
        }
        self.purge_cancelled();
    }

    /// Whether a Stop all ran since the last call.
    pub fn take_stop_all(&mut self) -> bool {
        std::mem::take(&mut self.stop_all_seen)
    }

    /// Starts a generator row for a trigger. The caller has checked readiness
    /// and the approval of the row's channel.
    pub fn start_frame(&mut self, start: StartMessage, now: Duration) -> Result<(), String> {
        self.dirty = true;
        let channel = start.plan.channel();
        let runtime = self.interactive.as_mut().ok_or(InteractiveError::Closed);
        let result = channel.and_then(|channel| {
            let auth = TxAuthorization::new([channel]).with_allow_physical(self.physical);
            runtime?.start_by_trigger(&mut self.scheduler, start, &auth, now)
        });
        self.purge_cancelled();
        result.map_err(|error| match error {
            InteractiveError::Busy(_) => "already running".to_owned(),
            error => describe(&error),
        })
    }

    /// Stops a generator row for a trigger; `false` if it was not running.
    pub fn stop_frame(&mut self, key: MessageKey) -> bool {
        self.dirty = true;
        let stopped = self
            .interactive
            .as_mut()
            .is_some_and(|runtime| runtime.stop_by_trigger(&mut self.scheduler, key));
        self.purge_cancelled();
        stopped
    }

    /// Refuses an arm request that the adapter denied (for example a
    /// listen-only channel); the engine stays disarmed and shows `reason`.
    pub fn refuse_arm(&mut self, reason: &str) {
        self.armed = false;
        self.refused_arms = self.refused_arms.wrapping_add(1);
        self.notice = Some(reason.to_owned());
        self.dirty = true;
    }

    /// Refuses the start of one row without touching the scheduler (the
    /// application service no longer approves transmission on its channel).
    pub fn refuse_row(&mut self, row: RowId, reason: &str) {
        self.dirty = true;
        self.reject(row, reason);
    }

    /// Refuses the start of one sequence with `reason` (see
    /// [`Self::refuse_row`]).
    pub fn refuse_sequence(&mut self, id: SeqId, reason: &str) {
        self.dirty = true;
        self.sequences.refuse_start(id, reason, self.now);
    }

    /// Starts a generator sequence for a trigger, or says why not.
    pub fn start_sequence(
        &mut self,
        number: u32,
        def: Box<SequenceDefinition>,
        now: Duration,
    ) -> Result<(), String> {
        if self.sequences.run_of(number).is_some() {
            return Err("already running".to_owned());
        }
        let id = trigger_run(number);
        self.apply(TxCommand::SeqStart { id, def }, now);
        self.sequences
            .refusal(id)
            .map_or(Ok(()), |reason| Err(reason.to_owned()))
    }

    /// Stops the active run of a generator sequence, whoever started it.
    /// Returns whether there was one.
    pub fn stop_sequence(&mut self, number: u32, now: Duration) -> bool {
        let run = self.sequences.run_of(number);
        if let Some(id) = run {
            self.apply(TxCommand::SeqStop(id), now);
        }
        run.is_some()
    }

    /// Shows a command-level message next to the arm control.
    pub fn note(&mut self, message: &str) {
        self.notice = Some(message.to_owned());
        self.dirty = true;
    }

    /// Disarms because the adapter or worker can no longer transmit
    /// (fault, bus-off, disconnect). Stops every job and tells the panel.
    pub fn force_disarm(&mut self, reason: &str, now: Duration) {
        self.apply(TxCommand::Arm(false), now);
        self.forced_disarms = self.forced_disarms.wrapping_add(1);
        self.notice = Some(reason.to_owned());
        self.dirty = true;
    }

    /// Refresh the actual single-channel capture context, never a UI snapshot.
    pub(crate) fn update_canopen_context(&mut self, context: canopen::Context) {
        self.canopen.update_context(context);
    }

    /// Evidence of the SDO channel in a multi-channel capture. `delivered` is
    /// the worker's own sequence, never a relay number.
    pub(crate) fn update_canopen_relay(
        &mut self,
        context: canopen::Context,
        delivered: Option<u64>,
    ) {
        self.canopen.update_relay(context, delivered);
    }

    /// Whether a pending/active read needs fresh hardware and loss counters.
    pub(crate) fn canopen_busy(&self) -> bool {
        self.canopen.busy()
    }

    pub(crate) fn canopen_status(&self) -> canopen::SdoStatus {
        self.canopen.snapshot()
    }

    pub(crate) fn refuse_canopen(&mut self, reason: &str) {
        self.canopen.reject(reason, &mut self.scheduler);
        self.purge_cancelled();
        self.collect_events();
    }

    pub(crate) fn nmt_status(&self) -> &nmt::Status {
        self.nmt.status()
    }

    pub(crate) fn refuse_nmt(&mut self, request: nmt::Request, reason: &str) {
        self.nmt.refuse(request, reason);
        self.dirty = true;
    }

    pub(crate) fn cancel_nmt(&mut self, reason: &str) {
        self.nmt.cancel(&mut self.scheduler, reason);
        self.purge_cancelled();
        self.collect_events();
        self.dirty = true;
    }

    pub(crate) fn invalidate_nmt(&mut self, reason: &str) {
        self.nmt.reject(reason);
        self.dirty = true;
    }

    /// Called only by the capture worker after exact service authorization.
    pub(crate) fn begin_nmt(
        &mut self,
        request: nmt::Request,
        source: canexus_core::SourceId,
        now: Duration,
    ) {
        self.dirty = true;
        self.now = self.now.max(now);
        if self.nmt.status().busy() {
            return;
        }
        let problem = if !self.is_armed() || !self.physical {
            Some("Physical measurement TX is not ready".into())
        } else {
            self.target.channel_problem(request.channel.get())
        };
        if let Some(reason) = problem {
            self.refuse_nmt(request, &reason);
            return;
        }
        if let Err(reason) = self
            .nmt
            .begin(request, source, &mut self.scheduler, self.now)
        {
            self.refuse_nmt(request, &reason);
        }
        self.collect_events();
    }

    pub(crate) fn uds_status(&self) -> &uds::Status {
        self.uds.status()
    }

    pub(crate) fn refuse_uds(&mut self, ticket: u64, reason: &str) {
        self.uds.refuse(ticket, reason);
    }

    /// Ends the running request and the kept session.
    pub(crate) fn cancel_uds(&mut self, reason: &str) {
        self.uds.cancel(&mut self.scheduler, reason, self.now);
        self.purge_cancelled();
        self.collect_events();
    }

    pub(crate) fn end_uds_keep_alive(&mut self, reason: &str) {
        self.uds.end_keep_alive(&mut self.scheduler, reason);
        self.purge_cancelled();
        self.collect_events();
    }

    fn diagnostic_problem(&self, channel: ChannelId, fd: bool) -> Option<String> {
        if self.is_armed() {
            let problem = self.target.channel_problem(channel.get());
            problem.or_else(|| self.target.fd_problem(channel.get()).filter(|_| fd))
        } else {
            Some("Transmission is not active in this measurement".into())
        }
    }

    /// Called only by the capture worker after service authorization.
    pub(crate) fn begin_uds(&mut self, request: uds::Request, now: Duration) {
        self.now = self.now.max(now);
        match self.diagnostic_problem(request.route.channel, request.format.is_fd()) {
            Some(reason) => self.uds.refuse(request.ticket, &reason),
            None if self.script_uds.uses(request.route) => self
                .uds
                .refuse(request.ticket, "A script waits for an answer of this ECU"),
            None => self.uds.begin(request, self.now),
        }
    }

    /// Called only by the capture worker after service authorization.
    pub(crate) fn keep_uds_session(
        &mut self,
        route: canexus_plugin_uds::Route,
        format: UdsFormat,
        now: Duration,
    ) {
        self.now = self.now.max(now);
        let problem = self.diagnostic_problem(route.channel, format.is_fd());
        self.uds
            .keep_alive(Some((route, format)), &mut self.scheduler, self.now);
        if let Some(reason) = problem {
            self.end_uds_keep_alive(&reason);
        }
    }

    pub(crate) fn j1939_status(&self) -> &j1939::Status {
        self.j1939.status()
    }

    pub(crate) fn refuse_j1939(&mut self, ticket: u64, reason: &str) {
        self.j1939.refuse(ticket, reason);
    }

    pub(crate) fn cancel_j1939(&mut self, reason: &str) {
        self.j1939.cancel(&mut self.scheduler, reason);
        self.purge_cancelled();
        self.collect_events();
    }

    /// Called only by the capture worker after service authorization.
    pub(crate) fn begin_j1939(&mut self, request: j1939::Request, now: Duration) {
        self.now = self.now.max(now);
        let source = request.request.source;
        let used = self
            .interactive
            .as_ref()
            .is_some_and(|runtime| runtime.address_in_use(request.channel, source));
        let problem = self
            .diagnostic_problem(request.channel, false)
            .or_else(|| used.then(|| format!("Another node uses the own address 0x{source:02X}")));
        match problem {
            Some(reason) => self.j1939.refuse(request.ticket, &reason),
            None => self.j1939.begin(request),
        }
    }

    /// Whether transmission is currently armed (the check a manual Start and
    /// a trigger-initiated start both rely on).
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.armed && !self.disposed
    }

    /// Authoritative request validity for the adapter queue. Arm state is
    /// checked independently of the scheduler's bounded notification log.
    #[must_use]
    pub fn may_dispatch(&self, request: RequestId) -> bool {
        // A revoked ELF ends the XCP session, not the frames of other senders.
        self.is_armed()
            && (self.xcp.current() || !self.xcp.owns(request))
            && self.scheduler.is_request_pending(request)
    }

    /// Whether the row currently has a running job.
    #[must_use]
    pub fn is_running(&self, row: RowId) -> bool {
        self.running.contains_key(&row)
    }

    /// Last start error of the row, if its start was refused.
    #[must_use]
    pub fn row_error(&self, row: RowId) -> Option<String> {
        self.rows.get(&row).and_then(|status| status.error.clone())
    }

    /// Whether the status changed since the last [`Self::take_dirty`].
    pub fn take_dirty(&mut self) -> bool {
        let engine = std::mem::take(&mut self.dirty);
        let sequences = self.sequences.take_dirty();
        let canopen = self.canopen.take_dirty();
        let uds = self.uds.take_dirty();
        let j1939 = self.j1939.take_dirty();
        engine || sequences || canopen || uds || j1939
    }

    /// Whether the sequence currently executes.
    #[cfg(test)]
    #[must_use]
    pub fn is_sequence_running(&self, id: SeqId) -> bool {
        self.sequences.is_running(id)
    }

    /// Feeds delivered frames to sequences that wait for a condition. Frames
    /// are never evaluated while disarmed or after dispose (no runner exists).
    pub fn feed_frames(&mut self, frames: &[Observed<CanFrame>], now: Duration) {
        if self.disposed {
            return;
        }
        self.now = self.now.max(now);
        let armed = self.is_armed();
        self.canopen
            .observe(frames, &mut self.scheduler, armed, self.now);
        if let Err(reason) = self.xcp.observe(frames) {
            self.cancel_probe(reason);
        }
        if let Some(runtime) = &mut self.interactive {
            let mut stopped = false;
            for frame in frames.iter().filter(|f| f.direction == EventDirection::Rx) {
                stopped |=
                    runtime.observe_received(&mut self.scheduler, frame.channel, frame.value.id());
            }
            // Before the sequences see the frames, which may continue them.
            stopped |= self.sequences.stop_conflicts(
                |channel, address| runtime.address_in_use(channel, address),
                self.now,
                &mut self.scheduler,
            );
            if stopped {
                self.dirty = true;
                self.purge_cancelled();
            }
        }
        self.uds.observe(frames, &mut self.scheduler, self.now);
        self.script_uds
            .observe(frames, &mut self.scheduler, self.now);
        self.script_sequences
            .observe(frames, &mut self.scheduler, self.physical, self.now);
        self.j1939.observe(frames, self.now);
        self.sequences
            .on_frames(frames, self.now, &mut self.scheduler);
        self.collect_events();
    }

    /// Applies one UI command at engine time `now`.
    pub fn apply(&mut self, command: TxCommand, now: Duration) {
        if matches!(command, TxCommand::ScriptWake) {
            return;
        }
        self.dirty = true;
        self.now = self.now.max(now);
        match command {
            TxCommand::ScriptWake => {}
            TxCommand::XcpEnd(probe) => self.xcp.end(probe),
            TxCommand::XcpForget(probe) => self.xcp.forget(probe),
            TxCommand::XcpWrite(probe, request) => self.write_xcp(probe, request),
            TxCommand::XcpBlock(probe, request) => self.transfer_xcp(probe, request),
            TxCommand::XcpProbe(probe) | TxCommand::XcpDynamic(probe, _) => {
                self.refuse_probe(probe, "XCP requires capture-worker authorization")
            }
            TxCommand::Arm(true) => {
                if self.disposed {
                    self.notice = Some("Capture stopped; start a new capture to transmit".into());
                } else {
                    self.armed = true;
                    self.notice = None;
                }
            }
            TxCommand::Arm(false) => {
                self.armed = false;
                self.stop_every_job();
            }
            TxCommand::StopAll => {
                self.stop_all_seen = true;
                self.stop_every_job();
            }
            TxCommand::Stop(row) => self.stop_row(row),
            TxCommand::PauseGenerator(row, id) => self.set_generator_paused(row, id, true),
            TxCommand::ResumeGenerator(row, id) => self.set_generator_paused(row, id, false),
            TxCommand::GeneratorSignal(row, id, index, action) => {
                self.control_generator_signal(row, id, index, action)
            }
            TxCommand::Start { row, job } => self.start(row, job, now),
            TxCommand::SetSignals { row, values } => self.set_signals(row, values),
            TxCommand::Interactive(request) => self.apply_interactive(*request, self.now),
            TxCommand::SeqStart { id, def } => {
                let armed = self.is_armed();
                // A step on a listen-only or unassigned hardware channel
                // refuses the whole sequence before it sends anything.
                let problem = if self.physical {
                    def.steps().iter().find_map(|step| match step {
                        SequenceStep::Send { channel, .. } => {
                            self.target.channel_problem(channel.get())
                        }
                        _ => None,
                    })
                } else {
                    None
                };
                let problem = problem.or_else(|| {
                    // Without a measurement nobody knows the other nodes.
                    address_conflict(&def, |channel, address| {
                        self.interactive
                            .as_ref()
                            .is_none_or(|runtime| runtime.address_in_use(channel, address))
                    })
                });
                match problem {
                    Some(reason) if armed => self.sequences.refuse_start(id, &reason, self.now),
                    _ => self
                        .sequences
                        .start(id, *def, armed, &mut self.scheduler, self.now),
                }
            }
            TxCommand::SeqStop(id) => self.sequences.stop(id, self.now, &mut self.scheduler),
            TxCommand::CanopenNmt(request) => {
                self.refuse_nmt(request, "NMT requires capture-worker authorization");
            }
            TxCommand::Uds(request) => {
                self.refuse_uds(request.ticket, "UDS requires capture-worker authorization");
            }
            TxCommand::J1939(request) => {
                self.refuse_j1939(
                    request.ticket,
                    "J1939 requests require capture-worker authorization",
                );
            }
            TxCommand::UdsKeepAlive(_) => {
                self.uds.keep_alive(None, &mut self.scheduler, self.now);
            }
            TxCommand::CanopenSdo(request) => {
                let armed = self.is_armed() && self.physical;
                if let Err(reason) = self.canopen.begin(request, armed, self.now) {
                    self.note(&reason);
                }
            }
        }
        self.collect_events();
    }

    /// Polls the scheduler and returns up to `budget` frames to emit now.
    ///
    /// Requests beyond the budget stay queued in the outbox and are dropped
    /// if their job is stopped first (`drain_cancelled`).
    pub fn step(&mut self, now: Duration, budget: usize) -> Vec<TxEmission> {
        if self.disposed {
            return Vec::new();
        }
        self.now = self.now.max(now);
        self.sequences.on_time(self.now, &mut self.scheduler);
        self.script_sequences
            .tick(&mut self.scheduler, self.physical, self.now);
        let armed = self.is_armed();
        self.tick_probe();
        self.canopen.tick(&mut self.scheduler, armed, self.now);
        self.uds.tick(&mut self.scheduler, self.physical, self.now);
        self.script_uds
            .tick(&mut self.scheduler, self.physical, self.now);
        self.j1939
            .tick(&mut self.scheduler, self.physical, self.now);
        if let Err(error) = self.scheduler.poll_into(now, &mut self.poll_batch) {
            self.notice = Some(format!("Scheduler: {error:?}"));
        }
        self.outbox.extend(self.poll_batch.drain(..));
        if let Err(error) = self.scheduler.expire_pending(now) {
            self.notice = Some(format!("Scheduler: {error:?}"));
        }
        self.purge_cancelled();
        let count = budget.min(self.outbox.len());
        let mut emissions = Vec::with_capacity(count);
        for request in self.outbox.drain(..count) {
            if self.xcp.dispatch(&request)
                && self
                    .canopen
                    .dispatch(&request, &mut self.scheduler, armed, self.now)
            {
                emissions.push(TxEmission {
                    request: request.request,
                    channel: request.channel,
                    frame: request.frame,
                    requested_at: request.requested_at,
                });
            }
        }
        self.collect_events();
        emissions
    }

    /// Reports that the virtual adapter emitted the frame at adapter time `at`.
    pub fn confirm(&mut self, request: RequestId, at: Duration) {
        // An XCP request to the simulated ECU of the virtual bus.
        if self.xcp.report(request) {
            if self
                .scheduler
                .confirm(request, at, TimestampOrigin::Synthetic)
                .is_err()
            {
                self.cancel_probe("Stale adapter report");
            }
            self.collect_events();
            return;
        }
        self.confirm_with(request, at, TimestampOrigin::Synthetic);
    }

    /// Reports that a real driver accepted the frame at host time `at`. The
    /// bus-level result is the Tx-direction echo delivered by the capture
    /// path with a hardware timestamp; no second Tx event is synthesized.
    pub fn confirm_host(&mut self, request: RequestId, at: Duration) {
        if !self.xcp.current() {
            let own = self.xcp.owns(request);
            self.cancel_probe("ELF binding revoked before TX confirmation");
            if own {
                return;
            }
        }
        if self.xcp.report(request) {
            if self
                .scheduler
                .confirm(request, at, TimestampOrigin::Host)
                .is_err()
            {
                self.cancel_probe("Stale adapter report");
            }
            self.collect_events();
            return;
        }
        let armed = self.is_armed();
        if self
            .canopen
            .report(request, Ok(()), &mut self.scheduler, armed, at)
        {
            self.collect_events();
        } else {
            self.confirm_with(request, at, TimestampOrigin::Host);
        }
    }

    fn confirm_with(&mut self, request: RequestId, at: Duration, origin: TimestampOrigin) {
        if let Err(error) = self.scheduler.confirm(request, at, origin) {
            self.notice = Some(format!("Confirmation refused: {error:?}"));
        }
        self.collect_events();
    }

    /// Reports that the adapter could not emit the frame.
    pub fn fail(&mut self, request: RequestId, error: TxFailure) {
        if self.xcp.report(request) {
            self.cancel_probe("Adapter rejected XCP request");
            self.collect_events();
            return;
        }
        let armed = self.is_armed();
        if self
            .canopen
            .report(request, Err(error), &mut self.scheduler, armed, self.now)
        {
            self.collect_events();
            return;
        }
        if let Err(error) = self.scheduler.fail(request, error) {
            self.notice = Some(format!("Failure report refused: {error:?}"));
        }
        self.collect_events();
    }

    /// Time at which the engine next needs [`Self::step`], if any.
    #[must_use]
    pub fn next_wake(&self) -> Option<Duration> {
        if self.disposed {
            None
        } else if self.outbox.is_empty() {
            let uds = self.uds.next_wake(self.now);
            let script_uds = (!self.script_uds.is_empty()).then(|| self.now + uds::PASS);
            let j1939 = self.j1939.next_wake(self.now);
            [
                self.scheduler.next_due(),
                self.sequences.next_due(),
                uds,
                script_uds,
                self.script_sequences.next_due(self.now),
                j1939,
            ]
            .into_iter()
            .flatten()
            .min()
        } else {
            Some(Duration::ZERO)
        }
    }

    /// Stops and disposes every job and refuses further starts (REQ-TX-009).
    pub fn dispose(&mut self, reason: DisposeReason) {
        self.cancel_probe("Capture ended");
        self.nmt.cancel(
            &mut self.scheduler,
            "Capture stopped before NMT confirmation",
        );
        self.canopen.cancel(&mut self.scheduler);
        self.uds
            .cancel(&mut self.scheduler, "Measurement stopped", self.now);
        self.j1939
            .cancel(&mut self.scheduler, "Measurement stopped");
        self.sequences.stop_all(self.now, &mut self.scheduler);
        if let Some(runtime) = &mut self.interactive {
            runtime.close(&mut self.scheduler);
        }
        self.scheduler.dispose(reason);
        self.script_jobs.clear();
        self.script_uds.withdraw(&mut self.scheduler, |_| false);
        self.script_sequences
            .withdraw(&mut self.scheduler, self.now, |_| false);
        self.armed = false;
        self.disposed = true;
        self.dirty = true;
        self.purge_cancelled();
        self.outbox.clear();
        self.running.clear();
        for status in self.rows.values_mut() {
            if status.state == RowState::Running {
                status.state = RowState::Stopped;
            }
        }
        self.collect_events();
    }

    /// Builds the snapshot for the UI.
    #[must_use]
    pub fn snapshot(&self) -> TxStatus {
        let stats = self.scheduler.stats();
        let active = self
            .scheduler
            .active_jobs()
            .into_iter()
            .filter_map(|job| {
                let row = *self.job_rows.get(&job.id)?;
                Some(ActiveRow {
                    channel: job.channels.first()?.get(),
                    id: job.id.get(),
                    paused: self.scheduler.is_generator_paused(job.id),
                    row,
                    kind: job.kind,
                    generator: self.scheduler.is_generator(job.id),
                    signals: if self.scheduler.is_generator(job.id) {
                        self.scheduler.generator_signals(job.id)
                    } else {
                        Vec::new()
                    },
                    frames_requested: job.frames_requested,
                    next_due: job.next_due.saturating_sub(self.now),
                })
            })
            .collect();
        TxStatus {
            armed: self.armed,
            disposed: self.disposed,
            rows: self.rows.clone(),
            active,
            log: self.log.iter().cloned().collect(),
            notice: self.notice.clone(),
            totals: Totals {
                requested: stats.requested,
                late: stats.late,
                missed_slots: stats.missed_slots,
                failed: self.rows.values().map(|row| row.failed).sum(),
                events_dropped: stats.events_dropped,
                cancelled: stats.cancelled,
                pending: self.scheduler.pending_requests(),
            },
            forced_disarms: self.forced_disarms,
            refused_arms: self.refused_arms,
            sequences: self.sequences.status(),
            sequence_log: self.sequences.log(),
            canopen: self.canopen.snapshot(),
            xcp: self.xcp.snapshot(),
            nmt: self.nmt.status().clone(),
            uds: self.uds.status().clone(),
            j1939: self.j1939.status().clone(),
            interactive: self
                .interactive
                .as_ref()
                .map(|runtime| runtime.snapshot(&self.scheduler)),
        }
    }

    fn start(&mut self, row: RowId, job: RowJob, now: Duration) {
        if self.disposed {
            self.reject(row, "Capture stopped; start a new capture to transmit");
            return;
        }
        if !self.armed {
            self.reject(row, "Transmission is not armed");
            return;
        }
        if self.running.contains_key(&row) {
            self.status_mut(row).error = Some("Already running; stop it first".into());
            return;
        }
        let channel = job_channel(&job);
        if self.physical {
            if let Some(reason) = self.target.channel_problem(channel.get()) {
                self.reject(row, &reason);
                return;
            }
        }
        let auth = TxAuthorization::new([channel]).with_allow_physical(self.physical);
        let admitted = match job {
            RowJob::Generator { program, run } => self
                .scheduler
                .start_generator(program, run, &auth, now)
                .map(|job| (job, None))
                .map_err(|error| format!("Generator start refused: {error:?}")),
            job => build_spec(job).and_then(|(spec, dbc)| {
                self.scheduler
                    .start(spec, &auth, now)
                    .map(|job| (job, dbc))
                    .map_err(|error| format!("Start refused: {error:?}"))
            }),
        };
        match admitted {
            Ok((job, dbc)) => {
                self.bind(row, job, channel, dbc);
                let status = self.status_mut(row);
                *status = RowStatus {
                    state: RowState::Running,
                    ..RowStatus::default()
                };
            }
            Err(error) => self.reject(row, &error),
        }
    }

    /// Starts one frame of an approved script as an ordinary one-shot job
    /// without a Send row. The caller checked the script's approval.
    ///
    /// # Errors
    ///
    /// A readable refusal; nothing was started.
    pub fn send_script(
        &mut self,
        channel: ChannelId,
        frame: CanFrame,
        now: Duration,
    ) -> Result<(), String> {
        self.start_script(channel, frame, TxJobSpec::OneShot { channel, frame }, now)?;
        Ok(())
    }

    /// Starts a cyclic message of an approved script. The caller checked the
    /// approval and repeats that in [`Self::reconcile_scripts`].
    ///
    /// # Errors
    ///
    /// A readable refusal; the script sees the state "refused".
    pub fn start_script_cyclic(
        &mut self,
        owner: ScriptOwner,
        cyclic: ScriptCyclic,
        now: Duration,
    ) -> Result<(), String> {
        let spec = TxJobSpec::Cyclic {
            channel: owner.channel,
            frame: cyclic.frame,
            initial_delay: cyclic.initial_delay,
            period: cyclic.period,
            repetitions: cyclic.repetitions,
        };
        let started = if self.script_jobs.len() < SCRIPT_CYCLIC_JOBS {
            self.start_script(owner.channel, cyclic.frame, spec, now)
        } else {
            Err(format!(
                "all scripts together already send {SCRIPT_CYCLIC_JOBS} cyclic messages"
            ))
        };
        match started {
            Ok(job) => {
                cyclic.lease.running();
                let lease = cyclic.lease;
                self.script_jobs.insert(job, ScriptJob { owner, lease });
                Ok(())
            }
            Err(reason) => {
                cyclic.lease.refused();
                Err(reason)
            }
        }
    }

    /// Starts a sequence of an approved script. The script gets every result,
    /// also a refusal, through the sequence itself.
    pub(crate) fn begin_script_sequence(
        &mut self,
        owner: ScriptOwner,
        sequence: ScriptSequence,
        now: Duration,
    ) {
        self.now = self.now.max(now);
        let channel = owner.channel.get();
        let fd = sequence.definition.steps().iter().any(|step| {
            matches!(step, SequenceStep::Send { frame, .. }
                if frame.flags().format == CanFormat::Fd)
        });
        let problem = (!self.is_armed())
            .then(|| "transmission is not ready".into())
            .or_else(|| self.target.channel_problem(channel))
            .or_else(|| self.target.fd_problem(channel).filter(|_| fd));
        if let Some(reason) = problem {
            sequence.lease.end(SequenceEnd::Failed(reason));
            return;
        }
        self.dirty = true;
        self.script_sequences.begin(owner, sequence);
    }

    /// Begins a reading diagnostic request of an approved script. The script
    /// gets every result, also a refusal, through the request itself.
    pub(crate) fn begin_script_uds(
        &mut self,
        owner: ScriptOwner,
        request: ScriptUds,
        now: Duration,
    ) {
        self.now = self.now.max(now);
        let route = canexus_plugin_uds::Route {
            channel: owner.channel,
            request: request.request_id,
            response: request.response_id,
        };
        let problem = self
            .diagnostic_problem(owner.channel, request.fd)
            .or_else(|| {
                (self.uds.uses(route) || self.script_uds.uses(route))
                    .then(|| "Another request to this ECU is still running".into())
            });
        match problem {
            Some(reason) => request.reply.fail(reason),
            None => self.script_uds.begin(owner, route, request, self.now),
        }
    }

    fn start_script(
        &mut self,
        channel: ChannelId,
        frame: CanFrame,
        spec: TxJobSpec,
        now: Duration,
    ) -> Result<JobId, String> {
        self.now = self.now.max(now);
        if !self.is_armed() {
            return Err("transmission is not ready".into());
        }
        let fd = frame.flags().format == CanFormat::Fd;
        let problem = self.target.channel_problem(channel.get());
        if let Some(reason) =
            problem.or_else(|| self.target.fd_problem(channel.get()).filter(|_| fd))
        {
            return Err(reason);
        }
        let auth = TxAuthorization::new([channel]).with_allow_physical(self.physical);
        let job = self
            .scheduler
            .start(spec, &auth, now)
            .map_err(|error| format!("{error:?}"))?;
        self.dirty = true;
        self.collect_events();
        Ok(job)
    }

    /// Whether scripts have cyclic messages here.
    #[must_use]
    pub fn has_script_jobs(&self) -> bool {
        !self.script_jobs.is_empty()
            || !self.script_uds.is_empty()
            || !self.script_sequences.is_empty()
    }

    /// Applies new payloads and stop requests of scripts, and withdraws every
    /// cyclic message whose script ended or lost its approval. Runs once per
    /// worker pass before frames are taken from the scheduler.
    pub fn reconcile_scripts(&mut self, approved: impl Fn(ScriptOwner) -> bool, now: Duration) {
        self.now = self.now.max(now);
        let mut withdrawn = self.script_uds.withdraw(&mut self.scheduler, &approved);
        withdrawn |= self
            .script_sequences
            .withdraw(&mut self.scheduler, self.now, &approved);
        for (job, entry) in std::mem::take(&mut self.script_jobs) {
            if !self.scheduler.has_job_work(job) {
                entry.lease.finished();
                self.dirty = true;
            } else if entry.lease.stop_requested() || !approved(entry.owner) {
                self.scheduler.withdraw_job(job);
                withdrawn = true;
            } else {
                if let Some(frame) = entry.lease.take_update() {
                    if let Err(error) = self.scheduler.update_frame(job, frame, self.now) {
                        // The last frame of a counted message is already out.
                        if !matches!(error, FrameUpdateError::UnknownJob(_)) {
                            self.note(&format!("Script message not changed: {error:?}"));
                        }
                    }
                }
                self.script_jobs.insert(job, entry);
            }
        }
        if withdrawn {
            self.dirty = true;
            self.purge_cancelled();
            self.collect_events();
        }
    }

    fn bind(&mut self, row: RowId, job: JobId, channel: ChannelId, dbc: Option<DbcRun>) {
        self.running.insert(row, Running { job, channel, dbc });
        self.job_rows.insert(job, row);
        // Forget the oldest mappings of jobs that are no longer running.
        while self.job_rows.len() > JOB_MAP_LIMIT {
            let stale = self.job_rows.iter().find_map(|(job, row)| {
                (self.running.get(row).map(|r| r.job) != Some(*job)
                    && !self.scheduler.has_job_work(*job))
                .then_some(*job)
            });
            match stale {
                Some(job) => {
                    self.job_rows.remove(&job);
                }
                None => break,
            }
        }
    }

    fn reject(&mut self, row: RowId, message: &str) {
        let status = self.status_mut(row);
        status.state = RowState::Rejected;
        status.error = Some(message.to_owned());
        self.push_log(
            self.now,
            TxTimestampKind::Report,
            Some(row),
            format!("rejected: {message}"),
        );
    }

    /// Resolve the original generator endpoint, ignoring stale UI commands.
    pub fn generator_channel(&self, row: RowId, id: u64) -> Option<ChannelId> {
        self.running
            .get(&row)
            .filter(|run| run.job.get() == id && self.scheduler.is_generator(run.job))
            .map(|run| run.channel)
    }

    fn set_generator_paused(&mut self, row: RowId, id: u64, paused: bool) {
        let Some(channel) = self.generator_channel(row, id) else {
            return;
        };
        let job = self.running[&row].job;
        if self.scheduler.is_generator_paused(job) == paused {
            return;
        }
        let result = if paused {
            self.scheduler.pause_generator(job, self.now)
        } else {
            if !self.is_armed() {
                self.note("Generator resume requires a ready TX channel");
                return;
            }
            if let Some(reason) = self.target.channel_problem(channel.get()) {
                self.note(&reason);
                return;
            }
            let auth = TxAuthorization::new([channel]).with_allow_physical(self.physical);
            self.scheduler.resume_generator(job, &auth, self.now)
        };
        let message = match result {
            Ok(()) if paused => {
                self.purge_cancelled();
                format!("generator #{id} paused")
            }
            Ok(()) => format!("generator #{id} resumed"),
            Err(error) => {
                let message = format!("generator #{id} command refused: {error:?}");
                self.status_mut(row).error = Some(message.clone());
                message
            }
        };
        self.push_log(self.now, TxTimestampKind::Report, Some(row), message);
    }

    fn control_generator_signal(
        &mut self,
        row: RowId,
        id: u64,
        index: usize,
        action: SignalAction,
    ) {
        let Some(channel) = self.generator_channel(row, id) else {
            return;
        };
        let job = self.running[&row].job;
        if matches!(action, SignalAction::Start | SignalAction::Resume) && !self.is_armed() {
            self.note("Generator signal start requires a ready TX channel");
            return;
        }
        if matches!(action, SignalAction::Start | SignalAction::Resume) {
            if let Some(reason) = self.target.channel_problem(channel.get()) {
                self.note(&reason);
                return;
            }
        }
        let auth = TxAuthorization::new([channel]).with_allow_physical(self.physical);
        let result = self
            .scheduler
            .control_signal(job, index, action, &auth, self.now);
        self.purge_cancelled();
        if let Err(error) = result {
            self.status_mut(row).error =
                Some(format!("Generator signal command refused: {error:?}"));
        }
        self.dirty = true;
    }

    fn stop_row(&mut self, row: RowId) {
        let active = self.running.remove(&row).is_some();
        // Completed one-shots may still have outstanding adapter requests.
        // Withdraw every job belonging to the row, not just its outbox.
        let mut withdrawn = false;
        for (job, owner) in &self.job_rows {
            if *owner == row {
                withdrawn |= self.scheduler.withdraw_job(*job);
            }
        }
        if active || withdrawn {
            self.status_mut(row).state = RowState::Stopped;
            self.purge_cancelled();
        }
    }

    fn stop_every_job(&mut self) {
        self.cancel_probe("XCP stopped or disarmed");
        self.nmt
            .cancel(&mut self.scheduler, "NMT cancelled by Stop all or disarm");
        self.canopen.cancel(&mut self.scheduler);
        self.uds
            .cancel(&mut self.scheduler, "Stopped by the user", self.now);
        self.script_uds.withdraw(&mut self.scheduler, |_| false);
        self.script_sequences
            .withdraw(&mut self.scheduler, self.now, |_| false);
        self.j1939
            .cancel(&mut self.scheduler, "Stopped by the user");
        // Sequences first, so none can start another send after the stop.
        self.sequences.stop_all(self.now, &mut self.scheduler);
        let affected: Vec<RowId> = self
            .job_rows
            .iter()
            .filter(|(job, _)| self.scheduler.has_job_work(**job))
            .map(|(_, row)| *row)
            .collect();
        if let Some(runtime) = &mut self.interactive {
            runtime.mark_central_stop(&self.scheduler);
        }
        self.scheduler.stop_all();
        self.script_jobs.clear();
        for row in affected {
            self.status_mut(row).state = RowState::Stopped;
        }
        self.running.clear();
        self.purge_cancelled();
    }

    /// Desktop channel of a running DBC row, if the row is DBC driven.
    #[must_use]
    pub fn dbc_row_channel(&self, row: RowId) -> Option<u32> {
        self.running
            .get(&row)
            .and_then(|running| running.dbc.as_ref())
            .map(|dbc| dbc.channel.get())
    }

    fn set_signals(&mut self, row: RowId, values: Vec<(String, f64)>) {
        let Some(running) = self.running.get(&row) else {
            return;
        };
        let job = running.job;
        if running.dbc.is_none() {
            self.status_mut(row).error = Some("Row is not DBC driven".into());
            return;
        }
        let failure = self
            .scheduler
            .replace_signals(job, values)
            .err()
            .map(|error| format!("{error:?}"));
        self.status_mut(row).error = failure;
    }

    fn purge_cancelled(&mut self) {
        // A bounded notification queue may have dropped cancellation IDs.
        // Consult the authoritative pending set even in that case.
        self.scheduler.drain_cancelled();
        self.outbox
            .retain(|request| self.scheduler.is_request_pending(request.request));
    }

    fn status_mut(&mut self, row: RowId) -> &mut RowStatus {
        self.dirty = true;
        if !self.rows.contains_key(&row) {
            while self.rows.len() >= STATUS_ROW_LIMIT {
                let stale = self
                    .rows
                    .keys()
                    .copied()
                    .find(|key| !self.running.contains_key(key));
                match stale {
                    Some(key) => {
                        self.rows.remove(&key);
                    }
                    None => break,
                }
            }
        }
        self.rows.entry(row).or_default()
    }

    fn push_log(
        &mut self,
        at: Duration,
        timestamp: TxTimestampKind,
        row: Option<RowId>,
        text: String,
    ) {
        if self.log.len() >= LOG_LIMIT {
            self.log.pop_front();
        }
        self.log.push_back(LogEntry {
            at,
            timestamp,
            row,
            text,
        });
        self.dirty = true;
    }

    fn collect_events(&mut self) {
        loop {
            let events = self.scheduler.drain_events(EVENT_BATCH);
            if events.is_empty() {
                break;
            }
            for event in events {
                self.nmt.event(&event);
                self.uds.event(&event, &mut self.scheduler, self.now);
                self.script_uds.event(&event, self.now);
                self.j1939.event(&event);
                if let Some(runtime) = &mut self.interactive {
                    runtime.observe(&event, LATE_TOLERANCE);
                }
                self.handle_event(&event);
            }
        }
        self.nmt.reconcile(&self.scheduler);
        self.uds.reconcile(&mut self.scheduler, self.now);
        self.script_uds.reconcile(&mut self.scheduler);
        self.j1939.reconcile(&self.scheduler);
        if let Some(runtime) = &mut self.interactive {
            runtime.reconcile(&self.scheduler);
        }
    }

    fn handle_event(&mut self, event: &TxEvent) {
        let row_of = |engine: &Self, job: JobId| engine.job_rows.get(&job).copied();
        let (at, stamp) = (event.at, event.timestamp);
        match &event.kind {
            TxEventKind::Requested {
                job,
                channel,
                late,
                request,
                generator_slot,
                ..
            } => {
                let row = row_of(self, *job);
                if let Some(row) = row {
                    let status = self.status_mut(row);
                    status.requested += 1;
                    if *late > LATE_TOLERANCE {
                        status.late += 1;
                    }
                }
                let mut text = format!(
                    "request #{} on CAN {} (late {:.2} ms)",
                    request.get(),
                    u64::from(channel.get()) + 1,
                    late.as_secs_f64() * 1e3
                );
                if let Some(slot) = generator_slot {
                    use std::fmt::Write as _;
                    let _ = write!(text, " generator #{} slot {slot}", job.get());
                }
                self.push_log(at, stamp, row, text);
            }
            TxEventKind::Confirmed {
                job,
                channel,
                request,
            } => {
                let row = row_of(self, *job);
                if let Some(row) = row {
                    let status = self.status_mut(row);
                    status.confirmed += 1;
                    status.last_confirmed = Some(at);
                }
                self.push_log(
                    at,
                    stamp,
                    row,
                    format!(
                        "confirmed #{} on CAN {}",
                        request.get(),
                        u64::from(channel.get()) + 1
                    ),
                );
            }
            TxEventKind::Failed {
                job,
                request,
                error,
                ..
            } => {
                let row = row_of(self, *job);
                if let Some(row) = row {
                    let status = self.status_mut(row);
                    status.failed += 1;
                    status.error = Some(format!("Transmission failed: {error:?}"));
                }
                self.push_log(
                    at,
                    stamp,
                    row,
                    format!("failed #{}: {error:?}", request.get()),
                );
            }
            TxEventKind::JobCompleted { job } => {
                if let Some(row) = row_of(self, *job) {
                    if self.running.get(&row).map(|r| r.job) == Some(*job) {
                        self.running.remove(&row);
                    }
                    self.status_mut(row).state = RowState::Completed;
                    self.push_log(at, stamp, Some(row), "completed".into());
                }
            }
            TxEventKind::JobStopped { job, reason } => {
                if let Some(row) = row_of(self, *job) {
                    if self.running.get(&row).is_some_and(|r| r.job == *job) {
                        self.running.remove(&row);
                        self.status_mut(row).state = RowState::Stopped;
                    }
                    self.push_log(at, stamp, Some(row), format!("stopped ({reason:?})"));
                }
            }
            TxEventKind::SlotsSkipped { job, count } => {
                let row = row_of(self, *job);
                if let Some(row) = row {
                    self.status_mut(row).missed += count;
                }
                self.push_log(at, stamp, row, format!("{count} cyclic slots skipped"));
            }
            TxEventKind::Rejected { job, error } => {
                let row = job.and_then(|job| row_of(self, job));
                self.push_log(at, stamp, row, format!("rejected: {error:?}"));
            }
            TxEventKind::Cancelled { request, job, .. } => {
                let row = row_of(self, *job);
                self.push_log(at, stamp, row, format!("cancelled #{}", request.get()));
            }
            TxEventKind::Disposed { reason } => {
                self.push_log(at, stamp, None, format!("disposed ({reason:?})"));
            }
            TxEventKind::JobStarted { job } => {
                let row = row_of(self, *job);
                self.push_log(at, stamp, row, "started".into());
            }
            TxEventKind::JobTimeout { .. } | TxEventKind::SequenceResync { .. } => {}
        }
    }
}

pub(crate) fn job_channel(job: &RowJob) -> ChannelId {
    match job {
        RowJob::Frame { channel, .. } | RowJob::Dbc { channel, .. } => *channel,
        RowJob::Generator { program, .. } => program.channel(),
    }
}

/// Translates a row job into a scheduler specification.
fn build_spec(job: RowJob) -> Result<(TxJobSpec, Option<DbcRun>), String> {
    match job {
        RowJob::Generator { .. } => Err("Generator requires pattern admission".into()),
        RowJob::Frame {
            channel,
            frame,
            schedule: Schedule::OneShot,
        } => Ok((TxJobSpec::OneShot { channel, frame }, None)),
        RowJob::Frame {
            channel,
            frame,
            schedule:
                Schedule::Cyclic {
                    initial_delay,
                    period,
                    repetitions,
                },
        } => Ok((
            TxJobSpec::Cyclic {
                channel,
                frame,
                initial_delay,
                period,
                repetitions,
            },
            None,
        )),
        RowJob::Dbc {
            channel,
            id,
            flags,
            message,
            values,
            schedule: Schedule::OneShot,
        } => {
            let refs: Vec<(&str, f64)> = values.iter().map(|(n, v)| (n.as_str(), *v)).collect();
            let frame = message
                .encode_frame(id, flags, &refs)
                .map_err(|error| format!("Cannot encode {}: {error:?}", message.name))?;
            Ok((TxJobSpec::OneShot { channel, frame }, None))
        }
        RowJob::Dbc {
            channel,
            id,
            flags,
            message,
            values,
            schedule:
                Schedule::Cyclic {
                    initial_delay,
                    period,
                    repetitions,
                },
        } => Ok((
            TxJobSpec::SignalDriven {
                channel,
                id,
                flags,
                message: (*message).clone(),
                values,
                initial_delay,
                period,
                repetitions,
            },
            Some(DbcRun { channel }),
        )),
    }
}

/// Desktop channels a start command would transmit on, without duplicates.
/// Commands that cannot start transmission have none.
#[must_use]
pub fn start_channels(command: &TxCommand) -> Vec<u32> {
    let mut channels = Vec::new();
    match command {
        TxCommand::Start { job, .. } => channels.push(job_channel(job).get()),
        TxCommand::SeqStart { def, .. } => return sequence_channels(def),
        _ => {}
    }
    channels
}

/// Desktop channels a sequence transmits on, without duplicates.
#[must_use]
pub fn sequence_channels(def: &SequenceDefinition) -> Vec<u32> {
    let mut channels = Vec::new();
    for step in def.steps() {
        if let SequenceStep::Send { channel, .. } = step {
            if !channels.contains(&channel.get()) {
                channels.push(channel.get());
            }
        }
    }
    channels
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::dbc_library::{import_text, DbcLibrary, DEMO_DBC};
    use canexus_core::can::CanFrameFlags;

    const MS: Duration = Duration::from_millis(1);

    fn at(ms: u64) -> Duration {
        MS * u32::try_from(ms).unwrap()
    }

    fn frame(id: u16, data: &[u8]) -> CanFrame {
        CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            u8::try_from(data.len()).unwrap(),
            data,
        )
        .unwrap()
    }

    fn job(channel: u32, data: &[u8], schedule: Schedule) -> RowJob {
        RowJob::Frame {
            channel: ChannelId::new(channel),
            frame: frame(0x321, data),
            schedule,
        }
    }

    fn cyclic(delay: u64, period: u64, reps: Option<u32>) -> Schedule {
        Schedule::Cyclic {
            initial_delay: at(delay),
            period: at(period),
            repetitions: reps,
        }
    }

    fn armed() -> TxEngine {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        engine
    }

    /// Steps the engine in 1 ms increments and loops every frame back.
    fn run(engine: &mut TxEngine, from: u64, to: u64) -> Vec<TxEmission> {
        let mut out = Vec::new();
        for ms in from..=to {
            for emission in engine.step(at(ms), 16) {
                engine.confirm(emission.request, at(ms));
                out.push(emission);
            }
        }
        out
    }

    fn demo_message(name: &str) -> (CanId, Arc<DbcMessage>) {
        let entry = import_text(
            DbcLibrary::default().allocate_id(),
            "demo".into(),
            None,
            DEMO_DBC,
            false,
        )
        .unwrap();
        let message = entry
            .messages
            .iter()
            .find(|m| m.message.name == name)
            .unwrap();
        (message.can_id, Arc::clone(&message.message))
    }

    fn nmt_request(target: canexus_plugin_canopen::canopen::NmtTarget) -> nmt::Request {
        nmt::Request {
            serial: 1,
            channel: ChannelId::new(2),
            target,
            command: canexus_plugin_canopen::canopen::NmtCommand::Start,
            broadcast_confirmed: true,
            heartbeat_timeout: Duration::from_secs(1),
        }
    }

    fn physical_nmt_engine() -> TxEngine {
        TxEngine::with_target(&TxTarget::Physical {
            channels: vec![
                PhysicalChannel {
                    channel: 2,
                    label: "test".into(),
                    transmit: true,
                    fd: false,
                },
                PhysicalChannel {
                    channel: 3,
                    label: "listen".into(),
                    transmit: false,
                    fd: false,
                },
            ],
        })
    }

    #[test]
    fn physical_nmt_uses_exact_scheduler_route_and_driver_evidence() {
        use canexus_plugin_canopen::canopen::{NmtTarget, NodeId};
        let mut engine = physical_nmt_engine();
        let request = nmt_request(NmtTarget::Node(NodeId::new(7).unwrap()));
        engine.begin_nmt(request, canexus_core::SourceId::new(1), at(0));
        assert!(matches!(engine.nmt_status().phase, nmt::Phase::Failed(_)));
        engine.apply(TxCommand::Arm(true), at(0));
        engine.apply(TxCommand::CanopenNmt(request), at(0));
        assert!(matches!(engine.nmt_status().phase, nmt::Phase::Failed(_)));
        assert!(engine.step(at(0), 8).is_empty());
        engine.begin_nmt(request, canexus_core::SourceId::new(1), at(1));
        let emissions = engine.step(at(1), 8);
        assert_eq!(emissions.len(), 1);
        assert_eq!(emissions[0].channel, ChannelId::new(2));
        assert_eq!(emissions[0].frame.id().raw(), 0);
        assert_eq!(emissions[0].frame.data(), &[1, 7]);
        assert!(engine.nmt_status().busy());
        engine.confirm_host(emissions[0].request, at(2));
        assert_eq!(engine.nmt_status().phase, nmt::Phase::DriverAccepted);
        assert!(engine.step(at(3), 8).is_empty());
    }

    #[test]
    fn physical_nmt_broadcast_requires_consent_and_stop_withdraws_pending() {
        use canexus_plugin_canopen::canopen::NmtTarget;
        let mut engine = physical_nmt_engine();
        engine.apply(TxCommand::Arm(true), at(0));
        let mut request = nmt_request(NmtTarget::All);
        request.broadcast_confirmed = false;
        engine.begin_nmt(request, canexus_core::SourceId::new(1), at(0));
        assert!(engine.step(at(0), 8).is_empty());
        request.broadcast_confirmed = true;
        request.channel = ChannelId::new(3);
        engine.begin_nmt(request, canexus_core::SourceId::new(1), at(1));
        assert!(engine.step(at(1), 8).is_empty());
        request.channel = ChannelId::new(2);
        engine.begin_nmt(request, canexus_core::SourceId::new(1), at(2));
        let emissions = engine.step(at(2), 8);
        assert_eq!(emissions.len(), 1);
        assert_eq!(emissions[0].frame.data(), &[1, 0]);
        engine.apply(TxCommand::StopAll, at(3));
        assert!(!engine.may_dispatch(emissions[0].request));
        assert!(matches!(engine.nmt_status().phase, nmt::Phase::Failed(_)));
        engine.confirm_host(emissions[0].request, at(4));
        assert!(matches!(engine.nmt_status().phase, nmt::Phase::Failed(_)));
    }

    pub(super) fn script_owner(channel: u32) -> ScriptOwner {
        use canexus_core::{
            app_service::{AppService, Origin},
            ingest::{BatchBudget, IngestConfig},
            session::{provider::CaptureProviders, FlushClock, SessionConfig},
        };
        let mut service = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 4).unwrap(),
                flush_after: Duration::from_millis(5),
                stop_grace: Duration::ZERO,
                clock: FlushClock::RealTime,
            },
            BatchBudget::new(64 * 1024),
        );
        let project = service
            .open_project(&[canexus_core::SourceId::new(1)])
            .unwrap();
        let lease = std::time::Instant::now() + Duration::from_secs(60);
        ScriptOwner {
            client: service.connect(project, Origin::Script, lease).unwrap(),
            endpoint: TxEndpoint::Virtual(channel),
            channel: ChannelId::new(channel),
        }
    }

    fn script_frame(data: &[u8]) -> CanFrame {
        let id = CanId::standard(0x210).unwrap();
        let dlc = u8::try_from(data.len()).unwrap();
        CanFrame::new(id, CanFrameFlags::CLASSIC, dlc, data).unwrap()
    }

    fn start_script_cyclic(
        engine: &mut TxEngine,
        owner: ScriptOwner,
        repetitions: Option<u32>,
        now: Duration,
    ) -> (canexus_core::script_ipc::CyclicControl, Result<(), String>) {
        let (control, lease) = canexus_core::script_ipc::cyclic_link();
        let cyclic = ScriptCyclic {
            frame: script_frame(&[1]),
            initial_delay: Duration::ZERO,
            period: Duration::from_millis(10),
            repetitions,
            lease,
        };
        let result = engine.start_script_cyclic(owner, cyclic, now);
        (control, result)
    }

    /// One worker pass whose frames the adapter confirms at once.
    fn script_pass(engine: &mut TxEngine, now: Duration, approved: bool) -> Vec<Vec<u8>> {
        engine.reconcile_scripts(|_| approved, now);
        let emissions = engine.step(now, 64);
        for emission in &emissions {
            engine.confirm(emission.request, now);
        }
        emissions.iter().map(|e| e.frame.data().to_vec()).collect()
    }

    fn begin_script_sequence(
        engine: &mut TxEngine,
        steps: Vec<SequenceStep>,
        now: Duration,
    ) -> canexus_core::script_ipc::SequenceControl {
        let (control, lease) = canexus_core::script_ipc::sequence_link();
        let definition = SequenceDefinition::new(steps, &Default::default()).unwrap();
        let sequence = ScriptSequence { definition, lease };
        engine.begin_script_sequence(script_owner(0), sequence, now);
        control
    }

    #[test]
    fn a_script_sequence_keeps_its_times_and_reports_its_end() {
        let send = |byte| SequenceStep::Send {
            channel: ChannelId::new(0),
            frame: script_frame(&[byte]),
        };
        let steps = || vec![send(1), SequenceStep::Wait(at(35)), send(2)];
        let end = |control: &canexus_core::script_ipc::SequenceControl| control.wait(at(0));
        let mut engine = TxEngine::new();
        let refused = begin_script_sequence(&mut engine, steps(), at(0));
        assert!(matches!(end(&refused), Some(SequenceEnd::Failed(_))));
        engine.apply(TxCommand::Arm(true), at(0));

        let control = begin_script_sequence(&mut engine, steps(), at(0));
        assert_eq!(script_pass(&mut engine, at(0), true), [[1]]);
        assert_eq!(engine.next_wake(), Some(at(35)), "the end of the wait");
        assert!(script_pass(&mut engine, at(34), true).is_empty());
        assert_eq!(end(&control), None);
        assert_eq!(script_pass(&mut engine, at(35), true), [[2]]);
        assert_eq!(end(&control), Some(SequenceEnd::Finished));
        assert!(!engine.has_script_jobs());

        // The script, its approval and Stop all end a sequence.
        for case in 0..3 {
            let start = 100 * (case + 1);
            let control = begin_script_sequence(&mut engine, steps(), at(start));
            assert_eq!(script_pass(&mut engine, at(start), true), [[1]]);
            match case {
                0 => control.stop(),
                1 => assert!(script_pass(&mut engine, at(start + 1), false).is_empty()),
                _ => engine.apply(TxCommand::StopAll, at(start + 1)),
            }
            assert!(script_pass(&mut engine, at(start + 50), true).is_empty());
            assert_eq!(end(&control), Some(SequenceEnd::Stopped), "case {case}");
            assert!(!engine.has_script_jobs());
        }
    }

    #[test]
    fn many_script_sequences_share_the_scheduler_and_the_rest_is_refused() {
        let frames = (0..40).map(|byte| SequenceStep::Send {
            channel: ChannelId::new(0),
            frame: script_frame(&[byte]),
        });
        let steps: Vec<_> = frames.collect();
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        let controls: Vec<_> = (0..=script_sequences::MAX_SEQUENCES)
            .map(|_| begin_script_sequence(&mut engine, steps.clone(), at(0)))
            .collect();
        let mut sent = 0;
        for now in 0..40 {
            sent += script_pass(&mut engine, at(now), true).len();
        }
        assert_eq!(sent, script_sequences::MAX_SEQUENCES * steps.len());
        let (last, accepted) = controls.split_last().unwrap();
        assert!(matches!(last.wait(at(0)), Some(SequenceEnd::Failed(_))));
        for control in accepted {
            assert_eq!(control.wait(at(0)), Some(SequenceEnd::Finished));
        }
    }

    #[test]
    fn a_cyclic_script_message_keeps_its_period_through_changes_and_stops() {
        use canexus_core::script_ipc::CyclicState;
        let owner = script_owner(0);
        let mut engine = TxEngine::new();
        let (control, result) = start_script_cyclic(&mut engine, owner, None, at(0));
        assert!(result.is_err(), "not armed");
        assert_eq!(control.state(), CyclicState::Refused);
        engine.apply(TxCommand::Arm(true), at(0));
        let (control, result) = start_script_cyclic(&mut engine, owner, None, at(0));
        result.unwrap();
        assert_eq!(control.state(), CyclicState::Running);
        assert_eq!(script_pass(&mut engine, at(0), true), [[1]]);
        // The script changes the payload twice; the period does not move.
        control.update(script_frame(&[2]));
        control.update(script_frame(&[3]));
        assert!(script_pass(&mut engine, at(4), true).is_empty());
        assert_eq!(script_pass(&mut engine, at(10), true), [[3]]);
        assert_eq!(engine.next_wake(), Some(at(20)));
        assert!(engine.has_script_jobs());
        assert!(engine.snapshot().active.is_empty(), "not a Transmit row");
        control.stop();
        assert!(script_pass(&mut engine, at(20), true).is_empty());
        assert_eq!(control.state(), CyclicState::Stopped);
        assert!(!engine.has_script_jobs());

        let (counted, _) = start_script_cyclic(&mut engine, owner, Some(2), at(30));
        assert_eq!(script_pass(&mut engine, at(30), true).len(), 1);
        assert_eq!(script_pass(&mut engine, at(40), true).len(), 1);
        assert!(script_pass(&mut engine, at(50), true).is_empty());
        assert_eq!(counted.state(), CyclicState::Finished);
    }

    #[test]
    fn a_cyclic_script_message_ends_with_its_approval_and_with_stop_all() {
        use canexus_core::script_ipc::CyclicState;
        let owner = script_owner(0);
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        let (control, _) = start_script_cyclic(&mut engine, owner, None, at(0));
        // The frame waits for the adapter when the script ends.
        engine.reconcile_scripts(|_| true, at(0));
        let waiting = engine.step(at(0), 8);
        assert_eq!(waiting.len(), 1);
        assert!(engine.may_dispatch(waiting[0].request));
        engine.reconcile_scripts(|_| false, at(1));
        assert!(!engine.may_dispatch(waiting[0].request));
        assert_eq!(control.state(), CyclicState::Stopped);
        assert!(script_pass(&mut engine, at(10), true).is_empty());

        for (command, start) in [(TxCommand::StopAll, 20), (TxCommand::Arm(false), 30)] {
            let (control, result) = start_script_cyclic(&mut engine, owner, None, at(start));
            result.unwrap();
            engine.apply(command, at(start));
            assert_eq!(control.state(), CyclicState::Stopped);
            assert!(script_pass(&mut engine, at(start + 9), true).is_empty());
        }
        engine.apply(TxCommand::Arm(true), at(40));
        let (control, _) = start_script_cyclic(&mut engine, owner, None, at(40));
        engine.dispose(DisposeReason::ProjectClosed);
        assert_eq!(control.state(), CyclicState::Stopped);
    }

    #[test]
    fn cyclic_script_messages_leave_room_for_the_rows() {
        let owner = script_owner(0);
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        let mut running = Vec::new();
        for _ in 0..SCRIPT_CYCLIC_JOBS {
            let (control, result) = start_script_cyclic(&mut engine, owner, None, at(0));
            result.unwrap();
            running.push(control);
        }
        let (_, result) = start_script_cyclic(&mut engine, owner, None, at(0));
        assert!(result.unwrap_err().contains("64 cyclic messages"));
        for _ in 0..SCRIPT_JOBS {
            engine
                .send_script(owner.channel, script_frame(&[9]), at(0))
                .unwrap();
        }
        // CAN FD is refused at the start, not once per period.
        let mut classic = physical_nmt_engine();
        classic.apply(TxCommand::Arm(true), at(0));
        let fd = CanFrameFlags {
            format: CanFormat::Fd,
            ..CanFrameFlags::CLASSIC
        };
        let frame = CanFrame::new(CanId::standard(1).unwrap(), fd, 1, &[1]).unwrap();
        let refused = classic.send_script(ChannelId::new(2), frame, at(0));
        assert!(refused.unwrap_err().contains("Classic CAN"));
    }

    #[test]
    fn generator_uses_the_same_arm_status_and_cancellation_path() {
        use canexus_core::{
            dbc::{import::parse_dbc_source, DbcSourceId},
            transmit::generator::{GeneratorTarget, SignalWaveform, Waveform},
        };
        let id = CanId::standard(0x321).unwrap();
        let dbc = parse_dbc_source(
            DbcSourceId::new(1),
            true,
            "BO_ 801 Wave: 1 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" ECU\n",
        )
        .unwrap();
        let program = CompiledGenerator::compile(
            GeneratorTarget {
                channel: ChannelId::new(0),
                id,
                flags: CanFrameFlags::CLASSIC,
                message: dbc.message(id).unwrap(),
            },
            at(10),
            3,
            &[SignalWaveform {
                name: "A".into(),
                waveform: Waveform::Ramp {
                    start: 1.0,
                    end: 3.0,
                },
                phase_slots: 0,
            }],
        )
        .unwrap();
        let command = TxCommand::Start {
            row: 1,
            job: RowJob::Generator {
                program,
                run: GeneratorRun::default(),
            },
        };
        let mut engine = TxEngine::new();
        engine.apply(command.clone(), at(0));
        assert!(engine.step(at(0), 16).is_empty());
        assert_eq!(engine.snapshot().rows[&1].state, RowState::Rejected);
        engine.apply(TxCommand::Arm(true), at(0));
        engine.apply(command.clone(), at(0));
        assert!(engine.snapshot().active[0].generator);
        let emitted = run(&mut engine, 0, 25);
        assert_eq!(emitted.len(), 3);
        for (index, emission) in emitted.iter().enumerate() {
            assert_eq!(emission.frame.data(), &[(index + 1) as u8]);
        }
        let id = engine.snapshot().active[0].id;
        // Commands from an older UI snapshot must not affect this run.
        engine.apply(TxCommand::PauseGenerator(1, id + 1), at(26));
        assert!(!engine.snapshot().active[0].paused);
        engine.apply(TxCommand::PauseGenerator(1, id), at(26));
        assert!(engine.snapshot().active[0].paused);
        assert!(engine.step(at(100), 16).is_empty());
        engine.apply(TxCommand::ResumeGenerator(1, id + 1), at(100));
        assert!(engine.snapshot().active[0].paused);
        engine.apply(TxCommand::ResumeGenerator(1, id), at(100));
        assert!(!engine.snapshot().active[0].paused);
        let resumed = run(&mut engine, 100, 105);
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].frame.data(), &[1]);
        assert!(engine
            .snapshot()
            .log
            .iter()
            .any(|entry| entry.text.ends_with(&format!("generator #{id} slot 3"))));
        assert_eq!(engine.snapshot().rows[&1].missed, 0);
        engine.apply(TxCommand::PauseGenerator(1, id), at(106));
        engine.apply(TxCommand::Arm(false), at(107));
        engine.apply(TxCommand::ResumeGenerator(1, id), at(108));
        assert!(engine.step(at(150), 16).is_empty());
        assert_eq!(engine.snapshot().rows[&1].state, RowState::Stopped);

        let mut physical = TxEngine::with_target(&TxTarget::Physical {
            channels: vec![PhysicalChannel {
                channel: 0,
                label: "fixture".into(),
                transmit: true,
                fd: false,
            }],
        });
        physical.apply(TxCommand::Arm(true), at(0));
        physical.apply(command.clone(), at(0));
        assert_eq!(physical.snapshot().active[0].channel, 0);
        let id = physical.snapshot().active[0].id;
        let first = physical.step(at(0), 16);
        assert_eq!(first[0].frame.data(), &[1]);
        physical.confirm_host(first[0].request, at(0));
        physical.apply(TxCommand::PauseGenerator(1, id), at(4));
        assert!(physical.step(at(100), 16).is_empty());
        physical.apply(TxCommand::ResumeGenerator(1, id), at(100));
        assert!(physical.step(at(105), 16).is_empty());
        let next = physical.step(at(106), 16);
        assert_eq!(next[0].frame.data(), &[2]);
        physical.apply(TxCommand::StopAll, at(107));
        assert!(!physical.may_dispatch(next[0].request));
        assert!(physical.step(at(150), 16).is_empty());

        for channel in [0, 1] {
            let mut denied = TxEngine::with_target(&TxTarget::Physical {
                channels: vec![PhysicalChannel {
                    channel,
                    label: "fixture".into(),
                    fd: false,
                    transmit: channel != 0,
                }],
            });
            denied.apply(TxCommand::Arm(true), at(0));
            denied.apply(command.clone(), at(0));
            assert_eq!(denied.snapshot().rows[&1].state, RowState::Rejected);
            assert!(denied.step(at(0), 16).is_empty());
        }
    }

    #[test]
    fn generator_signal_actions_are_scoped_to_row_job_and_index() {
        use canexus_core::{
            dbc::{import::parse_dbc_source, DbcSourceId},
            transmit::generator::{GeneratorTarget, SignalTiming, SignalWaveform, Waveform},
        };
        let id = CanId::standard(0x321).unwrap();
        let dbc = parse_dbc_source(
            DbcSourceId::new(1), true,
            "BO_ 801 Wave: 2 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" ECU\n SG_ B : 8|8@1+ (1,0) [0|255] \"\" ECU\n",
        ).unwrap();
        let program = CompiledGenerator::compile_tracks(
            GeneratorTarget {
                channel: ChannelId::new(0),
                id,
                flags: CanFrameFlags::CLASSIC,
                message: dbc.message(id).unwrap(),
            },
            at(10),
            &[
                SignalWaveform {
                    name: "A".into(),
                    waveform: Waveform::Ramp {
                        start: 1.0,
                        end: 3.0,
                    },
                    phase_slots: 0,
                },
                SignalWaveform {
                    name: "B".into(),
                    waveform: Waveform::Ramp {
                        start: 4.0,
                        end: 5.0,
                    },
                    phase_slots: 0,
                },
            ],
            &[
                SignalTiming {
                    slots: 3,
                    cycles: None,
                },
                SignalTiming {
                    slots: 2,
                    cycles: None,
                },
            ],
        )
        .unwrap();
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 9,
                job: RowJob::Generator {
                    program,
                    run: GeneratorRun::default(),
                },
            },
            at(0),
        );
        let job = engine.snapshot().active[0].id;
        assert_eq!(engine.snapshot().active[0].signals.len(), 2);
        engine.apply(
            TxCommand::GeneratorSignal(8, job, 0, SignalAction::Pause),
            at(1),
        );
        assert_eq!(
            engine.snapshot().active[0].signals[0].state,
            canexus_core::transmit::generator::SignalState::Running
        );
        engine.apply(
            TxCommand::GeneratorSignal(9, job + 1, 0, SignalAction::Pause),
            at(1),
        );
        assert_eq!(
            engine.snapshot().active[0].signals[0].state,
            canexus_core::transmit::generator::SignalState::Running
        );
        engine.apply(
            TxCommand::GeneratorSignal(9, job, 0, SignalAction::Pause),
            at(1),
        );
        assert_eq!(
            engine.snapshot().active[0].signals[0].state,
            canexus_core::transmit::generator::SignalState::Paused
        );
        engine.apply(
            TxCommand::GeneratorSignal(9, job, 0, SignalAction::Resume),
            at(2),
        );
        assert_eq!(
            engine.snapshot().active[0].signals[0].state,
            canexus_core::transmit::generator::SignalState::Running
        );
        engine.apply(
            TxCommand::GeneratorSignal(9, job, 0, SignalAction::Stop),
            at(3),
        );
        assert_eq!(
            engine.snapshot().active[0].signals[0].state,
            canexus_core::transmit::generator::SignalState::Stopped
        );
        engine.apply(
            TxCommand::GeneratorSignal(9, job, 0, SignalAction::Start),
            at(4),
        );
        assert_eq!(
            engine.snapshot().active[0].signals[0].state,
            canexus_core::transmit::generator::SignalState::Running
        );
        engine.apply(
            TxCommand::GeneratorSignal(9, job, 1, SignalAction::Stop),
            at(5),
        );
        assert_eq!(engine.snapshot().active.len(), 1);
        engine.apply(
            TxCommand::GeneratorSignal(9, job, 0, SignalAction::Stop),
            at(6),
        );
        assert!(engine.snapshot().active.is_empty());
        assert_eq!(engine.snapshot().rows[&9].state, RowState::Stopped);
    }

    #[test]
    fn disarmed_engine_never_sends_and_reports_the_refusal() {
        let mut engine = TxEngine::new();
        assert!(!engine.snapshot().armed);
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: job(0, &[1], Schedule::OneShot),
            },
            Duration::ZERO,
        );
        assert!(run(&mut engine, 0, 50).is_empty());
        let status = engine.snapshot();
        let row = &status.rows[&1];
        assert_eq!(row.state, RowState::Rejected);
        assert!(row.error.as_deref().unwrap().contains("not armed"));
        assert_eq!(status.totals.requested, 0);
        assert!(status.active.is_empty());
    }

    #[test]
    fn armed_one_shot_emits_exactly_one_frame_and_completes() {
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 7,
                job: job(1, &[0xde, 0xad], Schedule::OneShot),
            },
            Duration::ZERO,
        );
        let sent = run(&mut engine, 0, 100);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].channel, ChannelId::new(1));
        assert_eq!(sent[0].frame.data(), &[0xde, 0xad]);
        let status = engine.snapshot();
        let row = &status.rows[&7];
        assert_eq!(
            (row.state, row.requested, row.confirmed),
            (RowState::Completed, 1, 1)
        );
        assert!(status.active.is_empty());
        assert_eq!(status.totals.pending, 0);
        // The log distinguishes request time from confirmation time.
        assert!(status
            .log
            .iter()
            .any(|e| e.timestamp == TxTimestampKind::Request));
        assert!(status.log.iter().any(|e| matches!(
            e.timestamp,
            TxTimestampKind::Confirmation(TimestampOrigin::Synthetic)
        )));
    }

    #[test]
    fn cyclic_job_honours_delay_period_and_repetitions_in_virtual_time() {
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: job(0, &[9], cyclic(20, 10, Some(5))),
            },
            Duration::ZERO,
        );
        assert_eq!(engine.snapshot().active.len(), 1);
        let times: Vec<Duration> = run(&mut engine, 0, 300)
            .iter()
            .map(|e| e.requested_at)
            .collect();
        assert_eq!(times, [at(20), at(30), at(40), at(50), at(60)]);
        let status = engine.snapshot();
        assert_eq!(status.rows[&1].state, RowState::Completed);
        assert_eq!(status.rows[&1].late, 0);
        assert!(status.active.is_empty());
    }

    #[test]
    fn stop_all_cancels_requests_that_were_not_emitted_yet() {
        let mut engine = armed();
        for row in 1..=3 {
            engine.apply(
                TxCommand::Start {
                    row,
                    job: job(0, &[row as u8], cyclic(0, 10, None)),
                },
                Duration::ZERO,
            );
        }
        // Budget zero leaves the due requests queued in the outbox.
        assert!(engine.step(Duration::ZERO, 0).is_empty());
        assert_eq!(engine.snapshot().totals.pending, 3);
        assert_eq!(engine.next_wake(), Some(Duration::ZERO));
        engine.apply(TxCommand::StopAll, at(1));
        assert!(run(&mut engine, 1, 100).is_empty());
        let status = engine.snapshot();
        assert_eq!(status.totals.cancelled, 3);
        assert_eq!(status.totals.pending, 0);
        assert!(status.active.is_empty());
        assert!(status
            .rows
            .values()
            .all(|row| row.state == RowState::Stopped));
    }

    #[test]
    fn single_row_stop_leaves_other_jobs_running() {
        let mut engine = armed();
        for row in 1..=2 {
            engine.apply(
                TxCommand::Start {
                    row,
                    job: job(0, &[row as u8], cyclic(0, 10, None)),
                },
                Duration::ZERO,
            );
        }
        engine.apply(TxCommand::Stop(1), Duration::ZERO);
        let sent = run(&mut engine, 0, 35);
        assert!(sent.iter().all(|e| e.frame.data() == [2]));
        assert_eq!(sent.len(), 4);
        let status = engine.snapshot();
        assert_eq!(status.rows[&1].state, RowState::Stopped);
        assert_eq!(status.rows[&2].state, RowState::Running);
        assert_eq!(status.active.len(), 1);
    }

    #[test]
    fn disarming_stops_all_jobs_and_requires_rearming() {
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: job(0, &[1], cyclic(0, 10, None)),
            },
            Duration::ZERO,
        );
        assert!(!run(&mut engine, 0, 25).is_empty());
        engine.apply(TxCommand::Arm(false), at(26));
        assert!(run(&mut engine, 26, 100).is_empty());
        assert!(!engine.snapshot().armed);
        engine.apply(
            TxCommand::Start {
                row: 2,
                job: job(0, &[1], Schedule::OneShot),
            },
            at(101),
        );
        assert!(run(&mut engine, 101, 150).is_empty());
        assert_eq!(engine.snapshot().rows[&2].state, RowState::Rejected);
    }

    #[test]
    fn dispose_ends_jobs_refuses_new_ones_and_cannot_be_rearmed() {
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: job(0, &[1], cyclic(0, 10, None)),
            },
            Duration::ZERO,
        );
        assert_eq!(engine.step(Duration::ZERO, 0).len(), 0);
        engine.dispose(DisposeReason::AdapterDisconnected);
        let status = engine.snapshot();
        assert!(status.disposed && !status.armed);
        assert_eq!(status.rows[&1].state, RowState::Stopped);
        assert!(status.active.is_empty());
        assert!(engine.step(at(50), 16).is_empty());
        assert_eq!(engine.next_wake(), None);
        engine.apply(TxCommand::Arm(true), at(60));
        assert!(!engine.snapshot().armed);
        assert!(engine.snapshot().notice.is_some());
    }

    #[test]
    fn unknown_channels_and_double_starts_are_refused() {
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: job(9, &[1], Schedule::OneShot),
            },
            Duration::ZERO,
        );
        assert_eq!(engine.snapshot().rows[&1].state, RowState::Rejected);
        let running = job(0, &[1], cyclic(0, 10, None));
        engine.apply(
            TxCommand::Start {
                row: 2,
                job: running.clone(),
            },
            Duration::ZERO,
        );
        engine.apply(
            TxCommand::Start {
                row: 2,
                job: running,
            },
            Duration::ZERO,
        );
        let status = engine.snapshot();
        assert_eq!(status.rows[&2].state, RowState::Running);
        assert!(status.rows[&2]
            .error
            .as_deref()
            .unwrap()
            .contains("Already"));
        assert_eq!(status.active.len(), 1);
    }

    #[test]
    fn signal_driven_rows_re_encode_in_place_on_multiplexor_change() {
        let (id, message) = demo_message("EngineStatus");
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: RowJob::Dbc {
                    channel: ChannelId::new(0),
                    id,
                    flags: CanFrameFlags::CLASSIC,
                    message,
                    values: vec![("Throttle".into(), 50.0), ("DriveMode".into(), 0.0)],
                    schedule: cyclic(0, 10, None),
                },
            },
            Duration::ZERO,
        );
        assert_eq!(run(&mut engine, 0, 5)[0].frame.data(), &[100, 0]);
        engine.apply(
            TxCommand::SetSignals {
                row: 1,
                values: vec![("Throttle".into(), 25.0), ("DriveMode".into(), 52.0)],
            },
            at(6),
        );
        let next = run(&mut engine, 6, 15);
        assert_eq!(next[0].frame.data(), &[50, 52]);
        assert!(engine.snapshot().rows[&1].error.is_none());
        // An unrepresentable value keeps the last good frame and reports.
        engine.apply(
            TxCommand::SetSignals {
                row: 1,
                values: vec![("Throttle".into(), 900.0), ("DriveMode".into(), 52.0)],
            },
            at(16),
        );
        assert!(engine.snapshot().rows[&1].error.is_some());
        assert_eq!(run(&mut engine, 16, 25)[0].frame.data(), &[50, 52]);

        // Multiplexor change: the active signal set differs, the job remains.
        let (id, message) = demo_message("FdSensorBlock");
        engine.apply(
            TxCommand::Start {
                row: 2,
                job: RowJob::Dbc {
                    channel: ChannelId::new(1),
                    id,
                    flags: CanFrameFlags::FD,
                    message,
                    values: vec![("FdMuxSel".into(), 165.0), ("FdTemp".into(), 25.0)],
                    schedule: cyclic(0, 10, None),
                },
            },
            at(26),
        );
        let sent = run(&mut engine, 26, 30);
        let first = sent.iter().find(|e| e.frame.data()[0] == 165).unwrap();
        assert_eq!(first.frame.data()[1], 65);
        let before = engine.snapshot().rows[&2].clone();
        let job_before = engine.running[&2].job;
        engine.apply(
            TxCommand::SetSignals {
                row: 2,
                values: vec![("FdMuxSel".into(), 3.0), ("FdOther".into(), 7.0)],
            },
            at(31),
        );
        let sent = run(&mut engine, 31, 40);
        let updated = sent.iter().find(|e| e.frame.data()[0] == 3).unwrap();
        assert_eq!(updated.frame.data()[1], 7);
        assert_eq!(engine.running[&2].job, job_before);
        let after = engine.snapshot().rows[&2].clone();
        assert_eq!(after.state, RowState::Running);
        assert!(after.confirmed >= before.confirmed);
    }

    #[test]
    fn dbc_one_shot_row_sends_the_core_encoder_frame() {
        let (id, message) = demo_message("EngineStatus");
        let expected = message
            .encode_frame(
                id,
                CanFrameFlags::CLASSIC,
                &[("Throttle", 12.5), ("DriveMode", 1.0)],
            )
            .unwrap();
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: RowJob::Dbc {
                    channel: ChannelId::new(0),
                    id,
                    flags: CanFrameFlags::CLASSIC,
                    message,
                    values: vec![("Throttle".into(), 12.5), ("DriveMode".into(), 1.0)],
                    schedule: Schedule::OneShot,
                },
            },
            Duration::ZERO,
        );
        let sent = run(&mut engine, 0, 10);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].frame, expected);
    }

    #[test]
    fn log_and_row_status_stay_bounded() {
        let mut engine = armed();
        for round in 0..(STATUS_ROW_LIMIT as u64 + 40) {
            engine.apply(
                TxCommand::Start {
                    row: round,
                    job: job(0, &[1], Schedule::OneShot),
                },
                at(round),
            );
            run(&mut engine, round, round);
        }
        let status = engine.snapshot();
        assert!(status.log.len() <= LOG_LIMIT);
        assert!(status.rows.len() <= STATUS_ROW_LIMIT);
    }

    #[test]
    fn multiplexor_update_keeps_phase_and_remaining_repetitions() {
        let (id, message) = demo_message("FdSensorBlock");
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: RowJob::Dbc {
                    channel: ChannelId::new(0),
                    id,
                    flags: CanFrameFlags::FD,
                    message,
                    values: vec![("FdMuxSel".into(), 165.0), ("FdTemp".into(), 25.0)],
                    schedule: cyclic(0, 10, Some(5)),
                },
            },
            Duration::ZERO,
        );
        // Frames at 0, 10 and 20 ms; the update at 24 ms precedes slot 30.
        assert_eq!(run(&mut engine, 0, 24).len(), 3);
        engine.apply(
            TxCommand::SetSignals {
                row: 1,
                values: vec![("FdMuxSel".into(), 3.0), ("FdOther".into(), 7.0)],
            },
            at(24),
        );
        let times: Vec<Duration> = run(&mut engine, 25, 200)
            .iter()
            .map(|e| e.requested_at)
            .collect();
        // Two repetitions remain, on the original 10 ms grid, no extra frame.
        assert_eq!(times, [at(30), at(40)]);
        assert_eq!(engine.snapshot().rows[&1].state, RowState::Completed);
    }

    #[test]
    fn active_job_listing_shows_time_remaining_not_absolute_time() {
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: job(0, &[1], cyclic(0, 100, None)),
            },
            at(5000),
        );
        run(&mut engine, 5000, 5030);
        let status = engine.snapshot();
        assert_eq!(status.active.len(), 1);
        assert_eq!(status.active[0].next_due, at(70));
    }

    #[test]
    fn stop_after_completion_withdraws_the_unemitted_final_request() {
        let mut engine = armed();
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: job(0, &[1], Schedule::OneShot),
            },
            Duration::ZERO,
        );
        // Polled but not emitted; the one-shot job has already completed.
        assert!(engine.step(Duration::ZERO, 0).is_empty());
        assert_eq!(engine.snapshot().rows[&1].state, RowState::Completed);
        engine.apply(TxCommand::Stop(1), at(1));
        assert!(run(&mut engine, 1, 50).is_empty());
        let status = engine.snapshot();
        assert_eq!(status.totals.pending, 0);
        assert_eq!(status.rows[&1].state, RowState::Stopped);
        assert_eq!(status.rows[&1].failed, 0);
        assert!(status.rows[&1].error.is_none());
    }

    /// Generation of a virtual measurement, which only the service can create.
    pub(crate) fn generation() -> Generation {
        use std::time::{Duration, Instant};

        use canexus_core::{
            app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
            ingest::{BatchBudget, IngestConfig},
            session::{
                provider::{CaptureProviders, ProviderId},
                FlushClock, SessionConfig,
            },
            SourceId,
        };

        let mut host = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        );
        let project = host.open_project(&[SourceId::new(1)]).unwrap();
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
            panic!("expected virtual measurement");
        };
        session.generation()
    }

    #[test]
    fn a_received_frame_with_the_same_j1939_address_withdraws_the_request() {
        use crate::sequence_host::SeqState;
        use canexus_core::{
            event::RawEventId,
            time::{ClockDomainId, EventTimestamp, TimestampQuality, TimestampResolution},
            transmit::interactive::{
                GeneratorId, InteractiveAction, MessageId, MessageKey, MessagePlan, MessageState,
                StartMessage,
            },
            transmit::sequence::{SequenceLimits, SequenceTimeout},
            trigger::{Condition, FrameCondition},
            SourceId,
        };
        let observed = |sequence, direction, source: u32| Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence,
            },
            channel: ChannelId::new(0),
            direction,
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            value: CanFrame::new(
                CanId::extended(0x18EA_FF00 | source).unwrap(),
                CanFrameFlags::CLASSIC,
                3,
                &[0xEC, 0xFE, 0x00],
            )
            .unwrap(),
        };
        let mut engine = armed();
        let generation = generation();
        engine.bind_interactive(generation);
        let own = observed(1, EventDirection::Tx, 0xF9);
        let key = MessageKey {
            generator: GeneratorId(1),
            message: MessageId(1),
        };
        engine.apply(
            TxCommand::Interactive(Box::new(InteractiveRequest {
                generation,
                serial: 1,
                action: InteractiveAction::Start(StartMessage {
                    key,
                    group: None,
                    enabled: true,
                    plan: MessagePlan::Scheduled(TxJobSpec::Cyclic {
                        channel: own.channel,
                        frame: own.value,
                        initial_delay: Duration::ZERO,
                        period: at(10),
                        repetitions: None,
                    }),
                    source_address: Some(0xF9),
                }),
            })),
            at(1),
        );
        let state = |engine: &TxEngine| {
            let snapshot = engine.snapshot().interactive.unwrap();
            snapshot.messages[&key].state
        };
        assert_eq!(engine.step(at(1), 8).len(), 1);
        // The confirmation of the own request is not another node.
        engine.feed_frames(&[own], at(2));
        assert_eq!(state(&engine), MessageState::Running);
        engine.take_dirty();
        engine.feed_frames(&[observed(2, EventDirection::Rx, 0xF9)], at(3));
        assert_eq!(state(&engine), MessageState::Stopped);
        assert!(engine.take_dirty(), "the view learns of the stop");
        assert!(engine.step(at(50), 8).is_empty());

        // The same for sequences, also when the frame would continue them.
        let sequence = |channel, source| {
            let wait = SequenceStep::WaitFor {
                condition: Condition::frame(FrameCondition::any()),
                timeout: at(500),
                on_timeout: SequenceTimeout::Fail,
            };
            let send = SequenceStep::Send {
                channel: ChannelId::new(channel),
                frame: own.value,
            };
            let steps = vec![send.clone(), wait, send];
            let def = SequenceDefinition::new(steps, &SequenceLimits::default()).unwrap();
            Box::new(def.with_source_addresses(vec![(ChannelId::new(channel), source)]))
        };
        let start = |engine: &mut TxEngine, id, channel, source, now| {
            let def = sequence(channel, source);
            engine.apply(TxCommand::SeqStart { id, def }, at(now));
            engine.step(at(now), 8).len()
        };
        let status = |engine: &TxEngine, id| engine.snapshot().sequences[&id].clone();
        assert_eq!(start(&mut engine, 1, 0, 0xF9, 60), 0);
        assert_eq!(status(&engine, 1).state, SeqState::Refused);
        assert!(status(&engine, 1).message.unwrap().contains("0xF9"));
        assert_eq!(start(&mut engine, 2, 0, 0xFA, 61), 1);
        assert_eq!(start(&mut engine, 3, 1, 0xFA, 61), 1);
        // The number is also the time in microseconds: after the wait began.
        engine.feed_frames(&[observed(62_000, EventDirection::Rx, 0xFA)], at(62));
        assert_eq!(status(&engine, 2).state, SeqState::Failed);
        assert!(status(&engine, 2).failure.unwrap().contains("0xFA"));
        assert_eq!(status(&engine, 2).sent, 1);
        assert_eq!(status(&engine, 3).sent, 2, "the other channel goes on");
        assert_eq!(engine.step(at(63), 8).len(), 1);

        let mut unbound = armed();
        assert_eq!(start(&mut unbound, 1, 0, 0xF9, 1), 0);
        assert_eq!(status(&unbound, 1).state, SeqState::Refused);
    }
}
