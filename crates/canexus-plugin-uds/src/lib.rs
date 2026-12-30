//! Built-in UDS provider. The host owns devices, capture lifetime and TX grants.
pub mod capture;
pub mod conversation;
pub mod names;
pub mod observer;
pub mod session;
pub mod sim;
mod transaction;
use canexus_core::protocol_plugin::{Input, Manifest, ProtocolPlugin, CONTRACT_VERSION};
pub use transaction::{Catalog, Exchange, Messages, Route};

pub struct Uds;
impl ProtocolPlugin for Uds {
    const MANIFEST: Manifest = Manifest {
        id: "org.canexus.uds",
        version: [0, 1, 0],
        contract_version: CONTRACT_VERSION,
        input: Input::CanObservation,
        request_planning: true,
        project_folders: &[],
    };
    type Config = capture::Config;
    type Instance = capture::Collector;
    type Error = &'static str;
    fn create(config: Self::Config) -> Result<Self::Instance, Self::Error> {
        capture::Collector::open(config).ok_or("Invalid UDS routes or ISO-TP limits")
    }
}
