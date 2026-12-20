//! Dedicated receive worker and independent hardware health snapshot.

use std::{
    collections::VecDeque,
    io,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle, Thread},
    time::{Duration, Instant},
};

use canexus_core::{
    can::{bus_event::CanBusEvent, CanFrame, CanFrameError},
    event::{ChannelId, Observed},
    ingest::IngestError,
    session::{CaptureInput, SessionError},
    time::ClockDomainId,
    transmit::{RequestId, TxFailure},
    SourceId,
};

use crate::{status, Adapter, ChannelCaps, Device, Error, OpenMode, Poll, Timing, TxOutcome};

const MAX_DRAIN: usize = 256;
const MAX_TX_PER_ITERATION: usize = 32;
/// Maximum frames waiting for the worker; further submissions are refused.
pub const TX_QUEUE_CAPACITY: usize = 256;
/// Maximum unread reports; older ones are dropped and counted.
pub const TX_REPORT_CAPACITY: usize = 1024;
/// Maximum unread bus events (error frames, state transitions) per worker.
/// An error storm overflows this queue; the newest events are dropped and
/// counted (see [`CaptureWorker::bus_events_dropped`]).
pub const BUS_EVENT_CAPACITY: usize = 1024;
const IDLE_WAIT: Duration = Duration::from_millis(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock only means another thread panicked; the bounded queues
    // stay structurally valid, so keep going instead of panicking here.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Why a frame was not (or could not be) transmitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxFault {
    /// Transmission is not armed (never armed, disarmed, or worker ended).
    Disarmed,
    /// The worker was opened listen-only.
    RxOnly,
    /// The host-side queue or the driver queue is full; nothing was sent.
    QueueFull,
    /// The controller is bus-off.
    BusOff,
    /// The hardware is gone or the worker has stopped.
    Disconnected,
    /// The frame cannot be sent on this channel.
    InvalidFrame,
    /// Vendor or adapter status.
    Driver(u32),
}

impl TxFault {
    /// Maps to the scheduler's failure vocabulary.
    #[must_use]
    pub const fn failure(self) -> TxFailure {
        match self {
            Self::BusOff => TxFailure::BusError,
            Self::Disconnected => TxFailure::Disconnected,
            _ => TxFailure::Rejected,
        }
    }
}

/// Outcome of one request, to be fed back to the scheduler
/// (`confirm` with `TimestampOrigin::Host`, or `fail(request, fault.failure())`).
///
/// `Ok` means the driver accepted the frame, not that it reached the bus; the
/// bus-level completion is the Tx-direction frame delivered through the
/// capture path with a hardware timestamp. Do not synthesize a second Tx event.
#[derive(Clone, Copy, Debug)]
pub struct TxReport {
    pub request: RequestId,
    pub at: Instant,
    pub result: Result<(), TxFault>,
}

/// Read-only pressure of the bounded worker bus-event hand-off.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BusEventQueuePressure {
    pub pending: usize,
    pub capacity: usize,
    pub peak: usize,
    pub dropped: u64,
    pub last_overflow: Option<Instant>,
}

struct BusEventQueue {
    events: VecDeque<Observed<CanBusEvent>>,
    peak: usize,
    last_overflow: Option<Instant>,
}

/// Bounded hand-off of bus events from the worker thread to the consumer.
struct BusEventShared {
    queue: Mutex<BusEventQueue>,
    dropped: AtomicU64,
}

impl BusEventShared {
    fn new() -> Self {
        Self {
            queue: Mutex::new(BusEventQueue {
                events: VecDeque::with_capacity(BUS_EVENT_CAPACITY),
                peak: 0,
                last_overflow: None,
            }),
            dropped: AtomicU64::new(0),
        }
    }

    /// Never blocks beyond the short queue lock; a full queue drops the new
    /// event and counts it.
    fn push(&self, event: Observed<CanBusEvent>) {
        let mut queue = lock(&self.queue);
        if queue.events.len() >= BUS_EVENT_CAPACITY {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            queue.last_overflow = Some(Instant::now());
        } else {
            queue.events.push_back(event);
            queue.peak = queue.peak.max(queue.events.len());
        }
    }

    fn pressure(&self) -> BusEventQueuePressure {
        let queue = lock(&self.queue);
        BusEventQueuePressure {
            pending: queue.events.len(),
            capacity: BUS_EVENT_CAPACITY,
            peak: queue.peak,
            dropped: self.dropped.load(Ordering::Relaxed),
            last_overflow: queue.last_overflow,
        }
    }
}

struct TxJob {
    request: RequestId,
    frame: CanFrame,
    /// Arm generation at submission; a job from an earlier arm period is
    /// never sent after a disarm and re-arm.
    generation: u64,
}

struct TxShared {
    /// Whether the worker was opened with [`OpenMode::Transmit`].
    allowed: bool,
    armed: AtomicBool,
    /// Bumped by every arm and disarm.
    generation: AtomicU64,
    /// Set only while holding the queue lock (see `submit` / `flush_tx`).
    closed: AtomicBool,
    // Latched for the worker lifetime; recovery requires a fresh measurement.
    bus_off: AtomicBool,
    queue: Mutex<VecDeque<TxJob>>,
    reports: Mutex<VecDeque<TxReport>>,
    dropped_reports: Mutex<u64>,
    worker: Mutex<Option<Thread>>,
}

impl TxShared {
    fn wake(&self) {
        if let Some(thread) = lock(&self.worker).as_ref() {
            thread.unpark();
        }
    }

    fn report(&self, request: RequestId, result: Result<(), TxFault>) {
        let mut reports = lock(&self.reports);
        if reports.len() >= TX_REPORT_CAPACITY {
            reports.pop_front();
            let mut dropped = lock(&self.dropped_reports);
            *dropped = dropped.saturating_add(1);
        }
        reports.push_back(TxReport {
            request,
            at: Instant::now(),
            result,
        });
    }
}

/// Thread-safe control surface for transmission. The UI and the scheduler
/// host use it; they never call the driver. Every worker starts disarmed.
/// The authorized measurement host establishes internal readiness (DEV-DEC-027);
/// it is never persisted.
#[derive(Clone)]
pub struct TxHandle(Arc<TxShared>);

impl TxHandle {
    /// Whether this worker can ever transmit (opened with `OpenMode::Transmit`).
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.0.allowed
            && !self.0.closed.load(Ordering::Acquire)
            && !self.0.bus_off.load(Ordering::Acquire)
    }

    /// Whether transmission is currently armed.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.0.armed.load(Ordering::Acquire) && self.is_available()
    }

    /// Arms transmission for this session. Fails for listen-only workers and
    /// after the worker ended.
    pub fn arm(&self) -> Result<(), TxFault> {
        if !self.0.allowed {
            return Err(TxFault::RxOnly);
        }
        {
            let _queue = lock(&self.0.queue);
            if self.0.closed.load(Ordering::Acquire) {
                return Err(TxFault::Disconnected);
            }
            if self.0.bus_off.load(Ordering::Acquire) {
                return Err(TxFault::BusOff);
            }
            self.0.generation.fetch_add(1, Ordering::AcqRel);
            self.0.armed.store(true, Ordering::Release);
        }
        self.0.wake();
        Ok(())
    }

    /// Disarms immediately; queued frames are reported as `Disarmed` without
    /// being sent. Always available.
    pub fn disarm(&self) {
        {
            let _queue = lock(&self.0.queue);
            self.0.armed.store(false, Ordering::Release);
            self.0.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.0.wake();
    }

    /// Queues one frame for the worker. Never blocks and never touches the
    /// driver. Refused unless armed.
    pub fn submit(&self, request: RequestId, frame: CanFrame) -> Result<(), TxFault> {
        if !self.0.allowed {
            return Err(TxFault::RxOnly);
        }
        {
            // `closed` is checked and set under the queue lock, so a job is
            // either rejected here or drained and reported by `flush_tx`.
            let mut queue = lock(&self.0.queue);
            if self.0.closed.load(Ordering::Acquire) {
                return Err(TxFault::Disconnected);
            }
            if self.0.bus_off.load(Ordering::Acquire) {
                return Err(TxFault::BusOff);
            }
            if !self.0.armed.load(Ordering::Acquire) {
                return Err(TxFault::Disarmed);
            }
            if queue.len() >= TX_QUEUE_CAPACITY {
                return Err(TxFault::QueueFull);
            }
            let generation = self.0.generation.load(Ordering::Acquire);
            queue.push_back(TxJob {
                request,
                frame,
                generation,
            });
        }
        self.0.wake();
        Ok(())
    }

    /// Withdraw requests that are no longer pending in the owning scheduler.
    /// The predicate must be a nonblocking, non-reentrant lookup. The queue
    /// lock serializes withdrawal with worker dequeue: removed frames cannot
    /// be claimed by the worker. Already claimed or driver-accepted frames
    /// cannot be recalled here. The scheduler has already ended the removed
    /// requests, so no additional adapter completion is generated.
    pub fn withdraw_stale(&self, mut pending: impl FnMut(RequestId) -> bool) -> usize {
        let mut queue = lock(&self.0.queue);
        let before = queue.len();
        queue.retain(|job| pending(job.request));
        before - queue.len()
    }

    /// Takes at most `max` reports, oldest first.
    pub fn take_reports(&self, max: usize) -> Vec<TxReport> {
        let mut reports = lock(&self.0.reports);
        let count = max.min(reports.len());
        reports.drain(..count).collect()
    }

    /// Frames waiting for the worker.
    #[must_use]
    pub fn queued(&self) -> usize {
        lock(&self.0.queue).len()
    }
}

/// Resolved physical-to-logical mapping for one capture lifetime.
#[derive(Clone, Copy, Debug)]
pub struct WorkerConfig {
    pub device: Device,
    pub timing: Timing,
    /// `ListenOnly` never transmits; `Transmit` still starts disarmed.
    pub mode: OpenMode,
    pub source: SourceId,
    pub channel: ChannelId,
    pub domain: ClockDomainId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Starting,
    Running,
    Stopped,
    Faulted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Driver(u32),
    InvalidTiming,
    InvalidRecord,
    Frame(CanFrameError),
    SequenceExhausted,
    Session(SessionError),
    Other,
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        match error {
            Error::Driver(status) => Self::Driver(status),
            Error::InvalidTiming => Self::InvalidTiming,
            Error::InvalidRecord => Self::InvalidRecord,
            Error::Frame(error) => Self::Frame(error),
            Error::SequenceExhausted => Self::SequenceExhausted,
            Error::Session(error) => Self::Session(error),
            _ => Self::Other,
        }
    }
}

/// Evidence of an actual empty driver receive poll in this worker's source.
/// The capture owner must separately establish downstream delivery and loss
/// accounting. This does not guarantee that the bus remains quiet.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReceiveDrain {
    /// Number of actual empty driver polls (saturating, never reused).
    pub empty_polls: u64,
    /// Last frame sequence observed at the most recent empty poll.
    pub through_sequence: Option<u64>,
}

/// Fixed-size health snapshot, independent of bounded subscriber queues.
/// Driver overflow reports are counts of reports, not estimates of lost frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Health {
    pub phase: Phase,
    pub received_frames: u64,
    /// Last source-qualified frame sequence returned by the driver.
    pub last_received_sequence: Option<u64>,
    /// Actual receive queue drain evidence, never inferred from elapsed time.
    pub rx_drain: ReceiveDrain,
    pub submitted_frames: u64,
    pub rejected_frames: u64,
    pub driver_overflow_reports: u64,
    pub bus_status_reports: u64,
    pub other_reports: u64,
    pub last_driver_status: Option<u32>,
    pub fault: Option<Fault>,
    pub close_fault: Option<Fault>,
    /// Negotiated channel properties once the channel is open.
    pub caps: Option<ChannelCaps>,
    pub tx_armed: bool,
    /// Frames the driver accepted (not bus completions).
    pub tx_accepted: u64,
    /// Frames refused or failed (including disarmed and queue full).
    pub tx_failed: u64,
    /// Subset of `tx_failed`: the driver queue was full.
    pub tx_queue_full: u64,
    /// Reports dropped because they were not read in time.
    pub tx_reports_dropped: u64,
    pub last_tx_status: Option<u32>,
    /// Controller state, TEC/REC and error-frame count (`Unknown` when the
    /// adapter does not report chip state).
    pub bus: crate::BusHealth,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            phase: Phase::Starting,
            received_frames: 0,
            last_received_sequence: None,
            rx_drain: ReceiveDrain::default(),
            submitted_frames: 0,
            rejected_frames: 0,
            driver_overflow_reports: 0,
            bus_status_reports: 0,
            other_reports: 0,
            last_driver_status: None,
            fault: None,
            close_fault: None,
            caps: None,
            tx_armed: false,
            tx_accepted: 0,
            tx_failed: 0,
            tx_queue_full: 0,
            tx_reports_dropped: 0,
            last_tx_status: None,
            bus: crate::BusHealth::default(),
        }
    }
}

impl Health {
    fn record_frame(&mut self, sequence: u64) {
        self.received_frames = self.received_frames.saturating_add(1);
        self.last_received_sequence = Some(sequence);
    }

    fn record_empty(&mut self) {
        self.rx_drain.empty_polls = self.rx_drain.empty_polls.saturating_add(1);
        self.rx_drain.through_sequence = self.last_received_sequence;
    }

    /// Returns a new, loss-free driver-empty boundary containing a received
    /// frame, strictly after the caller's previous empty-poll counter.
    /// The caller must additionally prove subscriber delivery through this
    /// source sequence, current device health/permission, exclusive routing,
    /// and absence of downstream losses. Relay-assigned sequence numbers
    /// cannot be substituted for the original worker sequence.
    #[must_use]
    pub fn drained_sequence(&self, after_empty_poll: u64) -> Option<u64> {
        if self.phase != Phase::Running
            || self.fault.is_some()
            || self.close_fault.is_some()
            || self.driver_overflow_reports != 0
            || self.rejected_frames != 0
            || self.received_frames != self.submitted_frames
            || self.tx_reports_dropped != 0
            || self.rx_drain.empty_polls <= after_empty_poll
            || self.rx_drain.through_sequence != self.last_received_sequence
        {
            return None;
        }
        self.rx_drain.through_sequence
    }
}

/// A native receive task. The driver context is created, polled and closed
/// on the same thread. No GUI or consumer callback executes there.
pub struct CaptureWorker {
    cancel: Arc<AtomicBool>,
    health: Arc<Mutex<Health>>,
    tx: TxHandle,
    bus_events: Arc<BusEventShared>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureWorker {
    /// Starts asynchronously; open failures are reported through health.
    pub fn start(adapter: Adapter, config: WorkerConfig, input: CaptureInput) -> io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let health = Arc::new(Mutex::new(Health::default()));
        let worker_cancel = Arc::clone(&cancel);
        let worker_health = Arc::clone(&health);
        let shared = Arc::new(TxShared {
            allowed: config.mode == OpenMode::Transmit,
            armed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            bus_off: AtomicBool::new(false),
            queue: Mutex::new(VecDeque::new()),
            reports: Mutex::new(VecDeque::new()),
            dropped_reports: Mutex::new(0),
            worker: Mutex::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let bus_events = Arc::new(BusEventShared::new());
        let worker_bus_events = Arc::clone(&bus_events);
        let thread = thread::Builder::new()
            .name("canexus-hardware".into())
            .spawn(move || {
                run(
                    adapter,
                    config,
                    input,
                    &worker_cancel,
                    &worker_health,
                    &worker_shared,
                    &worker_bus_events,
                );
            })?;
        *lock(&shared.worker) = Some(thread.thread().clone());
        Ok(Self {
            cancel,
            health,
            tx: TxHandle(shared),
            bus_events,
            thread: Some(thread),
        })
    }

    /// Transmission control surface; clone it into the scheduler host.
    pub fn tx(&self) -> TxHandle {
        self.tx.clone()
    }

    /// Hands at most `max` pending bus events (error frames and chip-state
    /// transitions, oldest first) to `sink`. Never blocks on the driver. The
    /// Vector backend reports them; the PCAN and mock shims report none.
    pub fn drain_bus_events(&self, max: usize, mut sink: impl FnMut(Observed<CanBusEvent>)) {
        let mut queue = lock(&self.bus_events.queue);
        let count = max.min(queue.events.len());
        for event in queue.events.drain(..count) {
            sink(event);
        }
    }

    /// Samples current depth, high-water mark and overflow evidence together.
    #[must_use]
    pub fn bus_event_queue_pressure(&self) -> BusEventQueuePressure {
        self.bus_events.pressure()
    }

    /// Bus events lost because the hand-off queue was full (monotonic).
    #[must_use]
    pub fn bus_events_dropped(&self) -> u64 {
        self.bus_events.dropped.load(Ordering::Relaxed)
    }

    /// Reads the latest health even when subscriber queues are full.
    pub fn health(&self) -> Health {
        let mut health = *lock(&self.health);
        health.tx_armed = self.tx.is_armed();
        health.tx_reports_dropped = *lock(&self.tx.0.dropped_reports);
        health
    }

    /// Requests cancellation without blocking the caller.
    pub fn request_stop(&self) {
        self.cancel.store(true, Ordering::Release);
        {
            let _queue = lock(&self.tx.0.queue);
            self.tx.0.closed.store(true, Ordering::Release);
            self.tx.0.armed.store(false, Ordering::Release);
        }
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    /// Joins the receive worker. Call from the session service, not the GUI.
    /// A hung vendor driver is not forcibly terminated by this in-process API.
    pub fn join(&mut self) -> thread::Result<()> {
        self.thread.take().map_or(Ok(()), JoinHandle::join)
    }

    /// Requests stop and waits for close. Stop before stopping CaptureSession.
    pub fn stop(&mut self) -> thread::Result<()> {
        self.request_stop();
        self.join()
    }
}

impl Drop for CaptureWorker {
    /// Requests stop but does not join: a hung vendor driver must not block
    /// the dropping thread. The worker closes the channel itself and the end
    /// guard marks transmission closed; call `stop()` for a joined shutdown.
    fn drop(&mut self) {
        self.request_stop();
    }
}

/// Whether a bus-status poll only repeated the known controller state (the
/// answer to the periodic chip-state request): a chip-state report arrived but
/// neither the state nor the error-frame count changed.
fn is_periodic_repeat(before: &crate::BusHealth, after: &crate::BusHealth) -> bool {
    after.chip_state_reports != before.chip_state_reports
        && after.state == before.state
        && after.error_frames == before.error_frames
}

fn publish(shared: &Mutex<Health>, health: Health) {
    *lock(shared) = health;
}

/// Executes queued frames on the worker thread, the only place that calls
/// the driver transmit function. Arming is re-checked before every frame.
fn service_tx(channel: &mut crate::Channel, tx: &TxShared, health: &mut Health) {
    for _ in 0..MAX_TX_PER_ITERATION {
        let Some(job) = lock(&tx.queue).pop_front() else {
            break;
        };
        let armed = !tx.closed.load(Ordering::Acquire)
            && !tx.bus_off.load(Ordering::Acquire)
            && tx.armed.load(Ordering::Acquire)
            && job.generation == tx.generation.load(Ordering::Acquire);
        if !armed {
            // Not armed, or queued in an earlier arm period: never sent.
            if !tx.armed.load(Ordering::Acquire) {
                channel.disarm_tx();
            }
            health.tx_failed = health.tx_failed.saturating_add(1);
            let fault = if tx.closed.load(Ordering::Acquire) {
                TxFault::Disconnected
            } else if tx.bus_off.load(Ordering::Acquire) {
                TxFault::BusOff
            } else {
                TxFault::Disarmed
            };
            tx.report(job.request, Err(fault));
            continue;
        }
        if !channel.is_tx_armed() && channel.arm_tx().is_err() {
            health.tx_failed = health.tx_failed.saturating_add(1);
            tx.report(job.request, Err(TxFault::RxOnly));
            continue;
        }
        let result = match channel.transmit(&job.frame) {
            Ok(TxOutcome::Accepted) => {
                health.tx_accepted = health.tx_accepted.saturating_add(1);
                Ok(())
            }
            Ok(TxOutcome::QueueFull) => {
                health.tx_queue_full = health.tx_queue_full.saturating_add(1);
                Err(TxFault::QueueFull)
            }
            Err(Error::Driver(code)) => {
                health.last_tx_status = Some(code);
                Err(match code {
                    status::BUS_OFF => TxFault::BusOff,
                    status::DISCONNECTED => TxFault::Disconnected,
                    status::BAD_FRAME => TxFault::InvalidFrame,
                    other => TxFault::Driver(other),
                })
            }
            Err(Error::TxDisarmed) => Err(TxFault::Disarmed),
            Err(Error::TxUnavailable) => Err(TxFault::RxOnly),
            Err(Error::FrameNotSupported) => Err(TxFault::InvalidFrame),
            Err(_) => Err(TxFault::Disconnected),
        };
        if result.is_err() {
            health.tx_failed = health.tx_failed.saturating_add(1);
        }
        if result == Err(TxFault::BusOff) {
            channel.disarm_tx();
            revoke_bus_off(tx, health);
            tx.report(job.request, result);
            break;
        }
        if result == Err(TxFault::Disconnected) {
            channel.disarm_tx();
            health.fault = Some(Fault::Driver(status::DISCONNECTED));
            tx.report(job.request, result);
            flush_tx(tx, health);
            break;
        }
        tx.report(job.request, result);
    }
}

/// Permanently revokes transmission while leaving receive health observable.
fn revoke_bus_off(tx: &TxShared, health: &mut Health) {
    let mut queue = lock(&tx.queue);
    tx.bus_off.store(true, Ordering::Release);
    tx.armed.store(false, Ordering::Release);
    while let Some(job) = queue.pop_front() {
        health.tx_failed = health.tx_failed.saturating_add(1);
        tx.report(job.request, Err(TxFault::BusOff));
    }
}

/// Reports every still-queued frame as failed; used when the worker ends.
fn flush_tx(tx: &TxShared, health: &mut Health) {
    let mut queue = lock(&tx.queue);
    tx.closed.store(true, Ordering::Release);
    tx.armed.store(false, Ordering::Release);
    while let Some(job) = queue.pop_front() {
        health.tx_failed = health.tx_failed.saturating_add(1);
        tx.report(job.request, Err(TxFault::Disconnected));
    }
}

/// Marks the worker closed and reports queued frames even if `run` panics.
struct EndGuard<'a> {
    tx: &'a TxShared,
    health: &'a Mutex<Health>,
}

impl Drop for EndGuard<'_> {
    fn drop(&mut self) {
        let mut health = Health::default();
        flush_tx(self.tx, &mut health);
        if thread::panicking() {
            let mut shared = lock(self.health);
            shared.phase = Phase::Faulted;
            shared.fault = Some(Fault::Other);
        }
    }
}

fn run(
    adapter: Adapter,
    config: WorkerConfig,
    input: CaptureInput,
    cancel: &AtomicBool,
    shared: &Mutex<Health>,
    tx: &TxShared,
    bus_events: &BusEventShared,
) {
    let _end = EndGuard { tx, health: shared };
    let mut health = Health::default();
    if cancel.load(Ordering::Acquire) {
        health.phase = Phase::Stopped;
        flush_tx(tx, &mut health);
        publish(shared, health);
        return;
    }
    let mut channel = match adapter.open_with_mode(
        config.device,
        config.timing,
        config.mode,
        config.source,
        config.channel,
        config.domain,
    ) {
        Ok(channel) => channel,
        Err(error) => {
            health.phase = Phase::Faulted;
            if let Error::Driver(code) = &error {
                health.last_driver_status = Some(*code);
            }
            health.fault = Some(error.into());
            flush_tx(tx, &mut health);
            publish(shared, health);
            return;
        }
    };
    let generation = input.generation();
    health.caps = Some(channel.caps());
    health.phase = Phase::Running;
    publish(shared, health);

    'capture: while !cancel.load(Ordering::Acquire) {
        service_tx(&mut channel, tx, &mut health);
        if health.fault.is_some() {
            break;
        }
        let mut idle = false;
        for _ in 0..MAX_DRAIN {
            if cancel.load(Ordering::Acquire) {
                break 'capture;
            }
            match channel.poll() {
                Ok(Poll::Empty) => {
                    health.record_empty();
                    idle = true;
                    break;
                }
                Ok(Poll::Frame(frame)) => {
                    health.record_frame(frame.id.sequence);
                    match input.submit(generation, frame) {
                        Ok(()) => {
                            health.submitted_frames = health.submitted_frames.saturating_add(1);
                        }
                        Err(SessionError::Ingest(
                            IngestError::BatchBudgetExhausted | IngestError::BatchAllocationFailed,
                        )) => {
                            // The session has already accounted for failed admission.
                            health.rejected_frames = health.rejected_frames.saturating_add(1);
                        }
                        Err(error) => {
                            health.rejected_frames = health.rejected_frames.saturating_add(1);
                            health.fault = Some(Fault::Session(error));
                            break 'capture;
                        }
                    }
                }
                Ok(Poll::Overflow(status)) => {
                    health.driver_overflow_reports =
                        health.driver_overflow_reports.saturating_add(1);
                    health.last_driver_status = Some(status);
                }
                Ok(Poll::BusStatus(status)) => {
                    if let Some(event) = channel.take_bus_event() {
                        bus_events.push(event);
                    }
                    // The periodic chip-state reply repeats the known state;
                    // it must neither inflate the report count nor hide an
                    // earlier overflow/other status. State changes, error
                    // frames and non-chip-state reports still count.
                    let bus = channel.bus_health();
                    let repeat = is_periodic_repeat(&health.bus, &bus);
                    health.bus = bus;
                    if status == status::BUS_OFF || bus.state == crate::BusState::BusOff {
                        channel.disarm_tx();
                        revoke_bus_off(tx, &mut health);
                    }
                    if !repeat {
                        health.bus_status_reports = health.bus_status_reports.saturating_add(1);
                        health.last_driver_status = Some(status);
                    }
                }
                Ok(Poll::Other(status)) => {
                    health.other_reports = health.other_reports.saturating_add(1);
                    health.last_driver_status = Some(status);
                }
                Err(error) => {
                    health.fault = Some(error.into());
                    break 'capture;
                }
            }
        }
        health.bus = channel.bus_health();
        publish(shared, health);
        if idle && lock(&tx.queue).is_empty() {
            thread::park_timeout(IDLE_WAIT);
        }
    }

    flush_tx(tx, &mut health);
    if let Err(error) = channel.close() {
        health.close_fault = Some(error.into());
    }
    health.phase = if health.fault.is_some() || health.close_fault.is_some() {
        Phase::Faulted
    } else {
        Phase::Stopped
    };
    publish(shared, health);
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        transmit::{TargetKind, TxAuthorization, TxConfig, TxJobSpec, TxScheduler},
    };

    fn handle() -> TxHandle {
        TxHandle(Arc::new(TxShared {
            allowed: true,
            armed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            bus_off: AtomicBool::new(false),
            queue: Mutex::new(VecDeque::new()),
            reports: Mutex::new(VecDeque::new()),
            dropped_reports: Mutex::new(0),
            worker: Mutex::new(None),
        }))
    }

    #[test]
    fn bus_event_queue_pressure_distinguishes_full_and_dropped() {
        let shared = BusEventShared::new();
        let event = Observed {
            id: canexus_core::event::RawEventId {
                source: SourceId::new(1),
                sequence: 0,
            },
            channel: ChannelId::new(0),
            direction: canexus_core::event::EventDirection::Rx,
            timestamp: canexus_core::time::EventTimestamp::new(
                0,
                ClockDomainId::new(1),
                canexus_core::time::TimestampResolution::new(1, 1).unwrap(),
                canexus_core::time::TimestampOrigin::Hardware,
                canexus_core::time::TimestampQuality::Uncorrelated,
            ),
            value: CanBusEvent::ErrorFrame {
                kind: canexus_core::can::bus_event::CanErrorKind::Unspecified,
            },
        };
        for _ in 0..BUS_EVENT_CAPACITY {
            shared.push(event);
        }
        let full = shared.pressure();
        assert_eq!(full.pending, full.capacity);
        assert_eq!(full.peak, full.capacity);
        assert_eq!(full.dropped, 0);
        assert!(full.last_overflow.is_none());
        shared.push(event);
        let overflow = shared.pressure();
        assert_eq!(overflow.dropped, 1);
        assert!(overflow.last_overflow.is_some());
        lock(&shared.queue).events.clear();
        let drained = shared.pressure();
        assert_eq!(drained.pending, 0);
        assert_eq!(drained.peak, BUS_EVENT_CAPACITY);
        assert_eq!(drained.dropped, 1);
    }

    fn request() -> (RequestId, CanFrame) {
        let channel = ChannelId::new(1);
        let frame =
            CanFrame::new(CanId::standard(1).unwrap(), CanFrameFlags::CLASSIC, 0, &[]).unwrap();
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(channel, TargetKind::Physical)
            .unwrap();
        let auth = TxAuthorization::new([channel]).with_allow_physical(true);
        scheduler
            .start(TxJobSpec::OneShot { channel, frame }, &auth, Duration::ZERO)
            .unwrap();
        let request = scheduler.poll(Duration::ZERO).unwrap().remove(0);
        (request.request, frame)
    }

    #[test]
    fn driver_drain_requires_a_new_empty_poll_and_no_new_unobserved_frame() {
        let mut health = Health {
            phase: Phase::Running,
            ..Health::default()
        };
        assert_eq!(health.drained_sequence(0), None);
        health.record_empty();
        assert_eq!(health.drained_sequence(0), None);
        health.record_frame(0);
        health.submitted_frames = 1;
        assert_eq!(health.drained_sequence(0), None);
        health.record_empty();
        assert_eq!(health.drained_sequence(1), Some(0));
        assert_eq!(health.drained_sequence(2), None);
        health.record_frame(1);
        health.submitted_frames = 2;
        assert_eq!(health.drained_sequence(1), None);
        health.record_empty();
        assert_eq!(health.drained_sequence(2), Some(1));
        health.driver_overflow_reports = 1;
        assert_eq!(health.drained_sequence(2), None);
    }

    #[test]
    fn driver_drain_refuses_rejected_frames_report_loss_and_stopped_worker() {
        let mut healthy = Health {
            phase: Phase::Running,
            ..Health::default()
        };
        healthy.record_frame(5);
        healthy.record_empty();
        assert_eq!(healthy.drained_sequence(0), None);
        healthy.submitted_frames = 1;
        assert_eq!(healthy.drained_sequence(0), Some(5));
        for health in [
            Health {
                rejected_frames: 1,
                ..healthy
            },
            Health {
                tx_reports_dropped: 1,
                ..healthy
            },
            Health {
                phase: Phase::Stopped,
                ..healthy
            },
            Health {
                fault: Some(Fault::Other),
                ..healthy
            },
        ] {
            assert_eq!(health.drained_sequence(0), None);
        }
    }

    #[test]
    fn periodic_chip_state_replies_are_not_new_bus_status() {
        use crate::{BusHealth, BusState};
        let known = BusHealth {
            state: BusState::ErrorActive,
            chip_state_reports: 1,
            ..BusHealth::default()
        };
        let again = BusHealth {
            chip_state_reports: 2,
            tx_errors: 3,
            ..known
        };
        assert!(is_periodic_repeat(&known, &again));
        let changed = BusHealth {
            state: BusState::ErrorPassive,
            ..again
        };
        assert!(!is_periodic_repeat(&again, &changed));
        let first = BusHealth {
            state: BusState::ErrorActive,
            chip_state_reports: 1,
            ..BusHealth::default()
        };
        assert!(!is_periodic_repeat(&BusHealth::default(), &first));
        let error_frame = BusHealth {
            error_frames: 1,
            ..again
        };
        assert!(!is_periodic_repeat(&again, &error_frame));
        // A non-chip-state report (for example a failed transmission flag).
        assert!(!is_periodic_repeat(&again, &again));
    }

    #[test]
    fn jobs_from_an_earlier_arm_period_are_stale_after_rearm() {
        let tx = handle();
        let (id, frame) = request();
        tx.arm().unwrap();
        tx.submit(id, frame).unwrap();
        tx.disarm();
        tx.arm().unwrap();
        let job = lock(&tx.0.queue).pop_front().unwrap();
        assert_ne!(job.generation, tx.0.generation.load(Ordering::Acquire));
        tx.submit(id, frame).unwrap();
        let fresh = lock(&tx.0.queue).pop_front().unwrap();
        assert_eq!(fresh.generation, tx.0.generation.load(Ordering::Acquire));
    }

    #[test]
    fn bus_off_revokes_pending_and_future_requests_for_worker_lifetime() {
        let tx = handle();
        let (id, frame) = request();
        tx.arm().unwrap();
        tx.submit(id, frame).unwrap();
        let mut health = Health::default();
        revoke_bus_off(&tx.0, &mut health);
        assert_eq!(health.tx_failed, 1);
        assert_eq!(tx.queued(), 0);
        assert!(!tx.is_armed());
        assert!(!tx.is_available());
        assert_eq!(tx.arm(), Err(TxFault::BusOff));
        assert_eq!(tx.submit(id, frame), Err(TxFault::BusOff));
        let reports = tx.take_reports(8);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].request, id);
        assert_eq!(reports[0].result, Err(TxFault::BusOff));
        tx.disarm();
        assert_eq!(tx.arm(), Err(TxFault::BusOff));
    }

    #[test]
    fn submit_after_close_is_refused_and_queued_jobs_are_reported() {
        let tx = handle();
        let (id, frame) = request();
        tx.arm().unwrap();
        tx.submit(id, frame).unwrap();
        flush_tx(&tx.0, &mut Health::default());
        assert_eq!(tx.submit(id, frame), Err(TxFault::Disconnected));
        let reports = tx.take_reports(8);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].result, Err(TxFault::Disconnected));
        assert_eq!(tx.queued(), 0);
    }

    #[test]
    fn scheduler_withdrawal_removes_only_unclaimed_frames() {
        let tx = handle();
        tx.arm().unwrap();
        let channel = ChannelId::new(1);
        let (_, frame) = request();
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(channel, TargetKind::Physical)
            .unwrap();
        let auth = TxAuthorization::new([channel]).with_allow_physical(true);
        for _ in 0..3 {
            scheduler
                .start(TxJobSpec::OneShot { channel, frame }, &auth, Duration::ZERO)
                .unwrap();
        }
        let requests = scheduler.poll(Duration::ZERO).unwrap();
        for request in &requests {
            tx.submit(request.request, request.frame).unwrap();
        }
        // Simulate a worker which has already claimed the first request.
        let claimed = lock(&tx.0.queue).pop_front().unwrap();
        assert_eq!(claimed.request, requests[0].request);
        scheduler.withdraw_job(requests[0].job);
        scheduler.withdraw_job(requests[1].job);
        // Notification delivery is not required for safe queue reconciliation.
        scheduler.drain_cancelled();
        assert_eq!(tx.withdraw_stale(|id| scheduler.is_request_pending(id)), 1);
        assert_eq!(tx.queued(), 1);
        assert_eq!(
            lock(&tx.0.queue).front().unwrap().request,
            requests[2].request
        );
        assert!(tx.take_reports(8).is_empty());
        assert!(tx.is_armed());
        assert_eq!(tx.withdraw_stale(|id| scheduler.is_request_pending(id)), 0);
        scheduler.stop_all();
        assert_eq!(tx.withdraw_stale(|id| scheduler.is_request_pending(id)), 1);
        assert_eq!(tx.queued(), 0);
    }
}
