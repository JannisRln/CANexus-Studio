use std::{
    fs::{self, File},
    io,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, EventDirection, Observed},
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    interchange::mdf4::Mdf4Reader,
    recording::{
        mdf4::{
            inventory::{inspect_run, ReadMode, RunReader, RunState},
            rolling::{RollingMdf4Config, RollingMdf4Recorder},
            Mdf4Recorder, Mdf4RecordingConfig, Mdf4Route, Mdf4SubmitError,
            MDF4_RECORDING_BUFFER_BYTES,
        },
        pcapng::rolling::{CanRecordingFilter, RolloverPolicy},
        RecordingFailure, RecordingPhase,
    },
    session::{CaptureBatch, CaptureSession, FlushClock, Generation, SessionConfig},
    time::{
        correlation::{ClockCalibration, ClockEpoch},
        ClockDomainId, TimestampQuality, TimestampResolution,
    },
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(7);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);
const REFERENCE: ClockEpoch = ClockEpoch {
    domain: ClockDomainId::new(42),
    generation: 1,
};
const WAIT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "canexus-mdflive-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("temporary directory: {error}"),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn resolution() -> TimestampResolution {
    TimestampResolution::new(125, 2).unwrap()
}

fn session() -> CaptureSession {
    let config = SessionConfig {
        ingest: IngestConfig::new(2, 4, 2).unwrap(),
        flush_after: Duration::from_millis(1),
        stop_grace: WAIT,
        clock: FlushClock::Manual,
    };
    let bytes = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    CaptureSession::start(config, BatchBudget::new(bytes * 8), &[SOURCE]).unwrap()
}

fn config(path: PathBuf, generation: Generation) -> Mdf4RecordingConfig {
    let routes = [0, 1]
        .map(|channel| Mdf4Route {
            source: SOURCE,
            channel: ChannelId::new(channel),
            output_channel: ChannelId::new(channel + 5),
            calibration: ClockCalibration {
                source: generation.clock_epoch(DOMAIN),
                source_resolution: resolution(),
                reference: REFERENCE,
                anchor_tick: 0,
                anchor_ns: 100,
                rate: resolution(),
                valid_ticks: 0..=25,
                uncertainty_ns: 0,
            },
        })
        .to_vec();
    Mdf4RecordingConfig {
        destination: path,
        generation,
        reference: REFERENCE,
        routes,
        filter: CanRecordingFilter::default(),
        buffer_budget: BatchBudget::new(MDF4_RECORDING_BUFFER_BYTES),
        queue_batches: 4,
        max_events_per_batch: 2,
    }
}

fn observations() -> Vec<Observed<CanFrame>> {
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(SOURCE, DOMAIN, resolution(), &script).unwrap();
    adapter.start().unwrap();
    adapter.advance_to(25).unwrap();
    (0..script.len())
        .map(|_| adapter.next_due().unwrap().unwrap())
        .collect()
}

fn wait_written(recorder: &Mdf4Recorder, count: u64) {
    let start = Instant::now();
    loop {
        let status = recorder.status();
        if status.written_events == count {
            return;
        }
        assert_eq!(status.phase, RecordingPhase::Recording);
        assert!(start.elapsed() < WAIT);
        thread::yield_now();
    }
}

fn read(path: &std::path::Path) -> Vec<Observed<CanFrame>> {
    let mut reader = Mdf4Reader::new(File::open(path).unwrap()).unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        frames.push(frame);
    }
    frames
}

#[test]
fn live_capture_writes_directly_before_stop_and_preserves_independent_trace() {
    let temp = TempDir::new();
    let session = session();
    let input = session.input();
    let trace = session.subscribe(SOURCE, 4).unwrap();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let path = temp.0.join("live.mf4");
    let mut config = config(path.clone(), input.generation());
    config.filter.direction = Some(EventDirection::Rx);
    let budget = config.buffer_budget.clone();
    let mut recorder = Mdf4Recorder::start(config).unwrap();
    assert_eq!(budget.live_bytes(), MDF4_RECORDING_BUFFER_BYTES);
    let initial = recorder.progress().written_bytes;
    assert!(initial > 0);
    assert!(!path.exists());
    assert!(recorder.publish_completion().is_err());

    let events = observations();
    input.submit(input.generation(), events[0]).unwrap();
    session.advance_clock(Duration::from_millis(1)).unwrap();
    let delivery = routing.recv_timeout(WAIT).unwrap();
    let displayed = trace.recv_timeout(WAIT).unwrap();
    assert!(delivery.batch.shares_storage_with(&displayed.batch));
    recorder.try_submit(delivery).unwrap();
    assert_eq!(displayed.batch.events(), &events[..1]);
    wait_written(&recorder, 1);
    assert!(recorder.progress().written_bytes > initial);
    assert_eq!(
        fs::metadata(recorder.pending_path()).unwrap().len(),
        recorder.progress().written_bytes
    );
    assert!(Mdf4Reader::new(File::open(recorder.pending_path()).unwrap()).is_err());

    for event in &events[1..] {
        input.submit(input.generation(), *event).unwrap();
    }
    session.advance_clock(Duration::from_millis(2)).unwrap();
    for count in [2, 1] {
        let delivery = routing.recv_timeout(WAIT).unwrap();
        let displayed = trace.recv_timeout(WAIT).unwrap();
        assert_eq!(delivery.batch.len(), count);
        assert!(delivery.batch.shares_storage_with(&displayed.batch));
        recorder.try_submit(delivery).unwrap();
    }
    let stopped = session.stop();
    assert!(!stopped.incomplete_delivery);
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    assert_eq!(recorder.progress().recorded_events, 3);
    assert_eq!(recorder.progress().filtered_events, 1);
    assert_eq!(budget.live_bytes(), 0);
    assert_eq!(budget.peak_bytes(), MDF4_RECORDING_BUFFER_BYTES);
    assert!(!path.exists());
    recorder.publish_completion().unwrap();
    recorder.publish_completion().unwrap();
    assert!(!recorder.pending_path().exists());
    let actual = read(&path);
    let expected: Vec<_> = events
        .iter()
        .filter(|event| event.direction == EventDirection::Rx)
        .collect();
    assert_eq!(actual.len(), expected.len());
    for (frame, event) in actual.iter().zip(expected) {
        assert_eq!(frame.value, event.value);
        assert_eq!(frame.channel.get(), event.channel.get() + 5);
        assert_eq!(frame.direction, event.direction);
        assert_eq!(
            frame.timestamp.elapsed_ns(),
            Some(100 + event.timestamp.elapsed_ns().unwrap())
        );
    }
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
}

#[test]
fn stale_generation_is_rejected_before_admission() {
    let temp = TempDir::new();
    let first = session();
    let second = session();
    let input = first.input();
    let subscription = first.subscribe(SOURCE, 1).unwrap();
    let event = observations()[0];
    input.submit(input.generation(), event).unwrap();
    first.advance_clock(Duration::from_millis(1)).unwrap();
    let mut recorder = Mdf4Recorder::start(config(
        temp.0.join("stale.mf4"),
        second.input().generation(),
    ))
    .unwrap();
    assert_eq!(
        recorder.try_submit(subscription.recv_timeout(WAIT).unwrap()),
        Err(Mdf4SubmitError::StaleGeneration)
    );
    assert_eq!(recorder.status().accepted_events, 0);
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    assert!(read(recorder.destination()).is_empty());
    first.stop();
    second.stop();
}

#[test]
fn invalid_clock_or_route_fails_closed_and_upstream_loss_never_publishes() {
    let temp = TempDir::new();
    for case in 0..3 {
        let session = session();
        let input = session.input();
        let routing = session.subscribe(SOURCE, 2).unwrap();
        let mut recorder = Mdf4Recorder::start(config(
            temp.0.join(format!("case-{case}.mf4")),
            input.generation(),
        ))
        .unwrap();
        let mut event = observations()[0];
        if case == 0 {
            event.timestamp.quality = TimestampQuality::Discontinuous;
        } else if case == 1 {
            event.channel = ChannelId::new(99);
        }
        input.submit(input.generation(), event).unwrap();
        session.advance_clock(Duration::from_millis(1)).unwrap();
        recorder
            .try_submit(routing.recv_timeout(WAIT).unwrap())
            .unwrap();
        if case == 2 {
            wait_written(&recorder, 1);
            assert!(recorder.report_upstream_loss(1));
        }
        let status = recorder.finish(WAIT);
        let failure = if case == 2 {
            RecordingFailure::UpstreamLoss
        } else {
            RecordingFailure::Write(io::ErrorKind::InvalidData)
        };
        assert_eq!(status.phase, RecordingPhase::Incomplete(failure));
        assert!(recorder.publish_completion().is_err());
        assert!(!recorder.destination().exists());
        assert!(recorder.pending_path().exists());
        session.stop();
    }
}

#[test]
fn configuration_and_budget_rejected_before_file_creation_and_publish_never_overwrites() {
    let temp = TempDir::new();
    let session = session();
    let generation = session.input().generation();
    for case in 0..5 {
        let mut config = config(temp.0.join(format!("invalid-{case}.mf4")), generation);
        match case {
            0 => config.routes[1].output_channel = config.routes[0].output_channel,
            1 => config.routes[1].output_channel = ChannelId::new(u16::MAX.into()),
            2 => config.routes[1].calibration.reference.generation += 1,
            3 => config.buffer_budget = BatchBudget::new(MDF4_RECORDING_BUFFER_BYTES - 1),
            _ => config.queue_batches = 0,
        }
        assert!(Mdf4Recorder::start(config).is_err());
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
    }

    let path = temp.0.join("collision.mf4");
    let mut recorder = Mdf4Recorder::start(config(path.clone(), generation)).unwrap();
    assert!(Mdf4Recorder::start(config(path.clone(), generation)).is_err());
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    fs::write(&path, b"preserve").unwrap();
    assert_eq!(
        recorder.publish_completion().unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(path).unwrap(), b"preserve");
    assert!(recorder.pending_path().exists());
    session.stop();
}

#[test]
fn two_independent_clock_domains_require_explicit_common_reference_and_distinct_channels() {
    let temp = TempDir::new();
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 2).unwrap();
    let mut config = config(temp.0.join("clocks.mf4"), input.generation());
    let second_domain = ClockDomainId::new(10);
    config.routes[1].calibration.source = input.generation().clock_epoch(second_domain);
    config.routes[1].calibration.anchor_ns = 1000;
    config.routes[1].calibration.rate = TimestampResolution::new(10, 1).unwrap();
    config.routes[1].calibration.uncertainty_ns = 5;
    let mut recorder = Mdf4Recorder::start(config).unwrap();
    let mut events = observations();
    events[1].timestamp.domain = second_domain;
    for event in &events[..2] {
        input.submit(input.generation(), *event).unwrap();
    }
    let delivery = routing.recv_timeout(WAIT).unwrap();
    recorder
        .try_submit(CaptureBatch {
            generation: delivery.generation,
            batch: delivery.batch,
        })
        .unwrap();
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    let frames = read(recorder.destination());
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].timestamp.elapsed_ns(), Some(100));
    assert_eq!(frames[1].timestamp.elapsed_ns(), Some(1100));
    assert_eq!(frames[0].channel, ChannelId::new(5));
    assert_eq!(frames[1].channel, ChannelId::new(6));
    session.stop();
}

#[test]
#[ignore = "independent asammdf fixture; set CANEXUS_MDF4_LIVE_INTEROP_DIR"]
fn third_party_live_capture() {
    let directory = PathBuf::from(
        std::env::var_os("CANEXUS_MDF4_LIVE_INTEROP_DIR").expect("fixture destination"),
    );
    let path = directory.join("direct-live.mf4");
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let mut recorder = Mdf4Recorder::start(config(path, input.generation())).unwrap();
    for event in observations() {
        input.submit(input.generation(), event).unwrap();
    }
    for _ in 0..2 {
        recorder
            .try_submit(routing.recv_timeout(WAIT).unwrap())
            .unwrap();
    }
    assert!(!session.stop().incomplete_delivery);
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    assert_eq!(recorder.progress().recorded_events, 4);
}

fn header_bytes(temp: &TempDir, generation: Generation) -> u64 {
    let mut recorder = Mdf4Recorder::start(config(temp.0.join("header.mf4"), generation)).unwrap();
    let bytes = recorder.progress().written_bytes;
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    bytes
}

fn segment_path(directory: &std::path::Path, index: u64) -> PathBuf {
    directory.join(format!("segment-{index:020}.mf4"))
}

fn wait_rolling(recorder: &RollingMdf4Recorder, count: u64) {
    let start = Instant::now();
    while recorder.status().written_events < count {
        assert_eq!(recorder.status().phase, RecordingPhase::Recording);
        assert!(start.elapsed() < WAIT);
        thread::yield_now();
    }
}

fn submit_rolling(
    recorder: &mut RollingMdf4Recorder,
    session: &CaptureSession,
    routing: &canexus_core::session::Subscription,
    event: Observed<CanFrame>,
) {
    let input = session.input();
    input.submit(input.generation(), event).unwrap();
    session
        .advance_clock(Duration::from_millis(event.id.sequence + 1))
        .unwrap();
    recorder
        .try_submit(routing.recv_timeout(WAIT).unwrap())
        .unwrap();
}

#[test]
fn rolling_exact_size_keeps_reference_times_and_one_buffer() {
    let temp = TempDir::new();
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let header = header_bytes(&temp, input.generation());
    let limit = header + 86;
    let directory = temp.0.join("rolling");
    let config = config(directory.clone(), input.generation());
    let budget = config.buffer_budget.clone();
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config,
        rollover: RolloverPolicy {
            max_bytes: Some(limit),
            max_duration: None,
        },
    })
    .unwrap();
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    for (index, event) in observations().into_iter().enumerate() {
        submit_rolling(&mut recorder, &session, &routing, event);
        wait_rolling(&recorder, index as u64 + 1);
    }
    assert!(recorder.progress().sealed_segments >= 2);
    assert!(recorder.publish_completion().is_err());
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    let progress = recorder.progress();
    assert_eq!(progress.sealed_segments, 4);
    assert_eq!(progress.sealed_events, 4);
    assert_eq!(progress.active_bytes, 0);
    assert_eq!(progress.active_flushed_bytes, 0);
    assert_eq!(budget.live_bytes(), 0);
    assert_eq!(budget.peak_bytes(), MDF4_RECORDING_BUFFER_BYTES);
    assert!(!directory.join("mdf4-recording.complete").exists());
    recorder.publish_completion().unwrap();
    recorder.publish_completion().unwrap();
    let mut bytes = 0;
    for (index, expected) in observations().iter().enumerate() {
        let path = segment_path(&directory, index as u64 + 1);
        let size = fs::metadata(&path).unwrap().len();
        assert_eq!(
            size,
            header
                + if expected.value.flags().remote {
                    19
                } else {
                    86
                }
        );
        assert!(size <= limit);
        bytes += size;
        let actual = read(&path);
        assert_eq!(actual.len(), 1);
        assert_eq!(actual[0].value, expected.value);
        assert_eq!(actual[0].direction, expected.direction);
        assert_eq!(actual[0].channel.get(), expected.channel.get() + 5);
        assert_eq!(
            actual[0].timestamp.elapsed_ns(),
            Some(100 + expected.timestamp.elapsed_ns().unwrap())
        );
    }
    assert_eq!(bytes, progress.sealed_bytes);
    assert_eq!(
        fs::read_to_string(directory.join("mdf4-recording.complete")).unwrap(),
        format!("canexus-mdf4-recording-v1\nsegments=4\nrecorded=4\nfiltered=0\nbytes={bytes}\n")
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 5);
    session.stop();
}

#[test]
fn rolling_time_limit_is_lazy_and_filter_does_not_create_empty_segments() {
    let temp = TempDir::new();
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let mut config = config(temp.0.join("time"), input.generation());
    config.filter.direction = Some(EventDirection::Rx);
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config,
        rollover: RolloverPolicy {
            max_bytes: None,
            max_duration: Some(Duration::from_nanos(1)),
        },
    })
    .unwrap();
    for (index, event) in observations().into_iter().enumerate() {
        submit_rolling(&mut recorder, &session, &routing, event);
        wait_rolling(&recorder, index as u64 + 1);
        thread::sleep(Duration::from_millis(2));
        if index == 2 {
            assert_eq!(recorder.progress().sealed_segments, 1);
        }
    }
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    assert_eq!(recorder.progress().sealed_segments, 3);
    assert_eq!(recorder.progress().filtered_events, 1);
    recorder.publish_completion().unwrap();
    session.stop();
}

#[test]
fn rolling_failure_keeps_sealed_prefix_without_completion_marker() {
    let temp = TempDir::new();
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let header = header_bytes(&temp, input.generation());
    let directory = temp.0.join("loss");
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config(directory.clone(), input.generation()),
        rollover: RolloverPolicy {
            max_bytes: Some(header + 86),
            max_duration: None,
        },
    })
    .unwrap();
    for (index, event) in observations().into_iter().take(2).enumerate() {
        submit_rolling(&mut recorder, &session, &routing, event);
        wait_rolling(&recorder, index as u64 + 1);
    }
    assert_eq!(recorder.progress().sealed_segments, 1);
    assert!(recorder.report_upstream_loss(1));
    assert_eq!(
        recorder.finish(WAIT).phase,
        RecordingPhase::Incomplete(RecordingFailure::UpstreamLoss)
    );
    assert!(recorder.publish_completion().is_err());
    assert_eq!(read(&segment_path(&directory, 1)).len(), 1);
    assert!(directory
        .join("segment-00000000000000000002.mf4.partial")
        .exists());
    assert!(!directory.join("mdf4-recording.complete").exists());
    session.stop();
}

#[test]
fn rolling_rejects_bad_limits_and_does_not_overwrite_existing_files() {
    let temp = TempDir::new();
    let session = session();
    let generation = session.input().generation();
    let header = header_bytes(&temp, generation);
    let directory = temp.0.join("invalid");
    for policy in [
        RolloverPolicy {
            max_bytes: Some(header),
            max_duration: None,
        },
        RolloverPolicy {
            max_bytes: None,
            max_duration: Some(Duration::ZERO),
        },
    ] {
        assert!(RollingMdf4Recorder::start(RollingMdf4Config {
            recording: config(directory.clone(), generation),
            rollover: policy,
        })
        .is_err());
        assert!(!directory.exists());
    }
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config(directory.clone(), generation),
        rollover: RolloverPolicy::default(),
    })
    .unwrap();
    submit_rolling(&mut recorder, &session, &routing, observations()[0]);
    wait_rolling(&recorder, 1);
    let destination = segment_path(&directory, 1);
    fs::write(&destination, b"preserve").unwrap();
    assert_eq!(
        recorder.finish(WAIT).phase,
        RecordingPhase::Incomplete(RecordingFailure::Finalize(io::ErrorKind::AlreadyExists))
    );
    assert_eq!(fs::read(destination).unwrap(), b"preserve");
    assert!(recorder.publish_completion().is_err());
    session.stop();
}

#[test]
fn rolling_all_filtered_publishes_zero_segments() {
    let temp = TempDir::new();
    let session = session();
    let generation = session.input().generation();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let directory = temp.0.join("empty");
    let mut cfg = config(directory.clone(), generation);
    cfg.filter.channel = Some(ChannelId::new(99));
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: cfg,
        rollover: RolloverPolicy::default(),
    })
    .unwrap();
    for (index, event) in observations().into_iter().enumerate() {
        submit_rolling(&mut recorder, &session, &routing, event);
        wait_rolling(&recorder, index as u64 + 1);
    }
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    assert_eq!(recorder.progress().filtered_events, 4);
    assert_eq!(recorder.progress().sealed_segments, 0);
    recorder.publish_completion().unwrap();
    assert_eq!(
        fs::read_to_string(directory.join("mdf4-recording.complete")).unwrap(),
        "canexus-mdf4-recording-v1\nsegments=0\nrecorded=0\nfiltered=4\nbytes=0\n"
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    session.stop();
}

#[test]
#[ignore = "independent asammdf fixture; set CANEXUS_MDF4_LIVE_INTEROP_DIR"]
fn third_party_rolling_capture() {
    let directory = PathBuf::from(
        std::env::var_os("CANEXUS_MDF4_LIVE_INTEROP_DIR").expect("fixture destination"),
    );
    let temp = TempDir::new();
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let header = header_bytes(&temp, input.generation());
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config(directory.join("rolling"), input.generation()),
        rollover: RolloverPolicy {
            max_bytes: Some(header + 86),
            max_duration: None,
        },
    })
    .unwrap();
    for event in observations() {
        submit_rolling(&mut recorder, &session, &routing, event);
    }
    assert!(!session.stop().incomplete_delivery);
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    assert_eq!(recorder.progress().sealed_segments, 4);
}

fn inventory_fixture(temp: &TempDir, name: &str, commit: bool) -> PathBuf {
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let header = header_bytes(temp, input.generation());
    let directory = temp.0.join(name);
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config(directory.clone(), input.generation()),
        rollover: RolloverPolicy {
            max_bytes: Some(header + 86),
            max_duration: None,
        },
    })
    .unwrap();
    for event in observations() {
        submit_rolling(&mut recorder, &session, &routing, event);
    }
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    if commit {
        recorder.publish_completion().unwrap();
    }
    session.stop();
    directory
}

#[test]
fn inventory_committed_run_streams_in_segment_order_with_unique_ids() {
    let temp = TempDir::new();
    let path = inventory_fixture(&temp, "committed", true);
    let cancel = AtomicBool::new(false);
    let mut reader = RunReader::open(&path, ReadMode::CommittedOnly, &cancel).unwrap();
    let report = reader.report();
    assert_eq!(report.state, RunState::Committed);
    assert_eq!(report.readable_prefix_segments, 4);
    assert_eq!(report.sealed_segments, 4);
    assert_eq!(report.sealed_frames, 4);
    assert_eq!(report.sealed_bytes, report.marker.unwrap().bytes);
    for (index, expected) in observations().iter().enumerate() {
        let actual = reader.next_frame(&cancel).unwrap().unwrap();
        assert_eq!(actual.id.sequence, index as u64);
        assert_eq!(actual.value, expected.value);
        assert_eq!(actual.channel.get(), expected.channel.get() + 5);
        assert_eq!(actual.direction, expected.direction);
        assert_eq!(
            actual.timestamp.elapsed_ns(),
            Some(100 + expected.timestamp.elapsed_ns().unwrap())
        );
    }
    assert!(reader.next_frame(&cancel).unwrap().is_none());
    assert!(reader.next_frame(&cancel).unwrap().is_none());
}

#[test]
fn inventory_missing_marker_and_gaps_require_explicit_prefix_mode() {
    let temp = TempDir::new();
    let path = inventory_fixture(&temp, "gap", false);
    let cancel = AtomicBool::new(false);
    assert_eq!(
        inspect_run(&path, &cancel).unwrap().state,
        RunState::Incomplete
    );
    fs::remove_file(segment_path(&path, 3)).unwrap();
    let report = inspect_run(&path, &cancel).unwrap();
    assert_eq!(report.missing_segments, 1);
    assert_eq!(report.sealed_frames, 3);
    assert_eq!(report.readable_prefix_segments, 2);
    assert!(RunReader::open(&path, ReadMode::CommittedOnly, &cancel).is_err());
    let mut reader = RunReader::open(&path, ReadMode::SealedPrefix, &cancel).unwrap();
    assert_eq!(reader.report(), report);
    assert!(reader.next_frame(&cancel).unwrap().is_some());
    assert!(reader.next_frame(&cancel).unwrap().is_some());
    assert!(reader.next_frame(&cancel).unwrap().is_none());
}

#[test]
fn inventory_detects_corrupt_native_header_trailing_bytes_and_bad_marker() {
    let temp = TempDir::new();
    let path = inventory_fixture(&temp, "damaged", true);
    let cancel = AtomicBool::new(false);
    let second = segment_path(&path, 2);
    let third = segment_path(&path, 3);
    let mut data = fs::read(&second).unwrap();
    data[16] = b'X';
    fs::write(&second, data).unwrap();
    let mut data = fs::read(&third).unwrap();
    data.push(0);
    fs::write(&third, data).unwrap();
    let report = inspect_run(&path, &cancel).unwrap();
    assert_eq!(report.state, RunState::Inconsistent);
    assert_eq!(report.damaged_segments, 2);
    assert_eq!(report.readable_prefix_segments, 1);
    assert_eq!(report.sealed_frames, 2);
    let marker = path.join("mdf4-recording.complete");
    fs::write(&marker, b"canexus-recording-v1\nsegments=4\n").unwrap();
    assert!(inspect_run(&path, &cancel).unwrap().marker.is_none());
    fs::write(&marker, vec![b'x'; 257]).unwrap();
    assert_eq!(
        inspect_run(&path, &cancel).unwrap().state,
        RunState::Inconsistent
    );
}

#[test]
fn inventory_never_double_counts_pending_files_and_detects_unknown_entries() {
    let temp = TempDir::new();
    let path = inventory_fixture(&temp, "pending", true);
    let cancel = AtomicBool::new(false);
    let marker = path.join("mdf4-recording.complete");
    let pending_marker = path.join("mdf4-recording.complete.partial");
    fs::copy(&marker, &pending_marker).unwrap();
    assert_eq!(
        inspect_run(&path, &cancel).unwrap().state,
        RunState::Committed
    );
    let segment = segment_path(&path, 1);
    fs::copy(
        &segment,
        path.join("segment-00000000000000000001.mf4.partial"),
    )
    .unwrap();
    let mut bytes = fs::read(&segment).unwrap();
    bytes[60..62].copy_from_slice(&3_u16.to_le_bytes());
    fs::write(path.join("segment-00000000000000000005.mf4.partial"), bytes).unwrap();
    fs::write(
        path.join("segment-00000000000000000006.mf4.partial"),
        b"bad",
    )
    .unwrap();
    fs::create_dir(path.join("unknown")).unwrap();
    let report = inspect_run(&path, &cancel).unwrap();
    assert_eq!(report.state, RunState::Inconsistent);
    assert_eq!(report.sealed_frames, 4);
    assert_eq!(report.pending_segments, 3);
    assert_eq!(report.finalized_pending_segments, 1);
    assert_eq!(report.unfinalized_pending_segments, 1);
    assert_eq!(report.damaged_pending_segments, 1);
    assert_eq!(report.unexpected_entries, 1);
}

#[test]
fn inventory_cancel_and_extreme_index_do_not_scan_missing_range() {
    let temp = TempDir::new();
    let path = inventory_fixture(&temp, "extreme", true);
    let cancel = AtomicBool::new(true);
    assert_eq!(
        inspect_run(&path, &cancel).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    cancel.store(false, Ordering::Relaxed);
    fs::rename(segment_path(&path, 4), segment_path(&path, u64::MAX)).unwrap();
    let report = inspect_run(&path, &cancel).unwrap();
    assert_eq!(report.highest_sealed_index, u64::MAX);
    assert_eq!(report.missing_segments, u64::MAX - 4);
    assert_eq!(report.readable_prefix_segments, 3);
    let mut reader = RunReader::open(&path, ReadMode::SealedPrefix, &cancel).unwrap();
    assert!(reader.next_frame(&cancel).unwrap().is_some());
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(
        reader.next_frame(&cancel).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    cancel.store(false, Ordering::Relaxed);
    assert!(reader.next_frame(&cancel).is_err());
}

#[test]
fn inventory_empty_committed_run_is_readable_without_segments() {
    let temp = TempDir::new();
    let session = session();
    let path = temp.0.join("empty-run");
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config(path.clone(), session.input().generation()),
        rollover: RolloverPolicy::default(),
    })
    .unwrap();
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    let cancel = AtomicBool::new(false);
    let mut reader = RunReader::open(&path, ReadMode::CommittedOnly, &cancel).unwrap();
    assert_eq!(reader.report().state, RunState::Committed);
    assert!(reader.next_frame(&cancel).unwrap().is_none());
    session.stop();
}

#[cfg(target_os = "linux")]
#[path = "support/full_volume.rs"]
mod full_volume;

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an isolated small mounted filesystem; run the qualification workflow"]
fn real_volume_mdf4_rollover_failure_keeps_sealed_prefix_and_capture_continues() {
    use full_volume::FullVolume;

    let volume = FullVolume::new();
    let temp = TempDir::new();
    let session = session();
    let input = session.input();
    let routing = session.subscribe(SOURCE, 4).unwrap();
    let trace = session.subscribe(SOURCE, 4).unwrap();
    let header = header_bytes(&temp, input.generation());
    let directory = volume.path().join("recording");
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: config(directory.clone(), input.generation()),
        rollover: RolloverPolicy {
            max_bytes: Some(header + 86),
            max_duration: None,
        },
    })
    .unwrap();
    let expected = observations();
    for (index, event) in expected.iter().copied().take(2).enumerate() {
        submit_rolling(&mut recorder, &session, &routing, event);
        wait_rolling(&recorder, index as u64 + 1);
        assert_eq!(trace.recv_timeout(WAIT).unwrap().batch.events(), &[event]);
    }
    assert_eq!(recorder.progress().sealed_segments, 1);
    let sealed = segment_path(&directory, 1);
    let original = fs::read(&sealed).unwrap();

    volume.fill();
    submit_rolling(&mut recorder, &session, &routing, expected[2]);
    assert_eq!(
        trace.recv_timeout(WAIT).unwrap().batch.events(),
        &[expected[2]]
    );
    let deadline = Instant::now() + WAIT;
    while recorder.status().phase == RecordingPhase::Recording {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        recorder.finish(WAIT).phase,
        RecordingPhase::Incomplete(RecordingFailure::Write(std::io::ErrorKind::StorageFull))
    );
    assert!(recorder.publish_completion().is_err());
    assert!(!directory.join("mdf4-recording.complete").exists());
    assert_eq!(fs::read(&sealed).unwrap(), original);
    assert_eq!(read(&sealed).len(), 1);
    assert_eq!(read(&sealed)[0].value, expected[0].value);

    // Independent capture remains operational after the recorder is fenced.
    input.submit(input.generation(), expected[3]).unwrap();
    session
        .advance_clock(Duration::from_millis(expected[3].id.sequence + 1))
        .unwrap();
    assert_eq!(
        trace.recv_timeout(WAIT).unwrap().batch.events(),
        &[expected[3]]
    );
    let _ = routing.recv_timeout(WAIT).unwrap();
    volume.release();
    session.stop();
}
