//! Wire fixtures and passive network monitoring regression tests.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    virtual_can::{VirtualCanAdapter, VirtualCanFixture},
    SourceId,
};
use canexus_plugin_canopen::canopen::{
    decode, DecodeError, Emergency, Heartbeat, Message, NetworkMonitor, NmtCommand, NmtTarget,
    NodeId, ObserveError, Presence, PresenceError,
};
use std::time::Duration;

fn node(raw: u8) -> NodeId {
    NodeId::new(raw).unwrap()
}

fn frame(id: u16, data: &[u8]) -> CanFrame {
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        data.len() as u8,
        data,
    )
    .unwrap()
}

fn event(sequence: u64, id: u16, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(2),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(9),
            TimestampResolution::new(125, 2).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: frame(id, data),
    }
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn monitor() -> NetworkMonitor {
    NetworkMonitor::new(SourceId::new(1), ChannelId::new(2))
}

#[test]
fn heartbeat_vectors_and_node_boundaries() {
    assert_eq!(NodeId::new(0), None);
    assert_eq!(NodeId::new(128), None);
    assert_eq!(node(127).get(), 127);
    for (raw, expected) in [
        (0, Heartbeat::BootUp),
        (4, Heartbeat::Stopped),
        (5, Heartbeat::Operational),
        (127, Heartbeat::PreOperational),
    ] {
        for id in [1, 127] {
            assert_eq!(
                decode(&frame(0x700 + u16::from(id), &[raw])),
                Ok(Some(Message::Heartbeat(node(id), expected)))
            );
        }
    }
    for raw in [1, 6, 0x84, 0x85, 0xff] {
        assert_eq!(
            decode(&frame(0x701, &[raw])),
            Err(DecodeError::InvalidHeartbeat(raw))
        );
    }
    assert_eq!(decode(&frame(0x700, &[5])), Ok(None));
    assert_eq!(decode(&frame(0x780, &[5])), Ok(None));
}

#[test]
fn nmt_and_emergency_wire_vectors() {
    for (raw, command) in [
        (1, NmtCommand::Start),
        (2, NmtCommand::Stop),
        (128, NmtCommand::EnterPreOperational),
        (129, NmtCommand::ResetNode),
        (130, NmtCommand::ResetCommunication),
    ] {
        assert_eq!(
            decode(&frame(0, &[raw, 0])),
            Ok(Some(Message::Nmt(NmtTarget::All, command)))
        );
        assert_eq!(
            decode(&frame(0, &[raw, 127])),
            Ok(Some(Message::Nmt(NmtTarget::Node(node(127)), command)))
        );
    }
    assert_eq!(
        decode(&frame(0, &[3, 0])),
        Err(DecodeError::InvalidCommand(3))
    );
    assert_eq!(
        decode(&frame(0, &[1, 128])),
        Err(DecodeError::InvalidTarget(128))
    );
    assert_eq!(
        decode(&frame(0xff, &[0x34, 0x12, 0x81, 1, 2, 3, 4, 5])),
        Ok(Some(Message::Emergency(
            node(127),
            Emergency {
                code: 0x1234,
                register: 0x81,
                manufacturer: [1, 2, 3, 4, 5],
            }
        )))
    );
    assert_eq!(decode(&frame(0x80, &[])), Ok(None));
}

#[test]
fn malformed_lengths_and_unrelated_frames_are_not_interpreted() {
    for (id, expected) in [(0, 2), (0x701, 1), (0x81, 8)] {
        for actual in 0..=8 {
            if actual != expected {
                assert_eq!(
                    decode(&frame(id, &vec![0; usize::from(actual)])),
                    Err(DecodeError::InvalidLength { expected, actual })
                );
            }
        }
    }
    for (id, flags, payload) in [
        (
            CanId::extended(0x701).unwrap(),
            CanFrameFlags::CLASSIC,
            &[5][..],
        ),
        (CanId::standard(0x701).unwrap(), CanFrameFlags::FD, &[5]),
        (
            CanId::standard(0x701).unwrap(),
            CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            },
            &[],
        ),
    ] {
        assert_eq!(
            decode(&CanFrame::new(id, flags, 1, payload).unwrap()),
            Ok(None)
        );
    }
    assert_eq!(decode(&frame(0x181, &[1, 2])), Ok(None));
}

#[test]
fn network_discovery_state_and_provenance_are_independent() {
    let mut monitor = monitor();
    let request = event(1, 0, &[1, 0]);
    monitor.observe(&request, ms(1)).unwrap();
    assert_eq!(monitor.nodes().count(), 0);
    let mut heartbeat = event(2, 0x702, &[127]);
    heartbeat.direction = EventDirection::Tx;
    monitor.observe(&heartbeat, ms(2)).unwrap();
    monitor.observe(&event(3, 0x701, &[0]), ms(3)).unwrap();
    monitor
        .observe(&event(4, 0x82, &[0x10, 0x23, 1, 0, 0, 0, 0, 0]), ms(4))
        .unwrap();
    let snapshot = monitor.node(node(2)).unwrap();
    let evidence = snapshot.heartbeat.unwrap();
    assert_eq!(evidence.event, heartbeat.id);
    assert_eq!(evidence.timestamp, heartbeat.timestamp);
    assert_eq!(evidence.direction, EventDirection::Tx);
    assert_eq!(evidence.observed_at, ms(2));
    assert_eq!(evidence.value, Heartbeat::PreOperational);
    assert_eq!(snapshot.emergency.unwrap().value.code, 0x2310);
    assert_eq!(
        monitor.node(node(1)).unwrap().heartbeat.unwrap().value,
        Heartbeat::BootUp
    );
    assert_eq!(
        monitor.nodes().map(|(id, _)| id.get()).collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        monitor.last_command(node(2)).unwrap().value,
        NmtCommand::Start
    );
    // A request alone never establishes an observed operational state.
    monitor.observe(&event(5, 0, &[2, 2]), ms(5)).unwrap();
    assert_eq!(
        monitor.last_command(node(2)).unwrap().value,
        NmtCommand::Stop
    );
    assert_eq!(
        monitor.last_command(node(1)).unwrap().value,
        NmtCommand::Start
    );
    monitor.observe(&event(6, 0, &[129, 0]), ms(6)).unwrap();
    assert_eq!(
        monitor.last_command(node(2)).unwrap().value,
        NmtCommand::ResetNode
    );
    assert_eq!(
        monitor.node(node(2)).unwrap().heartbeat.unwrap().value,
        Heartbeat::PreOperational
    );
    monitor.observe(&event(7, 0x702, &[5]), ms(7)).unwrap();
    assert_eq!(
        monitor.node(node(2)).unwrap().heartbeat.unwrap().value,
        Heartbeat::Operational
    );
}

#[test]
fn presence_timeout_boundary_and_recovery() {
    let mut monitor = monitor();
    assert_eq!(
        monitor.presence(node(1), ms(0), ms(10)),
        Ok(Presence::Unknown)
    );
    monitor.observe(&event(1, 0x701, &[0]), ms(10)).unwrap();
    assert_eq!(
        monitor.presence(node(1), ms(19), ms(10)),
        Ok(Presence::Fresh { age: ms(9) })
    );
    assert_eq!(
        monitor.presence(node(1), ms(20), ms(10)),
        Ok(Presence::TimedOut { age: ms(10) })
    );
    monitor.observe(&event(2, 0x81, &[0; 8]), ms(21)).unwrap();
    assert_eq!(
        monitor.presence(node(1), ms(21), ms(10)),
        Ok(Presence::TimedOut { age: ms(11) })
    );
    monitor.observe(&event(3, 0x701, &[4]), ms(22)).unwrap();
    assert_eq!(
        monitor.presence(node(1), ms(22), ms(10)),
        Ok(Presence::Fresh { age: ms(0) })
    );
    assert_eq!(
        monitor.presence(node(1), ms(21), ms(10)),
        Err(PresenceError::TimeRegression)
    );
    assert_eq!(
        monitor.presence(node(1), ms(22), ms(0)),
        Err(PresenceError::ZeroTimeout)
    );
}

#[test]
fn foreign_and_rejected_events_do_not_change_state() {
    let mut monitor = monitor();
    monitor.observe(&event(5, 0x701, &[5]), ms(5)).unwrap();
    let before = *monitor.node(node(1)).unwrap();
    let mut foreign = event(100, 0x701, &[4]);
    foreign.id.source = SourceId::new(9);
    assert_eq!(monitor.observe(&foreign, ms(100)), Ok(None));
    foreign.id.source = SourceId::new(1);
    foreign.channel = ChannelId::new(9);
    assert_eq!(monitor.observe(&foreign, ms(100)), Ok(None));
    assert_eq!(
        monitor.observe(&event(5, 0x701, &[4]), ms(6)),
        Err(ObserveError::NonIncreasingSequence)
    );
    assert_eq!(
        monitor.observe(&event(4, 0x701, &[4]), ms(6)),
        Err(ObserveError::NonIncreasingSequence)
    );
    assert_eq!(
        monitor.observe(&event(6, 0x701, &[4]), ms(4)),
        Err(ObserveError::TimeRegression)
    );
    assert_eq!(
        monitor.observe(&event(6, 0x701, &[6]), ms(6)),
        Err(ObserveError::Decode(DecodeError::InvalidHeartbeat(6)))
    );
    assert_eq!(monitor.node(node(1)), Some(&before));
    monitor.observe(&event(6, 0x701, &[4]), ms(5)).unwrap();
    assert_eq!(
        monitor.node(node(1)).unwrap().heartbeat.unwrap().value,
        Heartbeat::Stopped
    );
}

#[test]
fn all_127_nodes_fit_and_monitor_instances_are_isolated() {
    let mut first = monitor();
    let mut second = NetworkMonitor::new(SourceId::new(1), ChannelId::new(3));
    for raw in 1_u8..=127 {
        let mut observation = event(u64::from(raw), 0x700 + u16::from(raw), &[5]);
        first.observe(&observation, ms(u64::from(raw))).unwrap();
        assert_eq!(second.observe(&observation, ms(u64::from(raw))), Ok(None));
        observation.channel = ChannelId::new(3);
        second.observe(&observation, ms(u64::from(raw))).unwrap();
    }
    assert_eq!(first.nodes().count(), 127);
    assert_eq!(second.nodes().count(), 127);
    let mut observation = event(128, 0x701, &[4]);
    observation.channel = ChannelId::new(3);
    second.observe(&observation, ms(128)).unwrap();
    assert_eq!(
        first.node(node(1)).unwrap().heartbeat.unwrap().value,
        Heartbeat::Operational
    );
    assert_eq!(
        second.node(node(1)).unwrap().heartbeat.unwrap().value,
        Heartbeat::Stopped
    );
}

#[test]
fn virtual_capture_fans_out_to_monitor_and_unmodified_raw_consumer() {
    let source = SourceId::new(1);
    let channel = ChannelId::new(2);
    let frames = [
        frame(0x701, &[0]),
        frame(0x702, &[127]),
        frame(0, &[1, 0]),
        frame(0x701, &[5]),
        frame(0x81, &[0x10, 0x23, 1, 2, 3, 4, 5, 6]),
        frame(0x181, &[0xaa, 0xbb]),
        frame(0x702, &[5]),
        frame(0x701, &[4]),
    ];
    let fixtures: Vec<_> = frames
        .iter()
        .enumerate()
        .map(|(index, frame)| VirtualCanFixture {
            at_tick: index as u64,
            channel,
            direction: EventDirection::Rx,
            frame: *frame,
        })
        .collect();
    let mut adapter = VirtualCanAdapter::new(
        source,
        ClockDomainId::new(9),
        TimestampResolution::new(1_000_000, 1).unwrap(),
        &fixtures,
    )
    .unwrap();
    adapter.start().unwrap();

    let config = SessionConfig {
        ingest: IngestConfig::new(4, 8, 3).unwrap(),
        flush_after: ms(40),
        stop_grace: ms(30),
        clock: FlushClock::Manual,
    };
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let budget = BatchBudget::new(batch_bytes * 4);
    let session = CaptureSession::start(config, budget.clone(), &[source]).unwrap();
    let monitor_sub = session.subscribe(source, 2).unwrap();
    let raw_sub = session.subscribe(source, 2).unwrap();
    let input = session.input();
    let mut monitor = NetworkMonitor::new(source, channel);

    for block in 0..2 {
        for tick in (block * 4)..(block * 4 + 4) {
            assert!(input
                .poll_virtual(input.generation(), &mut adapter, tick as u64)
                .unwrap());
        }
        let decoded = monitor_sub.recv_timeout(Duration::from_secs(3)).unwrap();
        let raw = raw_sub.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(decoded.batch.shares_storage_with(&raw.batch));
        assert_eq!(decoded.batch.events().len(), 4);
        assert_eq!(raw.batch.events().len(), 4);
        for (index, observation) in decoded.batch.events().iter().enumerate() {
            let expected = frames[block * 4 + index];
            assert_eq!(observation.value, expected);
            let at = Duration::from_nanos(observation.timestamp.elapsed_ns().unwrap());
            monitor.observe(observation, at).unwrap();
            assert_eq!(*observation, raw.batch.events()[index]);
        }
    }

    assert_eq!(monitor.nodes().count(), 2);
    assert_eq!(
        monitor.node(node(1)).unwrap().heartbeat.unwrap().value,
        Heartbeat::Stopped
    );
    let emergency = monitor.node(node(1)).unwrap().emergency.unwrap();
    assert_eq!(emergency.value.code, 0x2310);
    assert_eq!(emergency.event.sequence, 4);
    assert_eq!(emergency.timestamp.origin, TimestampOrigin::Synthetic);
    assert_eq!(
        monitor.node(node(2)).unwrap().heartbeat.unwrap().value,
        Heartbeat::Operational
    );
    assert_eq!(
        monitor.presence(node(2), ms(16), ms(10)),
        Ok(Presence::TimedOut { age: ms(10) })
    );
    let stopped = session.stop();
    assert!(!stopped.incomplete_delivery);
    assert_eq!(stopped.sources[0].ingest.accepted_events, 8);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn loss_invalidates_presence_until_each_node_reports_again() {
    let mut monitor = monitor();
    monitor.observe(&event(1, 0x701, &[5]), ms(1)).unwrap();
    monitor.observe(&event(2, 0x702, &[5]), ms(2)).unwrap();
    monitor.note_loss_through(5);
    for id in [1, 2] {
        assert_eq!(
            monitor.presence(node(id), ms(2), ms(10)),
            Ok(Presence::Uncertain)
        );
    }
    assert_eq!(
        monitor.presence(node(3), ms(2), ms(10)),
        Ok(Presence::Unknown)
    );

    // A delayed pre-gap observation cannot restore freshness.
    monitor.observe(&event(3, 0x701, &[4]), ms(3)).unwrap();
    assert_eq!(
        monitor.presence(node(1), ms(3), ms(10)),
        Ok(Presence::Uncertain)
    );
    monitor.observe(&event(6, 0x701, &[5]), ms(6)).unwrap();
    // A late notification for an earlier loss does not invalidate this report.
    monitor.note_loss_through(4);
    assert_eq!(
        monitor.presence(node(1), ms(6), ms(10)),
        Ok(Presence::Fresh { age: ms(0) })
    );
    assert_eq!(
        monitor.presence(node(2), ms(6), ms(10)),
        Ok(Presence::Uncertain)
    );
    monitor.note_loss_through(7);
    assert_eq!(
        monitor.presence(node(1), ms(6), ms(10)),
        Ok(Presence::Uncertain)
    );
    monitor.observe(&event(8, 0x702, &[0]), ms(8)).unwrap();
    assert_eq!(
        monitor.presence(node(2), ms(8), ms(10)),
        Ok(Presence::Fresh { age: ms(0) })
    );
    assert_eq!(
        monitor.presence(node(1), ms(8), ms(10)),
        Ok(Presence::Uncertain)
    );
}

#[test]
fn emergency_wording_prefers_specific_codes_over_their_class() {
    use canexus_plugin_canopen::canopen::{emergency_description, error_register_text};
    assert_eq!(emergency_description(0x0000), "Error reset / no error");
    assert_eq!(emergency_description(0x2310), "Current, device output side");
    assert_eq!(emergency_description(0x2000), "Current");
    assert_eq!(
        emergency_description(0x8130),
        "Life guard or heartbeat error"
    );
    assert_eq!(emergency_description(0x81FF), "Communication");
    assert_eq!(emergency_description(0xFF01), "Device specific");
    assert_eq!(emergency_description(0xA000), "Unassigned error class");
    assert_eq!(error_register_text(0), "no error bits");
    assert_eq!(error_register_text(0x11), "generic, communication");
}
