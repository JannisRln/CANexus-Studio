//! J1939 identifier, passive transport, diagnostic and plugin lifecycle fixtures.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    protocol_plugin::{
        j1939::{
            Config, Dtc, Error, FrameRole, Header, Incomplete, Interruption, Monitor, Name,
            Outcome, Pgn, Transport, BAM_TIMEOUT, J1939, MAX_TRANSFER_FRAMES,
        },
        Error as HostError, OpenError, ProtocolPlugin, Registry, CONTRACT_VERSION,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::{borrow::Cow, time::Duration};

fn config() -> Config {
    Config {
        source: SourceId::new(1),
        channel: ChannelId::new(2),
        max_transfers: 2,
    }
}

fn frame(sequence: u64, id: u32, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: config().source,
            sequence,
        },
        channel: config().channel,
        direction: EventDirection::Rx,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        value: CanFrame::new(
            CanId::extended(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    }
}

fn bam(sequence: u64, source: u8, len: u16, pgn: u32) -> Observed<CanFrame> {
    let len_bytes = len.to_le_bytes();
    let pgn_bytes = pgn.to_le_bytes();
    frame(
        sequence,
        0x18ecff00 | u32::from(source),
        &[
            0x20,
            len_bytes[0],
            len_bytes[1],
            len.div_ceil(7) as u8,
            0xff,
            pgn_bytes[0],
            pgn_bytes[1],
            pgn_bytes[2],
        ],
    )
}

fn packet(sequence: u64, source: u8, index: u8, data: &[u8]) -> Observed<CanFrame> {
    let mut bytes = [0xff; 8];
    bytes[0] = index;
    bytes[1..1 + data.len()].copy_from_slice(data);
    frame(sequence, 0x18ebff00 | u32::from(source), &bytes)
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

#[test]
fn identifier_round_trips_and_canonical_pgns() {
    for (raw, pgn, destination) in [
        (0x18ea802a, 0xea00, Some(0x80)),
        (0x0cf00401, 0xf004, None),
        (0x19ef0277, 0x1ef00, Some(2)),
        (0x1dfffffd, 0x1ffff, None),
    ] {
        let id = CanId::extended(raw).unwrap();
        let header = Header::decode(id).unwrap();
        assert_eq!(header.pgn.raw(), pgn);
        assert_eq!(header.destination, destination);
        assert_eq!(header.source, raw as u8);
        assert_eq!(header.priority, (raw >> 26) as u8);
        assert_eq!(header.encode(), Some(id));
    }
    assert!(Header::decode(CanId::standard(0x123).unwrap()).is_none());
    assert!(Pgn::new(0xea01).is_none());
    assert!(Pgn::new(0x40000).is_none());
    let header = Header::decode(CanId::extended(0x18ea802a).unwrap()).unwrap();
    assert!(Header {
        priority: 8,
        ..header
    }
    .encode()
    .is_none());
    assert!(Header {
        destination: None,
        ..header
    }
    .encode()
    .is_none());
}

#[test]
fn single_frames_are_borrowed_and_keep_provenance() {
    let mut monitor = Monitor::new(config()).unwrap();
    let event = frame(1, 0x18eeff80, &0x1122334455667788_u64.to_le_bytes());
    let Outcome::Message(message) = monitor.observe(&event, ms(1)).unwrap() else {
        panic!("expected address claim");
    };
    assert_eq!(message.address_claim(), Ok(Some(0x1122334455667788)));
    assert_eq!(message.first.id, event.id);
    assert_eq!(message.last.timestamp, event.timestamp);
    assert_eq!(message.last.direction, event.direction);
    assert!(matches!(message.payload, Cow::Borrowed(_)));
    let request = frame(2, 0x18ea802a, &[0xca, 0xfe, 0]);
    let Outcome::Message(message) = monitor.observe(&request, ms(2)).unwrap() else {
        panic!("expected request");
    };
    assert_eq!(message.requested_pgn(), Ok(Pgn::new(0xfeca)));
    assert_eq!(message.destination, Some(0x80));
}

#[test]
fn dm1_modern_dtc_and_no_faults() {
    let mut monitor = Monitor::new(config()).unwrap();
    let event = frame(1, 0x18feca80, &[0x40, 0xff, 0xb8, 4, 3, 10, 0xff, 0xff]);
    let Outcome::Message(message) = monitor.observe(&event, ms(1)).unwrap() else {
        panic!("expected DM1");
    };
    let dm = message.dm1().unwrap().unwrap();
    assert_eq!(dm.lamps, 0x40);
    assert_eq!(dm.flash, 0xff);
    assert_eq!(
        dm.dtcs().collect::<Vec<_>>(),
        [Dtc {
            spn: 1208,
            fmi: 3,
            occurrence_count: Some(10),
        }]
    );
    let event = frame(2, 0x18feca80, &[0, 0xff, 0, 0, 0, 0, 0xff, 0xff]);
    let Outcome::Message(message) = monitor.observe(&event, ms(2)).unwrap() else {
        panic!("expected DM1");
    };
    assert_eq!(message.dm1().unwrap().unwrap().dtcs().count(), 0);
    let event = frame(3, 0x18feca80, &[0, 0xff, 1, 0, 0, 0x80, 0xff, 0xff]);
    let Outcome::Message(message) = monitor.observe(&event, ms(3)).unwrap() else {
        panic!("expected DM1");
    };
    assert_eq!(message.dm1(), Err(Error::UnsupportedConversion));
}

#[test]
fn interleaved_bam_and_multiframe_dm1() {
    let mut monitor = Monitor::new(config()).unwrap();
    let first = bam(1, 0x80, 10, 0xfeca);
    assert_eq!(monitor.observe(&first, ms(0)), Ok(Outcome::Pending));
    assert_eq!(
        monitor.observe(&bam(2, 0x81, 9, 0xef00), ms(0)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&packet(3, 0x80, 1, &[0, 0xff, 1, 2, 0xe3, 4, 5]), ms(50)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&packet(4, 0x81, 1, &[1, 2, 3, 4, 5, 6, 7]), ms(50)),
        Ok(Outcome::Pending)
    );
    let last = packet(5, 0x80, 2, &[6, 7, 127]);
    let Outcome::Message(message) = monitor.observe(&last, ms(100)).unwrap() else {
        panic!("expected complete DM1");
    };
    assert_eq!(message.first.id, first.id);
    assert_eq!(message.last.id, last.id);
    assert_eq!(message.priority, None);
    assert_eq!(message.source, 0x80);
    assert_eq!(
        message.payload.as_ref(),
        &[0, 0xff, 1, 2, 0xe3, 4, 5, 6, 7, 127]
    );
    let dm = message.dm1().unwrap().unwrap();
    assert_eq!(
        dm.dtcs().collect::<Vec<_>>(),
        [
            Dtc {
                spn: 0x70201,
                fmi: 3,
                occurrence_count: Some(4),
            },
            Dtc {
                spn: 0x605,
                fmi: 7,
                occurrence_count: None,
            }
        ]
    );
    let last = packet(6, 0x81, 2, &[8, 9]);
    let Outcome::Message(message) = monitor.observe(&last, ms(100)).unwrap() else {
        panic!("expected complete PDU1");
    };
    assert_eq!(message.destination, Some(255));
    assert_eq!(message.payload.as_ref(), &[1, 2, 3, 4, 5, 6, 7, 8, 9]);
    assert_eq!(monitor.pending(), 0);
}

#[test]
fn maximum_bam_length_and_sequence_255() {
    let mut monitor = Monitor::new(config()).unwrap();
    assert_eq!(
        monitor.observe(&bam(1, 1, 1785, 0xf004), ms(0)),
        Ok(Outcome::Pending)
    );
    for index in 1..=255_u8 {
        let event = packet(u64::from(index) + 1, 1, index, &[index; 7]);
        let result = monitor.observe(&event, ms(u64::from(index) * 50)).unwrap();
        if index == 255 {
            let Outcome::Message(message) = result else {
                panic!("expected maximum length message");
            };
            assert_eq!(message.payload.len(), 1785);
            for (i, chunk) in message.payload.as_chunks::<7>().0.iter().enumerate() {
                assert_eq!(chunk, &[(i + 1) as u8; 7]);
            }
        } else {
            assert_eq!(result, Outcome::Pending);
        }
    }
    assert_eq!(monitor.pending(), 0);
}

#[test]
fn transport_faults_discard_state_without_partial_output() {
    let mut monitor = Monitor::new(Config {
        max_transfers: 1,
        ..config()
    })
    .unwrap();
    assert_eq!(
        monitor.observe(&bam(1, 1, 1786, 0xf004), ms(0)),
        Err(Error::InvalidTransport)
    );
    assert_eq!(
        monitor.observe(&bam(2, 1, 10, 0xf004), ms(1)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&bam(3, 2, 10, 0xf004), ms(1)),
        Err(Error::TransferLimit)
    );
    assert_eq!(
        monitor.observe(&packet(4, 1, 2, &[1; 7]), ms(50)),
        Err(Error::InvalidSequence)
    );
    assert_eq!(monitor.pending(), 0);
    assert_eq!(
        monitor.observe(&packet(5, 1, 1, &[1; 7]), ms(60)),
        Err(Error::UnexpectedPacket)
    );
    assert_eq!(
        monitor.observe(&bam(6, 1, 10, 0xf004), ms(70)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&bam(7, 1, 10, 0xf004), ms(80)),
        Err(Error::ReplacedTransfer)
    );
    assert_eq!(monitor.pending(), 1, "the new announcement counts");
    assert_eq!(
        monitor.observe(&packet(9, 1, 1, &[0; 7]), ms(140)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&packet(10, 1, 1, &[0; 7]), ms(190)),
        Err(Error::InvalidSequence)
    );
    assert_eq!(monitor.pending(), 0);
}

#[test]
fn fill_and_reserved_bytes_do_not_lose_a_message() {
    let payload = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    let mut monitor = Monitor::new(config()).unwrap();
    let mut announce = [0x20, 10, 0, 2, 0, 0xca, 0xfe, 0];
    let broadcast = [
        frame(1, 0x18ec_ff01, &announce),
        packet(2, 1, 1, &payload[..7]),
        packet(3, 1, 2, &[8, 9, 10, 0, 0, 0, 0]),
    ];
    announce[0] = 0x10;
    announce[4] = 2;
    let directed = [
        frame(4, 0x18ec_0201, &announce),
        directed(5, 2, 1, [0x11, 2, 1, 0, 0]),
        directed_packet(6, 1, &payload[..7]),
        directed_packet(7, 2, &[8, 9, 10, 0, 0, 0, 0]),
        directed(8, 2, 1, [0x13, 10, 0, 2, 0]),
    ];
    for events in [&broadcast[..], &directed[..]] {
        let (last, first) = events.split_last().unwrap();
        for event in first {
            let now = ms(event.id.sequence * 10);
            assert_eq!(monitor.observe(event, now), Ok(Outcome::Pending));
        }
        let outcome = monitor.observe(last, ms(last.id.sequence * 10)).unwrap();
        let Outcome::Message(message) = outcome else {
            panic!("expected a complete message");
        };
        assert_eq!(message.payload.as_ref(), payload);
    }
}

#[test]
fn timeout_loss_foreign_routes_and_stale_sequences() {
    let mut monitor = Monitor::new(config()).unwrap();
    assert_eq!(
        monitor.observe(&bam(1, 1, 10, 0xf004), ms(0)),
        Ok(Outcome::Pending)
    );
    let mut foreign = packet(2, 1, 1, &[0; 7]);
    foreign.channel = ChannelId::new(9);
    assert_eq!(monitor.observe(&foreign, ms(1000)), Ok(Outcome::Ignored));
    assert_eq!(monitor.expire(BAM_TIMEOUT), Ok(1));
    assert_eq!(monitor.expired_total(), 1);
    assert_eq!(
        monitor.observe(&packet(2, 1, 1, &[0; 7]), BAM_TIMEOUT),
        Err(Error::UnexpectedPacket)
    );
    assert_eq!(
        monitor.observe(&bam(3, 1, 10, 0xf004), ms(751)),
        Ok(Outcome::Pending)
    );
    assert_eq!(monitor.note_loss_through(5), 1);
    assert_eq!(
        monitor.observe(&packet(4, 1, 1, &[0; 7]), ms(800)),
        Err(Error::StaleObservation)
    );
    assert_eq!(
        monitor.observe(&packet(6, 1, 1, &[0; 7]), ms(800)),
        Err(Error::UnexpectedPacket)
    );
    assert_eq!(monitor.expire(ms(799)), Err(Error::NonMonotonicTime));
}

#[test]
fn registry_lifecycle_is_passive_and_instances_are_independent() {
    let mut registry = Registry::new(1, 2);
    registry.register::<J1939>().unwrap();
    assert_eq!(registry.discover().collect::<Vec<_>>(), [J1939::MANIFEST]);
    assert!(!registry.discover().next().unwrap().request_planning);
    assert_eq!(
        registry.open::<J1939>(
            CONTRACT_VERSION,
            Config {
                max_transfers: 0,
                ..config()
            }
        ),
        Err(OpenError::Factory(Error::InvalidLimit))
    );
    let first = registry.open::<J1939>(CONTRACT_VERSION, config()).unwrap();
    let second = registry.open::<J1939>(CONTRACT_VERSION, config()).unwrap();
    let event = bam(1, 1, 10, 0xf004);
    assert_eq!(
        registry
            .get_mut::<J1939>(first)
            .unwrap()
            .observe(&event, ms(0)),
        Ok(Outcome::Pending)
    );
    assert_eq!(registry.get::<J1939>(second).unwrap().pending(), 0);
    assert_eq!(
        registry.set_enabled(J1939::MANIFEST.id, false),
        Err(HostError::Busy)
    );
    registry.close(first).unwrap();
    assert!(matches!(
        registry.get::<J1939>(first),
        Err(HostError::StaleHandle)
    ));
    registry.close(second).unwrap();
    registry.set_enabled(J1939::MANIFEST.id, false).unwrap();
    assert_eq!(registry.discover().count(), 0);
    assert_eq!(
        registry.open::<J1939>(CONTRACT_VERSION, config()),
        Err(OpenError::Host(HostError::Disabled))
    );
}

fn directed(sequence: u64, source: u8, destination: u8, control: [u8; 5]) -> Observed<CanFrame> {
    frame(
        sequence,
        0x18ec0000 | (u32::from(destination) << 8) | u32::from(source),
        &[
            control[0], control[1], control[2], control[3], control[4], 0xca, 0xfe, 0,
        ],
    )
}

fn directed_packet(sequence: u64, index: u8, data: &[u8]) -> Observed<CanFrame> {
    let mut event = packet(sequence, 1, index, data);
    event.value = CanFrame::new(
        CanId::extended(0x18eb0201).unwrap(),
        CanFrameFlags::CLASSIC,
        8,
        event.value.data(),
    )
    .unwrap();
    event
}

#[test]
fn directed_transport_waits_for_matching_ack() {
    let mut monitor = Monitor::new(config()).unwrap();
    let rts = directed(1, 1, 2, [0x10, 10, 0, 2, 1]);
    let cts1 = directed(2, 2, 1, [0x11, 1, 1, 0xff, 0xff]);
    let dt1 = directed_packet(3, 1, &[1, 2, 3, 4, 5, 6, 7]);
    let hold = directed(4, 2, 1, [0x11, 0, 2, 0xff, 0xff]);
    let cts2 = directed(5, 2, 1, [0x11, 1, 2, 0xff, 0xff]);
    let dt2 = directed_packet(6, 2, &[8, 9, 10]);
    for event in [&rts, &cts1, &dt1, &hold, &cts2, &dt2] {
        assert_eq!(
            monitor.observe(event, ms(event.id.sequence * 50)),
            Ok(Outcome::Pending)
        );
    }
    assert_eq!(monitor.pending(), 1);
    let ack = directed(7, 2, 1, [0x13, 10, 0, 2, 0xff]);
    let Outcome::Message(message) = monitor.observe(&ack, ms(350)).unwrap() else {
        panic!("expected acknowledged message");
    };
    assert_eq!(message.first.id, rts.id);
    assert_eq!(message.last.id, ack.id);
    assert_eq!(message.source, 1);
    assert_eq!(message.destination, Some(2));
    assert_eq!(message.payload.as_ref(), &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    assert_eq!(monitor.pending(), 0);
}

#[test]
fn directed_transport_rejects_ungranted_packets_and_abort() {
    let mut monitor = Monitor::new(config()).unwrap();
    assert_eq!(
        monitor.observe(&directed(1, 1, 2, [0x10, 10, 0, 2, 1]), ms(0)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&directed_packet(2, 1, &[1; 7]), ms(50)),
        Err(Error::InvalidSequence)
    );
    assert_eq!(monitor.pending(), 0);
    assert_eq!(
        monitor.observe(&directed(3, 1, 2, [0x10, 10, 0, 2, 1]), ms(100)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&directed(4, 2, 1, [0xff, 3, 0xff, 0xff, 0xff]), ms(150)),
        Err(Error::Aborted(3))
    );
    assert_eq!(monitor.pending(), 0);
}

#[test]
fn name_fields_and_claim_inventory_track_conflicts_and_loss() {
    let name = Name(
        (1 << 63)
            | (3 << 60)
            | (4 << 56)
            | (5 << 49)
            | (6 << 40)
            | (7 << 35)
            | (2 << 32)
            | (100 << 21)
            | 12345,
    );
    assert_eq!(name.identity_number(), 12345);
    assert_eq!(name.manufacturer_code(), 100);
    assert_eq!(name.ecu_instance(), 2);
    assert_eq!(name.function_instance(), 7);
    assert_eq!(name.function(), 6);
    assert_eq!(name.vehicle_system(), 5);
    assert_eq!(name.vehicle_system_instance(), 4);
    assert_eq!(name.industry_group(), 3);
    assert!(name.arbitrary_address_capable());
    let mut monitor = Monitor::new(config()).unwrap();
    let first = frame(1, 0x18eeff01, &name.0.to_le_bytes());
    assert!(matches!(
        monitor.observe(&first, ms(0)),
        Ok(Outcome::Message(_))
    ));
    assert_eq!(monitor.claim(1).unwrap().name, name);
    assert_eq!(monitor.claim(1).unwrap().observation.id, first.id);
    let contender = frame(2, 0x18eeff01, &42_u64.to_le_bytes());
    assert!(matches!(
        monitor.observe(&contender, ms(1)),
        Ok(Outcome::Message(_))
    ));
    assert!(monitor.claim(1).unwrap().contested);
    monitor.note_loss_through(3);
    assert!(monitor.claim(1).unwrap().uncertain);
    let moved = frame(4, 0x18eeff02, &42_u64.to_le_bytes());
    assert!(matches!(
        monitor.observe(&moved, ms(2)),
        Ok(Outcome::Message(_))
    ));
    assert!(monitor.claim(1).is_none());
    assert_eq!(monitor.claim(2).unwrap().name, Name(42));
    assert!(!monitor.claim(2).unwrap().uncertain);
    assert_eq!(monitor.claims().count(), 1);
    let cannot = frame(5, 0x18eefffe, &42_u64.to_le_bytes());
    assert!(matches!(
        monitor.observe(&cannot, ms(3)),
        Ok(Outcome::Message(_))
    ));
    assert!(monitor.claim(2).is_none());
    assert_eq!(monitor.last_cannot_claim().unwrap().name, Name(42));
    assert!(monitor.claim(254).is_none());
}

#[test]
fn diagnostic_inventory_keeps_dm1_and_dm2_independent_and_loss_aware() {
    let mut monitor = Monitor::new(config()).unwrap();
    let claim = frame(1, 0x18eeff01, &42_u64.to_le_bytes());
    let active = frame(2, 0x18feca01, &[0x40, 0xff, 0xb8, 4, 3, 10, 0xff, 0xff]);
    let previous = frame(3, 0x18fecb01, &[0, 0xff, 0xb9, 4, 4, 1, 0xff, 0xff]);
    for event in [&claim, &active, &previous] {
        monitor.observe(event, ms(event.id.sequence)).unwrap();
    }
    let ecu = monitor.diagnostics().ecu(1).unwrap();
    let dm1 = ecu.active.as_ref().unwrap();
    assert_eq!(dm1.name, Some(Name(42)));
    assert_eq!(dm1.last.id, active.id);
    assert_eq!(dm1.age(ms(8)), Some(ms(6)));
    assert_eq!(dm1.dtcs()[0].spn, 1208);
    assert_eq!(ecu.previously_active.as_ref().unwrap().dtcs()[0].spn, 1209);
    monitor.note_loss_through(4);
    let ecu = monitor.diagnostics().ecu(1).unwrap();
    assert!(ecu.active.as_ref().unwrap().uncertain);
    assert!(ecu.previously_active.as_ref().unwrap().uncertain);
    let refresh = frame(5, 0x18eeff01, &42_u64.to_le_bytes());
    let empty = frame(6, 0x18feca01, &[0, 0xff, 0, 0, 0, 0, 0xff, 0xff]);
    monitor.observe(&refresh, ms(5)).unwrap();
    monitor.observe(&empty, ms(6)).unwrap();
    let ecu = monitor.diagnostics().ecu(1).unwrap();
    assert!(ecu.active.as_ref().unwrap().dtcs().is_empty());
    assert!(!ecu.active.as_ref().unwrap().uncertain);
    assert!(ecu.previously_active.as_ref().unwrap().uncertain);
    let invalid = frame(7, 0x18feca01, &[1, 2]);
    monitor.observe(&invalid, ms(7)).unwrap();
    let dm1 = monitor
        .diagnostics()
        .ecu(1)
        .unwrap()
        .active
        .as_ref()
        .unwrap();
    assert!(dm1.uncertain);
    assert_eq!(dm1.last.id, empty.id);
}

#[test]
fn diagnostic_inventory_does_not_reassign_evidence_to_new_name() {
    let mut monitor = Monitor::new(config()).unwrap();
    let claim = frame(1, 0x18eeff01, &42_u64.to_le_bytes());
    let active = frame(2, 0x18feca01, &[0, 0xff, 1, 0, 3, 1, 0xff, 0xff]);
    let moved = frame(3, 0x18eeff02, &42_u64.to_le_bytes());
    for event in [&claim, &active, &moved] {
        monitor.observe(event, ms(event.id.sequence)).unwrap();
    }
    let dm1 = monitor
        .diagnostics()
        .ecu(1)
        .unwrap()
        .active
        .as_ref()
        .unwrap();
    assert!(dm1.uncertain);
    assert_eq!(dm1.name, Some(Name(42)));
    assert!(monitor.diagnostics().ecu(2).is_none());
    let replacement = frame(4, 0x18eeff01, &43_u64.to_le_bytes());
    let next = frame(5, 0x18feca01, &[0, 0xff, 2, 0, 3, 1, 0xff, 0xff]);
    monitor.observe(&replacement, ms(4)).unwrap();
    monitor.observe(&next, ms(5)).unwrap();
    let dm1 = monitor
        .diagnostics()
        .ecu(1)
        .unwrap()
        .active
        .as_ref()
        .unwrap();
    assert_eq!(dm1.name, Some(Name(43)));
    assert_eq!(dm1.dtcs()[0].spn, 2);
    assert!(!dm1.uncertain);
}

#[test]
fn directed_cts_rewind_replaces_suffix_before_ack() {
    let mut monitor = Monitor::new(config()).unwrap();
    let rts = directed(1, 1, 2, [0x10, 10, 0, 2, 2]);
    let cts = directed(2, 2, 1, [0x11, 2, 1, 0xff, 0xff]);
    let dt1 = directed_packet(3, 1, &[1, 2, 3, 4, 5, 6, 7]);
    let dt2 = directed_packet(4, 2, &[8, 9, 10]);
    let rewind = directed(5, 2, 1, [0x11, 1, 2, 0xff, 0xff]);
    let corrected = directed_packet(6, 2, &[18, 19, 20]);
    for event in [&rts, &cts, &dt1, &dt2, &rewind, &corrected] {
        assert_eq!(
            monitor.observe(event, ms(event.id.sequence * 50)),
            Ok(Outcome::Pending)
        );
    }
    let ack = directed(7, 2, 1, [0x13, 10, 0, 2, 0xff]);
    let Outcome::Message(message) = monitor.observe(&ack, ms(350)).unwrap() else {
        panic!("expected acknowledged retransmission");
    };
    assert_eq!(message.first.id, rts.id);
    assert_eq!(message.last.id, ack.id);
    assert_eq!(message.payload.as_ref(), &[1, 2, 3, 4, 5, 6, 7, 18, 19, 20]);
    assert_eq!(monitor.pending(), 0);
}

#[test]
fn directed_cts_cannot_skip_unobserved_packets() {
    let mut monitor = Monitor::new(config()).unwrap();
    assert_eq!(
        monitor.observe(&directed(1, 1, 2, [0x10, 10, 0, 2, 2]), ms(0)),
        Ok(Outcome::Pending)
    );
    assert_eq!(
        monitor.observe(&directed(2, 2, 1, [0x11, 1, 2, 0xff, 0xff]), ms(50)),
        Err(Error::InvalidControl)
    );
    assert_eq!(monitor.pending(), 0);
}

fn roles(transport: &Transport) -> Vec<(u64, FrameRole)> {
    transport
        .frames
        .iter()
        .map(|frame| (frame.sequence, frame.role))
        .collect()
}

fn interrupted(monitor: &Monitor) -> &Incomplete {
    let [incomplete] = monitor.interrupted() else {
        panic!("expected one interrupted transfer");
    };
    incomplete
}

#[test]
fn messages_name_exactly_their_source_frames() {
    use FrameRole::{Control, Data, Superseded};
    // Two interleaved broadcasts with an unrelated frame in between.
    let mut monitor = Monitor::new(config()).unwrap();
    let mut transports = Vec::new();
    for event in [
        bam(1, 1, 10, 0xfeca),
        bam(2, 3, 9, 0xfeca),
        packet(3, 1, 1, &[1; 7]),
        frame(4, 0x18fef101, &[0; 8]),
        packet(5, 3, 1, &[3; 7]),
        packet(6, 3, 2, &[3; 2]),
        packet(7, 1, 2, &[1; 3]),
    ] {
        if let Outcome::Message(message) = monitor.observe(&event, ms(event.id.sequence)).unwrap() {
            transports.push((message.source, message.transport));
        }
        assert!(monitor.interrupted().is_empty());
    }
    let [(1, None), (3, Some(second)), (1, Some(first))] = transports.as_slice() else {
        panic!("one single frame and two transfers: {transports:?}");
    };
    assert_eq!(roles(second), [(2, Control), (5, Data), (6, Data)]);
    assert_eq!(roles(first), [(1, Control), (3, Data), (7, Data)]);
    assert!(!first.directed);

    // A rewind keeps the replaced frame, but not as payload.
    let mut monitor = Monitor::new(config()).unwrap();
    for event in [
        directed(1, 1, 2, [0x10, 10, 0, 2, 2]),
        directed(2, 2, 1, [0x11, 2, 1, 0xff, 0xff]),
        directed_packet(3, 1, &[1; 7]),
        directed_packet(4, 2, &[2; 3]),
        directed(5, 2, 1, [0x11, 1, 2, 0xff, 0xff]),
        directed_packet(6, 2, &[3; 3]),
    ] {
        monitor.observe(&event, ms(event.id.sequence)).unwrap();
    }
    let ack = directed(7, 2, 1, [0x13, 10, 0, 2, 0xff]);
    let Outcome::Message(message) = monitor.observe(&ack, ms(7)).unwrap() else {
        panic!("expected acknowledged message");
    };
    assert_eq!(message.payload[7..], [3; 3]);
    let transport = message.transport.unwrap();
    assert!(transport.directed);
    assert_eq!(
        roles(&transport),
        [
            (1, Control),
            (2, Control),
            (3, Data),
            (4, Superseded),
            (5, Control),
            (6, Data),
            (7, Control)
        ]
    );
}

#[test]
fn interrupted_transfers_report_reason_and_frames() {
    use FrameRole::{Control, Data, Rejected};
    let mut monitor = Monitor::new(config()).unwrap();
    monitor.observe(&bam(1, 1, 20, 0xfeca), ms(0)).unwrap();
    monitor.observe(&packet(2, 1, 1, &[1; 7]), ms(10)).unwrap();
    assert_eq!(monitor.expire(ms(10) + BAM_TIMEOUT), Ok(1));
    let timeout = interrupted(&monitor);
    assert_eq!(timeout.reason, Interruption::Timeout);
    assert_eq!((timeout.pgn.raw(), timeout.source), (0xfeca, 1));
    assert_eq!((timeout.destination, timeout.length), (255, 20));
    assert_eq!(timeout.received, 7);
    assert_eq!(roles(&timeout.transport), [(1, Control), (2, Data)]);

    // The next call starts a new report.
    monitor.observe(&bam(3, 1, 20, 0xfeca), ms(900)).unwrap();
    assert!(monitor.interrupted().is_empty());
    assert_eq!(
        monitor.observe(&packet(4, 1, 2, &[1; 7]), ms(910)),
        Err(Error::InvalidSequence)
    );
    let skipped = interrupted(&monitor);
    assert_eq!(skipped.reason, Interruption::Fault(Error::InvalidSequence));
    assert_eq!(roles(&skipped.transport), [(3, Control), (4, Rejected)]);

    // A replacing announcement does not belong to the transfer it ends.
    monitor.observe(&bam(5, 1, 20, 0xfeca), ms(920)).unwrap();
    assert_eq!(
        monitor.observe(&bam(6, 1, 20, 0xfeca), ms(930)),
        Err(Error::ReplacedTransfer)
    );
    assert_eq!(roles(&interrupted(&monitor).transport), [(5, Control)]);

    // It starts its own transfer.
    assert_eq!(monitor.note_loss_through(7), 1);
    let lost = interrupted(&monitor);
    assert_eq!(lost.reason, Interruption::CaptureLoss);
    assert_eq!(roles(&lost.transport), [(6, Control)]);

    // The receiver aborts; its frame belongs to the transfer.
    monitor
        .observe(&directed(8, 1, 2, [0x10, 10, 0, 2, 1]), ms(950))
        .unwrap();
    let abort = directed(9, 2, 1, [0xff, 3, 0xff, 0xff, 0xff]);
    assert_eq!(monitor.observe(&abort, ms(960)), Err(Error::Aborted(3)));
    let aborted = interrupted(&monitor);
    assert_eq!(aborted.reason, Interruption::Fault(Error::Aborted(3)));
    assert_eq!((aborted.source, aborted.destination), (1, 2));
    assert_eq!(roles(&aborted.transport), [(8, Control), (9, Control)]);

    // With transfers of the same group in both directions it is ambiguous.
    monitor
        .observe(&directed(10, 1, 2, [0x10, 10, 0, 2, 1]), ms(970))
        .unwrap();
    monitor
        .observe(&directed(11, 2, 1, [0x10, 10, 0, 2, 1]), ms(980))
        .unwrap();
    let abort = directed(12, 2, 1, [0xff, 3, 0xff, 0xff, 0xff]);
    assert_eq!(monitor.observe(&abort, ms(990)), Err(Error::Aborted(3)));
    let frames: Vec<_> = monitor
        .interrupted()
        .iter()
        .map(|incomplete| roles(&incomplete.transport))
        .collect();
    assert_eq!(frames, [vec![(11, Control)], vec![(10, Control)]]);
}

#[test]
fn repeated_holds_cannot_grow_the_frame_list() {
    let mut monitor = Monitor::new(config()).unwrap();
    monitor
        .observe(&directed(1, 1, 2, [0x10, 10, 0, 2, 2]), ms(0))
        .unwrap();
    let next = MAX_TRANSFER_FRAMES as u64 + 7;
    for sequence in 2..next {
        let hold = directed(sequence, 2, 1, [0x11, 0, 1, 0xff, 0xff]);
        assert_eq!(monitor.observe(&hold, ms(sequence)), Ok(Outcome::Pending));
    }
    for event in [
        directed(next, 2, 1, [0x11, 2, 1, 0xff, 0xff]),
        directed_packet(next + 1, 1, &[1; 7]),
        directed_packet(next + 2, 2, &[2; 3]),
    ] {
        monitor.observe(&event, ms(event.id.sequence)).unwrap();
    }
    let ack = directed(next + 3, 2, 1, [0x13, 10, 0, 2, 0xff]);
    let Outcome::Message(message) = monitor.observe(&ack, ms(next + 3)).unwrap() else {
        panic!("expected acknowledged message");
    };
    assert_eq!(message.payload.len(), 10);
    let transport = message.transport.unwrap();
    assert_eq!(transport.frames.len(), MAX_TRANSFER_FRAMES);
    assert_eq!(
        transport.omitted as u64,
        next + 3 - MAX_TRANSFER_FRAMES as u64
    );
}

#[test]
fn senders_and_address_changes_are_listed_without_a_name() {
    let mut monitor = Monitor::new(config()).unwrap();
    let observe = |monitor: &mut Monitor, event: &Observed<CanFrame>| {
        let _ = monitor.observe(event, ms(event.id.sequence));
    };
    // Ordinary traffic lists its sender but claims nothing.
    observe(&mut monitor, &frame(1, 0x0CF0_0400, &[0; 8]));
    let mut own = frame(2, 0x18EA_FFF9, &[0xCA, 0xFE, 0]);
    own.direction = EventDirection::Tx;
    observe(&mut monitor, &own);
    monitor.note_traffic(&frame(3, 0x0CF0_0400, &[0; 8]));
    // Not J1939, no address, or another channel.
    monitor.note_traffic(&frame(4, 0x1AF0_0407, &[0; 8]));
    monitor.note_traffic(&frame(4, 0x18FE_CAFF, &[0; 8]));
    let mut foreign = frame(4, 0x0CF0_0408, &[0; 8]);
    foreign.channel = ChannelId::new(3);
    monitor.note_traffic(&foreign);
    let seen: Vec<_> = monitor
        .senders()
        .map(|(address, sender)| {
            let ids = (sender.first.id.sequence, sender.last.id.sequence);
            (address, sender.frames, ids, sender.received)
        })
        .collect();
    assert_eq!(seen, [(0, 2, (1, 3), true), (0xF9, 1, (2, 2), false)]);
    assert_eq!(monitor.claims().count(), 0);

    // The same NAME moves from 0x10 to 0x20, repeats its claim and gives up.
    let name = 0x8000_1234_5678_9ABC_u64;
    let claim = |sequence, address: u32, name: u64| {
        frame(sequence, 0x18EE_FF00 | address, &name.to_le_bytes())
    };
    observe(&mut monitor, &claim(5, 0x10, name));
    assert_eq!(monitor.claim(0x10).unwrap().moved_from, None);
    observe(&mut monitor, &claim(6, 0x20, name));
    observe(&mut monitor, &claim(7, 0x20, name));
    assert_eq!(monitor.claim(0x20).unwrap().moved_from, Some(0x10));
    let left = monitor.departure(0x10).unwrap();
    assert_eq!((left.name, left.moved_to), (Name(name), Some(0x20)));
    observe(&mut monitor, &claim(8, 0xFE, name));
    assert!(monitor.claim(0x20).is_none());
    assert_eq!(monitor.departure(0x20).unwrap().moved_to, None);
    // Another ECU takes the free address.
    observe(&mut monitor, &claim(9, 0x10, name + 1));
    assert!(monitor.departure(0x10).is_none());
    assert_eq!(monitor.claim(0x10).unwrap().moved_from, None);
}
