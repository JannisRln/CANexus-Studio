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

/// Single-owner synthetic capture driver, with no additional event queue.
///
/// All captured bytes are copied once from caller-owned fixtures into checked
/// budgeted backing, then shared through immutable batches. Sequence numbers
/// advance on source loss as well as acceptance. Equal timestamps preserve
/// input order. Consumers may parse a borrowed view with FCS marked absent.
///
/// This fixture uses the existing ingestion lifecycle, not the production
/// session host. A fresh source identity or external generation is required
/// for each new instance. The caller schedules polls and sparse flushes.
pub struct SyntheticEthernet<'a> {
    source: SourceId,
    domain: ClockDomainId,
    resolution: TimestampResolution,
    fixtures: &'a [EthernetFixture<'a>],
    next: usize,
    now: u64,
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
        self.ingest.start()
    }

    /// Returns current lifecycle state.
    #[must_use]
    pub const fn state(&self) -> IngestState {
        self.ingest.state()
    }

    /// Returns the caller-controlled synthetic clock.
    #[must_use]
    pub const fn now_ticks(&self) -> u64 {
        self.now
    }

    /// Number of not-yet-attempted fixtures (also readable after stop).
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.fixtures.len() - self.next
    }

    /// Returns counters independently of queue occupancy.
    #[must_use]
    pub fn health(&self) -> SourceHealth {
        SourceHealth {
            attempted: self.next as u64,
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
        match self.state() {
            IngestState::Ready => return Err(IngestError::NotRunning.into()),
            IngestState::Stopped => return Err(IngestError::Stopped.into()),
            IngestState::Running => {}
        }
        if ticks < self.now {
            return Err(SyntheticError::ClockMovedBackwards);
        }
        self.now = ticks;
        let Some(fixture) = self.fixtures.get(self.next).copied() else {
            return Ok(PollOutcome::Idle);
        };
        if fixture.at_tick > ticks {
            return Ok(PollOutcome::Idle);
        }
        let sequence = u64::try_from(self.next).map_err(|_| SyntheticError::SequenceExhausted)?;
        sequence
            .checked_add(1)
            .ok_or(SyntheticError::SequenceExhausted)?;
        let id = RawEventId {
            source: self.source,
            sequence,
        };
        self.next += 1;
        let value = match self.ingest.allocate_payload(fixture.bytes) {
            Ok(value) => value,
            Err(error) => return Ok(self.record_loss(id, SourceLossReason::Payload(error))),
        };
        let event = Observed {
            id,
            channel: fixture.channel,
            timestamp: EventTimestamp::new(
                fixture.at_tick,
                self.domain,
                self.resolution,
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: fixture.direction,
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
        self.ingest.shutdown()
    }

    fn record_loss(&mut self, id: RawEventId, reason: SourceLossReason) -> PollOutcome {
        let loss = SourceLoss { id, reason };
        self.lost += 1;
        self.last_loss = Some(loss);
        PollOutcome::Lost(loss)
    }
}
