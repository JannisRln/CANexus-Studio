//! Headless, sans-IO TX sequence engine (REQ-TX-001, REQ-TX-004).
//!
//! A [`SequenceDefinition`] is a validated, bounded list of [`SequenceStep`]s.
//! A [`SequenceRunner`] executes it as a deterministic state machine driven by
//! host time ([`SequenceRunner::on_time`]) and observed frames
//! ([`SequenceRunner::on_frame`]). The runner owns no clock, thread or I/O.
//!
//! # Authorization
//!
//! A `Send` step never bypasses the scheduler: it starts a
//! [`TxJobSpec::OneShot`] through [`TxScheduler::start`], so channel
//! registration, [`TxAuthorization`] coverage and the physical confirmation
//! are checked per send. A refusal fails the sequence with
//! [`SequenceFailure::Send`] and emits a visible [`SequenceEventKind::Failed`]
//! (the scheduler also emits its own `Rejected` event). Nothing is sent
//! before [`SequenceRunner::start`]. The host still polls the scheduler and
//! executes the resulting requests; adapter-level failures are reported on the
//! scheduler's event stream, not to the runner.
//!
//! # Conditions
//!
//! `WaitFor` reuses the typed [`Condition`] tree of the trigger engine (typed
//! only, DEV-DEC-017; no expression text). Each wait evaluates its condition
//! in a fresh single-trigger [`TriggerEngine`], so history from earlier steps
//! never satisfies it. The condition fires on a pulse or a false-to-true
//! level transition, like a trigger. Time conditions are rejected: the step
//! timeout is the time mechanism. Frames are evaluated by the trigger engine
//! and therefore need a representable elapsed time in one clock domain; the
//! host should keep that domain and the `now` passed to the runner on the same
//! time base. Frames stamped earlier than the wait began, or without a representable
//! elapsed time, are ignored.
//!
//! # Time and bounds
//!
//! Time is a monotonic `Duration`; regressions are clamped. A step's
//! timeline starts at the `now` of the call that entered it (no catch-up
//! bursts). A frame arriving in the same call as a deadline loses to the
//! timeout. One call processes at most
//! [`SequenceLimits::max_steps_per_call`] steps; the rest resume on the next
//! call. All loops are counted, so every sequence terminates.

use std::{collections::VecDeque, time::Duration};

use super::{scheduler::TxScheduler, JobId, TxAuthorization, TxDenial, TxError, TxJobSpec};
use crate::{
    can::CanFrame,
    event::{ChannelId, Observed},
    trigger::{
        Condition, EngineLimits, RearmPolicy, TriggerBuilder, TriggerEngine, TriggerError,
        TriggerId, TriggerOutput,
    },
};

/// Reaction when a `WaitFor` step times out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SequenceTimeout {
    /// Fail the sequence.
    Fail,
    /// Continue with the next step.
    Continue,
    /// Jump to `target`, at most `max_retries` times; the next timeout after
    /// that fails the sequence (the error branch).
    Goto {
        /// Step index to jump to.
        target: usize,
        /// Maximum number of jumps taken by this step.
        max_retries: u32,
    },
}

/// One sequence step.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SequenceStep {
    /// Transmit a frame through the scheduler's authorization path.
    Send {
        /// Target channel.
        channel: ChannelId,
        /// Frame.
        frame: CanFrame,
    },
    /// Pause for a non-zero duration.
    Wait(Duration),
    /// Wait for a typed condition (matching frame or decoded signal).
    WaitFor {
        /// Condition; must not contain time conditions.
        condition: Condition,
        /// Maximum wait; must be non-zero.
        timeout: Duration,
        /// Reaction to the timeout.
        on_timeout: SequenceTimeout,
    },
    /// Jump to `target`, taken at most `max_iterations` times; afterwards the
    /// step falls through to the next one.
    Goto {
        /// Step index to jump to.
        target: usize,
        /// Maximum number of jumps, `1..=SequenceLimits::max_iterations`.
        max_iterations: u32,
    },
    /// End the sequence successfully.
    Stop,
}

/// Resource bounds of definitions and runners.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SequenceLimits {
    /// Maximum steps per definition.
    pub max_steps: usize,
    /// Maximum value of any loop or retry count.
    pub max_iterations: u32,
    /// Maximum steps processed by one runner call.
    pub max_steps_per_call: usize,
    /// Maximum queued events; further events are counted as dropped.
    pub max_events: usize,
}

impl Default for SequenceLimits {
    fn default() -> Self {
        Self {
            max_steps: 256,
            max_iterations: 10_000,
            max_steps_per_call: 64,
            max_events: 256,
        }
    }
}

/// Why a definition or runner configuration is invalid.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SequenceError {
    /// A limit is zero.
    InvalidLimits,
    /// The definition has no steps.
    Empty,
    /// The definition exceeds `max_steps`.
    TooManySteps {
        /// Number of steps.
        len: usize,
        /// Configured maximum.
        max: usize,
    },
    /// A jump target is not a step index.
    TargetOutOfRange {
        /// Step holding the jump.
        step: usize,
        /// Offending target.
        target: usize,
    },
    /// A `Wait` or timeout of zero.
    ZeroDuration {
        /// Offending step.
        step: usize,
    },
    /// A loop or retry count of zero or above `max_iterations`.
    BadIterations {
        /// Offending step.
        step: usize,
    },
    /// A backward jump whose loop body contains no wait, which would spin.
    LoopWithoutWait {
        /// Step holding the backward jump.
        step: usize,
    },
    /// The condition tree is invalid.
    Condition {
        /// Offending step.
        step: usize,
        /// Cause reported by the trigger module.
        error: TriggerError,
    },
    /// A time condition inside a wait; use the step timeout instead.
    TimeConditionNotAllowed {
        /// Offending step.
        step: usize,
    },
}

/// A validated sequence (REQ-TX-001/004).
#[derive(Clone, Debug, PartialEq)]
pub struct SequenceDefinition {
    steps: Vec<SequenceStep>,
    source_addresses: Vec<(ChannelId, u8)>,
}

impl SequenceDefinition {
    /// Validates `steps` against `limits`.
    pub fn new(steps: Vec<SequenceStep>, limits: &SequenceLimits) -> Result<Self, SequenceError> {
        if limits.max_steps == 0 || limits.max_iterations == 0 || limits.max_steps_per_call == 0 {
            return Err(SequenceError::InvalidLimits);
        }
        if steps.is_empty() {
            return Err(SequenceError::Empty);
        }
        if steps.len() > limits.max_steps {
            return Err(SequenceError::TooManySteps {
                len: steps.len(),
                max: limits.max_steps,
            });
        }
        let len = steps.len();
        for (index, step) in steps.iter().enumerate() {
            let check_target = |target: usize| {
                if target < len {
                    Ok(())
                } else {
                    Err(SequenceError::TargetOutOfRange {
                        step: index,
                        target,
                    })
                }
            };
            let check_count = |count: u32| {
                if (1..=limits.max_iterations).contains(&count) {
                    Ok(())
                } else {
                    Err(SequenceError::BadIterations { step: index })
                }
            };
            match step {
                SequenceStep::Send { .. } | SequenceStep::Stop => {}
                SequenceStep::Wait(d) => {
                    if d.is_zero() {
                        return Err(SequenceError::ZeroDuration { step: index });
                    }
                }
                SequenceStep::WaitFor {
                    condition,
                    timeout,
                    on_timeout,
                } => {
                    if timeout.is_zero() {
                        return Err(SequenceError::ZeroDuration { step: index });
                    }
                    if contains(condition, |c| matches!(c, Condition::Time(_))) {
                        return Err(SequenceError::TimeConditionNotAllowed { step: index });
                    }
                    if contains(condition, |c| matches!(c, Condition::Bus(_))) {
                        let error = TriggerError::Unsupported("sequences see no bus events");
                        return Err(SequenceError::Condition { step: index, error });
                    }
                    let mut probe = new_engine();
                    add_condition(&mut probe, condition.clone())
                        .map_err(|error| SequenceError::Condition { step: index, error })?;
                    if let SequenceTimeout::Goto {
                        target,
                        max_retries,
                    } = on_timeout
                    {
                        check_target(*target)?;
                        check_count(*max_retries)?;
                    }
                }
                SequenceStep::Goto {
                    target,
                    max_iterations,
                } => {
                    check_target(*target)?;
                    check_count(*max_iterations)?;
                }
            }
        }
        if let Some(step) = find_spin_cycle(&steps) {
            return Err(SequenceError::LoopWithoutWait { step });
        }
        Ok(Self {
            steps,
            source_addresses: Vec::new(),
        })
    }

    /// Names the J1939 source addresses that frames of the sequence claim to
    /// come from. The host must not start the sequence, and must stop it, when
    /// another node uses one of them on the same channel.
    #[must_use]
    pub fn with_source_addresses(mut self, addresses: Vec<(ChannelId, u8)>) -> Self {
        self.source_addresses = addresses;
        self
    }

    /// The addresses given to [`Self::with_source_addresses`].
    #[must_use]
    pub fn source_addresses(&self) -> &[(ChannelId, u8)] {
        &self.source_addresses
    }

    /// Returns the steps.
    #[must_use]
    pub fn steps(&self) -> &[SequenceStep] {
        &self.steps
    }
}

/// Finds a control-flow cycle that never passes a `Wait`/`WaitFor` step (time
/// never advances around it). Returns the step holding the closing edge.
/// Waiting steps cut the graph, so timeout edges (which leave waits) are
/// covered by the wait itself. Iterative DFS, bounded by the step count.
fn find_spin_cycle(steps: &[SequenceStep]) -> Option<usize> {
    let n = steps.len();
    let waits = |i: usize| {
        matches!(
            steps[i],
            SequenceStep::Wait(_) | SequenceStep::WaitFor { .. }
        )
    };
    let succ = |i: usize| -> [Option<usize>; 2] {
        let next = (i + 1 < n).then_some(i + 1);
        match steps[i] {
            SequenceStep::Send { .. } => [next, None],
            SequenceStep::Goto { target, .. } => [Some(target), next],
            _ => [None, None],
        }
    };
    // 0 = unvisited, 1 = on stack, 2 = done.
    let mut color = vec![0u8; n];
    for root in 0..n {
        if waits(root) || color[root] != 0 {
            continue;
        }
        let mut stack = vec![(root, 0usize)];
        color[root] = 1;
        while let Some((node, edge)) = stack.pop() {
            if edge >= 2 {
                color[node] = 2;
                continue;
            }
            stack.push((node, edge + 1));
            let Some(to) = succ(node)[edge] else { continue };
            if waits(to) {
                continue;
            }
            match color[to] {
                1 => return Some(node),
                0 => {
                    color[to] = 1;
                    stack.push((to, 0));
                }
                _ => {}
            }
        }
    }
    None
}

/// Whether `wanted` holds for the condition or a part of it.
fn contains(condition: &Condition, wanted: fn(&Condition) -> bool) -> bool {
    wanted(condition)
        || match condition {
            Condition::And(c) | Condition::Or(c) => c.iter().any(|c| contains(c, wanted)),
            Condition::Not(child)
            | Condition::Count { child, .. }
            | Condition::Within { child, .. } => contains(child, wanted),
            _ => false,
        }
}

fn new_engine() -> TriggerEngine {
    TriggerEngine::new(EngineLimits {
        max_triggers: 1,
        ..EngineLimits::default()
    })
}

fn add_condition(engine: &mut TriggerEngine, condition: Condition) -> Result<(), TriggerError> {
    engine.add(
        TriggerBuilder::new(TriggerId(0), condition)
            .rearm(RearmPolicy::Once)
            .build(),
    )
}

/// Why a sequence failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SequenceFailure {
    /// A `WaitFor` timed out with the fail action or exhausted retries.
    Timeout {
        /// Step index.
        step: usize,
    },
    /// The scheduler refused a send because it was not authorized.
    Unauthorized {
        /// Step index.
        step: usize,
        /// Denial reported by the scheduler.
        denial: TxDenial,
    },
    /// The scheduler failed a send for another reason.
    Send {
        /// Step index.
        step: usize,
        /// Scheduler error.
        error: TxError,
    },
    /// The condition engine could not be set up (internal; validated earlier).
    Condition {
        /// Step index.
        step: usize,
    },
}

/// Observable runner state (REQ-TX-007).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SequenceStatus {
    /// Not started.
    Idle,
    /// Executing; `step` is the next step to run.
    Running {
        /// Step index.
        step: usize,
    },
    /// Blocked in a `Wait` or `WaitFor` step.
    Waiting {
        /// Step index.
        step: usize,
    },
    /// Finished normally.
    Completed,
    /// Ended with an error.
    Failed(SequenceFailure),
    /// Cancelled by the host.
    Cancelled,
}

impl SequenceStatus {
    /// Returns whether the runner reached a final state.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed(_) | Self::Cancelled)
    }
}

/// Event payload (REQ-TX-010).
#[derive(Clone, Debug, PartialEq)]
pub enum SequenceEventKind {
    /// The sequence was started.
    Started,
    /// A frame was handed to the scheduler as a one-shot job.
    Sent {
        /// Step index.
        step: usize,
        /// Scheduler job carrying the frame.
        job: JobId,
    },
    /// A `Wait` elapsed.
    WaitElapsed {
        /// Step index.
        step: usize,
    },
    /// A `WaitFor` condition was satisfied.
    ConditionMet {
        /// Step index.
        step: usize,
    },
    /// A `WaitFor` timed out.
    TimedOut {
        /// Step index.
        step: usize,
        /// Configured reaction.
        action: SequenceTimeout,
    },
    /// A jump was taken.
    Jumped {
        /// Step holding the jump.
        from: usize,
        /// Destination.
        to: usize,
    },
    /// Finished normally.
    Completed,
    /// Ended with an error.
    Failed(SequenceFailure),
    /// Cancelled by the host.
    Cancelled,
}

/// One queued event with a gap-detectable sequence number, mirroring
/// [`TxEvent`](super::TxEvent).
#[derive(Clone, Debug, PartialEq)]
pub struct SequenceEvent {
    /// Increases by one per emitted event, including dropped ones.
    pub seq: u64,
    /// Runner time of the event.
    pub at: Duration,
    /// Payload.
    pub kind: SequenceEventKind,
}

enum Block {
    None,
    Timer {
        deadline: Duration,
    },
    Condition {
        engine: Box<TriggerEngine>,
        deadline: Duration,
        since: Duration,
    },
}

/// Deterministic sans-IO executor of one [`SequenceDefinition`].
pub struct SequenceRunner {
    def: SequenceDefinition,
    limits: SequenceLimits,
    status: SequenceStatus,
    pc: usize,
    block: Block,
    counters: Vec<u32>,
    retries: Vec<u32>,
    jobs: Vec<JobId>,
    events: VecDeque<SequenceEvent>,
    next_seq: u64,
    dropped: u64,
    now: Duration,
}

impl std::fmt::Debug for SequenceRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SequenceRunner")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl SequenceRunner {
    /// Creates an idle runner. Nothing is sent until [`Self::start`].
    pub fn new(def: SequenceDefinition, limits: SequenceLimits) -> Result<Self, SequenceError> {
        if limits.max_steps == 0
            || limits.max_iterations == 0
            || limits.max_steps_per_call == 0
            || limits.max_events == 0
            || def.steps.len() > limits.max_steps
        {
            return Err(SequenceError::InvalidLimits);
        }
        let n = def.steps.len();
        Ok(Self {
            def,
            limits,
            status: SequenceStatus::Idle,
            pc: 0,
            block: Block::None,
            counters: vec![0; n],
            retries: vec![0; n],
            jobs: Vec::new(),
            events: VecDeque::new(),
            next_seq: 0,
            dropped: 0,
            now: Duration::ZERO,
        })
    }

    /// The sequence this runner executes.
    #[must_use]
    pub const fn definition(&self) -> &SequenceDefinition {
        &self.def
    }

    /// Returns the current status.
    #[must_use]
    pub fn status(&self) -> &SequenceStatus {
        &self.status
    }

    /// Whether frames of the sequence still wait for the adapter. A host that
    /// lets a runner continue only without such frames paces it by the bus.
    #[must_use]
    pub fn has_open_frames(&self, scheduler: &TxScheduler) -> bool {
        self.jobs.iter().any(|job| scheduler.has_job_work(*job))
    }

    /// When the runner continues without a frame: the end of its current
    /// wait, or at once while steps are left over from the last call. `None`
    /// before the start and after the end.
    #[must_use]
    pub fn next_due(&self) -> Option<Duration> {
        match (&self.status, &self.block) {
            (SequenceStatus::Waiting { .. }, Block::Timer { deadline })
            | (SequenceStatus::Waiting { .. }, Block::Condition { deadline, .. }) => {
                Some(*deadline)
            }
            (SequenceStatus::Running { .. }, _) => Some(self.now),
            _ => None,
        }
    }

    /// Returns the number of events dropped because the queue was full.
    #[must_use]
    pub const fn events_dropped(&self) -> u64 {
        self.dropped
    }

    /// Removes and returns up to `max` queued events, oldest first.
    pub fn drain_events(&mut self, max: usize) -> Vec<SequenceEvent> {
        let n = max.min(self.events.len());
        self.events.drain(..n).collect()
    }

    /// Starts the sequence. Only valid once, from `Idle`; returns `false`
    /// otherwise. Runs steps until the first block or the per-call budget.
    pub fn start(
        &mut self,
        now: Duration,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
    ) -> bool {
        if self.status != SequenceStatus::Idle {
            return false;
        }
        self.now = now;
        self.status = SequenceStatus::Running { step: 0 };
        self.emit(SequenceEventKind::Started);
        self.run(scheduler, auth);
        true
    }

    /// Advances time: expires waits and continues pending steps.
    pub fn on_time(&mut self, now: Duration, scheduler: &mut TxScheduler, auth: &TxAuthorization) {
        if self.status.is_terminal() || self.status == SequenceStatus::Idle {
            return;
        }
        self.now = self.now.max(now);
        self.run(scheduler, auth);
    }

    /// Feeds one observed frame to the current wait, after processing time up
    /// to `now`. Frames are evaluated only by the wait that is current when
    /// the frame arrives.
    pub fn on_frame(
        &mut self,
        observed: &Observed<CanFrame>,
        now: Duration,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
    ) {
        self.on_time(now, scheduler, auth);
        let SequenceStatus::Waiting { step } = self.status else {
            return;
        };
        let since_ns = match &self.block {
            Block::Condition { since, .. } => u64::try_from(since.as_nanos()).unwrap_or(u64::MAX),
            _ => return,
        };
        if observed
            .timestamp
            .elapsed_ns()
            .is_some_and(|t| t < since_ns)
        {
            return;
        }
        let met = match &mut self.block {
            Block::Condition { engine, .. } => engine
                .on_frame(observed)
                .iter()
                .any(|o| matches!(o, TriggerOutput::Fired(_))),
            _ => false,
        };
        if met {
            self.block = Block::None;
            self.emit(SequenceEventKind::ConditionMet { step });
            self.pc = step + 1;
            self.status = SequenceStatus::Running { step: self.pc };
            self.run(scheduler, auth);
        }
    }

    /// Cancels immediately and idempotently. Jobs this sequence started that
    /// still have active or unconfirmed work are withdrawn (REQ-TX-007/009).
    pub fn cancel(&mut self, now: Duration, scheduler: &mut TxScheduler) {
        if self.status.is_terminal() {
            return;
        }
        self.now = self.now.max(now);
        self.block = Block::None;
        self.stop_jobs(scheduler);
        self.status = SequenceStatus::Cancelled;
        self.emit(SequenceEventKind::Cancelled);
    }

    fn stop_jobs(&mut self, scheduler: &mut TxScheduler) {
        for job in self.jobs.drain(..) {
            // A completed one-shot can still be queued at the adapter.
            scheduler.withdraw_job(job);
        }
    }

    fn emit(&mut self, kind: SequenceEventKind) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.events.len() >= self.limits.max_events {
            let terminal = matches!(
                kind,
                SequenceEventKind::Completed
                    | SequenceEventKind::Failed(_)
                    | SequenceEventKind::Cancelled
            );
            // The terminal event is always kept: evict the oldest instead.
            if !terminal || self.events.pop_front().is_none() {
                self.dropped = self.dropped.saturating_add(1);
                return;
            }
            self.dropped = self.dropped.saturating_add(1);
        }
        self.events.push_back(SequenceEvent {
            seq,
            at: self.now,
            kind,
        });
    }

    fn fail(&mut self, failure: SequenceFailure, scheduler: &mut TxScheduler) {
        self.block = Block::None;
        self.stop_jobs(scheduler);
        self.status = SequenceStatus::Failed(failure.clone());
        self.emit(SequenceEventKind::Failed(failure));
    }

    /// Resets loop counters of steps in `from..to` so nested loops re-arm.
    fn reset_counters(&mut self, from: usize, to: usize) {
        for i in from..to.min(self.counters.len()) {
            self.counters[i] = 0;
            self.retries[i] = 0;
        }
    }

    fn jump(&mut self, from: usize, to: usize) {
        if to <= from {
            self.reset_counters(to, from);
        }
        self.emit(SequenceEventKind::Jumped { from, to });
        self.pc = to;
    }

    /// Processes the current block and subsequent steps within the budget.
    fn run(&mut self, scheduler: &mut TxScheduler, auth: &TxAuthorization) {
        let mut budget = self.limits.max_steps_per_call;
        loop {
            if self.status.is_terminal() {
                return;
            }
            match &self.block {
                Block::None => {}
                Block::Timer { deadline } => {
                    if self.now < *deadline {
                        return;
                    }
                    let step = self.pc;
                    self.block = Block::None;
                    self.emit(SequenceEventKind::WaitElapsed { step });
                    self.pc += 1;
                }
                Block::Condition { deadline, .. } => {
                    if self.now < *deadline {
                        return;
                    }
                    let step = self.pc;
                    self.block = Block::None;
                    if !self.handle_timeout(step, scheduler) {
                        return;
                    }
                }
            }
            if budget == 0 {
                self.status = SequenceStatus::Running { step: self.pc };
                return;
            }
            budget -= 1;
            self.execute(scheduler, auth);
            if matches!(self.status, SequenceStatus::Waiting { .. }) {
                // Entered a block; re-check whether it already expired is not
                // needed because deadlines are strictly in the future.
                return;
            }
        }
    }

    /// Applies the timeout reaction; returns `false` when the sequence ended.
    fn handle_timeout(&mut self, step: usize, scheduler: &mut TxScheduler) -> bool {
        let Some(SequenceStep::WaitFor { on_timeout, .. }) = self.def.steps.get(step) else {
            return true;
        };
        let action = *on_timeout;
        self.emit(SequenceEventKind::TimedOut { step, action });
        match action {
            SequenceTimeout::Fail => {
                self.fail(SequenceFailure::Timeout { step }, scheduler);
                false
            }
            SequenceTimeout::Continue => {
                self.pc = step + 1;
                true
            }
            SequenceTimeout::Goto {
                target,
                max_retries,
            } => {
                if self.retries[step] >= max_retries {
                    self.fail(SequenceFailure::Timeout { step }, scheduler);
                    false
                } else {
                    self.retries[step] += 1;
                    if target <= step {
                        // Keep this step's own retry count across the loop.
                        let kept = self.retries[step];
                        self.reset_counters(target, step + 1);
                        self.retries[step] = kept;
                    }
                    self.emit(SequenceEventKind::Jumped {
                        from: step,
                        to: target,
                    });
                    self.pc = target;
                    true
                }
            }
        }
    }

    fn execute(&mut self, scheduler: &mut TxScheduler, auth: &TxAuthorization) {
        let step = self.pc;
        let Some(current) = self.def.steps.get(step).cloned() else {
            self.status = SequenceStatus::Completed;
            self.emit(SequenceEventKind::Completed);
            return;
        };
        self.status = SequenceStatus::Running { step };
        match current {
            SequenceStep::Send { channel, frame } => {
                match scheduler.start(TxJobSpec::OneShot { channel, frame }, auth, self.now) {
                    Ok(job) => {
                        // Keep active or unconfirmed jobs, bounding the list.
                        self.jobs.retain(|j| scheduler.has_job_work(*j));
                        self.jobs.push(job);
                        self.emit(SequenceEventKind::Sent { step, job });
                        self.pc += 1;
                    }
                    Err(TxError::Denied(denial)) => {
                        self.fail(SequenceFailure::Unauthorized { step, denial }, scheduler);
                    }
                    Err(error) => self.fail(SequenceFailure::Send { step, error }, scheduler),
                }
            }
            SequenceStep::Wait(d) => {
                self.block = Block::Timer {
                    deadline: self.now.saturating_add(d),
                };
                self.status = SequenceStatus::Waiting { step };
            }
            SequenceStep::WaitFor {
                condition, timeout, ..
            } => {
                let mut engine = new_engine();
                if add_condition(&mut engine, condition).is_err() {
                    self.fail(SequenceFailure::Condition { step }, scheduler);
                    return;
                }
                engine.start(self.now);
                self.block = Block::Condition {
                    engine: Box::new(engine),
                    deadline: self.now.saturating_add(timeout),
                    since: self.now,
                };
                self.status = SequenceStatus::Waiting { step };
            }
            SequenceStep::Goto {
                target,
                max_iterations,
            } => {
                if self.counters[step] < max_iterations {
                    self.counters[step] += 1;
                    let kept = self.counters[step];
                    self.jump(step, target);
                    if target <= step {
                        self.counters[step] = kept;
                    }
                } else {
                    self.pc += 1;
                }
            }
            SequenceStep::Stop => {
                self.status = SequenceStatus::Completed;
                self.emit(SequenceEventKind::Completed);
            }
        }
    }
}
