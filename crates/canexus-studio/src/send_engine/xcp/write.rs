//! Explicit single-value calibration writes of a measuring XCP session.
//!
//! Each write is SET_MTA, one DOWNLOAD and a SHORT_UPLOAD that reads the
//! value back, one command at a time next to the running DAQ lists. A write
//! is sent once: rejection, loss or a stop ends it, nothing is retried.
//!
//! A value behind pointers is written to the object that was measured when the
//! write was requested. The pointers are therefore read again right before
//! SET_MTA, and once more after the write. XCP cannot do this in one step: a
//! pointer that changes in between is reported, not prevented.

use super::{evidence, Context, Duration, Next, Pending, Phase, Status, TxScheduler};
use canexus_core::xcp::{
    calibration::{PointerFault, TxContext, WriteBlock},
    scalar::{MappedScalar, RawValue, ScalarType},
    Command, Response,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

const STOPPED: &str = "The ECU measurement was stopped";
const NO_TARGET: &str = "The pointer does not lead to a valid object now";
const CHANGED: &str =
    "The pointer changed since the write was requested. Check the value and write again";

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
    /// Acknowledged, but a pointer on the way changed meanwhile. The value
    /// may be in the object it led to before.
    Moved,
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

/// What a write is waiting for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    /// Read of a pointer on the way, by its position there. With the result
    /// of the write once that is known.
    Way(usize, Option<WriteState>),
    Command(Step),
}

/// A write and the address of its target when it was requested; `None` for a
/// target with a fixed address.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Job {
    request: WriteRequest,
    aim: Option<MappedScalar>,
}

#[derive(Default)]
pub(super) struct Writing {
    queue: VecDeque<Job>,
    active: Option<(Job, Stage)>,
}

fn record(status: &mut Status, request: WriteRequest, state: WriteState) {
    Arc::make_mut(&mut status.writes).insert(request.signal, (request, state));
}

/// Ends every unfinished write of a lost or stopped session.
pub(super) fn abandon(pending: &mut Pending, status: &mut Status, reason: &'static str) {
    if let Some((job, stage)) = pending.writing.active.take() {
        let state = match stage {
            Stage::Way(_, None) | Stage::Command(Step::Address) => WriteState::NotSent(reason),
            Stage::Way(_, Some(result)) => result,
            Stage::Command(Step::Data) => WriteState::Unknown,
            Stage::Command(Step::ReadBack) => WriteState::Unread,
        };
        record(status, job.request, state);
    }
    for job in std::mem::take(&mut pending.writing.queue) {
        record(status, job.request, WriteState::NotSent(reason));
    }
}

/// What follows from the pointers on the way to a target, just read: the
/// result of the write, or `None` if it can be sent now. `target` is `None` for
/// a fixed address, `aim` is where the target was when the write was requested
/// and `result` that of a write already sent.
fn verdict(
    target: Option<Result<MappedScalar, PointerFault>>,
    aim: Option<MappedScalar>,
    result: Option<WriteState>,
) -> Option<WriteState> {
    let same = target.is_none_or(|target| target.ok() == aim);
    match result {
        Some(_) if !same => Some(WriteState::Moved),
        Some(result) => Some(result),
        None if matches!(target, Some(Err(_))) => Some(WriteState::NotSent(NO_TARGET)),
        None if !same => Some(WriteState::NotSent(CHANGED)),
        None => None,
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
        let aim = self
            .dynamic
            .as_ref()
            .and_then(|d| d.following.pointers.address(request.signal));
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
            .any(|waiting| waiting.request.signal == request.signal)
        {
            // Keep the result of the write that is still running.
            return;
        } else if matches!(aim, Some(Err(_))) {
            Some(NO_TARGET)
        } else {
            None
        };
        match refusal {
            Some(reason) => record(status, request, WriteState::NotSent(reason)),
            None => {
                let aim = aim.and_then(Result::ok);
                self.writing.queue.push_back(Job { request, aim });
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
        let (job, stage) = *self.writing.active.as_ref().ok_or("Missing write")?;
        self.dispatched = None;
        self.echo = false;
        let frame = self.reply.take().ok_or("Missing write response")?;
        let step = match stage {
            Stage::Command(step) => step,
            Stage::Way(at, result) => {
                let pointer = *self.way(job).get(at).ok_or("Missing pointer")?;
                let answered = self.accept_pointer(pointer, &frame, status)?;
                let next = if answered { at + 1 } else { at };
                return self.follow_way(job, next, result, context, scheduler, now, status);
            }
        };
        // On a protocol violation the step stays active; the lost session
        // then reports the write by the step it had reached.
        let response = self
            .session
            .receive(frame.value.data())
            .map_err(|_| "Malformed XCP reply")?;
        let state = match (step, response) {
            (Step::Address, Response::WritePrepared) if self.end => {
                let _ = self.session.discard_prepared_write();
                WriteState::NotSent(STOPPED)
            }
            (Step::Address, Response::WritePrepared) => {
                self.command(job, Step::Data, context, scheduler, now)?;
                return Ok(true);
            }
            (Step::Data, Response::Written) if self.end => WriteState::Unread,
            (Step::Data, Response::Written) => {
                self.command(job, Step::ReadBack, context, scheduler, now)?;
                return Ok(true);
            }
            (Step::ReadBack, Response::Read(bytes)) => {
                let read = self.dynamic.as_ref().and_then(|d| {
                    let prepared = &d.plan.prepared;
                    prepared.decode_read_back(job.request.signal, bytes).ok()
                });
                match read {
                    Some(read) if read == job.request.value => WriteState::Verified,
                    Some(read) => WriteState::Differs(read),
                    None => WriteState::Unread,
                }
            }
            (Step::ReadBack, Response::Rejected { .. }) => WriteState::Unread,
            (_, Response::Rejected { code, .. }) => WriteState::Rejected(code),
            _ => return Err("Unexpected protocol response"),
        };
        if step == Step::ReadBack {
            return self.follow_way(job, 0, Some(state), context, scheduler, now, status);
        }
        self.finish(job, state, status);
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
        while let Some(job) = self.writing.queue.pop_front() {
            record(status, job.request, WriteState::Writing);
            if self.follow_way(job, 0, None, context, scheduler, now, status)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn finish(&mut self, job: Job, state: WriteState, status: &mut Status) {
        self.writing.active = None;
        record(status, job.request, state);
    }

    /// Pointers that lead to the target of a write.
    fn way(&self, job: Job) -> Vec<usize> {
        self.dynamic
            .as_ref()
            .map(|dynamic| dynamic.plan.prepared.way(job.request.signal))
            .unwrap_or_default()
    }

    /// Reads the pointer at position `at` on the way. After the last one, the
    /// write begins, or ends if its result is known. Returns whether a command
    /// was sent.
    #[allow(clippy::too_many_arguments)]
    fn follow_way(
        &mut self,
        job: Job,
        at: usize,
        result: Option<WriteState>,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
        status: &mut Status,
    ) -> Result<bool, &'static str> {
        if self.end {
            self.finish(job, result.unwrap_or(WriteState::NotSent(STOPPED)), status);
            return Ok(false);
        }
        if let Some(&pointer) = self.way(job).get(at) {
            if let Some(command) = self.pointer_command(pointer)? {
                self.writing.active = Some((job, Stage::Way(at, result)));
                self.issue(Next::Write(command), context, scheduler, now)?;
                return Ok(true);
            }
        }
        let target = self
            .dynamic
            .as_ref()
            .and_then(|d| d.following.pointers.address(job.request.signal));
        let state = match verdict(target, job.aim, result) {
            Some(state) => state,
            None => match self.write_command(job.request, Step::Address, context) {
                Ok(command) => {
                    self.writing.active = Some((job, Stage::Command(Step::Address)));
                    self.issue(Next::Write(command), context, scheduler, now)?;
                    return Ok(true);
                }
                // Nothing was sent; the session continues as it is.
                Err(reason) => WriteState::NotSent(reason),
            },
        };
        self.finish(job, state, status);
        Ok(false)
    }

    /// Sends the next command of the active write.
    fn command(
        &mut self,
        job: Job,
        step: Step,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<(), &'static str> {
        let command = self.write_command(job.request, step, context)?;
        self.writing.active = Some((job, Stage::Command(step)));
        self.issue(Next::Write(command), context, scheduler, now)?;
        Ok(())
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
        let pointers = &dynamic.following.pointers;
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
                pointers,
                identity,
                access,
            ),
            Step::Data => prepared.commit_write(&mut self.session, identity, access),
            Step::ReadBack => prepared.read_back(&mut self.session, request.signal, pointers),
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
        Error::Pointer(_) => NO_TARGET,
        Error::TargetReadOnly => "The pointer leads to read-only memory",
        Error::Mapping(MapError::Protocol(Protocol::CalibrationUnavailable)) => {
            "The ECU offers no calibration access (CAL/PAG) over XCP"
        }
        Error::Codec(_) => "The value does not fit the variable's type",
        _ => "The write was refused before it was sent",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::{
        scalar::{Codec, ElementMap, Width},
        AddressGranularity, ByteOrder,
    };

    #[test]
    fn a_write_goes_only_to_the_object_it_was_requested_for() {
        let codec = Codec::new(ScalarType::Unsigned(Width::Two), ByteOrder::LittleEndian);
        let map = ElementMap::new(0, 64, 0, 0, AddressGranularity::Byte).unwrap();
        let at = |address| map.map(address, codec).unwrap();
        let (old, new) = (at(8), at(16));
        // A fixed address has nothing to check.
        assert_eq!(verdict(None, None, None), None);
        assert_eq!(verdict(Some(Ok(old)), Some(old), None), None);
        assert_eq!(
            verdict(Some(Ok(new)), Some(old), None),
            Some(WriteState::NotSent(CHANGED))
        );
        assert_eq!(
            verdict(Some(Err(PointerFault::Null)), Some(old), None),
            Some(WriteState::NotSent(NO_TARGET))
        );
        // A result is only believed if the pointers stayed the same.
        for result in [WriteState::Verified, WriteState::Unread] {
            assert_eq!(verdict(None, None, Some(result)), Some(result));
            assert_eq!(
                verdict(Some(Ok(old)), Some(old), Some(result)),
                Some(result)
            );
            for target in [Ok(new), Err(PointerFault::Null)] {
                assert_eq!(
                    verdict(Some(target), Some(old), Some(result)),
                    Some(WriteState::Moved)
                );
            }
        }
    }
}
