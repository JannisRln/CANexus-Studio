use std::time::Duration;

use canexus_core::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameFlags, CanId},
    event::ChannelId,
    transmit::{TargetKind, TxAuthorization, TxConfig, TxJobSpec, TxScheduler},
};
use canexus_hardware::vn1600::tx::{encode, prepare, EncodeError, Mapping};

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[test]
fn classic_extended_and_remote_packets_have_exact_layout() {
    let frame = CanFrame::new(
        CanId::standard(0x123).unwrap(),
        CanFrameFlags {
            format: CanFormat::Classic,
            bit_rate_switch: false,
            error_state_indicator: false,
            remote: false,
        },
        3,
        &[0x11, 0x22, 0x33],
    )
    .unwrap();
    let packet = encode(2, &frame).unwrap();
    assert_eq!(
        packet.as_bytes(),
        &[
            32, 0, 2, 0, 32, 0, 0, 0, 0x40, 4, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 3, 0, 0, 0, 0x23, 1,
            0, 0, 0, 0, 0, 0, 0x11, 0x22, 0x33, 0,
        ]
    );
    let remote = CanFrame::new(
        CanId::extended(0x1fff_ffff).unwrap(),
        CanFrameFlags {
            remote: true,
            ..frame.flags()
        },
        8,
        &[],
    )
    .unwrap();
    let packet = encode(0, &remote).unwrap();
    assert_eq!(packet.as_bytes().len(), 32);
    assert_eq!(le32(packet.as_bytes(), 20), 0x38);
    assert_eq!(le32(packet.as_bytes(), 24), 0x1fff_ffff);
    assert_eq!(encode(4, &frame), Err(EncodeError::InvalidPhysicalChannel));
}

#[test]
fn all_fd_dlc_values_brs_and_padding_are_exact() {
    for dlc in 0..16 {
        let size = usize::from(payload_len_from_dlc(CanFormat::Fd, dlc).unwrap());
        for brs in [false, true] {
            let frame = CanFrame::new(
                CanId::extended(0x12345).unwrap(),
                CanFrameFlags {
                    format: CanFormat::Fd,
                    bit_rate_switch: brs,
                    error_state_indicator: false,
                    remote: false,
                },
                dlc,
                &[0xab; 64][..size],
            )
            .unwrap();
            let packet = encode(3, &frame).unwrap();
            let bytes = packet.as_bytes();
            assert_eq!(bytes.len(), 32 + size.next_multiple_of(4));
            assert_eq!(le32(bytes, 4) as usize, bytes.len() - 4);
            assert_eq!(le32(bytes, 12), 3 << 24);
            assert_eq!(
                le32(bytes, 20),
                0x4020 | u32::from(dlc) | if brs { 0x80 } else { 0 }
            );
            assert_eq!(le32(bytes, 24), 0x12345);
            assert_eq!(&bytes[32..32 + size], frame.data());
            assert!(bytes[32 + size..].iter().all(|byte| *byte == 0));
        }
    }
    let esi = CanFrame::new(
        CanId::standard(1).unwrap(),
        CanFrameFlags {
            format: CanFormat::Fd,
            bit_rate_switch: false,
            error_state_indicator: true,
            remote: false,
        },
        0,
        &[],
    )
    .unwrap();
    assert_eq!(encode(0, &esi), Err(EncodeError::UnsupportedEsi));
}

#[test]
fn scheduler_authorization_and_mapping_are_checked_without_confirming_tx() {
    let logical = ChannelId::new(7);
    let other = ChannelId::new(8);
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(logical, TargetKind::Physical)
        .unwrap();
    let frame = CanFrame::new(
        CanId::standard(0x123).unwrap(),
        CanFrameFlags {
            format: CanFormat::Classic,
            bit_rate_switch: false,
            error_state_indicator: false,
            remote: false,
        },
        1,
        &[0x5a],
    )
    .unwrap();
    let spec = TxJobSpec::OneShot {
        channel: logical,
        frame,
    };
    let unarmed = TxAuthorization::new([logical]);
    let armed = TxAuthorization::new([logical]).with_allow_physical(true);
    assert!(scheduler
        .start(spec.clone(), &unarmed, Duration::ZERO)
        .is_err());
    scheduler.start(spec, &armed, Duration::ZERO).unwrap();
    let requests = scheduler.poll(Duration::ZERO).unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    let mapping = Mapping {
        logical,
        physical: 2,
    };
    assert_eq!(
        prepare(request, &unarmed, mapping),
        Err(EncodeError::PhysicalNotConfirmed)
    );
    assert_eq!(
        prepare(
            request,
            &TxAuthorization::new([other]).with_allow_physical(true),
            mapping
        ),
        Err(EncodeError::NotAuthorized)
    );
    assert_eq!(
        prepare(
            request,
            &armed,
            Mapping {
                logical: other,
                physical: 2
            }
        ),
        Err(EncodeError::WrongLogicalChannel)
    );
    assert_eq!(
        prepare(request, &armed, mapping).unwrap(),
        encode(2, &frame).unwrap()
    );
    // Encoding a request must never be treated as confirmation.
    assert_eq!(scheduler.pending_requests(), 1);
    scheduler.stop_all();
    assert_eq!(scheduler.drain_cancelled(), [request.request]);
}
