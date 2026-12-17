//! Typed CAN bus events: error frames and controller state transitions
//! (REQ-TRACE-019, REQ-TRACE-050).
//!
//! These are deliberately *not* data frames and not a generic event bag: the
//! typed CAN frame path (`Observed<CanFrame>`, `TraceHistory<CanFrame>`) is
//! unchanged. Bus events travel beside it as `Observed<CanBusEvent>`, are
//! rare compared with frames, and are kept in a small bounded
//! [`BusEventRing`] whose overflow is counted. Other transports (Ethernet,
//! plugins) define their own typed events; nothing here assumes CAN for them.

use std::{collections::VecDeque, sync::Arc};

use crate::event::Observed;

/// Protocol error class of a CAN error frame (Vector `XL_CAN_ERRC_*`).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CanErrorKind {
    /// A node read a different level than it transmitted.
    Bit,
    /// A fixed-format field had an illegal value.
    Form,
    /// Six equal consecutive bits (stuff rule violated).
    Stuff,
    /// Another error the controller does not classify further.
    Other,
    /// CRC mismatch.
    Crc,
    /// No receiver acknowledged a transmitted frame.
    Ack,
    /// Negative acknowledgement.
    Nack,
    /// Overload condition.
    Overload,
    /// Controller exception.
    Exception,
    /// The adapter reported an error frame without a class.
    Unspecified,
    /// A class code this build does not know (raw vendor value).
    Unknown(u8),
}

impl CanErrorKind {
    /// Maps the Vector `errorCode` byte (`XL_CAN_ERRC_*`, python-can
    /// `xldefine.XL_CANFD_RX_EV_ERROR_errorCode`).
    #[must_use]
    pub const fn from_vector_code(code: u8) -> Self {
        match code {
            1 => Self::Bit,
            2 => Self::Form,
            3 => Self::Stuff,
            4 => Self::Other,
            5 => Self::Crc,
            6 => Self::Ack,
            7 => Self::Nack,
            8 => Self::Overload,
            9 => Self::Exception,
            other => Self::Unknown(other),
        }
    }

    /// Short English name used in the Trace.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Bit => "Bit error".into(),
            Self::Form => "Form error".into(),
            Self::Stuff => "Stuff error".into(),
            Self::Other => "Other error".into(),
            Self::Crc => "CRC error".into(),
            Self::Ack => "ACK error".into(),
            Self::Nack => "NACK error".into(),
            Self::Overload => "Overload".into(),
            Self::Exception => "Controller exception".into(),
            Self::Unspecified => "Unspecified error".into(),
            Self::Unknown(code) => format!("Unknown error code {code}"),
        }
    }
}

/// Controller error state of a reported transition.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CanBusState {
    /// Normal operation.
    ErrorActive,
    /// An error counter reached the warning level (96).
    ErrorWarning,
    /// An error counter exceeded 127.
    ErrorPassive,
    /// The controller left the bus.
    BusOff,
}

impl CanBusState {
    /// Short English name used in the Trace.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ErrorActive => "Error active",
            Self::ErrorWarning => "Error warning",
            Self::ErrorPassive => "Error passive",
            Self::BusOff => "Bus-off",
        }
    }
}

/// One bus-level observation that is not a data frame.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CanBusEvent {
    /// An error frame was seen (or caused) on the bus.
    ErrorFrame {
        /// Error class.
        kind: CanErrorKind,
    },
    /// The controller changed its error state.
    StateChange {
        /// The state entered.
        state: CanBusState,
        /// Transmit error counter at the report.
        tec: u8,
        /// Receive error counter at the report.
        rec: u8,
    },
}

impl CanBusEvent {
    /// One-line English description, e.g. `Error frame (Stuff error)` or
    /// `State: Error passive (TEC 128, REC 0)`.
    #[must_use]
    pub fn describe(&self) -> String {
        match *self {
            Self::ErrorFrame {
                kind: CanErrorKind::Unspecified,
            } => "Error frame".into(),
            Self::ErrorFrame { kind } => format!("Error frame ({})", kind.label()),
            Self::StateChange { state, tec, rec } => {
                format!("State: {} (TEC {tec}, REC {rec})", state.label())
            }
        }
    }

    /// Whether the event is severe enough to be drawn as an error (bus-off
    /// and error frames) rather than a warning.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        matches!(
            self,
            Self::ErrorFrame { .. }
                | Self::StateChange {
                    state: CanBusState::BusOff,
                    ..
                }
        )
    }
}

/// An immutable, time-ordered copy of the retained bus events plus the
/// number of events lost to the bounds (REQ-TRACE-050).
#[derive(Clone, Debug, Default)]
pub struct BusEventSet {
    /// Retained events, ascending by hardware ticks (stable for ties).
    pub events: Arc<[Observed<CanBusEvent>]>,
    /// Combined unavailable events (queue drops plus history eviction).
    pub dropped: u64,
    /// Events lost before reaching the history ring.
    pub upstream_dropped: u64,
    /// Previously captured events evicted by the bounded history ring.
    pub evicted: u64,
}

/// Bounded store of bus events of one capture session. Pushing into a full
/// ring evicts the oldest event and counts it; memory never grows past
/// `capacity` entries.
#[derive(Debug)]
pub struct BusEventRing {
    events: VecDeque<Observed<CanBusEvent>>,
    capacity: usize,
    overflowed: u64,
    /// Events lost before they reached the ring (for example a full
    /// per-channel hand-off queue); reported together with the overflow.
    upstream_dropped: u64,
    version: u64,
}

impl BusEventRing {
    /// Creates a ring holding at most `capacity` events (at least one).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            events: VecDeque::with_capacity(capacity),
            capacity,
            overflowed: 0,
            upstream_dropped: 0,
            version: 0,
        }
    }

    /// Appends an event; evicts and counts the oldest when full.
    pub fn push(&mut self, event: Observed<CanBusEvent>) {
        if self.events.len() == self.capacity {
            self.events.pop_front();
            self.overflowed = self.overflowed.saturating_add(1);
        }
        self.events.push_back(event);
        self.version = self.version.wrapping_add(1);
    }

    /// Records events that never reached the ring. `total` is the monotonic
    /// upstream total (not an increment).
    pub fn set_upstream_dropped(&mut self, total: u64) {
        if total != self.upstream_dropped {
            self.upstream_dropped = total;
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Number of retained events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether no event is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Events evicted by this ring.
    #[must_use]
    pub const fn overflowed(&self) -> u64 {
        self.overflowed
    }

    /// Total events lost: evicted here plus lost upstream.
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.overflowed.saturating_add(self.upstream_dropped)
    }

    /// Changes whenever the visible content or the loss count changes, so
    /// a publisher can skip copying an unchanged ring.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Copies the ring, ordered by hardware ticks. Several channels append in
    /// arrival order, so the copy is sorted (stable, ties keep arrival
    /// order). Cost is `O(n log n)` for at most `capacity` events and is
    /// only done when [`version`](Self::version) changed.
    #[must_use]
    pub fn snapshot(&self) -> BusEventSet {
        let mut events: Vec<_> = self.events.iter().copied().collect();
        events.sort_by_key(|event| event.timestamp.ticks);
        BusEventSet {
            events: events.into(),
            dropped: self.dropped(),
            upstream_dropped: self.upstream_dropped,
            evicted: self.overflowed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        event::{ChannelId, EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn event(ticks: u64, sequence: u64, value: CanBusEvent) -> Observed<CanBusEvent> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                ticks,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value,
        }
    }

    const STUFF: CanBusEvent = CanBusEvent::ErrorFrame {
        kind: CanErrorKind::Stuff,
    };

    #[test]
    fn vector_error_codes_map_to_classes() {
        let expected = [
            (1, CanErrorKind::Bit),
            (2, CanErrorKind::Form),
            (3, CanErrorKind::Stuff),
            (4, CanErrorKind::Other),
            (5, CanErrorKind::Crc),
            (6, CanErrorKind::Ack),
            (7, CanErrorKind::Nack),
            (8, CanErrorKind::Overload),
            (9, CanErrorKind::Exception),
            (0, CanErrorKind::Unknown(0)),
            (200, CanErrorKind::Unknown(200)),
        ];
        for (code, kind) in expected {
            assert_eq!(CanErrorKind::from_vector_code(code), kind);
        }
    }

    #[test]
    fn descriptions_are_readable() {
        assert_eq!(STUFF.describe(), "Error frame (Stuff error)");
        assert_eq!(
            CanBusEvent::ErrorFrame {
                kind: CanErrorKind::Unspecified
            }
            .describe(),
            "Error frame"
        );
        let passive = CanBusEvent::StateChange {
            state: CanBusState::ErrorPassive,
            tec: 128,
            rec: 0,
        };
        assert_eq!(passive.describe(), "State: Error passive (TEC 128, REC 0)");
        assert!(STUFF.is_error());
        assert!(!passive.is_error());
    }

    #[test]
    fn ring_overflow_evicts_the_oldest_and_counts_every_loss() {
        let mut ring = BusEventRing::new(3);
        for index in 0..5 {
            ring.push(event(index, index, STUFF));
        }
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.overflowed(), 2);
        ring.set_upstream_dropped(4);
        assert_eq!(ring.dropped(), 6);
        let set = ring.snapshot();
        assert_eq!(set.dropped, 6);
        assert_eq!(set.upstream_dropped, 4);
        assert_eq!(set.evicted, 2);
        let ticks: Vec<_> = set.events.iter().map(|e| e.timestamp.ticks).collect();
        assert_eq!(ticks, [2, 3, 4]);
        // The memory bound never moves.
        for index in 5..1000 {
            ring.push(event(index, index, STUFF));
        }
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.overflowed(), 997);
    }

    #[test]
    fn snapshot_orders_channels_by_ticks_and_keeps_arrival_order_for_ties() {
        let mut ring = BusEventRing::new(8);
        ring.push(event(30, 0, STUFF));
        ring.push(event(10, 1, STUFF));
        ring.push(event(10, 2, STUFF));
        let sequences: Vec<_> = ring
            .snapshot()
            .events
            .iter()
            .map(|e| e.id.sequence)
            .collect();
        assert_eq!(sequences, [1, 2, 0]);
    }

    #[test]
    fn version_changes_only_with_content() {
        let mut ring = BusEventRing::new(2);
        let start = ring.version();
        ring.set_upstream_dropped(0);
        assert_eq!(ring.version(), start);
        ring.push(event(1, 0, STUFF));
        assert_ne!(ring.version(), start);
        let after_push = ring.version();
        ring.set_upstream_dropped(3);
        assert_ne!(ring.version(), after_push);
    }
}
