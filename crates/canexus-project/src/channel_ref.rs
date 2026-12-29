//! Channels in the settings of widgets and computed signals.

use canexus_core::measurement::frame_source::{CanopenSignal, PdoDirection};
use serde::{Deserialize, Serialize};

use crate::valid_channel_name;

/// A channel as project files name it. The position of a channel changes when
/// another one is added, its name does not.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "expected the name of a channel, or its zero-based number"
)]
pub enum ChannelRef {
    /// Name of a channel of the project.
    Name(ChannelName),
    /// Zero-based position, for traffic on a channel that the project does
    /// not define.
    Number(u32),
}

/// A valid name of a logical channel.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelName(String);

impl TryFrom<String> for ChannelName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        if valid_channel_name(&name) {
            Ok(Self(name))
        } else {
            Err(format!("\"{name}\" is no channel name"))
        }
    }
}

impl From<ChannelName> for String {
    fn from(name: ChannelName) -> Self {
        name.0
    }
}

impl ChannelName {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An object in a CANopen PDO as project files name it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanopenReference {
    /// Portable EDS/DCF reference.
    pub resource: String,
    pub channel: ChannelRef,
    pub node: u8,
    pub direction: PdoDirection,
    pub pdo: u16,
    pub index: u16,
    pub subindex: u8,
    /// Object name from the device description.
    pub name: String,
}

impl CanopenReference {
    #[must_use]
    pub fn new(signal: &CanopenSignal, channel: ChannelRef) -> Self {
        Self {
            resource: signal.resource.clone(),
            channel,
            node: signal.node,
            direction: signal.direction,
            pdo: signal.pdo,
            index: signal.index,
            subindex: signal.subindex,
            name: signal.name.clone(),
        }
    }

    /// The signal on the channel with this position.
    #[must_use]
    pub fn on(&self, channel: u32) -> CanopenSignal {
        CanopenSignal {
            resource: self.resource.clone(),
            channel,
            node: self.node,
            direction: self.direction,
            pdo: self.pdo,
            index: self.index,
            subindex: self.subindex,
            name: self.name.clone(),
        }
    }
}
