//! Requests of CANexus and the answers of ECUs (REQ-J1939-007, -010).

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    protocol_plugin::j1939::{
        control::Answer,
        exchange::{BeginError, Exchange, Failure, Reply, Report, ANSWER_TIMEOUT, PACKET_TIMEOUT},
        request::{Request, GLOBAL_ADDRESS, NULL_ADDRESS},
        sim::SimulatedEcu,
        Name, Pgn,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::time::Duration;

const OWN: u8 = 0xf9;
const VIN: u32 = 0xfeec;
const NAME: Name = Name(0x8000_0A00_1230_0005);

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn request(pgn: u32, destination: u8) -> Request {
    Request {
        pgn: Pgn::new(pgn).unwrap(),
        source: OWN,
        destination,
        priority: 6,
    }
}

fn frame(id: u32, data: &[u8]) -> CanFrame {
    let id = CanId::extended(id).unwrap();
    CanFrame::new(id, CanFrameFlags::CLASSIC, data.len() as u8, data).unwrap()
}

struct Bench {
    exchange: Exchange,
    now: u64,
    sequence: u64,
    /// Data of the frames that CANexus sent.
    sent: Vec<Vec<u8>>,
}

impl Bench {
    fn new(pgn: u32, destination: u8) -> Self {
        Self {
            exchange: Exchange::begin(ChannelId::new(0), request(pgn, destination)).unwrap(),
            now: 0,
            sequence: 0,
            sent: Vec::new(),
        }
    }

    fn event(&mut self, direction: EventDirection, value: CanFrame) {
        self.sequence += 1;
        let event = Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: self.sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                self.now,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value,
        };
        self.exchange.observe(&event, ms(self.now));
    }

    fn receive(&mut self, id: u32, data: &[u8]) {
        self.event(EventDirection::Rx, frame(id, data));
    }

    /// Transmits everything that is proposed now.
    fn send(&mut self) -> Vec<CanFrame> {
        let mut frames = Vec::new();
        while let Some(frame) = self.exchange.poll(ms(self.now)) {
            self.sent.push(frame.data().to_vec());
            self.event(EventDirection::Tx, frame);
            frames.push(frame);
        }
        frames
    }

    fn run(&mut self, ecus: &mut [SimulatedEcu]) -> Report {
        for _ in 0..5000 {
            for frame in self.send() {
                ecus.iter_mut()
                    .for_each(|ecu| ecu.on_frame(&frame, ms(self.now)));
            }
            for ecu in &mut *ecus {
                while let Some(frame) = ecu.poll(ms(self.now)) {
                    self.event(EventDirection::Rx, frame);
                }
            }
            if let Some(report) = self.exchange.report() {
                return report;
            }
            self.now += 1;
        }
        panic!("the exchange did not end");
    }

    fn result(&self) -> Result<Reply, Failure> {
        self.exchange.report().expect("a report").result
    }
}

#[test]
fn an_ecu_answers_with_single_and_multi_frame_groups() {
    let mut ecu = [SimulatedEcu::new(0, NAME)];
    let mut bench = Bench::new(0xee00, 0);
    let report = bench.run(&mut ecu);
    assert_eq!(
        report.result,
        Ok(Reply::Payload(NAME.0.to_le_bytes().to_vec()))
    );
    assert!(report.at.is_some());

    let mut bench = Bench::new(VIN, 0);
    let vin = b"WCNX0DEMO00000001*".to_vec();
    assert_eq!(bench.run(&mut ecu).result, Ok(Reply::Payload(vin)));
    // Request, permission for all three packets, acknowledgement.
    assert_eq!(
        bench.sent,
        [
            vec![0xec, 0xfe, 0],
            vec![0x11, 3, 1, 0xff, 0xff, 0xec, 0xfe, 0],
            vec![0x13, 18, 0, 3, 0xff, 0xec, 0xfe, 0],
        ]
    );

    let mut bench = Bench::new(0xfee5, 0);
    assert_eq!(
        bench.run(&mut ecu).result,
        Err(Failure::Refused(Answer::Negative))
    );
}

#[test]
fn a_request_to_all_lists_who_answered_and_sends_nothing_else() {
    let mut ecus = [
        SimulatedEcu::new(3, NAME),
        SimulatedEcu::new(0, Name(NAME.0 + 1)),
    ];
    for pgn in [0xee00, VIN] {
        let mut bench = Bench::new(pgn, GLOBAL_ADDRESS);
        let report = bench.run(&mut ecus);
        assert_eq!(report.result, Ok(Reply::Senders(vec![3, 0])));
        assert_eq!(bench.sent.len(), 1);
    }
    let mut bench = Bench::new(VIN, GLOBAL_ADDRESS);
    assert_eq!(bench.run(&mut []).result, Err(Failure::NoAnswer));
}

#[test]
fn only_harmless_groups_and_usable_addresses_are_accepted() {
    let begin = |request| Exchange::begin(ChannelId::new(0), request).err();
    for pgn in [0xfecc, 0xfed3, 0xc300, 0xf004] {
        assert_eq!(
            begin(request(pgn, 0)),
            Some(BeginError::NotReadOnly(Pgn::new(pgn).unwrap()))
        );
    }
    let null = Request {
        source: NULL_ADDRESS,
        ..request(0xee00, 0)
    };
    assert_eq!(begin(null), Some(BeginError::NoAddress));
    assert!(matches!(
        begin(request(VIN, OWN)),
        Some(BeginError::Request(_))
    ));
}

#[test]
fn foreign_and_earlier_frames_are_no_answer() {
    let mut bench = Bench::new(0xfeca, 0);
    let list = [0, 0xff, 0, 0, 0, 0, 0xff, 0xff];
    // Before the request was on the bus.
    bench.receive(0x18fe_ca00, &list);
    bench.send();
    // Another ECU, another group, refusals of another group and requester.
    bench.receive(0x18fe_ca03, &list);
    bench.receive(0x18fe_cb00, &list);
    bench.receive(0x18e8_ff00, &[1, 0xff, 0xff, 0xff, OWN, 0xcb, 0xfe, 0]);
    bench.receive(0x18e8_ff00, &[1, 0xff, 0xff, 0xff, 0x21, 0xca, 0xfe, 0]);
    // Transfers of another ECU, to another tester and of another group.
    bench.receive(0x1cec_f903, &[0x10, 10, 0, 2, 0xff, 0xca, 0xfe, 0]);
    bench.receive(0x1cec_2100, &[0x10, 10, 0, 2, 0xff, 0xca, 0xfe, 0]);
    bench.receive(0x1cec_f900, &[0x10, 10, 0, 2, 0xff, 0xcb, 0xfe, 0]);
    // An announcement whose packet count does not fit its length.
    bench.receive(0x1cec_f900, &[0x10, 10, 0, 3, 0xff, 0xca, 0xfe, 0]);
    assert!(bench.send().is_empty());
    assert!(bench.exchange.report().is_none());
    bench.receive(0x18fe_ca00, &list);
    assert_eq!(bench.result(), Ok(Reply::Payload(list.to_vec())));
}

#[test]
fn every_refusal_and_a_plain_acknowledgement_are_told_apart() {
    for (code, expected) in [
        (0, Ok(Reply::Acknowledged)),
        (1, Err(Failure::Refused(Answer::Negative))),
        (2, Err(Failure::Refused(Answer::AccessDenied))),
        (3, Err(Failure::Refused(Answer::CannotRespond))),
    ] {
        let mut bench = Bench::new(VIN, 0);
        bench.send();
        bench.receive(0x18e8_ff00, &[code, 0xff, 0xff, 0xff, 0xff, 0xec, 0xfe, 0]);
        assert_eq!(bench.result(), expected);
    }
}

#[test]
fn a_long_answer_is_requested_in_blocks() {
    let mut bench = Bench::new(VIN, 0);
    bench.send();
    // 140 bytes in 20 packets, at most 9 after one CTS.
    bench.receive(0x1cec_f900, &[0x10, 140, 0, 20, 9, 0xec, 0xfe, 0]);
    let mut expected = Vec::new();
    for (first, last) in [(1, 9), (10, 18), (19, 20)] {
        let cts = bench.send();
        assert_eq!(cts[0].data()[..3], [0x11, last - first + 1, first]);
        for number in first..=last {
            bench.receive(0x1ceb_f900, &[number; 8]);
            expected.extend([number; 7]);
        }
    }
    // The answer is reported after its acknowledgement was handed over.
    assert!(bench.exchange.report().is_none());
    assert_eq!(bench.send()[0].data()[..4], [0x13, 140, 0, 20]);
    assert_eq!(bench.result(), Ok(Reply::Payload(expected)));
}

#[test]
fn an_interrupted_answer_is_aborted_and_not_shown() {
    let start = |bench: &mut Bench| {
        bench.send();
        bench.receive(0x1cec_f900, &[0x10, 18, 0, 3, 0xff, 0xec, 0xfe, 0]);
        bench.send();
        bench.receive(0x1ceb_f900, &[1; 8]);
    };
    let incomplete = Err(Failure::Incomplete {
        received: 7,
        length: 18,
    });
    let mut bench = Bench::new(VIN, 0);
    start(&mut bench);
    bench.receive(0x1ceb_f900, &[3; 8]);
    assert_eq!(bench.send()[0].data()[..2], [0xff, 7]);
    assert_eq!(bench.result(), incomplete);

    let mut bench = Bench::new(VIN, 0);
    start(&mut bench);
    bench.now += PACKET_TIMEOUT.as_millis() as u64;
    assert_eq!(bench.send()[0].data()[..2], [0xff, 3]);
    assert_eq!(bench.result(), incomplete);

    let mut bench = Bench::new(VIN, 0);
    start(&mut bench);
    bench.receive(0x1cec_f900, &[0xff, 2, 0xff, 0xff, 0xff, 0xec, 0xfe, 0]);
    assert!(bench.send().is_empty());
    assert_eq!(bench.result(), Err(Failure::Aborted(2)));
}

#[test]
fn a_missing_echo_a_conflict_and_the_host_end_the_request() {
    let mut bench = Bench::new(VIN, 0);
    assert!(bench.exchange.poll(ms(0)).is_some());
    assert!(bench.exchange.poll(ANSWER_TIMEOUT - ms(1)).is_none());
    assert!(bench.exchange.report().is_none());
    assert!(bench.exchange.poll(ANSWER_TIMEOUT).is_none());
    assert_eq!(bench.result(), Err(Failure::NotOnBus));

    let mut bench = Bench::new(VIN, 0);
    bench.send();
    bench.receive(0x0cf0_04f9, &[0; 8]);
    assert_eq!(bench.result(), Err(Failure::AddressConflict));

    let mut bench = Bench::new(VIN, 0);
    bench.exchange.cancel("stopped");
    assert!(bench.send().is_empty());
    assert_eq!(bench.result(), Err(Failure::Cancelled("stopped".into())));
}
