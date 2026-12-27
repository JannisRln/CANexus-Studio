//! Explicit reads and writes of arrays and data blocks in a measuring XCP
//! session.
//!
//! A block is transferred in pieces of whole elements, one command at a time
//! next to the running DAQ lists, taking turns with polled variables. Every
//! piece of a write is SET_MTA, one DOWNLOAD and a SHORT_UPLOAD that reads it
//! back. A write is sent once: rejection, loss or a stop ends it, and the
//! result says for each element what is known about it.

use super::{
    evidence,
    write::{refusal, Step},
    Context, Duration, Next, Pending, Phase, Status, TxScheduler, ERR_CMD_BUSY,
};
use canexus_core::xcp::{
    calibration::{BlockError, PreparedBlock, TxContext},
    scalar::RawValue,
    Response,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

/// Most block jobs waiting in one session.
const MAX_QUEUED: usize = 16;
/// Largest response of a Classic CAN session.
const MAX_CTO: usize = 8;
/// Most "busy" answers in a row before a read gives up.
pub(super) const MAX_BUSY: u8 = 50;

/// Elements to write with their values, in ascending order.
pub(crate) type Changes = Arc<[(u32, RawValue)]>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BlockAction {
    /// Read every element once.
    Read,
    Write(Changes),
}

/// One job, bound to the exact ELF plan of a session.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BlockRequest {
    /// Plan the block number belongs to.
    pub plan: u64,
    /// Position of the block in the plan.
    pub block: u32,
    /// Chosen by the requester to recognize the result.
    pub token: u64,
    pub action: BlockAction,
}

/// Progress or final result of one job.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BlockState {
    Queued,
    Running {
        done: usize,
        total: usize,
    },
    /// Every element, read one after the other.
    Read(Arc<[RawValue]>),
    /// XCP error code of the ECU for a read.
    ReadRejected(u8),
    /// The read ended early; nothing is shown of it.
    NotRead(&'static str),
    /// What is known about each element of a write.
    Written(Arc<[(u32, super::WriteState)]>),
}

impl BlockState {
    pub(crate) fn finished(&self) -> bool {
        !matches!(self, Self::Queued | Self::Running { .. })
    }
}

/// Latest job of each block of a session, by block number, with its token.
pub(crate) type Blocks = Arc<BTreeMap<u32, (u64, BlockState)>>;

struct Job {
    request: BlockRequest,
    /// Elements read, or written with a known result.
    done: usize,
    /// Elements of the outstanding or next piece.
    piece: usize,
    /// Step of the outstanding command of a write.
    step: Option<Step>,
    values: Vec<RawValue>,
    results: Vec<(u32, super::WriteState)>,
    /// Progress shown last.
    reported: usize,
    /// "Busy" answers in a row.
    busy: u8,
}

#[derive(Default)]
pub(super) struct Transfers {
    queue: VecDeque<BlockRequest>,
    job: Option<Job>,
    /// A command of `job` is on its way.
    outstanding: bool,
    /// The last command belonged to a block or pointer, so a due poll goes
    /// first.
    turn_used: bool,
}

fn record(status: &mut Status, request: &BlockRequest, state: BlockState) {
    Arc::make_mut(&mut status.blocks).insert(request.block, (request.token, state));
}

/// The result of a job of which nothing more is sent.
fn ended(request: &BlockRequest, reason: &'static str) -> BlockState {
    match &request.action {
        BlockAction::Read => BlockState::NotRead(reason),
        BlockAction::Write(changes) => BlockState::Written(
            changes
                .iter()
                .map(|&(index, _)| (index, super::WriteState::NotSent(reason)))
                .collect(),
        ),
    }
}

impl Job {
    fn new(request: BlockRequest) -> Self {
        Self {
            request,
            done: 0,
            piece: 0,
            step: None,
            values: Vec::new(),
            results: Vec::new(),
            reported: 0,
            busy: 0,
        }
    }

    fn changes(&self) -> Option<&Changes> {
        match &self.request.action {
            BlockAction::Read => None,
            BlockAction::Write(changes) => Some(changes),
        }
    }

    fn total(&self, block: &PreparedBlock) -> usize {
        self.changes().map_or(block.len(), |changes| changes.len())
    }

    /// Whole elements the next piece covers.
    fn next_piece(&self, block: &PreparedBlock) -> usize {
        let Some(changes) = self.changes() else {
            return block.read_chunk(MAX_CTO).min(block.len() - self.done);
        };
        let rest = &changes[self.done..];
        let first = rest.first().map_or(0, |&(index, _)| index);
        rest.iter()
            .take(block.write_chunk())
            .zip(first..)
            .take_while(|((index, _), expected)| index == expected)
            .count()
    }

    /// Gives every element of the current piece the same result.
    fn settle(&mut self, state: super::WriteState) {
        let piece = self.changes().map_or(Vec::new(), |changes| {
            changes[self.done..self.done + self.piece]
                .iter()
                .map(|&(index, _)| (index, state))
                .collect()
        });
        self.results.extend(piece);
        self.done += self.piece;
    }

    /// Ends the job; elements without a result were not sent.
    fn finish(mut self, reason: &'static str) -> (BlockRequest, BlockState) {
        let state = match self.changes() {
            None => BlockState::NotRead(reason),
            Some(changes) => {
                let rest = changes[self.done..]
                    .iter()
                    .map(|&(index, _)| (index, super::WriteState::NotSent(reason)))
                    .collect::<Vec<_>>();
                self.results.extend(rest);
                BlockState::Written(std::mem::take(&mut self.results).into())
            }
        };
        (self.request, state)
    }
}

/// Ends every unfinished job of a lost or stopped session.
pub(super) fn abandon(pending: &mut Pending, status: &mut Status, reason: &'static str) {
    let transfers = &mut pending.transfers;
    if let Some(mut job) = transfers.job.take() {
        if std::mem::take(&mut transfers.outstanding) {
            match job.step {
                Some(Step::Data) => job.settle(super::WriteState::Unknown),
                Some(Step::ReadBack) => job.settle(super::WriteState::Unread),
                Some(Step::Address) | None => {}
            }
        }
        let (request, state) = job.finish(reason);
        record(status, &request, state);
    }
    for request in std::mem::take(&mut transfers.queue) {
        let state = ended(&request, reason);
        record(status, &request, state);
    }
}

impl super::DynamicPlan {
    /// The blocks of this plan, or why one of them cannot be used.
    pub(crate) fn blocks(&self) -> &[Result<PreparedBlock, BlockError>] {
        self.prepared.blocks()
    }
}

impl Pending {
    pub(super) fn queue_block(&mut self, request: BlockRequest, status: &mut Status) {
        let plan = self.dynamic.as_ref().map(|dynamic| &dynamic.plan);
        let transfers = &mut self.transfers;
        let refusal = if self.end || !matches!(status.phase, Phase::Measuring { .. }) {
            Some("The ECU is not being measured")
        } else if !plan.is_some_and(|plan| {
            plan.id == request.plan
                && plan.current()
                && plan
                    .prepared
                    .block(request.block as usize)
                    .is_some_and(|block| valid(block, &request.action))
        }) {
            Some("The firmware or the shown variables changed")
        } else if transfers.queue.len() >= MAX_QUEUED {
            Some("Too many transfers are waiting")
        } else if transfers
            .queue
            .iter()
            .chain(transfers.job.as_ref().map(|job| &job.request))
            .any(|waiting| waiting.block == request.block)
        {
            // Keep the result of the job that is still running.
            return;
        } else {
            None
        };
        match refusal {
            Some(reason) => record(status, &request, ended(&request, reason)),
            None => {
                record(status, &request, BlockState::Queued);
                transfers.queue.push_back(request);
            }
        }
    }

    /// Whether a block command is outstanding.
    pub(super) fn block_active(&self) -> bool {
        self.transfers.outstanding
    }

    /// Whether a block may send before the next due poll.
    pub(super) fn block_turn(&self) -> bool {
        !self.transfers.turn_used
    }

    pub(super) fn take_turn(&mut self) {
        self.transfers.turn_used = true;
    }

    pub(super) fn give_turn(&mut self) {
        self.transfers.turn_used = false;
    }

    /// Takes the response of the outstanding block command. Returns whether
    /// another command of the same piece is now outstanding.
    pub(super) fn continue_block(
        &mut self,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
        status: &mut Status,
    ) -> Result<bool, &'static str> {
        self.dispatched = None;
        self.echo = false;
        let frame = self.reply.take().ok_or("Missing block response")?;
        // On a protocol violation the command stays outstanding; the lost
        // session then reports the piece by the step it had reached.
        let response = self
            .session
            .receive(frame.value.data())
            .map_err(|_| "Malformed XCP reply")?;
        let job = self.transfers.job.as_mut().ok_or("Missing block job")?;
        let block = self
            .dynamic
            .as_ref()
            .and_then(|dynamic| dynamic.plan.prepared.block(job.request.block as usize))
            .ok_or("Missing ELF plan")?;
        let mut stop = None;
        match (job.step, response) {
            (None, Response::Read(bytes)) => {
                let values = block.decode(bytes).unwrap_or_default();
                if values.len() == job.piece {
                    job.values.extend(values);
                    job.done += job.piece;
                    job.busy = 0;
                } else {
                    stop = Some(BlockState::NotRead("The ECU returned an unusable value"));
                }
            }
            // Reading changes nothing: read the same piece again.
            (
                None,
                Response::Rejected {
                    code: ERR_CMD_BUSY, ..
                },
            ) if job.busy < MAX_BUSY => job.busy += 1,
            (None, Response::Rejected { code, .. }) => stop = Some(BlockState::ReadRejected(code)),
            (Some(Step::Address), Response::WritePrepared) if self.end => {
                let _ = self.session.discard_prepared_write();
                self.transfers.outstanding = false;
                return Ok(false);
            }
            (Some(Step::Address), Response::WritePrepared) => {
                return self.send_block(Step::Data, context, scheduler, now);
            }
            (Some(Step::Data), Response::Written) if self.end => {
                job.settle(super::WriteState::Unread);
            }
            (Some(Step::Data), Response::Written) => {
                return self.send_block(Step::ReadBack, context, scheduler, now);
            }
            (Some(Step::ReadBack), Response::Read(bytes)) => {
                let read = block.decode(bytes).unwrap_or_default();
                let changes = job
                    .changes()
                    .map_or(&[][..], |changes| &changes[job.done..job.done + job.piece]);
                let results: Vec<_> = changes
                    .iter()
                    .enumerate()
                    .map(|(at, &(index, sent))| {
                        let state = match read.get(at) {
                            Some(&value) if value == sent => super::WriteState::Verified,
                            Some(&value) => super::WriteState::Differs(value),
                            None => super::WriteState::Unread,
                        };
                        (index, state)
                    })
                    .collect();
                job.results.extend(results);
                job.done += job.piece;
            }
            (Some(Step::ReadBack), Response::Rejected { .. }) => {
                job.settle(super::WriteState::Unread);
            }
            (Some(_), Response::Rejected { code, .. }) => {
                // The other elements would be refused for the same reason.
                job.settle(super::WriteState::Rejected(code));
                self.transfers.outstanding = false;
                self.end_block("The ECU refused another element of this write", status);
                return Ok(false);
            }
            _ => return Err("Unexpected protocol response"),
        }
        job.step = None;
        self.transfers.outstanding = false;
        let (done, total) = (job.done, job.total(block));
        if stop.is_none() && done == total {
            stop = Some(match job.changes() {
                None => BlockState::Read(std::mem::take(&mut job.values).into()),
                Some(_) => BlockState::Written(std::mem::take(&mut job.results).into()),
            });
        }
        if let Some(state) = stop {
            if let Some(job) = self.transfers.job.take() {
                record(status, &job.request, state);
            }
        } else if done - job.reported >= total.div_ceil(50) {
            job.reported = done;
            let request = job.request.clone();
            record(status, &request, BlockState::Running { done, total });
        }
        Ok(false)
    }

    /// Sends the first command of the next piece, if a job waits. Returns
    /// whether a command was sent.
    pub(super) fn start_block(
        &mut self,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
        status: &mut Status,
    ) -> Result<bool, &'static str> {
        loop {
            if self.transfers.job.is_none() {
                let Some(request) = self.transfers.queue.pop_front() else {
                    return Ok(false);
                };
                self.transfers.job = Some(Job::new(request));
            }
            let Some(job) = self.transfers.job.as_mut() else {
                return Ok(false);
            };
            let Some(block) = self
                .dynamic
                .as_ref()
                .and_then(|dynamic| dynamic.plan.prepared.block(job.request.block as usize))
            else {
                self.end_block("The firmware or the shown variables changed", status);
                continue;
            };
            job.piece = job.next_piece(block);
            let first = job.done == 0;
            let announce = first.then(|| {
                let total = job.total(block);
                (job.request.clone(), BlockState::Running { done: 0, total })
            });
            match self.block_command(Step::Address, context) {
                Ok(command) => {
                    self.issue(Next::Write(command), context, scheduler, now)?;
                    self.transfers.outstanding = true;
                    self.transfers.turn_used = true;
                    if let Some((request, state)) = announce {
                        record(status, &request, state);
                    }
                    return Ok(true);
                }
                // Nothing was sent; the session continues as it is.
                Err(reason) => self.end_block(reason, status),
            }
        }
    }

    fn end_block(&mut self, reason: &'static str, status: &mut Status) {
        if let Some(job) = self.transfers.job.take() {
            let (request, state) = job.finish(reason);
            record(status, &request, state);
        }
    }

    fn send_block(
        &mut self,
        step: Step,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<bool, &'static str> {
        let command = self.block_command(step, context)?;
        self.issue(Next::Write(command), context, scheduler, now)?;
        Ok(true)
    }

    /// Builds the command of `step` for the current piece; a read has only
    /// its first step.
    fn block_command(
        &mut self,
        step: Step,
        context: Context,
    ) -> Result<canexus_core::xcp::Command, &'static str> {
        let (dynamic, expected) = self
            .dynamic
            .as_ref()
            .zip(self.probe.identity)
            .ok_or("Missing ELF plan")?;
        let prepared = &dynamic.plan.prepared;
        let identity = evidence(expected, &self.identity);
        let job = self.transfers.job.as_mut().ok_or("Missing block job")?;
        let block = job.request.block as usize;
        let access = TxContext {
            endpoint: context.generation,
            revision: job.request.plan,
            // The engine cancels the session as soon as TX is switched off.
            armed: true,
        };
        let (done, piece) = (job.done, job.piece);
        let session = &mut self.session;
        let command = match (&job.request.action, step) {
            (BlockAction::Read, _) => prepared.read_block(session, block, done, piece, identity),
            (BlockAction::Write(changes), step) => {
                let part = &changes[done..done + piece];
                let first = part.first().map_or(0, |&(index, _)| index as usize);
                match step {
                    Step::Address => {
                        let values: Vec<_> = part.iter().map(|&(_, value)| value).collect();
                        prepared
                            .prepare_block_write(session, block, first, &values, identity, access)
                    }
                    Step::Data => prepared.commit_write(session, identity, access),
                    Step::ReadBack => prepared.read_block(session, block, first, piece, identity),
                }
            }
        }
        .map_err(refusal)?;
        job.step = job.changes().is_some().then_some(step);
        Ok(command)
    }
}

/// Whether every element of a write exists, once and in ascending order.
fn valid(block: &PreparedBlock, action: &BlockAction) -> bool {
    match action {
        BlockAction::Read => true,
        BlockAction::Write(changes) => {
            changes
                .last()
                .is_some_and(|&(last, _)| (last as usize) < block.len())
                && changes.is_sorted_by(|a, b| a.0 < b.0)
        }
    }
}
