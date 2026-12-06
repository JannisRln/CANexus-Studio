//! Offline VN1640A TX request encoding and authorization checks.
//!
//! Based on jcan revision 6c3a87f1c23b1ddb5b4d4b2acfd2d86f339a5eeb.
//! This is not a physical transmit backend. The reference does not establish
//! a unique request/confirmation correlation or flow-control semantics.

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::ChannelId,
    transmit::{TxAuthorization, TxRequest},
};

const MAX_PACKET: usize = 96;

/// Exact locally resolved logical-to-physical channel mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mapping {
    pub logical: ChannelId,
    pub physical: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    InvalidPhysicalChannel,
    WrongLogicalChannel,
    NotAuthorized,
    PhysicalNotConfirmed,
    UnsupportedEsi,
}

/// Fixed-capacity candidate USB TX packet. This value has no I/O capability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Packet {
    bytes: [u8; MAX_PACKET],
    len: usize,
}

impl Packet {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Encodes the reference wire layout without sending anything.
/// ESI transmit semantics are not established, so an explicit ESI flag
/// is rejected rather than silently removed. Classic RTR has no payload.
pub fn encode(physical_channel: u8, frame: &CanFrame) -> Result<Packet, EncodeError> {
    if physical_channel >= 4 {
        return Err(EncodeError::InvalidPhysicalChannel);
    }
    let flags = frame.flags();
    if flags.error_state_indicator {
        return Err(EncodeError::UnsupportedEsi);
    }
    let payload = frame.data();
    let inner_len = (28 + payload.len()).next_multiple_of(4);
    let len = 4 + inner_len;
    let mut bytes = [0; MAX_PACKET];
    put16(&mut bytes, 0, inner_len as u16);
    put16(&mut bytes, 2, u16::from(physical_channel));
    put32(&mut bytes, 4, inner_len as u32);
    put16(&mut bytes, 8, 0x0440);
    // The reference uses only a channel handle, not a proven request token.
    put32(&mut bytes, 12, u32::from(physical_channel) << 24);
    let mut control = u32::from(frame.dlc());
    if frame.id().is_extended() {
        control |= 0x20;
    }
    if flags.remote {
        control |= 0x10;
    }
    if flags.format == CanFormat::Fd {
        control |= 0x4000;
        if flags.bit_rate_switch {
            control |= 0x80;
        }
    }
    put32(&mut bytes, 20, control);
    put32(&mut bytes, 24, frame.id().raw());
    bytes[32..32 + payload.len()].copy_from_slice(payload);
    Ok(Packet { bytes, len })
}

/// Prepare a scheduler request only for a matching authorized physical channel.
/// The host must still verify that the request remains pending and authorized
/// at actual dispatch time. This function does not implement dispatch, bus
/// confirmation, or a mechanism to bypass the central scheduler.
pub fn prepare(
    request: &TxRequest,
    authorization: &TxAuthorization,
    mapping: Mapping,
) -> Result<Packet, EncodeError> {
    if mapping.logical != request.channel {
        return Err(EncodeError::WrongLogicalChannel);
    }
    if !authorization.covers(mapping.logical) {
        return Err(EncodeError::NotAuthorized);
    }
    if !authorization.allow_physical() {
        return Err(EncodeError::PhysicalNotConfirmed);
    }
    encode(mapping.physical, &request.frame)
}
