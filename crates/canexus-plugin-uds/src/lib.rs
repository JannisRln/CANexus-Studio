//! Built-in UDS provider. The host owns devices, capture lifetime and TX grants.
pub mod capture;
pub mod names;
mod transaction;
use canexus_core::{
    can::{CanFrame, CanFrameFlags},
    protocol_plugin::{Input, Manifest, ProtocolPlugin, CONTRACT_VERSION},
    uds::{Authorization, Client, ClientConfig, ReadDtc, Request},
};
use canexus_plugin_isotp::{
    transmit::{Padding, Poll, SendTransfer, TxConfig, TxLink},
    Addressing,
};
use std::time::Duration;
pub use transaction::{Catalog, Exchange, Route};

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

/// Only bounded, single-frame request/reply pairs. Never sends a proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    CountDtcs,
    TesterPresent,
}
impl Probe {
    pub fn plan(self, route: Route) -> Option<CanFrame> {
        let request = match self {
            Self::CountDtcs => {
                Request::ReadDtcInformation(ReadDtc::NumberByStatusMask { mask: 0xff })
            }
            Self::TesterPresent => Request::TesterPresent {
                suppress_positive_response: false,
            },
        };
        let now = Duration::ZERO;
        let bytes = Client::new(ClientConfig::default(), now)
            .ok()?
            .begin(&Authorization::read_only(), request, now)
            .ok()?
            .bytes;
        let config = TxConfig {
            link: TxLink::new(
                route.request,
                Addressing::Normal,
                CanFrameFlags::CLASSIC,
                8,
                Padding::Eight(0),
            )
            .ok()?,
            flow_id: route.response,
            flow_addressing: Addressing::Normal,
            max_payload: 7,
            flow_timeout: Duration::from_secs(1),
            confirmation_timeout: Duration::from_secs(1),
            max_wait_frames: 0,
        };
        match SendTransfer::new(config, bytes, now).ok()?.poll(now).ok()? {
            Poll::Frame { frame, .. } => Some(frame),
            _ => None,
        }
    }
}
