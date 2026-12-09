//! Independent SDO wire vectors and bounded reconstruction fixtures.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    virtual_can::{VirtualCanAdapter, VirtualCanFixture},
    SourceId,
};
use canexus_plugin_canopen::canopen::{
    sdo::{
        self, ConfigError, DecodeError, Direction, Error, Mode, Monitor, Object, Side, Update,
    },
    NodeId,
};
use std::time::Duration;

const OBJECT: Object = Object {
    index: 0x2001,
    subindex: 3,
};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn node() -> NodeId {
    NodeId::new(1).unwrap()
}

fn monitor(capacity: usize) -> Monitor {
    Monitor::new(
        SourceId::new(1),
        ChannelId::new(2),
        node(),
        capacity,
        ms(10),
    )
    .unwrap()
}

fn event(sequence: u64, id: u16, bytes: [u8; 8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(2),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(9),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            8,
            &bytes,
        )
        .unwrap(),
    }
}

fn init(command: u8, bytes: [u8; 4]) -> [u8; 8] {
    [command, 1, 0x20, 3, bytes[0], bytes[1], bytes[2], bytes[3]]
}

fn step(monitor: &mut Monitor, sequence: u64, id: u16, bytes: [u8; 8]) -> Result<Update, Error> {
    monitor.observe(&event(sequence, id, bytes), ms(sequence))
}

#[test]
fn expedited_upload_all_sizes_and_unknown_size() {
    for (command, size) in [
        (0x4f, Some(1)),
        (0x4b, Some(2)),
        (0x47, Some(3)),
        (0x43, Some(4)),
        (0x42, None),
    ] {
        let mut monitor = monitor(4);
        let request = event(0, 0x601, init(0x40, [0; 4]));
        let response = event(1, 0x581, init(command, [1, 2, 3, 4]));
        assert_eq!(monitor.observe(&request, ms(0)), Ok(Update::Started));
        assert!(monitor.is_pending());
        let Update::Completed(done) = monitor.observe(&response, ms(1)).unwrap() else {
            panic!("expected completion");
        };
        assert_eq!(done.request.value, OBJECT);
        assert_eq!(done.request.event, request.id);
        assert_eq!(done.response.event, response.id);
        assert_eq!(done.response.timestamp, response.timestamp);
        assert_eq!(done.direction, Direction::Upload);
        assert_eq!(done.size, size);
        assert_eq!(
            monitor.completed(),
            Some((done, &[1, 2, 3, 4][..size.unwrap_or(4)]))
        );
        assert!(!monitor.is_pending());
    }
}

#[test]
fn expedited_download_requires_matching_ack_and_preserves_unknown_size() {
    for (command, size) in [
        (0x2f, Some(1)),
        (0x2b, Some(2)),
        (0x27, Some(3)),
        (0x23, Some(4)),
        (0x22, None),
    ] {
        let mut monitor = monitor(4);
        assert_eq!(
            step(&mut monitor, 1, 0x601, init(command, [1, 2, 3, 4])),
            Ok(Update::Started)
        );
        assert!(monitor.completed().is_none());
        let Update::Completed(done) = step(&mut monitor, 2, 0x581, init(0x60, [0; 4])).unwrap()
        else {
            panic!("expected completion");
        };
        assert_eq!(done.direction, Direction::Download);
        assert_eq!(done.size, size);
        assert_eq!(
            monitor.completed().unwrap().1,
            &[1, 2, 3, 4][..size.unwrap_or(4)]
        );
    }
}

#[test]
fn segmented_upload_with_toggle_and_indicated_length() {
    let mut monitor = monitor(10);
    assert_eq!(
        step(&mut monitor, 0, 0x601, init(0x40, [0; 4])),
        Ok(Update::Started)
    );
    assert_eq!(
        step(&mut monitor, 1, 0x581, init(0x41, 10_u32.to_le_bytes())),
        Ok(Update::Progress)
    );
    assert_eq!(
        step(&mut monitor, 2, 0x601, [0x60, 0, 0, 0, 0, 0, 0, 0]),
        Ok(Update::Progress)
    );
    assert_eq!(
        step(&mut monitor, 3, 0x581, [0, 1, 2, 3, 4, 5, 6, 7]),
        Ok(Update::Progress)
    );
    assert_eq!(
        step(&mut monitor, 4, 0x601, [0x70, 0, 0, 0, 0, 0, 0, 0]),
        Ok(Update::Progress)
    );
    let Update::Completed(done) =
        step(&mut monitor, 5, 0x581, [0x19, 8, 9, 10, 0, 0, 0, 0]).unwrap()
    else {
        panic!("expected completion");
    };
    assert_eq!(done.size, Some(10));
    assert_eq!(
        monitor.completed().unwrap().1,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    );
}

#[test]
fn segmented_download_unknown_length_waits_for_last_ack() {
    let mut monitor = monitor(9);
    assert_eq!(
        step(&mut monitor, 0, 0x601, init(0x20, [0; 4])),
        Ok(Update::Started)
    );
    assert_eq!(
        step(&mut monitor, 1, 0x581, init(0x60, [0; 4])),
        Ok(Update::Progress)
    );
    assert_eq!(
        step(&mut monitor, 2, 0x601, [0, 1, 2, 3, 4, 5, 6, 7]),
        Ok(Update::Progress)
    );
    assert_eq!(
        step(&mut monitor, 3, 0x581, [0x20, 0, 0, 0, 0, 0, 0, 0]),
        Ok(Update::Progress)
    );
    assert_eq!(
        step(&mut monitor, 4, 0x601, [0x1b, 8, 9, 0, 0, 0, 0, 0]),
        Ok(Update::Progress)
    );
    assert!(monitor.completed().is_none());
    let Update::Completed(done) =
        step(&mut monitor, 5, 0x581, [0x30, 0, 0, 0, 0, 0, 0, 0]).unwrap()
    else {
        panic!("expected completion");
    };
    assert_eq!(done.size, Some(9));
    assert_eq!(monitor.completed().unwrap().1, &[1, 2, 3, 4, 5, 6, 7, 8, 9]);
}

#[test]
fn matching_abort_from_either_endpoint_is_not_success() {
    for (id, side) in [(0x601, Side::Client), (0x581, Side::Server)] {
        let mut monitor = monitor(8);
        step(&mut monitor, 0, 0x601, init(0x40, [0; 4])).unwrap();
        let Update::Aborted(abort) = step(
            &mut monitor,
            1,
            id,
            init(0x80, 0x0602_0000_u32.to_le_bytes()),
        )
        .unwrap() else {
            panic!("expected abort");
        };
        assert_eq!(abort.response.value, 0x0602_0000);
        assert_eq!(abort.request.value, OBJECT);
        assert_eq!(abort.side, side);
        assert!(!monitor.is_pending());
        assert!(monitor.completed().is_none());
        assert_eq!(
            step(&mut monitor, 2, 0x601, init(0x40, [0; 4])),
            Ok(Update::Started)
        );
    }
}

#[test]
fn wrong_object_and_overlapping_request_fail_closed() {
    let mut first = monitor(8);
    step(&mut first, 0, 0x601, init(0x40, [0; 4])).unwrap();
    let mut wrong = init(0x43, [1; 4]);
    wrong[3] = 4;
    assert_eq!(
        step(&mut first, 1, 0x581, wrong),
        Err(Error::ObjectMismatch)
    );
    assert!(first.is_desynchronized());
    assert_eq!(
        step(&mut first, 2, 0x581, init(0x43, [1; 4])),
        Err(Error::Desynchronized)
    );
    let mut second = monitor(8);
    step(&mut second, 0, 0x601, init(0x40, [0; 4])).unwrap();
    assert_eq!(
        step(&mut second, 1, 0x601, init(0x40, [0; 4])),
        Err(Error::UnexpectedMessage)
    );
    assert!(second.completed().is_none());
}

#[test]
fn capacity_length_and_toggle_errors_never_publish_partial_data() {
    let mut too_large = monitor(7);
    step(&mut too_large, 0, 0x601, init(0x40, [0; 4])).unwrap();
    assert_eq!(
        step(&mut too_large, 1, 0x581, init(0x41, 8_u32.to_le_bytes())),
        Err(Error::CapacityExceeded)
    );
    for (capacity, indicated, segment, expected) in [
        (7, None, [0, 1, 2, 3, 4, 5, 6, 7], None),
        (
            8,
            Some(8_u32),
            [1, 1, 2, 3, 4, 5, 6, 7],
            Some(Error::SizeMismatch),
        ),
        (
            8,
            None,
            [0x10, 1, 2, 3, 4, 5, 6, 7],
            Some(Error::ToggleMismatch),
        ),
        (
            6,
            None,
            [0, 1, 2, 3, 4, 5, 6, 7],
            Some(Error::CapacityExceeded),
        ),
    ] {
        let mut monitor = monitor(capacity);
        step(&mut monitor, 0, 0x601, init(0x40, [0; 4])).unwrap();
        let command = if indicated.is_some() { 0x41 } else { 0x40 };
        step(
            &mut monitor,
            1,
            0x581,
            init(command, indicated.unwrap_or(0).to_le_bytes()),
        )
        .unwrap();
        step(&mut monitor, 2, 0x601, [0x60, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            step(&mut monitor, 3, 0x581, segment),
            expected.map_or(Ok(Update::Progress), Err)
        );
        assert!(monitor.completed().is_none());
    }
}

#[test]
fn timeout_loss_foreign_endpoint_and_ordering() {
    let mut monitor = monitor(8);
    assert_eq!(
        step(&mut monitor, 0, 0x581, init(0x43, [0; 4])),
        Ok(Update::Unmatched)
    );
    step(&mut monitor, 1, 0x601, init(0x40, [0; 4])).unwrap();
    let mut foreign = event(100, 0x581, init(0x43, [0; 4]));
    foreign.channel = ChannelId::new(3);
    assert_eq!(monitor.observe(&foreign, ms(100)), Ok(Update::Ignored));
    foreign.channel = ChannelId::new(2);
    foreign.id.source = SourceId::new(2);
    assert_eq!(monitor.observe(&foreign, ms(100)), Ok(Update::Ignored));
    assert_eq!(
        step(&mut monitor, 100, 0x582, init(0x43, [0; 4])),
        Ok(Update::Ignored)
    );
    assert_eq!(
        step(&mut monitor, 1, 0x581, init(0x43, [0; 4])),
        Err(Error::NonIncreasingSequence)
    );
    assert_eq!(
        monitor.observe(&event(2, 0x581, init(0x43, [0; 4])), ms(0)),
        Err(Error::TimeRegression)
    );
    assert_eq!(monitor.expire(ms(10)), Ok(false));
    assert_eq!(monitor.expire(ms(11)), Ok(true));
    assert_eq!(
        step(&mut monitor, 12, 0x581, init(0x43, [0; 4])),
        Err(Error::Desynchronized)
    );
    let mut lost = Monitor::new(SourceId::new(1), ChannelId::new(2), node(), 8, ms(10)).unwrap();
    step(&mut lost, 0, 0x601, init(0x40, [0; 4])).unwrap();
    lost.note_loss();
    assert_eq!(
        step(&mut lost, 1, 0x581, init(0x43, [0; 4])),
        Err(Error::Desynchronized)
    );
    assert!(lost.completed().is_none());
}

#[test]
fn wire_validation_and_configuration_limits() {
    assert!(matches!(
        Monitor::new(SourceId::new(1), ChannelId::new(2), node(), 0, ms(1)),
        Err(ConfigError::ZeroCapacity)
    ));
    assert!(matches!(
        Monitor::new(SourceId::new(1), ChannelId::new(2), node(), 1, ms(0)),
        Err(ConfigError::ZeroTimeout)
    ));
    for command in [0x24, 0x26, 0x30, 0x81] {
        assert_eq!(
            sdo::decode(&event(0, 0x601, init(command, [0; 4])).value),
            Err(DecodeError::InvalidCommand(command))
        );
    }
    let frame = event(0, 0x581, init(0x42, [1, 2, 3, 4])).value;
    assert_eq!(
        sdo::decode(&frame).unwrap().unwrap().message,
        sdo::Message::UploadResponse(
            OBJECT,
            Mode::Expedited {
                bytes: [1, 2, 3, 4],
                size: None
            }
        )
    );
    let short = CanFrame::new(
        CanId::standard(0x581).unwrap(),
        CanFrameFlags::CLASSIC,
        0,
        &[],
    )
    .unwrap();
    assert_eq!(sdo::decode(&short), Err(DecodeError::InvalidLength(0)));
    let mut monitor = monitor(8);
    assert_eq!(
        step(&mut monitor, 0, 0x601, init(0xc6, [0; 4])),
        Err(Error::Unsupported(0xc6))
    );
    assert!(monitor.is_desynchronized());
}

#[test]
fn nonzero_reserved_control_bytes_are_rejected_before_completion() {
    for (id, command, byte) in [
        (0x601, 0x40, 4), // upload initiate request
        (0x581, 0x60, 4), // download initiate response
        (0x601, 0x60, 1), // first upload segment request
        (0x601, 0x70, 1), // toggled upload segment request
        (0x581, 0x20, 1), // first download segment acknowledgement
        (0x581, 0x30, 1), // toggled download segment acknowledgement
    ] {
        let mut bytes = [0; 8];
        bytes[0] = command;
        bytes[1] = 1;
        bytes[2] = 0x20;
        bytes[3] = 3;
        bytes[byte] = 1;
        assert_eq!(
            sdo::decode(&event(0, id, bytes).value),
            Err(DecodeError::InvalidCommand(command))
        );
    }

    let mut monitor = monitor(4);
    assert_eq!(
        step(&mut monitor, 0, 0x601, init(0x2f, [1, 2, 3, 4])),
        Ok(Update::Started)
    );
    let mut malformed_ack = init(0x60, [0; 4]);
    malformed_ack[4] = 1;
    assert_eq!(
        step(&mut monitor, 1, 0x581, malformed_ack),
        Err(Error::Decode(DecodeError::InvalidCommand(0x60)))
    );
    assert!(monitor.is_desynchronized());
    assert!(monitor.completed().is_none());
}

#[test]
fn short_intermediate_and_empty_final_segments_are_preserved() {
    let mut monitor = monitor(3);
    step(&mut monitor, 0, 0x601, init(0x40, [0; 4])).unwrap();
    step(&mut monitor, 1, 0x581, init(0x41, 3_u32.to_le_bytes())).unwrap();
    step(&mut monitor, 2, 0x601, [0x60, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    step(&mut monitor, 3, 0x581, [8, 1, 2, 3, 0, 0, 0, 0]).unwrap();
    step(&mut monitor, 4, 0x601, [0x70, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    let Update::Completed(done) =
        step(&mut monitor, 5, 0x581, [0x1f, 0, 0, 0, 0, 0, 0, 0]).unwrap()
    else {
        panic!("expected completion");
    };
    assert_eq!(done.size, Some(3));
    assert_eq!(monitor.completed().unwrap().1, &[1, 2, 3]);
}

#[test]
fn abort_diagnostics_keep_unknown_codes_explicit() {
    assert_eq!(
        sdo::abort_description(0x0602_0000),
        Some("Object does not exist")
    );
    assert_eq!(
        sdo::abort_description(0x0504_0000),
        Some("SDO protocol timeout")
    );
    assert_eq!(sdo::abort_description(0x1234_5678), None);
    assert_eq!(sdo::abort_description(0), None);
}

#[test]
fn observed_boot_up_recovers_only_the_matching_server() {
    let mut monitor = monitor(8);
    step(&mut monitor, 0, 0x601, init(0x40, [0; 4])).unwrap();
    monitor.note_loss();
    let mut reboot = event(1, 0x581, [0; 8]);
    reboot.value = CanFrame::new(
        CanId::standard(0x702).unwrap(),
        CanFrameFlags::CLASSIC,
        1,
        &[0],
    )
    .unwrap();
    assert_eq!(monitor.observe(&reboot, ms(1)), Ok(Update::Ignored));
    assert!(monitor.is_desynchronized());
    reboot.value = CanFrame::new(
        CanId::standard(0x701).unwrap(),
        CanFrameFlags::CLASSIC,
        1,
        &[0],
    )
    .unwrap();
    reboot.id.source = SourceId::new(9);
    assert_eq!(monitor.observe(&reboot, ms(1)), Ok(Update::Ignored));
    reboot.id.source = SourceId::new(1);
    assert_eq!(monitor.observe(&reboot, ms(1)), Ok(Update::Restarted));
    assert!(!monitor.is_desynchronized());
    assert_eq!(
        step(&mut monitor, 2, 0x581, init(0x43, [1; 4])),
        Ok(Update::Unmatched)
    );
    step(&mut monitor, 3, 0x601, init(0x40, [0; 4])).unwrap();
    let result = step(&mut monitor, 4, 0x581, init(0x43, [2; 4])).unwrap();
    assert!(matches!(result, Update::Completed(_)));
    reboot.id.sequence = 5;
    assert_eq!(monitor.observe(&reboot, ms(5)), Ok(Update::Restarted));
    assert!(monitor.completed().is_none());
    step(&mut monitor, 6, 0x601, init(0x40, [0; 4])).unwrap();
    reboot.id.sequence = 7;
    assert_eq!(monitor.observe(&reboot, ms(7)), Ok(Update::Restarted));
    assert!(!monitor.is_pending());
}

#[test]
fn timeout_clock_cannot_move_backwards_after_polling() {
    let mut monitor = monitor(8);
    step(&mut monitor, 1, 0x601, init(0x40, [0; 4])).unwrap();
    assert_eq!(monitor.expire(ms(9)), Ok(false));
    assert_eq!(monitor.expire(ms(8)), Err(Error::TimeRegression));
    assert_eq!(
        step(&mut monitor, 8, 0x581, init(0x43, [0; 4])),
        Err(Error::TimeRegression)
    );
    assert_eq!(
        step(&mut monitor, 11, 0x581, init(0x43, [0; 4])),
        Err(Error::TimedOut)
    );
    assert!(monitor.completed().is_none());
}

#[test]
fn virtual_adapter_reconstructs_a_multi_kibibyte_upload() {
    let payload: Vec<u8> = (0..4096).map(|index| (index % 251) as u8).collect();
    let mut fixtures = Vec::new();
    let mut push = |id, bytes| {
        let tick = fixtures.len() as u64;
        fixtures.push(VirtualCanFixture {
            at_tick: tick,
            channel: ChannelId::new(2),
            direction: EventDirection::Rx,
            frame: event(tick, id, bytes).value,
        });
    };
    push(0x601, init(0x40, [0; 4]));
    push(0x581, init(0x41, 4096_u32.to_le_bytes()));
    let mut toggle = 0;
    for (index, chunk) in payload.chunks(7).enumerate() {
        push(0x601, [0x60 | toggle, 0, 0, 0, 0, 0, 0, 0]);
        let last = (index + 1) * 7 >= payload.len();
        let mut bytes = [0; 8];
        bytes[0] = toggle | (((7 - chunk.len()) as u8) << 1) | u8::from(last);
        bytes[1..1 + chunk.len()].copy_from_slice(chunk);
        push(0x581, bytes);
        toggle ^= 0x10;
    }
    let mut adapter = VirtualCanAdapter::new(
        SourceId::new(1),
        ClockDomainId::new(7),
        TimestampResolution::new(1_000_000, 1).unwrap(),
        &fixtures,
    )
    .unwrap();
    adapter.start().unwrap();
    adapter.advance_to(fixtures.len() as u64).unwrap();
    let mut monitor = monitor(payload.len());
    while let Some(observation) = adapter.next_due().unwrap() {
        let at = Duration::from_nanos(observation.timestamp.elapsed_ns().unwrap());
        monitor.observe(&observation, at).unwrap();
    }
    let (done, actual) = monitor.completed().unwrap();
    assert_eq!(done.size, Some(payload.len()));
    assert_eq!(actual, payload);
    assert_eq!(done.request.event.sequence, 0);
    assert_eq!(done.response.event.sequence, fixtures.len() as u64 - 1);
    assert_eq!(done.response.timestamp.domain, ClockDomainId::new(7));
    adapter.stop().unwrap();
}
