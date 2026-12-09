//! Passive ISO-TP monitoring against actual capture batches and raw events.

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, IngestConfig},
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use canexus_plugin_isotp::{
    monitor::{Error, Monitor, Notice, ResetReason, StreamConfig, StreamId},
    Addressing, Outcome, ReceiveError,
};

const SOURCE: SourceId = SourceId::new(1);
const CHANNEL: ChannelId = ChannelId::new(2);

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn session() -> CaptureSession {
    CaptureSession::start(
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 4).unwrap(),
            flush_after: ms(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(128 * 1024),
        &[SOURCE],
    )
    .unwrap()
}

fn config() -> StreamConfig {
    StreamConfig {
        channel: CHANNEL,
        direction: EventDirection::Rx,
        id: CanId::standard(0x700).unwrap(),
        addressing: Addressing::Normal,
        capacity: 64,
        timeout: ms(20),
    }
}

fn event(config: StreamConfig, sequence: u64, bytes: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: config.channel,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: config.direction,
        value: CanFrame::new(config.id, CanFrameFlags::CLASSIC, bytes.len() as u8, bytes)
            .unwrap(),
    }
}

const FF: &[u8] = &[0x10, 9, 1, 2, 3, 4, 5, 6];
const CF: &[u8] = &[0x21, 7, 8, 9];

#[test]
fn actual_session_batches_preserve_first_and_last_raw_identity() {
    let capture = session();
    let input = capture.input();
    let generation = input.generation();
    let sub = capture.subscribe(SOURCE, 4).unwrap();
    let cfg = config();
    let mut monitor = Monitor::new(generation, SOURCE, &[cfg], 64).unwrap();
    let unrelated = StreamConfig {
        id: CanId::standard(0x123).unwrap(),
        ..cfg
    };
    for (seq, event) in [
        event(cfg, 0, FF),
        event(unrelated, 1, &[0xff]),
        event(cfg, 2, CF),
    ]
    .into_iter()
    .enumerate()
    {
        input.submit(generation, event).unwrap();
        let batch = sub.recv_timeout(Duration::from_secs(3)).unwrap();
        monitor
            .consume_batch(&batch, ms(seq as u64), |notice| match notice {
                Notice::Frame {
                    stream,
                    first: Some(first),
                    current,
                    result: Ok(Outcome::Complete { data, interrupted }),
                } => {
                    assert_eq!(stream, StreamId(0));
                    assert_eq!(first.generation, generation);
                    assert_eq!(first.id.sequence, 0);
                    assert_eq!(current.id.sequence, 2);
                    assert_eq!(current.timestamp.ticks, 2);
                    assert_eq!(data, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
                    assert!(!interrupted);
                    assert_eq!(seq, 2);
                }
                Notice::Frame {
                    result: Ok(Outcome::InProgress { .. }),
                    ..
                } => assert_eq!(seq, 0),
                other => panic!("unexpected notice {other:?}"),
            })
            .unwrap();
    }
}

#[test]
fn channel_direction_and_extended_identifier_are_independent() {
    let capture = session();
    let generation = capture.input().generation();
    let cfg = config();
    let configs = [
        cfg,
        StreamConfig {
            channel: ChannelId::new(3),
            ..cfg
        },
        StreamConfig {
            direction: EventDirection::Tx,
            ..cfg
        },
        StreamConfig {
            id: CanId::extended(0x700).unwrap(),
            ..cfg
        },
    ];
    let mut monitor = Monitor::new(generation, SOURCE, &configs, 256).unwrap();
    let mut complete = Vec::new();
    for (i, cfg) in configs.into_iter().enumerate() {
        monitor
            .observe(generation, &event(cfg, i as u64, FF), ms(1), |_| {})
            .unwrap();
    }
    for (i, cfg) in configs.into_iter().enumerate() {
        monitor
            .observe(generation, &event(cfg, 4 + i as u64, CF), ms(2), |notice| {
                if let Notice::Frame {
                    stream,
                    first: Some(first),
                    result: Ok(Outcome::Complete { data, .. }),
                    ..
                } = notice
                {
                    assert_eq!(first.id.sequence, i as u64);
                    assert_eq!(data.len(), 9);
                    complete.push(stream);
                }
            })
            .unwrap();
    }
    assert_eq!(complete, [StreamId(0), StreamId(1), StreamId(2), StreamId(3)]);
}

#[test]
fn prefixed_routes_and_budget_validation() {
    let capture = session();
    let generation = capture.input().generation();
    let a = StreamConfig {
        addressing: Addressing::Prefix(0xa1),
        ..config()
    };
    let b = StreamConfig {
        addressing: Addressing::Prefix(0xb2),
        ..a
    };
    assert!(matches!(
        Monitor::new(generation, SOURCE, &[a, config()], 128),
        Err(Error::AmbiguousStream)
    ));
    assert!(matches!(
        Monitor::new(generation, SOURCE, &[a, a], 128),
        Err(Error::AmbiguousStream)
    ));
    assert!(matches!(
        Monitor::new(generation, SOURCE, &[a, b], 127),
        Err(Error::PayloadBudget)
    ));
    let mut monitor = Monitor::new(generation, SOURCE, &[a, b], 128).unwrap();
    let mut results = Vec::new();
    for (seq, address) in [0xa1, 0xff, 0xb2].into_iter().enumerate() {
        monitor
            .observe(
                generation,
                &event(a, seq as u64, &[address, 1, 0x42]),
                ms(seq as u64),
                |notice| {
                    if let Notice::Frame {
                        stream,
                        result: Ok(Outcome::Complete { data, .. }),
                        ..
                    } = notice
                    {
                        assert_eq!(data, [0x42]);
                        results.push(stream);
                    }
                },
            )
            .unwrap();
    }
    assert_eq!(results, [StreamId(0), StreamId(1)]);
}

#[test]
fn gaps_timeouts_and_explicit_loss_never_complete_partial_messages() {
    let capture = session();
    let generation = capture.input().generation();
    let cfg = config();
    let mut monitor = Monitor::new(generation, SOURCE, &[cfg], 64).unwrap();
    let mut resets = Vec::new();
    let mut errors = 0;
    let mut record = |notice: Notice<'_>| match notice {
        Notice::Reset { reason, progress, .. } => {
            assert_eq!(progress.received, 6);
            resets.push(reason);
        }
        Notice::Frame {
            result: Err(ReceiveError::UnexpectedConsecutive),
            ..
        } => errors += 1,
        Notice::Frame {
            result: Ok(Outcome::InProgress { .. }),
            ..
        } => {}
        other => panic!("unexpected notice {other:?}"),
    };
    monitor.observe(generation, &event(cfg, 0, FF), ms(0), &mut record).unwrap();
    monitor.observe(generation, &event(cfg, 2, CF), ms(1), &mut record).unwrap();
    monitor.observe(generation, &event(cfg, 3, FF), ms(2), &mut record).unwrap();
    monitor.expire(generation, ms(21), &mut record).unwrap();
    monitor.expire(generation, ms(22), &mut record).unwrap();
    monitor.observe(generation, &event(cfg, 4, CF), ms(22), &mut record).unwrap();
    monitor.observe(generation, &event(cfg, 5, FF), ms(23), &mut record).unwrap();
    monitor.notify_loss(generation, &mut record).unwrap();
    monitor.observe(generation, &event(cfg, 6, CF), ms(24), &mut record).unwrap();
    monitor.observe(generation, &event(cfg, 7, FF), ms(25), &mut record).unwrap();
    monitor.close(&mut record).unwrap();
    assert_eq!(errors, 3);
    assert_eq!(
        resets,
        [
            ResetReason::SequenceGap { previous: 0, next: 2 },
            ResetReason::Timeout,
            ResetReason::CaptureLoss,
            ResetReason::Stopped,
        ]
    );
    assert_eq!(
        monitor.observe(generation, &event(cfg, 8, CF), ms(26), |_| {}),
        Err(Error::Closed)
    );
}

#[test]
fn foreign_generation_source_and_stale_observation_do_not_mutate_state() {
    let capture = session();
    let other = session();
    let generation = capture.input().generation();
    let cfg = config();
    let mut monitor = Monitor::new(generation, SOURCE, &[cfg], 64).unwrap();
    monitor.observe(generation, &event(cfg, 1, FF), ms(1), |_| {}).unwrap();
    assert_eq!(
        monitor.observe(other.input().generation(), &event(cfg, 2, CF), ms(2), |_| {}),
        Err(Error::WrongGeneration)
    );
    let mut foreign = event(cfg, 2, CF);
    foreign.id.source = SourceId::new(99);
    assert_eq!(
        monitor.observe(generation, &foreign, ms(2), |_| {}),
        Err(Error::WrongSource)
    );
    assert_eq!(
        monitor.observe(generation, &event(cfg, 1, CF), ms(2), |_| {}),
        Err(Error::StaleObservation)
    );
    assert_eq!(
        monitor.observe(generation, &event(cfg, 2, CF), ms(0), |_| {}),
        Err(Error::NonMonotonicTime)
    );
    let mut completed = false;
    monitor
        .observe(generation, &event(cfg, 2, CF), ms(2), |notice| {
            completed = matches!(notice, Notice::Frame { result: Ok(Outcome::Complete { .. }), .. });
        })
        .unwrap();
    assert!(completed);
}
