//! RAM-only, headless capture sessions with source-local typed batches.
//!
//! The session owns staging, publication and the flush worker. One lock orders
//! frame admission, timer expiry, subscription changes and stop. An observation
//! is accepted when ingestion stages it. The first staged observation starts
//! the flush interval. A new subscription starts at the next batch boundary;
//! detaching excludes that subscription from the current partial batch.
//!
//! Each start creates a fresh process-local generation, including on reconnect
//! with the same source IDs. Preserve it with asynchronous observations and
//! use it together with a batch's raw event IDs. The timer is scoped to its
//! original session. Stop fences admission, publishes each accepted tail once
//! and gives receivers a bounded interval to take queued batches.

use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, RecvTimeoutError},
        Arc, Condvar, Mutex, OnceLock, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    can::CanFrame,
    event::{
        ethernet::{
            synthetic::{SyntheticError, VirtualEthernetAdapter},
            EthernetFrame, EthernetFrameError, FcsPresence,
        },
        Observed, RawEventId,
    },
    ingest::{
        BatchBudget, BatchLoss, BoundedIngest, BudgetedBytes, ConsumerStats, IngestConfig,
        IngestError, IngestStats, LossReason, OverflowPolicy, PayloadError, SharedBatch,
    },
    time::{correlation::ClockEpoch, ClockDomainId},
    virtual_can::{VirtualCanAdapter, VirtualCanError},
    SourceId,
};

pub mod provider;

#[cfg(feature = "publication-benchmark")]
mod publication_latency;
#[cfg(feature = "publication-benchmark")]
pub use publication_latency::PublicationLatency;

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Lifetime identity for observations, results and subscriptions.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Generation(u64);

impl Generation {
    /// A new identity for observers of frames that no capture session
    /// delivers, such as those of a recording. `None` when all are used up.
    #[must_use]
    pub fn unique() -> Option<Self> {
        NEXT_GENERATION
            .try_update(Relaxed, Relaxed, |next| next.checked_add(1))
            .map(Self)
            .ok()
    }

    /// Process-local identity for foreign capture consumers. Not persistent.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Creates a clock epoch for a counter that remained uninterrupted for
    /// this entire capture session.
    ///
    /// Use this identity when applying calibrated correlation to a captured
    /// timestamp. If a device clock resets or reconnects during the session,
    /// the caller must track that lifecycle and use a separate epoch identity.
    /// Keep session-derived epochs in a namespace separate from epochs assigned
    /// by other systems. Session generations are process-local and are neither
    /// globally unique nor suitable for persistence across process restarts.
    #[must_use]
    pub const fn clock_epoch(self, domain: ClockDomainId) -> ClockEpoch {
        ClockEpoch {
            domain,
            generation: self.0,
        }
    }
}

/// Chooses the monotonic clock used for flush deadlines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlushClock {
    /// Monotonic host time. The worker waits for deadlines independently of input.
    RealTime,
    /// Elapsed time advanced by the owner through [CaptureSession::advance_clock].
    Manual,
}

/// Limits and scheduling policy for all sources in a session.
#[derive(Clone, Copy, Debug)]
pub struct SessionConfig {
    /// Batch size and per-source subscriber and queue limits.
    pub ingest: IngestConfig,
    /// Maximum staging interval after the first accepted observation.
    pub flush_after: Duration,
    /// Maximum receiver drain wait in monotonic host time, including in manual mode.
    pub stop_grace: Duration,
    /// Clock used to schedule partial publication.
    pub clock: FlushClock,
}

/// Failure to construct or start a capture session.
#[derive(Debug)]
pub enum StartError {
    /// At least one source is required, and each source must be unique.
    InvalidSources,
    /// A producer cannot be configured with the requested limits.
    Ingest(IngestError),
    /// No more unique generations are available in this process.
    GenerationExhausted,
    /// The operating system could not create the timer worker.
    Worker(io::Error),
}

/// A rejected session operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionError {
    /// The operation carries a different session generation.
    StaleGeneration,
    /// The session no longer accepts input or subscriptions.
    Stopped,
    /// The source is not configured in this session.
    UnknownSource,
    /// The ingest limits prevented admission or subscription.
    Ingest(IngestError),
    /// The virtual adapter rejected the requested operation.
    VirtualCan(VirtualCanError),
    /// The virtual Ethernet fixture rejected the requested operation.
    VirtualEthernet(SyntheticError),
    /// Supplied Ethernet bytes do not form a supported MAC frame without FCS.
    EthernetFrame(EthernetFrameError),
    /// A valid Ethernet observation could not acquire backing storage.
    Payload(PayloadError),
    /// The clock cannot be advanced manually or the requested time decreased.
    InvalidClockAdvance,
}

/// Lifecycle exposed independently of subscriber queues.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPhase {
    /// Input and subscription changes are allowed.
    Running,
    /// Input is fenced and subscribers may still take queued batches.
    Draining,
    /// Final outcome is available and all receiver queues are empty.
    Stopped,
}

/// Identity of a subscription within a generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SubscriptionId(u64);

impl SubscriptionId {
    /// Receiver identity within its capture generation. Not persistent.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A delivery with the generation required to interpret its raw observation IDs.
#[derive(Debug)]
pub struct TypedCaptureBatch<T> {
    /// Session that published the observations.
    pub generation: Generation,
    /// Immutable observations shared by every receiver of the batch.
    pub batch: SharedBatch<T>,
}

/// Existing CAN delivery type; the frame layout and API are unchanged.
pub type CaptureBatch = TypedCaptureBatch<CanFrame>;

/// Ethernet delivery with byte-budgeted, immutable MAC capture backing.
pub type EthernetCaptureBatch = TypedCaptureBatch<BudgetedBytes>;

/// A source-side rejection before inline batch admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PayloadRejection {
    /// Source-local identity of the rejected observation.
    pub id: RawEventId,
    /// Backing storage failure.
    pub error: PayloadError,
}

/// Producer health, separately from per-receiver delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceStatus {
    /// Source of the observations.
    pub source: SourceId,
    /// Admission, publication and latest rejection. Unrouted counts refer to
    /// events published with no attached receiver.
    pub ingest: IngestStats,
    /// Accepted observations that no receiver can take yet.
    pub staged_events: usize,
    /// Inline batch or payload backing rejections caused by shared-budget exhaustion.
    pub budget_rejections: u64,
    /// Valid observations rejected before staging due to payload allocation.
    pub payload_rejections: u64,
    /// Most recent payload backing rejection, independent of inline rejection.
    pub last_payload_rejection: Option<PayloadRejection>,
    /// Queue overflow losses for receivers detached before stop fenced input.
    pub detached_overflow_events: u64,
    /// Queued observations discarded when those receivers detached.
    pub detached_discarded_events: u64,
}

/// Out-of-band health for one receiver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubscriptionStatus {
    /// Subscription within the snapshot's generation.
    pub id: SubscriptionId,
    /// Source of every observation in this queue.
    pub source: SourceId,
    /// Cumulative enqueue and loss counters, including discarded queued batches.
    pub delivery: ConsumerStats,
    /// Observations dropped because this receiver's queue was full.
    pub overflow_events: u64,
    /// Observations discarded from the queue on stop or detach.
    pub discarded_events: u64,
    /// Observations taken by the receiver, regardless of downstream processing.
    pub received_events: u64,
    /// Observations still waiting for the receiver.
    pub pending_events: u64,
    /// Largest number of queued batches observed for this receiver.
    /// Retained after the queue drains or the receiver detaches.
    pub peak_pending_batches: usize,
    /// The receiver asked for data at least once.
    pub asked: bool,
}

/// Session snapshot, including a frozen copy at the end of stop.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionStatus {
    /// Lifetime identity for all source and receiver information.
    pub generation: Generation,
    /// Current lifecycle.
    pub phase: SessionPhase,
    /// Cumulative producer health by source.
    pub sources: Vec<SourceStatus>,
    /// Health of current subscriptions, or those present when stop fenced input.
    pub subscriptions: Vec<SubscriptionStatus>,
    /// At least one subscribed delivery was lost or discarded in this session.
    /// Source rejections and unwatched data have their own producer counters.
    pub incomplete_delivery: bool,
}

/// Owns one capture lifetime and its timer worker. Dropping it stops capture.
pub struct TypedCaptureSession<T: Send + Sync + 'static> {
    shared: Arc<Shared<T>>,
    worker: Option<JoinHandle<()>>,
}

/// The existing CAN session API and allocation-free CAN payload type.
pub type CaptureSession = TypedCaptureSession<CanFrame>;

/// A session using the same lifecycle and queues with byte-budgeted Ethernet.
pub type EthernetCaptureSession = TypedCaptureSession<BudgetedBytes>;

impl CaptureSession {
    /// Starts a RAM-only CAN session.
    pub fn start(
        config: SessionConfig,
        budget: BatchBudget,
        sources: &[SourceId],
    ) -> Result<Self, StartError> {
        Self::start_typed(config, budget, sources)
    }
}

impl EthernetCaptureSession {
    /// Starts a RAM-only Ethernet session using the same typed runtime.
    pub fn start(
        config: SessionConfig,
        budget: BatchBudget,
        sources: &[SourceId],
    ) -> Result<Self, StartError> {
        Self::start_typed(config, budget, sources)
    }
}

impl<T: Send + Sync + 'static> TypedCaptureSession<T> {
    /// Starts a RAM-only session. All sources charge the supplied budget,
    /// which callers may also share with other sessions.
    fn start_typed(
        config: SessionConfig,
        budget: BatchBudget,
        sources: &[SourceId],
    ) -> Result<Self, StartError> {
        if sources.is_empty() {
            return Err(StartError::InvalidSources);
        }
        let mut producers = HashMap::new();
        for &source in sources {
            if producers.contains_key(&source) {
                return Err(StartError::InvalidSources);
            }
            producers.insert(
                source,
                Producer::new(source, config.ingest, budget.clone())?,
            );
        }
        let generation = Generation::unique().ok_or(StartError::GenerationExhausted)?;
        let shared = Arc::new(Shared {
            generation,
            config,
            budget,
            started: Instant::now(),
            changed: Condvar::new(),
            state: Mutex::new(State {
                producers,
                subscribers: HashMap::new(),
                next_subscription: 0,
                manual_time: Duration::ZERO,
                draining_since: None,
                completed: None,
                incomplete_delivery: false,
            }),
        });
        let timer = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("canexus-capture-flush".into())
            .spawn(move || timer.run_timer())
            .map_err(StartError::Worker)?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Creates an input handle scoped to this generation.
    #[must_use]
    pub fn input(&self) -> TypedCaptureInput<T> {
        TypedCaptureInput {
            generation: self.shared.generation,
            shared: Arc::downgrade(&self.shared),
        }
    }

    /// Registers a receiver for future batches of one source. Any partial
    /// batch is published to existing receivers before the new receiver joins.
    pub fn subscribe(
        &self,
        source: SourceId,
        queue_batches: usize,
    ) -> Result<TypedSubscription<T>, SessionError> {
        self.subscribe_inner(source, queue_batches, None)
    }

    /// Register a channel-filtered receiver without copying capture storage.
    ///
    /// Only batches containing matching observations occupy queue slots, and
    /// counters count matching observations. Received shared batches may also
    /// contain other channels; the internal caller must filter before export.
    pub(crate) fn subscribe_channel(
        &self,
        source: SourceId,
        channel: crate::event::ChannelId,
        queue_batches: usize,
    ) -> Result<TypedSubscription<T>, SessionError> {
        self.subscribe_inner(source, queue_batches, Some(channel))
    }

    fn subscribe_inner(
        &self,
        source: SourceId,
        queue_batches: usize,
        channel: Option<crate::event::ChannelId>,
    ) -> Result<TypedSubscription<T>, SessionError> {
        let mut state = self.shared.state.lock().expect("capture state");
        state.require_running()?;
        let limits = self.shared.config.ingest;
        if queue_batches == 0 || queue_batches > limits.max_queue_batches() {
            return Err(SessionError::Ingest(IngestError::QueueLimitExceeded));
        }
        if !state.producers.contains_key(&source) {
            return Err(SessionError::UnknownSource);
        }
        let subscribed = state
            .subscribers
            .values()
            .filter(|entry| entry.status.source == source)
            .count();
        if subscribed >= limits.max_consumers() {
            return Err(SessionError::Ingest(IngestError::ConsumerLimitReached));
        }
        let id = SubscriptionId(state.next_subscription);
        state.next_subscription = state
            .next_subscription
            .checked_add(1)
            .ok_or(SessionError::Ingest(IngestError::ConsumerLimitReached))?;
        state.flush(source);
        state
            .subscribers
            .insert(id, Subscriber::new(id, source, queue_batches, channel));
        self.shared.changed.notify_all();
        Ok(TypedSubscription {
            id,
            shared: Arc::clone(&self.shared),
            detached: OnceLock::new(),
        })
    }

    /// Advances the manual flush clock. The running timer worker handles
    /// outstanding deadlines, including when no input follows.
    pub fn advance_clock(&self, elapsed: Duration) -> Result<(), SessionError> {
        let mut state = self.shared.state.lock().expect("capture state");
        state.require_running()?;
        if self.shared.config.clock != FlushClock::Manual || elapsed < state.manual_time {
            return Err(SessionError::InvalidClockAdvance);
        }
        state.manual_time = elapsed;
        self.shared.changed.notify_all();
        Ok(())
    }

    /// Snapshots benchmark-only latency from capture input entry through batch fan-out.
    ///
    /// The start point is before the session lock, so `poll_virtual` samples
    /// include virtual-adapter polling. Use `submit` for preacquired events.
    #[cfg(feature = "publication-benchmark")]
    #[must_use]
    pub fn publication_latency(&self) -> PublicationLatency {
        let state = self.shared.state.lock().expect("capture state");
        let mut total = PublicationLatency::default();
        for producer in state.producers.values() {
            total.merge(&producer.latency);
        }
        total
    }

    /// Reads lifecycle and counters even when every data queue is full.
    #[must_use]
    pub fn status(&self) -> SessionStatus {
        let mut state = self.shared.state.lock().expect("capture state");
        self.shared.complete_if_ready(&mut state).map_or_else(
            || state.snapshot(self.shared.generation),
            |completed| (*completed).clone(),
        )
    }

    /// Fences input, publishes accepted tails once and waits up to the drain
    /// grace for receivers to take queued items. At expiry, remaining items
    /// are discarded and counted. An already checked-out batch never delays
    /// stop and retains its budget charge until its final owner drops it.
    /// Calls share one drain deadline and return the same completion snapshot.
    pub fn stop(&self) -> Arc<SessionStatus> {
        let mut state = self.shared.state.lock().expect("capture state");
        if state.draining_since.is_none() {
            state.draining_since = Some(Instant::now());
            state.shutdown();
            self.shared.changed.notify_all();
        }
        loop {
            if let Some(completed) = self.shared.complete_if_ready(&mut state) {
                return completed;
            }
            let remaining = self.shared.drain_remaining(&state).expect("draining");
            state = self.shared.wait(state, remaining);
        }
    }
}

impl<T: Send + Sync + 'static> Drop for TypedCaptureSession<T> {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            worker.join().expect("capture timer worker");
        }
    }
}

/// Cloneable, generation-scoped entry point for virtual adapter input.
pub struct TypedCaptureInput<T> {
    generation: Generation,
    shared: Weak<Shared<T>>,
}

/// Existing CAN input handle.
pub type CaptureInput = TypedCaptureInput<CanFrame>;

/// Generation-scoped input for borrowed Ethernet MAC bytes.
pub type EthernetCaptureInput = TypedCaptureInput<BudgetedBytes>;

impl<T> Clone for TypedCaptureInput<T> {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            shared: self.shared.clone(),
        }
    }
}

impl<T> TypedCaptureInput<T> {
    /// Captures the identity to attach to asynchronous results.
    #[must_use]
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    fn resolve(&self, generation: Generation) -> Result<Arc<Shared<T>>, SessionError> {
        if generation != self.generation {
            return Err(SessionError::StaleGeneration);
        }
        self.shared.upgrade().ok_or(SessionError::Stopped)
    }
}

impl CaptureInput {
    /// Accepts one result scoped at the time the work was scheduled.
    /// Stale results are rejected before any producer state changes.
    pub fn submit(
        &self,
        generation: Generation,
        event: Observed<CanFrame>,
    ) -> Result<(), SessionError> {
        #[cfg(feature = "publication-benchmark")]
        let received_at = Instant::now();
        let shared = self.resolve(generation)?;
        let mut state = shared.state.lock().expect("capture state");
        state.require_running()?;
        shared.admit(
            &mut state,
            event,
            #[cfg(feature = "publication-benchmark")]
            received_at,
        )
    }

    /// Advances the adapter's synthetic clock and admits at most one due
    /// observation, as an ordered operation against stop. The caller owns and
    /// starts the adapter, preserves its original session generation and
    /// should poll until this returns `Ok(false)`.
    /// An admission error consumes that observation and is reported in health.
    pub fn poll_virtual(
        &self,
        generation: Generation,
        adapter: &mut VirtualCanAdapter<'_>,
        ticks: u64,
    ) -> Result<bool, SessionError> {
        #[cfg(feature = "publication-benchmark")]
        let received_at = Instant::now();
        let shared = self.resolve(generation)?;
        let mut state = shared.state.lock().expect("capture state");
        state.require_running()?;
        if !state.producers.contains_key(&adapter.source()) {
            return Err(SessionError::UnknownSource);
        }
        adapter
            .advance_to(ticks)
            .map_err(SessionError::VirtualCan)?;
        let Some(event) = adapter.next_due().map_err(SessionError::VirtualCan)? else {
            return Ok(false);
        };
        shared.admit(
            &mut state,
            event,
            #[cfg(feature = "publication-benchmark")]
            received_at,
        )?;
        Ok(true)
    }
}

impl EthernetCaptureInput {
    /// Accepts a valid captured Ethernet MAC frame without FCS.
    ///
    /// Generation, lifecycle and source are checked before copying or allocating.
    /// The caller assigns raw sequences, including for rejected observations.
    /// A structural error is invalid input, not a budget rejection. Valid bytes
    /// are copied once into the session's own budget; subscribers share them.
    pub fn submit(
        &self,
        generation: Generation,
        event: Observed<&[u8]>,
    ) -> Result<(), SessionError> {
        self.submit_with_hook(generation, event, || {})
    }

    /// Payload allocation and copy run outside the state lock; state is
    /// re-validated at admission and the payload refunds its budget on drop.
    fn submit_with_hook(
        &self,
        generation: Generation,
        event: Observed<&[u8]>,
        after_alloc: impl FnOnce(),
    ) -> Result<(), SessionError> {
        #[cfg(feature = "publication-benchmark")]
        let received_at = Instant::now();
        let shared = self.resolve(generation)?;
        shared.admit_ethernet_event(
            event,
            after_alloc,
            #[cfg(feature = "publication-benchmark")]
            received_at,
        )
    }

    /// Advances a virtual Ethernet source and admits at most one observation.
    ///
    /// The generation, lifecycle and source are checked before the fixture
    /// advances. A backing or batch admission failure consumes the fixture
    /// and is reported in session health, just as on the virtual CAN path.
    pub fn poll_virtual(
        &self,
        generation: Generation,
        adapter: &mut VirtualEthernetAdapter<'_>,
        ticks: u64,
    ) -> Result<bool, SessionError> {
        self.poll_virtual_with_hook(generation, adapter, ticks, || {})
    }

    fn poll_virtual_with_hook(
        &self,
        generation: Generation,
        adapter: &mut VirtualEthernetAdapter<'_>,
        ticks: u64,
        after_alloc: impl FnOnce(),
    ) -> Result<bool, SessionError> {
        #[cfg(feature = "publication-benchmark")]
        let received_at = Instant::now();
        let shared = self.resolve(generation)?;
        let checkpoint = adapter.checkpoint();
        let event = {
            let state = shared.state.lock().expect("capture state");
            state.require_running()?;
            if !state.producers.contains_key(&adapter.source()) {
                return Err(SessionError::UnknownSource);
            }
            let Some(event) = adapter.poll(ticks).map_err(SessionError::VirtualEthernet)? else {
                return Ok(false);
            };
            event
        };
        // Fixture advancement is fenced atomically above; parsing and payload
        // backing are shared with direct admission and run outside the lock.
        let admission = shared.admit_ethernet_event(
            event,
            after_alloc,
            #[cfg(feature = "publication-benchmark")]
            received_at,
        );
        if matches!(admission, Err(SessionError::Stopped)) {
            adapter.restore_checkpoint(checkpoint);
        }
        admission?;
        Ok(true)
    }
}

impl Shared<BudgetedBytes> {
    fn admit_ethernet_event(
        &self,
        event: Observed<&[u8]>,
        after_alloc: impl FnOnce(),
        #[cfg(feature = "publication-benchmark")] received_at: Instant,
    ) -> Result<(), SessionError> {
        {
            let state = self.state.lock().expect("capture state");
            state.require_running()?;
            if !state.producers.contains_key(&event.id.source) {
                return Err(SessionError::UnknownSource);
            }
        }
        EthernetFrame::parse(event.value, FcsPresence::Absent)
            .map_err(SessionError::EthernetFrame)?;
        let allocated = BudgetedBytes::try_from_slice(&self.budget, event.value);
        after_alloc();
        let mut state = self.state.lock().expect("capture state");
        // On failure below, `allocated` drops and returns its budget.
        state.require_running()?;
        let value = match allocated {
            Ok(value) => value,
            Err(error) => {
                let producer = state
                    .producers
                    .get_mut(&event.id.source)
                    .ok_or(SessionError::UnknownSource)?;
                producer.payload_rejections = producer.payload_rejections.saturating_add(1);
                producer.last_payload_rejection = Some(PayloadRejection {
                    id: event.id,
                    error,
                });
                if error == PayloadError::BudgetExhausted {
                    producer.budget_rejections = producer.budget_rejections.saturating_add(1);
                }
                return Err(SessionError::Payload(error));
            }
        };
        self.admit(
            &mut state,
            Observed {
                id: event.id,
                channel: event.channel,
                timestamp: event.timestamp,
                direction: event.direction,
                value,
            },
            #[cfg(feature = "publication-benchmark")]
            received_at,
        )
    }
}

/// A bounded receiver. Explicit detachment or drop releases its queue.
pub struct TypedSubscription<T> {
    id: SubscriptionId,
    shared: Arc<Shared<T>>,
    detached: OnceLock<SubscriptionStatus>,
}

/// Existing CAN subscription type.
pub type Subscription = TypedSubscription<CanFrame>;

/// Ethernet subscription sharing the same bounded queue implementation.
pub type EthernetSubscription = TypedSubscription<BudgetedBytes>;

/// Failure while waiting for one of several capture subscriptions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitAnyError {
    /// Empty, oversized, duplicate, foreign-session or invalid rotation input.
    InvalidSet,
    /// At least one selected subscription detached, or no further data can arrive.
    Disconnected,
    /// No selected subscription became ready within the deadline.
    Timeout,
}

impl<T> TypedSubscription<T> {
    /// Waits for readiness on one of up to eight subscriptions in this session.
    ///
    /// The returned index refers to the caller's slice. Scan order starts at
    /// `start_index` and wraps; callers can rotate after serving a ready
    /// subscription to avoid starving a quieter channel. Readiness is advisory:
    /// nothing is dequeued, and another receiver may consume the batch before
    /// a subsequent receive. Reauthorize at dequeue, not at this readiness hint.
    ///
    /// The set must be nonempty, contain distinct handles from the same
    /// generation, and use a valid start index. Any detached member fails the
    /// entire wait, even if another member has queued data. During normal drain,
    /// queued batches remain visible until the common stop deadline. No new
    /// queue, thread, polling interval or batch allocation is introduced.
    pub fn wait_any(
        subscriptions: &[&Self],
        start_index: usize,
        timeout: Duration,
    ) -> Result<usize, WaitAnyError> {
        let count = subscriptions.len();
        if count == 0 || count > 8 || start_index >= count {
            return Err(WaitAnyError::InvalidSet);
        }
        let shared = &subscriptions[0].shared;
        for (index, subscription) in subscriptions.iter().enumerate() {
            if !Arc::ptr_eq(shared, &subscription.shared)
                || subscriptions[..index]
                    .iter()
                    .any(|prior| prior.id == subscription.id)
            {
                return Err(WaitAnyError::InvalidSet);
            }
        }

        let began = Instant::now();
        let mut state = shared.state.lock().expect("capture state");
        for subscription in subscriptions {
            if let Some(sub) = state.subscribers.get_mut(&subscription.id) {
                sub.status.asked = true;
            }
        }
        loop {
            if shared.complete_if_ready(&mut state).is_some() {
                return Err(WaitAnyError::Disconnected);
            }
            // Check every selected member before exposing any readiness.
            // A detached member must not silently disappear from the set.
            if subscriptions.iter().any(|subscription| {
                state
                    .subscribers
                    .get(&subscription.id)
                    .is_none_or(|sub| !sub.attached)
            }) {
                return Err(WaitAnyError::Disconnected);
            }
            for offset in 0..count {
                let index = (start_index + offset) % count;
                let id = subscriptions[index].id;
                if !state.subscribers[&id].queue.is_empty() {
                    return Ok(index);
                }
            }
            if state.draining_since.is_some() {
                return Err(WaitAnyError::Disconnected);
            }
            let remaining = timeout.saturating_sub(began.elapsed());
            if remaining.is_zero() {
                return Err(WaitAnyError::Timeout);
            }
            // The same condition variable protects the readiness predicate
            // and publication, detachment and stop notifications.
            state = shared.wait(state, remaining);
        }
    }

    /// Reads receiver counters independently of queue capacity. After detach,
    /// returns the final counters for as long as this handle is retained.
    #[must_use]
    pub fn status(&self) -> Option<SubscriptionStatus> {
        self.status_and_pending_batches().map(|(status, _)| status)
    }

    /// Reads delivery counters and the current queue depth under the same lock.
    /// Detached subscriptions have no pending batches.
    #[must_use]
    pub fn status_and_pending_batches(&self) -> Option<(SubscriptionStatus, usize)> {
        let state = self.shared.state.lock().expect("capture state");
        state
            .subscribers
            .get(&self.id)
            .filter(|entry| entry.attached)
            .map(|entry| (entry.status, entry.queue.len()))
            .or_else(|| self.detached.get().copied().map(|status| (status, 0)))
    }

    /// Takes one delivery, waiting at most the supplied duration. An empty
    /// queue is disconnected after detach or when the session fences input.
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<TypedCaptureBatch<T>, RecvTimeoutError> {
        let began = Instant::now();
        let mut state = self.shared.state.lock().expect("capture state");
        loop {
            if self.shared.complete_if_ready(&mut state).is_some() {
                return Err(RecvTimeoutError::Disconnected);
            }
            let running = state.draining_since.is_none();
            let sub = state
                .subscribers
                .get_mut(&self.id)
                .ok_or(RecvTimeoutError::Disconnected)?;
            sub.status.asked = true;
            if let Some(batch) = sub.queue.pop_front() {
                let count = sub.matching_count(&batch) as u64;
                sub.status.pending_events -= count;
                sub.status.received_events = sub.status.received_events.saturating_add(count);
                if !running {
                    self.shared.changed.notify_all();
                }
                return Ok(TypedCaptureBatch {
                    generation: self.shared.generation,
                    batch,
                });
            }
            if !running {
                return Err(RecvTimeoutError::Disconnected);
            }
            let remaining = timeout.saturating_sub(began.elapsed());
            if remaining.is_zero() {
                return Err(RecvTimeoutError::Timeout);
            }
            state = self.shared.wait(state, remaining);
        }
    }

    /// Removes this receiver before the source's current partial batch is
    /// published to remaining receivers. Discards queued deliveries and
    /// returns the final receiver counters. Previously taken batches survive.
    pub fn unsubscribe(&self) -> Option<SubscriptionStatus> {
        let mut state = self.shared.state.lock().expect("capture state");
        self.shared.complete_if_ready(&mut state);
        let sub = state.subscribers.get_mut(&self.id)?;
        if !sub.attached {
            return None;
        }
        sub.attached = false;
        let discarded = sub.discard(LossReason::ConsumerDetached);
        let status = sub.status;
        self.detached.set(status).expect("first detach");
        state.incomplete_delivery |= discarded;
        if state.draining_since.is_none() {
            state.subscribers.remove(&self.id);
            let producer = state
                .producers
                .get_mut(&status.source)
                .expect("configured source");
            producer.detached_overflow_events = producer
                .detached_overflow_events
                .saturating_add(status.overflow_events);
            producer.detached_discarded_events = producer
                .detached_discarded_events
                .saturating_add(status.discarded_events);
            state.flush(status.source);
        }
        self.shared.changed.notify_all();
        Some(status)
    }
}

impl<T> Drop for TypedSubscription<T> {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

struct Shared<T> {
    generation: Generation,
    config: SessionConfig,
    budget: BatchBudget,
    started: Instant,
    changed: Condvar,
    state: Mutex<State<T>>,
}

impl<T> Shared<T> {
    fn drain_remaining(&self, state: &State<T>) -> Option<Duration> {
        state
            .draining_since
            .map(|since| self.config.stop_grace.saturating_sub(since.elapsed()))
    }

    // Every path that can change a draining queue first respects the same
    // cutoff, even when the stopping thread has yet to reacquire the lock.
    fn complete_if_ready(&self, state: &mut State<T>) -> Option<Arc<SessionStatus>> {
        if let Some(completed) = &state.completed {
            return Some(Arc::clone(completed));
        }
        let remaining = self.drain_remaining(state)?;
        if !remaining.is_zero() && state.subscribers.values().any(|sub| !sub.queue.is_empty()) {
            return None;
        }
        let mut discarded = false;
        for sub in state.subscribers.values_mut() {
            discarded |= sub.discard(LossReason::StopTimeout);
        }
        state.incomplete_delivery |= discarded;
        let mut completed = state.snapshot(self.generation);
        completed.phase = SessionPhase::Stopped;
        let completed = Arc::new(completed);
        state.completed = Some(Arc::clone(&completed));
        self.changed.notify_all();
        Some(completed)
    }

    fn now(&self, state: &State<T>) -> Duration {
        match self.config.clock {
            FlushClock::RealTime => self.started.elapsed(),
            FlushClock::Manual => state.manual_time,
        }
    }

    fn wait<'a>(
        &self,
        state: std::sync::MutexGuard<'a, State<T>>,
        remaining: Duration,
    ) -> std::sync::MutexGuard<'a, State<T>> {
        // Keep relative waits representable by OS timeout APIs.
        self.changed
            .wait_timeout(state, remaining.min(Duration::from_secs(86_400)))
            .expect("capture state")
            .0
    }

    fn admit(
        &self,
        state: &mut State<T>,
        event: Observed<T>,
        #[cfg(feature = "publication-benchmark")] received_at: Instant,
    ) -> Result<(), SessionError> {
        let source = event.id.source;
        let now = self.now(state);
        let producer = state
            .producers
            .get_mut(&source)
            .ok_or(SessionError::UnknownSource)?;
        // Enforce this source's existing boundary even if input won the lock
        // just as the timer became runnable.
        if producer.deadline.is_some_and(|deadline| deadline <= now) {
            state.flush(source);
            self.changed.notify_all();
        }
        let producer = state.producers.get_mut(&source).expect("configured source");
        let was_empty = producer.ingest.staged_events() == 0;
        if let Err(error) = producer.ingest.push(event) {
            if error == IngestError::BatchBudgetExhausted {
                producer.budget_rejections = producer.budget_rejections.saturating_add(1);
            }
            return Err(SessionError::Ingest(error));
        }
        #[cfg(feature = "publication-benchmark")]
        producer.received_at.push(received_at);
        if producer.ingest.staged_events() == 0 {
            producer.deadline = None;
            let batch = producer.take_published();
            state.publish(source, batch);
        } else if was_empty {
            producer.deadline = Some(now.saturating_add(self.config.flush_after));
        } else {
            return Ok(());
        }
        self.changed.notify_all();
        Ok(())
    }

    fn run_timer(&self) {
        let mut state = self.state.lock().expect("capture state");
        while state.draining_since.is_none() {
            let now = self.now(&state);
            // Split borrows so due work can publish without allocating a list.
            let State {
                producers,
                subscribers,
                incomplete_delivery,
                ..
            } = &mut *state;
            for (&source, producer) in producers.iter_mut() {
                if producer.deadline.is_some_and(|deadline| deadline <= now) {
                    let batch = producer.flush().expect("deadline has staged observations");
                    *incomplete_delivery |= producer.publish(source, batch, subscribers);
                    self.changed.notify_all();
                }
            }
            let next = producers
                .values()
                .filter_map(|producer| producer.deadline)
                .min();
            state = match (self.config.clock, next) {
                (FlushClock::RealTime, Some(deadline)) => {
                    self.wait(state, deadline.saturating_sub(self.started.elapsed()))
                }
                _ => self.changed.wait(state).expect("capture state"),
            };
        }
    }
}

struct State<T> {
    producers: HashMap<SourceId, Producer<T>>,
    subscribers: HashMap<SubscriptionId, Subscriber<T>>,
    next_subscription: u64,
    manual_time: Duration,
    draining_since: Option<Instant>,
    completed: Option<Arc<SessionStatus>>,
    incomplete_delivery: bool,
}

impl<T> State<T> {
    fn require_running(&self) -> Result<(), SessionError> {
        if self.draining_since.is_some() {
            return Err(SessionError::Stopped);
        }
        Ok(())
    }

    fn flush(&mut self, source: SourceId) {
        let producer = self.producers.get_mut(&source).expect("configured source");
        if let Some(batch) = producer.flush() {
            self.incomplete_delivery |= producer.publish(source, batch, &mut self.subscribers);
        }
    }

    fn publish(&mut self, source: SourceId, batch: SharedBatch<T>) {
        let producer = self.producers.get_mut(&source).expect("configured source");
        self.incomplete_delivery |= producer.publish(source, batch, &mut self.subscribers);
    }

    fn shutdown(&mut self) {
        for (&source, producer) in &mut self.producers {
            let had_tail = producer.ingest.staged_events() != 0;
            producer.ingest.shutdown().expect("running producer");
            producer.deadline = None;
            if had_tail {
                let batch = producer.take_published();
                self.incomplete_delivery |= producer.publish(source, batch, &mut self.subscribers);
            }
        }
    }

    fn snapshot(&self, generation: Generation) -> SessionStatus {
        let mut sources: Vec<_> = self
            .producers
            .iter()
            .map(|(&source, producer)| SourceStatus {
                source,
                ingest: IngestStats {
                    unrouted_events: producer.unrouted_events,
                    ..producer.ingest.stats()
                },
                staged_events: producer.ingest.staged_events(),
                budget_rejections: producer.budget_rejections,
                payload_rejections: producer.payload_rejections,
                last_payload_rejection: producer.last_payload_rejection,
                detached_overflow_events: producer.detached_overflow_events,
                detached_discarded_events: producer.detached_discarded_events,
            })
            .collect();
        sources.sort_unstable_by_key(|entry| entry.source.get());
        let mut subscriptions: Vec<_> = self.subscribers.values().map(|sub| sub.status).collect();
        subscriptions.sort_unstable_by_key(|entry| entry.id.0);
        SessionStatus {
            generation,
            phase: if self.draining_since.is_some() {
                SessionPhase::Draining
            } else {
                SessionPhase::Running
            },
            sources,
            subscriptions,
            incomplete_delivery: self.incomplete_delivery,
        }
    }
}

struct Producer<T> {
    ingest: BoundedIngest<T>,
    published: Receiver<SharedBatch<T>>,
    deadline: Option<Duration>,
    budget_rejections: u64,
    payload_rejections: u64,
    last_payload_rejection: Option<PayloadRejection>,
    detached_overflow_events: u64,
    detached_discarded_events: u64,
    unrouted_events: u64,
    #[cfg(feature = "publication-benchmark")]
    received_at: Vec<Instant>,
    #[cfg(feature = "publication-benchmark")]
    latency: PublicationLatency,
}

impl<T> Producer<T> {
    fn new(
        source: SourceId,
        config: IngestConfig,
        budget: BatchBudget,
    ) -> Result<Self, StartError> {
        let mut ingest =
            BoundedIngest::with_budget(source, config, budget).map_err(StartError::Ingest)?;
        // One internal slot transfers the shared backing at the publication
        // boundary. Every operation that publishes takes it under the same lock.
        let (_, published) = ingest
            .subscribe(OverflowPolicy::DropNewest, 1)
            .map_err(StartError::Ingest)?;
        ingest.start().map_err(StartError::Ingest)?;
        Ok(Self {
            ingest,
            published,
            deadline: None,
            budget_rejections: 0,
            payload_rejections: 0,
            last_payload_rejection: None,
            detached_overflow_events: 0,
            detached_discarded_events: 0,
            unrouted_events: 0,
            #[cfg(feature = "publication-benchmark")]
            received_at: Vec::new(),
            #[cfg(feature = "publication-benchmark")]
            latency: PublicationLatency::default(),
        })
    }

    fn take_published(&self) -> SharedBatch<T> {
        self.published.try_recv().expect("one published batch")
    }

    fn flush(&mut self) -> Option<SharedBatch<T>> {
        self.deadline = None;
        self.ingest
            .flush()
            .expect("running producer")
            .then(|| self.take_published())
    }

    fn publish(
        &mut self,
        source: SourceId,
        batch: SharedBatch<T>,
        subscribers: &mut HashMap<SubscriptionId, Subscriber<T>>,
    ) -> bool {
        let mut routed = false;
        let mut lost = false;
        for sub in subscribers
            .values_mut()
            .filter(|sub| sub.status.source == source)
        {
            routed = true;
            let count = sub.matching_count(&batch) as u64;
            if count == 0 {
                continue;
            }
            let queue_depth = sub.queue.len();
            if queue_depth == sub.capacity {
                sub.record_loss(&batch, LossReason::QueueFull);
                lost = true;
                continue;
            }
            sub.status.delivery.queued_batches =
                sub.status.delivery.queued_batches.saturating_add(1);
            sub.status.delivery.queued_events =
                sub.status.delivery.queued_events.saturating_add(count);
            sub.status.pending_events += count;
            sub.queue.push_back(batch.clone());
            sub.status.peak_pending_batches = sub.status.peak_pending_batches.max(queue_depth + 1);
        }
        if !routed {
            self.unrouted_events = self.unrouted_events.saturating_add(batch.len() as u64);
        }
        #[cfg(feature = "publication-benchmark")]
        {
            let published_at = Instant::now();
            debug_assert_eq!(self.received_at.len(), batch.len());
            for received_at in self.received_at.drain(..) {
                self.latency
                    .record(published_at.duration_since(received_at));
            }
        }
        lost
    }
}

struct Subscriber<T> {
    attached: bool,
    capacity: usize,
    channel: Option<crate::event::ChannelId>,
    queue: VecDeque<SharedBatch<T>>,
    status: SubscriptionStatus,
}

impl<T> Subscriber<T> {
    fn new(
        id: SubscriptionId,
        source: SourceId,
        capacity: usize,
        channel: Option<crate::event::ChannelId>,
    ) -> Self {
        Self {
            attached: true,
            capacity,
            channel,
            queue: VecDeque::new(),
            status: SubscriptionStatus {
                id,
                source,
                delivery: ConsumerStats::default(),
                overflow_events: 0,
                discarded_events: 0,
                received_events: 0,
                pending_events: 0,
                peak_pending_batches: 0,
                asked: false,
            },
        }
    }

    fn matching_count(&self, batch: &SharedBatch<T>) -> usize {
        match self.channel {
            Some(channel) => batch
                .events()
                .iter()
                .filter(|event| event.channel == channel)
                .count(),
            None => batch.len(),
        }
    }

    fn discard(&mut self, reason: LossReason) -> bool {
        let discarded = !self.queue.is_empty();
        while let Some(batch) = self.queue.pop_front() {
            self.record_loss(&batch, reason);
        }
        self.status.pending_events = 0;
        discarded
    }

    fn record_loss(&mut self, batch: &SharedBatch<T>, reason: LossReason) {
        let events = batch.events();
        let (first, last, count) = if let Some(channel) = self.channel {
            let mut matching = events.iter().filter(|event| event.channel == channel);
            let first = matching.next().expect("queued batch has a match");
            let mut last = first;
            let mut count = 1;
            for event in matching {
                last = event;
                count += 1;
            }
            (first, last, count)
        } else {
            (
                events.first().expect("published batch is nonempty"),
                events.last().expect("published batch is nonempty"),
                batch.len(),
            )
        };
        let reason_total = if reason == LossReason::QueueFull {
            &mut self.status.overflow_events
        } else {
            &mut self.status.discarded_events
        };
        *reason_total = reason_total.saturating_add(count as u64);
        let stats = &mut self.status.delivery;
        stats.dropped_batches = stats.dropped_batches.saturating_add(1);
        stats.dropped_events = stats.dropped_events.saturating_add(count as u64);
        stats.last_loss = Some(BatchLoss {
            source: first.id.source,
            first_sequence: first.id.sequence,
            last_sequence: last.id.sequence,
            event_count: count,
            reason,
            first_timestamp: Some(first.timestamp),
            last_timestamp: Some(last.timestamp),
            channel: self.channel.or_else(|| {
                events
                    .iter()
                    .all(|event| event.channel == first.channel)
                    .then_some(first.channel)
            }),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        time::{ClockDomainId, TimestampResolution},
        virtual_can::fixtures,
    };

    #[test]
    fn ethernet_stop_between_allocation_and_admission_refunds_budget() {
        use crate::event::{ChannelId, EventDirection, RawEventId};
        use crate::time::{EventTimestamp, TimestampOrigin, TimestampQuality};

        let source = SourceId::new(8);
        let config = SessionConfig {
            ingest: IngestConfig::new(1, 2, 1).unwrap(),
            flush_after: Duration::from_secs(1),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        };
        let batch_bytes = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
        let budget = BatchBudget::new(batch_bytes * 2 + 4096);
        let session = EthernetCaptureSession::start(config, budget.clone(), &[source]).unwrap();
        let receiver = session.subscribe(source, 2).unwrap();
        let input = session.input();
        let generation = input.generation();
        let baseline = budget.live_bytes();
        let mut bytes = [0x5a_u8; 60];
        bytes[..6].fill(0xff);
        bytes[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        bytes[12..14].copy_from_slice(&0x0800_u16.to_be_bytes());
        let event = Observed {
            id: RawEventId {
                source,
                sequence: 0,
            },
            channel: ChannelId::new(1),
            timestamp: EventTimestamp::new(
                1,
                ClockDomainId::new(9),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: &bytes[..],
        };
        let mut during = 0;
        let result = input.submit_with_hook(generation, event, || {
            during = budget.live_bytes();
            let _ = session.stop();
        });
        assert!(during > baseline, "payload was allocated before the stop");
        assert!(result.is_err());
        assert!(receiver.recv_timeout(Duration::ZERO).is_err());
        drop(receiver);
        assert!(budget.live_bytes() <= baseline);
        assert_eq!(budget.live_bytes(), 0);
    }

    #[test]
    fn ethernet_fixture_stop_before_admission_restores_cursor_and_refunds() {
        use crate::event::{ethernet::synthetic::EthernetFixture, ChannelId, EventDirection};

        let source = SourceId::new(8);
        let config = SessionConfig {
            ingest: IngestConfig::new(1, 2, 1).unwrap(),
            flush_after: Duration::from_secs(1),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        };
        let inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
        let budget = BatchBudget::new(inline * 2 + 4096);
        let session = EthernetCaptureSession::start(config, budget.clone(), &[source]).unwrap();
        let input = session.input();
        let generation = input.generation();
        let mut bytes = [0x5a_u8; 60];
        bytes[..6].fill(0xff);
        bytes[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        bytes[12..14].copy_from_slice(&0x0800_u16.to_be_bytes());
        let fixtures = [EthernetFixture {
            at_tick: 5,
            channel: ChannelId::new(1),
            direction: EventDirection::Rx,
            bytes: &bytes,
        }];
        let mut adapter = VirtualEthernetAdapter::new(
            source,
            ClockDomainId::new(9),
            TimestampResolution::new(1, 1).unwrap(),
            &fixtures,
        )
        .unwrap();
        adapter.start().unwrap();

        let mut allocated_bytes = 0;
        let mut stopped_status = None;
        assert_eq!(
            input.poll_virtual_with_hook(generation, &mut adapter, 5, || {
                allocated_bytes = budget.live_bytes();
                stopped_status = Some(session.stop());
            }),
            Err(SessionError::Stopped)
        );

        assert!(allocated_bytes > 0);
        assert_eq!(budget.live_bytes(), 0, "rejected payload must be refunded");
        assert_eq!(
            adapter.now_ticks(),
            0,
            "stopped admission restores the clock"
        );
        assert_eq!(
            adapter.remaining(),
            1,
            "stopped admission restores the fixture"
        );
        let status = stopped_status.expect("the hook stopped the session");
        assert_eq!(status.sources[0].ingest.accepted_events, 0);
        assert_eq!(status.sources[0].payload_rejections, 0);
        assert_eq!(status.sources[0].budget_rejections, 0);

        let still_due = adapter.poll(5).unwrap().unwrap();
        assert_eq!(still_due.id.sequence, 0);
        assert_eq!(still_due.value, &bytes);
    }

    #[test]
    fn channel_filter_skips_unrelated_batches_and_counts_only_matches() {
        use crate::can::{CanFrameFlags, CanId};
        use crate::event::{ChannelId, EventDirection};
        use crate::time::{EventTimestamp, TimestampOrigin, TimestampQuality};

        let source = SourceId::new(1);
        let selected = ChannelId::new(1);
        let other = ChannelId::new(2);
        let config = SessionConfig {
            ingest: IngestConfig::new(2, 2, 2).unwrap(),
            flush_after: Duration::from_secs(1),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        };
        let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
        let budget = BatchBudget::new(batch_bytes * 4);
        let session = CaptureSession::start(config, budget, &[source]).unwrap();
        let filtered = session.subscribe_channel(source, selected, 1).unwrap();
        let recorder = session.subscribe(source, 2).unwrap();
        let input = session.input();
        let generation = input.generation();

        for (sequence, channel) in [other, other, selected, other, other, selected]
            .into_iter()
            .enumerate()
        {
            input
                .submit(
                    generation,
                    Observed {
                        id: RawEventId {
                            source,
                            sequence: sequence as u64,
                        },
                        channel,
                        timestamp: EventTimestamp::new(
                            sequence as u64,
                            ClockDomainId::new(1),
                            TimestampResolution::new(1, 1).unwrap(),
                            TimestampOrigin::Synthetic,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction: EventDirection::Rx,
                        value: CanFrame::new(
                            CanId::standard(0x123).unwrap(),
                            CanFrameFlags::FD,
                            15,
                            &[0x42; 64],
                        )
                        .unwrap(),
                    },
                )
                .unwrap();
            if sequence % 2 == 1 {
                let batch = recorder.recv_timeout(Duration::ZERO).unwrap();
                assert_eq!(batch.batch.len(), 2);
                if sequence == 1 {
                    assert!(matches!(
                        filtered.recv_timeout(Duration::ZERO),
                        Err(RecvTimeoutError::Timeout)
                    ));
                    assert_eq!(filtered.status().unwrap().peak_pending_batches, 0);
                }
            }
        }

        let status = filtered.status().unwrap();
        assert_eq!(status.pending_events, 1);
        assert_eq!(status.overflow_events, 1);
        assert_eq!(status.delivery.queued_events, 1);
        let loss = status.delivery.last_loss.unwrap();
        assert_eq!(loss.first_sequence, 5);
        assert_eq!(loss.last_sequence, 5);
        assert_eq!(loss.event_count, 1);
        let batch = filtered.recv_timeout(Duration::ZERO).unwrap();
        assert_eq!(batch.batch.len(), 2);
        assert_eq!(batch.batch.events()[0].id.sequence, 2);
        let status = filtered.status().unwrap();
        assert_eq!(status.pending_events, 0);
        assert_eq!(status.received_events, 1);
        let status = recorder.status().unwrap();
        assert_eq!(status.received_events, 6);
        assert_eq!(status.overflow_events, 0);
        assert_eq!(filtered.unsubscribe().unwrap().discarded_events, 0);
        session.stop();
    }

    #[test]
    fn peak_pending_batches_survives_drain_and_detach() {
        let source = SourceId::new(1);
        let config = SessionConfig {
            ingest: IngestConfig::new(1, 2, 1).unwrap(),
            flush_after: Duration::from_secs(1),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        };
        let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
        let budget = BatchBudget::new(batch_bytes * 2);
        let session = CaptureSession::start(config, budget, &[source]).unwrap();
        let receiver = session.subscribe(source, 2).unwrap();
        let script = fixtures::mixed_classic_fd();
        let mut adapter = VirtualCanAdapter::new(
            source,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            &script,
        )
        .unwrap();
        adapter.start().unwrap();
        let input = session.input();
        let generation = input.generation();

        for fixture in script.iter().take(2) {
            adapter.advance_to(fixture.at_tick).unwrap();
            input
                .submit(generation, adapter.next_due().unwrap().unwrap())
                .unwrap();
        }

        assert_eq!(receiver.status().unwrap().peak_pending_batches, 2);
        receiver.recv_timeout(Duration::ZERO).unwrap();
        receiver.recv_timeout(Duration::ZERO).unwrap();
        assert_eq!(receiver.status().unwrap().peak_pending_batches, 2);
        assert_eq!(receiver.status().unwrap().pending_events, 0);
        assert_eq!(receiver.unsubscribe().unwrap().peak_pending_batches, 2);
        session.stop();
    }

    #[cfg(feature = "publication-benchmark")]
    #[test]
    fn benchmark_counts_full_timer_and_shutdown_publications() {
        let source = SourceId::new(1);
        let config = SessionConfig {
            ingest: IngestConfig::new(2, 1, 1).unwrap(),
            flush_after: Duration::from_secs(1),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        };
        let budget =
            BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap());
        let session = CaptureSession::start(config, budget, &[source]).unwrap();
        let receiver = session.subscribe(source, 1).unwrap();
        let script = fixtures::mixed_classic_fd();
        let mut adapter = VirtualCanAdapter::new(
            source,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            &script,
        )
        .unwrap();
        adapter.start().unwrap();
        let input = session.input();
        let generation = input.generation();

        for fixture in &script[..2] {
            adapter.advance_to(fixture.at_tick).unwrap();
            let event = adapter.next_due().unwrap().unwrap();
            input.submit(generation, event).unwrap();
        }
        let wait = Duration::from_secs(3);
        let pinned = receiver.recv_timeout(wait).unwrap();
        assert_eq!(pinned.batch.len(), 2);
        assert_eq!(session.publication_latency().samples(), 2);

        let next = adapter.next_due().unwrap().unwrap();
        assert_eq!(
            input.submit(generation, next),
            Err(SessionError::Ingest(IngestError::BatchBudgetExhausted))
        );
        drop(pinned);
        input.submit(generation, next).unwrap();
        assert_eq!(session.publication_latency().samples(), 2);
        session.advance_clock(config.flush_after).unwrap();
        assert_eq!(receiver.recv_timeout(wait).unwrap().batch.len(), 1);
        assert_eq!(session.publication_latency().samples(), 3);

        assert!(input.poll_virtual(generation, &mut adapter, 25).unwrap());
        let status = session.stop();
        assert_eq!(status.sources[0].ingest.accepted_events, 4);
        assert_eq!(status.sources[0].budget_rejections, 1);
        assert_eq!(status.sources[0].ingest.published_batches, 3);
        assert_eq!(status.subscriptions[0].discarded_events, 1);
        assert_eq!(session.publication_latency().samples(), 4);
    }

    #[test]
    fn receiver_winning_the_lock_after_expiry_cannot_take_the_tail() {
        let source = SourceId::new(1);
        let config = SessionConfig {
            ingest: IngestConfig::new(2, 1, 2).unwrap(),
            flush_after: Duration::from_secs(1),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        };
        let budget =
            BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap());
        let session = CaptureSession::start(config, budget, &[source]).unwrap();
        let receiver = session.subscribe(source, 1).unwrap();
        let detaching = session.subscribe(source, 1).unwrap();
        let script = fixtures::mixed_classic_fd();
        let mut adapter = VirtualCanAdapter::new(
            source,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            &script,
        )
        .unwrap();
        adapter.start().unwrap();
        let input = session.input();
        assert!(input
            .poll_virtual(input.generation(), &mut adapter, 0)
            .unwrap());

        // Simulate the stop caller yielding the state lock with expiry due,
        // so the receiver deterministically gets to the still-pending tail first.
        {
            let mut state = session.shared.state.lock().unwrap();
            state.draining_since = Some(Instant::now());
            state.shutdown();
        }

        assert_eq!(
            receiver.recv_timeout(Duration::ZERO).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
        let detached = detaching.unsubscribe().unwrap();
        assert_eq!(
            detached.delivery.last_loss.unwrap().reason,
            LossReason::StopTimeout
        );
        let done = session.stop();
        assert!(done.incomplete_delivery);
        assert_eq!(done.sources[0].ingest.published_batches, 1);
        for entry in &done.subscriptions {
            assert_eq!(entry.received_events, 0);
            assert_eq!(entry.discarded_events, 1);
            assert_eq!(
                entry.delivery.last_loss.unwrap().reason,
                LossReason::StopTimeout
            );
        }
    }
}
