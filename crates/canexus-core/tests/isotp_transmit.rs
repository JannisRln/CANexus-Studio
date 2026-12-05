use std::time::Duration;

use canexus_core::can::isotp::transmit::{
    EncodeError, Padding, Poll, Sender, Status, TxConfig, TxError, TxLink,
};
use canexus_core::can::isotp::{
    decode, Addressing, FlowControl, FlowStatus, Outcome, ParseError, Pci, Receiver, SeparationTime,
};
use canexus_core::can::{CanFrame, CanFrameFlags, CanId};

fn tx_id() -> CanId {
    CanId::standard(0x700).unwrap()
}

fn rx_id() -> CanId {
    CanId::standard(0x708).unwrap()
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn config(flags: CanFrameFlags, dlc: u8, addressing: Addressing, padding: Padding) -> TxConfig {
    TxConfig {
        link: TxLink::new(tx_id(), addressing, flags, dlc, padding).unwrap(),
        flow_id: rx_id(),
        flow_addressing: addressing,
        max_payload: 8192,
        flow_timeout: ms(100),
        confirmation_timeout: ms(50),
        max_wait_frames: 2,
    }
}

fn classic() -> TxConfig {
    config(
        CanFrameFlags::CLASSIC,
        8,
        Addressing::Normal,
        Padding::Minimal(0xaa),
    )
}

fn classic_flow(
    config: TxConfig,
    status: FlowStatus,
    block: u8,
    separation: SeparationTime,
) -> CanFrame {
    TxLink::new(
        config.flow_id,
        config.flow_addressing,
        CanFrameFlags::CLASSIC,
        8,
        Padding::Minimal(0),
    )
    .unwrap()
    .flow_control(FlowControl {
        status,
        block_size: block,
        separation_time: separation,
    })
    .unwrap()
}

fn propose(sender: &mut Sender<'_>, now: Duration) -> (u32, CanFrame) {
    match sender.poll(now).unwrap() {
        Poll::Frame { index, frame } => (index, frame),
        other => panic!("expected frame, got {other:?}"),
    }
}

fn cts(config: TxConfig, block: u8, separation: SeparationTime) -> CanFrame {
    classic_flow(config, FlowStatus::ContinueToSend, block, separation)
}

#[test]
fn single_frame_requires_confirmation_and_preserves_wire_bytes() {
    let mut sender = Sender::new(classic(), &[1, 2, 3], ms(0)).unwrap();
    let (index, frame) = propose(&mut sender, ms(1));
    assert_eq!(frame.data(), &[3, 1, 2, 3]);
    assert_eq!(sender.status(), Status::WaitingConfirmation);
    assert_eq!(sender.confirmed_bytes(), 0);
    assert_eq!(sender.poll(ms(2)), Ok(Poll::Pending));
    assert_eq!(
        sender.confirm_sent(index + 1, ms(3)),
        Err(TxError::WrongConfirmation)
    );
    assert_eq!(sender.confirmed_bytes(), 0);
    sender.confirm_sent(index, ms(4)).unwrap();
    assert_eq!(sender.confirmed_bytes(), 3);
    assert_eq!(sender.poll(ms(4)), Ok(Poll::Complete));
    assert_eq!(
        sender.confirm_sent(index, ms(4)),
        Err(TxError::NoPendingFrame)
    );
    sender.cancel();
    assert_eq!(sender.status(), Status::Complete);
}

#[test]
fn fd_single_escape_and_padding_have_exact_dlc() {
    let cfg = config(
        CanFrameFlags::FD,
        15,
        Addressing::Prefix(0xa1),
        Padding::Minimal(0xcc),
    );
    let payload = [0x55; 8];
    let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
    let (_, frame) = propose(&mut sender, ms(0));
    assert_eq!(frame.dlc(), 9);
    assert_eq!(
        frame.data(),
        &[0xa1, 0, 8, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0xcc]
    );
    assert_eq!(
        decode(&frame, cfg.flow_addressing),
        Ok(Pci::Single(&payload))
    );
    let cfg = config(
        CanFrameFlags::CLASSIC,
        8,
        Addressing::Prefix(0xa1),
        Padding::Eight(0xcc),
    );
    let mut sender = Sender::new(cfg, &[1, 2], ms(0)).unwrap();
    let (_, frame) = propose(&mut sender, ms(0));
    assert_eq!(frame.data(), &[0xa1, 2, 1, 2, 0xcc, 0xcc, 0xcc, 0xcc]);
}

#[test]
fn block_size_and_separation_are_enforced_after_confirmed_frames() {
    let cfg = classic();
    let data = [1; 30];
    let mut sender = Sender::new(cfg, &data, ms(0)).unwrap();
    let (index, first) = propose(&mut sender, ms(0));
    assert_eq!(first.data(), &[0x10, 30, 1, 1, 1, 1, 1, 1]);
    let control = cts(cfg, 2, SeparationTime::Milliseconds(5));
    assert_eq!(sender.on_flow_control(&control, ms(1)), Ok(false));
    sender.confirm_sent(index, ms(2)).unwrap();
    assert_eq!(sender.poll(ms(3)), Ok(Poll::Pending));
    assert_eq!(sender.on_flow_control(&control, ms(3)), Ok(true));
    let (index, cf) = propose(&mut sender, ms(3));
    assert_eq!(cf.data()[0], 0x21);
    sender.confirm_sent(index, ms(4)).unwrap();
    assert_eq!(sender.poll(ms(8)), Ok(Poll::Pending));
    let (index, cf) = propose(&mut sender, ms(9));
    assert_eq!(cf.data()[0], 0x22);
    sender.confirm_sent(index, ms(10)).unwrap();
    assert_eq!(sender.status(), Status::WaitingFlowControl);
    assert_eq!(sender.poll(ms(14)), Ok(Poll::Pending));
    let next = cts(cfg, 0, SeparationTime::Milliseconds(10));
    assert_eq!(sender.on_flow_control(&next, ms(14)), Ok(true));
    assert_eq!(sender.poll(ms(19)), Ok(Poll::Pending));
    let (index, cf) = propose(&mut sender, ms(20));
    assert_eq!(cf.data()[0], 0x23);
    sender.confirm_sent(index, ms(21)).unwrap();
    let (index, cf) = propose(&mut sender, ms(31));
    assert_eq!(cf.data(), &[0x24, 1, 1, 1]);
    sender.confirm_sent(index, ms(32)).unwrap();
    assert_eq!(sender.poll(ms(32)), Ok(Poll::Complete));
    assert_eq!(sender.confirmed_bytes(), data.len());
}

#[test]
fn microsecond_separation_uses_confirmed_time_not_proposal_time() {
    let cfg = classic();
    let data = [0; 20];
    let mut sender = Sender::new(cfg, &data, Duration::ZERO).unwrap();
    let (index, _) = propose(&mut sender, Duration::ZERO);
    sender.confirm_sent(index, Duration::ZERO).unwrap();
    let control = cts(cfg, 0, SeparationTime::Microseconds(900));
    sender.on_flow_control(&control, Duration::ZERO).unwrap();
    let (index, _) = propose(&mut sender, Duration::ZERO);
    sender
        .confirm_sent(index, Duration::from_micros(300))
        .unwrap();
    assert_eq!(sender.poll(Duration::from_micros(1199)), Ok(Poll::Pending));
    assert!(matches!(
        sender.poll(Duration::from_micros(1200)),
        Ok(Poll::Frame { .. })
    ));
}

#[test]
fn flow_wait_limit_and_timeouts_are_terminal() {
    let cfg = classic();
    let payload = [0; 15];
    let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
    let (index, _) = propose(&mut sender, ms(0));
    sender.confirm_sent(index, ms(0)).unwrap();
    let wait = classic_flow(cfg, FlowStatus::Wait, 0, SeparationTime::Milliseconds(0));
    assert_eq!(sender.on_flow_control(&wait, ms(99)), Ok(true));
    assert_eq!(sender.on_flow_control(&wait, ms(198)), Ok(true));
    assert_eq!(
        sender.on_flow_control(&wait, ms(297)),
        Err(TxError::WaitLimit)
    );
    assert_eq!(sender.poll(ms(298)), Err(TxError::WaitLimit));
    let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
    let (index, _) = propose(&mut sender, ms(0));
    sender.confirm_sent(index, ms(0)).unwrap();
    assert_eq!(sender.on_flow_control(&wait, ms(99)), Ok(true));
    assert_eq!(sender.poll(ms(198)), Ok(Poll::Pending));
    assert_eq!(sender.poll(ms(199)), Err(TxError::FlowTimeout));
    let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
    let (index, _) = propose(&mut sender, ms(0));
    assert_eq!(
        sender.confirm_sent(index, ms(50)),
        Err(TxError::ConfirmationTimeout)
    );
    assert_eq!(sender.confirmed_bytes(), 0);
}

#[test]
fn peer_route_and_flow_errors_fail_closed() {
    let mut cfg = classic();
    cfg.flow_addressing = Addressing::Prefix(0xa1);
    let payload = [0; 15];
    let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
    let (index, _) = propose(&mut sender, ms(0));
    sender.confirm_sent(index, ms(0)).unwrap();
    let wrong = CanFrame::new(rx_id(), CanFrameFlags::CLASSIC, 4, &[0xa2, 0x30, 0, 0]).unwrap();
    assert_eq!(sender.on_flow_control(&wrong, ms(1)), Ok(false));
    let wrong = CanFrame::new(tx_id(), CanFrameFlags::CLASSIC, 4, &[0xa1, 0x30, 0, 0]).unwrap();
    assert_eq!(sender.on_flow_control(&wrong, ms(2)), Ok(false));
    let reserved =
        CanFrame::new(rx_id(), CanFrameFlags::CLASSIC, 4, &[0xa1, 0x30, 0, 0x80]).unwrap();
    assert_eq!(
        sender.on_flow_control(&reserved, ms(3)),
        Err(TxError::ReservedSeparationTime(0x80))
    );
    assert_eq!(
        sender.status(),
        Status::Failed(TxError::ReservedSeparationTime(0x80))
    );
    let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
    let (index, _) = propose(&mut sender, ms(0));
    sender.confirm_sent(index, ms(0)).unwrap();
    let overflow = classic_flow(
        cfg,
        FlowStatus::Overflow,
        0,
        SeparationTime::Milliseconds(0),
    );
    assert_eq!(
        sender.on_flow_control(&overflow, ms(1)),
        Err(TxError::FlowOverflow)
    );
}

#[test]
fn cancellation_and_clock_regression_do_not_emit_further_frames() {
    let mut sender = Sender::new(classic(), &[1], ms(10)).unwrap();
    assert_eq!(sender.poll(ms(9)), Err(TxError::ClockRegressed));
    assert_eq!(sender.poll(ms(11)), Err(TxError::ClockRegressed));
    let mut sender = Sender::new(classic(), &[1], ms(0)).unwrap();
    let (index, _) = propose(&mut sender, ms(0));
    sender.cancel();
    assert_eq!(sender.confirm_sent(index, ms(1)), Err(TxError::Cancelled));
    assert_eq!(sender.poll(ms(1)), Err(TxError::Cancelled));
}

#[test]
fn invalid_config_payload_and_flow_encoding_are_rejected() {
    let cfg = classic();
    assert!(matches!(
        Sender::new(cfg, &[], ms(0)),
        Err(TxError::EmptyPayload)
    ));
    assert!(matches!(
        Sender::new(
            TxConfig {
                max_payload: 1,
                ..cfg
            },
            &[1, 2],
            ms(0)
        ),
        Err(TxError::PayloadTooLarge)
    ));
    assert!(matches!(
        Sender::new(
            TxConfig {
                flow_timeout: Duration::ZERO,
                ..cfg
            },
            &[1],
            ms(0)
        ),
        Err(TxError::InvalidConfig)
    ));
    assert_eq!(
        TxLink::new(
            tx_id(),
            Addressing::Normal,
            CanFrameFlags::CLASSIC,
            9,
            Padding::Minimal(0)
        ),
        Err(EncodeError::InvalidLink)
    );
    assert_eq!(
        cfg.link.flow_control(FlowControl {
            status: FlowStatus::ContinueToSend,
            block_size: 1,
            separation_time: SeparationTime::Microseconds(101),
        }),
        Err(EncodeError::InvalidSeparationTime)
    );
}

#[test]
fn flow_control_encoding_round_trips_all_valid_stmin_codes() {
    let cfg = config(
        CanFrameFlags::FD,
        15,
        Addressing::Prefix(0x42),
        Padding::Eight(0x55),
    );
    for raw in (0..=127).chain(0xf1..=0xf9) {
        let control = FlowControl {
            status: FlowStatus::ContinueToSend,
            block_size: 9,
            separation_time: SeparationTime::from_wire(raw),
        };
        let frame = cfg.link.flow_control(control).unwrap();
        assert_eq!(frame.data(), &[0x42, 0x30, 9, raw, 0x55, 0x55, 0x55, 0x55]);
        assert_eq!(
            decode(&frame, cfg.flow_addressing),
            Ok(Pci::FlowControl(control))
        );
    }
}

#[test]
fn all_supported_link_lengths_round_trip_payloads_and_sequence_wraps() {
    for flags in [CanFrameFlags::CLASSIC, CanFrameFlags::FD] {
        let max_dlc = if flags == CanFrameFlags::CLASSIC {
            8
        } else {
            15
        };
        for dlc in 8..=max_dlc {
            for addressing in [Addressing::Normal, Addressing::Prefix(0x12)] {
                for padding in [Padding::Minimal(0xaa), Padding::Eight(0xbb)] {
                    for length in [1, 6, 7, 8, 9, 10, 11, 12, 61, 62, 63, 64, 130, 4095, 4096] {
                        let cfg = config(flags, dlc, addressing, padding);
                        let payload: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
                        let mut buffer = vec![0; length];
                        let mut receiver = Receiver::new(tx_id(), addressing, &mut buffer);
                        let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
                        let control =
                            TxLink::new(rx_id(), addressing, flags, 8, Padding::Minimal(0))
                                .unwrap()
                                .flow_control(FlowControl {
                                    status: FlowStatus::ContinueToSend,
                                    block_size: 3,
                                    separation_time: SeparationTime::Milliseconds(0),
                                })
                                .unwrap();
                        let mut complete = false;
                        for _ in 0..=length * 2 {
                            if sender.status() == Status::WaitingFlowControl {
                                assert_eq!(sender.on_flow_control(&control, ms(0)), Ok(true));
                            }
                            let (index, frame) = propose(&mut sender, ms(0));
                            match receiver.push(&frame).unwrap() {
                                Outcome::InProgress { .. } => {}
                                Outcome::Complete { data, interrupted } => {
                                    assert_eq!(data, payload.as_slice());
                                    assert!(!interrupted);
                                    complete = true;
                                }
                                other => panic!("unexpected receive outcome: {other:?}"),
                            }
                            sender.confirm_sent(index, ms(0)).unwrap();
                            if complete {
                                assert_eq!(sender.status(), Status::Complete);
                                assert_eq!(sender.confirmed_bytes(), length);
                                break;
                            }
                        }
                        assert!(
                            complete,
                            "DLC {dlc}, length {length}, addressing {addressing:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn malformed_and_wrong_format_flow_control_abort_without_proposing_a_cf() {
    let cfg = classic();
    let payload = [0; 20];
    let wrong_format = CanFrame::new(rx_id(), CanFrameFlags::FD, 3, &[0x30, 0, 0]).unwrap();
    let malformed = CanFrame::new(rx_id(), CanFrameFlags::CLASSIC, 2, &[0x30, 0]).unwrap();
    for (input, expected) in [
        (wrong_format, TxError::FlowFormatChanged),
        (malformed, TxError::FlowFrame(ParseError::Truncated)),
    ] {
        let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
        let (index, _) = propose(&mut sender, ms(0));
        sender.confirm_sent(index, ms(0)).unwrap();
        let other_pci = CanFrame::new(rx_id(), CanFrameFlags::CLASSIC, 2, &[1, 0]).unwrap();
        assert_eq!(sender.on_flow_control(&other_pci, ms(1)), Ok(false));
        assert_eq!(sender.on_flow_control(&input, ms(2)), Err(expected));
        assert_eq!(sender.confirmed_bytes(), 6);
        assert_eq!(sender.poll(ms(3)), Err(expected));
    }
}

#[test]
fn stale_confirmation_cannot_advance_a_new_proposal() {
    let cfg = classic();
    let payload = [0; 20];
    let mut sender = Sender::new(cfg, &payload, ms(0)).unwrap();
    let (first, _) = propose(&mut sender, ms(0));
    sender.confirm_sent(first, ms(0)).unwrap();
    let control = cts(cfg, 1, SeparationTime::Milliseconds(0));
    sender.on_flow_control(&control, ms(1)).unwrap();
    let (second, _) = propose(&mut sender, ms(1));
    assert_ne!(first, second);
    assert_eq!(
        sender.confirm_sent(first, ms(2)),
        Err(TxError::WrongConfirmation)
    );
    assert_eq!(sender.confirmed_bytes(), 6);
    sender.confirm_sent(second, ms(3)).unwrap();
    assert_eq!(sender.confirmed_bytes(), 13);
    assert_eq!(sender.status(), Status::WaitingFlowControl);
    sender.cancel();
    assert_eq!(
        sender.on_flow_control(&control, ms(4)),
        Err(TxError::Cancelled)
    );
    assert_eq!(sender.poll(ms(5)), Err(TxError::Cancelled));
}
