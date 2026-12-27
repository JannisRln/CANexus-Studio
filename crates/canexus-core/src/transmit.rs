//! Headless, sans-IO CAN transmission scheduler (DEV-012).
//!
//! The scheduler never touches hardware, threads or clocks. The host supplies
//! monotonic time to [`TxScheduler::poll`] and receives [`TxRequest`]s that an
//! adapter (virtual or physical) must execute and then report through
//! [`TxScheduler::confirm`] / [`TxScheduler::fail`].
//!
//! # Safety posture (REQ-TX-007/008/017; authorization defaults are OPEN)
//!
//! The most conservative behaviour is implemented: nothing is requested unless
//! a job was started explicitly with [`TxScheduler::start`] and a
//! [`TxAuthorization`] naming every transmit channel; physical channels
//! additionally need `allow_physical`. Nothing starts on load. Relaxing this is
//! a later, explicit product decision.
//!
//! # Timing (REQ-TX-006)
//!
//! Timing is expressed in the host's time base. The scheduler orders due work
//! by (due time, job id) and reports lateness, but promises no real-time
//! behaviour beyond what the host loop and adapter provide.

pub mod event;
pub mod generator;
pub mod interactive;
pub mod job;
pub mod scheduler;
pub mod sequence;

pub use event::{StopReason, TxEvent, TxEventKind, TxFailure, TxTimestampKind};
pub use job::{DataMatch, RxMatch, TimeoutAction, TxJobKind, TxJobSpec, TxStep};
pub use scheduler::{ActiveJob, FrameUpdateError, TxRequest, TxScheduler, TxStats};

use std::time::Duration;

use crate::{dbc::codec::DbcMessageEncodeError, event::ChannelId};

/// Identifier of a started job, unique within one scheduler.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct JobId(pub(crate) u64);

impl JobId {
    /// Returns the numeric value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Identifier of one frame transmission request, unique within a scheduler.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RequestId(pub(crate) u64);

impl RequestId {
    /// Returns the numeric value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Whether a channel reaches a simulated or a real bus.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetKind {
    /// Virtual channel; transmission cannot reach real hardware.
    Virtual,
    /// Real adapter; needs the distinct `allow_physical` confirmation.
    Physical,
}

/// Explicit permission to transmit on a set of channels.
///
/// Physical targets additionally require [`Self::with_allow_physical`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TxAuthorization {
    channels: Vec<ChannelId>,
    allow_physical: bool,
}

impl TxAuthorization {
    /// Authorizes the given channels; physical transmission stays denied.
    pub fn new(channels: impl IntoIterator<Item = ChannelId>) -> Self {
        let mut list: Vec<ChannelId> = Vec::new();
        for channel in channels {
            if !list.contains(&channel) {
                list.push(channel);
            }
        }
        Self {
            channels: list,
            allow_physical: false,
        }
    }

    /// Sets the separate user confirmation for physical targets.
    #[must_use]
    pub fn with_allow_physical(mut self, allow: bool) -> Self {
        self.allow_physical = allow;
        self
    }

    /// Returns whether the channel is in the authorized set.
    #[must_use]
    pub fn covers(&self, channel: ChannelId) -> bool {
        self.channels.contains(&channel)
    }

    /// Returns whether physical targets were explicitly confirmed.
    #[must_use]
    pub const fn allow_physical(&self) -> bool {
        self.allow_physical
    }
}

/// Why an authorization check refused a job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxDenial {
    /// The channel was never registered with a target kind.
    UnknownChannel(ChannelId),
    /// The authorization token does not cover the channel.
    ChannelNotAuthorized(ChannelId),
    /// A physical channel was used without `allow_physical`.
    PhysicalNotConfirmed(ChannelId),
}

/// Why a job specification is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidJob {
    /// A sequence has no steps.
    EmptySequence,
    /// A sequence exceeds the configured step limit.
    SequenceTooLong {
        /// Requested number of steps.
        len: usize,
        /// Configured maximum.
        max: usize,
    },
    /// A cyclic period of zero would busy-loop.
    ZeroPeriod,
    /// A repetition count of `Some(0)`.
    ZeroRepetitions,
    /// Data match value and mask differ in length or exceed 64 bytes.
    BadDataMatch,
}

/// Failures of scheduler operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TxError {
    /// Authorization refused the job.
    Denied(TxDenial),
    /// The job specification is invalid.
    InvalidJob(InvalidJob),
    /// The configured active job limit is reached.
    TooManyJobs,
    /// The channel registry is full.
    TooManyChannels,
    /// The channel is already registered with another target kind.
    ChannelKindConflict(ChannelId),
    /// A limit in [`TxConfig`] is zero.
    InvalidConfig,
    /// The scheduler was disposed and accepts no new jobs.
    Disposed,
    /// No active job has this id.
    UnknownJob(JobId),
    /// Only active signal generators support pause and resume.
    NotGenerator(JobId),
    /// Unknown column or invalid state transition for the admitted program.
    InvalidGeneratorSignal(JobId, usize),
    /// Resuming would exceed the scheduler's nanosecond time base.
    GeneratorTimeOverflow(JobId),
    /// The job is not signal-driven.
    NotSignalDriven(JobId),
    /// No pending request has this id.
    UnknownRequest(RequestId),
    /// Time moved backwards.
    ClockMovedBackwards,
    /// Identifier space exhausted.
    IdExhausted,
    /// DBC encoding failed.
    Encode(DbcMessageEncodeError),
}

/// Why jobs are disposed in bulk (REQ-TX-009).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisposeReason {
    /// The project was closed.
    ProjectClosed,
    /// The adapter disconnected.
    AdapterDisconnected,
    /// The owning script was cancelled.
    ScriptCancelled,
    /// The owner lost ownership of the adapter or session.
    OwnershipLost,
}

/// Resource limits and timing policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxConfig {
    /// Maximum simultaneously active jobs.
    pub max_jobs: usize,
    /// Maximum steps of one sequence.
    pub max_sequence_steps: usize,
    /// Maximum requests returned by one `poll`.
    pub max_batch: usize,
    /// Maximum queued events; further events are counted as dropped.
    pub max_events: usize,
    /// Queue slots only safety events (stopped, cancelled, rejected,
    /// disposed) may use once ordinary events fill the rest. Must be smaller
    /// than `max_events`.
    pub safety_reserve: usize,
    /// Pending requests older than this are expired by `expire_pending`.
    pub max_pending_age: Duration,
    /// A sequence more than this far behind its timeline is re-anchored to
    /// the current time instead of replaying its waits in a burst.
    pub max_sequence_lag: Duration,
    /// Maximum requests awaiting confirmation; polling stalls when full.
    pub max_pending: usize,
    /// Maximum registered channels.
    pub max_channels: usize,
    /// Extra consecutive missed cyclic slots still sent late after a stall.
    /// Slots beyond this are skipped and counted, never burst.
    pub max_catch_up: u64,
    /// Lateness up to and including this value is not counted as late.
    pub late_tolerance: Duration,
}

impl Default for TxConfig {
    fn default() -> Self {
        Self {
            max_jobs: 32,
            max_sequence_steps: 64,
            max_batch: 16,
            max_events: 1024,
            safety_reserve: 64,
            max_pending_age: Duration::from_secs(5),
            max_sequence_lag: Duration::from_secs(1),
            max_pending: 256,
            max_channels: 16,
            max_catch_up: 1,
            late_tolerance: Duration::ZERO,
        }
    }
}

impl TxConfig {
    pub(crate) const fn is_valid(&self) -> bool {
        self.max_jobs > 0
            && self.max_sequence_steps > 0
            && self.max_batch > 0
            && self.max_events > 0
            && self.safety_reserve < self.max_events
            && self.max_pending > 0
            && self.max_channels > 0
    }
}

/// Converts a duration to saturating nanoseconds.
pub(crate) fn ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
