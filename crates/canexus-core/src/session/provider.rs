//! Internal capture provider discovery and selection.
//!
//! This is an in-process contract for built-in fixtures, not a public plugin
//! ABI or an authorization boundary. Transport-specific payloads remain typed.

use crate::{ingest::BatchBudget, SourceId};

use super::{CaptureSession, EthernetCaptureSession, SessionConfig, StartError};

/// Revision of the internal built-in capture discovery contract.
pub const CONTRACT_VERSION: u16 = 1;

/// Stable identifier for a built-in capture provider.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ProviderId {
    /// Deterministic virtual CAN/CAN FD.
    VirtualCan,
    /// Synthetic Ethernet MAC capture without physical I/O.
    SyntheticEthernet,
}

/// Transport capabilities exposed by a built-in provider.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Transport {
    /// CAN Classic and CAN FD observations.
    Can,
    /// Ethernet MAC observations.
    Ethernet,
}

/// Immutable, allocation-free descriptor used by the internal host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderDescriptor {
    /// Version of the descriptor and start contract.
    pub contract_version: u16,
    /// Stable built-in provider identity.
    pub id: ProviderId,
    /// Transport-specific event representation.
    pub transport: Transport,
    /// Whether this provider accepts capture observations.
    pub capture: bool,
    /// Whether this provider can cause actual physical transmission.
    pub transmit: bool,
    /// Whether the provider requires an OS device.
    pub physical_device: bool,
    /// Whether synthetic clock provenance is supported.
    pub synthetic_timestamps: bool,
    /// Whether host-side capture loss counters are available.
    pub loss_reporting: bool,
}

impl ProviderId {
    /// Returns the immutable descriptor for the selected provider.
    #[must_use]
    pub const fn descriptor(self) -> ProviderDescriptor {
        ProviderDescriptor {
            contract_version: CONTRACT_VERSION,
            id: self,
            transport: match self {
                Self::VirtualCan => Transport::Can,
                Self::SyntheticEthernet => Transport::Ethernet,
            },
            capture: true,
            transmit: false,
            physical_device: false,
            synthetic_timestamps: true,
            loss_reporting: true,
        }
    }
}

/// Failure to select or start a built-in provider.
#[derive(Debug)]
pub enum ProviderError {
    /// This host configuration does not expose the requested provider.
    Disabled(ProviderId),
    /// The caller and host use different internal contract revisions.
    IncompatibleVersion {
        /// Version requested by the caller.
        requested: u16,
        /// Version supported by the host.
        supported: u16,
    },
    /// The typed session runtime could not start.
    Start(StartError),
}

/// A started provider, with the transport type preserved at the control boundary.
///
/// Match once when wiring a consumer. Individual CAN observations are never
/// wrapped in this enum and the CAN payload remains unchanged.
pub enum StartedProvider {
    /// The virtual CAN runtime.
    Can(CaptureSession),
    /// The Ethernet runtime.
    Ethernet(EthernetCaptureSession),
}

/// Host-local registration of the two built-in fixture providers.
///
/// CAN is always available. Ethernet can be excluded without affecting CAN.
/// This controls selection through this host, not direct trusted Core APIs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CaptureProviders {
    synthetic_ethernet: bool,
}

impl CaptureProviders {
    /// Creates a host configuration with explicit Ethernet enablement.
    #[must_use]
    pub const fn new(synthetic_ethernet: bool) -> Self {
        Self { synthetic_ethernet }
    }

    /// Lists enabled providers in stable order without allocating.
    pub fn discover(&self) -> impl Iterator<Item = ProviderDescriptor> + '_ {
        [ProviderId::VirtualCan, ProviderId::SyntheticEthernet]
            .into_iter()
            .filter(|&id| self.is_enabled(id))
            .map(ProviderId::descriptor)
    }

    /// Reports whether the host exposes the selected provider.
    #[must_use]
    pub const fn is_enabled(&self, id: ProviderId) -> bool {
        match id {
            ProviderId::VirtualCan => true,
            ProviderId::SyntheticEthernet => self.synthetic_ethernet,
        }
    }

    /// Starts an enabled provider through the shared session contract.
    ///
    /// Compatibility and enablement are checked before starting a worker.
    /// The caller chooses the admission budget and source identities.
    pub fn start(
        &self,
        id: ProviderId,
        version: u16,
        config: SessionConfig,
        budget: BatchBudget,
        sources: &[SourceId],
    ) -> Result<StartedProvider, ProviderError> {
        if version != CONTRACT_VERSION {
            return Err(ProviderError::IncompatibleVersion {
                requested: version,
                supported: CONTRACT_VERSION,
            });
        }
        if !self.is_enabled(id) {
            return Err(ProviderError::Disabled(id));
        }
        match id {
            ProviderId::VirtualCan => CaptureSession::start(config, budget, sources)
                .map(StartedProvider::Can)
                .map_err(ProviderError::Start),
            ProviderId::SyntheticEthernet => EthernetCaptureSession::start(config, budget, sources)
                .map(StartedProvider::Ethernet)
                .map_err(ProviderError::Start),
        }
    }
}
