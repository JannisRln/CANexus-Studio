//! Toolkit-independent host of the core TX sequence runners (DEV-012, REQ-TX-001/004/007/009/010).
//!
//! The host owns one [`SequenceRunner`] per running sequence and borrows the
//! engine's [`TxScheduler`] for every call, so every `Send` step goes through
//! the same channel registration and [`TxAuthorization`] checks as a manual
//! send. It never touches a clock, thread or channel: the worker passes
//! monotonic time and delivered frames in, exactly like the other engine parts.
//!
//! Safety posture: a start while disarmed is refused here (before the runner
//! exists); the engine cancels every runner on disarm, Stop all and dispose.
//! All collections are bounded.

use std::{
    collections::{BTreeMap, VecDeque},
    time::Duration,
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed},
    transmit::{
        sequence::{
            SequenceDefinition, SequenceEventKind, SequenceFailure, SequenceLimits, SequenceRunner,
            SequenceStatus, SequenceTimeout,
        },
        TxAuthorization, TxScheduler,
    },
};

use crate::send_engine::VIRTUAL_CHANNELS;

/// Identifier of one sequence, chosen by the UI.
pub type SeqId = u64;
/// Runs of generator sequences have IDs from here on; the sequences of the
/// Transmit widget count from 1.
pub const FIRST_GENERATOR_RUN: SeqId = 1 << 62;
const FIRST_WIDGET_RUN: SeqId = 1 << 63;
/// Low bits of a run ID with the number of the generator sequence.
const NUMBER_BITS: u32 = 30;
const NUMBER_MASK: SeqId = (1 << NUMBER_BITS) - 1;

/// ID of the run a widget starts as its `count`th. Later runs have higher IDs.
#[must_use]
pub const fn widget_run(sequence: u32, count: u64) -> SeqId {
    FIRST_WIDGET_RUN | (count << NUMBER_BITS) | (sequence as SeqId & NUMBER_MASK)
}

/// ID of the runs triggers start. It is the same each time, because the worker
/// starts them on its own and the widget must find them.
#[must_use]
pub const fn trigger_run(sequence: u32) -> SeqId {
    FIRST_GENERATOR_RUN | (sequence as SeqId & NUMBER_MASK)
}

/// Number of the generator sequence a run belongs to.
fn sequence_number(id: SeqId) -> Option<u32> {
    (id >= FIRST_GENERATOR_RUN).then_some((id & NUMBER_MASK) as u32)
}

/// Sequences that may run at the same time.
pub const MAX_RUNNING_SEQUENCES: usize = 16;
/// Retained per-sequence status entries; older finished ones are forgotten.
pub const MAX_SEQUENCE_STATUS: usize = 64;
/// Retained sequence log entries.
pub const SEQUENCE_LOG_LIMIT: usize = 64;
/// Events drained from one runner per call.
const EVENT_BATCH: usize = 64;

/// Observable state of one sequence.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SeqState {
    /// Executing steps.
    #[default]
    Running,
    /// Blocked in a Wait or WaitFor step.
    Waiting,
    /// Finished normally.
    Completed,
    /// Ended with an error; see [`SeqStatus::failure`].
    Failed,
    /// Stopped by the user, Stop all, disarm or capture end.
    Cancelled,
    /// The start was refused; see [`SeqStatus::message`].
    Refused,
}

impl SeqState {
    /// Whether the sequence is no longer executing.
    #[must_use]
    pub const fn is_final(self) -> bool {
        !matches!(self, Self::Running | Self::Waiting)
    }

    /// Short label for the UI.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Waiting => "Waiting",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Refused => "Refused",
        }
    }
}

/// Status of one sequence as published to the UI.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SeqStatus {
    /// State.
    pub state: SeqState,
    /// Zero-based current (or last) step.
    pub step: Option<usize>,
    /// Goto jumps taken (loop iterations).
    pub iterations: u32,
    /// Timeout retries taken.
    pub retries: u32,
    /// Frames handed to the scheduler.
    pub sent: u64,
    /// Last failure, if the sequence failed.
    pub failure: Option<String>,
    /// Start refusal or other message.
    pub message: Option<String>,
    /// Engine time of the start or its refusal.
    pub started: Duration,
}

/// One entry of the bounded sequence event list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeqLogEntry {
    /// Engine time of the event.
    pub at: Duration,
    /// Sequence the entry belongs to.
    pub seq: SeqId,
    /// Text; steps are one-based.
    pub text: String,
}

/// Runs the sequences of one TX engine.
pub struct SequenceHost {
    runners: BTreeMap<SeqId, SequenceRunner>,
    status: BTreeMap<SeqId, SeqStatus>,
    log: VecDeque<SeqLogEntry>,
    limits: SequenceLimits,
    dirty: bool,
    /// Channels the runners may target.
    channels: Vec<ChannelId>,
    /// Whether the channels are physical (needs the confirmed arm).
    physical: bool,
}

impl Default for SequenceHost {
    fn default() -> Self {
        Self::new()
    }
}

/// The authorization of this panel: the registered channels of the active
/// target. Physical targets are covered only through the engine's explicit,
/// per-session arming (a sequence cannot start while disarmed).
fn authorization(channels: &[ChannelId], physical: bool) -> TxAuthorization {
    TxAuthorization::new(channels.iter().copied()).with_allow_physical(physical)
}

impl SequenceHost {
    /// Creates an empty host with the core default limits.
    #[must_use]
    pub fn new() -> Self {
        Self {
            runners: BTreeMap::new(),
            status: BTreeMap::new(),
            log: VecDeque::new(),
            limits: SequenceLimits::default(),
            dirty: true,
            channels: VIRTUAL_CHANNELS.map(ChannelId::new).to_vec(),
            physical: false,
        }
    }

    /// Selects the channels sequences may target and whether they are
    /// physical. Physical authorization is only ever used for sequences that
    /// started while the engine was armed.
    pub fn set_target(&mut self, channels: Vec<ChannelId>, physical: bool) {
        self.channels = channels;
        self.physical = physical;
    }

    /// Whether a sequence is executing.
    #[cfg(test)]
    #[must_use]
    pub fn is_running(&self, id: SeqId) -> bool {
        self.runners.contains_key(&id)
    }

    /// The active run of a generator sequence, whoever started it.
    #[must_use]
    pub fn run_of(&self, number: u32) -> Option<SeqId> {
        let mut runs = self.runners.keys().copied();
        runs.find(|id| sequence_number(*id) == Some(number))
    }

    /// Why the start of a sequence was refused.
    #[must_use]
    pub fn refusal(&self, id: SeqId) -> Option<&str> {
        let status = self.status.get(&id)?;
        let message = status.message.as_deref();
        message.filter(|_| status.state == SeqState::Refused)
    }

    /// When a sequence continues without a frame.
    #[must_use]
    pub fn next_due(&self) -> Option<Duration> {
        self.runners
            .values()
            .filter_map(SequenceRunner::next_due)
            .min()
    }

    /// Whether any sequence waits for a frame (frames are only fed then).
    #[must_use]
    pub fn has_waiting(&self) -> bool {
        self.runners
            .values()
            .any(|runner| matches!(runner.status(), SequenceStatus::Waiting { .. }))
    }

    /// Whether the status changed since the last call.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// Published per-sequence status.
    #[must_use]
    pub fn status(&self) -> BTreeMap<SeqId, SeqStatus> {
        self.status.clone()
    }

    /// Published bounded log, oldest first.
    #[must_use]
    pub fn log(&self) -> Vec<SeqLogEntry> {
        self.log.iter().cloned().collect()
    }

    /// Starts a sequence. `armed` is the engine's authorization state: while
    /// it is false nothing is created and the refusal is visible.
    pub fn start(
        &mut self,
        id: SeqId,
        def: SequenceDefinition,
        armed: bool,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) {
        if !armed {
            self.refuse(id, "Transmission is not armed", now);
            return;
        }
        if self.runners.contains_key(&id) {
            self.note(id, "Already running; stop it first", now);
            return;
        }
        let number = sequence_number(id);
        if number.is_some_and(|number| self.run_of(number).is_some()) {
            self.refuse(id, "It is already running", now);
            return;
        }
        if self.runners.len() >= MAX_RUNNING_SEQUENCES {
            self.refuse(id, "Too many sequences are running", now);
            return;
        }
        let mut runner = match SequenceRunner::new(def, self.limits) {
            Ok(runner) => runner,
            Err(error) => {
                self.refuse(id, &format!("Invalid sequence: {error:?}"), now);
                return;
            }
        };
        self.insert_status(
            id,
            SeqStatus {
                started: now,
                ..SeqStatus::default()
            },
        );
        runner.start(
            now,
            scheduler,
            &authorization(&self.channels, self.physical),
        );
        self.runners.insert(id, runner);
        self.collect(id, now);
    }

    /// Cancels one sequence (no-op when it is not running).
    pub fn stop(&mut self, id: SeqId, now: Duration, scheduler: &mut TxScheduler) {
        if let Some(runner) = self.runners.get_mut(&id) {
            runner.cancel(now, scheduler);
            self.collect(id, now);
        }
    }

    /// Stops the sequences that use a J1939 source address another node has.
    /// Returns whether there was one.
    pub fn stop_conflicts(
        &mut self,
        in_use: impl Fn(ChannelId, u8) -> bool,
        now: Duration,
        scheduler: &mut TxScheduler,
    ) -> bool {
        let conflicts: Vec<_> = self
            .runners
            .iter()
            .filter_map(|(id, runner)| Some((*id, address_conflict(runner.definition(), &in_use)?)))
            .collect();
        for (id, reason) in &conflicts {
            self.stop(*id, now, scheduler);
            if let Some(status) = self.status.get_mut(id) {
                status.state = SeqState::Failed;
                status.failure = Some(format!("stopped: {reason}"));
            }
            self.push_log(now, *id, format!("stopped: {reason}"));
        }
        !conflicts.is_empty()
    }

    /// Cancels every running sequence immediately (Stop all, disarm, dispose).
    pub fn stop_all(&mut self, now: Duration, scheduler: &mut TxScheduler) {
        for id in self.runners.keys().copied().collect::<Vec<_>>() {
            self.stop(id, now, scheduler);
        }
    }

    /// Advances every runner to `now`.
    pub fn on_time(&mut self, now: Duration, scheduler: &mut TxScheduler) {
        if self.runners.is_empty() {
            return;
        }
        let auth = authorization(&self.channels, self.physical);
        for id in self.runners.keys().copied().collect::<Vec<_>>() {
            if let Some(runner) = self.runners.get_mut(&id) {
                runner.on_time(now, scheduler, &auth);
            }
            self.collect(id, now);
        }
    }

    /// Feeds delivered frames to the sequences that wait for a condition.
    pub fn on_frames(
        &mut self,
        frames: &[Observed<CanFrame>],
        now: Duration,
        scheduler: &mut TxScheduler,
    ) {
        if !self.has_waiting() {
            return;
        }
        let auth = authorization(&self.channels, self.physical);
        for frame in frames {
            for id in self.runners.keys().copied().collect::<Vec<_>>() {
                if let Some(runner) = self.runners.get_mut(&id) {
                    runner.on_frame(frame, now, scheduler, &auth);
                }
                self.collect(id, now);
            }
            if self.runners.is_empty() {
                break;
            }
        }
    }

    /// Marks a sequence as refused before it started (for example a step on
    /// a channel that cannot transmit).
    pub fn refuse_start(&mut self, id: SeqId, message: &str, now: Duration) {
        self.refuse(id, message, now);
    }

    fn refuse(&mut self, id: SeqId, message: &str, now: Duration) {
        self.insert_status(
            id,
            SeqStatus {
                state: SeqState::Refused,
                message: Some(message.to_owned()),
                started: now,
                ..SeqStatus::default()
            },
        );
        self.push_log(now, id, format!("start refused: {message}"));
    }

    fn note(&mut self, id: SeqId, message: &str, now: Duration) {
        if let Some(status) = self.status.get_mut(&id) {
            status.message = Some(message.to_owned());
        }
        self.push_log(now, id, message.to_owned());
        self.dirty = true;
    }

    fn insert_status(&mut self, id: SeqId, status: SeqStatus) {
        if !self.status.contains_key(&id) {
            while self.status.len() >= MAX_SEQUENCE_STATUS {
                let stale = self
                    .status
                    .keys()
                    .copied()
                    .find(|key| !self.runners.contains_key(key));
                match stale {
                    Some(key) => {
                        self.status.remove(&key);
                    }
                    None => break,
                }
            }
        }
        self.status.insert(id, status);
        self.dirty = true;
    }

    fn push_log(&mut self, at: Duration, seq: SeqId, text: String) {
        if self.log.len() >= SEQUENCE_LOG_LIMIT {
            self.log.pop_front();
        }
        self.log.push_back(SeqLogEntry { at, seq, text });
        self.dirty = true;
    }

    /// Drains the runner's events into status and log; drops finished runners.
    fn collect(&mut self, id: SeqId, now: Duration) {
        let Some(runner) = self.runners.get_mut(&id) else {
            return;
        };
        let events = runner.drain_events(EVENT_BATCH);
        let (state, step, failure) = match runner.status() {
            SequenceStatus::Idle | SequenceStatus::Running { .. } => {
                (SeqState::Running, None, None)
            }
            SequenceStatus::Waiting { step } => (SeqState::Waiting, Some(*step), None),
            SequenceStatus::Completed => (SeqState::Completed, None, None),
            SequenceStatus::Failed(failure) => (SeqState::Failed, None, Some(failure.clone())),
            SequenceStatus::Cancelled => (SeqState::Cancelled, None, None),
        };
        let running_step = match runner.status() {
            SequenceStatus::Running { step } => Some(*step),
            _ => step,
        };
        let terminal = runner.status().is_terminal();
        let dropped = runner.events_dropped();
        let mut logs = Vec::with_capacity(events.len());
        let status = self.status.entry(id).or_default();
        // A timeout with a Goto reaction is followed by its jump: that jump is
        // a retry, not a loop iteration (the last timeout fails instead).
        let mut retry_jump = false;
        for event in events {
            match &event.kind {
                SequenceEventKind::Sent { .. } => status.sent += 1,
                SequenceEventKind::TimedOut {
                    action: SequenceTimeout::Goto { .. },
                    ..
                } => retry_jump = true,
                SequenceEventKind::Jumped { .. } if retry_jump => {
                    retry_jump = false;
                    status.retries += 1;
                }
                SequenceEventKind::Jumped { .. } => status.iterations += 1,
                _ => retry_jump = false,
            }
            logs.push((event.at, describe(&event.kind)));
        }
        status.state = state;
        status.step = running_step.or(status.step);
        if let Some(failure) = failure {
            status.failure = Some(describe_failure(&failure));
        }
        if dropped > 0 {
            status.message = Some(format!("{dropped} sequence event(s) dropped"));
        }
        if terminal {
            self.runners.remove(&id);
        }
        for (at, text) in logs {
            self.push_log(at.max(now.min(at)), id, text);
        }
        self.dirty = true;
    }
}

/// Why a sequence must not send: another node has one of its J1939 source
/// addresses.
pub fn address_conflict(
    definition: &SequenceDefinition,
    in_use: impl Fn(ChannelId, u8) -> bool,
) -> Option<String> {
    let mut addresses = definition.source_addresses().iter();
    let (_, address) = addresses.find(|(channel, address)| in_use(*channel, *address))?;
    Some(format!(
        "another ECU uses source address 0x{address:02X}; choose a free one"
    ))
}

fn one_based(step: usize) -> usize {
    step.saturating_add(1)
}

fn describe(kind: &SequenceEventKind) -> String {
    match kind {
        SequenceEventKind::Started => "started".to_owned(),
        SequenceEventKind::Sent { step, .. } => format!("step {}: frame sent", one_based(*step)),
        SequenceEventKind::WaitElapsed { step } => {
            format!("step {}: wait elapsed", one_based(*step))
        }
        SequenceEventKind::ConditionMet { step } => {
            format!("step {}: condition met", one_based(*step))
        }
        SequenceEventKind::TimedOut { step, action } => format!(
            "step {}: timed out ({})",
            one_based(*step),
            match action {
                SequenceTimeout::Fail => "fail".to_owned(),
                SequenceTimeout::Continue => "continue".to_owned(),
                SequenceTimeout::Goto { target, .. } =>
                    format!("retry from step {}", one_based(*target)),
            }
        ),
        SequenceEventKind::Jumped { from, to } => {
            format!("step {}: jump to step {}", one_based(*from), one_based(*to))
        }
        SequenceEventKind::Completed => "completed".to_owned(),
        SequenceEventKind::Failed(failure) => format!("failed: {}", describe_failure(failure)),
        SequenceEventKind::Cancelled => "cancelled".to_owned(),
    }
}

pub(crate) fn describe_failure(failure: &SequenceFailure) -> String {
    match failure {
        SequenceFailure::Timeout { step } => {
            format!("step {}: wait timed out", one_based(*step))
        }
        SequenceFailure::Unauthorized { step, denial } => {
            format!(
                "step {}: send not authorized ({denial:?})",
                one_based(*step)
            )
        }
        SequenceFailure::Send { step, error } => {
            format!("step {}: send failed ({error:?})", one_based(*step))
        }
        SequenceFailure::Condition { step } => {
            format!(
                "step {}: condition could not be evaluated",
                one_based(*step)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send_engine::{TxCommand, TxEmission, TxEngine};
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        transmit::sequence::SequenceStep,
        trigger::{Condition, FrameCondition, IdMatch},
        SourceId,
    };

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn frame(id: u16) -> CanFrame {
        CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[1],
        )
        .unwrap()
    }

    fn send(id: u16) -> SequenceStep {
        SequenceStep::Send {
            channel: ChannelId::new(0),
            frame: frame(id),
        }
    }

    fn wait_for(id: u16, timeout_ms: u64, on_timeout: SequenceTimeout) -> SequenceStep {
        let condition = FrameCondition::any().with_id(IdMatch::exact(CanId::standard(id).unwrap()));
        SequenceStep::WaitFor {
            condition: Condition::frame(condition),
            timeout: at(timeout_ms),
            on_timeout,
        }
    }

    fn definition(steps: Vec<SequenceStep>) -> Box<SequenceDefinition> {
        Box::new(SequenceDefinition::new(steps, &SequenceLimits::default()).unwrap())
    }

    fn response(id: u16, ms: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence: ms,
            },
            channel: ChannelId::new(0),
            direction: EventDirection::Rx,
            timestamp: EventTimestamp::new(
                ms,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            value: frame(id),
        }
    }

    fn start(engine: &mut TxEngine, steps: Vec<SequenceStep>, ms: u64) {
        engine.apply(
            TxCommand::SeqStart {
                id: 1,
                def: definition(steps),
            },
            at(ms),
        );
    }

    /// Steps in 1 ms increments, looping every frame back; returns emitted IDs.
    fn run(engine: &mut TxEngine, from: u64, to: u64) -> Vec<u32> {
        let mut ids = Vec::new();
        for ms in from..=to {
            for TxEmission { request, frame, .. } in engine.step(at(ms), 16) {
                engine.confirm(request, at(ms));
                ids.push(frame.id().raw());
            }
        }
        ids
    }

    fn state(engine: &TxEngine) -> SeqState {
        engine.snapshot().sequences[&1].state
    }

    #[test]
    fn a_disarmed_start_is_refused_visibly_and_sends_nothing() {
        let mut engine = TxEngine::new();
        start(&mut engine, vec![send(0x100), SequenceStep::Stop], 0);
        let snapshot = engine.snapshot();
        let status = &snapshot.sequences[&1];
        assert_eq!(status.state, SeqState::Refused);
        assert_eq!(status.message.as_deref(), Some("Transmission is not armed"));
        assert!(run(&mut engine, 0, 50).is_empty());
        assert!(!engine.is_sequence_running(1));
        assert!(snapshot.sequence_log[0].text.contains("not armed"));
    }

    #[test]
    fn steps_run_in_order_with_virtual_time_and_complete() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        start(
            &mut engine,
            vec![
                send(0x100),
                SequenceStep::Wait(at(20)),
                send(0x101),
                SequenceStep::Stop,
            ],
            0,
        );
        assert_eq!(state(&engine), SeqState::Waiting);
        let sent = run(&mut engine, 0, 10);
        assert_eq!(
            sent,
            vec![0x100],
            "the second frame waits for the Wait step"
        );
        let sent = run(&mut engine, 11, 40);
        assert_eq!(sent, vec![0x101]);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.sequences[&1].state, SeqState::Completed);
        assert_eq!(snapshot.sequences[&1].sent, 2);
        assert!(!engine.is_sequence_running(1));
    }

    #[test]
    fn request_response_continues_on_the_reply_and_fails_without_one() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        let steps = vec![
            send(0x100),
            wait_for(0x200, 100, SequenceTimeout::Fail),
            send(0x300),
        ];
        start(&mut engine, steps.clone(), 0);
        assert_eq!(run(&mut engine, 0, 20), vec![0x100]);
        // An unrelated frame does not satisfy the wait.
        engine.feed_frames(&[response(0x201, 25)], at(25));
        assert_eq!(state(&engine), SeqState::Waiting);
        engine.feed_frames(&[response(0x200, 30)], at(30));
        assert_eq!(run(&mut engine, 30, 60), vec![0x300]);
        assert_eq!(state(&engine), SeqState::Completed);

        // No reply: the wait times out and fails, and the last step never sends.
        start(&mut engine, steps, 100);
        assert_eq!(run(&mut engine, 100, 400), vec![0x100]);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.sequences[&1].state, SeqState::Failed);
        assert!(snapshot.sequences[&1]
            .failure
            .as_deref()
            .unwrap()
            .contains("timed out"));
    }

    #[test]
    fn timeout_retries_resend_and_are_counted() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        start(
            &mut engine,
            vec![
                send(0x100),
                wait_for(
                    0x200,
                    20,
                    SequenceTimeout::Goto {
                        target: 0,
                        max_retries: 2,
                    },
                ),
            ],
            0,
        );
        let sent = run(&mut engine, 0, 200);
        assert_eq!(sent, vec![0x100, 0x100, 0x100]);
        let snapshot = engine.snapshot();
        let status = &snapshot.sequences[&1];
        assert_eq!(status.state, SeqState::Failed);
        assert_eq!(status.retries, 2);
        assert_eq!(status.sent, 3);
    }

    #[test]
    fn disarm_and_stop_all_cancel_running_sequences_at_once() {
        for stop in [
            TxCommand::Arm(false),
            TxCommand::StopAll,
            TxCommand::SeqStop(1),
        ] {
            let mut engine = TxEngine::new();
            engine.apply(TxCommand::Arm(true), at(0));
            start(
                &mut engine,
                vec![
                    send(0x100),
                    SequenceStep::Wait(at(50)),
                    send(0x101),
                    SequenceStep::Goto {
                        target: 0,
                        max_iterations: 100,
                    },
                ],
                0,
            );
            assert_eq!(run(&mut engine, 0, 10), vec![0x100]);
            engine.apply(stop, at(11));
            assert_eq!(state(&engine), SeqState::Cancelled);
            assert!(!engine.is_sequence_running(1));
            assert!(
                run(&mut engine, 11, 500).is_empty(),
                "nothing is sent after the cancel"
            );
        }
    }

    #[test]
    fn a_pure_wait_wakes_the_worker_without_bus_traffic() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        assert_eq!(engine.next_wake(), None);
        start(
            &mut engine,
            vec![SequenceStep::Wait(at(35)), send(0x100)],
            0,
        );
        assert_eq!(engine.next_wake(), Some(at(35)), "the end of the wait");
        // Follow the advertised wake times only, never feeding a frame.
        let mut sent = Vec::new();
        let mut now = at(0);
        for _ in 0..20 {
            now = engine.next_wake().map_or(now, |due| due.max(now));
            for e in engine.step(now, 16) {
                engine.confirm(e.request, now);
                sent.push(e.frame.id().raw());
            }
            if !sent.is_empty() {
                break;
            }
        }
        assert_eq!(sent, vec![0x100]);
        assert!(now >= at(35));
    }

    #[test]
    fn a_sequence_never_matches_its_own_looped_back_request() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        let rx_only = |id| {
            let condition = FrameCondition::any()
                .with_id(IdMatch::exact(CanId::standard(id).unwrap()))
                .with_direction(EventDirection::Rx);
            SequenceStep::WaitFor {
                condition: Condition::frame(condition),
                timeout: at(100),
                on_timeout: SequenceTimeout::Fail,
            }
        };
        start(&mut engine, vec![send(0x7e0), rx_only(0x7e0)], 0);
        assert_eq!(run(&mut engine, 0, 10), vec![0x7e0]);
        let mut looped = response(0x7e0, 5);
        looped.direction = EventDirection::Tx;
        engine.feed_frames(&[looped], at(6));
        assert_eq!(state(&engine), SeqState::Waiting);
        engine.feed_frames(&[response(0x7e0, 20)], at(20));
        assert_eq!(state(&engine), SeqState::Completed);
    }

    #[test]
    fn a_request_already_queued_is_withdrawn_by_the_cancel() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        start(&mut engine, vec![send(0x100), SequenceStep::Stop], 0);
        // The frame is requested by the scheduler but not emitted yet.
        engine.apply(TxCommand::Arm(false), at(0));
        assert!(run(&mut engine, 0, 50).is_empty());
    }

    #[test]
    fn sequence_stop_withdraws_polled_one_shots_without_stopping_other_rows() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        start(
            &mut engine,
            vec![send(0x100), SequenceStep::Wait(at(500)), send(0x101)],
            0,
        );
        engine.apply(
            TxCommand::Start {
                row: 1,
                job: crate::send_engine::RowJob::Frame {
                    channel: ChannelId::new(0),
                    frame: frame(0x200),
                    schedule: crate::send_engine::Schedule::OneShot,
                },
            },
            at(0),
        );
        let emissions = engine.step(at(0), 8);
        assert_eq!(emissions.len(), 2);
        let pending = emissions
            .iter()
            .find(|e| e.frame.id().raw() == 0x100)
            .unwrap()
            .request;
        let other = emissions
            .iter()
            .find(|e| e.frame.id().raw() == 0x200)
            .unwrap()
            .request;
        assert!(engine.may_dispatch(pending));
        engine.apply(TxCommand::SeqStop(1), at(1));
        assert_eq!(state(&engine), SeqState::Cancelled);
        assert!(!engine.may_dispatch(pending));
        assert!(engine.is_armed());
        assert!(engine.may_dispatch(other));
        assert_eq!(engine.snapshot().totals.pending, 1);
        engine.confirm(other, at(1));
        assert_eq!(engine.snapshot().totals.pending, 0);
        assert!(run(&mut engine, 1, 600).is_empty());
    }

    #[test]
    fn dispose_cancels_sequences_and_further_starts_are_refused() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        start(
            &mut engine,
            vec![SequenceStep::Wait(at(500)), send(0x100)],
            0,
        );
        engine.dispose(canexus_core::transmit::DisposeReason::AdapterDisconnected);
        assert_eq!(state(&engine), SeqState::Cancelled);
        start(&mut engine, vec![send(0x100), SequenceStep::Stop], 1);
        assert_eq!(state(&engine), SeqState::Refused);
    }

    #[test]
    fn a_second_start_while_running_is_noted_not_duplicated() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        start(
            &mut engine,
            vec![SequenceStep::Wait(at(500)), send(0x100)],
            0,
        );
        start(&mut engine, vec![send(0x101), SequenceStep::Stop], 1);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.sequences[&1].state, SeqState::Waiting);
        assert!(snapshot.sequences[&1]
            .message
            .as_deref()
            .unwrap()
            .contains("Already running"));
        assert!(run(&mut engine, 1, 100).is_empty());
    }

    #[test]
    fn loops_count_iterations_and_the_log_stays_bounded() {
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), at(0));
        start(
            &mut engine,
            vec![
                send(0x100),
                SequenceStep::Wait(at(1)),
                SequenceStep::Goto {
                    target: 0,
                    max_iterations: 100,
                },
            ],
            0,
        );
        let sent = run(&mut engine, 0, 1_000);
        assert_eq!(sent.len(), 101);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.sequences[&1].iterations, 100);
        assert_eq!(snapshot.sequences[&1].state, SeqState::Completed);
        assert!(snapshot.sequence_log.len() <= SEQUENCE_LOG_LIMIT);
        assert_eq!(snapshot.sequence_log.len(), SEQUENCE_LOG_LIMIT);
        assert!(snapshot
            .sequence_log
            .last()
            .unwrap()
            .text
            .contains("completed"));
    }
}
