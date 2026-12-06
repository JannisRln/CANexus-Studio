//! Client <-> virtual server over the active ISO-TP state machines.

use std::time::Duration;

use canexus_core::can::isotp::receive::{ActiveReceiver, FlowPoll, RxConfig, RxEvent};
use canexus_core::can::isotp::transmit::{Padding, Poll, Sender, TxConfig, TxLink};
use canexus_core::can::isotp::{decode, Addressing, Pci, SeparationTime};
use canexus_core::can::{CanFrameFlags, CanId};
use canexus_core::uds::{
    Authorization, Client, ClientConfig, DidAccess, DidEntry, DtcRecord, Nrc, ReadDtc, Request,
    Response, ServerConfig, SessionType, UdsError, VirtualServer,
};

const TESTER: u16 = 0x7e0;
const ECU: u16 = 0x7e8;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn id(value: u16) -> CanId {
    CanId::standard(value).unwrap()
}

fn link(value: u16) -> TxLink {
    TxLink::new(
        id(value),
        Addressing::Normal,
        CanFrameFlags::CLASSIC,
        8,
        Padding::Eight(0xcc),
    )
    .unwrap()
}

/// Moves one message through a virtual bus between ISO-TP sender and receiver.
/// Every frame costs 1 ms. Returns the received bytes and the end time.
fn transfer(from: u16, to: u16, message: &[u8], mut now: Duration) -> (Vec<u8>, Duration) {
    let mut sender = Sender::new(
        TxConfig {
            link: link(from),
            flow_id: id(to),
            flow_addressing: Addressing::Normal,
            max_payload: 4095,
            flow_timeout: ms(100),
            confirmation_timeout: ms(50),
            max_wait_frames: 2,
        },
        message,
        now,
    )
    .unwrap();
    let mut buffer = vec![0u8; 4095];
    let mut receiver = ActiveReceiver::new(
        RxConfig {
            data_id: id(from),
            data_addressing: Addressing::Normal,
            flow_link: link(to),
            block_size: 4,
            separation_time: SeparationTime::Milliseconds(0),
            flow_timeout: ms(100),
            consecutive_timeout: ms(100),
        },
        &mut buffer,
        now,
    )
    .unwrap();
    for _ in 0..10_000 {
        now += ms(1);
        if let Poll::Frame { index, frame } = sender.poll(now).unwrap() {
            let event = receiver.on_frame(&frame, now).unwrap();
            sender.confirm_sent(index, now).unwrap();
            if let RxEvent::Complete(data) = event {
                return (data.to_vec(), now);
            }
        }
        if let FlowPoll::Frame { index, frame } = receiver.poll_flow(now).unwrap() {
            receiver.confirm_flow(index, now).unwrap();
            assert!(sender.on_flow_control(&frame, now).unwrap());
        }
    }
    panic!("transfer did not finish");
}

struct Bench {
    client: Client,
    server: VirtualServer,
    now: Duration,
}

impl Bench {
    fn new(pending: Vec<(u8, u8)>) -> Self {
        let did_big: Vec<u8> = (0..200u8).collect();
        let server = VirtualServer::new(ServerConfig {
            dids: vec![
                DidEntry {
                    did: 0xf190,
                    data: did_big,
                    access: DidAccess::ReadOnly,
                },
                DidEntry {
                    did: 0x0100,
                    data: vec![1, 2, 3],
                    access: DidAccess::Writable {
                        extended_only: true,
                    },
                },
            ],
            dtcs: (0..40)
                .map(|n| DtcRecord {
                    code: 0x010000 + n,
                    status: 0x09,
                })
                .collect(),
            pending,
            ..ServerConfig::default()
        });
        Self {
            client: Client::new(
                ClientConfig {
                    p2: ms(50),
                    p2_star: ms(500),
                    confirmation_timeout: ms(50),
                    max_pending: 4,
                    ..ClientConfig::default()
                },
                ms(0),
            )
            .unwrap(),
            server,
            now: ms(0),
        }
    }

    /// Runs a full request/response exchange over virtual ISO-TP.
    fn call(&mut self, request: Request) -> Result<canexus_core::uds::Completed, UdsError> {
        let auth = Authorization::read_only().with_state_changing();
        let proposal = self.client.begin(&auth, request, self.now)?;
        let (received, end) = transfer(TESTER, ECU, &proposal.bytes, self.now);
        self.now = end;
        self.client.confirm_sent(self.now)?;
        let replies = self.server.handle(&received);
        for reply in replies {
            // Delivering each message costs bus time; pending NRCs are
            // spaced by 10 ms to simulate a busy server.
            self.now += ms(10);
            let (message, end) = transfer(ECU, TESTER, &reply, self.now);
            self.now = end;
            if let Some(done) = self.client.on_message(&message, self.now)? {
                return Ok(done);
            }
        }
        self.now += ms(60);
        match self.client.tick(self.now)? {
            canexus_core::uds::Tick::Done(done) => Ok(done),
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn multi_frame_did_response_round_trip() {
    let mut bench = Bench::new(vec![]);
    let done = bench
        .call(Request::ReadDataByIdentifier { dids: vec![0xf190] })
        .unwrap();
    assert_eq!(done.response_bytes.len(), 203);
    let Some(Response::ReadDataByIdentifier { records }) = &done.response else {
        panic!("{done:?}");
    };
    assert_eq!(records[0].did, 0xf190);
    assert_eq!(records[0].data, (0..200u8).collect::<Vec<_>>());
    assert_eq!(done.request_bytes, [0x22, 0xf1, 0x90]);
}

#[test]
fn segmented_response_start_allows_completion_after_p2() {
    let mut bench = Bench::new(vec![]);
    bench.client = Client::new(
        ClientConfig {
            p2: ms(5),
            ..ClientConfig::default()
        },
        ms(0),
    )
    .unwrap();
    let proposal = bench
        .client
        .begin(
            &Authorization::read_only(),
            Request::ReadDataByIdentifier { dids: vec![0xf190] },
            bench.now,
        )
        .unwrap();
    let (request, request_end) = transfer(TESTER, ECU, &proposal.bytes, bench.now);
    bench.now = request_end;
    bench.client.confirm_sent(bench.now).unwrap();
    let response = bench.server.handle(&request).remove(0);
    assert!(response.len() > 7);

    let mut sender = Sender::new(
        TxConfig {
            link: link(ECU),
            flow_id: id(TESTER),
            flow_addressing: Addressing::Normal,
            max_payload: 4095,
            flow_timeout: ms(100),
            confirmation_timeout: ms(50),
            max_wait_frames: 2,
        },
        &response,
        bench.now,
    )
    .unwrap();
    let mut buffer = vec![0u8; 4095];
    let mut receiver = ActiveReceiver::new(
        RxConfig {
            data_id: id(ECU),
            data_addressing: Addressing::Normal,
            flow_link: link(TESTER),
            block_size: 4,
            separation_time: SeparationTime::Milliseconds(0),
            flow_timeout: ms(100),
            consecutive_timeout: ms(100),
        },
        &mut buffer,
        bench.now,
    )
    .unwrap();
    let mut saw_first = false;
    let mut completed = None;
    for _ in 0..10_000 {
        bench.now += ms(1);
        if let Poll::Frame { index, frame } = sender.poll(bench.now).unwrap() {
            let event = receiver.on_frame(&frame, bench.now).unwrap();
            sender.confirm_sent(index, bench.now).unwrap();
            if matches!(event, RxEvent::InProgress(_)) && !saw_first {
                if let Pci::First { data, .. } = decode(&frame, Addressing::Normal).unwrap() {
                    assert!(bench.now < request_end + ms(5));
                    assert!(bench
                        .client
                        .on_response_start(data, bench.now, ms(100))
                        .unwrap());
                    saw_first = true;
                }
            }
            if let RxEvent::Complete(data) = event {
                completed = Some(data.to_vec());
                break;
            }
        }
        if let FlowPoll::Frame { index, frame } = receiver.poll_flow(bench.now).unwrap() {
            receiver.confirm_flow(index, bench.now).unwrap();
            assert!(sender.on_flow_control(&frame, bench.now).unwrap());
        }
    }
    assert!(saw_first, "ISO-TP First Frame was not observed");
    assert!(bench.now > request_end + ms(5), "response did not cross P2");
    let complete = completed.expect("segmented response completes");
    let done = bench
        .client
        .on_message(&complete, bench.now)
        .unwrap()
        .unwrap();
    assert_eq!(done.response_bytes, response);
    assert_eq!(done.elapsed, bench.now - request_end);
}

#[test]
fn session_write_and_pending_over_isotp() {
    let mut bench = Bench::new(vec![(0x2e, 2)]);
    let write = Request::WriteDataByIdentifier {
        did: 0x0100,
        data: vec![9, 9, 9],
    };
    let denied = bench.call(write.clone()).unwrap();
    assert_eq!(
        denied.response.unwrap().nrc(),
        Some(Nrc::ServiceNotSupportedInActiveSession)
    );
    let session = bench
        .call(Request::SessionControl {
            session: SessionType::Extended,
            suppress_positive_response: false,
        })
        .unwrap();
    assert!(matches!(
        session.response,
        Some(Response::SessionControl {
            session: SessionType::Extended,
            ..
        })
    ));
    let written = bench.call(write).unwrap();
    assert_eq!(written.pending_count, 2);
    assert_eq!(
        written.response,
        Some(Response::WriteDataByIdentifier { did: 0x0100 })
    );
    assert_eq!(bench.server.did_data(0x0100), Some(&[9, 9, 9][..]));
}

#[test]
fn dtc_list_multi_frame_and_clear() {
    let mut bench = Bench::new(vec![]);
    let done = bench
        .call(Request::ReadDtcInformation(ReadDtc::ByStatusMask {
            mask: 0x08,
        }))
        .unwrap();
    let Some(Response::ReadDtcInformation(canexus_core::uds::DtcReport::List { dtcs, .. })) =
        done.response
    else {
        panic!()
    };
    assert_eq!(dtcs.len(), 40);
    let cleared = bench
        .call(Request::ClearDiagnosticInformation { group: 0xffffff })
        .unwrap();
    assert!(cleared.is_positive());
    assert!(bench.server.dtcs().is_empty());
}

#[test]
fn suppressed_tester_present_and_unknown_service_over_isotp() {
    let mut bench = Bench::new(vec![]);
    let tp = bench
        .call(Request::TesterPresent {
            suppress_positive_response: true,
        })
        .unwrap();
    assert_eq!(tp.response, None);
    let auth = Authorization::read_only().with_raw();
    let proposal = bench
        .client
        .begin(
            &auth,
            Request::Raw {
                sid: 0x85,
                data: vec![1],
            },
            bench.now,
        )
        .unwrap();
    assert_eq!(proposal.bytes, [0x85, 1]);
}
