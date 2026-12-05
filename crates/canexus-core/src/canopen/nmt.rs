//! Explicit NMT command planning. No frame is transmitted by this module.

use super::{NmtCommand, NmtTarget};
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::ChannelId,
    SourceId,
};

/// An owner-supplied authorization for exactly one NMT destination.
/// Broadcast requires explicit broadcast permission, not a single-node grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Authorization {
    /// Transport source.
    pub source: SourceId,
    /// Logical channel.
    pub channel: ChannelId,
    /// Explicit authorized destination.
    pub target: NmtTarget,
    /// Current permission; false denies transmission.
    pub allowed: bool,
}

/// An NMT proposal is not proof of actual transmission or resulting NMT state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Proposal {
    /// Authorized source.
    pub source: SourceId,
    /// Authorized channel.
    pub channel: ChannelId,
    /// Requested command.
    pub command: NmtCommand,
    /// Requested destination.
    pub target: NmtTarget,
    /// Frame to submit to the owning transmission service.
    pub frame: CanFrame,
}

/// Rejected NMT planning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Explicit authorization missing or mismatched.
    Unauthorized,
    /// Internal frame construction invariant failed.
    Encode,
}

/// Builds one NMT proposal for the exact authorized destination.
/// The caller owns device capability checks, transmission confirmation,
/// cancellation, and interpretation of subsequent heartbeat reports.
pub fn plan(
    source: SourceId,
    channel: ChannelId,
    target: NmtTarget,
    command: NmtCommand,
    authorization: Authorization,
) -> Result<Proposal, Error> {
    if !authorization.allowed
        || authorization.source != source
        || authorization.channel != channel
        || authorization.target != target
    {
        return Err(Error::Unauthorized);
    }
    let raw = match command {
        NmtCommand::Start => 1,
        NmtCommand::Stop => 2,
        NmtCommand::EnterPreOperational => 128,
        NmtCommand::ResetNode => 129,
        NmtCommand::ResetCommunication => 130,
    };
    let node = match target {
        NmtTarget::All => 0,
        NmtTarget::Node(node) => node.get(),
    };
    let id = CanId::standard(0).ok_or(Error::Encode)?;
    let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[raw, node])
        .map_err(|_| Error::Encode)?;
    Ok(Proposal {
        source,
        channel,
        command,
        target,
        frame,
    })
}
