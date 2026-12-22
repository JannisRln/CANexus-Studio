//! Passive CANopen CC network monitoring using the predefined connection set.
//!
//! Enable only on explicitly selected CANopen heartbeat-based channels. This
//! module does not transmit, infer device configuration, or implement guarding.

/// PDO signals for the central measurement engine.
pub mod measurement;

/// Passive SDO transfer reconstruction.
pub mod sdo;

/// Explicit authorized NMT command planning.
pub mod nmt;

use crate::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::EventTimestamp,
    SourceId,
};
use std::time::Duration;

/// Valid CANopen node identifier (1 through 127).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct NodeId(u8);

impl NodeId {
    /// Validates a node identifier; zero is reserved for broadcast commands.
    #[must_use]
    pub const fn new(raw: u8) -> Option<Self> {
        match raw {
            1..=127 => Some(Self(raw)),
            _ => None,
        }
    }

    /// Returns the wire value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    const fn index(self) -> usize {
        (self.0 - 1) as usize
    }
}

/// Reported error-control state, not an inferred response to an NMT command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Heartbeat {
    /// Boot-up notification, distinct from a periodic state report.
    BootUp,
    /// Node reports stopped state.
    Stopped,
    /// Node reports operational state.
    Operational,
    /// Node reports pre-operational state.
    PreOperational,
}

/// Observed network-management command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NmtCommand {
    /// Enter operational state.
    Start,
    /// Enter stopped state.
    Stop,
    /// Enter pre-operational state.
    EnterPreOperational,
    /// Reset application and communication.
    ResetNode,
    /// Reset communication.
    ResetCommunication,
}

/// NMT command destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NmtTarget {
    /// All nodes on the configured channel.
    All,
    /// A specific node.
    Node(NodeId),
}

/// Emergency report; the manufacturer data and error register remain raw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Emergency {
    /// Little-endian standardized emergency error code.
    pub code: u16,
    /// Raw object 0x1001 error register.
    pub register: u8,
    /// Manufacturer-specific bytes.
    pub manufacturer: [u8; 5],
}

/// Supported passive CANopen observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Message {
    /// Error-control report for a node.
    Heartbeat(NodeId, Heartbeat),
    /// Network-management request (not confirmation).
    Nmt(NmtTarget, NmtCommand),
    /// Emergency report for a node.
    Emergency(NodeId, Emergency),
}

/// Invalid payload on an identifier reserved by this decoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    /// Actual DLC differs from the protocol's required length.
    InvalidLength {
        /// Required byte count.
        expected: u8,
        /// Actual byte count.
        actual: u8,
    },
    /// Unsupported error-control byte, including guarding toggle values.
    InvalidHeartbeat(u8),
    /// Unknown NMT command specifier.
    InvalidCommand(u8),
    /// Invalid NMT target byte.
    InvalidTarget(u8),
}

fn require_length(frame: &CanFrame, expected: u8) -> Result<(), DecodeError> {
    let actual = frame.data_len();
    if actual == expected {
        Ok(())
    } else {
        Err(DecodeError::InvalidLength { expected, actual })
    }
}

/// Interprets standard-identifier Classic CAN data frames under the predefined
/// CANopen connection set. Other identifiers, FD, extended and remote frames
/// are ignored. A heartbeat-configured network is required: node guarding
/// with a zero toggle bit is indistinguishable from heartbeat on the wire.
pub fn decode(frame: &CanFrame) -> Result<Option<Message>, DecodeError> {
    if frame.id().is_extended()
        || frame.flags().format != CanFormat::Classic
        || frame.flags().remote
    {
        return Ok(None);
    }
    let raw = frame.id().raw();
    let data = frame.data();
    let message = match raw {
        0 => {
            require_length(frame, 2)?;
            let command = match data[0] {
                1 => NmtCommand::Start,
                2 => NmtCommand::Stop,
                128 => NmtCommand::EnterPreOperational,
                129 => NmtCommand::ResetNode,
                130 => NmtCommand::ResetCommunication,
                other => return Err(DecodeError::InvalidCommand(other)),
            };
            let target = if data[1] == 0 {
                NmtTarget::All
            } else {
                NmtTarget::Node(NodeId::new(data[1]).ok_or(DecodeError::InvalidTarget(data[1]))?)
            };
            Message::Nmt(target, command)
        }
        0x701..=0x77f => {
            require_length(frame, 1)?;
            let node = NodeId((raw - 0x700) as u8);
            let state = match data[0] {
                0 => Heartbeat::BootUp,
                4 => Heartbeat::Stopped,
                5 => Heartbeat::Operational,
                127 => Heartbeat::PreOperational,
                other => return Err(DecodeError::InvalidHeartbeat(other)),
            };
            Message::Heartbeat(node, state)
        }
        0x081..=0x0ff => {
            require_length(frame, 8)?;
            let node = NodeId((raw - 0x080) as u8);
            Message::Emergency(
                node,
                Emergency {
                    code: u16::from_le_bytes([data[0], data[1]]),
                    register: data[2],
                    manufacturer: [data[3], data[4], data[5], data[6], data[7]],
                },
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(message))
}

/// Provenance of an accepted observation, including its original clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Evidence<T> {
    /// Original source-qualified capture identity.
    pub event: RawEventId,
    /// Original event timestamp, unmodified.
    pub timestamp: EventTimestamp,
    /// Observed receive or transmit direction.
    pub direction: EventDirection,
    /// Caller-supplied time on one monotonic measurement timeline.
    pub observed_at: Duration,
    /// Decoded value.
    pub value: T,
}

impl<T> Evidence<T> {
    fn new(observation: &Observed<CanFrame>, observed_at: Duration, value: T) -> Self {
        Self {
            event: observation.id,
            timestamp: observation.timestamp,
            direction: observation.direction,
            observed_at,
            value,
        }
    }
}

/// Latest reports for one discovered node.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NodeSnapshot {
    /// Most recent boot-up or periodic heartbeat report.
    pub heartbeat: Option<Evidence<Heartbeat>>,
    /// Most recent emergency report, not a complete list of active faults.
    pub emergency: Option<Evidence<Emergency>>,
}

/// Rejected observations leave monitor state unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObserveError {
    /// Invalid payload on the configured CANopen channel.
    Decode(DecodeError),
    /// Duplicate or older source sequence.
    NonIncreasingSequence,
    /// Monotonic observation time moved backwards.
    TimeRegression,
}

/// Presence according to a caller-configured heartbeat timeout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    /// No heartbeat or boot-up has been observed.
    Unknown,
    /// A reported observation gap may hide a newer heartbeat.
    Uncertain,
    /// The latest error-control report is younger than the timeout.
    Fresh {
        /// Elapsed observation time since the report.
        age: Duration,
    },
    /// The latest error-control report is at least as old as the timeout.
    TimedOut {
        /// Elapsed observation time since the report.
        age: Duration,
    },
}

/// Invalid presence query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresenceError {
    /// A zero timeout is not a configured monitoring interval.
    ZeroTimeout,
    /// Query precedes the latest accepted observation in this monitor.
    TimeRegression,
}

/// Fixed-capacity passive monitor for exactly one source and logical channel.
///
/// Stores the latest report of each kind per node and the latest NMT requests.
/// There is no per-frame heap allocation, unbounded history, or global clock
/// assumption. Instantiate a new monitor on session/sequence epoch changes.
pub struct NetworkMonitor {
    source: SourceId,
    channel: ChannelId,
    nodes: [NodeSnapshot; 127],
    commands: [Option<Evidence<NmtCommand>>; 127],
    broadcast: Option<Evidence<NmtCommand>>,
    latest: Option<(u64, Duration)>,
    loss_through: Option<u64>,
}

impl NetworkMonitor {
    /// Creates an empty monitor for an explicitly selected CANopen channel.
    #[must_use]
    pub fn new(source: SourceId, channel: ChannelId) -> Self {
        Self {
            source,
            channel,
            nodes: [NodeSnapshot::default(); 127],
            commands: [None; 127],
            broadcast: None,
            latest: None,
            loss_through: None,
        }
    }

    /// Consumes an observation without modifying or transmitting the raw frame.
    ///
    /// Foreign channels/sources and unrelated frames are ignored. Supply
    /// nondecreasing times from a single monotonic timeline; capture sequence
    /// must increase for accepted CANopen observations. Use a new monitor for
    /// replay seeks or a new capture epoch.
    pub fn observe(
        &mut self,
        observation: &Observed<CanFrame>,
        observed_at: Duration,
    ) -> Result<Option<Message>, ObserveError> {
        if observation.id.source != self.source || observation.channel != self.channel {
            return Ok(None);
        }
        let Some(message) = decode(&observation.value).map_err(ObserveError::Decode)? else {
            return Ok(None);
        };
        if let Some((sequence, previous_time)) = self.latest {
            if observation.id.sequence <= sequence {
                return Err(ObserveError::NonIncreasingSequence);
            }
            if observed_at < previous_time {
                return Err(ObserveError::TimeRegression);
            }
        }
        match message {
            Message::Heartbeat(node, state) => {
                self.nodes[node.index()].heartbeat =
                    Some(Evidence::new(observation, observed_at, state));
            }
            Message::Emergency(node, emergency) => {
                self.nodes[node.index()].emergency =
                    Some(Evidence::new(observation, observed_at, emergency));
            }
            Message::Nmt(target, command) => {
                let evidence = Some(Evidence::new(observation, observed_at, command));
                match target {
                    NmtTarget::All => self.broadcast = evidence,
                    NmtTarget::Node(node) => self.commands[node.index()] = evidence,
                }
            }
        }
        self.latest = Some((observation.id.sequence, observed_at));
        Ok(Some(message))
    }

    /// Returns a node only if it emitted a supported report.
    #[must_use]
    pub fn node(&self, node: NodeId) -> Option<&NodeSnapshot> {
        let snapshot = &self.nodes[node.index()];
        (snapshot.heartbeat.is_some() || snapshot.emergency.is_some()).then_some(snapshot)
    }

    /// Lists discovered nodes in ascending identifier order, without allocation.
    pub fn nodes(&self) -> impl Iterator<Item = (NodeId, &NodeSnapshot)> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, state)| state.heartbeat.is_some() || state.emergency.is_some())
            .map(|(index, state)| (NodeId((index + 1) as u8), state))
    }

    /// Returns the newest request applicable to a node, whether discovered or
    /// not. Broadcast and addressed requests are compared by capture sequence.
    /// This does not establish that the node received or obeyed the request.
    #[must_use]
    pub fn last_command(&self, node: NodeId) -> Option<Evidence<NmtCommand>> {
        match (self.commands[node.index()], self.broadcast) {
            (Some(direct), Some(all)) if direct.event.sequence > all.event.sequence => Some(direct),
            (_, Some(all)) => Some(all),
            (direct, None) => direct,
        }
    }

    /// Records a known source-local observation gap through an inclusive sequence.
    ///
    /// The caller reports losses for this monitor's source and session. A later
    /// heartbeat strictly beyond the gap restores presence evidence for its node.
    /// Older notifications do not erase newer evidence; command and emergency
    /// reports remain available as historical observations.
    pub fn note_loss_through(&mut self, sequence: u64) {
        self.loss_through = Some(self.loss_through.map_or(sequence, |old| old.max(sequence)));
    }

    /// Evaluates presence without mutating state. Timeout starts at the latest
    /// boot-up or heartbeat. It is not inferred from EMCY or NMT traffic.
    /// A timeout is a lack of observed reports, not proof of device failure;
    /// upstream capture loss or delay may also explain it.
    pub fn presence(
        &self,
        node: NodeId,
        now: Duration,
        timeout: Duration,
    ) -> Result<Presence, PresenceError> {
        if timeout.is_zero() {
            return Err(PresenceError::ZeroTimeout);
        }
        if self.latest.is_some_and(|(_, previous)| now < previous) {
            return Err(PresenceError::TimeRegression);
        }
        let Some(report) = self.nodes[node.index()].heartbeat else {
            return Ok(Presence::Unknown);
        };
        if self
            .loss_through
            .is_some_and(|sequence| report.event.sequence <= sequence)
        {
            return Ok(Presence::Uncertain);
        }
        let age = now
            .checked_sub(report.observed_at)
            .ok_or(PresenceError::TimeRegression)?;
        if age >= timeout {
            Ok(Presence::TimedOut { age })
        } else {
            Ok(Presence::Fresh { age })
        }
    }
}

/// Immutable scalar Object Dictionary metadata and wire values.
pub mod dictionary;
/// Read-only CANopen EDS/DCF resource import.
pub mod eds;
/// Compiled passive PDO mapping.
pub mod pdo;
/// Typed, EDS-backed virtual SDO inspection and verification tools.
pub mod tools;
