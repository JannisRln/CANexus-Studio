//! Versioned fixed-width CAN observations for read-only worker-local views.
//! Never expose native Rust struct layout or uninitialized padding.

use crate::can::{CanFormat, CanFrame};
use crate::event::{EventDirection, Observed};
use crate::time::{TimestampOrigin, TimestampQuality};

pub(super) const FORMAT: &str = "can_le_v1";
pub(super) const RECORD_BYTES: usize = 144;
pub(super) const MAX_ITEMS: u32 = 128;

pub(super) fn encode(frames: &[Observed<CanFrame>]) -> Vec<u8> {
    let mut bytes = vec![0; frames.len() * RECORD_BYTES];
    for (record, frame) in bytes
        .as_chunks_mut::<RECORD_BYTES>()
        .0
        .iter_mut()
        .zip(frames)
    {
        let time = frame.timestamp;
        let flags = frame.value.flags();
        let elapsed = time.elapsed_ns();
        let fields = [
            frame.id.source.get(),
            frame.id.sequence,
            time.ticks,
            time.domain.get(),
            time.resolution.numerator_ns(),
            time.resolution.denominator(),
            elapsed.unwrap_or(0),
        ];
        for (field, value) in record[..56].as_chunks_mut::<8>().0.iter_mut().zip(fields) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        record[56..60].copy_from_slice(&frame.channel.get().to_le_bytes());
        record[60..64].copy_from_slice(&frame.value.id().raw().to_le_bytes());
        let flags = u16::from(frame.value.id().is_extended())
            | (u16::from(flags.format == CanFormat::Fd) << 1)
            | (u16::from(flags.bit_rate_switch) << 2)
            | (u16::from(flags.error_state_indicator) << 3)
            | (u16::from(flags.remote) << 4)
            | (u16::from(frame.direction == EventDirection::Tx) << 5)
            | (u16::from(elapsed.is_some()) << 6);
        record[64..66].copy_from_slice(&flags.to_le_bytes());
        record[66] = frame.value.dlc();
        record[67] = frame.value.data_len();
        record[68] = match time.origin {
            TimestampOrigin::Hardware => 0,
            TimestampOrigin::Host => 1,
            TimestampOrigin::Synthetic => 2,
            TimestampOrigin::Imported => 3,
        };
        record[69] = match time.quality {
            TimestampQuality::Uncorrelated => 0,
            TimestampQuality::Estimated => 1,
            TimestampQuality::Synchronized => 2,
            TimestampQuality::Discontinuous => 3,
        };
        record[80..80 + usize::from(frame.value.data_len())].copy_from_slice(frame.value.data());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::can::{CanFrameFlags, CanId};
    use crate::event::{ChannelId, RawEventId};
    use crate::time::{ClockDomainId, EventTimestamp, TimestampResolution};
    use crate::SourceId;

    #[test]
    fn fixed_layout_preserves_can_fd_and_exact_clock_metadata() {
        let frame = Observed {
            id: RawEventId {
                source: SourceId::new(u64::MAX),
                sequence: u64::MAX - 1,
            },
            channel: ChannelId::new(u32::MAX),
            timestamp: EventTimestamp::new(
                u64::MAX,
                ClockDomainId::new(9),
                TimestampResolution::new(2, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Discontinuous,
            ),
            direction: EventDirection::Tx,
            value: CanFrame::new(
                CanId::extended(0x1fff_ffff).unwrap(),
                CanFrameFlags {
                    bit_rate_switch: true,
                    error_state_indicator: true,
                    ..CanFrameFlags::FD
                },
                15,
                &[0xab; 64],
            )
            .unwrap(),
        };
        let bytes = encode(&[frame]);
        assert_eq!(bytes.len(), RECORD_BYTES);
        assert_eq!(&bytes[..8], &u64::MAX.to_le_bytes());
        assert_eq!(&bytes[8..16], &(u64::MAX - 1).to_le_bytes());
        assert_eq!(&bytes[16..24], &u64::MAX.to_le_bytes());
        assert_eq!(&bytes[24..32], &9u64.to_le_bytes());
        assert_eq!(&bytes[32..40], &2u64.to_le_bytes());
        assert_eq!(&bytes[40..48], &1u64.to_le_bytes());
        assert_eq!(&bytes[48..56], &[0; 8]); // elapsed nanoseconds overflow
        assert_eq!(&bytes[56..60], &u32::MAX.to_le_bytes());
        assert_eq!(&bytes[60..64], &0x1fff_ffffu32.to_le_bytes());
        assert_eq!(&bytes[64..70], &[0x2f, 0, 15, 64, 0, 3]);
        assert_eq!(&bytes[70..80], &[0; 10]);
        assert_eq!(&bytes[80..144], &[0xab; 64]);
        let remote = Observed {
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags {
                    remote: true,
                    ..CanFrameFlags::CLASSIC
                },
                8,
                &[],
            )
            .unwrap(),
            direction: EventDirection::Rx,
            timestamp: EventTimestamp::new(
                42,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Imported,
                TimestampQuality::Estimated,
            ),
            ..frame
        };
        let bytes = encode(&[frame, remote]);
        let second = &bytes[RECORD_BYTES..];
        assert_eq!(&second[48..56], &42u64.to_le_bytes());
        assert_eq!(&second[64..70], &[0x50, 0, 8, 0, 3, 1]);
        assert_eq!(&second[70..], &[0; 74]);
        assert!(encode(&[]).is_empty());
    }
}
