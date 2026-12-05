use std::time::Duration;

use canexus_core::can::isotp::receive::{
    ActiveReceiver, FlowPoll, RxConfig, RxError, RxEvent, RxStatus,
};
use canexus_core::can::isotp::transmit::{
    EncodeError, Padding, Poll, Sender, Status, TxConfig, TxLink,
};
use canexus_core::can::isotp::{
    decode, Addressing, FlowControl, FlowStatus, Pci, Progress, ReceiveError, SeparationTime,
};
use canexus_core::can::{CanFrame, CanFrameFlags, CanId};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn id(value: u16) -> CanId {
    CanId::standard(value).unwrap()
}

fn link(value: u16, addressing: Addressing, flags: CanFrameFlags, dlc: u8) -> TxLink {
    TxLink::new(id(value), addressing, flags, dlc, Padding::Minimal(0xaa)).unwrap()
}

fn config(block_size: u8) -> RxConfig {
    RxConfig {
        data_id: id(0x700),
        data_addressing: Addressing::Normal,
        flow_link: link(0x708, Addressing::Normal, CanFrameFlags::CLASSIC, 8),
        block_size,
        separation_time: SeparationTime::Milliseconds(5),
        flow_timeout: ms(50),
        consecutive_timeout: ms(100),
    }
}

fn frame(data: &[u8]) -> CanFrame {
    CanFrame::new(id(0x700), CanFrameFlags::CLASSIC, data.len() as u8, data).unwrap()
}

fn first() -> CanFrame {
    frame(&[0x10, 20, 1, 2, 3, 4, 5, 6])
}

fn cf(sequence: u8) -> CanFrame {
    frame(&[0x20 | sequence, 7, 8, 9, 10, 11, 12, 13])
}

fn proposal(receiver: &mut ActiveReceiver<'_>, now: Duration) -> (u32, CanFrame) {
    match receiver.poll_flow(now).unwrap() {
        FlowPoll::Frame { index, frame } => (index, frame),
        other => panic!("expected FC, got {other:?}"),
    }
}

#[test]
fn single_frame_completes_without_flow_control() {
    let mut buffer = [0; 8];
    let mut rx = ActiveReceiver::new(config(1), &mut buffer, ms(0)).unwrap();
    assert_eq!(rx.poll_flow(ms(1000)), Ok(FlowPoll::Pending));
    assert_eq!(
        rx.on_frame(&frame(&[2, 1, 2, 0xaa]), ms(1000)),
        Ok(RxEvent::Complete(&[1, 2]))
    );
    assert_eq!(rx.status(), RxStatus::Complete);
    assert_eq!(rx.poll_flow(ms(1001)), Ok(FlowPoll::Complete));
    assert_eq!(rx.on_frame(&first(), ms(1002)), Ok(RxEvent::Ignored));
    assert_eq!(rx.abort_gap(), None);
    rx.cancel();
    assert_eq!(rx.status(), RxStatus::Complete);
}

#[test]
fn block_boundaries_require_one_confirmed_cts_each() {
    let mut buffer = [0; 20];
    let mut rx = ActiveReceiver::new(config(1), &mut buffer, ms(0)).unwrap();
    assert_eq!(
        rx.on_frame(&first(), ms(0)),
        Ok(RxEvent::InProgress(Progress {
            received: 6,
            total: 20
        }))
    );
    assert_eq!(rx.status(), RxStatus::FlowRequired);
    assert_eq!(rx.confirm_flow(0, ms(1)), Err(RxError::NoPendingFlow));
    let (a, control) = proposal(&mut rx, ms(2));
    assert_eq!(control.id(), id(0x708));
    assert_eq!(control.data(), &[0x30, 1, 5]);
    assert_eq!(rx.poll_flow(ms(3)), Ok(FlowPoll::Pending));
    assert_eq!(
        rx.confirm_flow(a + 1, ms(4)),
        Err(RxError::WrongConfirmation)
    );
    rx.confirm_flow(a, ms(5)).unwrap();
    assert_eq!(rx.status(), RxStatus::WaitingConsecutive);
    assert_eq!(rx.confirm_flow(a, ms(6)), Err(RxError::NoPendingFlow));
    assert!(matches!(
        rx.on_frame(&cf(1), ms(7)),
        Ok(RxEvent::InProgress(_))
    ));
    assert_eq!(rx.status(), RxStatus::FlowRequired);
    let (b, _) = proposal(&mut rx, ms(8));
    assert_ne!(a, b);
    assert_eq!(rx.confirm_flow(a, ms(9)), Err(RxError::WrongConfirmation));
    rx.confirm_flow(b, ms(10)).unwrap();
    assert_eq!(
        rx.on_frame(&cf(2), ms(11)),
        Ok(RxEvent::Complete(&[
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 7, 8, 9, 10, 11, 12, 13
        ]))
    );
    assert_eq!(rx.poll_flow(ms(11)), Ok(FlowPoll::Complete));
}

#[test]
fn premature_consecutive_frame_aborts_before_and_after_proposal() {
    for propose in [false, true] {
        let mut buffer = [0; 20];
        let mut rx = ActiveReceiver::new(config(0), &mut buffer, ms(0)).unwrap();
        rx.on_frame(&first(), ms(0)).unwrap();
        if propose {
            proposal(&mut rx, ms(1));
        }
        assert_eq!(
            rx.on_frame(&cf(1), ms(2)),
            Err(RxError::BeforeFlowConfirmation)
        );
        assert_eq!(rx.progress(), None);
        assert_eq!(rx.poll_flow(ms(3)), Err(RxError::BeforeFlowConfirmation));
    }
}

#[test]
fn overflow_is_proposed_once_and_capacity_error_is_terminal() {
    let mut buffer = [0x55; 8];
    {
        let mut rx = ActiveReceiver::new(config(3), &mut buffer, ms(0)).unwrap();
        assert_eq!(
            rx.on_frame(&first(), ms(0)),
            Ok(RxEvent::OverflowRequired {
                required: 20,
                available: 8
            })
        );
        assert_eq!(rx.progress(), None);
        let (index, fc) = proposal(&mut rx, ms(1));
        assert_eq!(
            decode(&fc, Addressing::Normal),
            Ok(Pci::FlowControl(FlowControl {
                status: FlowStatus::Overflow,
                block_size: 0,
                separation_time: SeparationTime::Milliseconds(0),
            }))
        );
        assert_eq!(rx.poll_flow(ms(2)), Ok(FlowPoll::Pending));
        let error = RxError::Receive(ReceiveError::Capacity {
            required: 20,
            available: 8,
        });
        assert_eq!(rx.confirm_flow(index, ms(3)), Err(error));
        assert_eq!(rx.status(), RxStatus::Failed(error));
        assert_eq!(rx.on_frame(&cf(1), ms(4)), Err(error));
    }
    assert_eq!(buffer, [0x55; 8]);
}

#[test]
fn flow_and_consecutive_deadlines_are_inclusive() {
    let mut buffer = [0; 20];
    for propose in [false, true] {
        let mut rx = ActiveReceiver::new(config(0), &mut buffer, ms(0)).unwrap();
        rx.on_frame(&first(), ms(0)).unwrap();
        if propose {
            proposal(&mut rx, ms(49));
        }
        assert_eq!(rx.tick(ms(49)), Ok(()));
        assert_eq!(rx.tick(ms(50)), Err(RxError::FlowTimeout));
        assert_eq!(rx.progress(), None);
    }
    let mut rx = ActiveReceiver::new(config(0), &mut buffer, ms(0)).unwrap();
    rx.on_frame(&first(), ms(0)).unwrap();
    let (index, _) = proposal(&mut rx, ms(1));
    rx.confirm_flow(index, ms(2)).unwrap();
    rx.on_frame(&cf(1), ms(101)).unwrap();
    assert_eq!(rx.tick(ms(200)), Ok(()));
    assert_eq!(
        rx.on_frame(&cf(2), ms(201)),
        Err(RxError::ConsecutiveTimeout)
    );
    assert_eq!(rx.progress(), None);
}

#[test]
fn route_isolation_does_not_refresh_timeout() {
    let mut cfg = config(0);
    cfg.data_addressing = Addressing::Prefix(0xa1);
    let mut buffer = [0; 20];
    let mut rx = ActiveReceiver::new(cfg, &mut buffer, ms(0)).unwrap();
    rx.on_frame(&frame(&[0xa1, 0x10, 20, 1, 2, 3, 4, 5]), ms(0))
        .unwrap();
    let (index, _) = proposal(&mut rx, ms(0));
    rx.confirm_flow(index, ms(0)).unwrap();
    let foreign = CanFrame::new(
        CanId::extended(0x700).unwrap(),
        CanFrameFlags::CLASSIC,
        2,
        &[0xa1, 0x21],
    )
    .unwrap();
    assert_eq!(rx.on_frame(&foreign, ms(90)), Ok(RxEvent::Ignored));
    assert_eq!(
        rx.on_frame(&frame(&[0xa2, 0x21, 1]), ms(95)),
        Ok(RxEvent::Ignored)
    );
    assert_eq!(
        rx.on_frame(&frame(&[0xa1, 0x30, 0, 0]), ms(99)),
        Ok(RxEvent::Ignored)
    );
    assert_eq!(rx.tick(ms(100)), Err(RxError::ConsecutiveTimeout));
}

#[test]
fn sequence_restart_format_and_malformed_input_fail_closed() {
    let wrong_format = CanFrame::new(id(0x700), CanFrameFlags::FD, 2, &[0x21, 1]).unwrap();
    for (input, expected) in [
        (
            cf(2),
            RxError::Receive(ReceiveError::Sequence {
                expected: 1,
                actual: 2,
            }),
        ),
        (first(), RxError::UnexpectedStart),
        (wrong_format, RxError::FormatMismatch),
        (
            frame(&[0x21]),
            RxError::Receive(ReceiveError::Frame(
                canexus_core::can::isotp::ParseError::Truncated,
            )),
        ),
    ] {
        let mut buffer = [0; 20];
        let mut rx = ActiveReceiver::new(config(0), &mut buffer, ms(0)).unwrap();
        rx.on_frame(&first(), ms(0)).unwrap();
        let (index, _) = proposal(&mut rx, ms(0));
        rx.confirm_flow(index, ms(0)).unwrap();
        assert_eq!(rx.on_frame(&input, ms(1)), Err(expected));
        assert_eq!(rx.progress(), None);
        assert_eq!(rx.status(), RxStatus::Failed(expected));
    }
}

#[test]
fn gap_cancel_and_clock_regression_are_terminal() {
    let mut buffer = [0; 20];
    let mut rx = ActiveReceiver::new(config(0), &mut buffer, ms(0)).unwrap();
    rx.on_frame(&first(), ms(0)).unwrap();
    let (index, _) = proposal(&mut rx, ms(1));
    assert_eq!(
        rx.abort_gap(),
        Some(Progress {
            received: 6,
            total: 20
        })
    );
    assert_eq!(rx.confirm_flow(index, ms(2)), Err(RxError::CaptureGap));
    assert_eq!(rx.abort_gap(), None);
    let mut rx = ActiveReceiver::new(config(0), &mut buffer, ms(0)).unwrap();
    rx.on_frame(&first(), ms(0)).unwrap();
    rx.cancel();
    assert_eq!(rx.poll_flow(ms(1)), Err(RxError::Cancelled));
    let mut rx = ActiveReceiver::new(config(0), &mut buffer, ms(10)).unwrap();
    assert_eq!(rx.tick(ms(9)), Err(RxError::ClockRegressed));
}

#[test]
fn invalid_configuration_is_rejected() {
    let mut buffer = [0; 20];
    let cfg = config(0);
    assert!(matches!(
        ActiveReceiver::new(cfg, &mut [], ms(0)),
        Err(RxError::InvalidConfig)
    ));
    assert!(matches!(
        ActiveReceiver::new(
            RxConfig {
                flow_timeout: Duration::ZERO,
                ..cfg
            },
            &mut buffer,
            ms(0)
        ),
        Err(RxError::InvalidConfig)
    ));
    assert!(matches!(
        ActiveReceiver::new(
            RxConfig {
                separation_time: SeparationTime::Reserved(0x80),
                ..cfg
            },
            &mut buffer,
            ms(0)
        ),
        Err(RxError::Encode(EncodeError::InvalidSeparationTime))
    ));
}

/// Drive both peers with an explicit virtual clock and actual frame proposals.
/// No prebuilt FC fixtures are injected: each FC is produced by the receiver.
fn exchange(
    from: u16,
    to: u16,
    flags: CanFrameFlags,
    dlc: u8,
    addressing: Addressing,
    block: u8,
    payload: &[u8],
) {
    let mut buffer = vec![0; payload.len()];
    let mut rx = ActiveReceiver::new(
        RxConfig {
            data_id: id(from),
            data_addressing: addressing,
            flow_link: link(to, addressing, flags, 8),
            block_size: block,
            separation_time: SeparationTime::Milliseconds(2),
            flow_timeout: ms(50),
            consecutive_timeout: ms(100),
        },
        &mut buffer,
        ms(0),
    )
    .unwrap();
    let mut tx = Sender::new(
        TxConfig {
            link: link(from, addressing, flags, dlc),
            flow_id: id(to),
            flow_addressing: addressing,
            max_payload: 8192,
            flow_timeout: ms(100),
            confirmation_timeout: ms(50),
            max_wait_frames: 0,
        },
        payload,
        ms(0),
    )
    .unwrap();
    let mut flow_count = 0;
    let mut cf_count = 0usize;
    let mut multi = false;
    for t in 0..=payload.len() as u64 * 8 + 10 {
        let now = ms(t);
        if let FlowPoll::Frame { index, frame } = rx.poll_flow(now).unwrap() {
            flow_count += 1;
            rx.confirm_flow(index, now).unwrap();
            assert_eq!(tx.on_flow_control(&frame, now), Ok(true));
        }
        if let Poll::Frame { index, frame } = tx.poll(now).unwrap() {
            match decode(&frame, addressing).unwrap() {
                Pci::First { .. } => multi = true,
                Pci::Consecutive { .. } => cf_count += 1,
                _ => {}
            }
            tx.confirm_sent(index, now).unwrap();
            if let RxEvent::Complete(data) = rx.on_frame(&frame, now).unwrap() {
                assert_eq!(data, payload);
                assert_eq!(tx.status(), Status::Complete);
                assert_eq!(rx.status(), RxStatus::Complete);
                assert_eq!(tx.confirmed_bytes(), payload.len());
                let expected_fc = if !multi {
                    0
                } else if block == 0 {
                    1
                } else {
                    cf_count.div_ceil(usize::from(block))
                };
                assert_eq!(flow_count, expected_fc);
                return;
            }
        }
    }
    panic!("virtual exchange did not complete");
}

#[test]
fn bidirectional_virtual_peers_exchange_classic_and_fd_messages() {
    for (flags, dlc) in [(CanFrameFlags::CLASSIC, 8), (CanFrameFlags::FD, 15)] {
        for addressing in [Addressing::Normal, Addressing::Prefix(0xa1)] {
            for block in [0, 1, 3, 255] {
                for length in [1, 7, 8, 62, 63, 130, 4096] {
                    let request: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
                    let response: Vec<u8> = request.iter().rev().copied().collect();
                    exchange(0x700, 0x708, flags, dlc, addressing, block, &request);
                    exchange(0x708, 0x700, flags, dlc, addressing, block, &response);
                }
            }
        }
    }
}
