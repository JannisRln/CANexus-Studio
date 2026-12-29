//! Typed trigger condition tree and its validation (REQ-TX-011).
//!
//! There is deliberately no text syntax: the expression syntax is an open
//! decision. Conditions are built from Rust values and validated against
//! [`EngineLimits`](super::EngineLimits) when added to the engine.
//!
//! # Evaluation model
//!
//! Every node yields a *level* (boolean state) and a *pulse* (an event
//! instance occurring in this evaluation). Frame matches, bus events, signal
//! edges, periodic ticks and counts are pulses; time thresholds, signal comparisons
//! and `Within` are levels. A trigger fires on a pulse of the root, or on a
//! false-to-true level transition of the root.

use std::{sync::Arc, time::Duration};

use super::TriggerError;
use crate::{
    can::{
        bus_event::{CanBusEvent, CanBusState},
        CanId, MAX_EXTENDED_ID, MAX_STANDARD_ID,
    },
    dbc::{
        import::{DbcMessage, DbcSignal},
        signal::DbcValueType,
    },
    event::{ChannelId, EventDirection, Observed},
    measurement::runtime::SeriesMeta,
};

/// Maximum data bytes a frame condition can match.
pub const MAX_DATA_MATCH_BYTES: usize = 64;
/// Maximum occurrences of a count condition.
pub const MAX_COUNT: usize = 256;

/// Arbitration-ID matcher: exact numeric match under a mask, with the
/// standard/extended format always matching exactly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IdMatch {
    pub(crate) id: CanId,
    pub(crate) mask: u32,
}

impl IdMatch {
    /// Matches exactly one identifier (including its format).
    #[must_use]
    pub const fn exact(id: CanId) -> Self {
        let mask = if id.is_extended() {
            MAX_EXTENDED_ID
        } else {
            MAX_STANDARD_ID as u32
        };
        Self { id, mask }
    }

    /// Matches identifiers equal to `id` on the bits set in `mask`.
    pub fn masked(id: CanId, mask: u32) -> Result<Self, TriggerError> {
        let max = if id.is_extended() {
            MAX_EXTENDED_ID
        } else {
            MAX_STANDARD_ID as u32
        };
        if mask > max {
            return Err(TriggerError::InvalidParameter("id mask exceeds id width"));
        }
        Ok(Self { id, mask })
    }

    /// Whether frames with `id` match.
    #[must_use]
    pub fn matches(&self, id: CanId) -> bool {
        id.is_extended() == self.id.is_extended()
            && (id.raw() & self.mask) == (self.id.raw() & self.mask)
    }
}

impl From<CanId> for IdMatch {
    fn from(id: CanId) -> Self {
        Self::exact(id)
    }
}

/// Byte-wise payload matcher: `(data[i] & mask[i]) == (value[i] & mask[i])`.
/// The frame must carry at least as many bytes as the matcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataMatch {
    pub(crate) value: Vec<u8>,
    pub(crate) mask: Vec<u8>,
}

impl DataMatch {
    /// Creates a matcher; `value` and `mask` must have equal length (at most
    /// [`MAX_DATA_MATCH_BYTES`]).
    pub fn new(value: &[u8], mask: &[u8]) -> Result<Self, TriggerError> {
        if value.len() != mask.len() || value.len() > MAX_DATA_MATCH_BYTES {
            return Err(TriggerError::InvalidParameter(
                "data value/mask length mismatch or too long",
            ));
        }
        Ok(Self {
            value: value.to_vec(),
            mask: mask.to_vec(),
        })
    }

    pub(crate) fn matches(&self, data: &[u8]) -> bool {
        data.len() >= self.value.len()
            && self
                .value
                .iter()
                .zip(&self.mask)
                .zip(data)
                .all(|((v, m), d)| (d & m) == (v & m))
    }
}

/// Frame condition (pulse).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrameCondition {
    /// Required channel, or any.
    pub channel: Option<ChannelId>,
    /// Required identifier match, or any.
    pub id: Option<IdMatch>,
    /// Required payload match, or any.
    pub data: Option<DataMatch>,
    /// Required direction, or any.
    pub direction: Option<EventDirection>,
}

impl FrameCondition {
    /// Matches every frame.
    #[must_use]
    pub const fn any() -> Self {
        Self {
            channel: None,
            id: None,
            data: None,
            direction: None,
        }
    }

    /// Restricts the channel.
    #[must_use]
    pub fn on_channel(mut self, channel: ChannelId) -> Self {
        self.channel = Some(channel);
        self
    }

    /// Restricts the identifier.
    #[must_use]
    pub fn with_id(mut self, id: IdMatch) -> Self {
        self.id = Some(id);
        self
    }

    /// Restricts the payload.
    #[must_use]
    pub fn with_data(mut self, data: DataMatch) -> Self {
        self.data = Some(data);
        self
    }

    /// Restricts the direction.
    #[must_use]
    pub fn with_direction(mut self, direction: EventDirection) -> Self {
        self.direction = Some(direction);
        self
    }
}

/// Comparison operator for signal levels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareOp {
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

impl CompareOp {
    pub(crate) fn apply(self, lhs: f64, rhs: f64) -> bool {
        match self {
            Self::Eq => lhs == rhs,
            Self::Ne => lhs != rhs,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs,
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs,
        }
    }
}

/// Test applied to a decoded physical signal value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SignalTest {
    /// Level: the latest decoded value satisfies the comparison.
    Compare(CompareOp, f64),
    /// Pulse: previous `< threshold <= current`.
    Rising(f64),
    /// Pulse: previous `>= threshold > current`.
    Falling(f64),
    /// Pulse: rising or falling through the threshold.
    Crossing(f64),
    /// Pulse: the value differs from the previous sample (not the first).
    Change,
}

impl SignalTest {
    fn check(self) -> Result<(), TriggerError> {
        let finite = match self {
            Self::Compare(_, v) | Self::Rising(v) | Self::Falling(v) | Self::Crossing(v) => {
                v.is_finite()
            }
            Self::Change => true,
        };
        finite.then_some(()).ok_or(TriggerError::InvalidParameter(
            "non-finite signal threshold",
        ))
    }
}

/// Signal condition on one DBC signal of one message and channel.
#[derive(Clone, Debug, PartialEq)]
pub struct SignalCondition {
    pub(crate) channel: ChannelId,
    pub(crate) id: IdMatch,
    pub(crate) message: Arc<DbcMessage>,
    pub(crate) signal_index: usize,
    pub(crate) test: SignalTest,
    pub(crate) direction: Option<EventDirection>,
}

impl SignalCondition {
    /// Resolves `signal` in `message` (cloned into an `Arc`) and validates the test.
    pub fn new(
        channel: ChannelId,
        id: impl Into<IdMatch>,
        message: &DbcMessage,
        signal: &str,
        test: SignalTest,
    ) -> Result<Self, TriggerError> {
        Self::new_shared(channel, id, Arc::new(message.clone()), signal, test)
    }

    /// Like [`Self::new`], sharing the message definition. Conditions that
    /// share one `Arc` decode the message only once per frame.
    ///
    /// A threshold that is a value of an integer signal is matched exactly:
    /// 0.3 also when the signal has steps of 0.1 and decodes to
    /// 0.30000000000000004.
    pub fn new_shared(
        channel: ChannelId,
        id: impl Into<IdMatch>,
        message: Arc<DbcMessage>,
        signal: &str,
        test: SignalTest,
    ) -> Result<Self, TriggerError> {
        let signal_index = message
            .signals
            .iter()
            .position(|s| s.name == signal)
            .ok_or_else(|| TriggerError::UnknownSignal {
                message: message.name.clone(),
                signal: signal.to_owned(),
            })?;
        test.check()?;
        Ok(Self {
            channel,
            id: id.into(),
            test: on_raw_step(test, &message.signals[signal_index]),
            message,
            signal_index,
            direction: None,
        })
    }

    /// Restricts the direction of contributing frames.
    #[must_use]
    pub fn with_direction(mut self, direction: EventDirection) -> Self {
        self.direction = Some(direction);
        self
    }
}

/// Moves the threshold onto the decoded value of the raw step it stands for.
fn on_raw_step(test: SignalTest, signal: &DbcSignal) -> SignalTest {
    /// Distance in raw steps that comes from rounding, not from the user.
    const ROUNDING: f64 = 1e-4;
    let step = |value: f64| {
        if signal.layout.value_type() != DbcValueType::Integer {
            return value;
        }
        match signal.conversion.to_raw_float(value) {
            Ok(raw) if (raw - raw.round()).abs() <= ROUNDING => {
                signal.conversion.convert_float(raw.round())
            }
            _ => value,
        }
    };
    match test {
        SignalTest::Compare(op, value) => SignalTest::Compare(op, step(value)),
        SignalTest::Rising(value) => SignalTest::Rising(step(value)),
        SignalTest::Falling(value) => SignalTest::Falling(step(value)),
        SignalTest::Crossing(value) => SignalTest::Crossing(step(value)),
        SignalTest::Change => SignalTest::Change,
    }
}

/// Condition on a value from the measurement, fed with
/// [`TriggerEngine::on_value`]: an ECU variable, a computed signal or any
/// other signal the store of the host decodes.
///
/// A signal can come from several channels. They are followed separately and
/// the condition holds if one of them meets it.
///
/// [`TriggerEngine::on_value`]: super::TriggerEngine::on_value
#[derive(Clone, Debug, PartialEq)]
pub struct ValueCondition {
    pub(crate) signal: Arc<SeriesMeta>,
    pub(crate) test: SignalTest,
}

impl ValueCondition {
    /// Tests the physical value of `signal`.
    ///
    /// # Errors
    ///
    /// The threshold is not a finite number.
    pub fn new(signal: SeriesMeta, test: SignalTest) -> Result<Self, TriggerError> {
        test.check()?;
        Ok(Self {
            signal: Arc::new(signal),
            test,
        })
    }
}

/// Kind of bus event a condition matches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BusEventMatch {
    /// An error frame of any error class.
    ErrorFrame,
    /// The controller entered this error state.
    State(CanBusState),
}

/// Pulse for a matching bus event ([`TriggerEngine::on_bus_event`]).
///
/// [`TriggerEngine::on_bus_event`]: super::TriggerEngine::on_bus_event
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BusCondition {
    pub(crate) channel: Option<ChannelId>,
    pub(crate) event: BusEventMatch,
}

impl BusCondition {
    /// Matches `event` on every channel.
    #[must_use]
    pub const fn new(event: BusEventMatch) -> Self {
        Self {
            channel: None,
            event,
        }
    }

    /// Restricts the condition to one channel.
    #[must_use]
    pub const fn on_channel(mut self, channel: ChannelId) -> Self {
        self.channel = Some(channel);
        self
    }

    pub(crate) fn matches(&self, observed: &Observed<CanBusEvent>) -> bool {
        self.channel.is_none_or(|c| c == observed.channel)
            && match (self.event, observed.value) {
                (BusEventMatch::ErrorFrame, CanBusEvent::ErrorFrame { .. }) => true,
                (BusEventMatch::State(wanted), CanBusEvent::StateChange { state, .. }) => {
                    wanted == state
                }
                _ => false,
            }
    }
}

/// Time condition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeCondition {
    /// Level: engine time `>=` the given time (caller's clock domain).
    Absolute(Duration),
    /// Level: engine time `>=` start epoch + the given duration.
    AfterStart(Duration),
    /// Pulse every `period` after the start epoch. Missed periods collapse
    /// into one pulse.
    Periodic(Duration),
}

/// A trigger condition tree.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Condition {
    /// Time condition.
    Time(TimeCondition),
    /// Frame condition.
    Frame(FrameCondition),
    /// Signal condition.
    Signal(SignalCondition),
    /// Value from the measurement.
    Value(ValueCondition),
    /// Error frame or controller state change.
    Bus(BusCondition),
    /// All children (all evaluated, no short circuit).
    And(Vec<Condition>),
    /// Any child (all evaluated, no short circuit).
    Or(Vec<Condition>),
    /// Negation of a pure level condition.
    Not(Box<Condition>),
    /// Pulse when the child activated `n` times within `window`.
    Count {
        /// Counted condition.
        child: Box<Condition>,
        /// Required occurrences, `1..=MAX_COUNT`.
        n: usize,
        /// Sliding window.
        window: Duration,
    },
    /// Level that stays true for `window` after the child was last true.
    Within {
        /// Remembered condition.
        child: Box<Condition>,
        /// Hold duration.
        window: Duration,
    },
}

impl Condition {
    /// Frame condition.
    #[must_use]
    pub fn frame(frame: FrameCondition) -> Self {
        Self::Frame(frame)
    }

    /// Bus event condition.
    #[must_use]
    pub const fn bus(bus: BusCondition) -> Self {
        Self::Bus(bus)
    }

    /// Signal condition.
    #[must_use]
    pub fn signal(signal: SignalCondition) -> Self {
        Self::Signal(signal)
    }

    /// Condition on a measured value.
    #[must_use]
    pub const fn value(value: ValueCondition) -> Self {
        Self::Value(value)
    }

    /// Adds the signals whose values the condition needs.
    pub fn measured_signals<'a>(&'a self, into: &mut Vec<&'a SeriesMeta>) {
        match self {
            Self::Value(value) => into.push(&value.signal),
            Self::And(children) | Self::Or(children) => {
                for child in children {
                    child.measured_signals(into);
                }
            }
            Self::Not(child) | Self::Count { child, .. } | Self::Within { child, .. } => {
                child.measured_signals(into);
            }
            Self::Time(_) | Self::Frame(_) | Self::Signal(_) | Self::Bus(_) => {}
        }
    }

    /// Absolute-time level.
    #[must_use]
    pub const fn at(time: Duration) -> Self {
        Self::Time(TimeCondition::Absolute(time))
    }

    /// After-start level.
    #[must_use]
    pub const fn after_start(delay: Duration) -> Self {
        Self::Time(TimeCondition::AfterStart(delay))
    }

    /// Periodic pulse.
    #[must_use]
    pub const fn periodic(period: Duration) -> Self {
        Self::Time(TimeCondition::Periodic(period))
    }

    /// Conjunction.
    #[must_use]
    pub fn and(children: Vec<Condition>) -> Self {
        Self::And(children)
    }

    /// Disjunction.
    #[must_use]
    pub fn or(children: Vec<Condition>) -> Self {
        Self::Or(children)
    }

    /// Negation.
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn not(child: Condition) -> Self {
        Self::Not(Box::new(child))
    }

    /// `n` occurrences within `window`.
    #[must_use]
    pub fn count(child: Condition, n: usize, window: Duration) -> Self {
        Self::Count {
            child: Box::new(child),
            n,
            window,
        }
    }

    /// Holds true for `window` after the child.
    #[must_use]
    pub fn within(child: Condition, window: Duration) -> Self {
        Self::Within {
            child: Box::new(child),
            window,
        }
    }

    /// Validates bounds and structure, returning the node count.
    pub(crate) fn validate(
        &self,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<usize, TriggerError> {
        let mut nodes = 0;
        self.validate_inner(1, max_depth, max_nodes, &mut nodes)?;
        Ok(nodes)
    }

    /// Validates the subtree and returns whether it is a pure level (never
    /// pulses). Recursion is bounded by `max_depth`.
    fn validate_inner(
        &self,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        nodes: &mut usize,
    ) -> Result<bool, TriggerError> {
        if depth > max_depth {
            return Err(TriggerError::TooDeep);
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err(TriggerError::TooManyNodes);
        }
        let sub = |c: &Condition, nodes: &mut usize| {
            c.validate_inner(depth + 1, max_depth, max_nodes, nodes)
        };
        match self {
            Self::Time(TimeCondition::Periodic(p)) => {
                if p.is_zero() {
                    return Err(TriggerError::InvalidParameter("zero period"));
                }
                Ok(false)
            }
            Self::Time(_) => Ok(true),
            Self::Frame(_) | Self::Bus(_) => Ok(false),
            Self::Signal(SignalCondition { test, .. })
            | Self::Value(ValueCondition { test, .. }) => {
                Ok(matches!(test, SignalTest::Compare(..)))
            }
            Self::And(c) | Self::Or(c) => {
                if c.is_empty() {
                    return Err(TriggerError::InvalidParameter("empty and/or"));
                }
                let mut pure = true;
                for n in c {
                    pure &= sub(n, nodes)?;
                }
                Ok(pure)
            }
            Self::Not(child) => {
                if !sub(child, nodes)? {
                    return Err(TriggerError::InvalidParameter(
                        "not requires a level condition, not an event",
                    ));
                }
                Ok(true)
            }
            Self::Count { child, n, window } => {
                if *n == 0 || *n > MAX_COUNT || window.is_zero() {
                    return Err(TriggerError::InvalidParameter("count n or window"));
                }
                sub(child, nodes)?;
                Ok(false)
            }
            Self::Within { child, window } => {
                if window.is_zero() {
                    return Err(TriggerError::InvalidParameter("zero window"));
                }
                sub(child, nodes)?;
                Ok(true)
            }
        }
    }
}
