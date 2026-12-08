//! End-to-end registry tests for the standalone ISO-TP plugin.

use std::time::Duration;

use canexus_core::{
    can::{
        isotp::{
            receive::{RxConfig, RxError, RxEvent, RxStatus},
            transmit::{Padding, Status as TxStatus, TxConfig, TxError, TxLink},
            Addressing, Outcome, Progress, ReceiveError, SeparationTime,
        },
        CanFrame, CanFrameFlags, CanId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    protocol_plugin::{
        builtin::isotp::{
            Action, Config, Error, Isotp, Mode, Observation, Route, Status, MAX_PAYLOAD,
        },
        Error as HostError, OpenError, ProtocolPlugin, Registry, CONTRACT_VERSION,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const NOW: Duration = Duration::ZERO;

fn id(value: u16) -> CanId {
    CanId::standard(value).unwrap()
}

fn route() -> Route {
    Route {
        source: SourceId::new(1),
        channel: ChannelId::new(2),
        direction: EventDirection::Rx,
    }
}

fn event(route: Route, frame: CanFrame) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: route.source,
            sequence: 1,
        },
        channel: route.channel,
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: route.direction,
        value: frame,
    }
}

fn classic(value: u16, bytes: &[u8]) -> CanFrame {
    CanFrame::new(
        id(value),
        CanFrameFlags::CLASSIC,
        bytes.len() as u8,
        bytes,
    )
    .unwrap()
}

fn passive(capacity: usize) -> Config {
    Config {
        route: route(),
        mode: Mode::Passive {
            id: id(0x700),
            addressing: Addressing::Normal,
            capacity,
        },
    }
}

fn registry() -> Registry {
    let mut registry = Registry::new(4, 4);
    registry.register::<Isotp>().unwrap();
    registry
}

#[test]
fn discovery_capacity_and_lifecycle() {
    let mut registry = registry();
    assert_eq!(
        registry.discover().collect::<Vec<_>>(),
        [Isotp::MANIFEST]
    );
    for capacity in [0, MAX_PAYLOAD + 1, usize::MAX] {
        assert_eq!(
            registry.open::<Isotp>(CONTRACT_VERSION, passive(capacity)),
            Err(OpenError::Factory(Error::InvalidCapacity))
        );
    }
    let handle = registry
        .open::<Isotp>(CONTRACT_VERSION, passive(64))
        .unwrap();
    assert_eq!(
        registry.set_enabled(Isotp::MANIFEST.id, false),
        Err(HostError::Busy)
    );
    registry.close(handle).unwrap();
    assert!(matches!(
        registry.get::<Isotp>(handle),
        Err(HostError::StaleHandle)
    ));
    registry.set_enabled(Isotp::MANIFEST.id, false).unwrap();
    assert_eq!(
        registry.open::<Isotp>(CONTRACT_VERSION, passive(64)),
        Err(OpenError::Host(HostError::Disabled))
    );
}

#[test]
fn passive_route_isolation_and_capture_gap() {
    let mut registry = registry();
    let first = registry
        .open::<Isotp>(CONTRACT_VERSION, passive(64))
        .unwrap();
    let second = registry
        .open::<Isotp>(
            CONTRACT_VERSION,
            Config {
                route: Route {
                    channel: ChannelId::new(3),
                    ..route()
                },
                ..passive(64)
            },
        )
        .unwrap();
    let ff = classic(0x700, &[0x10, 9, 1, 2, 3, 4, 5, 6]);
    let cf = classic(0x700, &[0x21, 7, 8, 9]);
    let receiver = registry.get_mut::<Isotp>(first).unwrap();
    let progress = Progress {
        received: 6,
        total: 9,
    };
    assert_eq!(
        receiver.observe(&event(route(), ff), NOW),
        Ok(Observation::Passive(Outcome::InProgress {
            progress,
            interrupted: false,
        }))
    );
    for other in [
        Route {
            source: SourceId::new(9),
            ..route()
        },
        Route {
            channel: ChannelId::new(3),
            ..route()
        },
        Route {
            direction: EventDirection::Tx,
            ..route()
        },
    ] {
        assert_eq!(
            receiver.observe(&event(other, cf), NOW),
            Ok(Observation::Ignored)
        );
        assert_eq!(receiver.status(), Status::Passive(Some(progress)));
    }
    assert_eq!(receiver.poll(NOW), Err(Error::WrongMode));
    assert_eq!(receiver.confirm_sent(0, NOW), Err(Error::WrongMode));
    assert_eq!(receiver.abort_gap(), Some(progress));
    assert_eq!(
        receiver.observe(&event(route(), cf), NOW),
        Err(Error::Passive(ReceiveError::UnexpectedConsecutive))
    );
    assert!(matches!(
        receiver.observe(&event(route(), ff), NOW),
        Ok(Observation::Passive(Outcome::InProgress { .. }))
    ));
    assert_eq!(
        receiver.observe(&event(route(), cf), NOW),
        Ok(Observation::Passive(Outcome::Complete {
            data: &[1, 2, 3, 4, 5, 6, 7, 8, 9],
            interrupted: false,
        }))
    );
    let other = registry.get_mut::<Isotp>(second).unwrap();
    assert_eq!(other.observe(&event(route(), ff), NOW), Ok(Observation::Ignored));
    assert_eq!(other.status(), Status::Passive(None));
}

#[test]
fn prefixed_fd_single_frame_and_capacity() {
    let mut registry = registry();
    let handle = registry
        .open::<Isotp>(
            CONTRACT_VERSION,
            Config {
                route: route(),
                mode: Mode::Passive {
                    id: CanId::extended(0x18da1234).unwrap(),
                    addressing: Addressing::Prefix(0xa1),
                    capacity: 9,
                },
            },
        )
        .unwrap();
    let receiver = registry.get_mut::<Isotp>(handle).unwrap();
    let frame = CanFrame::new(
        CanId::extended(0x18da1234).unwrap(),
        CanFrameFlags::FD,
        9,
        &[0xa1, 0, 9, 1, 2, 3, 4, 5, 6, 7, 8, 9],
    )
    .unwrap();
    assert_eq!(
        receiver.observe(&event(route(), frame), NOW),
        Ok(Observation::Passive(Outcome::Complete {
            data: &[1, 2, 3, 4, 5, 6, 7, 8, 9],
            interrupted: false,
        }))
    );
    let oversized = CanFrame::new(
        frame.id(),
        CanFrameFlags::FD,
        10,
        &[0xa1, 0, 10, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0, 0, 0],
    )
    .unwrap();
    assert_eq!(
        receiver.observe(&event(route(), oversized), NOW),
        Err(Error::Passive(ReceiveError::Capacity {
            required: 10,
            available: 9,
        }))
    );
}

fn link(value: u16) -> TxLink {
    TxLink::new(
        id(value),
        Addressing::Normal,
        CanFrameFlags::CLASSIC,
        8,
        Padding::Minimal(0),
    )
    .unwrap()
}

fn tx_config() -> TxConfig {
    TxConfig {
        link: link(0x700),
        flow_id: id(0x708),
        flow_addressing: Addressing::Normal,
        max_payload: 64,
        flow_timeout: Duration::from_secs(1),
        confirmation_timeout: Duration::from_secs(1),
        max_wait_frames: 2,
    }
}

fn rx_config() -> RxConfig {
    RxConfig {
        data_id: id(0x700),
        data_addressing: Addressing::Normal,
        flow_link: link(0x708),
        block_size: 1,
        separation_time: SeparationTime::Milliseconds(0),
        flow_timeout: Duration::from_secs(1),
        consecutive_timeout: Duration::from_secs(1),
    }
}

fn receive() -> Config {
    Config {
        route: route(),
        mode: Mode::Receive {
            config: rx_config(),
            capacity: 64,
            now: NOW,
        },
    }
}

fn transmit(data: &[u8]) -> Config {
    Config {
        route: route(),
        mode: Mode::Transmit {
            config: tx_config(),
            payload: data.into(),
            now: NOW,
        },
    }
}

#[test]
fn active_transfer_round_trip_with_confirmed_flow_and_block_size() {
    let mut registry = registry();
    let payload: Vec<u8> = (0..20).collect();
    let tx = registry
        .open::<Isotp>(CONTRACT_VERSION, transmit(&payload))
        .unwrap();
    let rx = registry
        .open::<Isotp>(CONTRACT_VERSION, receive())
        .unwrap();

    // Twenty bytes use FF + two CFs. Block size one requires two CTS frames.
    for frame_index in 0..3 {
        let sender = registry.get_mut::<Isotp>(tx).unwrap();
        let Action::Frame { index, frame } = sender.poll(NOW).unwrap() else {
            panic!("expected data proposal");
        };
        assert_eq!(index, frame_index);
        assert_eq!(sender.poll(NOW), Ok(Action::Pending));
        sender.confirm_sent(index, NOW).unwrap();

        let receiver = registry.get_mut::<Isotp>(rx).unwrap();
        if frame_index == 2 {
            assert_eq!(
                receiver.observe(&event(route(), frame), NOW),
                Ok(Observation::Receive(RxEvent::Complete(&payload)))
            );
            assert_eq!(receiver.status(), Status::Receive(RxStatus::Complete));
            break;
        }
        assert!(matches!(
            receiver.observe(&event(route(), frame), NOW),
            Ok(Observation::Receive(RxEvent::InProgress(_)))
        ));
        let Action::Frame { index, frame } = receiver.poll(NOW).unwrap() else {
            panic!("expected flow proposal");
        };
        assert_eq!(index, frame_index);
        assert_eq!(receiver.poll(NOW), Ok(Action::Pending));
        assert_eq!(
            receiver.confirm_sent(index + 1, NOW),
            Err(Error::Receive(RxError::WrongConfirmation))
        );
        receiver.confirm_sent(index, NOW).unwrap();

        let sender = registry.get_mut::<Isotp>(tx).unwrap();
        assert_eq!(
            sender.observe(&event(route(), frame), NOW),
            Ok(Observation::FlowControl(true))
        );
    }
    assert_eq!(
        registry.get::<Isotp>(tx).unwrap().status(),
        Status::Transmit(TxStatus::Complete)
    );
}

#[test]
fn active_gap_cancels_proposals_and_timeout_is_inclusive() {
    let mut registry = registry();
    let tx = registry
        .open::<Isotp>(CONTRACT_VERSION, transmit(&[0x22, 0xf1, 0x90]))
        .unwrap();
    let sender = registry.get_mut::<Isotp>(tx).unwrap();
    assert!(matches!(sender.poll(NOW), Ok(Action::Frame { .. })));
    assert_eq!(sender.abort_gap(), None);
    assert_eq!(sender.poll(NOW), Err(Error::Transmit(TxError::Cancelled)));

    let rx = registry
        .open::<Isotp>(CONTRACT_VERSION, receive())
        .unwrap();
    let receiver = registry.get_mut::<Isotp>(rx).unwrap();
    let ff = classic(0x700, &[0x10, 9, 1, 2, 3, 4, 5, 6]);
    assert!(matches!(
        receiver.observe(&event(route(), ff), NOW),
        Ok(Observation::Receive(RxEvent::InProgress(_)))
    ));
    assert!(matches!(receiver.poll(NOW), Ok(Action::Frame { .. })));
    assert_eq!(
        receiver.abort_gap(),
        Some(Progress {
            received: 6,
            total: 9,
        })
    );
    assert_eq!(receiver.poll(NOW), Err(Error::Receive(RxError::CaptureGap)));

    registry.close(rx).unwrap();
    let rx = registry
        .open::<Isotp>(CONTRACT_VERSION, receive())
        .unwrap();
    let receiver = registry.get_mut::<Isotp>(rx).unwrap();
    receiver.observe(&event(route(), ff), NOW).unwrap();
    assert_eq!(
        receiver.poll(Duration::from_secs(1)),
        Err(Error::Receive(RxError::FlowTimeout))
    );
}
