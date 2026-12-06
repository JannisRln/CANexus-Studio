//! Deterministic Ethernet capture fixture using the existing checked producer.
//!
//! The caller owns an immutable script of MAC captures without FCS. This
//! proof driver does not open a device, send traffic or start worker threads.

use std::sync::mpsc::Receiver;

use crate::{
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{
        BatchBudget, BudgetedBytes, BudgetedPayloadIngest, ConsumerId, ConsumerSnapshot,
        IngestConfig, IngestError, IngestState, IngestStats, OverflowPolicy, PayloadAdmissionError,
        PayloadError, SharedBatch,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

use super::{EthernetFrame, EthernetFrameError, FcsPresence};

/// One scheduled captured MAC frame, excluding FCS and preamble.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EthernetFixture<'a> {
    /// Source-local tick at which the observation becomes available.
    pub at_tick: u64,
    /// Logical Ethernet channel.
    pub channel: ChannelId,
    /// Observed direction; TX does not cause physical transmission.
    pub direction: EventDirection,
    /// Complete MAC capture bytes, without FCS.
    pub bytes: &'a [u8],
}

/// Script, configuration or lifecycle failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntheticError {
    /// A timestamp decreased at this fixture index.
    UnsortedFixture { index: usize },
    /// A fixture could not be parsed as a supported Ethernet frame.
    InvalidFrame {
        /// Zero-based fixture index.
        index: usize,
        /// Structural parse error.
        error: EthernetFrameError,
    },
    /// Caller attempted to move the synthetic clock backwards.
    ClockMovedBackwards,
    /// Source sequence cannot be represented.
    SequenceExhausted,
    /// Underlying ingestion configuration or lifecycle failure.
    Ingest(IngestError),
}

impl From<IngestError> for SyntheticError {
    fn from(error: IngestError) -> Self {
        Self::Ingest(error)
    }
}

/// Failure of one due observation, distinct from subscriber-local loss.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceLossReason {
    /// Backing allocation failed before producer admission.
    Payload(PayloadError),
    /// The checked producer rejected the observation.
    Admission(PayloadAdmissionError),
}

/// Identity and cause of one consumed but rejected fixture observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceLoss {
    /// Original source-local observation identity.
    pub id: RawEventId,
    /// Cause of the rejection.
    pub reason: SourceLossReason,
}

/// Result of polling at most one due fixture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PollOutcome {
    /// No observation is due.
    Idle,
    /// Observation accepted into staging, independent of subscriber delivery.
    Accepted(RawEventId),
    /// Observation consumed but not accepted; retrying advances the script.
    Lost(SourceLoss),
}

/// Source-local health available even when all consumer queues are full.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SourceHealth {
    /// Number of due fixtures consumed, including source-side rejections.
    pub attempted: u64,
    /// Number rejected before or during producer admission.
    pub lost: u64,
    /// Most recent rejected observation.
    pub last_loss: Option<SourceLoss>,
    /// Existing producer counters, including inline batch rejections.
    pub ingest: IngestStats,
}

/// Allocation-free scheduler for caller-owned Ethernet capture fixtures.
///
/// A new adapter is ready, not running. Equal timestamps preserve script
/// order. The returned borrowed observation carries the original source
/// sequence and clock; a session owns allocation, batching and fan-out.
pub struct VirtualEthernetAdapter<'a> {
    source: SourceId,
    domain: ClockDomainId,
    resolution: TimestampResolution,
    fixtures: &'a [EthernetFixture<'a>],
    next: usize,
    now: u64,
    state: IngestState,
}

impl<'a> VirtualEthernetAdapter<'a> {
    /// Validates chronological order and frame structure without copying.
    pub fn new(
        source: SourceId,
        domain: ClockDomainId,
        resolution: TimestampResolution,
        fixtures: &'a [EthernetFixture<'a>],
    ) -> Result<Self, SyntheticError> {
        for (index, fixture) in fixtures.iter().enumerate() {
            if index > 0 && fixtures[index - 1].at_tick > fixture.at_tick {
                return Err(SyntheticError::UnsortedFixture { index });
            }
            EthernetFrame::parse(fixture.bytes, FcsPresence::Absent)
                .map_err(|error| SyntheticError::InvalidFrame { index, error })?;
        }
        Ok(Self {
            source,
            domain,
            resolution,
            fixtures,
            next: 0,
            now: 0,
            state: IngestState::Ready,
        })
    }

    /// Returns the identity of this source.
    #[must_use]
    pub const fn source(&self) -> SourceId {
        self.source
    }

    /// Returns the current fixture lifecycle.
    #[must_use]
    pub const fn state(&self) -> IngestState {
        self.state
    }

    /// Returns the current synthetic clock.
    #[must_use]
    pub const fn now_ticks(&self) -> u64 {
        self.now
    }

    /// Counts fixtures not yet consumed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.fixtures.len() - self.next
    }

    /// Captures the scheduler cursor for session admission rollback.
    pub(crate) const fn checkpoint(&self) -> (usize, u64) {
        (self.next, self.now)
    }

    /// Restores only fixture progress after session shutdown rejects admission.
    pub(crate) fn restore_checkpoint(&mut self, checkpoint: (usize, u64)) {
        self.next = checkpoint.0;
        self.now = checkpoint.1;
    }

    /// Starts this single-use source.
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

    /// Stops permanently without consuming remaining fixtures.
    pub fn stop(&mut self) -> Result<(), IngestError> {
        self.require_running()?;
        self.state = IngestState::Stopped;
        Ok(())
    }

    fn require_running(&self) -> Result<(), IngestError> {
        match self.state {
            IngestState::Ready => Err(IngestError::NotRunning),
            IngestState::Stopped => Err(IngestError::Stopped),
            IngestState::Running => Ok(()),
        }
    }

    /// Advances monotonically and returns at most one due borrowed observation.
    ///
    /// The caller must report any subsequent admission rejection as loss;
    /// the fixture sequence is already consumed and is never retried.
    pub fn poll(&mut self, ticks: u64) -> Result<Option<Observed<&'a [u8]>>, SyntheticError> {
        self.require_running()?;
        if ticks < self.now {
            return Err(SyntheticError::ClockMovedBackwards);
        }
        self.now = ticks;
        let Some(fixture) = self.fixtures.get(self.next).copied() else {
            return Ok(None);
        };
        if fixture.at_tick > ticks {
            return Ok(None);
        }
        let sequence = u64::try_from(self.next).map_err(|_| SyntheticError::SequenceExhausted)?;
        sequence
            .checked_add(1)
            .ok_or(SyntheticError::SequenceExhausted)?;
        self.next += 1;
        Ok(Some(Observed {
            id: RawEventId {
                source: self.source,
                sequence,
            },
            channel: fixture.channel,
            timestamp: EventTimestamp::new(
                fixture.at_tick,
                self.domain,
                self.resolution,
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: fixture.direction,
            value: fixture.bytes,
        }))
    }
}

/// Checked-producer proof harness for the shared virtual Ethernet adapter.
///
/// Prefer the generation-scoped Ethernet session for application capture.
/// This harness preserves direct ingestion tests without a worker.
pub struct SyntheticEthernet<'a> {
    adapter: VirtualEthernetAdapter<'a>,
    lost: u64,
    last_loss: Option<SourceLoss>,
    ingest: BudgetedPayloadIngest,
}

impl<'a> SyntheticEthernet<'a> {
    /// Validates the script and creates a checked producer without copying fixtures.
    pub fn new(
        source: SourceId,
        domain: ClockDomainId,
        resolution: TimestampResolution,
        fixtures: &'a [EthernetFixture<'a>],
        config: IngestConfig,
        budget: BatchBudget,
    ) -> Result<Self, SyntheticError> {
        Ok(Self {
            adapter: VirtualEthernetAdapter::new(source, domain, resolution, fixtures)?,
            lost: 0,
            last_loss: None,
            ingest: BudgetedPayloadIngest::with_budget(source, config, budget)?,
        })
    }

    /// Registers an independent bounded consumer before start.
    pub fn subscribe(
        &mut self,
        policy: OverflowPolicy,
        queue_batches: usize,
    ) -> Result<(ConsumerId, Receiver<SharedBatch<BudgetedBytes>>), IngestError> {
        self.ingest.subscribe(policy, queue_batches)
    }

    /// Starts this single-use fixture.
    pub fn start(&mut self) -> Result<(), IngestError> {
        self.ingest.start()?;
        self.adapter.start()
    }

    /// Returns current lifecycle state.
    #[must_use]
    pub const fn state(&self) -> IngestState {
        self.ingest.state()
    }

    /// Returns the caller-controlled synthetic clock.
    #[must_use]
    pub const fn now_ticks(&self) -> u64 {
        self.adapter.now_ticks()
    }

    /// Number of not-yet-attempted fixtures (also readable after stop).
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.adapter.remaining()
    }

    /// Returns counters independently of queue occupancy.
    #[must_use]
    pub fn health(&self) -> SourceHealth {
        SourceHealth {
            attempted: self.adapter.next as u64,
            lost: self.lost,
            last_loss: self.last_loss,
            ingest: self.ingest.stats(),
        }
    }

    /// Returns one consumer's delivery and loss counters.
    #[must_use]
    pub fn consumer_snapshot(&self, id: ConsumerId) -> Option<ConsumerSnapshot> {
        self.ingest.consumer_snapshot(id)
    }

    /// Advances time monotonically and consumes at most one due fixture.
    ///
    /// Allocation and admission failures consume the source sequence and are
    /// reported explicitly. A full subscriber queue does not block this call.
    pub fn poll(&mut self, ticks: u64) -> Result<PollOutcome, SyntheticError> {
        let Some(observation) = self.adapter.poll(ticks)? else {
            return Ok(PollOutcome::Idle);
        };
        let id = observation.id;
        let value = match self.ingest.allocate_payload(observation.value) {
            Ok(value) => value,
            Err(error) => return Ok(self.record_loss(id, SourceLossReason::Payload(error))),
        };
        let event = Observed {
            id,
            channel: observation.channel,
            timestamp: observation.timestamp,
            direction: observation.direction,
            value,
        };
        match self.ingest.push(event) {
            Ok(()) => Ok(PollOutcome::Accepted(id)),
            Err(error) => Ok(self.record_loss(id, SourceLossReason::Admission(error))),
        }
    }

    /// Publishes a partial batch without waiting for consumers.
    pub fn flush(&mut self) -> Result<bool, IngestError> {
        self.ingest.flush()
    }

    /// Flushes the tail, closes producer senders and never waits for a receiver.
    ///
    /// Unattempted fixtures remain visible via [Self::remaining]. They were
    /// not captured and do not increment the loss counters.
    pub fn stop(&mut self) -> Result<(), IngestError> {
        self.ingest.shutdown()?;
        self.adapter.stop()
    }

    fn record_loss(&mut self, id: RawEventId, reason: SourceLossReason) -> PollOutcome {
        let loss = SourceLoss { id, reason };
        self.lost += 1;
        self.last_loss = Some(loss);
        PollOutcome::Lost(loss)
    }
}
