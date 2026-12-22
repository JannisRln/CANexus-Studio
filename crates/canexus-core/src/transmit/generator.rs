//! Bounded, deterministic CAN signal generation (DEV-014).
//!
//! A generator compiles one cycle of physical samples into validated DBC
//! frames. Preview is pure; only the shared scheduler can start transmission.
//! Runtime slots use the pre-encoded frame for their scheduled phase, even
//! after skipped slots. There is no independent clock, timer or adapter.

use std::{num::NonZeroU32, sync::Arc, time::Duration};

mod output;
mod tracks;
pub use output::{OutputTarget, WaveformCycle};
pub(super) use tracks::Playback;
pub use tracks::{SignalAction, SignalState, SignalStatus, SignalTiming};

use super::TxError;
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{codec::DbcMessageEncodeError, import::DbcMessage},
    event::ChannelId,
};

/// Maximum number of samples in one compiled cycle.
pub const MAX_GENERATOR_SLOTS: u32 = 4096;
/// Maximum explicitly generated signals per message.
pub const MAX_GENERATOR_SIGNALS: usize = 64;

/// Transport-neutral waveform over one discrete cycle.
#[derive(Clone, Debug, PartialEq)]
pub enum Waveform {
    /// Fixed physical value.
    Constant(f64),
    /// Change from before to after at the given zero-based cycle slot.
    Step {
        /// Value before the transition.
        before: f64,
        /// Value from the transition onward.
        after: f64,
        /// First slot with the after value.
        at_slot: u32,
    },
    /// Linear interpolation, including both endpoints.
    Ramp {
        /// Value at slot zero.
        start: f64,
        /// Value at the last slot.
        end: f64,
    },
    /// One sine period starting at the offset and rising.
    Sine {
        /// Centre value.
        offset: f64,
        /// Nonnegative amplitude.
        amplitude: f64,
    },
    /// One triangle period, starting low and rising.
    Triangle {
        /// Minimum value.
        low: f64,
        /// Maximum value.
        high: f64,
    },
    /// High for the first high_slots, then low.
    Square {
        /// Low value.
        low: f64,
        /// High value.
        high: f64,
        /// Number of high slots in the cycle.
        high_slots: u32,
    },
    /// Explicit samples, exactly one value per cycle slot.
    Samples(Vec<f64>),
}

impl Waveform {
    fn valid(&self, slots: u32) -> bool {
        match self {
            Self::Constant(value) => value.is_finite(),
            Self::Step {
                before,
                after,
                at_slot,
            } => before.is_finite() && after.is_finite() && *at_slot < slots,
            Self::Ramp { start, end } => slots >= 2 && start.is_finite() && end.is_finite(),
            Self::Sine { offset, amplitude } => {
                offset.is_finite() && amplitude.is_finite() && *amplitude >= 0.0
            }
            Self::Triangle { low, high } => low.is_finite() && high.is_finite() && low <= high,
            Self::Square {
                low,
                high,
                high_slots,
            } => low.is_finite() && high.is_finite() && low <= high && *high_slots <= slots,
            Self::Samples(values) => {
                values.len() == slots as usize && values.iter().all(|value| value.is_finite())
            }
        }
    }

    fn sample(&self, slot: u32, slots: u32) -> f64 {
        let phase = f64::from(slot) / f64::from(slots);
        let interpolate = |a: f64, b: f64, t: f64| a * (1.0 - t) + b * t;
        match self {
            Self::Constant(value) => *value,
            Self::Step {
                before,
                after,
                at_slot,
            } => {
                if slot < *at_slot {
                    *before
                } else {
                    *after
                }
            }
            Self::Ramp { start, end } => {
                interpolate(*start, *end, f64::from(slot) / f64::from(slots - 1))
            }
            Self::Sine { offset, amplitude } => {
                offset + amplitude * (std::f64::consts::TAU * phase).sin()
            }
            Self::Triangle { low, high } => {
                interpolate(*low, *high, 1.0 - (2.0 * phase - 1.0).abs())
            }
            Self::Square {
                low,
                high,
                high_slots,
            } => {
                if slot < *high_slots {
                    *high
                } else {
                    *low
                }
            }
            Self::Samples(values) => values[slot as usize],
        }
    }
}

/// A signal and its physical waveform, in the unit declared by the DBC.
#[derive(Clone, Debug, PartialEq)]
pub struct SignalWaveform {
    /// Exact DBC signal name.
    pub name: String,
    /// Waveform evaluated in cycle-slot space.
    pub waveform: Waveform,
    /// Advance the waveform by this many slots, wrapping at the cycle boundary.
    pub phase_slots: u32,
}

/// A caller-resolved, immutable CAN message binding.
#[derive(Clone, Copy, Debug)]
pub struct GeneratorTarget<'a> {
    /// Target logical channel in the current scheduler.
    pub channel: ChannelId,
    /// Exact standard or extended CAN identifier from the DBC catalog.
    pub id: CanId,
    /// CAN or CAN FD data-frame flags.
    pub flags: CanFrameFlags,
    /// Selected DBC definition.
    pub message: &'a DbcMessage,
}

/// Run parameters; a new explicit start always starts at cycle slot zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GeneratorRun {
    /// Delay until the first scheduled sample.
    pub initial_delay: Duration,
    /// Number of complete cycles, or continuous generation.
    pub cycles: Option<NonZeroU32>,
}

/// Why a generator could not be compiled or started.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GeneratorError {
    /// Zero, excessively large, or unrepresentable sample count.
    InvalidSlotCount,
    /// Zero or excessive number of generated signals.
    InvalidSignalCount,
    /// Zero interval, overflow, or too many finite repetitions.
    InvalidTiming,
    /// Remote frame targets cannot carry generated signals.
    RemoteFrame,
    /// No definition of the named signal exists in the bound message.
    UnknownSignal(String),
    /// More than one waveform targets the same signal.
    DuplicateSignal(String),
    /// Invalid waveform parameters or phase.
    InvalidWaveform(String),
    /// Non-finite value or value outside the declared physical range.
    OutOfRange {
        /// Zero-based sample slot.
        slot: u32,
        /// Signal name.
        signal: String,
    },
    /// Two independently clocked fields would write the same bit.
    OverlappingSignal(String),
    /// DBC encoding failed at a particular slot; no partial program is returned.
    Encode {
        /// Zero-based sample slot.
        slot: u32,
        /// Encoder diagnostic.
        error: DbcMessageEncodeError,
    },
    /// Shared scheduler refused admission.
    Scheduler(TxError),
}

/// Signal metadata in preview-column order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratorSignal {
    /// Exact DBC name.
    pub name: String,
    /// Physical unit.
    pub unit: String,
}

/// One preview row: requested values, scheduled offset and encoded frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeneratorSample<'a> {
    /// Offset from the first scheduled sample.
    pub offset: Duration,
    /// Requested physical values in signal-column order, before quantization.
    pub values: &'a [f64],
    /// Validated encoded frame.
    pub frame: CanFrame,
}

/// Fully validated and bounded program. Construction never transmits.
#[derive(Clone, Debug)]
pub struct CompiledGenerator {
    pub(super) channel: ChannelId,
    pub(super) period: Duration,
    pub(super) frames: Arc<[CanFrame]>,
    signals: Arc<[GeneratorSignal]>,
    values: Arc<[f64]>,
    tracks: Option<Arc<[tracks::Track]>>,
    only: Option<usize>,
}

impl CompiledGenerator {
    /// Compiles all slots atomically, rejecting invalid values before admission.
    ///
    /// The DBC encoder handles scaling, signedness, endianness and multiplexing.
    /// Unspecified bits are zero, as in the existing encoder. A declared
    /// [0|0] range is treated as unspecified; other ranges are inclusive.
    /// Run off the GUI/capture hot path.
    pub fn compile(
        target: GeneratorTarget<'_>,
        period: Duration,
        slots: u32,
        waveforms: &[SignalWaveform],
    ) -> Result<Self, GeneratorError> {
        Self::compile_inner(target, period, slots, waveforms, None)
    }

    fn compile_inner(
        target: GeneratorTarget<'_>,
        period: Duration,
        slots: u32,
        waveforms: &[SignalWaveform],
        timings: Option<&[SignalTiming]>,
    ) -> Result<Self, GeneratorError> {
        let cycle = if timings.is_none() {
            Some(WaveformCycle::new(waveforms, slots)?)
        } else {
            None
        };
        let mut occupied = [0; 8];
        let mut tracks = Vec::new();
        if period.is_zero() || period.as_nanos() * u128::from(slots) > u128::from(u64::MAX) {
            return Err(GeneratorError::InvalidTiming);
        }
        if target.flags.remote {
            return Err(GeneratorError::RemoteFrame);
        }
        let mut definitions = Vec::with_capacity(waveforms.len());
        let mut signals = Vec::with_capacity(waveforms.len());
        for (index, wave) in waveforms.iter().enumerate() {
            let definition = target
                .message
                .signals
                .iter()
                .find(|signal| signal.name == wave.name)
                .ok_or_else(|| GeneratorError::UnknownSignal(wave.name.clone()))?;
            if let Some(timings) = timings {
                if waveforms[..index]
                    .iter()
                    .any(|other| other.name == wave.name)
                {
                    return Err(GeneratorError::DuplicateSignal(wave.name.clone()));
                }
                let timing = timings[index];
                WaveformCycle::new(std::slice::from_ref(wave), timing.slots)?;
                tracks.push(tracks::Track::new(
                    timing,
                    definition.layout.occupied_bits(),
                    &mut occupied,
                    &wave.name,
                )?);
            }
            signals.push(GeneratorSignal {
                name: wave.name.clone(),
                unit: definition.unit.clone(),
            });
            definitions.push(definition);
        }

        let mut frames = Vec::with_capacity(slots as usize);
        let mut values = Vec::with_capacity(slots as usize * waveforms.len());
        let mut inputs = Vec::with_capacity(waveforms.len());
        for slot in 0..slots {
            if let Some(cycle) = &cycle {
                cycle.sample(slot, &mut inputs)?;
            } else {
                inputs.clear();
                for (track, wave) in tracks.iter().zip(waveforms) {
                    let local = track.preview_slot(slot);
                    let value = wave.value_at(local, track.slots());
                    inputs.push((wave.name.as_str(), value));
                }
            }
            for (&(name, value), definition) in inputs.iter().zip(&definitions) {
                let unspecified = definition.minimum == 0.0 && definition.maximum == 0.0;
                if !value.is_finite()
                    || (!unspecified && !(definition.minimum..=definition.maximum).contains(&value))
                {
                    return Err(GeneratorError::OutOfRange {
                        slot,
                        signal: name.to_owned(),
                    });
                }
                values.push(value);
            }
            let frame = target
                .prepare(&inputs)
                .map_err(|error| GeneratorError::Encode { slot, error })?;
            frames.push(frame);
        }
        Ok(Self {
            channel: target.channel,
            period,
            frames: frames.into(),
            signals: signals.into(),
            values: values.into(),
            tracks: timings.map(|_| tracks.into()),
            only: None,
        })
    }

    /// Logical channel bound during compilation.
    #[must_use]
    pub const fn channel(&self) -> ChannelId {
        self.channel
    }

    /// Number of samples in the compiled cycle.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Reports whether the cycle has no samples (always false after compilation).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Preview-column metadata.
    #[must_use]
    pub fn signals(&self) -> &[GeneratorSignal] {
        &self.signals
    }

    /// Returns one preview row without allocation or access to an adapter.
    #[must_use]
    pub fn sample(&self, slot: usize) -> Option<GeneratorSample<'_>> {
        let frame = *self.frames.get(slot)?;
        let start = slot * self.signals.len();
        Some(GeneratorSample {
            offset: self.period * slot as u32,
            values: &self.values[start..start + self.signals.len()],
            frame,
        })
    }

    pub(super) fn validate_run(
        &self,
        run: GeneratorRun,
        now: Duration,
    ) -> Result<Option<u32>, GeneratorError> {
        if self.tracks.is_some() {
            return self.track_repetitions(now, run);
        }
        let repetitions = match run.cycles {
            Some(cycles) => Some(
                cycles
                    .get()
                    .checked_mul(self.frames.len() as u32)
                    .ok_or(GeneratorError::InvalidTiming)?,
            ),
            None => None,
        };
        let end = now.as_nanos()
            + run.initial_delay.as_nanos()
            + self.period.as_nanos() * u128::from(repetitions.unwrap_or(1));
        if end > u128::from(u64::MAX) {
            return Err(GeneratorError::InvalidTiming);
        }
        Ok(repetitions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dbc::{import::parse_dbc_source, DbcSource, DbcSourceId},
        transmit::{TargetKind, TxAuthorization, TxConfig, TxDenial, TxScheduler},
    };

    const CHANNEL: ChannelId = ChannelId::new(1);

    fn fixture() -> (CanId, DbcSource<DbcMessage>) {
        let id = CanId::standard(123).unwrap();
        let dbc = "BO_ 123 Test: 2 ECU\n SG_ A : 0|8@1- (0.5,-1) [-65|62.5] \"V\" ECU\n SG_ B : 8|8@1+ (1,0) [0|255] \"\" ECU\n";
        let source = parse_dbc_source(DbcSourceId::new(1), true, dbc).unwrap();
        (id, source)
    }

    fn compile(
        waveforms: &[SignalWaveform],
        slots: u32,
    ) -> Result<CompiledGenerator, GeneratorError> {
        let (id, source) = fixture();
        CompiledGenerator::compile(
            GeneratorTarget {
                channel: CHANNEL,
                id,
                flags: CanFrameFlags::CLASSIC,
                message: source.message(id).unwrap(),
            },
            Duration::from_millis(10),
            slots,
            waveforms,
        )
    }

    fn wave(name: &str, waveform: Waveform) -> SignalWaveform {
        SignalWaveform {
            name: name.to_owned(),
            waveform,
            phase_slots: 0,
        }
    }

    fn pair(cycles: Option<NonZeroU32>) -> CompiledGenerator {
        let id = CanId::standard(123).unwrap();
        let dbc = "BO_ 123 Pair: 12 ECU\n SG_ A : 88|4@1+ (1,0) [0|15] \"\" ECU\n SG_ B : 95|4@0+ (1,0) [0|15] \"\" ECU\n";
        let source = parse_dbc_source(DbcSourceId::new(1), true, dbc).unwrap();
        CompiledGenerator::compile_tracks(
            GeneratorTarget {
                channel: CHANNEL,
                id,
                flags: CanFrameFlags::FD,
                message: source.message(id).unwrap(),
            },
            Duration::from_millis(10),
            &[
                wave("A", Waveform::Ramp { start: 1., end: 3. }),
                wave("B", Waveform::Ramp { start: 4., end: 5. }),
            ],
            &[
                SignalTiming { slots: 3, cycles },
                SignalTiming { slots: 2, cycles },
            ],
        )
        .unwrap()
    }

    fn assert_pair(s: &mut TxScheduler, t: u64, byte: u8) {
        let now = Duration::from_millis(t);
        let requests = s.poll(now).unwrap();
        assert_eq!(requests.len(), 1);
        let request = requests[0];
        assert_eq!(request.scheduled, now);
        assert_eq!(request.frame.data()[11], byte);
        s.confirm(
            request.request,
            now,
            crate::time::TimestampOrigin::Synthetic,
        )
        .unwrap();
    }

    #[test]
    fn independent_fd_fields_share_one_frame_and_preserve_phase() {
        let mut s = TxScheduler::new(TxConfig::default()).unwrap();
        s.register_channel(CHANNEL, TargetKind::Virtual).unwrap();
        let auth = TxAuthorization::new([CHANNEL]);
        let ms = Duration::from_millis;
        let program = pair(None);
        assert_eq!(program.sample(2).unwrap().frame.data()[11], 0x43);
        let job = s
            .start_generator(program, GeneratorRun::default(), &auth, ms(0))
            .unwrap();
        assert_pair(&mut s, 0, 0x41);
        assert_pair(&mut s, 10, 0x52);
        s.control_signal(job, 0, SignalAction::Pause, &auth, ms(11))
            .unwrap();
        assert_pair(&mut s, 20, 0x42);
        assert_pair(&mut s, 30, 0x52);
        assert!(s
            .control_signal(
                job,
                0,
                SignalAction::Resume,
                &TxAuthorization::new([]),
                ms(34)
            )
            .is_err());
        s.control_signal(job, 0, SignalAction::Resume, &auth, ms(35))
            .unwrap();
        assert_pair(&mut s, 40, 0x43);
        s.control_signal(job, 0, SignalAction::Stop, &auth, ms(41))
            .unwrap();
        assert_pair(&mut s, 50, 0x51);
        s.control_signal(job, 0, SignalAction::Start, &auth, ms(51))
            .unwrap();
        assert_pair(&mut s, 60, 0x41);
        assert_pair(&mut s, 70, 0x52);
    }

    #[test]
    fn selected_start_and_finite_peer_leave_a_paused_track_resumable() {
        let mut s = TxScheduler::new(TxConfig::default()).unwrap();
        s.register_channel(CHANNEL, TargetKind::Virtual).unwrap();
        let auth = TxAuthorization::new([CHANNEL]);
        let ms = Duration::from_millis;
        let program = pair(NonZeroU32::new(1)).only_signal(0).unwrap();
        let job = s
            .start_generator(program, GeneratorRun::default(), &auth, ms(0))
            .unwrap();
        assert_eq!(s.generator_signals(job)[1].state, SignalState::Stopped);
        assert_pair(&mut s, 0, 0x41);
        s.control_signal(job, 1, SignalAction::Start, &auth, ms(1))
            .unwrap();
        assert_pair(&mut s, 10, 0x42);
        s.control_signal(job, 0, SignalAction::Pause, &auth, ms(11))
            .unwrap();
        assert_pair(&mut s, 20, 0x52);
        assert_eq!(s.generator_signals(job)[1].state, SignalState::Completed);
        assert_eq!(s.next_due(), None);
        assert!(s.poll(ms(99)).unwrap().is_empty());
        s.control_signal(job, 0, SignalAction::Resume, &auth, ms(100))
            .unwrap();
        assert_pair(&mut s, 110, 0x53);
        assert!(!s.is_generator(job));
    }

    fn ramp() -> CompiledGenerator {
        compile(
            &[
                wave(
                    "A",
                    Waveform::Ramp {
                        start: -2.0,
                        end: 1.0,
                    },
                ),
                wave("B", Waveform::Constant(42.0)),
            ],
            4,
        )
        .unwrap()
    }

    #[test]
    fn preview_matches_signed_scaling_and_preserves_other_signals() {
        let program = ramp();
        assert_eq!(program.signals()[0].unit, "V");
        for (slot, (value, raw)) in [(-2.0, 254), (-1.0, 0), (0.0, 2), (1.0, 4)]
            .into_iter()
            .enumerate()
        {
            let sample = program.sample(slot).unwrap();
            assert!((sample.values[0] - value).abs() < 1e-12);
            assert_eq!(sample.frame.data(), &[raw, 42]);
            assert_eq!(sample.offset, Duration::from_millis(slot as u64 * 10));
        }
        assert!(program.sample(4).is_none());
    }

    #[test]
    fn fd_multiplexed_pattern_encodes_selector_and_rejects_conflicts() {
        let id = CanId::standard(123).unwrap();
        let dbc = "BO_ 123 Mux: 12 ECU\n SG_ Mode M : 0|8@1+ (1,0) [0|255] \"\" ECU\n SG_ A m1 : 8|8@1- (0.5,-1) [-65|62.5] \"V\" ECU\n SG_ B m2 : 8|8@1+ (1,0) [0|255] \"\" ECU\n";
        let source = parse_dbc_source(DbcSourceId::new(1), true, dbc).unwrap();
        let target = GeneratorTarget {
            channel: CHANNEL,
            id,
            flags: CanFrameFlags::FD,
            message: source.message(id).unwrap(),
        };
        let period = Duration::from_millis(10);
        let program =
            CompiledGenerator::compile(target, period, 1, &[wave("A", Waveform::Constant(-2.0))])
                .unwrap();
        let sample = program.sample(0).unwrap();
        assert_eq!(sample.frame.data(), &[1, 254, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(
            CompiledGenerator::compile(
                target,
                period,
                1,
                &[
                    wave("A", Waveform::Constant(-2.0)),
                    wave("B", Waveform::Constant(1.0))
                ],
            ),
            Err(GeneratorError::Encode { slot: 0, .. })
        ));
    }

    #[test]
    fn waveforms_and_phase_are_deterministic() {
        let variants = [
            (Waveform::Constant(2.0), [2.0, 2.0, 2.0, 2.0]),
            (
                Waveform::Step {
                    before: 1.0,
                    after: 3.0,
                    at_slot: 2,
                },
                [1.0, 1.0, 3.0, 3.0],
            ),
            (
                Waveform::Sine {
                    offset: 2.0,
                    amplitude: 1.0,
                },
                [2.0, 3.0, 2.0, 1.0],
            ),
            (
                Waveform::Triangle {
                    low: 0.0,
                    high: 4.0,
                },
                [0.0, 2.0, 4.0, 2.0],
            ),
            (
                Waveform::Square {
                    low: 1.0,
                    high: 3.0,
                    high_slots: 1,
                },
                [3.0, 1.0, 1.0, 1.0],
            ),
            (
                Waveform::Samples(vec![0.0, 1.0, 2.0, 3.0]),
                [0.0, 1.0, 2.0, 3.0],
            ),
        ];
        for (waveform, expected) in variants {
            let mut input = wave("B", waveform);
            input.phase_slots = 1;
            let program = compile(&[input], 4).unwrap();
            for slot in 0..4 {
                let sample = program.sample(slot).unwrap();
                assert!((sample.values[0] - expected[(slot + 1) % 4]).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn rejects_bad_values_before_any_job_can_be_started() {
        assert!(matches!(
            compile(&[wave("A", Waveform::Constant(63.0))], 4),
            Err(GeneratorError::OutOfRange { slot: 0, .. })
        ));
        assert!(matches!(
            compile(&[wave("A", Waveform::Constant(f64::NAN))], 4),
            Err(GeneratorError::InvalidWaveform(_))
        ));
        assert!(matches!(
            compile(&[wave("missing", Waveform::Constant(0.0))], 4),
            Err(GeneratorError::UnknownSignal(_))
        ));
        assert!(matches!(
            compile(
                &[
                    wave("A", Waveform::Constant(0.0)),
                    wave("A", Waveform::Constant(1.0))
                ],
                4,
            ),
            Err(GeneratorError::DuplicateSignal(_))
        ));
        assert!(matches!(
            compile(&[wave("A", Waveform::Samples(vec![1.0]))], 4),
            Err(GeneratorError::InvalidWaveform(_))
        ));
        assert!(matches!(
            compile(
                &[wave("A", Waveform::Constant(0.0))],
                MAX_GENERATOR_SLOTS + 1
            ),
            Err(GeneratorError::InvalidSlotCount)
        ));
    }

    #[test]
    fn shared_scheduler_repeats_and_withdraws_generated_frames() {
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(CHANNEL, TargetKind::Virtual)
            .unwrap();
        let auth = TxAuthorization::new([CHANNEL]);
        let run = GeneratorRun {
            initial_delay: Duration::from_millis(5),
            cycles: NonZeroU32::new(2),
        };
        let job = scheduler
            .start_generator(ramp(), run, &auth, Duration::ZERO)
            .unwrap();
        assert!(scheduler.is_generator(job));
        assert!(scheduler.poll(Duration::from_millis(4)).unwrap().is_empty());
        for slot in 0..5 {
            let at = Duration::from_millis(5 + slot * 10);
            let requests = scheduler.poll(at).unwrap();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(request.job, job);
            assert_eq!(request.scheduled, at);
            assert_eq!(
                request.frame.data(),
                &[[254, 0, 2, 4][slot as usize % 4], 42]
            );
            assert!(scheduler.validate_dispatch(request, &auth).is_ok());
        }
        assert!(scheduler.withdraw_job(job));
        assert!(!scheduler.is_generator(job));
        assert_eq!(scheduler.pending_requests(), 0);
        assert!(scheduler
            .poll(Duration::from_millis(100))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn pause_freezes_phase_withdraws_requests_and_rechecks_authorization() {
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(CHANNEL, TargetKind::Virtual)
            .unwrap();
        let auth = TxAuthorization::new([CHANNEL]);
        let ms = Duration::from_millis;
        let run = GeneratorRun {
            cycles: NonZeroU32::new(1),
            initial_delay: ms(0),
        };
        let job = scheduler
            .start_generator(ramp(), run, &auth, ms(0))
            .unwrap();
        let first = scheduler.poll(ms(0)).unwrap()[0];
        scheduler.pause_generator(job, ms(4)).unwrap();
        scheduler.pause_generator(job, ms(5)).unwrap();
        assert_eq!(scheduler.drain_cancelled(), [first.request]);
        assert!(scheduler.validate_dispatch(&first, &auth).is_err());
        assert_eq!(scheduler.next_due(), None);
        assert_eq!(scheduler.job_next_due(job), None);
        assert!(scheduler.poll(ms(100)).unwrap().is_empty());
        assert_eq!(
            scheduler.resume_generator(job, &TxAuthorization::new([]), ms(100)),
            Err(TxError::Denied(TxDenial::ChannelNotAuthorized(CHANNEL)))
        );
        assert!(scheduler.is_generator_paused(job));
        scheduler.resume_generator(job, &auth, ms(100)).unwrap();
        assert_eq!(scheduler.next_due(), Some(ms(106)));
        assert!(scheduler.poll(ms(105)).unwrap().is_empty());
        for (t, value) in [(106, 0), (116, 2), (126, 4)] {
            let requests = scheduler.poll(ms(t)).unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].frame.data(), &[value, 42]);
            assert_eq!(requests[0].scheduled, ms(t));
        }
        assert_eq!(scheduler.stats().missed_slots, 0);
        assert!(scheduler.active_jobs().is_empty());
    }

    #[test]
    fn paused_generator_rejects_time_overflow_and_cannot_resume_after_stop() {
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(CHANNEL, TargetKind::Virtual)
            .unwrap();
        let auth = TxAuthorization::new([CHANNEL]);
        let job = scheduler
            .start_generator(ramp(), GeneratorRun::default(), &auth, Duration::ZERO)
            .unwrap();
        scheduler.pause_generator(job, Duration::ZERO).unwrap();
        let end = Duration::from_nanos(u64::MAX);
        assert_eq!(
            scheduler.resume_generator(job, &auth, end),
            Err(TxError::GeneratorTimeOverflow(job))
        );
        assert!(scheduler.poll(end).unwrap().is_empty());
        assert_eq!(scheduler.stop_all(), 1);
        assert_eq!(
            scheduler.resume_generator(job, &auth, end),
            Err(TxError::UnknownJob(job))
        );
    }

    #[test]
    fn missed_slots_advance_phase_without_replaying_old_values() {
        let mut scheduler = TxScheduler::new(TxConfig {
            max_catch_up: 0,
            ..TxConfig::default()
        })
        .unwrap();
        scheduler
            .register_channel(CHANNEL, TargetKind::Virtual)
            .unwrap();
        let auth = TxAuthorization::new([CHANNEL]);
        scheduler
            .start_generator(ramp(), GeneratorRun::default(), &auth, Duration::ZERO)
            .unwrap();
        let requests = scheduler.poll(Duration::from_millis(30)).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].frame.data(), &[4, 42]);
        assert_eq!(scheduler.stats().missed_slots, 3);
        assert_eq!(
            scheduler.poll(Duration::from_millis(40)).unwrap()[0]
                .frame
                .data(),
            &[254, 42]
        );
        scheduler.stop_all();
        assert_eq!(scheduler.pending_requests(), 0);
    }

    #[test]
    fn physical_requires_explicit_confirmation_and_finite_run_is_bounded() {
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(CHANNEL, TargetKind::Physical)
            .unwrap();
        let auth = TxAuthorization::new([CHANNEL]);
        assert_eq!(
            scheduler.start_generator(ramp(), GeneratorRun::default(), &auth, Duration::ZERO),
            Err(GeneratorError::Scheduler(TxError::Denied(
                TxDenial::PhysicalNotConfirmed(CHANNEL),
            )))
        );
        assert!(scheduler.active_jobs().is_empty());
        let run = GeneratorRun {
            initial_delay: Duration::ZERO,
            cycles: NonZeroU32::new(u32::MAX),
        };
        assert_eq!(
            scheduler.start_generator(ramp(), run, &auth, Duration::ZERO),
            Err(GeneratorError::InvalidTiming)
        );
        let run = GeneratorRun {
            initial_delay: Duration::ZERO,
            cycles: NonZeroU32::new(1),
        };
        let confirmed = auth.with_allow_physical(true);
        let job = scheduler
            .start_generator(ramp(), run, &confirmed, Duration::ZERO)
            .unwrap();
        for slot in 0..4 {
            let requests = scheduler.poll(Duration::from_millis(slot * 10)).unwrap();
            assert_eq!(requests.len(), 1);
        }
        assert!(!scheduler.is_generator(job));
        assert!(scheduler
            .poll(Duration::from_millis(40))
            .unwrap()
            .is_empty());
        assert!(scheduler.withdraw_job(job));
        assert_eq!(scheduler.pending_requests(), 0);
    }
}
