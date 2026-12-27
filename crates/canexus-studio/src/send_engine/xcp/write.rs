//! Explicit single-value calibration writes of a measuring XCP session.
//!
//! Each write is SET_MTA, one DOWNLOAD and a SHORT_UPLOAD that reads the
//! value back, one command at a time next to the running DAQ lists. A write
//! is sent once: rejection, loss or a stop ends it, nothing is retried.

use super::{evidence, Context, Duration, Next, Pending, Phase, Status, TxScheduler};
use canexus_core::xcp::{
    calibration::{TxContext, WriteBlock},
    scalar::{RawValue, ScalarType},
    Command, Response,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

/// Most writes waiting in one session.
const MAX_QUEUED: usize = 32;

/// One value to write, bound to the exact ELF plan of a session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WriteRequest {
    /// Plan the signal number belongs to.
    pub plan: u64,
    /// Signal number of the plan, starting at 1.
    pub signal: u64,
    pub value: RawValue,
    /// Chosen by the requester to recognize the result.
    pub token: u64,
}

/// Progress or final result of one write.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum WriteState {
    Queued,
    Writing,
    /// The ECU acknowledged the write and returned the same value.
    Verified,
    /// The ECU acknowledged the write, but then holds another value.
    Differs(RawValue),
    /// Acknowledged; the value could not be read back.
    Unread,
    /// XCP error code of the ECU. The value was not written.
    Rejected(u8),
    /// Ended before the value was sent.
    NotSent(&'static str),
    /// The value was sent, but the acknowledgement is missing.
    Unknown,
}

impl WriteState {
    pub(crate) fn finished(self) -> bool {
        !matches!(self, Self::Queued | Self::Writing)
    }
}

/// Latest write of each signal of a session, by signal number.
pub(crate) type Writes = Arc<BTreeMap<u64, (WriteRequest, WriteState)>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Address,
    Data,
    ReadBack,
}

#[derive(Default)]
pub(super) struct Writing {
    queue: VecDeque<WriteRequest>,
    active: Option<(WriteRequest, Step)>,
}

fn record(status: &mut Status, request: WriteRequest, state: WriteState) {
    Arc::make_mut(&mut status.writes).insert(request.signal, (request, state));
}

/// Ends every unfinished write of a lost or stopped session.
pub(super) fn abandon(pending: &mut Pending, status: &mut Status, reason: &'static str) {
    if let Some((request, step)) = pending.writing.active.take() {
        let state = match step {
            Step::Address => WriteState::NotSent(reason),
            Step::Data => WriteState::Unknown,
            Step::ReadBack => WriteState::Unread,
        };
        record(status, request, state);
    }
    for request in std::mem::take(&mut pending.writing.queue) {
        record(status, request, WriteState::NotSent(reason));
    }
}

impl super::DynamicPlan {
    /// The type signal `signal` is written as, or why it cannot be written.
    pub(crate) fn write_type(&self, signal: u64) -> Option<Result<ScalarType, WriteBlock>> {
        self.prepared.write_type(signal)
    }
}

impl Pending {
    pub(super) fn queue_write(&mut self, request: WriteRequest, status: &mut Status) {
        let refusal = if self.end || !matches!(status.phase, Phase::Measuring { .. }) {
            Some("The ECU is not being measured")
        } else if !self
            .dynamic
            .as_ref()
            .is_some_and(|d| d.plan.id == request.plan && d.plan.current())
        {
            Some("The firmware or the measured variables changed")
        } else if self.writing.queue.len() >= MAX_QUEUED {
            Some("Too many writes are waiting")
        } else if self
            .writing
            .queue
            .iter()
            .chain(self.writing.active.as_ref().map(|(active, _)| active))
            .any(|waiting| waiting.signal == request.signal)
        {
            // Keep the result of the write that is still running.
            return;
        } else {
            None
        };
        match refusal {
            Some(reason) => record(status, request, WriteState::NotSent(reason)),
            None => {
                self.writing.queue.push_back(request);
                record(status, request, WriteState::Queued);
            }
        }
    }

    /// Whether a write command is outstanding.
    pub(super) fn write_active(&self) -> bool {
        self.writing.active.is_some()
    }

    /// Takes the response of the outstanding write command and sends the
    /// next one. Returns whether another command is now outstanding.
    pub(super) fn continue_write(
        &mut self,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
        status: &mut Status,
    ) -> Result<bool, &'static str> {
        let (request, step) = *self.writing.active.as_ref().ok_or("Missing write")?;
        self.dispatched = None;
        self.echo = false;
        let frame = self.reply.take().ok_or("Missing write response")?;
        // On a protocol violation the step stays active; the lost session
        // then reports the write by the step it had reached.
        let response = self
            .session
            .receive(frame.value.data())
            .map_err(|_| "Malformed XCP reply")?;
        let state = match (step, response) {
            (Step::Address, Response::WritePrepared) if self.end => {
                let _ = self.session.discard_prepared_write();
                WriteState::NotSent("The ECU measurement was stopped")
            }
            (Step::Address, Response::WritePrepared) => {
                let command = self.write_command(request, Step::Data, context)?;
                self.writing.active = Some((request, Step::Data));
                self.issue(Next::Write(command), context, scheduler, now)?;
                return Ok(true);
            }
            (Step::Data, Response::Written) if self.end => WriteState::Unread,
            (Step::Data, Response::Written) => {
                let command = self.write_command(request, Step::ReadBack, context)?;
                self.writing.active = Some((request, Step::ReadBack));
                self.issue(Next::Write(command), context, scheduler, now)?;
                return Ok(true);
            }
            (Step::ReadBack, Response::Read(bytes)) => {
                let read = self
                    .dynamic
                    .as_ref()
                    .and_then(|d| d.plan.prepared.decode_read_back(request.signal, bytes).ok());
                match read {
                    Some(read) if read == request.value => WriteState::Verified,
                    Some(read) => WriteState::Differs(read),
                    None => WriteState::Unread,
                }
            }
            (Step::ReadBack, Response::Rejected { .. }) => WriteState::Unread,
            (_, Response::Rejected { code, .. }) => WriteState::Rejected(code),
            _ => return Err("Unexpected protocol response"),
        };
        self.writing.active = None;
        record(status, request, state);
        Ok(false)
    }

    /// Starts the next waiting write. Returns whether a command was sent.
    pub(super) fn start_write(
        &mut self,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
        status: &mut Status,
    ) -> Result<bool, &'static str> {
        while let Some(request) = self.writing.queue.pop_front() {
            match self.write_command(request, Step::Address, context) {
                Ok(command) => {
                    self.writing.active = Some((request, Step::Address));
                    self.issue(Next::Write(command), context, scheduler, now)?;
                    record(status, request, WriteState::Writing);
                    return Ok(true);
                }
                // Nothing was sent; the session continues as it is.
                Err(reason) => record(status, request, WriteState::NotSent(reason)),
            }
        }
        Ok(false)
    }

    fn write_command(
        &mut self,
        request: WriteRequest,
        step: Step,
        context: Context,
    ) -> Result<Command, &'static str> {
        let (dynamic, expected) = self
            .dynamic
            .as_ref()
            .zip(self.probe.identity)
            .ok_or("Missing ELF plan")?;
        let prepared = &dynamic.plan.prepared;
        let identity = evidence(expected, &self.identity);
        let access = TxContext {
            endpoint: context.generation,
            revision: request.plan,
            // The engine cancels the session as soon as TX is switched off.
            armed: true,
        };
        match step {
            Step::Address => prepared.prepare_write(
                &mut self.session,
                request.signal,
                request.value,
                identity,
                access,
            ),
            Step::Data => prepared.commit_write(&mut self.session, identity, access),
            Step::ReadBack => prepared.read_back(&mut self.session, request.signal),
        }
        .map_err(refusal)
    }
}

pub(super) fn refusal(error: canexus_core::xcp::calibration::Error) -> &'static str {
    use canexus_core::xcp::{calibration::Error, scalar::MapError, Error as Protocol};
    match error {
        Error::DynamicDaqIdentityRequired => "The ECU's firmware identity is not verified",
        Error::PhysicalLimit => "The value is outside the variable's limits",
        Error::WriteDenied => "This variable cannot be written",
        Error::ReadDenied => "This variable cannot be read",
        Error::Mapping(MapError::Protocol(Protocol::CalibrationUnavailable)) => {
            "The ECU offers no calibration access (CAL/PAG) over XCP"
        }
        Error::Codec(_) => "The value does not fit the variable's type",
        _ => "The request was refused before it was sent",
    }
}
