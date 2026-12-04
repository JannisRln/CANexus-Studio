//! Headless integration of the virtual capture path with channel statistics.

use std::{mem::size_of, time::Duration};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed},
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{CaptureSession, FlushClock, SessionConfig, SessionPhase},
    statistics::traffic::{FrameCounts, TrafficChannel, TrafficWindow},
    time::{ClockDomainId, TimestampResolution},
    trace_history::{HistoryLimits, TraceHistory},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

#[test]
fn virtual_capture_feeds_statistics_without_consuming_trace_history() {
    let source = SourceId::new(1);
    let config = SessionConfig {
        ingest: IngestConfig::new(2, 2, 2).unwrap(),
        flush_after: Duration::from_secs(1),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let budget = BatchBudget::new(2 * batch_bytes);
    let session = CaptureSession::start(config, budget.clone(), &[source]).unwrap();
    let analysis = session.subscribe(source, 2).unwrap();
    let trace = session.subscribe(source, 2).unwrap();
    let input = session.input();
    let fixture = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        source,
        ClockDomainId::new(1),
        TimestampResolution::new(1_000, 1).unwrap(),
        &fixture,
    )
    .unwrap();
    adapter.start().unwrap();

    let mut counters = TrafficWindow::new(&[
        TrafficChannel {
            source,
            channel: ChannelId::new(0),
        },
        TrafficChannel {
            source,
            channel: ChannelId::new(1),
        },
    ])
    .unwrap();
    let mut history = TraceHistory::new(
        source,
        HistoryLimits::new(4 * size_of::<Observed<CanFrame>>(), 2, 4).unwrap(),
    );

    while input
        .poll_virtual(input.generation(), &mut adapter, 25)
        .unwrap()
    {}

    for _ in 0..2 {
        let delivered = analysis.recv_timeout(Duration::ZERO).unwrap();
        let retained = trace.recv_timeout(Duration::ZERO).unwrap();
        assert_eq!(delivered.generation, input.generation());
        assert_eq!(retained.generation, input.generation());
        assert!(delivered.batch.shares_storage_with(&retained.batch));
        for observation in delivered.batch.events() {
            counters.observe(observation).unwrap();
        }
        history.append(retained.batch).unwrap();
    }

    let interval = counters.finish_interval(Duration::from_secs(1)).unwrap();
    let channels = interval.channels();
    assert_eq!(
        channels[0].rx,
        FrameCounts {
            frames: 1,
            payload_bytes: 2,
            ..FrameCounts::default()
        }
    );
    assert_eq!(
        channels[0].tx,
        FrameCounts {
            frames: 1,
            remote_frames: 1,
            ..FrameCounts::default()
        }
    );
    assert_eq!(
        channels[1].rx,
        FrameCounts {
            frames: 2,
            fd_frames: 1,
            payload_bytes: 64,
            ..FrameCounts::default()
        }
    );
    assert_eq!(channels[1].tx, FrameCounts::default());
    assert_eq!(
        channels[1].rx.frames_per_second(interval.elapsed()),
        Some(2.0)
    );
    assert_eq!(history.stats().retained_events, 4);
    assert_eq!(history.stats().evicted_events, 0);
    assert_eq!(budget.live_bytes(), 2 * batch_bytes);

    let completed = session.stop();
    assert_eq!(completed.phase, SessionPhase::Stopped);
    assert!(!completed.incomplete_delivery);
    assert_eq!(completed.sources[0].ingest.accepted_events, 4);
    assert_eq!(analysis.status().unwrap().received_events, 4);
    assert_eq!(trace.status().unwrap().received_events, 4);
    drop(history);
    assert_eq!(budget.live_bytes(), 0);
}
