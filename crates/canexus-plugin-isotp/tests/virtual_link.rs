//! Tests for the virtual transport service used by desktop UDS diagnostics.

use std::{convert::Infallible, time::Duration};

use canexus_core::can::{CanFrameFlags, CanId};
use canexus_plugin_isotp::{
    plugin::MAX_PAYLOAD,
    receive::RxConfig,
    transmit::{Padding, TxConfig, TxLink},
    virtual_link::{Error, Event, FrameKind, Link},
    Addressing, SeparationTime,
};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn link(flags: CanFrameFlags, dlc: u8, data_address: Addressing, flow_address: Addressing) -> Link {
    let data_id = CanId::extended(0x18da1234).unwrap();
    let flow_id = CanId::extended(0x18da3412).unwrap();
    Link {
        tx: TxConfig {
            link: TxLink::new(data_id, data_address, flags, dlc, Padding::Eight(0xcc)).unwrap(),
            flow_id,
            flow_addressing: flow_address,
            max_payload: 4095,
            flow_timeout: ms(100),
            confirmation_timeout: ms(50),
            max_wait_frames: 2,
        },
        rx: RxConfig {
            data_id,
            data_addressing: data_address,
            flow_link: TxLink::new(flow_id, flow_address, flags, dlc, Padding::Eight(0xcc))
                .unwrap(),
            block_size: 1,
            separation_time: SeparationTime::Milliseconds(0),
            flow_timeout: ms(100),
            consecutive_timeout: ms(100),
        },
        receive_capacity: 4095,
        step: ms(1),
        max_steps: 10_000,
    }
}

fn classic() -> Link {
    link(
        CanFrameFlags::CLASSIC,
        8,
        Addressing::Normal,
        Addressing::Normal,
    )
}

#[test]
fn segmented_transfer_preserves_frame_order_and_first_payload() {
    let data: Vec<u8> = (0..20).collect();
    let mut frames = Vec::new();
    let mut first = Vec::new();
    let (complete, end) = classic()
        .transfer(&data, ms(10), |event| {
            match event {
                Event::Frame { kind, frame, at } => {
                    frames.push((kind, frame.data()[0] >> 4, at));
                }
                Event::FirstFrame { data, at } => first.push((data.to_vec(), at)),
            }
            Ok::<_, Infallible>(())
        })
        .unwrap();
    assert_eq!(complete, data);
    assert_eq!(end, ms(13));
    assert_eq!(
        frames,
        [
            (FrameKind::Data, 1, ms(11)),
            (FrameKind::FlowControl, 3, ms(11)),
            (FrameKind::Data, 2, ms(12)),
            (FrameKind::FlowControl, 3, ms(12)),
            (FrameKind::Data, 2, ms(13)),
        ]
    );
    assert_eq!(first, [(data[..6].to_vec(), ms(11))]);
}

#[test]
fn fd_prefixed_transfer_uses_validated_first_frame_payload() {
    let link = link(
        CanFrameFlags::FD,
        15,
        Addressing::Prefix(0xa1),
        Addressing::Prefix(0xb2),
    );
    let data: Vec<u8> = (0..100).collect();
    let mut first = Vec::new();
    let (complete, end) = link
        .transfer(&data, ms(0), |event| {
            match event {
                Event::Frame { kind, frame, .. } => {
                    assert_eq!(frame.flags(), CanFrameFlags::FD);
                    assert_eq!(
                        frame.data()[0],
                        match kind {
                            FrameKind::Data => 0xa1,
                            FrameKind::FlowControl => 0xb2,
                        }
                    );
                }
                Event::FirstFrame { data, .. } => first.extend_from_slice(data),
            }
            Ok::<_, Infallible>(())
        })
        .unwrap();
    assert_eq!(complete, data);
    assert_eq!(first, data[..61]);
    assert_eq!(end, ms(2));
}

#[test]
fn limits_and_observer_failure_abort_without_poisoning_future_transfers() {
    let mut transport = classic();
    let payload = [0x42; 20];
    assert_eq!(
        transport.transfer(&payload, ms(0), |_| Err("observer refused")),
        Err(Error::Observer("observer refused"))
    );
    transport.max_steps = 1;
    assert_eq!(
        transport.transfer(&payload, ms(0), |_| Ok::<_, Infallible>(())),
        Err(Error::StepLimit)
    );
    let mut transport = classic();
    transport.receive_capacity = MAX_PAYLOAD + 1;
    assert_eq!(
        transport.transfer(&payload, ms(0), |_| Ok::<_, Infallible>(())),
        Err(Error::InvalidLimits)
    );
    assert_eq!(
        classic().transfer(&payload, Duration::MAX, |_| Ok::<_, Infallible>(())),
        Err(Error::ClockOverflow)
    );
    let mut frame_count = 0;
    let (complete, end) = classic()
        .transfer(&[0x22, 0xf1, 0x90], ms(0), |event| {
            assert!(matches!(
                event,
                Event::Frame {
                    kind: FrameKind::Data,
                    ..
                }
            ));
            frame_count += 1;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    assert_eq!(complete, [0x22, 0xf1, 0x90]);
    assert_eq!(frame_count, 1);
    assert_eq!(end, ms(1));
}
