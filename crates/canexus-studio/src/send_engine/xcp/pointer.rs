//! Explicit reads of pointers and of the objects behind them in a measuring
//! XCP session.
//!
//! The plan decides every address and checks each pointer before the next
//! read ([`canexus_core::xcp::calibration::PointerRead`]); this module sends
//! one SHORT_UPLOAD at a time next to the running DAQ lists, taking turns
//! with polled variables. Requests are short, so they go before arrays.
//! Nothing is repeated by itself except a read the ECU was too busy for.

use super::{
    block::MAX_BUSY, evidence, write::refusal, Context, Duration, Next, Pending, Phase, Status,
    TxScheduler, ERR_CMD_BUSY,
};
use canexus_core::xcp::{
    calibration::{PointerError, PointerRead, PointerResult, PreparedPointer},
    Response,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

/// Most requests waiting in one session.
const MAX_QUEUED: usize = 16;

/// One request, bound to the exact ELF plan of a session.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PointerRequest {
    /// Plan the pointer number belongs to.
    pub plan: u64,
    /// Position of the pointer in the plan.
    pub pointer: u32,
    /// Chosen by the requester to recognize the result.
    pub token: u64,
    /// Fields that are followed from the variable on.
    pub path: Vec<u32>,
    /// Read what the pointer refers to, not only its value.
    pub object: bool,
}

/// Progress or final result of one request.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PointerState {
    Queued,
    Running {
        done: usize,
        total: usize,
    },
    Read(Arc<PointerResult>),
    /// XCP error code of the ECU, and the pointers read before.
    Rejected(u8, Vec<u64>),
    NotRead(&'static str),
}

impl PointerState {
    pub(crate) fn finished(&self) -> bool {
        !matches!(self, Self::Queued | Self::Running { .. })
    }
}

/// Latest request of each pointer of a session, by its number, with its token.
pub(crate) type Pointers = Arc<BTreeMap<u32, (u64, PointerState)>>;

struct Job {
    request: PointerRequest,
    read: PointerRead,
    /// "Busy" answers in a row.
    busy: u8,
}

#[derive(Default)]
pub(super) struct Reads {
    queue: VecDeque<PointerRequest>,
    job: Option<Job>,
    /// A command of `job` is on its way.
    outstanding: bool,
}

fn record(status: &mut Status, request: &PointerRequest, state: PointerState) {
    Arc::make_mut(&mut status.pointers).insert(request.pointer, (request.token, state));
}

/// Ends every unfinished request of a lost or stopped session.
pub(super) fn abandon(pending: &mut Pending, status: &mut Status, reason: &'static str) {
    let reads = std::mem::take(&mut pending.reads);
    let running = reads.job.map(|job| job.request);
    for request in running.into_iter().chain(reads.queue) {
        record(status, &request, PointerState::NotRead(reason));
    }
}

impl super::DynamicPlan {
    /// The pointers of this plan, or why one of them cannot be used.
    pub(crate) fn pointers(&self) -> &[Result<Arc<PreparedPointer>, PointerError>] {
        self.prepared.pointers()
    }
}

impl Pending {
    pub(super) fn queue_pointer(&mut self, request: PointerRequest, status: &mut Status) {
        let plan = self.dynamic.as_ref().map(|dynamic| &dynamic.plan);
        let reads = &mut self.reads;
        let refusal = if self.end || !matches!(status.phase, Phase::Measuring { .. }) {
            Some("The ECU is not being measured")
        } else if !plan.is_some_and(|plan| {
            plan.id == request.plan
                && plan.current()
                && plan
                    .prepared
                    .pointer(request.pointer as usize)
                    .is_some_and(|pointer| pointer.follow(&request.path).is_some())
        }) {
            Some("The firmware or the shown variables changed")
        } else if reads.queue.len() >= MAX_QUEUED {
            Some("Too many transfers are waiting")
        } else if reads
            .queue
            .iter()
            .chain(reads.job.as_ref().map(|job| &job.request))
            .any(|waiting| waiting.pointer == request.pointer)
        {
            // Keep the result of the request that is still running.
            return;
        } else {
            None
        };
        match refusal {
            Some(reason) => record(status, &request, PointerState::NotRead(reason)),
            None => {
                record(status, &request, PointerState::Queued);
                reads.queue.push_back(request);
            }
        }
    }

    /// Whether a read of a pointer or its object is outstanding.
    pub(super) fn pointer_active(&self) -> bool {
        self.reads.outstanding
    }

    /// Takes the response of the outstanding read.
    pub(super) fn continue_pointer(&mut self, status: &mut Status) -> Result<(), &'static str> {
        self.dispatched = None;
        self.echo = false;
        let frame = self.reply.take().ok_or("Missing pointer response")?;
        let response = self
            .session
            .receive(frame.value.data())
            .map_err(|_| "Malformed XCP reply")?;
        let mut job = self.reads.job.take().ok_or("Missing pointer request")?;
        self.reads.outstanding = false;
        let pointer = self
            .dynamic
            .as_ref()
            .and_then(|dynamic| dynamic.plan.prepared.pointer(job.request.pointer as usize))
            .ok_or("Missing ELF plan")?;
        let state = match response {
            Response::Read(bytes) => {
                job.busy = 0;
                match pointer.accept(&mut job.read, bytes) {
                    Ok(Some(result)) => PointerState::Read(Arc::new(result)),
                    Ok(None) => {
                        let (done, total) = pointer.progress(&job.read);
                        PointerState::Running { done, total }
                    }
                    Err(_) => PointerState::NotRead("The ECU returned an unusable value"),
                }
            }
            // Reading changes nothing: read the same bytes again.
            Response::Rejected {
                code: ERR_CMD_BUSY, ..
            } if job.busy < MAX_BUSY => {
                job.busy += 1;
                self.reads.job = Some(job);
                return Ok(());
            }
            Response::Rejected { code, .. } => {
                PointerState::Rejected(code, job.read.values().to_vec())
            }
            _ => return Err("Unexpected protocol response"),
        };
        let finished = state.finished();
        record(status, &job.request, state);
        if !finished {
            self.reads.job = Some(job);
        }
        Ok(())
    }

    /// Sends the next read, if a request waits. Returns whether it did.
    pub(super) fn start_pointer(
        &mut self,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
        status: &mut Status,
    ) -> Result<bool, &'static str> {
        loop {
            let Some((dynamic, expected)) = self.dynamic.as_ref().zip(self.probe.identity) else {
                return Ok(false);
            };
            let prepared = &dynamic.plan.prepared;
            if self.reads.job.is_none() {
                let Some(request) = self.reads.queue.pop_front() else {
                    return Ok(false);
                };
                let Some(read) = prepared
                    .pointer(request.pointer as usize)
                    .and_then(|pointer| pointer.begin(&request.path, request.object))
                else {
                    let state =
                        PointerState::NotRead("The firmware or the shown variables changed");
                    record(status, &request, state);
                    continue;
                };
                self.reads.job = Some(Job {
                    request,
                    read,
                    busy: 0,
                });
            }
            let Some(job) = &self.reads.job else {
                return Ok(false);
            };
            let identity = evidence(expected, &self.identity);
            let pointer = job.request.pointer as usize;
            match prepared.read_pointer(&mut self.session, pointer, &job.read, identity) {
                Ok(command) => {
                    self.issue(Next::Write(command), context, scheduler, now)?;
                    self.reads.outstanding = true;
                    self.take_turn();
                    return Ok(true);
                }
                // Nothing was sent; the session continues as it is.
                Err(error) => {
                    record(status, &job.request, PointerState::NotRead(refusal(error)));
                    self.reads.job = None;
                }
            }
        }
    }
}
