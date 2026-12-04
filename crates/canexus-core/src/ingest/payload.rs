//! Byte-accounted backing storage for variable-length typed observations.

use std::sync::mpsc::Receiver;

use crate::{event::Observed, SourceId};

use super::{
    BatchBudget, BatchLease, BoundedIngest, ConsumerId, ConsumerSnapshot, IngestConfig, IngestError,
    IngestState, IngestStats, OverflowPolicy, SharedBatch,
};

/// Failure to admit or allocate a variable-length payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PayloadError {
    /// Reserving payload bytes would exceed the shared managed budget.
    BudgetExhausted,
    /// The allocator could not reserve the requested capacity.
    AllocationFailed,
    /// The allocator returned more capacity than the reservation covers.
    ExcessCapacity,
}

/// Immutable, move-only payload whose allocation owns a shared budget charge.
///
/// The payload can be moved into an observation and subsequently shared by
/// immutable batch handles without cloning its bytes or its lease. The inline
/// representation is charged separately by budgeted ingestion. Only backing
/// buffer capacity is charged here, not allocator overhead.
/// Use [BudgetedPayloadIngest] to enforce that both allocations use the same
/// budget. Generic ingestion does not validate heap-owning payloads.
#[derive(Debug)]
pub struct BudgetedBytes {
    bytes: Vec<u8>,
    // Fields drop in declaration order: release backing storage before credit.
    _lease: BatchLease,
}

impl BudgetedBytes {
    /// Reserves managed bytes before allocating and copying the input.
    ///
    /// Allocation failure releases the reservation. An allocator that reports
    /// excess capacity is rejected rather than retaining unaccounted storage.
    /// This does not claim a bound on allocator metadata or transient RSS.
    pub fn try_from_slice(budget: &BatchBudget, bytes: &[u8]) -> Result<Self, PayloadError> {
        let lease = budget
            .reserve(bytes.len())
            .ok_or(PayloadError::BudgetExhausted)?;
        let mut storage = Vec::new();
        storage
            .try_reserve_exact(bytes.len())
            .map_err(|_| PayloadError::AllocationFailed)?;
        if storage.capacity() != bytes.len() {
            return Err(PayloadError::ExcessCapacity);
        }
        storage.extend_from_slice(bytes);
        Ok(Self {
            bytes: storage,
            _lease: lease,
        })
    }

    /// Returns the original payload without copying.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the payload length.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Reports whether the payload is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Failure to submit a byte-budgeted observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PayloadAdmissionError {
    /// The payload reservation belongs to a different budget instance.
    BudgetMismatch,
    /// The underlying batch producer rejected the observation.
    Ingest(IngestError),
}

/// Checked producer for variable-length byte payloads.
///
/// Both inline batch capacity and payload capacity are charged to the same
/// budget instance, not merely budgets with equal limits. The underlying
/// generic producer is private so this admission check cannot be bypassed
/// through this API. Generic [BoundedIngest] remains available for other types
/// but does not check their heap allocations.
///
/// A mismatched lease is rejected before generic admission, releases its
/// storage/credit, and leaves producer counters and staging unchanged. The
/// caller must report this explicit pre-admission failure as source loss.
pub struct BudgetedPayloadIngest {
    inner: BoundedIngest<BudgetedBytes>,
    budget: BatchBudget,
}

impl BudgetedPayloadIngest {
    /// Creates a producer whose inline and payload leases share one budget.
    pub fn with_budget(
        source: SourceId,
        config: IngestConfig,
        budget: BatchBudget,
    ) -> Result<Self, IngestError> {
        let inner = BoundedIngest::with_budget(source, config, budget.clone())?;
        Ok(Self { inner, budget })
    }

    /// Charge for one batch's inline storage, excluding payload backing.
    pub fn batch_bytes(config: IngestConfig) -> Result<usize, IngestError> {
        BoundedIngest::<BudgetedBytes>::batch_bytes(config)
    }

    /// Allocates payload backing against this producer's budget.
    pub fn allocate_payload(&self, bytes: &[u8]) -> Result<BudgetedBytes, PayloadError> {
        BudgetedBytes::try_from_slice(&self.budget, bytes)
    }

    /// Registers a bounded subscriber before starting.
    pub fn subscribe(
        &mut self,
        policy: OverflowPolicy,
        queue_batches: usize,
    ) -> Result<(ConsumerId, Receiver<SharedBatch<BudgetedBytes>>), IngestError> {
        self.inner.subscribe(policy, queue_batches)
    }

    /// Starts the one-shot producer.
    pub fn start(&mut self) -> Result<(), IngestError> {
        self.inner.start()
    }

    /// Rejects foreign payload leases before staging or allocating a batch.
    pub fn push(&mut self, event: Observed<BudgetedBytes>) -> Result<(), PayloadAdmissionError> {
        if !event.value._lease.belongs_to(&self.budget) {
            return Err(PayloadAdmissionError::BudgetMismatch);
        }
        self.inner
            .push(event)
            .map_err(PayloadAdmissionError::Ingest)
    }

    /// Returns lifecycle state.
    #[must_use]
    pub const fn state(&self) -> IngestState {
        self.inner.state()
    }

    /// Returns underlying producer counters.
    #[must_use]
    pub const fn stats(&self) -> IngestStats {
        self.inner.stats()
    }

    /// Returns the number of staged observations.
    #[must_use]
    pub fn staged_events(&self) -> usize {
        self.inner.staged_events()
    }

    /// Returns the configured maximum queued events per consumer.
    #[must_use]
    pub fn max_queued_events(&self) -> Option<usize> {
        self.inner.max_queued_events()
    }

    /// Returns subscriber delivery status.
    #[must_use]
    pub fn consumer_snapshot(&self, id: ConsumerId) -> Option<ConsumerSnapshot> {
        self.inner.consumer_snapshot(id)
    }

    /// Publishes a nonempty partial batch, if any.
    pub fn flush(&mut self) -> Result<bool, IngestError> {
        self.inner.flush()
    }

    /// Flushes the tail and closes the producer's senders.
    pub fn shutdown(&mut self) -> Result<(), IngestError> {
        self.inner.shutdown()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        event::{ChannelId, EventDirection, Observed, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn observation(payload: BudgetedBytes) -> Observed<BudgetedBytes> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: 0,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                123,
                ClockDomainId::new(3),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: payload,
        }
    }

    #[test]
    fn exact_bytes_and_budget_release() {
        let budget = BatchBudget::new(128);
        let mut input = [0x5a; 128];
        let payload = BudgetedBytes::try_from_slice(&budget, &input).unwrap();
        input.fill(0);
        assert_eq!(payload.as_slice(), &[0x5a; 128]);
        assert_eq!(payload.len(), 128);
        assert!(!payload.is_empty());
        assert_eq!(budget.live_bytes(), 128);
        assert_eq!(budget.peak_bytes(), 128);
        assert!(matches!(
            BudgetedBytes::try_from_slice(&budget, &[1]),
            Err(PayloadError::BudgetExhausted)
        ));
        assert_eq!(budget.live_bytes(), 128);
        drop(payload);
        assert_eq!(budget.live_bytes(), 0);
        assert!(BudgetedBytes::try_from_slice(&budget, &[1]).is_ok());
        assert_eq!(budget.live_bytes(), 0);
    }

    #[test]
    fn empty_payload_requires_no_backing_bytes() {
        let budget = BatchBudget::new(0);
        let payload = BudgetedBytes::try_from_slice(&budget, &[]).unwrap();
        assert!(payload.is_empty());
        assert_eq!(payload.as_slice(), &[]);
        assert_eq!(budget.live_bytes(), 0);
        assert!(matches!(
            BudgetedBytes::try_from_slice(&budget, &[0]),
            Err(PayloadError::BudgetExhausted)
        ));
    }

    #[test]
    fn consumers_pin_one_payload_allocation_until_final_batch_drop() {
        let config = IngestConfig::new(1, 1, 2).unwrap();
        let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
        let budget = BatchBudget::new(inline + 1500);
        let mut ingest =
            BudgetedPayloadIngest::with_budget(SourceId::new(1), config, budget.clone()).unwrap();
        let (_, first) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        let (_, second) = ingest.subscribe(OverflowPolicy::FailConsumer, 1).unwrap();
        ingest.start().unwrap();

        let payload = BudgetedBytes::try_from_slice(&budget, &[0xab; 1500]).unwrap();
        let pointer = payload.as_slice().as_ptr();
        ingest.push(observation(payload)).unwrap();
        ingest.shutdown().unwrap();
        drop(ingest);

        let a = first.try_recv().unwrap();
        let b = second.try_recv().unwrap();
        assert!(a.shares_storage_with(&b));
        assert_eq!(a.events()[0].value.as_slice().as_ptr(), pointer);
        assert_eq!(b.events()[0].value.as_slice(), &[0xab; 1500]);
        assert_eq!(b.events()[0].timestamp.ticks, 123);
        assert_eq!(budget.live_bytes(), inline + 1500);
        assert_eq!(budget.peak_bytes(), inline + 1500);
        drop(a);
        assert_eq!(budget.live_bytes(), inline + 1500);
        drop(b);
        assert_eq!(budget.live_bytes(), 0);
    }

    #[test]
    fn failed_batch_admission_releases_payload_credit() {
        let config = IngestConfig::new(1, 1, 1).unwrap();
        let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
        let budget = BatchBudget::new(inline);
        let mut ingest =
            BudgetedPayloadIngest::with_budget(SourceId::new(1), config, budget.clone()).unwrap();
        ingest.start().unwrap();

        let payload = BudgetedBytes::try_from_slice(&budget, &[1]).unwrap();
        assert_eq!(
            ingest.push(observation(payload)),
            Err(PayloadAdmissionError::Ingest(
                IngestError::BatchBudgetExhausted
            ))
        );
        assert_eq!(ingest.stats().rejected_events, 1);
        assert_eq!(ingest.stats().accepted_events, 0);
        assert_eq!(budget.live_bytes(), 0);
        assert_eq!(ingest.staged_events(), 0);
        ingest.shutdown().unwrap();
    }

    #[test]
    fn foreign_budget_is_rejected_even_with_equal_limits_and_existing_staging() {
        let config = IngestConfig::new(2, 1, 1).unwrap();
        let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
        let budget = BatchBudget::new(inline + 1500);
        let foreign = BatchBudget::new(budget.limit_bytes());
        let mut ingest =
            BudgetedPayloadIngest::with_budget(SourceId::new(1), config, budget.clone()).unwrap();
        ingest.start().unwrap();

        let payload = BudgetedBytes::try_from_slice(&foreign, &[0xab; 1500]).unwrap();
        assert_eq!(
            ingest.push(observation(payload)),
            Err(PayloadAdmissionError::BudgetMismatch)
        );
        assert_eq!(foreign.live_bytes(), 0);
        assert_eq!(budget.live_bytes(), 0);
        assert_eq!(ingest.stats().accepted_events, 0);
        assert_eq!(ingest.staged_events(), 0);

        let valid = ingest.allocate_payload(&[1]).unwrap();
        ingest.push(observation(valid)).unwrap();
        assert_eq!(budget.live_bytes(), inline + 1);
        let payload = BudgetedBytes::try_from_slice(&foreign, &[2]).unwrap();
        assert_eq!(
            ingest.push(observation(payload)),
            Err(PayloadAdmissionError::BudgetMismatch)
        );
        assert_eq!(foreign.live_bytes(), 0);
        assert_eq!(budget.live_bytes(), inline + 1);
        assert_eq!(ingest.stats().accepted_events, 1);
        assert_eq!(ingest.staged_events(), 1);
        ingest.shutdown().unwrap();
        assert_eq!(budget.live_bytes(), 0);
    }
}
