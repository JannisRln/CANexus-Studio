//! Built-in protocol factories using existing independent Core modules.

use super::{Input, Manifest, ProtocolPlugin, CONTRACT_VERSION};
use crate::xcp;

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
        project_folders: &[],
    };
    type Config = XcpConfig;
    type Instance = xcp::Session;
    type Error = xcp::Error;

    fn create(config: Self::Config) -> Result<Self::Instance, Self::Error> {
        xcp::Session::new(config.max_cto, config.max_dto, config.padding)
    }
}
