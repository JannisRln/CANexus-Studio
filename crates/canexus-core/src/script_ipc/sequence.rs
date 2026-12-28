//! Send sequences of approved scripts (REQ-SCR-006, REQ-SCR-029, DEV-DEC-117).
//!
//! A script builds a sequence of sending, waiting and expecting step by step
//! and starts it as a whole. The transmit engine of the measurement host runs
//! it, so its times do not depend on Python. Nothing is sent before the start.

use super::cyclic::data_frame;
use super::transmit::{can_id, frame_flags, ScriptTxAction};
use super::Binding;
use crate::app_service::TxEndpoint;
use crate::event::{ChannelId, EventDirection};
use crate::transmit::sequence::{
    SequenceDefinition, SequenceLimits, SequenceStep, SequenceTimeout,
};
use crate::trigger::{Condition, DataMatch, FrameCondition, IdMatch};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, PoisonError,
};
use std::time::Duration;

/// Sequences one script may define.
const MAX_SEQUENCES: usize = 64;
/// Longest wait of one step.
const MAX_WAIT_MS: u32 = 3_600_000;
/// Longest wait of one state query; the script asks again.
const POLL_WAIT: Duration = Duration::from_millis(100);

/// How a sequence ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SequenceEnd {
    /// Every step ran.
    Finished,
    /// A step failed or the engine refused the sequence, for this reason.
    Failed(String),
    /// Stopped by the script, Stop all, disarm or the end of the measurement.
    Stopped,
}

#[derive(Debug, Default)]
struct Shared {
    stop: AtomicBool,
    end: Mutex<Option<SequenceEnd>>,
    changed: Condvar,
}

/// Connects the two sides of a started sequence.
#[must_use]
pub fn sequence_link() -> (SequenceControl, SequenceLease) {
    let shared = Arc::<Shared>::default();
    (SequenceControl(Arc::clone(&shared)), SequenceLease(shared))
}

/// Script side of one started sequence.
#[derive(Clone, Debug)]
pub struct SequenceControl(Arc<Shared>);

impl SequenceControl {
    /// Asks the host to stop the sequence.
    pub fn stop(&self) {
        self.0.stop.store(true, Ordering::Release);
    }

    /// Waits up to `limit` for the end of the sequence.
    #[must_use]
    pub fn wait(&self, limit: Duration) -> Option<SequenceEnd> {
        let end = self.0.end.lock().unwrap_or_else(PoisonError::into_inner);
        let (end, _) = self
            .0
            .changed
            .wait_timeout_while(end, limit, |end| end.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        end.clone()
    }
}

/// Host side of one started sequence. Dropping it on any path tells the
/// script that the sequence was stopped.
#[derive(Debug)]
pub struct SequenceLease(Arc<Shared>);

impl SequenceLease {
    /// Whether the script asked to stop.
    #[must_use]
    pub fn stop_requested(&self) -> bool {
        self.0.stop.load(Ordering::Acquire)
    }

    /// Reports how the sequence ended.
    pub fn end(self, end: SequenceEnd) {
        self.set(end);
    }

    fn set(&self, end: SequenceEnd) {
        let mut slot = self.0.end.lock().unwrap_or_else(PoisonError::into_inner);
        slot.get_or_insert(end);
        self.0.changed.notify_all();
    }
}

impl Drop for SequenceLease {
    fn drop(&mut self) {
        self.set(SequenceEnd::Stopped);
    }
}

/// One validated sequence for the transmit engine.
#[derive(Debug)]
pub struct ScriptSequence {
    /// The steps; all frames belong to the channel of the request.
    pub definition: SequenceDefinition,
    /// Link to the script that owns the sequence.
    pub lease: SequenceLease,
}

/// A sequence as the script defined it, with its newest run.
struct Entry {
    channel: ChannelId,
    endpoint: TxEndpoint,
    steps: Vec<SequenceStep>,
    run: Option<SequenceControl>,
}

/// Sequences of one worker; the index is the number the script refers to.
#[derive(Default)]
pub(super) struct Sequences(Vec<Entry>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewParams {
    channel: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StepParams {
    job: usize,
    step: Step,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Send {
        can_id: u32,
        extended: bool,
        fd: bool,
        brs: bool,
        data: Vec<u8>,
    },
    SendSignals {
        can_id: u32,
        extended: bool,
        fd: bool,
        brs: bool,
        signals: Vec<(String, f64)>,
    },
    WaitMs(u32),
    Expect {
        can_id: u32,
        extended: bool,
        data: Vec<u8>,
        mask: Vec<u8>,
        timeout_ms: u32,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StartParams {
    job: usize,
    repeat: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobParams {
    job: usize,
}

fn duration(milliseconds: u32) -> Result<Duration, &'static str> {
    if (1..=MAX_WAIT_MS).contains(&milliseconds) {
        Ok(Duration::from_millis(milliseconds.into()))
    } else {
        Err("invalid_params")
    }
}

impl Binding {
    /// Defines an empty sequence and returns its number for this script.
    pub(super) fn new_sequence(&self, params: &NewParams) -> Result<usize, &'static str> {
        let (channel, endpoint) = self.transmit_route(params.channel.as_deref())?;
        let sequences = &mut self.sequences.lock().map_err(|_| "unavailable")?.0;
        if sequences.len() >= MAX_SEQUENCES {
            return Err("too_many_sequences");
        }
        sequences.push(Entry {
            channel,
            endpoint,
            steps: Vec::new(),
            run: None,
        });
        Ok(sequences.len() - 1)
    }

    /// Appends one step. A run that was already started keeps its steps.
    pub(super) fn add_sequence_step(&self, params: StepParams) -> Result<(), &'static str> {
        let channel = {
            let sequences = self.sequences.lock().map_err(|_| "unavailable")?;
            sequences.0.get(params.job).ok_or("unknown_job")?.channel
        };
        let step = match params.step {
            Step::Send {
                can_id: id,
                extended,
                fd,
                brs,
                data,
            } => SequenceStep::Send {
                channel,
                frame: data_frame(can_id(id, extended)?, frame_flags(fd, brs, false), &data)?,
            },
            Step::SendSignals {
                can_id: id,
                extended,
                fd,
                brs,
                signals,
            } => SequenceStep::Send {
                channel,
                frame: self.encode_signals(
                    channel,
                    can_id(id, extended)?,
                    frame_flags(fd, brs, false),
                    &signals,
                )?,
            },
            Step::WaitMs(milliseconds) => SequenceStep::Wait(duration(milliseconds)?),
            Step::Expect {
                can_id: id,
                extended,
                data,
                mask,
                timeout_ms,
            } => {
                let mut frame = FrameCondition::any()
                    .on_channel(channel)
                    .with_id(IdMatch::exact(can_id(id, extended)?));
                frame.direction = Some(EventDirection::Rx);
                if !data.is_empty() || !mask.is_empty() {
                    frame.data = Some(DataMatch::new(&data, &mask).map_err(|_| "invalid_params")?);
                }
                SequenceStep::WaitFor {
                    condition: Condition::Frame(frame),
                    timeout: duration(timeout_ms)?,
                    on_timeout: SequenceTimeout::Fail,
                }
            }
        };
        let mut sequences = self.sequences.lock().map_err(|_| "unavailable")?;
        let entry = sequences.0.get_mut(params.job).ok_or("unknown_job")?;
        // One step stays free for the jump that repeats the sequence.
        if entry.steps.len() + 1 >= SequenceLimits::default().max_steps {
            return Err("too_many_steps");
        }
        entry.steps.push(step);
        Ok(())
    }

    /// Hands the sequence to the transmit engine.
    pub(super) fn start_sequence(&self, params: &StartParams) -> Result<(), &'static str> {
        // Held until the sequence is queued, so it runs at most once at a time.
        let mut sequences = self.sequences.lock().map_err(|_| "unavailable")?;
        let entry = sequences.0.get_mut(params.job).ok_or("unknown_job")?;
        let running = |run: &SequenceControl| run.wait(Duration::ZERO).is_none();
        if entry.run.as_ref().is_some_and(running) {
            return Err("sequence_running");
        }
        let mut steps = entry.steps.clone();
        let max_iterations = params.repeat.checked_sub(1).ok_or("invalid_params")?;
        if max_iterations > 0 {
            steps.push(SequenceStep::Goto {
                target: 0,
                max_iterations,
            });
        }
        let definition = SequenceDefinition::new(steps, &SequenceLimits::default())
            .map_err(|_| "invalid_sequence")?;
        self.verify_transmit(entry.endpoint)?;
        let (control, lease) = sequence_link();
        self.submit(
            entry.channel,
            entry.endpoint,
            ScriptTxAction::Sequence(ScriptSequence { definition, lease }),
        )?;
        entry.run = Some(control);
        Ok(())
    }

    fn sequence_run(&self, params: &JobParams) -> Result<Option<SequenceControl>, &'static str> {
        let sequences = self.sequences.lock().map_err(|_| "unavailable")?;
        let entry = sequences.0.get(params.job).ok_or("unknown_job")?;
        Ok(entry.run.clone())
    }

    /// Asks the host to stop. A sequence that already ended stays ended.
    pub(super) fn stop_sequence(&self, params: &JobParams) -> Result<(), &'static str> {
        if let Some(run) = self.sequence_run(params)? {
            run.stop();
            if let Some(transmit) = &self.transmit {
                transmit.wake();
            }
        }
        Ok(())
    }

    /// State of the newest run, after a short wait for its end if `wait`.
    pub(super) fn sequence_state(
        &self,
        params: &JobParams,
        wait: bool,
    ) -> Result<Value, &'static str> {
        let Some(run) = self.sequence_run(params)? else {
            return Ok(json!({"state": "new", "error": null}));
        };
        let limit = if wait { POLL_WAIT } else { Duration::ZERO };
        let (state, error) = match run.wait(limit) {
            None => ("running", None),
            Some(SequenceEnd::Finished) => ("finished", None),
            Some(SequenceEnd::Failed(reason)) => ("failed", Some(reason)),
            Some(SequenceEnd::Stopped) => ("stopped", None),
        };
        Ok(json!({"state": state, "error": error}))
    }
}
