//! Observable transmission events (REQ-TX-010).

use std::time::Duration;

use super::{job::TimeoutAction, DisposeReason, JobId, RequestId, TxError};
use crate::{event::ChannelId, time::TimestampOrigin};

/// Which moment an event's timestamp describes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxTimestampKind {
    /// The scheduler's request time (not proof of bus transmission).
    Request,
    /// Adapter confirmation time with its origin (hardware, host, synthetic).
    Confirmation(TimestampOrigin),
    /// Scheduler time of a lifecycle or error report.
    Report,
}

/// Failure reported by the adapter for one request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxFailure {
    /// The adapter refused the frame.
    Rejected,
    /// Bus-off or error-passive condition prevented transmission.
    BusError,
    /// The adapter was disconnected.
    Disconnected,
    /// The request timed out in the adapter.
    AdapterTimeout,
}

/// Why a job ended before completing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    /// Stopped individually.
    User,
    /// Stopped by the central stop.
    StopAll,
    /// Disposed by lifecycle.
    Dispose(DisposeReason),
    /// A sequence wait timed out with the fail action.
    SequenceTimeout,
}

/// Event payload.
#[derive(Clone, Debug, PartialEq)]
pub enum TxEventKind {
    /// A job passed authorization and was started.
    JobStarted {
        /// Started job.
        job: JobId,
    },
    /// A start or update was refused or failed.
    Rejected {
        /// Job involved, when it exists.
        job: Option<JobId>,
        /// Cause.
        error: TxError,
    },
    /// A frame transmission was requested from the adapter.
    Requested {
        /// Zero-based waveform slot across cycles, including skipped slots.
        /// Absent for manual, ordinary cyclic and sequence requests.
        generator_slot: Option<u64>,
        /// Request id.
        request: RequestId,
        /// Owning job.
        job: JobId,
        /// Target channel.
        channel: ChannelId,
        /// Time the slot was due.
        scheduled: Duration,
        /// Request time minus due time.
        late: Duration,
    },
    /// The adapter confirmed the transmission.
    Confirmed {
        /// Request id.
        request: RequestId,
        /// Owning job.
        job: JobId,
        /// Target channel.
        channel: ChannelId,
    },
    /// The adapter reported a failure.
    Failed {
        /// Request id.
        request: RequestId,
        /// Owning job.
        job: JobId,
        /// Target channel.
        channel: ChannelId,
        /// Failure reason.
        error: TxFailure,
    },
    /// A job ended early.
    JobStopped {
        /// Job.
        job: JobId,
        /// Reason.
        reason: StopReason,
    },
    /// A job finished all its work.
    JobCompleted {
        /// Job.
        job: JobId,
    },
    /// A sequence wait timed out.
    JobTimeout {
        /// Job.
        job: JobId,
        /// Zero-based step index.
        step: usize,
        /// Configured reaction.
        action: TimeoutAction,
    },
    /// A request was withdrawn because its job was stopped. Adapters must
    /// discard it if not yet executed; a later `confirm` is rejected.
    Cancelled {
        /// Request id.
        request: RequestId,
        /// Owning job.
        job: JobId,
        /// Target channel.
        channel: ChannelId,
    },
    /// The scheduler was disposed.
    Disposed {
        /// Lifecycle reason.
        reason: DisposeReason,
    },
    /// A sequence fell too far behind and was re-anchored to current time.
    SequenceResync {
        /// Job.
        job: JobId,
        /// How far behind the timeline was.
        lag: Duration,
    },
    /// Cyclic slots were skipped after a stall instead of burst-sent.
    SlotsSkipped {
        /// Job.
        job: JobId,
        /// Number of skipped slots.
        count: u64,
    },
}

/// One queued event with a gap-detectable sequence number.
#[derive(Clone, Debug, PartialEq)]
pub struct TxEvent {
    /// Increases by one per emitted event, including dropped ones.
    pub seq: u64,
    /// Timestamp in the scheduler's time base (or adapter's for confirmations).
    pub at: Duration,
    /// Which moment `at` describes.
    pub timestamp: TxTimestampKind,
    /// Payload.
    pub kind: TxEventKind,
}

impl TxEventKind {
    /// Safety events may use the reserved queue capacity.
    #[must_use]
    pub const fn is_safety(&self) -> bool {
        matches!(
            self,
            Self::JobStopped { .. }
                | Self::Cancelled { .. }
                | Self::Rejected { .. }
                | Self::Disposed { .. }
        )
    }
}
