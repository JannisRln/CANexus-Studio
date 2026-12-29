//! A trigger as one project file, `canexus/triggers/<id>.toml` (DEV-041,
//! REQ-TX-011/012/013).
//!
//! The file names channels, DBC messages, generator rows and scripts as the
//! project does. Whether they still exist is decided when the trigger is used:
//! a missing one disables that trigger and never blocks opening the project.

use serde::{Deserialize, Serialize};

use crate::{
    computed_definition::ComputedInput,
    generator_sequence::{typed_id, SignalReference},
    valid_channel_name, valid_page_name,
};

/// Most triggers of a project.
pub const MAX_TRIGGERS: usize = 32;
/// Most conditions of one trigger.
pub const MAX_CONDITIONS: usize = 4;
/// Most actions of one trigger that start or stop a transmission.
pub const MAX_TX_ACTIONS: usize = 4;
/// Most frames kept before or after the matching frame.
pub const MAX_CAPTURE_FRAMES: usize = 1_000;
/// Longest counting window or holdoff.
pub const MAX_WINDOW_MS: u64 = 3_600_000;
/// Longest time after the start of the measurement.
pub const MAX_AFTER_START_MS: u64 = 86_400_000;
/// Longest name, bookmark label or notification.
pub const MAX_TEXT_CHARS: usize = 64;
const MAX_SCRIPT_BYTES: usize = 1_024;
const MAX_REFERENCE_BYTES: usize = 128;
const SCHEMA_VERSION: u32 = 1;

/// One saved trigger.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerDefinition {
    pub schema_version: u32,
    /// Name of the file without its extension.
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// How several conditions combine.
    #[serde(default, skip_serializing_if = "Combine::is_all")]
    pub combine: Combine,
    pub rearm: Rearm,
    /// Only with [`Rearm::Holdoff`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdoff_ms: Option<u64>,
    pub pre_frames: usize,
    pub post_frames: usize,
    pub conditions: Vec<ConditionConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<ActionConfig>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Combine {
    #[default]
    All,
    Any,
}

impl Combine {
    fn is_all(&self) -> bool {
        *self == Self::All
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rearm {
    Once,
    Every,
    Holdoff,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConditionConfig {
    Frame(FrameMatch),
    Signal {
        signal: SignalReference,
        test: SignalTest,
        /// Physical value.
        value: f64,
    },
    /// A value from the measurement: an ECU variable, a computed signal or
    /// any other signal of the project.
    Value {
        signal: ComputedInput,
        test: SignalTest,
        /// Physical value.
        value: f64,
    },
    /// Time since the start of the measurement.
    AfterStart {
        ms: u64,
    },
    /// A number of matching frames within a time.
    Count {
        frame: FrameMatch,
        count: usize,
        window_ms: u64,
    },
    /// Error frames or changes of the error state of a CAN controller.
    Bus {
        event: BusEvent,
        /// Every channel if absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        /// Events needed.
        #[serde(default = "one", skip_serializing_if = "is_one")]
        count: usize,
        /// Time in which they occur; only with more than one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_ms: Option<u64>,
    },
}

const fn one() -> usize {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)] // The signature serde calls.
const fn is_one(count: &usize) -> bool {
    *count == 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusEvent {
    ErrorFrame,
    /// The controller entered this state.
    ErrorActive,
    ErrorWarning,
    ErrorPassive,
    BusOff,
}

/// Frames a condition matches; an absent field matches every frame.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_id: Option<u32>,
    /// Format of `can_id`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub extended: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data: Vec<u8>,
    /// Bits of `data` that count; all if empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mask: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Rx,
    Tx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalTest {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    /// The value passes the threshold upwards.
    Rising,
    /// The value passes the threshold downwards.
    Falling,
    /// The value passes the threshold in either direction.
    Crossing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionConfig {
    Bookmark { label: String },
    Notify { text: String },
    StartTx(JobReference),
    StopTx(JobReference),
    StartLogging,
    StopLogging,
    RunScript { script: String },
}

/// A row or sequence of an Interactive Generator of the project.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobReference {
    /// ID of the widget.
    pub widget: String,
    pub job: JobKind,
    /// ID of the row or sequence in the widget.
    pub id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Message,
    Sequence,
}

fn text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_TEXT_CHARS
        && !value.chars().any(char::is_control)
}

fn reference(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_REFERENCE_BYTES && !value.chars().any(char::is_control)
}

impl FrameMatch {
    fn is_valid(&self) -> bool {
        self.channel.as_deref().is_none_or(valid_channel_name)
            && self
                .can_id
                .map_or(!self.extended, |id| typed_id(id, self.extended).is_some())
            && self.data.len() <= canexus_core::trigger::MAX_DATA_MATCH_BYTES
            && (self.mask.is_empty() || self.mask.len() == self.data.len())
    }
}

impl ConditionConfig {
    fn is_valid(&self) -> bool {
        match self {
            Self::Frame(frame) => frame.is_valid(),
            Self::Signal { signal, value, .. } => signal.is_valid() && value.is_finite(),
            Self::Value { signal, value, .. } => signal.is_valid() && value.is_finite(),
            Self::AfterStart { ms } => *ms <= MAX_AFTER_START_MS,
            Self::Count {
                frame,
                count,
                window_ms,
            } => {
                frame.is_valid()
                    && (1..=canexus_core::trigger::MAX_COUNT).contains(count)
                    && (1..=MAX_WINDOW_MS).contains(window_ms)
            }
            Self::Bus {
                channel,
                count,
                window_ms,
                ..
            } => {
                channel.as_deref().is_none_or(valid_channel_name)
                    && match window_ms {
                        None => *count == 1,
                        Some(ms) => {
                            (2..=canexus_core::trigger::MAX_COUNT).contains(count)
                                && (1..=MAX_WINDOW_MS).contains(ms)
                        }
                    }
            }
        }
    }
}

impl TriggerDefinition {
    /// A trigger without conditions; it is not valid before it has one.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            id: id.into(),
            name: name.into(),
            enabled: true,
            combine: Combine::All,
            rearm: Rearm::Every,
            holdoff_ms: None,
            pre_frames: 0,
            post_frames: 0,
            conditions: Vec::new(),
            actions: Vec::new(),
        }
    }

    /// Reads the file of the trigger `id`.
    pub fn decode(id: &str, text: &str) -> Result<Self, String> {
        let text = text.trim_start_matches('\u{feff}');
        let value: Self = toml::from_str(text).map_err(|error| error.message().to_owned())?;
        if value.id != id {
            return Err("the ID differs from the file name".into());
        }
        value.validate()?;
        Ok(value)
    }

    /// The content of the file.
    pub fn table(&self) -> Result<toml::Table, String> {
        self.validate()?;
        toml::Table::try_from(self).map_err(|error| error.to_string())
    }

    /// Checks everything that does not depend on the rest of the project.
    pub fn validate(&self) -> Result<(), String> {
        let ensure = |valid: bool, problem: &str| valid.then_some(()).ok_or(problem.to_owned());
        ensure(
            self.schema_version == SCHEMA_VERSION,
            "unsupported schema version",
        )?;
        ensure(valid_page_name(&self.id), "invalid ID")?;
        ensure(text(&self.name), "invalid name")?;
        ensure(
            match self.rearm {
                Rearm::Holdoff => self
                    .holdoff_ms
                    .is_some_and(|ms| (1..=MAX_WINDOW_MS).contains(&ms)),
                Rearm::Once | Rearm::Every => self.holdoff_ms.is_none(),
            },
            "invalid holdoff",
        )?;
        ensure(
            self.pre_frames.max(self.post_frames) <= MAX_CAPTURE_FRAMES,
            "too many frames around the trigger",
        )?;
        ensure(
            (1..=MAX_CONDITIONS).contains(&self.conditions.len()),
            "expected 1 to 4 conditions",
        )?;
        for (index, condition) in self.conditions.iter().enumerate() {
            ensure(
                condition.is_valid(),
                &format!("invalid condition {}", index + 1),
            )?;
        }
        let mut tx = 0;
        for (index, action) in self.actions.iter().enumerate() {
            let valid = match action {
                ActionConfig::StartTx(job) | ActionConfig::StopTx(job) => {
                    tx += 1;
                    tx <= MAX_TX_ACTIONS && reference(&job.widget) && reference(&job.id)
                }
                single => {
                    // Every other action occurs once.
                    let kind = std::mem::discriminant(single);
                    let earlier = &self.actions[..index];
                    earlier.iter().all(|a| std::mem::discriminant(a) != kind)
                        && match single {
                            ActionConfig::Bookmark { label } => text(label),
                            ActionConfig::Notify { text: note } => text(note),
                            ActionConfig::RunScript { script } => {
                                !script.trim().is_empty() && script.len() <= MAX_SCRIPT_BYTES
                            }
                            _ => true,
                        }
                }
            };
            ensure(valid, &format!("invalid action {}", index + 1))?;
        }
        Ok(())
    }
}
