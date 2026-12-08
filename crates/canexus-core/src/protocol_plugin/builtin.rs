//! Built-in protocol factories using existing independent Core modules.

pub mod isotp;

use super::{Input, Manifest, ProtocolPlugin, CONTRACT_VERSION};
use crate::{canopen, event::ChannelId, xcp, SourceId};
use std::convert::Infallible;

/// Explicit CANopen monitoring route for one capture epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CanopenConfig {
    pub source: SourceId,
    pub channel: ChannelId,
}

/// Passive CANopen CC monitoring plugin (heartbeat, NMT and EMCY).
pub struct Canopen;

impl ProtocolPlugin for Canopen {
    const MANIFEST: Manifest = Manifest {
        id: "org.canexus.canopen",
        version: [0, 1, 0],
        contract_version: CONTRACT_VERSION,
        input: Input::CanObservation,
        request_planning: false,
    };
    type Config = CanopenConfig;
    type Instance = canopen::NetworkMonitor;
    type Error = Infallible;

    fn create(config: Self::Config) -> Result<Self::Instance, Self::Error> {
        Ok(canopen::NetworkMonitor::new(config.source, config.channel))
    }
}

/// Transport-selected limits for one exclusively routed XCP CTO session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XcpConfig {
    pub max_cto: u8,
    pub max_dto: u16,
    pub padding: xcp::Padding,
}

/// Transport-independent XCP CTO plugin.
///
/// This factory does not establish a physical link, reserve a route, or
/// authorize an operation. The owning XCP transport host must do that.
pub struct Xcp;

impl ProtocolPlugin for Xcp {
    const MANIFEST: Manifest = Manifest {
        id: "org.canexus.xcp",
        version: [0, 1, 0],
        contract_version: CONTRACT_VERSION,
        input: Input::TransportPacket,
        request_planning: true,
    };
    type Config = XcpConfig;
    type Instance = xcp::Session;
    type Error = xcp::Error;

    fn create(config: Self::Config) -> Result<Self::Instance, Self::Error> {
        xcp::Session::new(config.max_cto, config.max_dto, config.padding)
    }
}
