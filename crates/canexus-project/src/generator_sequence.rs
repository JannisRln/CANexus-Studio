//! Portable sequences of an Interactive Generator widget and their conversion
//! to the shared TX sequence engine (REQ-TX-021). Nothing here transmits.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanId},
    dbc::import::DbcMessage,
    event::{ChannelId, EventDirection},
    protocol_plugin::j1939::request::RequestEffect,
    transmit::sequence::{
        SequenceDefinition, SequenceError, SequenceLimits, SequenceStep, SequenceTimeout,
    },
    trigger::{
        CompareOp, Condition, FrameCondition, IdMatch, SignalCondition, SignalTest, TriggerError,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    interactive_generator::{
        portable_path, valid_id, valid_name, GeneratorConfig, MessageConfig, SendMode, MAX_TIME_MS,
    },
    interactive_generator_binding::request_source,
    valid_channel_name,
};

pub const MAX_SEQUENCES: usize = 16;
pub const MAX_STEPS: usize = 64;
/// Most jumps one step takes in a run.
pub const MAX_JUMPS: u32 = 10_000;

/// Ordered steps, run once per explicit start.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SequenceConfig {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepConfig>,
}

/// One step. Step numbers start at 1, as shown to the user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepConfig {
    /// Sends a row of the same widget once, whatever its mode is.
    Send {
        /// ID of the row. A deleted row blocks the start.
        message: String,
    },
    Wait {
        ms: u64,
    },
    /// Waits until this frame is received.
    WaitForFrame {
        channel: String,
        can_id: u32,
        extended: bool,
        timeout_ms: u64,
        on_timeout: OnTimeout,
    },
    /// Waits until a received value of the signal passes the comparison. Values
    /// from before the step do not count.
    WaitForSignal {
        /// `None` until the user has chosen one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<SignalReference>,
        compare: Comparison,
        /// Physical value.
        value: f64,
        timeout_ms: u64,
        on_timeout: OnTimeout,
    },
    /// Continues at `step`, at most `times` times in a run.
    Jump {
        step: usize,
        times: u32,
    },
    /// Ends the sequence successfully.
    End,
}

/// A signal of a DBC message on a project channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalReference {
    pub channel: String,
    /// Slash-separated path of the DBC relative to the root manifest.
    pub path: String,
    pub message: String,
    pub can_id: u32,
    pub extended: bool,
    pub name: String,
}

impl SignalReference {
    /// The identifier the DBC declares for the message.
    #[must_use]
    pub fn id(&self) -> Option<CanId> {
        typed_id(self.can_id, self.extended)
    }

    pub(crate) fn is_valid(&self) -> bool {
        valid_channel_name(&self.channel)
            && portable_path(&self.path)
            && valid_name(&self.message)
            && valid_name(&self.name)
            && self.id().is_some()
    }
}

/// Definition of the message a signal belongs to, from the current DBC.
pub struct SignalSource {
    /// Identifiers of the frames the message describes.
    pub id: IdMatch,
    pub message: Arc<DbcMessage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

impl Comparison {
    /// All comparisons with the sign shown to the user.
    pub const ALL: [(Self, &'static str); 6] = [
        (Self::Equal, "="),
        (Self::NotEqual, "≠"),
        (Self::Less, "<"),
        (Self::LessOrEqual, "≤"),
        (Self::Greater, ">"),
        (Self::GreaterOrEqual, "≥"),
    ];

    const fn operator(self) -> CompareOp {
        match self {
            Self::Equal => CompareOp::Eq,
            Self::NotEqual => CompareOp::Ne,
            Self::Less => CompareOp::Lt,
            Self::LessOrEqual => CompareOp::Le,
            Self::Greater => CompareOp::Gt,
            Self::GreaterOrEqual => CompareOp::Ge,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum OnTimeout {
    /// The sequence fails.
    Fail,
    Continue,
    /// Continues at `step`; after `times` jumps the sequence fails.
    Jump {
        step: usize,
        times: u32,
    },
}

/// Why a sequence cannot start. `step` starts at 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceProblem {
    pub step: Option<usize>,
    pub text: String,
}

impl std::fmt::Display for SequenceProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.step {
            Some(step) => write!(f, "Step {step}: {}", self.text),
            None => f.write_str(&self.text),
        }
    }
}

impl StepConfig {
    fn jump_target(&mut self) -> Option<&mut usize> {
        match self {
            Self::Jump { step, .. }
            | Self::WaitForFrame {
                on_timeout: OnTimeout::Jump { step, .. },
                ..
            }
            | Self::WaitForSignal {
                on_timeout: OnTimeout::Jump { step, .. },
                ..
            } => Some(step),
            _ => None,
        }
    }

    fn is_valid(&self) -> bool {
        let time = |ms: &u64| (1..=MAX_TIME_MS).contains(ms);
        let jump = |step: &usize, times: &u32| {
            (1..=MAX_STEPS).contains(step) && (1..=MAX_JUMPS).contains(times)
        };
        let reaction = |on_timeout: &OnTimeout| match on_timeout {
            OnTimeout::Fail | OnTimeout::Continue => true,
            OnTimeout::Jump { step, times } => jump(step, times),
        };
        match self {
            Self::Send { message } => valid_id(message),
            Self::Wait { ms } => time(ms),
            Self::WaitForFrame {
                channel,
                can_id,
                extended,
                timeout_ms,
                on_timeout,
            } => {
                valid_channel_name(channel)
                    && typed_id(*can_id, *extended).is_some()
                    && time(timeout_ms)
                    && reaction(on_timeout)
            }
            Self::WaitForSignal {
                signal,
                value,
                timeout_ms,
                on_timeout,
                ..
            } => {
                signal.as_ref().is_none_or(SignalReference::is_valid)
                    && value.is_finite()
                    && time(timeout_ms)
                    && reaction(on_timeout)
            }
            Self::Jump { step, times } => jump(step, times),
            Self::End => true,
        }
    }
}

impl SequenceConfig {
    /// Structure only. An unfinished sequence can be saved; [`Self::compile`]
    /// decides whether it can start.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.name) || self.steps.len() > MAX_STEPS {
            return Err("invalid sequence name or too many steps".into());
        }
        match self.steps.iter().position(|step| !step.is_valid()) {
            Some(index) => Err(format!("invalid sequence step {}", index + 1)),
            None => Ok(()),
        }
    }

    /// Removes the step at `index`. Jumps to a later step follow it; jumps to
    /// the removed step go to its successor.
    pub fn remove_step(&mut self, index: usize) {
        if index >= self.steps.len() {
            return;
        }
        self.steps.remove(index);
        for target in self.steps.iter_mut().filter_map(StepConfig::jump_target) {
            if *target > index + 1 {
                *target -= 1;
            }
        }
    }

    /// Swaps the steps at `index` and `index + 1`. Jumps follow their step.
    pub fn swap_with_next(&mut self, index: usize) {
        if index + 1 >= self.steps.len() {
            return;
        }
        self.steps.swap(index, index + 1);
        for target in self.steps.iter_mut().filter_map(StepConfig::jump_target) {
            if *target == index + 1 {
                *target += 1;
            } else if *target == index + 2 {
                *target -= 1;
            }
        }
    }

    /// IDs of the rows the sequence sends.
    #[must_use]
    pub fn messages(&self) -> BTreeSet<&str> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                StepConfig::Send { message } => Some(message.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Converts the sequence with the frames its rows have now. `frame`
    /// encodes a row and must refuse a stale DBC; `source` looks up the
    /// message of a signal in the DBCs of its channel.
    pub fn compile(
        &self,
        config: &GeneratorConfig,
        channels: &BTreeMap<String, ChannelId>,
        mut frame: impl FnMut(&MessageConfig) -> Result<CanFrame, String>,
        mut source: impl FnMut(&SignalReference) -> Result<SignalSource, String>,
    ) -> Result<SequenceDefinition, SequenceProblem> {
        let count = self.steps.len();
        let repeats = self
            .steps
            .iter()
            .any(|step| step.clone().jump_target().is_some());
        let mut steps = Vec::with_capacity(count);
        for (index, step) in self.steps.iter().enumerate() {
            let shape = (count, repeats);
            let step = core_step(step, shape, config, channels, &mut frame, &mut source);
            steps.push(step.map_err(|text| SequenceProblem {
                step: Some(index + 1),
                text,
            })?);
        }
        let definition = SequenceDefinition::new(steps, &SequenceLimits::default())
            .map_err(|error| describe(&error))?;
        let sent = self.messages();
        let mut addresses: Vec<_> = config
            .messages
            .iter()
            .filter(|row| sent.contains(row.id.as_str()))
            .filter_map(|row| Some((*channels.get(&row.channel)?, request_source(row)?)))
            .collect();
        addresses.sort_unstable_by_key(|(channel, address)| (channel.get(), *address));
        addresses.dedup();
        Ok(definition.with_source_addresses(addresses))
    }
}

pub(crate) fn typed_id(can_id: u32, extended: bool) -> Option<CanId> {
    if extended {
        CanId::extended(can_id)
    } else {
        u16::try_from(can_id).ok().and_then(CanId::standard)
    }
}

fn core_step(
    step: &StepConfig,
    (count, repeats): (usize, bool),
    config: &GeneratorConfig,
    channels: &BTreeMap<String, ChannelId>,
    frame: &mut impl FnMut(&MessageConfig) -> Result<CanFrame, String>,
    source: &mut impl FnMut(&SignalReference) -> Result<SignalSource, String>,
) -> Result<SequenceStep, String> {
    let channel = |name: &str| {
        let channel = channels.get(name).copied();
        channel.ok_or_else(|| format!("channel {name} is not in the project"))
    };
    let target = |step: usize| {
        let index = step.checked_sub(1).filter(|index| *index < count);
        index.ok_or_else(|| format!("step {step} does not exist"))
    };
    let reaction = |on_timeout: OnTimeout| {
        Ok::<_, String>(match on_timeout {
            OnTimeout::Fail => SequenceTimeout::Fail,
            OnTimeout::Continue => SequenceTimeout::Continue,
            OnTimeout::Jump { step, times } => SequenceTimeout::Goto {
                target: target(step)?,
                max_retries: times,
            },
        })
    };
    Ok(match step {
        StepConfig::Send { message } => {
            let row = config.messages.iter().find(|row| row.id == *message);
            let row = row.ok_or("choose a frame; the previous one was deleted")?;
            let name = &row.name;
            if !row.enabled {
                return Err(format!("tick Use at {name}"));
            }
            // Only groups known to be plain information may be requested
            // repeatedly.
            if repeats
                && row
                    .j1939_request()
                    .is_some_and(|request| request.pgn.request_effect() != RequestEffect::ReadOnly)
            {
                return Err(format!(
                    "{name} requests a group that is not known to be read-only; \
                     a sequence with jumps cannot send it"
                ));
            }
            if row.mode == SendMode::Waveform {
                return Err(format!("{name}: a sequence cannot send waveforms"));
            }
            SequenceStep::Send {
                channel: channel(&row.channel)?,
                frame: frame(row).map_err(|error| format!("{name}: {error}"))?,
            }
        }
        StepConfig::Wait { ms } => SequenceStep::Wait(Duration::from_millis(*ms)),
        StepConfig::WaitForFrame {
            channel: name,
            can_id,
            extended,
            timeout_ms,
            on_timeout,
        } => {
            let id = typed_id(*can_id, *extended).ok_or("invalid CAN identifier")?;
            SequenceStep::WaitFor {
                // Received only: an own frame must not end the wait.
                condition: Condition::frame(
                    FrameCondition::any()
                        .on_channel(channel(name)?)
                        .with_id(IdMatch::exact(id))
                        .with_direction(EventDirection::Rx),
                ),
                timeout: Duration::from_millis(*timeout_ms),
                on_timeout: reaction(*on_timeout)?,
            }
        }
        StepConfig::WaitForSignal {
            signal,
            compare,
            value,
            timeout_ms,
            on_timeout,
        } => {
            let signal = signal.as_ref().ok_or("choose a signal")?;
            let channel = channel(&signal.channel)?;
            let SignalSource { id, message } = source(signal)?;
            let test = SignalTest::Compare(compare.operator(), *value);
            let condition = SignalCondition::new_shared(channel, id, message, &signal.name, test)
                .map_err(|error| match error {
                TriggerError::UnknownSignal { message, signal } => {
                    format!("the DBC message {message} has no signal {signal}")
                }
                error => format!("{error:?}"),
            })?;
            SequenceStep::WaitFor {
                condition: Condition::signal(condition.with_direction(EventDirection::Rx)),
                timeout: Duration::from_millis(*timeout_ms),
                on_timeout: reaction(*on_timeout)?,
            }
        }
        StepConfig::Jump { step, times } => SequenceStep::Goto {
            target: target(*step)?,
            max_iterations: *times,
        },
        StepConfig::End => SequenceStep::Stop,
    })
}

fn describe(error: &SequenceError) -> SequenceProblem {
    let (step, text) = match error {
        SequenceError::Empty => (None, "Add a step first".to_owned()),
        SequenceError::LoopWithoutWait { step } => (
            Some(step + 1),
            "this loop needs a Wait, or it would send without a pause".to_owned(),
        ),
        error => (None, format!("invalid sequence: {error:?}")),
    };
    SequenceProblem { step, text }
}
