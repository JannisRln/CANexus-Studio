//! Passive measurement providers that decode ordinary CAN frames (ADR-008).
//!
//! DBC decoding is built into the runtime. Other frame-based providers, such
//! as CANopen PDO mappings, implement [`FrameSource`] outside the Core and
//! share the same timeline, history budget, gap and session fencing. A source
//! only interprets observed frames: it cannot transmit, configure a device or
//! prove that the device uses the described layout.

use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc, time::Duration};

use super::{runtime::SeriesMeta, MeasurementObjectKey, MeasurementReading};
use crate::{
    can::{CanFrame, CanId},
    event::ChannelId,
};

/// Frame sources admitted by one decoder context.
pub const MAX_FRAME_SOURCES: usize = 1024;
/// Signals described by all frame sources of one decoder context.
pub const MAX_FRAME_SIGNALS: usize = 16_384;
/// Longest accepted resource reference or object name in bytes.
pub const MAX_CANOPEN_TEXT: usize = 512;

/// PDO direction from the described device's perspective, not adapter RX/TX.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PdoDirection {
    /// The device produces the PDO (TPDO).
    Transmit,
    /// The device consumes the PDO (RPDO).
    Receive,
}

/// Unvalidated, portable fields of a [`CanopenSignalKey`].
///
/// These are also the fields of a saved binding. They contain no source ID,
/// COB-ID or bit position: those come from the loaded device description.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CanopenSignal {
    /// Portable EDS/DCF reference.
    pub resource: String,
    /// Logical channel.
    pub channel: u32,
    /// Node ID, 1 through 127.
    pub node: u8,
    /// PDO direction.
    pub direction: PdoDirection,
    /// PDO ordinal, 1 through 512.
    pub pdo: u16,
    /// Object Dictionary index of the mapped object.
    pub index: u16,
    /// Object Dictionary subindex of the mapped object.
    pub subindex: u8,
    /// Object name from the device description.
    pub name: String,
}

/// Validated identity of one object mapped into a CANopen PDO.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CanopenSignalKey(CanopenSignal);

impl CanopenSignalKey {
    /// Validates ranges and text; ambiguous or unbounded input is refused.
    #[must_use]
    pub fn new(signal: CanopenSignal) -> Option<Self> {
        let text = |text: &str| {
            !text.is_empty()
                && text.len() <= MAX_CANOPEN_TEXT
                && !text.chars().any(char::is_control)
        };
        (text(&signal.resource)
            && text(&signal.name)
            && (1..=127).contains(&signal.node)
            && (1..=512).contains(&signal.pdo)
            && signal.index >= 0x1000)
            .then_some(Self(signal))
    }

    /// Portable fields, suitable for a saved binding.
    #[must_use]
    pub fn signal(&self) -> &CanopenSignal {
        &self.0
    }

    /// Logical channel.
    #[must_use]
    pub fn channel(&self) -> ChannelId {
        ChannelId::new(self.0.channel)
    }

    /// PDO label such as `TPDO1`.
    #[must_use]
    pub fn pdo_label(&self) -> String {
        let prefix = match self.0.direction {
            PdoDirection::Transmit => 'T',
            PdoDirection::Receive => 'R',
        };
        format!("{prefix}PDO{}", self.0.pdo)
    }

    /// Human-readable source label, not an identity. Channels count from
    /// `CAN 1`, as in the Trace.
    #[must_use]
    pub fn source_label(&self) -> String {
        format!(
            "CANopen node {} {} / {}",
            self.0.node,
            self.pdo_label(),
            super::runtime::catalog::ChannelScope::Channel(self.0.channel).label()
        )
    }

    /// Converts into the common object identity.
    #[must_use]
    pub fn into_object(self) -> MeasurementObjectKey {
        MeasurementObjectKey::Canopen(self)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.0
            .resource
            .capacity()
            .saturating_add(self.0.name.capacity())
    }
}

/// One immutable frame layout of a passive provider.
///
/// `decode` runs on the decoder thread for every matching frame while the
/// store is locked. It must not block, and should not allocate.
pub trait FrameSource: fmt::Debug + Send + Sync {
    /// Logical channel the layout applies to.
    fn channel(&self) -> ChannelId;

    /// Exact identifier of the frames to decode.
    fn can_id(&self) -> CanId;

    /// Described signals. The slice and its order never change.
    fn signals(&self) -> &[SeriesMeta];

    /// Declared longest interval between two frames, if there is one.
    fn period(&self) -> Option<Duration> {
        None
    }

    /// Reports one reading per signal, by its position in `signals`.
    ///
    /// Report undecodable data as an invalid reading. A frame that does not
    /// belong to this layout at all, such as a foreign frame format, reports
    /// nothing. Remote frames are never passed.
    fn decode(&self, frame: &CanFrame, emit: &mut dyn FnMut(usize, MeasurementReading));
}

/// Shared list of frame sources.
pub type FrameSources = Arc<[Arc<dyn FrameSource>]>;

#[cfg(test)]
mod tests {
    use super::*;

    fn signal() -> CanopenSignal {
        CanopenSignal {
            resource: "devices/drive.eds".into(),
            channel: 1,
            node: 5,
            direction: PdoDirection::Transmit,
            pdo: 1,
            index: 0x6041,
            subindex: 0,
            name: "Statusword".into(),
        }
    }

    #[test]
    fn canopen_identity_is_bounded_and_keeps_every_field() {
        let key = CanopenSignalKey::new(signal()).unwrap();
        assert_eq!(key.signal(), &signal());
        assert_eq!(key.source_label(), "CANopen node 5 TPDO1 / CAN 2");
        let invalid: [fn(&mut CanopenSignal); 8] = [
            |s| s.resource.clear(),
            |s| s.resource = "x".repeat(MAX_CANOPEN_TEXT + 1),
            |s| s.name = "a\nb".into(),
            |s| s.node = 0,
            |s| s.node = 128,
            |s| s.pdo = 0,
            |s| s.pdo = 513,
            |s| s.index = 5,
        ];
        for change in invalid {
            let mut candidate = signal();
            change(&mut candidate);
            assert!(CanopenSignalKey::new(candidate).is_none());
        }
        let different: [fn(&mut CanopenSignal); 7] = [
            |s| s.resource = "devices/other.eds".into(),
            |s| s.channel = 2,
            |s| s.node = 6,
            |s| s.direction = PdoDirection::Receive,
            |s| s.pdo = 2,
            |s| s.index = 0x6064,
            |s| s.subindex = 1,
        ];
        for change in different {
            let mut candidate = signal();
            change(&mut candidate);
            assert_ne!(CanopenSignalKey::new(candidate).unwrap(), key);
        }
    }
}
