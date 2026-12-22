//! Independently clocked signal columns sharing one cyclic CAN job.
use super::{
    CompiledGenerator, GeneratorError, GeneratorTarget, SignalWaveform, MAX_GENERATOR_SIGNALS,
};
use std::{num::NonZeroU32, time::Duration};

/// Signal period and lifetime in units of the parent CAN message interval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalTiming {
    /// Samples per waveform cycle.
    pub slots: u32,
    /// Number of cycles, or continuous if absent.
    pub cycles: Option<NonZeroU32>,
}

/// Control for one column of the admitted program.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalAction {
    /// Restart at the first sample.
    Start,
    /// Hold the last requested sample.
    Pause,
    /// Continue with the next sample.
    Resume,
    /// Return to the first sample.
    Stop,
}

/// Independent signal state within a generator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalState {
    /// Advancing on the shared message clock.
    Running,
    /// Holding the last sample until resumed.
    Paused,
    /// Holding the initial sample until started.
    Stopped,
    /// Holding the last sample of a finite run.
    Completed,
}

/// Status in original compilation order, even while the draft changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignalStatus {
    /// DBC signal name.
    pub name: String,
    /// Individual state, separate from a whole-job pause.
    pub state: SignalState,
    /// Last requested cycle slot, zero before the first frame.
    pub slot: u32,
}

impl CompiledGenerator {
    /// Compile one independent timeline per signal. The preview covers the
    /// longest cycle, without expanding to a least common multiple.
    pub fn compile_tracks(
        target: GeneratorTarget<'_>,
        period: Duration,
        waveforms: &[SignalWaveform],
        timings: &[SignalTiming],
    ) -> Result<Self, GeneratorError> {
        if timings.is_empty()
            || timings.len() > MAX_GENERATOR_SIGNALS
            || timings.len() != waveforms.len()
        {
            return Err(GeneratorError::InvalidSignalCount);
        }
        let slots = timings.iter().map(|t| t.slots).max().unwrap_or(0);
        Self::compile_inner(target, period, slots, waveforms, Some(timings))
    }

    /// Initially run only this column. The remaining fields contribute their
    /// first programmed value and may be started later on the same job.
    pub fn only_signal(mut self, index: usize) -> Result<Self, GeneratorError> {
        if self.tracks.is_none() || index >= self.signals.len() {
            return Err(GeneratorError::InvalidSignalCount);
        }
        self.only = Some(index);
        Ok(self)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Track {
    timing: SignalTiming,
    limit: Option<u32>,
    // Byte offsets and masks are derived from DBC wire positions, including
    // Motorola fields and non-byte-aligned neighbours sharing a byte.
    bits: Vec<(usize, u8)>,
}

impl Track {
    pub(super) fn slots(&self) -> u32 {
        self.timing.slots
    }
    pub(super) fn new(
        timing: SignalTiming,
        mask: [u64; 8],
        occupied: &mut [u64; 8],
        name: &str,
    ) -> Result<Self, GeneratorError> {
        let limit = match timing.cycles {
            None => None,
            Some(n) => Some(
                n.get()
                    .checked_mul(timing.slots)
                    .ok_or(GeneratorError::InvalidTiming)?,
            ),
        };
        let mut bits = Vec::new();
        for (word, field) in mask.into_iter().enumerate() {
            if occupied[word] & field != 0 {
                return Err(GeneratorError::OverlappingSignal(name.to_owned()));
            }
            occupied[word] |= field;
            for (byte, value) in field.to_le_bytes().into_iter().enumerate() {
                if value != 0 {
                    bits.push((word * 8 + byte, value));
                }
            }
        }
        Ok(Self {
            timing,
            limit,
            bits,
        })
    }

    pub(super) fn preview_slot(&self, slot: u32) -> u32 {
        self.limit.map_or(slot, |limit| slot.min(limit - 1)) % self.timing.slots
    }
}

impl CompiledGenerator {
    pub(super) fn track_repetitions(
        &self,
        now: Duration,
        run: super::GeneratorRun,
    ) -> Result<Option<u32>, GeneratorError> {
        if run.cycles.is_some() {
            return Err(GeneratorError::InvalidTiming);
        }
        let mut longest = Some(0u32);
        for (i, t) in self
            .tracks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let end = now.as_nanos()
                + run.initial_delay.as_nanos()
                + self.period.as_nanos() * u128::from(t.limit.unwrap_or(1));
            if end > u128::from(u64::MAX) {
                return Err(GeneratorError::InvalidTiming);
            }
            if self.only.is_none_or(|selected| selected == i) {
                longest = longest.zip(t.limit).map(|(a, b)| a.max(b));
            }
        }
        Ok(longest)
    }
}

use super::super::{JobId, TxError};
use crate::can::CanFrame;

#[derive(Clone, Copy)]
struct Cursor {
    state: SignalState,
    next: u64,
    last: u32,
}

impl Cursor {
    fn new(enabled: bool) -> Self {
        Self {
            state: if enabled {
                SignalState::Running
            } else {
                SignalState::Stopped
            },
            next: 0,
            last: 0,
        }
    }

    fn advance(&mut self, track: &Track, skipped: u64) {
        if self.state != SignalState::Running {
            return;
        }
        let mut sample = self.next.saturating_add(skipped);
        if let Some(limit) = track.limit {
            if sample >= u64::from(limit - 1) {
                sample = u64::from(limit - 1);
                self.state = SignalState::Completed;
            }
        }
        self.last = (sample % u64::from(track.slots())) as u32;
        self.next = sample.saturating_add(1);
    }
}

/// Only cursors change during a run. Every combination uses disjoint bit
/// fields from frames validated during compilation. No per-poll allocations.
pub(in crate::transmit) struct Playback {
    program: CompiledGenerator,
    cursors: Vec<Cursor>,
}

impl Playback {
    pub(in crate::transmit) fn new(program: CompiledGenerator) -> Self {
        let cursors = (0..program.tracks.as_deref().map_or(0, |t| t.len()))
            .map(|i| Cursor::new(program.only.is_none_or(|selected| selected == i)))
            .collect();
        Self { program, cursors }
    }

    pub(in crate::transmit) fn status(&self) -> Vec<SignalStatus> {
        self.cursors
            .iter()
            .zip(self.program.signals.iter())
            .map(|(cursor, signal)| SignalStatus {
                name: signal.name.clone(),
                state: cursor.state,
                slot: cursor.last,
            })
            .collect()
    }

    pub(in crate::transmit) fn idle(&self) -> bool {
        !self.cursors.is_empty() && !self.cursors.iter().any(|c| c.state == SignalState::Running)
    }

    pub(in crate::transmit) fn finished(&self) -> bool {
        self.idle() && !self.cursors.iter().any(|c| c.state == SignalState::Paused)
    }

    /// Maximum remaining active run, ignoring dormant columns. A paused
    /// column can outlive every finite run and keep the job resumable.
    fn remaining(&self) -> Option<u64> {
        let mut longest = 0;
        for (c, t) in self.cursors.iter().zip(self.program.tracks.as_deref()?) {
            if c.state == SignalState::Running {
                longest = longest.max(u64::from(t.limit?) - c.next);
            }
        }
        Some(longest)
    }

    pub(in crate::transmit) fn control(
        &mut self,
        job: JobId,
        index: usize,
        action: SignalAction,
        due: u64,
    ) -> Result<Option<u64>, TxError> {
        let invalid = TxError::InvalidGeneratorSignal(job, index);
        let cursor = self.cursors.get_mut(index).ok_or_else(|| invalid.clone())?;
        let old = *cursor;
        match (action, cursor.state) {
            (SignalAction::Start, SignalState::Stopped | SignalState::Completed) => {
                *cursor = Cursor::new(true)
            }
            (SignalAction::Pause, SignalState::Running) => cursor.state = SignalState::Paused,
            (SignalAction::Resume, SignalState::Paused) => cursor.state = SignalState::Running,
            (SignalAction::Stop, _) => *cursor = Cursor::new(false),
            _ => return Err(invalid),
        }
        let remaining = self.remaining();
        if matches!(action, SignalAction::Start | SignalAction::Resume) {
            let period = self.program.period.as_nanos();
            let limit = self.program.tracks.as_ref().unwrap()[index].limit;
            let count = limit.map_or(1, |total| u64::from(total) - self.cursors[index].next);
            if u128::from(due) + period * u128::from(count) > u128::from(u64::MAX) {
                self.cursors[index] = old;
                return Err(TxError::GeneratorTimeOverflow(job));
            }
        }
        Ok(remaining)
    }

    pub(in crate::transmit) fn frame(&mut self, slot: u64, skipped: u64) -> CanFrame {
        let frames = &self.program.frames;
        let Some(tracks) = &self.program.tracks else {
            return frames[(slot % frames.len() as u64) as usize];
        };
        let base = frames[0];
        let mut data = [0u8; 64];
        let len = base.data().len();
        data[..len].copy_from_slice(base.data());
        for (cursor, track) in self.cursors.iter_mut().zip(tracks.iter()) {
            cursor.advance(track, skipped);
            let source = frames[cursor.last as usize].data();
            for &(byte, mask) in &track.bits {
                data[byte] = (data[byte] & !mask) | (source[byte] & mask);
            }
        }
        CanFrame::new(base.id(), base.flags(), base.dlc(), &data[..len])
            .expect("validated generator frame retains its original flags and length")
    }
}
