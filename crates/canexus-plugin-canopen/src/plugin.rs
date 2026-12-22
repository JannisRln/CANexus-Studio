//! CANopen factory for the internal static protocol registry.

use crate::canopen;
use canexus_core::{
    event::ChannelId,
    protocol_plugin::{Input, Manifest, ProtocolPlugin, CONTRACT_VERSION},
    SourceId,
};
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
        project_folders: &["eds"],
    };
    type Config = CanopenConfig;
    type Instance = canopen::NetworkMonitor;
    type Error = Infallible;

    fn create(config: Self::Config) -> Result<Self::Instance, Self::Error> {
        Ok(canopen::NetworkMonitor::new(config.source, config.channel))
    }
}
