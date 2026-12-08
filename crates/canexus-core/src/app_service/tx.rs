//! Transmit authority: endpoints, the host arming hook and approval listings.

use std::time::Instant;

use super::{ClientHandle, Origin, Permission, PhysicalEndpoint, ProjectHandle, SessionHandle};
use crate::session::Generation;

/// Most endpoints that can be armed at once across all sessions.
pub const MAX_ARMED: usize = 64;
/// Most active-operation approvals one client may hold.
pub const MAX_APPROVALS_PER_CLIENT: usize = 64;

/// Failure reported by a host hook (arming authority or query provider).
///
/// The text is host-defined diagnostics for the owner and the log. Adapters
/// (MCP, assistant) must not forward it verbatim to external clients; they
/// map [`super::ServiceError::kind`] instead.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostError(pub String);

/// A transmit target. Virtual channels are identified by a host-chosen index.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TxEndpoint {
    /// A virtual channel of the session.
    Virtual(u32),
    /// A physical endpoint; it must have been opened transmit-capable.
    Physical(PhysicalEndpoint),
}

impl TxEndpoint {
    /// Whether the endpoint can transmit at all. A listen-only physical
    /// endpoint can never be approved.
    #[must_use]
    pub const fn is_transmit_capable(self) -> bool {
        match self {
            Self::Virtual(_) => true,
            Self::Physical(endpoint) => endpoint.transmit_capable,
        }
    }
}

/// What the service tells the host to arm, after authorization and audit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxArmRequest {
    pub client: ClientHandle,
    pub origin: Origin,
    pub session: SessionHandle,
    pub endpoint: TxEndpoint,
}

/// Host-provided arming hook, like [`super::PhysicalStarter`].
///
/// The hook applies arming to the scheduler or hardware bridge, which keep
/// their own checks as a second gate. `disarm` and `stop_all` must be
/// idempotent and cannot fail: the service treats the endpoint as disarmed
/// regardless of what the hook does.
pub trait TxAuthority: Send {
    /// Arms one endpoint of one session. Called only under authorization.
    fn arm(&mut self, request: TxArmRequest) -> Result<(), HostError>;
    /// Disarms one endpoint. Also called defensively for unknown endpoints.
    fn disarm(&mut self, session: SessionHandle, endpoint: TxEndpoint);
    /// Disarms and stops everything of one project.
    fn stop_all(&mut self, project: ProjectHandle);
}

/// Why an approval ended without an explicit owner revoke or command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevokeReason {
    SessionStopped,
    ProjectClosed,
    ClientExpired,
    ClientDisconnected,
    StaleGeneration,
    /// Explicit owner revoke (audited by that action).
    Explicit,
    /// A disarm command or owner disarm dropped the approval.
    Disarmed,
    /// Stop-all dropped the approval.
    StopAll,
}

/// One live active-operation approval, as listed by `active_approvals`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApprovalInfo {
    pub client: ClientHandle,
    pub origin: Origin,
    pub session: SessionHandle,
    /// Capture generation the approval is bound to.
    pub generation: Generation,
    pub endpoint: TxEndpoint,
    /// The exact approved active permission.
    pub permission: Permission,
    /// When the owner granted the approval.
    pub since: Instant,
    /// Whether the endpoint is currently armed in this session.
    pub armed: bool,
}

pub(super) struct ArmRecord {
    pub(super) client: ClientHandle,
}
