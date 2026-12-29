//! Bounded, non-blocking event batching and typed shared fan-out.
//!
//! A single producer owns staging and subscriber senders. Consumer queues have
//! finite batch capacities, and all consumers share the same immutable payload
//! allocation for each published batch. No event is sent through an unbounded
//! channel or copied once per consumer. A full queue never blocks capture.

use std::{
    alloc::Layout,
    num::NonZeroUsize,
    sync::{
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc,
    },
};

use crate::{
    event::{ChannelId, Observed},
    time::EventTimestamp,
    SourceId,
};

mod budget;
mod payload;

use budget::BatchLease;
pub use budget::{
    BatchBudget, MemoryProfile, MemoryReservation, PoolUsage, ResourceManager, ResourceUsage,
};
pub use payload::{BudgetedBytes, BudgetedPayloadIngest, PayloadAdmissionError, PayloadError};

/// Limits for a capture producer and its consumers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IngestConfig {
    batch_events: NonZeroUsize,
    max_queue_batches: NonZeroUsize,
    max_consumers: NonZeroUsize,
}

impl IngestConfig {
    /// Validates non-zero batching, queue and subscriber limits.
    pub fn new(
        batch_events: usize,
        max_queue_batches: usize,
        max_consumers: usize,
    ) -> Result<Self, IngestError> {
        Ok(Self {
            batch_events: NonZeroUsize::new(batch_events).ok_or(IngestError::InvalidLimit)?,
            max_queue_batches: NonZeroUsize::new(max_queue_batches)
                .ok_or(IngestError::InvalidLimit)?,
            max_consumers: NonZeroUsize::new(max_consumers).ok_or(IngestError::InvalidLimit)?,
        })
    }

    /// Maximum number of observations in each published batch.
    #[must_use]
    pub const fn batch_events(self) -> usize {
        self.batch_events.get()
    }

    /// Maximum allowed pending batches per consumer.
    #[must_use]
    pub const fn max_queue_batches(self) -> usize {
        self.max_queue_batches.get()
    }

    /// Maximum number of registered consumers.
    #[must_use]
    pub const fn max_consumers(self) -> usize {
        self.max_consumers.get()
    }
}

/// Capture producer state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IngestState {
    /// Consumers may be registered; no events accepted yet.
    Ready,
    /// Events may be accepted and batches published.
    Running,
    /// Final batch published and all producer senders dropped.
    Stopped,
}

/// Policy for a full consumer queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverflowPolicy {
    /// Drop only the newest batch for this consumer and continue.
    DropNewest,
    /// Permanently fail this consumer; never silently resume recording.
    FailConsumer,
}

/// Observable subscriber lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsumerState {
    /// Receives shared batches while the queue has capacity.
    Active,
    /// Queue overflow permanently stopped delivery to this consumer.
    Failed,
    /// Consumer receiver was dropped.
    Disconnected,
    /// Ingestion stopped normally, and the sender was dropped.
    Closed,
}

/// Provenance for rejected event batches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LossReason {
    /// The producer could not reserve bytes for a new batch.
    BatchBudgetExhausted,
    /// The producer could not allocate backing storage.
    BatchAllocationFailed,
    /// The bounded consumer queue was full.
    QueueFull,
    /// A previously failed consumer cannot receive new observations.
    ConsumerFailed,
    /// The consumer receiver was disconnected.
    ConsumerDisconnected,
    /// Session shutdown expired before the receiver took a queued batch.
    StopTimeout,
    /// The subscriber detached with a queued batch still pending.
    ConsumerDetached,
}

/// The number and identity boundaries of an undelivered batch.
///
/// IDs delimit the rejected *observations*, not necessarily every integer
/// between them: upstream source sequences may already have gaps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BatchLoss {
    /// Source of all observations in this batch.
    pub source: SourceId,
    /// First observed sequence in the rejected range.
    pub first_sequence: u64,
    /// Last observed sequence in the rejected range.
    pub last_sequence: u64,
    /// Number of observations actually rejected in this batch.
    pub event_count: usize,
    /// Reason these observations could not be admitted or delivered.
    pub reason: LossReason,
    /// Original timestamp of the first rejected observation, when known.
    pub first_timestamp: Option<EventTimestamp>,
    /// Original timestamp of the last rejected observation, when known.
    pub last_timestamp: Option<EventTimestamp>,
    /// Logical channel only when every rejected observation shares it.
    pub channel: Option<ChannelId>,
}

/// Subscriber-local delivery and loss counters.
///
/// Counters saturate rather than wrapping; these count queued observations,
/// not downstream work completed by the consumer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConsumerStats {
    /// Batches successfully queued for this consumer.
    pub queued_batches: u64,
    /// Observations successfully queued for this consumer.
    pub queued_events: u64,
    /// Batches not delivered to this consumer.
    pub dropped_batches: u64,
    /// Observations not delivered to this consumer.
    pub dropped_events: u64,
    /// Most recently rejected batch, if any.
    pub last_loss: Option<BatchLoss>,
}

/// Producer-local counters, independent of consumer-specific losses.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IngestStats {
    /// Observations accepted into staging.
    pub accepted_events: u64,
    /// Non-empty immutable batches published to subscribers.
    pub published_batches: u64,
    /// Events published without any registered consumer.
    pub unrouted_events: u64,
    /// Events rejected before staging due to budget or allocation failure.
    pub rejected_events: u64,
    /// Most recent rejection before staging, independently of subscriber queues.
    pub last_rejection: Option<BatchLoss>,
}

/// A registered consumer's immutable snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConsumerSnapshot {
    /// Whether the consumer remains eligible for delivery.
    pub state: ConsumerState,
    /// Queue delivery and loss counters.
    pub stats: ConsumerStats,
}

/// Identifier for one registered consumer.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ConsumerId(usize);

/// Errors from configuration, lifecycle or producer admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IngestError {
    /// One of the configured capacities was zero.
    InvalidLimit,
    /// Requested consumer queue size exceeded the configured bound.
    QueueLimitExceeded,
    /// The configured number of consumers was reached.
    ConsumerLimitReached,
    /// Consumers may only be registered before capture starts.
    NotReady,
    /// Capture has not started.
    NotRunning,
    /// Capture was stopped and cannot restart.
    Stopped,
    /// An event belongs to a different capture source.
    SourceMismatch,
    /// The configured size does not fit in the address space.
    BatchSizeOverflow,
    /// A batch reservation would exceed the configured byte limit.
    BatchBudgetExhausted,
    /// Backing storage could not be allocated.
    BatchAllocationFailed,
}

/// Immutable, reference-counted batch shared by subscribers.
///
/// A clone shares the observations and retains the original reservation.
/// The final owner releases the reservation when dropping the storage.
#[derive(Debug)]
pub struct SharedBatch<T>(Arc<BatchStorage<T>>);

#[derive(Debug)]
struct BatchStorage<T> {
    events: Vec<Observed<T>>,
    // Drop the event buffer before returning its credit.
    _lease: Option<BatchLease>,
}

impl<T> Clone for SharedBatch<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> SharedBatch<T> {
    /// Wraps events that no capture budget accounts for, such as those of a
    /// replay. The owner that retains them must bound them itself.
    #[must_use]
    pub fn from_events(events: Vec<Observed<T>>) -> Self {
        Self(Arc::new(BatchStorage {
            events,
            _lease: None,
        }))
    }

    /// Returns the immutable event slice.
    #[must_use]
    pub fn events(&self) -> &[Observed<T>] {
        &self.0.events
    }

    /// Number of observations in the batch.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.events.len()
    }

    /// True if this batch contains no observations.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.events.is_empty()
    }

    /// Whether two handles refer to the same backing allocation.
    #[must_use]
    pub fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// A handle that neither pins the events nor holds the batch's budget
    /// credit. It resolves only while another owner, such as the retained
    /// trace history, still keeps the batch.
    #[must_use]
    pub fn downgrade(&self) -> WeakBatch<T> {
        WeakBatch(Arc::downgrade(&self.0))
    }
}

/// Non-owning reference to a [`SharedBatch`]. Once every owner released the
/// batch, its events and budget credit are freed and [`Self::upgrade`]
/// returns `None`; only the small shared control block stays allocated.
#[derive(Debug)]
pub struct WeakBatch<T>(std::sync::Weak<BatchStorage<T>>);

impl<T> Clone for WeakBatch<T> {
    fn clone(&self) -> Self {
        Self(std::sync::Weak::clone(&self.0))
    }
}

impl<T> WeakBatch<T> {
    /// The batch, if it is still retained elsewhere.
    #[must_use]
    pub fn upgrade(&self) -> Option<SharedBatch<T>> {
        self.0.upgrade().map(SharedBatch)
    }
}

struct Consumer<T> {
    sender: Option<SyncSender<SharedBatch<T>>>,
    policy: OverflowPolicy,
    state: ConsumerState,
    stats: ConsumerStats,
}

/// Single-owner, bounded batch producer for any typed observation payload.
///
/// Each instance accepts observations from one `SourceId`, without assuming
/// that their raw sequence numbers are contiguous or their clocks comparable.
/// Consumers are registered before `start`. `push` and `shutdown` never
/// wait for a subscriber: full queues cause an explicit drop or failure.
/// Heap allocations happen at batch boundaries, not for each `push`.
pub struct BoundedIngest<T> {
    config: IngestConfig,
    source: SourceId,
    state: IngestState,
    staging: Option<BatchStorage<T>>,
    budget: Option<(BatchBudget, usize)>,
    consumers: Vec<Consumer<T>>,
    stats: IngestStats,
}

impl<T> BoundedIngest<T> {
    /// Creates an idle source with batch and queue item limits.
    ///
    /// To bound retained batch bytes across owners, use [Self::with_budget].
    #[must_use]
    pub fn new(source: SourceId, config: IngestConfig) -> Self {
        Self {
            config,
            source,
            state: IngestState::Ready,
            staging: None,
            budget: None,
            consumers: Vec::new(),
            stats: IngestStats::default(),
        }
    }

    /// Creates a source that charges every staged or published batch to a shared budget.
    ///
    /// Each batch reserves the configured capacity, including for a sparse flush.
    /// The budget covers inline observation storage and fixed batch metadata.
    /// Queue slots, allocator overhead and heap storage owned by generic payloads
    /// require their own accounting. For checked byte payload admission, use
    /// [BudgetedPayloadIngest] rather than this generic constructor.
    pub fn with_budget(
        source: SourceId,
        config: IngestConfig,
        budget: BatchBudget,
    ) -> Result<Self, IngestError> {
        let bytes = Self::batch_bytes(config)?;
        if bytes > budget.limit_bytes() {
            return Err(IngestError::BatchBudgetExhausted);
        }
        Ok(Self {
            budget: Some((budget, bytes)),
            ..Self::new(source, config)
        })
    }

    /// Charge for one batch at the configured capacity.
    pub fn batch_bytes(config: IngestConfig) -> Result<usize, IngestError> {
        let events = Layout::array::<Observed<T>>(config.batch_events())
            .map_err(|_| IngestError::BatchSizeOverflow)?;
        let metadata = Layout::new::<[usize; 2]>()
            .extend(Layout::new::<BatchStorage<T>>())
            .expect("fixed batch metadata fits")
            .0
            .pad_to_align();
        events
            .size()
            .checked_add(metadata.size())
            .ok_or(IngestError::BatchSizeOverflow)
    }

    /// Returns the capture lifecycle state.
    #[must_use]
    pub const fn state(&self) -> IngestState {
        self.state
    }

    /// Returns producer counters.
    #[must_use]
    pub const fn stats(&self) -> IngestStats {
        self.stats
    }

    /// Number of events still waiting in the bounded staging buffer.
    #[must_use]
    pub fn staged_events(&self) -> usize {
        self.staging.as_ref().map_or(0, |batch| batch.events.len())
    }

    /// Returns the maximum number of queued events allowed per consumer.
    ///
    /// This excludes the producer's one staging batch, channel bookkeeping,
    /// and batches a consumer has removed from its queue and retained.
    #[must_use]
    pub fn max_queued_events(&self) -> Option<usize> {
        self.config
            .batch_events()
            .checked_mul(self.config.max_queue_batches())
    }

    /// Adds a bounded consumer before capture starts.
    ///
    /// Queue capacity must be in `1..=config.max_queue_batches()`.
    /// Receiving is independent of other consumers and of the producer.
    pub fn subscribe(
        &mut self,
        policy: OverflowPolicy,
        queue_batches: usize,
    ) -> Result<(ConsumerId, Receiver<SharedBatch<T>>), IngestError> {
        if self.state != IngestState::Ready {
            return Err(IngestError::NotReady);
        }
        if queue_batches == 0 || queue_batches > self.config.max_queue_batches() {
            return Err(IngestError::QueueLimitExceeded);
        }
        if self.consumers.len() >= self.config.max_consumers() {
            return Err(IngestError::ConsumerLimitReached);
        }
        let (sender, receiver) = mpsc::sync_channel(queue_batches);
        let id = ConsumerId(self.consumers.len());
        self.consumers.push(Consumer {
            sender: Some(sender),
            policy,
            state: ConsumerState::Active,
            stats: ConsumerStats::default(),
        });
        Ok((id, receiver))
    }

    /// Returns delivery status even after shutdown.
    #[must_use]
    pub fn consumer_snapshot(&self, id: ConsumerId) -> Option<ConsumerSnapshot> {
        self.consumers.get(id.0).map(|consumer| ConsumerSnapshot {
            state: consumer.state,
            stats: consumer.stats,
        })
    }

    /// Starts a one-shot capture session.
    pub fn start(&mut self) -> Result<(), IngestError> {
        match self.state {
            IngestState::Ready => {
                self.state = IngestState::Running;
                Ok(())
            }
            IngestState::Running => Err(IngestError::NotReady),
            IngestState::Stopped => Err(IngestError::Stopped),
        }
    }

    /// Accepts one typed observation, publishing upon a full staging batch.
    ///
    /// An invalid source or lifecycle returns an error and does not update
    /// counters. On an accepted event, individual subscriber overflow is
    /// recorded in that subscriber's snapshot. A reservation or allocation
    /// failure rejects the event and records its sequence in producer stats.
    pub fn push(&mut self, event: Observed<T>) -> Result<(), IngestError> {
        self.require_running()?;
        if event.id.source != self.source {
            return Err(IngestError::SourceMismatch);
        }
        if self.staging.is_none() {
            match self.allocate_staging() {
                Ok(staging) => self.staging = Some(staging),
                Err((error, reason)) => {
                    self.stats.rejected_events = self.stats.rejected_events.saturating_add(1);
                    self.stats.last_rejection = Some(BatchLoss {
                        source: self.source,
                        first_sequence: event.id.sequence,
                        last_sequence: event.id.sequence,
                        event_count: 1,
                        reason,
                        first_timestamp: Some(event.timestamp),
                        last_timestamp: Some(event.timestamp),
                        channel: Some(event.channel),
                    });
                    return Err(error);
                }
            }
        }
        let staging = self.staging.as_mut().expect("initialized staging");
        staging.events.push(event);
        self.stats.accepted_events = self.stats.accepted_events.saturating_add(1);
        if staging.events.len() == self.config.batch_events() {
            self.publish_staged();
        }
        Ok(())
    }

    /// Publishes a partially filled final batch without blocking consumers.
    ///
    /// Returns `true` only when a non-empty batch was published.
    pub fn flush(&mut self) -> Result<bool, IngestError> {
        self.require_running()?;
        if self.staging.is_none() {
            return Ok(false);
        }
        self.publish_staged();
        Ok(true)
    }

    /// Flushes the tail and closes all senders, allowing receivers to drain.
    ///
    /// The final batch follows the same overflow policy as every other batch.
    /// Existing consumer snapshots remain readable after shutdown.
    pub fn shutdown(&mut self) -> Result<(), IngestError> {
        self.require_running()?;
        if self.staging.is_some() {
            self.publish_staged();
        }
        self.state = IngestState::Stopped;
        for consumer in &mut self.consumers {
            let _ = consumer.sender.take();
            if consumer.state == ConsumerState::Active {
                consumer.state = ConsumerState::Closed;
            }
        }
        Ok(())
    }

    fn require_running(&self) -> Result<(), IngestError> {
        match self.state {
            IngestState::Ready => Err(IngestError::NotRunning),
            IngestState::Running => Ok(()),
            IngestState::Stopped => Err(IngestError::Stopped),
        }
    }

    fn allocate_staging(&self) -> Result<BatchStorage<T>, (IngestError, LossReason)> {
        let lease = self
            .budget
            .as_ref()
            .map(|(budget, bytes)| {
                budget.reserve(*bytes).ok_or((
                    IngestError::BatchBudgetExhausted,
                    LossReason::BatchBudgetExhausted,
                ))
            })
            .transpose()?;
        let mut events = Vec::new();
        events
            .try_reserve_exact(self.config.batch_events())
            .map_err(|_| {
                (
                    IngestError::BatchAllocationFailed,
                    LossReason::BatchAllocationFailed,
                )
            })?;
        Ok(BatchStorage {
            events,
            _lease: lease,
        })
    }

    fn publish_staged(&mut self) {
        let storage = self
            .staging
            .take()
            .expect("staging exists before publication");
        let events = &storage.events;
        let count = events.len();
        let batch = SharedBatch(Arc::new(storage));
        self.stats.published_batches = self.stats.published_batches.saturating_add(1);
        if self.consumers.is_empty() {
            self.stats.unrouted_events = self.stats.unrouted_events.saturating_add(count as u64);
        }

        for consumer in &mut self.consumers {
            let reason = match consumer.state {
                ConsumerState::Active => {
                    match consumer
                        .sender
                        .as_ref()
                        .expect("active consumer owns sender")
                        .try_send(batch.clone())
                    {
                        Ok(()) => {
                            consumer.stats.queued_batches =
                                consumer.stats.queued_batches.saturating_add(1);
                            consumer.stats.queued_events =
                                consumer.stats.queued_events.saturating_add(count as u64);
                            None
                        }
                        Err(TrySendError::Full(_)) => {
                            if consumer.policy == OverflowPolicy::FailConsumer {
                                consumer.state = ConsumerState::Failed;
                                let _ = consumer.sender.take();
                            }
                            Some(LossReason::QueueFull)
                        }
                        Err(TrySendError::Disconnected(_)) => {
                            consumer.state = ConsumerState::Disconnected;
                            let _ = consumer.sender.take();
                            Some(LossReason::ConsumerDisconnected)
                        }
                    }
                }
                ConsumerState::Failed => Some(LossReason::ConsumerFailed),
                ConsumerState::Disconnected => Some(LossReason::ConsumerDisconnected),
                ConsumerState::Closed => None,
            };
            if let Some(reason) = reason {
                consumer.stats.dropped_batches = consumer.stats.dropped_batches.saturating_add(1);
                consumer.stats.dropped_events =
                    consumer.stats.dropped_events.saturating_add(count as u64);
                let events = batch.events();
                let first = events.first().expect("nonempty batch");
                let last = events.last().expect("nonempty batch");
                consumer.stats.last_loss = Some(BatchLoss {
                    source: first.id.source,
                    first_sequence: first.id.sequence,
                    last_sequence: last.id.sequence,
                    event_count: count,
                    reason,
                    first_timestamp: Some(first.timestamp),
                    last_timestamp: Some(last.timestamp),
                    channel: events
                        .iter()
                        .all(|event| event.channel == first.channel)
                        .then_some(first.channel),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        virtual_can::{fixtures, VirtualCanAdapter},
    };

    fn config(batch: usize, queue: usize, consumers: usize) -> IngestConfig {
        IngestConfig::new(batch, queue, consumers).unwrap()
    }

    fn frame_event(sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(7),
                sequence,
            },
            channel: ChannelId::new(1),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(3),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                2,
                &[0x12, 0x34],
            )
            .unwrap(),
        }
    }

    #[test]
    fn weak_batch_neither_pins_events_nor_budget() {
        let config = config(2, 2, 1);
        let budget = BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config).unwrap());
        let mut ingest =
            BoundedIngest::with_budget(SourceId::new(7), config, budget.clone()).unwrap();
        let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
        ingest.start().unwrap();
        ingest.push(frame_event(0)).unwrap();
        ingest.flush().unwrap();
        let batch = receiver.try_recv().unwrap();
        let weak = batch.downgrade();
        assert_eq!(weak.upgrade().unwrap().events()[0].id.sequence, 0);
        assert_eq!(budget.available_bytes(), 0);
        drop(batch);
        assert!(weak.upgrade().is_none());
        assert_eq!(
            budget.available_bytes(),
            budget.limit_bytes(),
            "credit returned"
        );
    }

    #[test]
    fn validates_budgets_and_admission() {
        assert_eq!(IngestConfig::new(0, 1, 1), Err(IngestError::InvalidLimit));
        assert_eq!(IngestConfig::new(1, 0, 1), Err(IngestError::InvalidLimit));
        assert_eq!(IngestConfig::new(1, 1, 0), Err(IngestError::InvalidLimit));
        let mut ingest = BoundedIngest::<CanFrame>::new(SourceId::new(7), config(2, 3, 1));
        assert_eq!(ingest.max_queued_events(), Some(6));
        assert_eq!(ingest.push(frame_event(0)), Err(IngestError::NotRunning));
        assert_eq!(ingest.flush(), Err(IngestError::NotRunning));
        assert_eq!(
            ingest.subscribe(OverflowPolicy::DropNewest, 0).err(),
            Some(IngestError::QueueLimitExceeded)
        );
        assert_eq!(
            ingest.subscribe(OverflowPolicy::DropNewest, 4).err(),
            Some(IngestError::QueueLimitExceeded)
        );
        let _first = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        assert_eq!(
            ingest.subscribe(OverflowPolicy::DropNewest, 1).err(),
            Some(IngestError::ConsumerLimitReached)
        );
        ingest.start().unwrap();
        assert_eq!(
            ingest.subscribe(OverflowPolicy::DropNewest, 1).err(),
            Some(IngestError::NotReady)
        );
        assert_eq!(ingest.start(), Err(IngestError::NotReady));
        let mut wrong = frame_event(0);
        wrong.id.source = SourceId::new(8);
        assert_eq!(ingest.push(wrong), Err(IngestError::SourceMismatch));
        assert_eq!(ingest.stats().accepted_events, 0);
        ingest.shutdown().unwrap();
        assert_eq!(ingest.start(), Err(IngestError::Stopped));
        assert_eq!(ingest.flush(), Err(IngestError::Stopped));
        assert_eq!(ingest.shutdown(), Err(IngestError::Stopped));
        assert_eq!(ingest.push(frame_event(0)), Err(IngestError::Stopped));
    }

    #[test]
    fn subscribers_share_batch_backing_and_preserve_typed_frames() {
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(2, 2, 2));
        let (a_id, a) = ingest.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
        let (b_id, b) = ingest.subscribe(OverflowPolicy::FailConsumer, 2).unwrap();
        ingest.start().unwrap();
        ingest.push(frame_event(10)).unwrap();
        assert_eq!(ingest.staged_events(), 1);
        assert!(a.try_recv().is_err());
        ingest.push(frame_event(12)).unwrap();
        let first = a.try_recv().unwrap();
        let second = b.try_recv().unwrap();
        assert!(first.shares_storage_with(&second));
        assert!(first.shares_storage_with(&first.clone()));
        assert_eq!(first.len(), 2);
        assert!(!first.is_empty());
        assert_eq!(first.events()[0].id.sequence, 10);
        assert_eq!(first.events()[1].id.sequence, 12);
        assert_eq!(first.events()[1].value.data(), &[0x12, 0x34]);
        assert_eq!(
            ingest.consumer_snapshot(a_id).unwrap().stats.queued_events,
            2
        );
        assert_eq!(
            ingest.consumer_snapshot(b_id).unwrap().stats.queued_events,
            2
        );
        assert_eq!(ingest.stats().published_batches, 1);
    }

    #[test]
    fn full_trace_queue_drops_only_its_own_batches() {
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(2, 4, 2));
        let (trace_id, trace) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        let (rec_id, recorder) = ingest.subscribe(OverflowPolicy::FailConsumer, 4).unwrap();
        ingest.start().unwrap();
        for sequence in 0..6 {
            ingest.push(frame_event(sequence)).unwrap();
        }
        assert_eq!(trace.try_recv().unwrap().events()[0].id.sequence, 0);
        assert!(trace.try_recv().is_err());
        for expected in [0, 2, 4] {
            assert_eq!(
                recorder.try_recv().unwrap().events()[0].id.sequence,
                expected
            );
        }
        let trace_info = ingest.consumer_snapshot(trace_id).unwrap();
        assert_eq!(trace_info.state, ConsumerState::Active);
        assert_eq!(trace_info.stats.queued_events, 2);
        assert_eq!(trace_info.stats.dropped_events, 4);
        assert_eq!(trace_info.stats.dropped_batches, 2);
        assert_eq!(
            trace_info.stats.last_loss,
            Some(BatchLoss {
                source: SourceId::new(7),
                first_sequence: 4,
                last_sequence: 5,
                event_count: 2,
                reason: LossReason::QueueFull,
                first_timestamp: Some(frame_event(4).timestamp),
                last_timestamp: Some(frame_event(5).timestamp),
                channel: Some(ChannelId::new(1)),
            })
        );
        let recorder_info = ingest.consumer_snapshot(rec_id).unwrap();
        assert_eq!(recorder_info.state, ConsumerState::Active);
        assert_eq!(recorder_info.stats.dropped_events, 0);
        assert_eq!(recorder_info.stats.queued_events, 6);
    }

    #[test]
    fn recorder_overflow_fails_without_blocking_capture() {
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(2, 4, 2));
        let (rec_id, recording) = ingest.subscribe(OverflowPolicy::FailConsumer, 1).unwrap();
        let (trace_id, trace) = ingest.subscribe(OverflowPolicy::DropNewest, 4).unwrap();
        ingest.start().unwrap();
        for sequence in 0..6 {
            ingest.push(frame_event(sequence)).unwrap();
        }
        let rec_info = ingest.consumer_snapshot(rec_id).unwrap();
        assert_eq!(rec_info.state, ConsumerState::Failed);
        assert_eq!(rec_info.stats.queued_events, 2);
        assert_eq!(rec_info.stats.dropped_events, 4);
        assert_eq!(
            rec_info.stats.last_loss.unwrap().reason,
            LossReason::ConsumerFailed
        );
        assert_eq!(recording.recv().unwrap().events()[0].id.sequence, 0);
        assert!(recording.recv().is_err());
        assert_eq!(
            ingest
                .consumer_snapshot(trace_id)
                .unwrap()
                .stats
                .queued_events,
            6
        );
        assert_eq!(trace.try_iter().map(|batch| batch.len()).sum::<usize>(), 6);
        assert_eq!(ingest.stats().accepted_events, 6);
    }

    #[test]
    fn disconnection_and_shutdown_are_observable_and_nonblocking() {
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(3, 1, 1));
        let (id, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        ingest.start().unwrap();
        ingest.push(frame_event(2)).unwrap();
        ingest.push(frame_event(4)).unwrap();
        drop(receiver);
        assert!(ingest.flush().unwrap());
        assert_eq!(
            ingest.consumer_snapshot(id).unwrap().state,
            ConsumerState::Disconnected
        );
        assert_eq!(
            ingest
                .consumer_snapshot(id)
                .unwrap()
                .stats
                .last_loss
                .unwrap()
                .reason,
            LossReason::ConsumerDisconnected
        );
        assert!(!ingest.flush().unwrap());
        ingest.push(frame_event(6)).unwrap();
        ingest.shutdown().unwrap();
        assert_eq!(ingest.state(), IngestState::Stopped);
        assert_eq!(ingest.stats().accepted_events, 3);
        assert_eq!(
            ingest.consumer_snapshot(id).unwrap().stats.dropped_events,
            3
        );
    }

    #[test]
    fn final_partial_batch_drains_before_receiver_disconnect() {
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(4, 1, 1));
        let (id, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        ingest.start().unwrap();
        ingest.push(frame_event(1)).unwrap();
        ingest.push(frame_event(2)).unwrap();
        ingest.shutdown().unwrap();
        assert_eq!(
            ingest.consumer_snapshot(id).unwrap().state,
            ConsumerState::Closed
        );
        assert_eq!(receiver.recv().unwrap().len(), 2);
        assert!(receiver.recv().is_err());
        assert_eq!(ingest.staged_events(), 0);
    }

    #[test]
    fn producers_share_budget_until_last_batch_owner_releases_it() {
        let limits = config(2, 2, 2);
        let bytes = BoundedIngest::<CanFrame>::batch_bytes(limits).unwrap();
        let budget = BatchBudget::new(bytes * 2);
        let mut first =
            BoundedIngest::with_budget(SourceId::new(7), limits, budget.clone()).unwrap();
        let mut other =
            BoundedIngest::with_budget(SourceId::new(8), limits, budget.clone()).unwrap();
        let (_, first_trace) = first.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
        let (_, first_recorder) = first.subscribe(OverflowPolicy::FailConsumer, 2).unwrap();
        let (_, second_trace) = other.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
        first.start().unwrap();
        other.start().unwrap();

        first.push(frame_event(0)).unwrap();
        assert_eq!(budget.live_bytes(), bytes);
        assert!(first.flush().unwrap());
        let pinned = first_trace.try_recv().unwrap();
        let recorder_batch = first_recorder.try_recv().unwrap();
        assert!(pinned.shares_storage_with(&recorder_batch));
        assert_eq!(budget.live_bytes(), bytes);
        drop(recorder_batch);

        let mut event = frame_event(0);
        event.id.source = SourceId::new(8);
        other.push(event).unwrap();
        assert_eq!(budget.live_bytes(), bytes * 2);

        for seq in [1, 3] {
            assert_eq!(
                first.push(frame_event(seq)),
                Err(IngestError::BatchBudgetExhausted)
            );
        }
        assert_eq!(first.stats().accepted_events, 1);
        assert_eq!(first.stats().rejected_events, 2);
        assert_eq!(
            first.stats().last_rejection,
            Some(BatchLoss {
                source: SourceId::new(7),
                first_sequence: 3,
                last_sequence: 3,
                event_count: 1,
                reason: LossReason::BatchBudgetExhausted,
                first_timestamp: Some(frame_event(3).timestamp),
                last_timestamp: Some(frame_event(3).timestamp),
                channel: Some(ChannelId::new(1)),
            })
        );
        assert!(!first.flush().unwrap());

        other.shutdown().unwrap();
        assert_eq!(budget.live_bytes(), bytes * 2);
        drop(pinned);
        first.push(frame_event(4)).unwrap();
        first.shutdown().unwrap();
        drop(first);
        drop(other);
        assert_eq!(budget.live_bytes(), bytes * 2);
        assert_eq!(first_trace.try_recv().unwrap().events()[0].id.sequence, 4);
        drop(first_recorder);
        let other_batch = second_trace.try_recv().unwrap();
        assert_eq!(other_batch.events()[0].id.source, SourceId::new(8));
        assert_eq!(budget.live_bytes(), bytes);
        drop(other_batch);
        assert_eq!(budget.live_bytes(), 0);
        assert_eq!(budget.peak_bytes(), budget.limit_bytes());
    }

    #[test]
    fn evicted_history_can_still_have_a_charged_external_owner() {
        use crate::trace_history::{HistoryLimits, TraceHistory};

        let limits = config(1, 1, 1);
        let bytes = BoundedIngest::<CanFrame>::batch_bytes(limits).unwrap();
        let budget = BatchBudget::new(bytes * 2);
        let source = SourceId::new(7);
        let mut ingest = BoundedIngest::with_budget(source, limits, budget.clone()).unwrap();
        let mut history = TraceHistory::new(source, HistoryLimits::new(bytes, 1, 1).unwrap());
        let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        ingest.start().unwrap();

        ingest.push(frame_event(1)).unwrap();
        let pinned = receiver.try_recv().unwrap();
        history.append(pinned.clone()).unwrap();
        ingest.push(frame_event(2)).unwrap();
        assert_eq!(
            history
                .append(receiver.try_recv().unwrap())
                .unwrap()
                .evicted_events,
            1
        );
        assert_eq!(budget.live_bytes(), bytes * 2);
        assert_eq!(
            ingest.push(frame_event(3)),
            Err(IngestError::BatchBudgetExhausted)
        );
        drop(pinned);
        ingest.push(frame_event(4)).unwrap();
        assert_eq!(
            history
                .append(receiver.try_recv().unwrap())
                .unwrap()
                .evicted_events,
            1
        );
        assert_eq!(history.newest().unwrap().sequence, 4);
        assert_eq!(budget.live_bytes(), bytes);
        drop(history);
        assert_eq!(budget.live_bytes(), 0);
    }

    #[test]
    fn budget_validates_batch_capacity_and_releases_abandoned_staging() {
        let limits = config(4, 1, 1);
        let bytes = BoundedIngest::<CanFrame>::batch_bytes(limits).unwrap();
        let source = SourceId::new(7);
        assert!(matches!(
            BoundedIngest::<CanFrame>::with_budget(source, limits, BatchBudget::new(bytes - 1)),
            Err(IngestError::BatchBudgetExhausted)
        ));
        assert_eq!(
            BoundedIngest::<CanFrame>::batch_bytes(config(usize::MAX, 1, 1)),
            Err(IngestError::BatchSizeOverflow)
        );
        let budget = BatchBudget::new(bytes);
        let mut ingest = BoundedIngest::with_budget(source, limits, budget.clone()).unwrap();
        ingest.start().unwrap();
        assert_eq!(budget.live_bytes(), 0);
        ingest.push(frame_event(1)).unwrap();
        assert_eq!(budget.live_bytes(), bytes);
        drop(ingest);
        assert_eq!(budget.live_bytes(), 0);
    }

    #[test]
    fn virtual_can_fixture_replays_through_bounded_pipeline() {
        let fixtures = fixtures::mixed_classic_fd();
        let mut source = VirtualCanAdapter::new(
            SourceId::new(7),
            ClockDomainId::new(9),
            TimestampResolution::new(1, 1).unwrap(),
            &fixtures,
        )
        .unwrap();
        let limits = config(3, 2, 1);
        let budget = BatchBudget::new(2 * BoundedIngest::<CanFrame>::batch_bytes(limits).unwrap());
        let mut ingest =
            BoundedIngest::with_budget(SourceId::new(7), limits, budget.clone()).unwrap();
        let (_id, rx) = ingest.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
        ingest.start().unwrap();
        source.start().unwrap();
        source.advance_to(25).unwrap();
        while let Some(event) = source.next_due().unwrap() {
            ingest.push(event).unwrap();
        }
        ingest.shutdown().unwrap();
        let first = rx.recv().unwrap();
        let tail = rx.recv().unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(tail.len(), 1);
        assert_eq!(first.events()[1].value.data(), &[0xa5; 64]);
        assert_eq!(first.events()[2].direction, EventDirection::Tx);
        assert_eq!(tail.events()[0].timestamp.ticks, 25);
        assert!(rx.recv().is_err());
    }

    #[test]
    fn generic_non_can_variable_payloads_route_to_bounded_shared_consumers() {
        // Vec backing allocations are outside the current inline batch budget accounting.
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(2, 1, 2));
        let (_first_id, first_rx) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        let (_second_id, second_rx) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        ingest.start().unwrap();
        let expected = [
            (10, (0..3).map(|byte| byte as u8).collect::<Vec<_>>()),
            (11, (0..96).map(|byte| (byte * 7) as u8).collect::<Vec<_>>()),
        ];
        for (sequence, bytes) in &expected {
            let base = frame_event(*sequence);
            ingest
                .push(Observed {
                    id: base.id,
                    channel: base.channel,
                    timestamp: base.timestamp,
                    direction: base.direction,
                    value: bytes.clone(),
                })
                .unwrap();
        }
        ingest.shutdown().unwrap();

        let first = first_rx.recv().unwrap();
        let second = second_rx.recv().unwrap();
        assert!(first.shares_storage_with(&second));
        for batch in [&first, &second] {
            assert_eq!(batch.len(), expected.len());
            for (event, (sequence, bytes)) in batch.events().iter().zip(&expected) {
                let expected_metadata = frame_event(*sequence);
                assert_eq!(event.id, expected_metadata.id);
                assert_eq!(event.timestamp, expected_metadata.timestamp);
                assert_eq!(event.value, *bytes);
            }
        }
    }

    #[test]
    fn large_burst_keeps_queue_bounded_without_waiting_for_consumer() {
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(32, 1, 1));
        let (id, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        ingest.start().unwrap();
        for sequence in 0..10_000 {
            ingest.push(frame_event(sequence)).unwrap();
            assert!(ingest.staged_events() < 32);
        }
        ingest.shutdown().unwrap();
        let snapshot = ingest.consumer_snapshot(id).unwrap();
        assert_eq!(snapshot.stats.queued_events, 32);
        assert_eq!(snapshot.stats.dropped_events, 9_968);
        assert_eq!(ingest.stats().accepted_events, 10_000);
        assert_eq!(receiver.recv().unwrap().len(), 32);
        assert!(receiver.recv().is_err());
    }

    #[test]
    fn events_without_subscribers_are_accounted_separately() {
        let mut ingest = BoundedIngest::new(SourceId::new(7), config(2, 1, 1));
        ingest.start().unwrap();
        ingest.push(frame_event(0)).unwrap();
        ingest.push(frame_event(1)).unwrap();
        ingest.shutdown().unwrap();
        assert_eq!(ingest.stats().unrouted_events, 2);
        assert_eq!(ingest.stats().published_batches, 1);
    }
}
