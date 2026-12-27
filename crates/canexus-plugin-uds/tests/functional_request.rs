//! Requests to all ECUs of a channel against several simulated ones.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    uds::{
        Authorization, DidAccess, DidEntry, Request, ServerConfig, SessionType, UdsError,
        VirtualServer,
    },
    SourceId,
};
use canexus_plugin_uds::{
    conversation::Conversation,
    session::{Failure, Format, Progress, Report},
    sim::SimulatedEcu,
    Route,
};
use std::time::Duration;

const CHANNEL: ChannelId = ChannelId::new(0);
const TIMEOUT: Duration = Duration::from_millis(100);

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn ecu(route: Route, vin: &[u8], pending: Vec<(u8, u8)>) -> SimulatedEcu {
    let config = ServerConfig {
        dids: vec![DidEntry {
            did: 0xf190,
            data: vin.to_vec(),
            access: DidAccess::ReadOnly,
        }],
        pending,
        ..ServerConfig::default()
    };
    SimulatedEcu::new(route, VirtualServer::new(config)).unwrap()
}

fn conventional(index: u16) -> Route {
    Route::conventional(CHANNEL, index).unwrap()
}

struct Bench {
    ecus: Vec<SimulatedEcu>,
    now: Duration,
    sequence: u64,
    sent: Vec<CanFrame>,
}

impl Bench {
    fn new(ecus: Vec<SimulatedEcu>) -> Self {
        Self {
            ecus,
            now: ms(100),
            sequence: 0,
            sent: Vec::new(),
        }
    }

    fn event(&mut self, direction: EventDirection, value: CanFrame) -> Observed<CanFrame> {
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
            value,
        }
    }

    fn begin(&self, extended: bool, request: Request) -> Conversation {
        Conversation::begin(
            Route::all_ecus(CHANNEL, extended).unwrap(),
            Format::Classic,
            request,
            &Authorization::read_only().with_state_changing(),
            TIMEOUT,
            Vec::new(),
            self.now,
        )
        .unwrap()
    }

    fn step(&mut self, active: &mut Conversation) {
        self.now += ms(1);
        let mut captured = Vec::new();
        if let Some(frame) = active.poll(self.now) {
            assert!(active.poll(self.now).is_none(), "one frame at a time");
            active.confirm(self.now);
            self.sent.push(frame);
            captured.push(self.event(EventDirection::Tx, frame));
            for ecu in &mut self.ecus {
                ecu.on_frame(&frame, self.now);
            }
        }
        // The answers of the ECUs mix on the bus.
        for index in 0..self.ecus.len() {
            if let Some(frame) = self.ecus[index].poll(self.now) {
                captured.push(self.event(EventDirection::Rx, frame));
            }
        }
        for event in captured {
            active.observe(&event, self.now);
        }
    }

    fn run(&mut self, extended: bool, request: Request) -> Vec<Report> {
        let mut active = self.begin(extended, request);
        for _ in 0..10_000 {
            if active.finished() {
                return active.into_reports();
            }
            self.step(&mut active);
        }
        panic!("the request never ended");
    }
}

fn read(did: u16) -> Request {
    Request::ReadDataByIdentifier { dids: vec![did] }
}

#[test]
fn every_ecu_gets_its_own_flow_control_and_report() {
    let vins: [&[u8]; 3] = [b"AAAAAAAAAAAAAAAA1", b"BBBBBBBBBBBBBBBB2", b"C3"];
    let mut bench = Bench::new(vec![
        ecu(conventional(0), vins[0], vec![]),
        ecu(conventional(1), vins[1], vec![]),
        // Needs far longer than the reply timeout, but says so in time.
        ecu(conventional(7), vins[2], vec![(0x22, 2)]),
    ]);
    let reports = bench.run(false, read(0xf190));
    assert_eq!(reports.len(), 3);
    for (report, (index, vin)) in reports.iter().zip([0, 1, 7].into_iter().zip(vins)) {
        assert_eq!(report.route, conventional(index));
        assert!(report.result.is_ok(), "{:?}", report.result);
        assert_eq!(&report.response_bytes[3..], vin);
        assert_eq!(report.frames[0].frame.id().raw(), 0x7df);
        assert_eq!(report.first_response, Some(ms(10)));
    }
    assert_eq!(reports[2].pending, 2);
    // One request, then one flow control to each ECU with a long answer.
    let ids: Vec<_> = bench.sent.iter().map(|frame| frame.id().raw()).collect();
    assert_eq!(ids, [0x7df, 0x7e0, 0x7e1]);
}

#[test]
fn extended_identifiers_use_their_own_functional_address() {
    let route = Route {
        channel: CHANNEL,
        request: CanId::extended(0x18da_10f1).unwrap(),
        response: CanId::extended(0x18da_f110).unwrap(),
    };
    let mut bench = Bench::new(vec![
        ecu(route, b"AAAAAAAAAAAAAAAA1", vec![]),
        ecu(conventional(0), b"11", vec![]),
    ]);
    let reports = bench.run(true, read(0xf190));
    assert_eq!(reports.len(), 1, "the 11-bit ECU does not take part");
    assert_eq!(reports[0].route, route);
    assert!(reports[0].result.is_ok());
    let ids: Vec<_> = bench.sent.iter().map(|frame| frame.id().raw()).collect();
    assert_eq!(ids, [0x18db_33f1, 0x18da_10f1]);
}

#[test]
fn silence_and_suppressed_answers_end_with_one_report() {
    let mut bench = Bench::new(vec![ecu(conventional(0), b"1", vec![])]);
    // An ECU without this DID does not answer a request to all.
    let reports = bench.run(false, read(0x9999));
    assert_eq!(reports.len(), 1);
    assert!(reports[0].route.is_functional());
    assert_eq!(reports[0].result, Err(Failure::Uds(UdsError::P2Timeout)));

    let session = Request::SessionControl {
        session: SessionType::Extended,
        suppress_positive_response: true,
    };
    let reports = bench.run(false, session);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].result, Ok(None));
    assert_eq!(bench.ecus[0].server().session(), SessionType::Extended);
}

#[test]
fn a_request_with_several_frames_or_without_permission_is_refused() {
    let begin = |format, request: Request, authorization: Authorization| {
        Conversation::begin(
            Route::all_ecus(CHANNEL, false).unwrap(),
            format,
            request,
            &authorization,
            TIMEOUT,
            Vec::new(),
            Duration::ZERO,
        )
        .err()
    };
    let long = Request::ReadDataByIdentifier {
        dids: vec![1, 2, 3, 4],
    };
    let read_only = Authorization::read_only;
    assert_eq!(
        begin(Format::Classic, long.clone(), read_only()),
        Some(Failure::NotSingleFrame)
    );
    let fd = Format::Fd {
        bit_rate_switch: false,
    };
    assert_eq!(begin(fd, long, read_only()), None);
    let clear = Request::ClearDiagnosticInformation { group: 0xff_ffff };
    assert!(matches!(
        begin(Format::Classic, clear, read_only()),
        Some(Failure::Uds(UdsError::NotAuthorized { .. }))
    ));
}

#[test]
fn stop_and_another_tester_keep_complete_answers_only() {
    for other_tester in [false, true] {
        let mut bench = Bench::new(vec![
            ecu(conventional(0), b"1", vec![]),
            ecu(conventional(1), b"BBBBBBBBBBBBBBBB2", vec![(0x22, 1)]),
        ]);
        let mut active = bench.begin(false, read(0xf190));
        for _ in 0..50 {
            bench.step(&mut active);
        }
        assert_eq!(active.progress(), Progress::Collecting { ecus: 2 });
        assert!(!active.finished());
        let expected = if other_tester {
            let id = CanId::standard(0x7df).unwrap();
            let flags = CanFrameFlags::CLASSIC;
            // Its TesterPresent has no answer and changes nothing.
            for (data, ends) in [([2, 0x3e, 0x80], false), ([2, 0x10, 0x03], true)] {
                let frame = CanFrame::new(id, flags, 3, &data).unwrap();
                let frame = bench.event(EventDirection::Rx, frame);
                active.observe(&frame, bench.now);
                assert_eq!(active.finished(), ends);
            }
            Failure::OtherSender
        } else {
            active.cancel("stop");
            Failure::Cancelled("stop".into())
        };
        assert!(active.finished() && active.poll(bench.now).is_none());
        let reports = active.into_reports();
        assert!(reports[0].result.is_ok());
        assert_eq!(reports[1].result, Err(expected));
    }
}
