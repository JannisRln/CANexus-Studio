//! Byte-accounted backing storage for variable-length typed observations.

use super::{BatchBudget, BatchLease};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        event::{ChannelId, EventDirection, Observed, RawEventId},
        ingest::{BoundedIngest, IngestConfig, IngestError, OverflowPolicy},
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
        let inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config).unwrap();
        let budget = BatchBudget::new(inline + 1500);
        let mut ingest =
            BoundedIngest::with_budget(SourceId::new(1), config, budget.clone()).unwrap();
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
        let inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config).unwrap();
        let budget = BatchBudget::new(inline);
        let mut ingest =
            BoundedIngest::with_budget(SourceId::new(1), config, budget.clone()).unwrap();
        ingest.start().unwrap();

        let payload = BudgetedBytes::try_from_slice(&budget, &[1]).unwrap();
        assert_eq!(
            ingest.push(observation(payload)),
            Err(IngestError::BatchBudgetExhausted)
        );
        assert_eq!(ingest.stats().rejected_events, 1);
        assert_eq!(ingest.stats().accepted_events, 0);
        assert_eq!(budget.live_bytes(), 0);
        assert_eq!(ingest.staged_events(), 0);
        ingest.shutdown().unwrap();
    }
}
