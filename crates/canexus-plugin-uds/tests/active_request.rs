//! One active request against the simulated ECU on an in-memory bus.

use std::time::Duration;

use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    uds::{
        Authorization, DidAccess, DidEntry, DtcRecord, Nrc, ReadDtc, Request, Response,
        ServerConfig, SessionType, UdsError, VirtualServer,
    },
    SourceId,
};
use canexus_plugin_isotp::receive::RxError;
use canexus_plugin_uds::{
    session::{
        keep_alive_frame, unknown_did_length, ActiveRequest, Failure, Format, Progress, Report,
    },
    sim::{SimulatedEcu, SESSION_TIMEOUT},
    Route,
};

const CHANNEL: ChannelId = ChannelId::new(2);

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn route() -> Route {
    Route::conventional(CHANNEL, 0).unwrap()
}

fn did(did: u16, data: Vec<u8>, writable: bool) -> DidEntry {
    DidEntry {
        did,
        data,
        access: if writable {
            DidAccess::Writable {
                extended_only: true,
            }
        } else {
            DidAccess::ReadOnly
        },
    }
}

fn config() -> ServerConfig {
    ServerConfig {
        dids: vec![
            did(0xf190, b"WCNX0DEMO00000001".to_vec(), false),
            did(0x0100, vec![1, 2, 3], true),
            did(0x0200, vec![0x5a; 4000], true),
        ],
        dtcs: vec![DtcRecord {
            code: 0x012345,
            status: 0x09,
        }],
        ..ServerConfig::default()
    }
}

/// Bus with one capture sequence. Frames are captured in sending order.
struct Bench {
    ecu: Option<SimulatedEcu>,
    format: Format,
    now: Duration,
    sequence: u64,
}

impl Bench {
    fn new(config: ServerConfig) -> Self {
        Self {
            ecu: SimulatedEcu::new(route(), VirtualServer::new(config)),
            format: Format::Classic,
            now: ms(100),
            sequence: 0,
        }
    }

    fn event(&mut self, direction: EventDirection, frame: CanFrame) -> Observed<CanFrame> {
        self.sequence += 1;
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: self.sequence,
            },
            channel: CHANNEL,
            timestamp: EventTimestamp::new(
                self.now.as_nanos() as u64,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value: frame,
        }
    }

    fn begin(&self, request: Request, authorization: &Authorization) -> ActiveRequest {
        let lengths = vec![(0xf190, 17)];
        ActiveRequest::begin(
            route(),
            self.format,
            request,
            authorization,
            ms(500),
            lengths,
            self.now,
        )
        .unwrap()
    }

    /// One pass per millisecond until the request ends.
    fn finish(&mut self, mut active: ActiveRequest) -> Report {
        for _ in 0..40_000 {
            if active.report().is_some() {
                return active.into_report().unwrap();
            }
            self.now += ms(1);
            let mut captured = Vec::new();
            if let Some(frame) = active.poll(self.now) {
                active.confirm(self.now);
                captured.push(self.event(EventDirection::Tx, frame));
                if let Some(ecu) = &mut self.ecu {
                    ecu.on_frame(&frame, self.now);
                }
            }
            while let Some(frame) = self.ecu.as_mut().and_then(|ecu| ecu.poll(self.now)) {
                captured.push(self.event(EventDirection::Rx, frame));
            }
            for event in captured {
                active.observe(&event, self.now);
            }
        }
        panic!("the request never ended");
    }

    fn run(&mut self, request: Request, authorization: &Authorization) -> Report {
        let active = self.begin(request, authorization);
        self.finish(active)
    }
}

fn read(dids: &[u16]) -> Request {
    Request::ReadDataByIdentifier {
        dids: dids.to_vec(),
    }
}

fn all() -> Authorization {
    Authorization::read_only().with_state_changing()
}

#[test]
fn a_segmented_response_is_received_with_flow_control_and_bus_times() {
    let mut bench = Bench::new(config());
    let report = bench.run(read(&[0xf190]), &Authorization::read_only());
    assert_eq!(report.response_bytes[..3], [0x62, 0xf1, 0x90]);
    assert_eq!(&report.response_bytes[3..], b"WCNX0DEMO00000001");
    // Request, first frame, flow control and two consecutive frames.
    let directions: Vec<_> = report.frames.iter().map(|f| f.direction).collect();
    assert_eq!(
        directions,
        [
            EventDirection::Tx,
            EventDirection::Rx,
            EventDirection::Tx,
            EventDirection::Rx,
            EventDirection::Rx,
        ]
    );
    assert_eq!(report.frames[2].frame.data()[0], 0x30);
    assert_eq!(report.first_response, Some(ms(10)));
    assert!(report.elapsed > report.first_response);
    // Payloads can hold security material.
    assert!(!format!("{report:?}").contains("0DEMO"));
}

#[test]
fn a_segmented_request_waits_for_the_flow_control_of_the_ecu() {
    let mut bench = Bench::new(config());
    let session = Request::SessionControl {
        session: SessionType::Extended,
        suppress_positive_response: false,
    };
    assert!(bench.run(session, &all()).result.is_ok());
    let data: Vec<u8> = (0..4000_u32).map(|i| i as u8).collect();
    let write = Request::WriteDataByIdentifier {
        did: 0x0200,
        data: data.clone(),
    };
    let report = bench.run(write, &all());
    assert_eq!(
        report.result,
        Ok(Some(Response::WriteDataByIdentifier { did: 0x0200 }))
    );
    let server = bench.ecu.as_ref().unwrap().server();
    assert_eq!(server.did_data(0x0200), Some(&data[..]));
    assert!(report.omitted > 0, "the frame list of a report is bounded");
}

#[test]
fn pending_answers_extend_the_wait_and_are_counted() {
    let mut bench = Bench::new(ServerConfig {
        // 400 ms of pending answers before the final one.
        pending: vec![(0x19, 2)],
        ..config()
    });
    let report = bench.run(
        Request::ReadDtcInformation(ReadDtc::ByStatusMask { mask: 0xff }),
        &Authorization::read_only(),
    );
    assert!(report.result.is_ok());
    assert_eq!(report.pending, 2);
    assert_eq!(report.first_response, Some(ms(10)));
    assert!(report.elapsed >= Some(ms(410)));
}

#[test]
fn a_negative_response_is_a_result_and_not_a_failure() {
    let mut bench = Bench::new(config());
    let report = bench.run(read(&[0x9999]), &Authorization::read_only());
    assert_eq!(
        report.result,
        Ok(Some(Response::Negative {
            sid: 0x22,
            nrc: Nrc::RequestOutOfRange
        }))
    );
}

#[test]
fn several_dids_need_known_lengths_and_keep_the_raw_answer() {
    let mut bench = Bench::new(config());
    let known = bench.run(read(&[0xf190, 0x0100]), &Authorization::read_only());
    assert!(known.result.is_ok());
    let unknown = bench.run(read(&[0x0100, 0xf190]), &Authorization::read_only());
    assert_eq!(
        unknown.result.as_ref().err().and_then(unknown_did_length),
        Some(0x0100)
    );
    assert_eq!(unknown.response_bytes[..6], [0x62, 1, 0, 1, 2, 3]);
}

#[test]
fn an_unauthorized_request_never_proposes_a_frame() {
    let request = Request::WriteDataByIdentifier {
        did: 0x0100,
        data: vec![1],
    };
    let refused = ActiveRequest::begin(
        route(),
        Format::Classic,
        request,
        &Authorization::read_only(),
        ms(500),
        Vec::new(),
        ms(0),
    );
    assert!(matches!(
        refused.err(),
        Some(Failure::Uds(UdsError::NotAuthorized { sid: 0x2e }))
    ));
}

#[test]
fn silence_is_a_timeout_and_a_missing_echo_is_named() {
    let mut bench = Bench::new(config());
    bench.ecu = None;
    let report = bench.run(read(&[0xf190]), &Authorization::read_only());
    assert_eq!(report.result, Err(Failure::Uds(UdsError::P2Timeout)));

    let mut active = bench.begin(read(&[0xf190]), &Authorization::read_only());
    active.poll(bench.now).unwrap();
    active.confirm(bench.now);
    active.poll(bench.now + ms(999));
    assert!(active.report().is_none());
    active.poll(bench.now + ms(1000));
    assert_eq!(active.into_report().unwrap().result, Err(Failure::NotOnBus));
}

#[test]
fn the_response_time_starts_with_a_late_echo() {
    let mut bench = Bench::new(config());
    let mut active = bench.begin(read(&[0x0100]), &Authorization::read_only());
    let frame = active.poll(bench.now).unwrap();
    active.confirm(bench.now);
    // The capture delivers the request 700 ms later; the timeout is 500 ms.
    bench.now += ms(700);
    assert_eq!(active.poll(bench.now), None);
    let echo = bench.event(EventDirection::Tx, frame);
    active.observe(&echo, bench.now);
    active.poll(bench.now + ms(499));
    assert!(active.report().is_none());
    active.poll(bench.now + ms(500));
    let result = active.into_report().unwrap().result;
    assert_eq!(result, Err(Failure::Uds(UdsError::P2Timeout)));
}

#[test]
fn an_answer_to_an_earlier_request_is_not_taken() {
    let mut bench = Bench::new(config());
    let mut active = bench.begin(read(&[0x0100]), &Authorization::read_only());
    let late = CanFrame::new(
        route().response,
        CanFrameFlags::CLASSIC,
        8,
        &[6, 0x62, 1, 0, 9, 9, 9, 0],
    )
    .unwrap();
    let late = bench.event(EventDirection::Rx, late);
    let frame = active.poll(bench.now).unwrap();
    active.observe(&late, bench.now);
    active.confirm(bench.now);
    let echo = bench.event(EventDirection::Tx, frame);
    active.observe(&echo, bench.now);
    assert_eq!(active.progress(), Progress::Waiting { pending: 0 });
    assert!(active.report().is_none());
}

#[test]
fn an_answer_captured_before_the_adapter_report_is_kept() {
    let mut bench = Bench::new(config());
    let mut active = bench.begin(read(&[0x0100]), &Authorization::read_only());
    let frame = active.poll(bench.now).unwrap();
    let echo = bench.event(EventDirection::Tx, frame);
    active.observe(&echo, bench.now);
    let answer = CanFrame::new(
        route().response,
        CanFrameFlags::CLASSIC,
        8,
        &[6, 0x62, 1, 0, 1, 2, 3, 0],
    )
    .unwrap();
    let answer = bench.event(EventDirection::Rx, answer);
    active.observe(&answer, bench.now);
    assert!(active.report().is_none());
    active.confirm(bench.now);
    assert!(active.into_report().unwrap().result.is_ok());
}

#[test]
fn another_tester_ends_the_request_but_its_keep_alive_does_not() {
    let mut bench = Bench::new(config());
    let mut active = bench.begin(read(&[0xf190]), &Authorization::read_only());
    let frame = active.poll(bench.now).unwrap();
    active.confirm(bench.now);
    let echo = bench.event(EventDirection::Tx, frame);
    active.observe(&echo, bench.now);
    let alive = keep_alive_frame(route(), Format::Classic).unwrap();
    let alive = bench.event(EventDirection::Rx, alive);
    active.observe(&alive, bench.now);
    assert!(active.report().is_none());
    let foreign = bench.event(EventDirection::Rx, frame);
    active.observe(&foreign, bench.now);
    assert_eq!(
        active.into_report().unwrap().result,
        Err(Failure::OtherSender)
    );
}

#[test]
fn a_lost_consecutive_frame_never_becomes_a_value() {
    let mut bench = Bench::new(config());
    let mut active = bench.begin(read(&[0x0200]), &Authorization::read_only());
    let mut received = 0;
    for _ in 0..2_000 {
        bench.now += ms(1);
        let mut captured = Vec::new();
        if let Some(frame) = active.poll(bench.now) {
            active.confirm(bench.now);
            captured.push(bench.event(EventDirection::Tx, frame));
            bench.ecu.as_mut().unwrap().on_frame(&frame, bench.now);
        }
        while let Some(frame) = bench.ecu.as_mut().unwrap().poll(bench.now) {
            received += 1;
            if received != 5 {
                captured.push(bench.event(EventDirection::Rx, frame));
            }
        }
        for event in captured {
            active.observe(&event, bench.now);
        }
    }
    assert!(matches!(
        active.into_report().unwrap().result,
        Err(Failure::Response(_))
    ));
}

#[test]
fn the_simulated_session_ends_without_keep_alive() {
    let mut bench = Bench::new(config());
    let session = Request::SessionControl {
        session: SessionType::Extended,
        suppress_positive_response: false,
    };
    assert!(bench.run(session, &all()).result.is_ok());
    let ecu = bench.ecu.as_mut().unwrap();
    bench.now += SESSION_TIMEOUT - ms(100);
    ecu.on_frame(
        &keep_alive_frame(route(), Format::Classic).unwrap(),
        bench.now,
    );
    bench.now += SESSION_TIMEOUT - ms(100);
    assert!(ecu.poll(bench.now).is_none());
    assert_eq!(ecu.server().session(), SessionType::Extended);
    bench.now += ms(100);
    assert!(ecu.poll(bench.now).is_none());
    assert_eq!(ecu.server().session(), SessionType::Default);
}

const FD: Format = Format::Fd {
    bit_rate_switch: true,
};

#[test]
fn can_fd_carries_long_requests_and_answers_in_64_byte_frames() {
    let mut bench = Bench::new(config());
    bench.format = FD;
    let vin = bench.run(read(&[0xf190]), &Authorization::read_only());
    assert_eq!(&vin.response_bytes[3..], b"WCNX0DEMO00000001");
    // 20 bytes and the 2-byte header fit one frame of 24 bytes.
    let lengths = |report: &Report| -> Vec<_> {
        let frames = report.frames.iter();
        frames.map(|f| f.frame.data().len()).collect()
    };
    assert_eq!(lengths(&vin), [8, 24]);
    assert!(vin.frames.iter().all(|f| {
        let flags = f.frame.flags();
        flags.format == CanFormat::Fd && flags.bit_rate_switch
    }));

    let session = Request::SessionControl {
        session: SessionType::Extended,
        suppress_positive_response: false,
    };
    assert!(bench.run(session, &all()).result.is_ok());
    let data: Vec<u8> = (0..4000_u32).map(|i| i as u8).collect();
    let write = Request::WriteDataByIdentifier {
        did: 0x0200,
        data: data.clone(),
    };
    let report = bench.run(write, &all());
    assert!(report.result.is_ok(), "{:?}", report.result);
    // 4003 bytes: 62 in the first frame, 63 in each of 63 further ones.
    assert_eq!(report.frames.len(), 1 + 1 + 63 + 1);
    let server = bench.ecu.as_ref().unwrap().server();
    assert_eq!(server.did_data(0x0200), Some(&data[..]));
    let long = bench.run(read(&[0x0200]), &Authorization::read_only());
    assert_eq!(&long.response_bytes[3..], &data[..]);

    // The ECU follows the format of each request.
    bench.format = Format::Classic;
    let classic = bench.run(read(&[0xf190]), &Authorization::read_only());
    assert_eq!(lengths(&classic), [8; 5]);
}

#[test]
fn an_error_state_indicator_in_the_echo_is_not_another_sender() {
    let mut bench = Bench::new(config());
    bench.format = FD;
    let mut active = bench.begin(read(&[0xf190]), &Authorization::read_only());
    let frame = active.poll(bench.now).unwrap();
    active.confirm(bench.now);
    let flags = CanFrameFlags {
        error_state_indicator: true,
        ..frame.flags()
    };
    let echo = CanFrame::new(frame.id(), flags, frame.dlc(), frame.data()).unwrap();
    let echo = bench.event(EventDirection::Tx, echo);
    active.observe(&echo, bench.now);
    assert!(active.report().is_none());
}

#[test]
fn an_answer_in_the_other_can_format_is_named_and_not_decoded() {
    let mut bench = Bench::new(config());
    bench.format = FD;
    let mut active = bench.begin(read(&[0x0100]), &Authorization::read_only());
    let frame = active.poll(bench.now).unwrap();
    active.confirm(bench.now);
    let echo = bench.event(EventDirection::Tx, frame);
    active.observe(&echo, bench.now);
    let data = [6, 0x62, 1, 0, 1, 2, 3, 0];
    let answer = CanFrame::new(route().response, CanFrameFlags::CLASSIC, 8, &data).unwrap();
    let answer = bench.event(EventDirection::Rx, answer);
    active.observe(&answer, bench.now);
    assert_eq!(
        active.into_report().unwrap().result,
        Err(Failure::Response(RxError::FormatMismatch))
    );
}
