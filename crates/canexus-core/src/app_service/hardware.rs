//! Hardware discovery as a read-only service command (DEV-017).
//!
//! Discovery lists the channels a backend can see. It is not a capture start:
//! it opens no channel, creates no session and never confers transmit
//! capability. The host supplies the enumeration through
//! [`HardwareDiscovery`], so the core has no driver dependency (like
//! `PhysicalStarter`). Results are bounded by the service whatever the host
//! returns.

use super::{HostError, ProjectHandle};

/// Largest number of discovered endpoints one reply carries.
pub const MAX_DISCOVERED_ENDPOINTS: usize = 64;
/// Largest byte length of each text field of a discovered endpoint.
pub const MAX_DISCOVERED_TEXT: usize = 128;

/// One channel a backend reported. Transport-neutral; it carries no handle,
/// no open mode and no TX capability. Starting a capture on it still needs
/// the exact `StartPhysical` grant (which names the open mode).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredEndpoint {
    /// Backend name as registered by the host (for example `vector-xl`).
    pub backend: String,
    /// Device identity text (for example a serial number).
    pub device: String,
    /// Backend channel number.
    pub channel: u32,
    /// Controller index on the device.
    pub controller: u32,
    /// Backend-defined capability bits (bit 0: CAN FD capable for CAN).
    pub flags: u32,
    /// Short display label.
    pub label: String,
}

/// Bounded discovery result.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HardwareReport {
    /// At most [`MAX_DISCOVERED_ENDPOINTS`] endpoints, in host order.
    pub endpoints: Vec<DiscoveredEndpoint>,
    /// The service dropped endpoints or shortened text to stay in bounds.
    pub truncated: bool,
}

/// Host-provided enumeration of attachable hardware.
///
/// Implementations must only enumerate: they must not open a channel for
/// transmission, arm anything or start a session. The call may block (driver
/// load), so the owner dispatches it from a worker, never a UI thread.
pub trait HardwareDiscovery: Send {
    /// Lists at most `max` endpoints (the service truncates any excess).
    ///
    /// # Errors
    ///
    /// A host diagnostic for the owner; clients only see an error category.
    fn discover(
        &self,
        project: ProjectHandle,
        max: usize,
    ) -> Result<Vec<DiscoveredEndpoint>, HostError>;
}

fn bound_text(text: &mut String) -> bool {
    if text.len() <= MAX_DISCOVERED_TEXT {
        return false;
    }
    let mut end = MAX_DISCOVERED_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Applies the service bounds to a host result.
pub(super) fn bound_report(mut endpoints: Vec<DiscoveredEndpoint>) -> HardwareReport {
    let mut truncated = endpoints.len() > MAX_DISCOVERED_ENDPOINTS;
    endpoints.truncate(MAX_DISCOVERED_ENDPOINTS);
    for endpoint in &mut endpoints {
        truncated |= bound_text(&mut endpoint.backend);
        truncated |= bound_text(&mut endpoint.device);
        truncated |= bound_text(&mut endpoint.label);
    }
    HardwareReport {
        endpoints,
        truncated,
    }
}
