//! Bounded transport-typed ABI 2 capture wire encoding.
//!
//! The Core capture batch remains borrowed and unchanged. Only the native
//! worker boundary copies payload bytes, one bounded chunk at a time.

use crate::runtime::{FAULT_BOUNDS, FAULT_WORKER};
use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{EventDirection, Observed},
    ingest::BudgetedBytes,
    plugin_host::{
        capture::{Batch, Delivery},
        Fault,
    },
    time::{TimestampOrigin, TimestampQuality},
};

pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_CHUNK_EVENTS: usize = 256;
pub const HEADER_BYTES: usize = 120;
pub const RECORD_BYTES: usize = 60;

#[derive(Clone, Copy)]
struct Header {
    transport: u8,
    generation: u64,
    subscription: u64,
    source: u64,
    counters: [u64; 9],
}

impl Header {
    fn new(delivery: &Delivery<'_>, transport: u8) -> Self {
        let status = delivery.status;
        Self {
            transport,
            generation: delivery.session.generation().get(),
            subscription: status.id.get(),
            source: delivery.source.get(),
            counters: [
                status.overflow_events,
                status.discarded_events,
                status.received_events,
                status.pending_events,
                status.delivery.queued_batches,
                status.delivery.queued_events,
                status.delivery.dropped_batches,
                status.delivery.dropped_events,
                status.peak_pending_batches as u64,
            ],
        }
    }

    fn write(self, out: &mut Vec<u8>, total: u32, offset: u32, count: u32) {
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
        debug_assert_eq!(out.len(), HEADER_BYTES);
    }
}

trait WirePayload {
    fn payload(&self) -> &[u8];
    /// Arbitration ID, flag bits and DLC; Ethernet uses zeroes.
    fn can_fields(&self) -> (u32, u8, u8);
}

impl WirePayload for CanFrame {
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

impl WirePayload for BudgetedBytes {
    fn payload(&self) -> &[u8] {
        self.as_slice()
    }

    fn can_fields(&self) -> (u32, u8, u8) {
        (0, 0, 0)
    }
}

fn write_event<T: WirePayload>(out: &mut Vec<u8>, event: &Observed<T>) {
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

fn encode<T: WirePayload>(
    header: Header,
    events: &[Observed<T>],
    mut send: impl FnMut(Vec<u8>) -> Result<(), Fault>,
) -> Result<(), Fault> {
    let total = u32::try_from(events.len()).map_err(|_| FAULT_BOUNDS)?;
    // Reject an unrepresentable event before delivering any part of a batch.
    // The host will record the callback failure and detach only this feed.
    for event in events {
        if event.id.source.get() != header.source
            || event.value.payload().len() > MAX_CHUNK_BYTES - HEADER_BYTES - RECORD_BYTES
        {
            return Err(FAULT_BOUNDS);
        }
    }
    let mut offset = 0;
    while offset < events.len() {
        let mut size = HEADER_BYTES;
        let mut count = 0;
        for event in events[offset..].iter().take(MAX_CHUNK_EVENTS) {
            let bytes = RECORD_BYTES + event.value.payload().len();
            if size + bytes > MAX_CHUNK_BYTES {
                break;
            }
            size += bytes;
            count += 1;
        }
        debug_assert!(count > 0);
        let mut chunk = Vec::new();
        chunk.try_reserve_exact(size).map_err(|_| FAULT_WORKER)?;
        header.write(&mut chunk, total, offset as u32, count as u32);
        for event in &events[offset..offset + count] {
            write_event(&mut chunk, event);
        }
        debug_assert_eq!(chunk.len(), size);
        send(chunk)?;
        offset += count;
    }
    Ok(())
}

pub(crate) fn deliver(
    delivery: Delivery<'_>,
    send: impl FnMut(Vec<u8>) -> Result<(), Fault>,
) -> Result<(), Fault> {
    match &delivery.batch {
        Batch::Can(events) => encode(Header::new(&delivery, 1), events, send),
        Batch::Ethernet(events) => encode(Header::new(&delivery, 2), events, send),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        event::{ChannelId, RawEventId},
        ingest::BatchBudget,
        time::{ClockDomainId, EventTimestamp, TimestampResolution},
        SourceId,
    };

    fn observation(bytes: BudgetedBytes, sequence: u64) -> Observed<BudgetedBytes> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(2),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(3),
                TimestampResolution::new(125, 2).unwrap(),
                TimestampOrigin::Imported,
                TimestampQuality::Estimated,
            ),
            direction: EventDirection::Tx,
            value: bytes,
        }
    }

    fn header() -> Header {
        Header {
            transport: 2,
            generation: 1,
            subscription: 2,
            source: 1,
            counters: [0; 9],
        }
    }

    #[test]
    fn oversized_event_rejects_entire_batch_before_callback() {
        let budget = BatchBudget::new(2 * MAX_CHUNK_BYTES);
        let small = BudgetedBytes::try_from_slice(&budget, b"abc").unwrap();
        let large = BudgetedBytes::try_from_slice(&budget, &vec![0; MAX_CHUNK_BYTES]).unwrap();
        let events = [observation(small, 0), observation(large, 1)];
        let mut calls = 0;
        assert_eq!(
            encode(header(), &events, |_| {
                calls += 1;
                Ok(())
            }),
            Err(FAULT_BOUNDS)
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn byte_limit_splits_without_truncating_or_reordering() {
        let budget = BatchBudget::new(2 * MAX_CHUNK_BYTES);
        let events = [
            observation(
                BudgetedBytes::try_from_slice(&budget, &vec![1; 600_000]).unwrap(),
                10,
            ),
            observation(
                BudgetedBytes::try_from_slice(&budget, &vec![2; 600_000]).unwrap(),
                11,
            ),
        ];
        let mut count = 0u32;
        encode(header(), &events, |chunk| {
            assert_eq!(chunk.len(), HEADER_BYTES + RECORD_BYTES + 600_000);
            assert_eq!(u32::from_le_bytes(chunk[36..40].try_into().unwrap()), count);
            assert_eq!(u32::from_le_bytes(chunk[40..44].try_into().unwrap()), 1);
            assert_eq!(
                u64::from_le_bytes(chunk[120..128].try_into().unwrap()),
                10 + u64::from(count)
            );
            assert_eq!(chunk[132..136], [1, 3, 1, 0]);
            assert!(chunk[HEADER_BYTES + RECORD_BYTES..]
                .iter()
                .all(|&b| b == (count + 1) as u8));
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 2);
    }
}
