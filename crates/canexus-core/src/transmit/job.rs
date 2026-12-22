//! Job specifications and their sans-IO runtime state machines.

use super::{
    generator::{Playback, SignalAction, SignalStatus},
    JobId,
};
use std::time::Duration;

use super::{ns, InvalidJob, TxConfig, TxError};
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::import::DbcMessage,
    event::ChannelId,
};

/// Masked payload comparison for `WaitForRx`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataMatch {
    /// Expected bytes (compared from payload offset 0).
    pub value: Vec<u8>,
    /// Bit mask of the same length; 1-bits must match.
    pub mask: Vec<u8>,
}

/// Matcher for an observed frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RxMatch {
    /// Channel the frame must arrive on.
    pub channel: ChannelId,
    /// Expected identifier (format must be equal).
    pub id: CanId,
    /// Mask applied to raw identifiers before comparison.
    pub id_mask: u32,
    /// Optional payload match.
    pub data: Option<DataMatch>,
}

impl RxMatch {
    pub(crate) fn matches(&self, channel: ChannelId, frame: &CanFrame) -> bool {
        if channel != self.channel || frame.id().is_extended() != self.id.is_extended() {
            return false;
        }
        if frame.id().raw() & self.id_mask != self.id.raw() & self.id_mask {
            return false;
        }
        match &self.data {
            None => true,
            Some(data) => {
                let payload = frame.data();
                payload.len() >= data.value.len()
                    && data
                        .value
                        .iter()
                        .zip(&data.mask)
                        .zip(payload)
                        .all(|((v, m), d)| d & m == v & m)
            }
        }
    }
}

/// Reaction to a `WaitForRx` timeout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeoutAction {
    /// End the job as stopped with a timeout.
    Fail,
    /// Continue with the next step.
    Continue,
}

/// One sequence step.
#[derive(Clone, Debug, PartialEq)]
pub enum TxStep {
    /// Transmit a frame.
    SendFrame {
        /// Target channel.
        channel: ChannelId,
        /// Frame.
        frame: CanFrame,
    },
    /// Pause for a fixed duration.
    Wait(Duration),
    /// Wait for a matching observed frame.
    WaitForRx {
        /// Frame matcher.
        rx: RxMatch,
        /// Maximum wait.
        timeout: Duration,
        /// Reaction to timeout.
        on_timeout: TimeoutAction,
    },
}

/// A transmission job specification (REQ-TX-001).
#[derive(Clone, Debug, PartialEq)]
pub enum TxJobSpec {
    /// Send one frame immediately.
    OneShot {
        /// Target channel.
        channel: ChannelId,
        /// Frame.
        frame: CanFrame,
    },
    /// Send a frame periodically.
    Cyclic {
        /// Target channel.
        channel: ChannelId,
        /// Frame.
        frame: CanFrame,
        /// Delay before the first frame.
        initial_delay: Duration,
        /// Period between slots; must be non-zero.
        period: Duration,
        /// Number of slots, or unbounded.
        repetitions: Option<u32>,
    },
    /// Execute steps in order.
    Sequence {
        /// Steps; bounded by `TxConfig::max_sequence_steps`.
        steps: Vec<TxStep>,
    },
    /// Cyclic frame encoded from DBC physical values, re-encoded on update.
    SignalDriven {
        /// Target channel.
        channel: ChannelId,
        /// Frame identifier.
        id: CanId,
        /// Frame flags (format determines DLC mapping).
        flags: CanFrameFlags,
        /// DBC message definition.
        message: DbcMessage,
        /// Initial physical values by signal name.
        values: Vec<(String, f64)>,
        /// Delay before the first frame.
        initial_delay: Duration,
        /// Period between slots; must be non-zero.
        period: Duration,
        /// Number of slots, or unbounded.
        repetitions: Option<u32>,
    },
}

/// Coarse job category for listings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxJobKind {
    /// One-shot.
    OneShot,
    /// Cyclic.
    Cyclic,
    /// Sequence.
    Sequence,
    /// Signal-driven.
    SignalDriven,
}

impl TxJobSpec {
    /// Channels this job may transmit on (RX-only waits excluded).
    pub(crate) fn tx_channels(&self) -> Vec<ChannelId> {
        let mut out: Vec<ChannelId> = Vec::new();
        let mut add = |c: ChannelId| {
            if !out.contains(&c) {
                out.push(c);
            }
        };
        match self {
            Self::OneShot { channel, .. }
            | Self::Cyclic { channel, .. }
            | Self::SignalDriven { channel, .. } => add(*channel),
            Self::Sequence { steps } => {
                for step in steps {
                    if let TxStep::SendFrame { channel, .. } = step {
                        add(*channel);
                    }
                }
            }
        }
        out
    }

    pub(crate) fn validate(&self, config: &TxConfig) -> Result<(), InvalidJob> {
        match self {
            Self::OneShot { .. } => Ok(()),
            Self::Cyclic {
                period,
                repetitions,
                ..
            }
            | Self::SignalDriven {
                period,
                repetitions,
                ..
            } => {
                if period.is_zero() {
                    Err(InvalidJob::ZeroPeriod)
                } else if *repetitions == Some(0) {
                    Err(InvalidJob::ZeroRepetitions)
                } else {
                    Ok(())
                }
            }
            Self::Sequence { steps } => {
                if steps.is_empty() {
                    return Err(InvalidJob::EmptySequence);
                }
                if steps.len() > config.max_sequence_steps {
                    return Err(InvalidJob::SequenceTooLong {
                        len: steps.len(),
                        max: config.max_sequence_steps,
                    });
                }
                for step in steps {
                    if let TxStep::WaitForRx {
                        rx:
                            RxMatch {
                                data: Some(data), ..
                            },
                        ..
                    } = step
                    {
                        if data.value.len() != data.mask.len() || data.value.len() > 64 {
                            return Err(InvalidJob::BadDataMatch);
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

/// Result of advancing a job by one action.
#[derive(Debug, Default)]
pub(crate) struct StepOutcome {
    /// Absolute waveform slot, including skipped slots and previous cycles.
    pub generator_slot: Option<u64>,
    /// Frame to request: channel, frame, scheduled time (ns).
    pub frame: Option<(ChannelId, CanFrame, u64)>,
    /// Cyclic slots skipped before this action.
    pub skipped: u64,
    /// A wait timed out: step index and action.
    pub timeout: Option<(usize, TimeoutAction)>,
    /// Job finished normally.
    pub completed: bool,
    /// Job ended because of a failing timeout.
    pub failed: bool,
    /// A sequence was re-anchored; the lag in ns.
    pub resync_lag: Option<u64>,
}

pub(crate) struct SignalState {
    id: CanId,
    flags: CanFrameFlags,
    message: DbcMessage,
    values: Vec<(String, f64)>,
}

impl SignalState {
    fn encode(&self) -> Result<CanFrame, TxError> {
        let refs: Vec<(&str, f64)> = self.values.iter().map(|(n, v)| (n.as_str(), *v)).collect();
        self.message
            .encode_frame(self.id, self.flags, &refs)
            .map_err(TxError::Encode)
    }
}

pub(crate) struct Periodic {
    channel: ChannelId,
    frame: CanFrame,
    next_due: u64,
    period: u64,
    slot: u64,
    slots: Option<u64>,
    signal: Option<SignalState>,
    pattern: Option<Box<Playback>>,
    // None for periodic jobs; Some(true) for a pending change notification.
    change_pending: Option<bool>,
}

pub(crate) struct Sequence {
    steps: Vec<TxStep>,
    pos: usize,
    cursor: u64,
    /// Deadline while waiting for an RX match.
    deadline: Option<u64>,
}

pub(crate) enum Runtime {
    Periodic(Periodic),
    Sequence(Sequence),
}

impl Runtime {
    /// Builds runtime state; `now` is the start time in ns.
    pub(crate) fn new(spec: TxJobSpec, now: u64) -> Result<(Self, TxJobKind), TxError> {
        Ok(match spec {
            TxJobSpec::OneShot { channel, frame } => (
                Self::Periodic(Periodic {
                    channel,
                    frame,
                    next_due: now,
                    period: 0,
                    slot: 0,
                    slots: Some(1),
                    signal: None,
                    pattern: None,
                    change_pending: None,
                }),
                TxJobKind::OneShot,
            ),
            TxJobSpec::Cyclic {
                channel,
                frame,
                initial_delay,
                period,
                repetitions,
            } => (
                Self::Periodic(Periodic {
                    channel,
                    frame,
                    next_due: now.saturating_add(ns(initial_delay)),
                    period: ns(period),
                    slot: 0,
                    slots: repetitions.map(u64::from),
                    signal: None,
                    pattern: None,
                    change_pending: None,
                }),
                TxJobKind::Cyclic,
            ),
            TxJobSpec::SignalDriven {
                channel,
                id,
                flags,
                message,
                values,
                initial_delay,
                period,
                repetitions,
            } => {
                let signal = SignalState {
                    id,
                    flags,
                    message,
                    values,
                };
                let frame = signal.encode()?;
                (
                    Self::Periodic(Periodic {
                        channel,
                        frame,
                        next_due: now.saturating_add(ns(initial_delay)),
                        period: ns(period),
                        slot: 0,
                        slots: repetitions.map(u64::from),
                        signal: Some(signal),
                        pattern: None,
                        change_pending: None,
                    }),
                    TxJobKind::SignalDriven,
                )
            }
            TxJobSpec::Sequence { steps } => (
                Self::Sequence(Sequence {
                    steps,
                    pos: 0,
                    cursor: now,
                    deadline: None,
                }),
                TxJobKind::Sequence,
            ),
        })
    }

    /// Installs the prevalidated, nonempty pattern of a cyclic job.
    pub(super) fn set_pattern(&mut self, pattern: Playback) {
        if let Self::Periodic(p) = self {
            p.pattern = Some(Box::new(pattern));
        }
    }

    fn playback(&self) -> Option<&Playback> {
        match self {
            Self::Periodic(p) => p.pattern.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn generator_signals(&self) -> Vec<SignalStatus> {
        self.playback().map_or_else(Vec::new, Playback::status)
    }

    pub(crate) fn signals_idle(&self) -> bool {
        self.playback().is_some_and(Playback::idle)
    }

    pub(crate) fn control_signal(
        &mut self,
        job: JobId,
        index: usize,
        action: SignalAction,
        shift: u64,
    ) -> Result<bool, TxError> {
        let Self::Periodic(p) = self else {
            return Err(TxError::NotGenerator(job));
        };
        let pattern = p.pattern.as_mut().ok_or(TxError::NotGenerator(job))?;
        let due = p
            .next_due
            .checked_add(shift)
            .ok_or(TxError::GeneratorTimeOverflow(job))?;
        let remaining = pattern.control(job, index, action, due)?;
        p.slots = remaining
            .filter(|n| *n > 0)
            .map(|n| p.slot.saturating_add(n));
        p.next_due = due;
        Ok(pattern.finished())
    }

    pub(crate) fn is_generator(&self) -> bool {
        matches!(self, Self::Periodic(p) if p.pattern.is_some())
    }

    /// Freeze the generator's timeline across a pause, preserving any
    /// pre-existing lateness for the normal catch-up policy.
    pub(crate) fn shift_generator(&mut self, elapsed: u64) -> Option<()> {
        let Self::Periodic(p) = self else { return None };
        debug_assert!(p.pattern.is_some());
        let next_due = p.next_due.checked_add(elapsed)?;
        let remaining = p.slots.map_or(1, |total| total - p.slot);
        next_due.checked_add(remaining.checked_mul(p.period)?)?;
        p.next_due = next_due;
        Some(())
    }

    /// Converts a newly admitted literal cyclic job into an idle change job.
    pub(crate) fn set_on_change(&mut self) {
        if let Self::Periodic(p) = self {
            p.change_pending = Some(false);
            p.next_due = u64::MAX;
        }
    }

    pub(crate) fn is_on_change(&self) -> bool {
        matches!(self, Self::Periodic(p) if p.change_pending.is_some())
    }

    pub(crate) fn is_waiting_for_change(&self) -> bool {
        matches!(self, Self::Periodic(p) if p.change_pending == Some(false))
    }

    /// Next time this job needs attention, in ns.
    pub(crate) fn next_due(&self) -> u64 {
        match self {
            Self::Periodic(p) => p.next_due,
            Self::Sequence(s) => s.deadline.unwrap_or(s.cursor),
        }
    }

    /// Whether the next action requests a frame.
    pub(crate) fn emits(&self) -> bool {
        match self {
            Self::Periodic(_) => true,
            Self::Sequence(s) => {
                s.deadline.is_none() && matches!(s.steps.get(s.pos), Some(TxStep::SendFrame { .. }))
            }
        }
    }

    /// Advances by one action; requires `next_due() <= now`.
    pub(crate) fn step(&mut self, now: u64, max_catch_up: u64, max_lag: u64) -> StepOutcome {
        match self {
            Self::Periodic(p) => p.step(now, max_catch_up),
            Self::Sequence(s) => s.step(now, max_lag),
        }
    }

    /// Settles silent steps and applies an observed frame (sequences only).
    pub(crate) fn on_rx(&mut self, now: u64, channel: ChannelId, frame: &CanFrame) {
        if let Self::Sequence(s) = self {
            s.settle(now);
            if let (Some(deadline), Some(TxStep::WaitForRx { rx, .. })) =
                (s.deadline, s.steps.get(s.pos))
            {
                if now <= deadline && rx.matches(channel, frame) {
                    s.cursor = now;
                    s.deadline = None;
                    s.pos += 1;
                }
            }
        }
    }

    /// Updates one signal value and re-encodes the frame for the next slot.
    pub(crate) fn update_signal(&mut self, name: &str, value: f64) -> Option<Result<(), TxError>> {
        let Self::Periodic(p) = self else { return None };
        let signal = p.signal.as_mut()?;
        let previous = if let Some(entry) = signal.values.iter_mut().find(|(n, _)| n == name) {
            Some(std::mem::replace(&mut entry.1, value))
        } else {
            signal.values.push((name.to_owned(), value));
            None
        };
        Some(match signal.encode() {
            Ok(frame) => {
                p.frame = frame;
                Ok(())
            }
            Err(error) => {
                if let Some(previous) = previous {
                    if let Some(entry) = signal.values.iter_mut().find(|(n, _)| n == name) {
                        entry.1 = previous;
                    }
                } else {
                    signal.values.pop();
                }
                Err(error)
            }
        })
    }

    /// Atomically changes the active signal set, including multiplexor changes.
    pub(crate) fn replace_signals(
        &mut self,
        values: Vec<(String, f64)>,
    ) -> Option<Result<(), TxError>> {
        let Self::Periodic(p) = self else { return None };
        let signal = p.signal.as_mut()?;
        let previous = std::mem::replace(&mut signal.values, values);
        Some(match signal.encode() {
            Ok(frame) => {
                p.frame = frame;
                Ok(())
            }
            Err(error) => {
                signal.values = previous;
                Err(error)
            }
        })
    }

    /// Changes a literal periodic or event-driven payload without changing routing.
    pub(crate) fn update_frame(
        &mut self,
        frame: CanFrame,
        now: u64,
    ) -> Result<bool, super::scheduler::FrameUpdateError> {
        use super::scheduler::FrameUpdateError;

        let Self::Periodic(p) = self else {
            return Err(FrameUpdateError::NotEditable);
        };
        if p.period == 0 || p.signal.is_some() || p.pattern.is_some() {
            return Err(FrameUpdateError::NotEditable);
        }
        if p.frame.id() != frame.id()
            || p.frame.flags() != frame.flags()
            || p.frame.dlc() != frame.dlc()
        {
            return Err(FrameUpdateError::IncompatibleFrame);
        }
        if p.frame == frame {
            return Ok(false);
        }
        p.frame = frame;
        if p.change_pending == Some(false) {
            p.change_pending = Some(true);
            p.next_due = now;
        }
        Ok(true)
    }

    pub(crate) fn channels(&self) -> Vec<ChannelId> {
        match self {
            Self::Periodic(p) => vec![p.channel],
            Self::Sequence(s) => {
                let mut out: Vec<ChannelId> = Vec::new();
                for step in &s.steps {
                    if let TxStep::SendFrame { channel, .. } = step {
                        if !out.contains(channel) {
                            out.push(*channel);
                        }
                    }
                }
                out
            }
        }
    }

    pub(crate) fn is_signal_driven(&self) -> bool {
        matches!(self, Self::Periodic(p) if p.signal.is_some())
    }
}

impl Periodic {
    fn step(&mut self, now: u64, max_catch_up: u64) -> StepOutcome {
        let mut out = StepOutcome::default();
        if self.change_pending == Some(true) {
            out.frame = Some((self.channel, self.frame, self.next_due));
            self.change_pending = Some(false);
            self.next_due = u64::MAX;
            return out;
        }
        if let Some(behind) = (now - self.next_due).checked_div(self.period) {
            if behind > max_catch_up {
                let mut skip = behind - max_catch_up;
                if let Some(slots) = self.slots {
                    // Always keep the final slot so the job still completes.
                    skip = skip.min(slots - self.slot - 1);
                }
                self.next_due = self
                    .next_due
                    .saturating_add(skip.saturating_mul(self.period));
                self.slot += skip;
                out.skipped = skip;
            }
        }
        out.generator_slot = self.pattern.as_ref().map(|_| self.slot);
        let frame = match &mut self.pattern {
            Some(pattern) => pattern.frame(self.slot, out.skipped),
            None => self.frame,
        };
        out.frame = Some((self.channel, frame, self.next_due));
        self.slot += 1;
        self.next_due = self.next_due.saturating_add(self.period);
        out.completed = self.slots.is_some_and(|slots| self.slot >= slots);
        if let Some(pattern) = &self.pattern {
            if pattern.idle() {
                out.completed = pattern.finished();
                self.slots = None;
            }
        }
        out
    }
}

impl Sequence {
    /// Processes zero-cost steps (waits, entering an RX wait) due by `now`.
    fn settle(&mut self, now: u64) {
        while self.deadline.is_none() && self.cursor <= now {
            match self.steps.get(self.pos) {
                Some(TxStep::Wait(d)) => {
                    self.cursor = self.cursor.saturating_add(ns(*d));
                    self.pos += 1;
                }
                Some(TxStep::WaitForRx { timeout, .. }) => {
                    self.deadline = Some(self.cursor.saturating_add(ns(*timeout)));
                }
                _ => break,
            }
        }
    }

    fn step(&mut self, now: u64, max_lag: u64) -> StepOutcome {
        let mut out = StepOutcome::default();
        if self.deadline.is_none() && now - self.cursor > max_lag {
            out.resync_lag = Some(now - self.cursor);
            self.cursor = now;
        }
        if let Some(deadline) = self.deadline {
            // Only reached when `deadline <= now`.
            let index = self.pos;
            if let Some(TxStep::WaitForRx { on_timeout, .. }) = self.steps.get(index) {
                out.timeout = Some((index, *on_timeout));
                match on_timeout {
                    TimeoutAction::Fail => out.failed = true,
                    TimeoutAction::Continue => {
                        self.cursor = deadline;
                        self.deadline = None;
                        self.pos += 1;
                    }
                }
            }
            return out;
        }
        match self.steps.get(self.pos) {
            None => out.completed = true,
            Some(TxStep::SendFrame { channel, frame }) => {
                out.frame = Some((*channel, *frame, self.cursor));
                self.pos += 1;
            }
            Some(TxStep::Wait(_) | TxStep::WaitForRx { .. }) => self.settle(now),
        }
        out
    }
}
