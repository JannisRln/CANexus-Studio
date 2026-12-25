//! Experimental CXB2 event encoding shared by the native capture callback
//! and Trace View row requests. Little-endian, unaligned, no Rust layout.

use crate::{
    can::{CanFormat, CanFrame},
    event::{EventDirection, Observed},
    ingest::BudgetedBytes,
    time::{TimestampOrigin, TimestampQuality},
};

/// Largest encoded chunk, including its header.
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_CHUNK_EVENTS: usize = 256;
pub const HEADER_BYTES: usize = 120;
/// Fixed part of one event; its payload follows.
pub const RECORD_BYTES: usize = 60;
/// Transport discriminator of CAN and CAN FD events.
pub const TRANSPORT_CAN: u8 = 1;
/// Transport discriminator of Ethernet events.
pub const TRANSPORT_ETHERNET: u8 = 2;

/// Chunk header without the per-chunk event range.
#[derive(Clone, Copy, Debug, Default)]
pub struct Header {
    pub transport: u8,
    pub generation: u64,
    pub subscription: u64,
    pub source: u64,
    pub counters: [u64; 9],
}

impl Header {
    pub fn write(self, out: &mut Vec<u8>, total: u32, offset: u32, count: u32) {
        let start = out.len();
        out.extend_from_slice(b"CXB2");
        out.extend_from_slice(&[self.transport, 0, 0, 0]);
        for value in [self.generation, self.subscription, self.source] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in [total, offset, count, 0] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in self.counters {
            out.extend_from_slice(&value.to_le_bytes());
        }
        debug_assert_eq!(out.len() - start, HEADER_BYTES);
    }
}

/// Transport payload of an encoded event.
pub trait Payload {
    fn payload(&self) -> &[u8];
    /// Arbitration ID, flag bits and DLC; Ethernet uses zeroes.
    fn can_fields(&self) -> (u32, u8, u8);
}

impl Payload for CanFrame {
    fn payload(&self) -> &[u8] {
        self.data()
    }

    fn can_fields(&self) -> (u32, u8, u8) {
        let flags = self.flags();
        let bits = u8::from(self.id().is_extended())
            | (u8::from(flags.format == CanFormat::Fd) << 1)
            | (u8::from(flags.bit_rate_switch) << 2)
            | (u8::from(flags.error_state_indicator) << 3)
            | (u8::from(flags.remote) << 4);
        (self.id().raw(), bits, self.dlc())
    }
}

impl Payload for BudgetedBytes {
    fn payload(&self) -> &[u8] {
        self.as_slice()
    }

    fn can_fields(&self) -> (u32, u8, u8) {
        (0, 0, 0)
    }
}

/// Append one event record and its payload.
pub fn write_event<T: Payload>(out: &mut Vec<u8>, event: &Observed<T>) {
    let time = event.timestamp;
    let direction = match event.direction {
        EventDirection::Rx => 0,
        EventDirection::Tx => 1,
    };
    let origin = match time.origin {
        TimestampOrigin::Hardware => 0,
        TimestampOrigin::Host => 1,
        TimestampOrigin::Synthetic => 2,
        TimestampOrigin::Imported => 3,
    };
    let quality = match time.quality {
        TimestampQuality::Uncorrelated => 0,
        TimestampQuality::Estimated => 1,
        TimestampQuality::Synchronized => 2,
        TimestampQuality::Discontinuous => 3,
    };
    out.extend_from_slice(&event.id.sequence.to_le_bytes());
    out.extend_from_slice(&event.channel.get().to_le_bytes());
    out.extend_from_slice(&[direction, origin, quality, 0]);
    for value in [
        time.ticks,
        time.domain.get(),
        time.resolution.numerator_ns(),
        time.resolution.denominator(),
    ] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    let payload = event.value.payload();
    let (id, flags, dlc) = event.value.can_fields();
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&[flags, dlc, 0, 0]);
    out.extend_from_slice(payload);
}
