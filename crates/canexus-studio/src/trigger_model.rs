//! Toolkit-independent trigger form model of the desktop Trigger panel
//! (DEV-041, REQ-TX-011/012/013).
//!
//! A [`TriggerDraft`] holds the text and choices of the editor form and turns
//! them into a [`TriggerConfig`] with the typed [`TriggerBuilder`]. There is
//! no text syntax: the trigger expression language is an open decision, so
//! every condition is composed from form fields. Parsing never panics and
//! every failure is a message the form can show next to the control.

use std::{sync::Arc, time::Duration};

use canexus_core::{
    can::{bus_event::CanBusState, CanId},
    dbc::import::DbcMessage,
    event::{ChannelId, EventDirection},
    measurement::runtime::SeriesMeta,
    trigger::{
        BusCondition, BusEventMatch, CaptureConfig, CompareOp, Condition, DataMatch, EngineLimits,
        FrameCondition, IdMatch, RearmPolicy, ScriptId, SignalCondition, SignalTest, TriggerAction,
        TriggerBuilder, TriggerConfig, TriggerId, ValueCondition, MAX_COUNT, MAX_DATA_MATCH_BYTES,
    },
};
use canexus_project::{computed_definition::ComputedInput, trigger_definition};

use crate::{
    diagnostics::parse_hex_bytes, send_engine::RowId, trigger_actions::job_ref_of,
    trigger_host::LOGGING_TARGET,
};

/// Distinct project scripts a panel can reference in one desktop session.
pub const MAX_SCRIPT_REFERENCES: usize = 256;

/// Maps project script expressions (as listed in `canexus.toml`) to the
/// [`ScriptId`]s carried by trigger actions. An expression keeps its id for
/// the registry's lifetime, so a request in flight still names the same
/// script after the trigger was edited. Bounded by [`MAX_SCRIPT_REFERENCES`].
#[derive(Debug, Default)]
pub struct ScriptRegistry {
    expressions: std::cell::RefCell<Vec<String>>,
}

impl ScriptRegistry {
    /// The id of `expression`, assigning the next free one on first use.
    pub fn intern(&self, expression: &str) -> Result<ScriptId, String> {
        let mut expressions = self.expressions.borrow_mut();
        let index = match expressions.iter().position(|known| known == expression) {
            Some(index) => index,
            None => {
                if expressions.len() >= MAX_SCRIPT_REFERENCES {
                    return Err(format!(
                        "At most {MAX_SCRIPT_REFERENCES} distinct scripts per session"
                    ));
                }
                expressions.push(expression.to_owned());
                expressions.len() - 1
            }
        };
        u32::try_from(index)
            .map(ScriptId)
            .map_err(|_| "Script reference out of range".to_owned())
    }

    /// The expression an id was assigned to.
    #[must_use]
    pub fn expression(&self, id: ScriptId) -> Option<String> {
        let index = usize::try_from(id.0).ok()?;
        self.expressions.borrow().get(index).cloned()
    }
}

/// Largest number of conditions combined by one AND/OR (one level only).
pub const MAX_GROUP_LEAVES: usize = trigger_definition::MAX_CONDITIONS;
/// Smallest number of conditions of an AND/OR.
pub const MIN_GROUP_LEAVES: usize = 2;
/// Upper bound of pre- and post-trigger frame counts offered by the form.
///
/// Bounds the retained snapshot memory: the desktop keeps a few snapshots and
/// each holds at most `pre + post` frames.
pub const MAX_CAPTURE_FRAMES: usize = trigger_definition::MAX_CAPTURE_FRAMES;
/// Longest time, window and holdoff the form accepts (one hour).
pub const MAX_WINDOW_MS: u64 = trigger_definition::MAX_WINDOW_MS;
/// Longest "after start" delay (one day).
pub const MAX_AFTER_START_MS: u64 = trigger_definition::MAX_AFTER_START_MS;
/// Longest bookmark label and notification text, in characters. Four bytes
/// per character stay within the engine's 256 byte text bound.
pub const MAX_TEXT_CHARS: usize = trigger_definition::MAX_TEXT_CHARS;
/// Concurrently collecting snapshots per trigger.
pub const SNAPSHOT_PENDING: usize = 2;

/// Frames the engine may buffer across all of its triggers (a deleted
/// trigger frees its share).
#[must_use]
pub fn engine_buffer_limit() -> usize {
    EngineLimits::default().max_total_buffered_frames
}

/// Trigger slots of one engine (one per live trigger; deletions free theirs
/// and edits swap in place).
#[must_use]
pub fn engine_slot_limit() -> usize {
    EngineLimits::default().max_triggers
}

/// Worst-case buffered frames of a configuration, by the engine's formula:
/// `pre * (max_pending + 1) + post * max_pending`.
#[must_use]
pub fn buffer_bound(config: &TriggerConfig) -> usize {
    config.capture.map_or(0, |c| {
        c.pre_frames
            .saturating_mul(c.max_pending.saturating_add(1))
            .saturating_add(c.post_frames.saturating_mul(c.max_pending))
    })
}

/// Direction restriction of a frame condition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectionFilter {
    /// Received and transmitted frames.
    Any,
    /// Received frames only.
    Rx,
    /// Transmitted frames only.
    Tx,
}

impl DirectionFilter {
    /// Form label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "Rx or Tx",
            Self::Rx => "Rx only",
            Self::Tx => "Tx only",
        }
    }

    const fn direction(self) -> Option<EventDirection> {
        match self {
            Self::Any => None,
            Self::Rx => Some(EventDirection::Rx),
            Self::Tx => Some(EventDirection::Tx),
        }
    }
}

/// Fields of a frame condition (REQ-TX-011: channel, ID, optional data).
#[derive(Clone, Debug, PartialEq)]
pub struct FrameDraft {
    /// Channel to match, or any channel.
    pub channel: Option<u32>,
    /// Hexadecimal CAN ID; blank matches every identifier.
    pub id_text: String,
    /// The ID is a 29-bit extended identifier.
    pub extended: bool,
    /// Payload bytes to match; blank matches any payload.
    pub data_text: String,
    /// Bit mask per payload byte; blank compares every bit.
    pub mask_text: String,
    /// Direction restriction.
    pub direction: DirectionFilter,
}

impl Default for FrameDraft {
    fn default() -> Self {
        Self {
            channel: None,
            id_text: String::new(),
            extended: false,
            data_text: String::new(),
            mask_text: String::new(),
            direction: DirectionFilter::Any,
        }
    }
}

impl FrameDraft {
    /// The CAN ID, the data bytes and their mask.
    #[allow(clippy::type_complexity)] // Named by the callers.
    pub(crate) fn values(&self) -> Result<(Option<CanId>, Vec<u8>, Vec<u8>), String> {
        let id = parse_can_id(&self.id_text, self.extended)?;
        let data = parse_hex_bytes(&self.data_text).map_err(|error| error.to_string())?;
        if !data.is_empty() {
            if data.len() > MAX_DATA_MATCH_BYTES {
                return Err(format!(
                    "Data match is limited to {MAX_DATA_MATCH_BYTES} bytes"
                ));
            }
            let mask = if self.mask_text.trim().is_empty() {
                vec![0xFF; data.len()]
            } else {
                let mask = parse_hex_bytes(&self.mask_text).map_err(|error| error.to_string())?;
                if mask.len() != data.len() {
                    return Err("Mask must have as many bytes as the data match".to_owned());
                }
                mask
            };
            return Ok((id, data, mask));
        }
        if !self.mask_text.trim().is_empty() {
            return Err("A mask needs data bytes to apply to".to_owned());
        }
        Ok((id, data, Vec::new()))
    }

    fn condition(&self) -> Result<FrameCondition, String> {
        let (id, data, mask) = self.values()?;
        let mut frame = FrameCondition::any();
        if let Some(channel) = self.channel {
            frame = frame.on_channel(ChannelId::new(channel));
        }
        if let Some(id) = id {
            frame = frame.with_id(IdMatch::exact(id));
        }
        if !data.is_empty() {
            frame = frame.with_data(DataMatch::new(&data, &mask).map_err(|e| format!("{e:?}"))?);
        }
        if let Some(direction) = self.direction.direction() {
            frame = frame.with_direction(direction);
        }
        Ok(frame)
    }

    fn summary(&self) -> String {
        let mut text = format!("Frame {}", channel_text(self.channel));
        let id = self.id_text.trim();
        if !id.is_empty() {
            let digits = id.trim_start_matches("0x").trim_start_matches("0X");
            text.push_str(&format!(
                " ID 0x{}{}",
                digits.to_uppercase(),
                if self.extended { " (ext)" } else { "" }
            ));
        }
        let data = self.data_text.trim();
        if !data.is_empty() {
            text.push_str(&format!(" data {data}"));
        }
        text
    }
}

/// Kind of a signal test.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalTestKind {
    /// Level: compare the latest decoded value.
    Compare,
    /// Event: rising through a threshold.
    Rising,
    /// Event: falling through a threshold.
    Falling,
    /// Event: crossing a threshold in either direction.
    Crossing,
}

impl SignalTestKind {
    /// All kinds, in form order.
    pub const ALL: [Self; 4] = [Self::Compare, Self::Rising, Self::Falling, Self::Crossing];

    /// Form label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Compare => "Compare",
            Self::Rising => "Rising through",
            Self::Falling => "Falling through",
            Self::Crossing => "Crossing",
        }
    }
}

/// Comparison operators in form order.
pub const COMPARE_OPS: [(CompareOp, &str); 6] = [
    (CompareOp::Eq, "=="),
    (CompareOp::Ne, "!="),
    (CompareOp::Lt, "<"),
    (CompareOp::Le, "<="),
    (CompareOp::Gt, ">"),
    (CompareOp::Ge, ">="),
];

/// How a signal or value is compared, as the form holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct TestDraft {
    /// Test kind.
    pub kind: SignalTestKind,
    /// Operator of [`SignalTestKind::Compare`].
    pub op: CompareOp,
    /// Threshold or comparison value, physical units.
    pub value_text: String,
}

impl Default for TestDraft {
    fn default() -> Self {
        Self {
            kind: SignalTestKind::Compare,
            op: CompareOp::Gt,
            value_text: "0".to_owned(),
        }
    }
}

impl TestDraft {
    /// Threshold or comparison value.
    pub(crate) fn value(&self) -> Result<f64, String> {
        parse_finite(&self.value_text)
    }

    fn build(&self) -> Result<SignalTest, String> {
        let value = self.value()?;
        Ok(match self.kind {
            SignalTestKind::Compare => SignalTest::Compare(self.op, value),
            SignalTestKind::Rising => SignalTest::Rising(value),
            SignalTestKind::Falling => SignalTest::Falling(value),
            SignalTestKind::Crossing => SignalTest::Crossing(value),
        })
    }

    fn summary(&self, name: &str) -> String {
        let op = COMPARE_OPS
            .iter()
            .find(|(op, _)| *op == self.op)
            .map_or("?", |(_, text)| *text);
        let value = self.value_text.trim();
        match self.kind {
            SignalTestKind::Compare => format!("{name} {op} {value}"),
            other => format!("{name} {} {value}", other.label().to_lowercase()),
        }
    }
}

/// The DBC message a signal condition decodes.
#[derive(Clone, Debug, PartialEq)]
pub struct SignalSource {
    /// Label of the DBC the message came from.
    pub dbc_label: String,
    /// Identifiers of the frames the message describes.
    pub id: IdMatch,
    /// Imported message definition.
    pub message: Arc<DbcMessage>,
}

/// Fields of a signal condition on a loaded DBC (REQ-TX-011).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SignalDraft {
    /// Chosen message, or `None` until one is picked.
    pub source: Option<SignalSource>,
    /// Chosen signal name.
    pub signal: String,
    /// Channel carrying the message.
    pub channel: u32,
    /// The comparison.
    pub test: TestDraft,
}

impl SignalDraft {
    fn condition(&self) -> Result<Condition, String> {
        let source = self
            .source
            .as_ref()
            .ok_or("Choose a DBC message (load a DBC in the Signals panel first)")?;
        if self.signal.is_empty() {
            return Err("Choose a signal".to_owned());
        }
        SignalCondition::new_shared(
            ChannelId::new(self.channel),
            source.id,
            Arc::clone(&source.message),
            &self.signal,
            self.test.build()?,
        )
        .map(Condition::signal)
        .map_err(|error| format!("{error:?}"))
    }

    fn summary(&self) -> String {
        self.test.summary(&match &self.source {
            Some(source) => format!("{}.{}", source.message.name, self.signal),
            None => "signal (none chosen)".to_owned(),
        })
    }
}

/// A signal of the project whose values the measurement decodes.
#[derive(Clone, Debug, PartialEq)]
pub struct ValueSignal {
    /// The signal as the project saves it.
    pub input: ComputedInput,
    /// Name for the user.
    pub name: String,
    /// The signal in the store.
    pub meta: SeriesMeta,
}

/// Fields of a condition on a measured value (REQ-TX-011).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ValueDraft {
    /// Chosen signal, or `None` until one is picked.
    pub signal: Option<Box<ValueSignal>>,
    /// The comparison.
    pub test: TestDraft,
}

impl ValueDraft {
    fn condition(&self) -> Result<Condition, String> {
        let signal = self.signal.as_ref().ok_or("Choose a signal")?;
        ValueCondition::new(signal.meta.clone(), self.test.build()?)
            .map(Condition::value)
            .map_err(|error| format!("{error:?}"))
    }

    pub(crate) fn summary(&self) -> String {
        let signal = self.signal.as_ref();
        let name = signal.map_or("signal (none chosen)", |signal| &signal.name);
        let text = self.test.summary(name);
        match signal.map_or("", |signal| signal.meta.unit.as_str()) {
            "" => text,
            unit => format!("{text} {unit}"),
        }
    }
}

/// Bus events in form order, with their labels.
pub const BUS_EVENTS: [(BusEventMatch, &str); 5] = [
    (BusEventMatch::ErrorFrame, "Error frame"),
    (
        BusEventMatch::State(CanBusState::ErrorWarning),
        "Error warning",
    ),
    (
        BusEventMatch::State(CanBusState::ErrorPassive),
        "Error passive",
    ),
    (BusEventMatch::State(CanBusState::BusOff), "Bus-off"),
    (
        BusEventMatch::State(CanBusState::ErrorActive),
        "Error active again",
    ),
];

/// Fields of a bus event condition (REQ-TX-011).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BusDraft {
    /// The event.
    pub event: BusEventMatch,
    /// Channel to match, or any channel.
    pub channel: Option<u32>,
    /// Events needed.
    pub n: usize,
    /// Window for more than one event, in milliseconds.
    pub window_ms: u64,
}

impl Default for BusDraft {
    fn default() -> Self {
        Self {
            event: BusEventMatch::ErrorFrame,
            channel: None,
            n: 1,
            window_ms: 1_000,
        }
    }
}

impl BusDraft {
    fn condition(self) -> Result<Condition, String> {
        let mut bus = BusCondition::new(self.event);
        if let Some(channel) = self.channel {
            bus = bus.on_channel(ChannelId::new(channel));
        }
        if self.n == 1 {
            return Ok(Condition::bus(bus));
        }
        counted(Condition::bus(bus), self.n, self.window_ms)
    }

    fn summary(self) -> String {
        let event = BUS_EVENTS
            .iter()
            .find(|(event, _)| *event == self.event)
            .map_or("Bus event", |(_, label)| *label);
        let text = format!("{event} {}", channel_text(self.channel));
        if self.n == 1 {
            text
        } else {
            format!("{} x [{text}] within {} ms", self.n, self.window_ms)
        }
    }
}

fn counted(condition: Condition, n: usize, window_ms: u64) -> Result<Condition, String> {
    if !(1..=MAX_COUNT).contains(&n) {
        return Err(format!("Count must be 1 to {MAX_COUNT}"));
    }
    if !(1..=MAX_WINDOW_MS).contains(&window_ms) {
        return Err(format!("Window must be 1 to {MAX_WINDOW_MS} ms"));
    }
    let window = Duration::from_millis(window_ms);
    Ok(Condition::count(condition, n, window))
}

fn channel_text(channel: Option<u32>) -> String {
    channel.map_or_else(
        || "any channel".to_owned(),
        |channel| format!("CAN {}", u64::from(channel) + 1),
    )
}

/// Kinds of conditions the form offers, used to switch a leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeafKind {
    /// A matching frame.
    Frame,
    /// A DBC signal.
    Signal,
    /// An ECU variable, computed signal or other measured value.
    Value,
    /// A time after capture start.
    AfterStart,
    /// N matching frames inside a window.
    Count,
    /// An error frame or a controller state change.
    Bus,
}

impl LeafKind {
    /// All kinds, in form order.
    pub const ALL: [Self; 6] = [
        Self::Frame,
        Self::Signal,
        Self::Value,
        Self::Bus,
        Self::AfterStart,
        Self::Count,
    ];

    /// Form label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Frame => "Frame",
            Self::Signal => "Signal (DBC)",
            Self::Value => "Measured value",
            Self::AfterStart => "Time after start",
            Self::Count => "Count in window",
            Self::Bus => "Bus error",
        }
    }
}

/// One condition of the form.
#[derive(Clone, Debug, PartialEq)]
pub enum LeafDraft {
    /// A matching frame.
    Frame(FrameDraft),
    /// A DBC signal.
    Signal(SignalDraft),
    /// A measured value.
    Value(ValueDraft),
    /// Level: the given time passed since capture start.
    AfterStart {
        /// Delay in milliseconds.
        ms: u64,
    },
    /// Event: `n` matching frames within `window_ms`.
    Count {
        /// Frames to count.
        frame: FrameDraft,
        /// Matches needed.
        n: usize,
        /// Window in milliseconds.
        window_ms: u64,
    },
    /// Event: an error frame or a controller state change.
    Bus(BusDraft),
}

impl LeafDraft {
    /// A default leaf of the given kind.
    #[must_use]
    pub fn new(kind: LeafKind) -> Self {
        match kind {
            LeafKind::Frame => Self::Frame(FrameDraft::default()),
            LeafKind::Signal => Self::Signal(SignalDraft::default()),
            LeafKind::Value => Self::Value(ValueDraft::default()),
            LeafKind::AfterStart => Self::AfterStart { ms: 1_000 },
            LeafKind::Count => Self::Count {
                frame: FrameDraft::default(),
                n: 3,
                window_ms: 1_000,
            },
            LeafKind::Bus => Self::Bus(BusDraft::default()),
        }
    }

    /// Kind of this leaf.
    #[must_use]
    pub const fn kind(&self) -> LeafKind {
        match self {
            Self::Frame(_) => LeafKind::Frame,
            Self::Signal(_) => LeafKind::Signal,
            Self::Value(_) => LeafKind::Value,
            Self::AfterStart { .. } => LeafKind::AfterStart,
            Self::Count { .. } => LeafKind::Count,
            Self::Bus(_) => LeafKind::Bus,
        }
    }

    /// Whether the leaf is an instantaneous event rather than a level. Two
    /// events never coincide, so an AND may hold at most one.
    #[must_use]
    pub fn is_event(&self) -> bool {
        match self {
            Self::Frame(_) | Self::Count { .. } | Self::Bus(_) => true,
            Self::Signal(SignalDraft { test, .. }) | Self::Value(ValueDraft { test, .. }) => {
                test.kind != SignalTestKind::Compare
            }
            Self::AfterStart { .. } => false,
        }
    }

    /// Builds the typed core condition, or the first validation error.
    pub(crate) fn condition(&self) -> Result<Condition, String> {
        match self {
            Self::Frame(frame) => Ok(Condition::frame(frame.condition()?)),
            Self::Signal(signal) => signal.condition(),
            Self::Value(value) => value.condition(),
            Self::AfterStart { ms } => {
                if *ms > MAX_AFTER_START_MS {
                    return Err(format!(
                        "Time after start must not exceed {MAX_AFTER_START_MS} ms"
                    ));
                }
                Ok(Condition::after_start(Duration::from_millis(*ms)))
            }
            Self::Count {
                frame,
                n,
                window_ms,
            } => counted(Condition::frame(frame.condition()?), *n, *window_ms),
            Self::Bus(bus) => bus.condition(),
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::Frame(frame) => frame.summary(),
            Self::Signal(signal) => signal.summary(),
            Self::Value(value) => value.summary(),
            Self::AfterStart { ms } => format!("{ms} ms after start"),
            Self::Count {
                frame,
                n,
                window_ms,
            } => format!("{n} x [{}] within {window_ms} ms", frame.summary()),
            Self::Bus(bus) => bus.summary(),
        }
    }
}

/// How the conditions of a trigger combine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Combine {
    /// One condition.
    Single,
    /// All of 2 to 4 conditions hold.
    And,
    /// Any of 2 to 4 conditions.
    Or,
}

impl Combine {
    /// All modes, in form order.
    pub const ALL: [Self; 3] = [Self::Single, Self::And, Self::Or];

    /// Form label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Single => "Single condition",
            Self::And => "All of (AND)",
            Self::Or => "Any of (OR)",
        }
    }
}

/// Re-arm choice of the form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RearmKind {
    /// Fire once until re-armed.
    Once,
    /// Fire on every edge.
    Every,
    /// Fire at most once per holdoff time.
    Holdoff,
}

impl RearmKind {
    /// All kinds, in form order.
    pub const ALL: [Self; 3] = [Self::Once, Self::Every, Self::Holdoff];

    /// Form label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Once => "Once",
            Self::Every => "Every",
            Self::Holdoff => "Holdoff",
        }
    }
}

/// Most TX actions (Start/Stop of a Send row) one trigger may carry.
pub const MAX_TX_ACTIONS: usize = trigger_definition::MAX_TX_ACTIONS;

/// A StartTx or StopTx action on a row of the Send panel or of an Interactive
/// Generator.
///
/// The row is referenced by the number its host assigned, which is the
/// [`TxJobRef`] the engine carries (see
/// [`crate::send_engine::FIRST_GENERATOR_ROW`]). Starting is refused at run time unless transmission is armed
/// in the session (DEV-DEC-016); stopping is never gated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxActionDraft {
    /// Start (`true`) or stop (`false`) the row's job.
    pub start: bool,
    /// Row to start or stop; must be chosen before the trigger can be applied.
    pub row: Option<RowId>,
}

/// The editable definition of one trigger.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerDraft {
    /// Display name.
    pub name: String,
    /// How the leaves combine.
    pub combine: Combine,
    /// Conditions: exactly one for [`Combine::Single`], 2 to 4 otherwise.
    pub leaves: Vec<LeafDraft>,
    /// Re-arm policy.
    pub rearm: RearmKind,
    /// Holdoff in milliseconds for [`RearmKind::Holdoff`].
    pub holdoff_ms: u64,
    /// Frames kept before the trigger frame.
    pub pre_frames: usize,
    /// Frames collected after the trigger frame.
    pub post_frames: usize,
    /// Emit a bookmark on each firing.
    pub bookmark: bool,
    /// Bookmark label.
    pub bookmark_label: String,
    /// Emit a notification on each firing.
    pub notify: bool,
    /// Notification text.
    pub notify_text: String,
    /// Start/Stop TX actions on Send rows, at most [`MAX_TX_ACTIONS`].
    pub tx_actions: Vec<TxActionDraft>,
    /// Start the recorder on each firing (ignored if already recording).
    pub start_logging: bool,
    /// Stop the recorder on each firing (ignored if not recording).
    pub stop_logging: bool,
    /// Project script (its `canexus.toml` expression) to start on each
    /// firing; the Script Manager's gates still apply.
    pub run_script: Option<String>,
}

impl TriggerDraft {
    /// A new trigger with a frame condition, firing on every match with a
    /// bookmark and a small pre/post capture.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            bookmark_label: name.clone(),
            name,
            combine: Combine::Single,
            leaves: vec![LeafDraft::new(LeafKind::Frame)],
            rearm: RearmKind::Every,
            holdoff_ms: 1_000,
            pre_frames: 5,
            post_frames: 5,
            bookmark: true,
            notify: false,
            notify_text: "Trigger fired".to_owned(),
            tx_actions: Vec::new(),
            start_logging: false,
            stop_logging: false,
            run_script: None,
        }
    }

    /// Changes the combination, keeping the leaves within its bounds.
    pub fn set_combine(&mut self, combine: Combine) {
        self.combine = combine;
        match combine {
            Combine::Single => self.leaves.truncate(1),
            Combine::And | Combine::Or => {
                while self.leaves.len() < MIN_GROUP_LEAVES {
                    self.leaves.push(LeafDraft::new(LeafKind::AfterStart));
                }
            }
        }
    }

    /// Adds a condition to an AND/OR group; false at the bound.
    pub fn add_leaf(&mut self) -> bool {
        if self.combine == Combine::Single || self.leaves.len() >= MAX_GROUP_LEAVES {
            return false;
        }
        self.leaves.push(LeafDraft::new(LeafKind::AfterStart));
        true
    }

    /// Removes a condition of an AND/OR group; false at the bound.
    pub fn remove_leaf(&mut self, index: usize) -> bool {
        if self.combine == Combine::Single
            || self.leaves.len() <= MIN_GROUP_LEAVES
            || index >= self.leaves.len()
        {
            return false;
        }
        self.leaves.remove(index);
        true
    }

    /// One-line description of the condition for the trigger list.
    #[must_use]
    pub fn condition_summary(&self) -> String {
        let parts: Vec<String> = self.leaves.iter().map(LeafDraft::summary).collect();
        match self.combine {
            Combine::Single => parts.join(""),
            Combine::And => format!("ALL OF ({})", parts.join(" AND ")),
            Combine::Or => format!("ANY OF ({})", parts.join(" OR ")),
        }
    }

    /// Validates the form and builds the typed trigger with the builder,
    /// using a private script registry (script ids are then only meaningful
    /// within this call; see [`Self::build_with`]).
    ///
    /// The engine validates once more when the trigger is added.
    #[cfg(test)]
    pub fn build(&self, id: TriggerId) -> Result<TriggerConfig, String> {
        self.build_with(id, &ScriptRegistry::default())
    }

    /// Validates the form and builds the typed trigger, resolving a script
    /// action through `scripts`.
    pub fn build_with(
        &self,
        id: TriggerId,
        scripts: &ScriptRegistry,
    ) -> Result<TriggerConfig, String> {
        let expected = match self.combine {
            Combine::Single => 1..=1,
            Combine::And | Combine::Or => MIN_GROUP_LEAVES..=MAX_GROUP_LEAVES,
        };
        if !expected.contains(&self.leaves.len()) {
            return Err(format!(
                "{} needs {} to {} conditions",
                self.combine.label(),
                expected.start(),
                expected.end()
            ));
        }
        if self.name.trim().is_empty() {
            return Err("Enter a name".to_owned());
        }
        bounded_text(&self.name, "")?;
        let conditions = self
            .leaves
            .iter()
            .enumerate()
            .map(|(index, leaf)| {
                leaf.condition()
                    .map_err(|error| format!("Condition {}: {error}", index + 1))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let condition = match self.combine {
            Combine::Single => conditions.into_iter().next().ok_or("No condition")?,
            Combine::And => {
                if self.leaves.iter().filter(|leaf| leaf.is_event()).count() > 1 {
                    return Err(
                        "AND allows at most one event condition (frame, count, rising/falling/\
                         crossing): two events never coincide. Use level conditions (signal \
                         compare, time after start) for the others, or OR."
                            .to_owned(),
                    );
                }
                Condition::and(conditions)
            }
            Combine::Or => Condition::or(conditions),
        };
        let rearm = match self.rearm {
            RearmKind::Once => RearmPolicy::Once,
            RearmKind::Every => RearmPolicy::Every,
            RearmKind::Holdoff => {
                if !(1..=MAX_WINDOW_MS).contains(&self.holdoff_ms) {
                    return Err(format!("Holdoff must be 1 to {MAX_WINDOW_MS} ms"));
                }
                RearmPolicy::Holdoff(Duration::from_millis(self.holdoff_ms))
            }
        };
        let mut builder = TriggerBuilder::new(id, condition).rearm(rearm);
        if self.pre_frames > MAX_CAPTURE_FRAMES || self.post_frames > MAX_CAPTURE_FRAMES {
            return Err(format!(
                "Pre and post frames are limited to {MAX_CAPTURE_FRAMES}"
            ));
        }
        if self.pre_frames > 0 || self.post_frames > 0 {
            builder = builder.capture(
                CaptureConfig::new(self.pre_frames, self.post_frames)
                    .with_max_pending(SNAPSHOT_PENDING),
            );
        }
        if self.bookmark {
            builder = builder.action(TriggerAction::bookmark(bounded_text(
                &self.bookmark_label,
                &self.name,
            )?));
        }
        if self.notify {
            builder = builder.action(TriggerAction::notify(bounded_text(
                &self.notify_text,
                &self.name,
            )?));
        }
        if self.tx_actions.len() > MAX_TX_ACTIONS {
            return Err(format!("At most {MAX_TX_ACTIONS} TX actions per trigger"));
        }
        for action in &self.tx_actions {
            let row = action.row.ok_or("Choose a row for each TX action")?;
            let job = job_ref_of(row).ok_or("The row reference is out of range")?;
            builder = builder.action(if action.start {
                TriggerAction::start_tx(job)
            } else {
                TriggerAction::StopTx { job }
            });
        }
        if self.start_logging {
            builder = builder.action(TriggerAction::StartLogging {
                target: LOGGING_TARGET,
            });
        }
        if self.stop_logging {
            builder = builder.action(TriggerAction::StopLogging {
                target: LOGGING_TARGET,
            });
        }
        if let Some(expression) = &self.run_script {
            if expression.trim().is_empty() {
                return Err("Choose a project script for the script action".to_owned());
            }
            builder = builder.action(TriggerAction::invoke_script(scripts.intern(expression)?));
        }
        Ok(builder.build())
    }
}

/// Trims text, falls back to `fallback` when blank and enforces the bound.
pub(crate) fn bounded_text(text: &str, fallback: &str) -> Result<String, String> {
    let text = text.trim();
    let text = if text.is_empty() {
        fallback.trim()
    } else {
        text
    };
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("Text is limited to {MAX_TEXT_CHARS} characters"));
    }
    Ok(text.to_owned())
}

fn parse_finite(text: &str) -> Result<f64, String> {
    let value = text
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("\"{}\" is not a number", text.trim()))?;
    if value.is_finite() {
        Ok(value)
    } else {
        Err("Value must be finite".to_owned())
    }
}

/// Parses an optional hexadecimal CAN ID; blank is `None`.
fn parse_can_id(text: &str, extended: bool) -> Result<Option<CanId>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if digits.is_empty() || digits.len() > 8 {
        return Err("CAN ID must be 1 to 8 hexadecimal digits".to_owned());
    }
    let value = u32::from_str_radix(digits, 16)
        .map_err(|_| format!("\"{text}\" is not a hexadecimal CAN ID"))?;
    if extended {
        CanId::extended(value)
            .map(Some)
            .ok_or_else(|| "Extended CAN ID exceeds 1FFFFFFF".to_owned())
    } else {
        u16::try_from(value)
            .ok()
            .and_then(CanId::standard)
            .map(Some)
            .ok_or_else(|| "Standard CAN ID exceeds 7FF; enable Extended".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::trigger::TriggerEngine;

    fn frame_leaf(id: &str) -> LeafDraft {
        LeafDraft::Frame(FrameDraft {
            id_text: id.to_owned(),
            ..FrameDraft::default()
        })
    }

    #[test]
    fn default_draft_builds_with_bookmark_and_capture() {
        let draft = TriggerDraft::new("T1");
        let config = draft.build(TriggerId(1)).unwrap();
        assert_eq!(config.rearm, RearmPolicy::Every);
        assert_eq!(config.actions, vec![TriggerAction::bookmark("T1")]);
        assert_eq!(config.capture.unwrap().pre_frames, 5);
        let mut engine = TriggerEngine::new(Default::default());
        engine.add(config).unwrap();
    }

    #[test]
    fn bus_events_are_counted_only_if_asked_for() {
        let bus = |n, window_ms| {
            LeafDraft::Bus(BusDraft {
                channel: Some(0),
                n,
                window_ms,
                ..BusDraft::default()
            })
        };
        let single = bus(1, 0);
        assert!(matches!(single.condition(), Ok(Condition::Bus(_))));
        assert_eq!(single.summary(), "Error frame CAN 1");
        let burst = bus(5, 100);
        assert!(matches!(burst.condition(), Ok(Condition::Count { .. })));
        assert_eq!(burst.summary(), "5 x [Error frame CAN 1] within 100 ms");
        assert!(bus(0, 100).condition().is_err() && bus(2, 0).condition().is_err());
        // Two events never happen at once, so AND refuses them.
        let mut draft = TriggerDraft::new("T");
        draft.set_combine(Combine::And);
        draft.leaves = vec![single, frame_leaf("123")];
        assert!(draft.build(TriggerId(1)).is_err());
        draft.set_combine(Combine::Or);
        assert!(draft.build(TriggerId(1)).is_ok());
    }

    #[test]
    fn frame_fields_are_validated_without_panicking() {
        let mut draft = TriggerDraft::new("T");
        for (id, ext, ok) in [
            ("123", false, true),
            ("0x7FF", false, true),
            ("800", false, false),
            ("1FFFFFFF", true, true),
            ("20000000", true, false),
            ("zz", false, false),
            ("123456789", true, false),
            ("", false, true),
        ] {
            draft.leaves = vec![LeafDraft::Frame(FrameDraft {
                id_text: id.to_owned(),
                extended: ext,
                ..FrameDraft::default()
            })];
            assert_eq!(draft.build(TriggerId(1)).is_ok(), ok, "{id} ext={ext}");
        }
        let mut frame = FrameDraft {
            data_text: "12 34".to_owned(),
            mask_text: "FF".to_owned(),
            ..FrameDraft::default()
        };
        assert!(frame.condition().is_err());
        frame.mask_text = "FF 0F".to_owned();
        assert!(frame.condition().is_ok());
        frame.data_text.clear();
        assert!(frame.condition().is_err());
        frame.data_text = "ab".repeat(65);
        frame.mask_text.clear();
        assert!(frame.condition().is_err());
    }

    #[test]
    fn groups_enforce_bounds_and_at_most_one_event_under_and() {
        let mut draft = TriggerDraft::new("T");
        draft.set_combine(Combine::And);
        assert_eq!(draft.leaves.len(), 2);
        draft.leaves = vec![frame_leaf("123"), frame_leaf("124")];
        let error = draft.build(TriggerId(1)).unwrap_err();
        assert!(error.contains("at most one event"), "{error}");
        draft.leaves = vec![frame_leaf("123"), LeafDraft::new(LeafKind::AfterStart)];
        assert!(draft.build(TriggerId(1)).is_ok());
        draft.set_combine(Combine::Or);
        draft.leaves = vec![frame_leaf("123"), frame_leaf("124")];
        assert!(draft.build(TriggerId(1)).is_ok());
        while draft.add_leaf() {}
        assert_eq!(draft.leaves.len(), MAX_GROUP_LEAVES);
        draft.leaves.push(frame_leaf("1"));
        assert!(draft.build(TriggerId(1)).is_err());
        draft.leaves.pop();
        assert!(draft.remove_leaf(0) && draft.remove_leaf(0));
        assert!(!draft.remove_leaf(0), "an OR keeps two conditions");
        draft.set_combine(Combine::Single);
        assert_eq!(draft.leaves.len(), 1);
    }

    #[test]
    fn time_count_and_rearm_fields_are_bounded() {
        let mut draft = TriggerDraft::new("T");
        draft.leaves = vec![LeafDraft::AfterStart {
            ms: MAX_AFTER_START_MS + 1,
        }];
        assert!(draft.build(TriggerId(1)).is_err());
        draft.leaves = vec![LeafDraft::Count {
            frame: FrameDraft::default(),
            n: MAX_COUNT + 1,
            window_ms: 10,
        }];
        assert!(draft.build(TriggerId(1)).is_err());
        draft.leaves = vec![LeafDraft::Count {
            frame: FrameDraft::default(),
            n: 2,
            window_ms: 0,
        }];
        assert!(draft.build(TriggerId(1)).is_err());
        draft.leaves = vec![LeafDraft::new(LeafKind::Count)];
        assert!(draft.build(TriggerId(1)).is_ok());
        draft.rearm = RearmKind::Holdoff;
        draft.holdoff_ms = 0;
        assert!(draft.build(TriggerId(1)).is_err());
        draft.holdoff_ms = 250;
        assert_eq!(
            draft.build(TriggerId(1)).unwrap().rearm,
            RearmPolicy::Holdoff(Duration::from_millis(250))
        );
        draft.pre_frames = MAX_CAPTURE_FRAMES + 1;
        assert!(draft.build(TriggerId(1)).is_err());
        draft.pre_frames = 0;
        draft.post_frames = 0;
        assert!(draft.build(TriggerId(1)).unwrap().capture.is_none());
        draft.notify = true;
        draft.notify_text = "x".repeat(MAX_TEXT_CHARS + 1);
        assert!(draft.build(TriggerId(1)).is_err());
    }

    #[test]
    fn signal_conditions_resolve_against_the_demo_dbc() {
        let entry = crate::dbc_library::import_text(
            canexus_core::dbc::DbcSourceId::new(1),
            "demo".to_owned(),
            None,
            crate::dbc_library::DEMO_DBC,
            false,
        )
        .unwrap();
        let message = entry.messages.first().expect("demo message").clone();
        let signal = message
            .message
            .signals
            .first()
            .expect("signal")
            .name
            .clone();
        let mut draft = TriggerDraft::new("S");
        let mut leaf = SignalDraft {
            source: Some(SignalSource {
                dbc_label: "demo".to_owned(),
                id: entry.id_match(&message),
                message: Arc::clone(&message.message),
            }),
            signal,
            ..SignalDraft::default()
        };
        draft.leaves = vec![LeafDraft::Signal(leaf.clone())];
        assert!(draft.build(TriggerId(1)).is_ok());
        assert!(!draft.leaves[0].is_event());
        leaf.test.kind = SignalTestKind::Crossing;
        assert!(LeafDraft::Signal(leaf.clone()).is_event());
        leaf.test.value_text = "nan".to_owned();
        draft.leaves = vec![LeafDraft::Signal(leaf.clone())];
        assert!(draft.build(TriggerId(1)).is_err());
        leaf.test.value_text = "abc".to_owned();
        draft.leaves = vec![LeafDraft::Signal(leaf.clone())];
        assert!(draft.build(TriggerId(1)).is_err());
        draft.leaves = vec![LeafDraft::Signal(SignalDraft::default())];
        assert!(draft.build(TriggerId(1)).is_err());
    }

    #[test]
    fn buffer_bound_follows_the_engine_formula_and_the_default_fits_many_triggers() {
        let mut draft = TriggerDraft::new("T");
        draft.pre_frames = MAX_CAPTURE_FRAMES;
        draft.post_frames = MAX_CAPTURE_FRAMES;
        let bound = buffer_bound(&draft.build(TriggerId(1)).unwrap());
        assert_eq!(bound, 1_000 * 3 + 1_000 * 2);
        assert!(engine_buffer_limit() / bound >= 50);
        let mut engine = TriggerEngine::new(Default::default());
        for id in 0..50 {
            engine.add(draft.build(TriggerId(id)).unwrap()).unwrap();
        }
    }

    #[test]
    fn summary_describes_the_condition() {
        let mut draft = TriggerDraft::new("T");
        draft.leaves = vec![frame_leaf("0x123")];
        assert_eq!(draft.condition_summary(), "Frame any channel ID 0x123");
        if let LeafDraft::Frame(frame) = &mut draft.leaves[0] {
            frame.channel = Some(0);
        }
        assert_eq!(draft.condition_summary(), "Frame CAN 1 ID 0x123");
        draft.set_combine(Combine::Or);
        draft.leaves = vec![frame_leaf("1"), LeafDraft::AfterStart { ms: 50 }];
        assert_eq!(
            draft.condition_summary(),
            "ANY OF (Frame any channel ID 0x1 OR 50 ms after start)"
        );
    }

    #[test]
    fn script_action_resolves_through_the_registry() {
        let registry = ScriptRegistry::default();
        let mut draft = TriggerDraft::new("T");
        draft.run_script = Some("scripts/b.py".to_owned());
        registry.intern("scripts/a.py").unwrap();
        let config = draft.build_with(TriggerId(1), &registry).unwrap();
        assert!(config
            .actions
            .contains(&TriggerAction::invoke_script(ScriptId(1))));
        assert_eq!(
            registry.expression(ScriptId(1)).as_deref(),
            Some("scripts/b.py")
        );
        // Building again keeps the id; unknown ids resolve to nothing.
        draft.build_with(TriggerId(2), &registry).unwrap();
        assert_eq!(registry.intern("scripts/b.py"), Ok(ScriptId(1)));
        assert_eq!(registry.expression(ScriptId(9)), None);
        draft.run_script = Some("  ".to_owned());
        assert!(draft.build_with(TriggerId(3), &registry).is_err());
    }

    #[test]
    fn script_registry_is_bounded() {
        let registry = ScriptRegistry::default();
        for index in 0..MAX_SCRIPT_REFERENCES {
            registry.intern(&format!("s{index}.py")).unwrap();
        }
        assert!(registry.intern("one-more.py").is_err());
        assert_eq!(registry.intern("s0.py"), Ok(ScriptId(0)));
    }

    #[test]
    fn tx_and_logging_actions_build_typed_actions_and_need_a_row() {
        use canexus_core::trigger::TxJobRef;
        let mut draft = TriggerDraft::new("T");
        draft.start_logging = true;
        draft.stop_logging = true;
        draft.tx_actions = vec![
            TxActionDraft {
                start: true,
                row: Some(3),
            },
            TxActionDraft {
                start: false,
                row: Some(4),
            },
        ];
        let config = draft.build(TriggerId(1)).unwrap();
        assert!(config
            .actions
            .contains(&TriggerAction::start_tx(TxJobRef(3))));
        assert!(config
            .actions
            .contains(&TriggerAction::StopTx { job: TxJobRef(4) }));
        assert!(config
            .actions
            .iter()
            .any(|a| matches!(a, TriggerAction::StartLogging { .. })));
        assert!(config
            .actions
            .iter()
            .any(|a| matches!(a, TriggerAction::StopLogging { .. })));
        draft.tx_actions[0].row = None;
        assert!(draft.build(TriggerId(1)).is_err());
        draft.tx_actions[0].row = Some(u64::from(u32::MAX) + 1);
        assert!(draft.build(TriggerId(1)).is_err());
        draft.tx_actions = vec![
            TxActionDraft {
                start: false,
                row: Some(1)
            };
            MAX_TX_ACTIONS + 1
        ];
        assert!(draft.build(TriggerId(1)).is_err());
    }
}
