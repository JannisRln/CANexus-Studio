//! Deterministic UDS/ISO-TP interoperation using the actual Core state machines.

use std::time::Duration;

use canexus_core::can::isotp::receive::{ActiveReceiver, FlowPoll, RxConfig, RxEvent, RxStatus};
use canexus_core::can::isotp::transmit::{Padding, Poll as TxPoll, Sender, TxConfig, TxLink};
use canexus_core::can::isotp::{decode, Addressing, Pci, SeparationTime};
use canexus_core::can::{CanFrameFlags, CanId};
use canexus_core::uds::{
    Error, Event, Limits, Nrc, Poll, Positive, Response, Service, Status, Transaction,
};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

#[derive(Clone, Copy)]
struct Route {
    data_id: u16,
    flow_id: u16,
    flags: CanFrameFlags,
    dlc: u8,
    data_address: Addressing,
    flow_address: Addressing,
}

impl Route {
    fn reverse(self) -> Self {
        Self {
            data_id: self.flow_id,
            flow_id: self.data_id,
            data_address: self.flow_address,
            flow_address: self.data_address,
            ..self
        }
    }

    fn link(self, id: u16, addressing: Addressing, dlc: u8) -> TxLink {
        TxLink::new(
            CanId::standard(id).unwrap(),
            addressing,
            self.flags,
            dlc,
            Padding::Minimal(0xaa),
        )
        .unwrap()
    }

    fn sender(self, payload: &[u8], now: Duration) -> Sender<'_> {
        Sender::new(
            TxConfig {
                link: self.link(self.data_id, self.data_address, self.dlc),
                flow_id: CanId::standard(self.flow_id).unwrap(),
                flow_addressing: self.flow_address,
                max_payload: 4096,
                flow_timeout: ms(100),
                confirmation_timeout: ms(50),
                max_wait_frames: 0,
            },
            payload,
            now,
        )
        .unwrap()
    }

    fn receiver(self, buffer: &mut [u8], now: Duration) -> ActiveReceiver<'_> {
        ActiveReceiver::new(
            RxConfig {
                data_id: CanId::standard(self.data_id).unwrap(),
                data_addressing: self.data_address,
                flow_link: self.link(self.flow_id, self.flow_address, 8),
                block_size: 3,
                separation_time: SeparationTime::Milliseconds(2),
                flow_timeout: ms(50),
                consecutive_timeout: ms(100),
            },
            buffer,
            now,
        )
        .unwrap()
    }
}

fn routes() -> [Route; 4] {
    let classic = Route {
        data_id: 0x700,
        flow_id: 0x708,
        flags: CanFrameFlags::CLASSIC,
        dlc: 8,
        data_address: Addressing::Normal,
        flow_address: Addressing::Normal,
    };
    let fd = Route {
        flags: CanFrameFlags::FD,
        dlc: 15,
        ..classic
    };
    let prefixed = Route {
        data_address: Addressing::Prefix(0xa1),
        flow_address: Addressing::Prefix(0xa2),
        ..classic
    };
    [
        classic,
        fd,
        prefixed,
        Route {
            flags: CanFrameFlags::FD,
            dlc: 15,
            ..prefixed
        },
    ]
}

fn limits() -> Limits {
    Limits {
        send_timeout: ms(1000),
        p2: ms(50),
        p2_star: ms(200),
        response_transfer_timeout: ms(3000),
        overall_timeout: ms(5000),
        max_pending: 2,
        max_request_bytes: 4096,
        max_response_bytes: 4096,
    }
}

/// A test-only in-memory wire. Every flow-control and data frame is generated
/// by the actual sender/receiver; time advances without sleeping.
fn exchange(
    route: Route,
    payload: &[u8],
    start: Duration,
    mut on_first_fragment: impl FnMut(&[u8], Duration),
) -> (Vec<u8>, Duration) {
    let mut buffer = vec![0; payload.len()];
    let mut rx = route.receiver(&mut buffer, start);
    let mut tx = route.sender(payload, start);
    for elapsed in 0..5000 {
        let now = start + ms(elapsed);
        if let FlowPoll::Frame { index, frame } = rx.poll_flow(now).unwrap() {
            rx.confirm_flow(index, now).unwrap();
            assert!(tx.on_flow_control(&frame, now).unwrap());
        }
        if let TxPoll::Frame { index, frame } = tx.poll(now).unwrap() {
            tx.confirm_sent(index, now).unwrap();
            match rx.on_frame(&frame, now).unwrap() {
                RxEvent::InProgress(_) => {
                    if let Pci::First { data, .. } = decode(&frame, route.data_address).unwrap() {
                        on_first_fragment(data, now);
                    }
                }
                RxEvent::Complete(data) => {
                    assert_eq!(tx.confirmed_bytes(), payload.len());
                    let data = data.to_vec();
                    assert_eq!(rx.status(), RxStatus::Complete);
                    return (data, now);
                }
                other => panic!("unexpected receive event: {other:?}"),
            }
        }
    }
    panic!("virtual wire did not complete");
}

#[test]
fn pending_then_segmented_did_response_crosses_p2_star_only_after_matching_start() {
    for route in routes() {
        let mut storage = [0; 8];
        let req = Service::ReadDid(0xf190).encode(&mut storage).unwrap();
        let mut uds = Transaction::new(req, limits(), ms(0)).unwrap();
        let Poll::Request(request) = uds.poll(ms(0)).unwrap() else {
            panic!("expected request");
        };
        let (ecu_request, sent) = exchange(route, request, ms(5), |_, _| {});
        assert_eq!(ecu_request, [0x22, 0xf1, 0x90]);
        uds.confirm_sent(sent).unwrap();
        let (pending, pending_at) = exchange(
            route.reverse(),
            &[0x7f, 0x22, 0x78],
            sent + ms(49),
            |_, _| {},
        );
        assert_eq!(
            uds.on_response(&pending, pending_at),
            Ok(Event::Pending { count: 1 })
        );
        let mut response = vec![0x55; 4096];
        response[..3].copy_from_slice(&[0x62, 0xf1, 0x90]);
        let (received, done) = exchange(
            route.reverse(),
            &response,
            pending_at + ms(199),
            |prefix, now| {
                assert!(uds.response_started(prefix, now).unwrap());
                assert_eq!(uds.status(), Status::Receiving);
            },
        );
        assert!(done >= pending_at + limits().p2_star);
        assert_eq!(
            uds.on_response(&received, done),
            Ok(Event::Complete(Response::Positive {
                raw: &received,
                detail: Positive::ReadDid {
                    did: 0xf190,
                    record: &response[3..],
                },
            }))
        );
        assert_eq!(uds.status(), Status::Complete);
    }
}

#[test]
fn segmented_write_request_starts_p2_after_last_confirmed_cf() {
    for route in routes() {
        let record = [0x42; 130];
        let mut storage = [0; 133];
        let req = Service::WriteDid {
            did: 0x1234,
            record: &record,
        }
        .encode(&mut storage)
        .unwrap();
        let mut uds = Transaction::new(req, limits(), ms(0)).unwrap();
        let Poll::Request(request) = uds.poll(ms(0)).unwrap() else {
            panic!("expected request");
        };
        let (ecu_request, sent) = exchange(route, request, ms(60), |_, _| {});
        assert_eq!(&ecu_request[..3], &[0x2e, 0x12, 0x34]);
        assert_eq!(&ecu_request[3..], &record);
        assert!(sent > limits().p2);
        uds.confirm_sent(sent).unwrap();
        let (response, done) = exchange(
            route.reverse(),
            &[0x6e, 0x12, 0x34],
            sent + ms(49),
            |_, _| {},
        );
        assert_eq!(
            uds.on_response(&response, done),
            Ok(Event::Complete(Response::Positive {
                raw: &response,
                detail: Positive::WriteDid(0x1234),
            }))
        );
    }
}

#[test]
fn virtual_negative_response_is_not_a_transport_failure() {
    for route in routes() {
        let mut storage = [0; 8];
        let req = Service::ReadDid(0x1234).encode(&mut storage).unwrap();
        let mut uds = Transaction::new(req, limits(), ms(0)).unwrap();
        let Poll::Request(request) = uds.poll(ms(0)).unwrap() else {
            panic!("expected request");
        };
        let (_, sent) = exchange(route, request, ms(0), |_, _| {});
        uds.confirm_sent(sent).unwrap();
        let (response, done) = exchange(
            route.reverse(),
            &[0x7f, 0x22, 0x31],
            sent + ms(1),
            |_, _| {},
        );
        assert_eq!(
            uds.on_response(&response, done),
            Ok(Event::Complete(Response::Negative {
                raw: &response,
                sid: 0x22,
                nrc: Nrc(0x31),
            }))
        );
        assert_eq!(uds.status(), Status::Complete);
    }
}

#[test]
fn missing_consecutive_frame_never_exposes_partial_uds_response() {
    let route = routes()[0];
    let mut storage = [0; 8];
    let req = Service::ReadDid(0xf190).encode(&mut storage).unwrap();
    let mut uds = Transaction::new(req, limits(), ms(0)).unwrap();
    let Poll::Request(request) = uds.poll(ms(0)).unwrap() else {
        panic!("expected request");
    };
    let (_, sent) = exchange(route, request, ms(0), |_, _| {});
    uds.confirm_sent(sent).unwrap();

    let response_route = route.reverse();
    let mut response = [0x55; 20];
    response[..3].copy_from_slice(&[0x62, 0xf1, 0x90]);
    let mut buffer = [0; 20];
    let now = sent + ms(1);
    let mut tx = response_route.sender(&response, now);
    let mut rx = response_route.receiver(&mut buffer, now);
    let TxPoll::Frame { index, frame } = tx.poll(now).unwrap() else {
        panic!("expected FF");
    };
    tx.confirm_sent(index, now).unwrap();
    assert!(matches!(
        rx.on_frame(&frame, now),
        Ok(RxEvent::InProgress(_))
    ));
    let Pci::First { data, .. } = decode(&frame, response_route.data_address).unwrap() else {
        panic!("expected FF data");
    };
    assert!(uds.response_started(data, now).unwrap());
    let FlowPoll::Frame { index, frame } = rx.poll_flow(now).unwrap() else {
        panic!("expected CTS");
    };
    rx.confirm_flow(index, now).unwrap();
    assert!(tx.on_flow_control(&frame, now).unwrap());
    // Drop all subsequent data frames on the virtual wire.
    assert!(matches!(
        rx.tick(now + ms(100)),
        Err(canexus_core::can::isotp::receive::RxError::ConsecutiveTimeout)
    ));
    assert_eq!(rx.progress(), None);
    uds.transport_failed();
    assert_eq!(uds.tick(now + ms(100)), Err(Error::TransportFailure));
    assert_eq!(uds.poll(now + ms(101)), Err(Error::TransportFailure));
}
