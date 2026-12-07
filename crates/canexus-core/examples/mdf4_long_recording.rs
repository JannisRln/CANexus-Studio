//! DEV-030/031 native MDF4 long-run qualification. The caller owns the
//! exclusive output directory and performs independent asammdf validation.
//! Usage: mdf4_long_recording NEW_DIRECTORY TARGET_BYTES SEGMENT_BYTES SEEKS

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    recording::{
        mdf4::{
            index::{load_or_build, IndexConfig, IndexOrigin},
            rolling::{RollingMdf4Config, RollingMdf4Recorder},
            Mdf4RecordingConfig, Mdf4Route, MDF4_RECORDING_BUFFER_BYTES,
        },
        pcapng::rolling::{CanRecordingFilter, RolloverPolicy},
        reader::CancelToken,
        RecordingPhase,
    },
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{
        correlation::{ClockCalibration, ClockEpoch},
        ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
    },
    SourceId,
};

const SOURCE: SourceId = SourceId::new(1);
const DOMAIN: ClockDomainId = ClockDomainId::new(3);
const REFERENCE: ClockEpoch = ClockEpoch {
    domain: ClockDomainId::new(7),
    generation: 1,
};
const BATCH: usize = 1024;
const QUEUE: usize = 16;
const WAIT: Duration = Duration::from_secs(60);
const SAMPLE_BATCHES: u64 = 64;
const MAX_TARGET: u64 = 16 << 30;
const MAX_SEGMENT: u64 = 64 << 20;
const MAX_SEEKS: usize = 100_000;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ensure(condition: bool, message: &'static str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(std::io::Error::other(message).into())
    }
}

fn debug_error(error: impl std::fmt::Debug) -> std::io::Error {
    std::io::Error::other(format!("{error:?}"))
}

fn resolution() -> TimestampResolution {
    TimestampResolution::new(1, 1).expect("positive resolution")
}

fn fixture(ordinal: u64) -> Observed<CanFrame> {
    let phase = ordinal % 4;
    let (flags, dlc, len) = match phase {
        0 => (CanFrameFlags::CLASSIC, 8, 8),
        1 => (
            CanFrameFlags {
                bit_rate_switch: true,
                ..CanFrameFlags::FD
            },
            15,
            64,
        ),
        2 => (
            CanFrameFlags {
                error_state_indicator: true,
                ..CanFrameFlags::FD
            },
            9,
            12,
        ),
        _ => (
            CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            },
            8,
            0,
        ),
    };
    let id = if ordinal.is_multiple_of(2) {
        CanId::standard((ordinal & 0x7ff) as u16)
    } else {
        CanId::extended(0x10000 | (ordinal & 0xffff) as u32)
    }
    .expect("fixture ID");
    let mut payload = [0; 64];
    for (index, byte) in payload[..len].iter_mut().enumerate() {
        *byte = ordinal.wrapping_add(index as u64) as u8;
    }
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence: ordinal,
        },
        channel: ChannelId::new(phase as u32),
        timestamp: EventTimestamp::new(
            ordinal * 1000,
            DOMAIN,
            resolution(),
            TimestampOrigin::Hardware,
            TimestampQuality::Synchronized,
        ),
        direction: if (ordinal / 4).is_multiple_of(2) {
            EventDirection::Rx
        } else {
            EventDirection::Tx
        },
        value: CanFrame::new(id, flags, dlc, &payload[..len]).expect("fixture frame"),
    }
}

fn verify(event: &Observed<CanFrame>, ordinal: u64) -> Result<()> {
    let wanted = fixture(ordinal);
    ensure(
        event.id.sequence == ordinal
            && event.id.source == SourceId::new(0)
            && event.timestamp.ticks == ordinal * 1000 + 100
            && event.timestamp.resolution == resolution()
            && event.channel == wanted.channel
            && event.direction == wanted.direction
            && event.value == wanted.value,
        "MDF4 read-back mismatch",
    )
}

fn peak_rss_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn directory_bytes(directory: &Path) -> Result<u64> {
    let mut bytes = 0_u64;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        ensure(entry.file_type()?.is_file(), "unexpected recording entry")?;
        bytes = bytes
            .checked_add(fs::metadata(entry.path())?.len())
            .ok_or_else(|| std::io::Error::other("disk counter overflow"))?;
    }
    Ok(bytes)
}

fn wait_written(recorder: &RollingMdf4Recorder, count: u64) -> Result<()> {
    let started = Instant::now();
    loop {
        let status = recorder.status();
        ensure(status.phase == RecordingPhase::Recording, "recorder failed")?;
        if status.written_events >= count {
            return Ok(());
        }
        ensure(started.elapsed() < WAIT, "writer stalled")?;
        thread::sleep(Duration::from_micros(100));
    }
}

fn check_budgets(capture: &BatchBudget, writer: &BatchBudget) -> Result<()> {
    ensure(
        capture.live_bytes() <= capture.limit_bytes()
            && capture.peak_bytes() <= capture.limit_bytes()
            && writer.live_bytes() <= writer.limit_bytes()
            && writer.peak_bytes() <= writer.limit_bytes(),
        "managed memory limit exceeded",
    )
}

fn millis(start: Instant) -> u64 {
    start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn latency_summary(samples: &mut [u64]) -> serde_json::Value {
    samples.sort_unstable();
    let percentile = |p: usize| samples[(samples.len() - 1) * p / 100];
    serde_json::json!({
        "count": samples.len(),
        "p50_ns": percentile(50),
        "p95_ns": percentile(95),
        "p99_ns": percentile(99),
        "max_ns": percentile(100),
    })
}

fn elapsed_ns(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn run(work: &Path, target: u64, segment_bytes: u64, seeks: usize) -> Result<serde_json::Value> {
    let directory = work.join("recording");
    let ingest = IngestConfig::new(BATCH, QUEUE, 2).map_err(debug_error)?;
    let capture_budget = BatchBudget::new(
        BoundedIngest::<CanFrame>::batch_bytes(ingest).map_err(debug_error)? * (QUEUE + 4),
    );
    let writer_budget = BatchBudget::new(MDF4_RECORDING_BUFFER_BYTES);
    let session = CaptureSession::start(
        SessionConfig {
            ingest,
            flush_after: Duration::from_millis(1),
            stop_grace: WAIT,
            clock: FlushClock::Manual,
        },
        capture_budget.clone(),
        &[SOURCE],
    )
    .map_err(debug_error)?;
    let input = session.input();
    let generation = input.generation();
    let routing = session.subscribe(SOURCE, QUEUE).map_err(debug_error)?;
    let trace = session.subscribe(SOURCE, QUEUE).map_err(debug_error)?;
    let mut recorder = RollingMdf4Recorder::start(RollingMdf4Config {
        recording: Mdf4RecordingConfig {
            destination: directory.clone(),
            generation,
            reference: REFERENCE,
            routes: (0..4)
                .map(|channel| Mdf4Route {
                    source: SOURCE,
                    channel: ChannelId::new(channel),
                    output_channel: ChannelId::new(channel),
                    calibration: ClockCalibration {
                        source: generation.clock_epoch(DOMAIN),
                        source_resolution: resolution(),
                        reference: REFERENCE,
                        anchor_tick: 0,
                        anchor_ns: 100,
                        rate: resolution(),
                        valid_ticks: 0..=u64::MAX - 100,
                        uncertainty_ns: 0,
                    },
                })
                .collect(),
            filter: CanRecordingFilter::default(),
            buffer_budget: writer_budget.clone(),
            queue_batches: QUEUE,
            max_events_per_batch: BATCH,
        },
        rollover: RolloverPolicy {
            max_bytes: Some(segment_bytes),
            max_duration: None,
        },
    })?;

    let started = Instant::now();
    let mut events = 0_u64;
    let mut batches = 0_u64;
    let mut samples = 0_u64;
    let mut growth_samples = 0_u64;
    let mut disk = 0;
    let mut queue_peak = 0_u64;
    loop {
        // A synthetic qualification source is paced before admission, not
        // after a loss. Hardware rate acceptance remains a separate gate.
        let acknowledged = events.saturating_sub((QUEUE as u64 - 1) * BATCH as u64);
        wait_written(&recorder, acknowledged)?;
        for ordinal in events..events + BATCH as u64 {
            input
                .submit(generation, fixture(ordinal))
                .map_err(debug_error)?;
        }
        let delivery = routing.recv_timeout(WAIT).map_err(debug_error)?;
        let traced = trace.recv_timeout(WAIT).map_err(debug_error)?;
        ensure(
            delivery.generation == generation
                && traced.generation == generation
                && delivery.batch.events() == traced.batch.events()
                && delivery.batch.len() == BATCH,
            "capture fan-out mismatch",
        )?;
        drop(traced);
        recorder.try_submit(delivery).map_err(debug_error)?;
        events += BATCH as u64;
        batches += 1;
        queue_peak = queue_peak.max(recorder.status().unacknowledged_events());
        check_budgets(&capture_budget, &writer_budget)?;

        if batches == 1 || batches.is_multiple_of(SAMPLE_BATCHES) {
            // Writer is idle after acknowledgement; no transient hard-link
            // duplicate or Windows directory enumeration size race.
            wait_written(&recorder, events)?;
            let progress = recorder.progress();
            let current = directory_bytes(&directory)?;
            ensure(
                current == progress.sealed_bytes + progress.active_flushed_bytes
                    && progress.active_bytes == progress.active_flushed_bytes
                    && current >= disk,
                "live disk growth or acknowledged bytes mismatch",
            )?;
            samples += 1;
            growth_samples += u64::from(current > disk);
            disk = current;
            if samples.is_multiple_of(128) {
                eprintln!("MDF4: {events} records, {disk} bytes before stop");
            }
            if disk >= target && samples >= 2 {
                break;
            }
        }
    }

    let status = session.stop();
    ensure(
        !status.incomplete_delivery
            && status.sources.len() == 1
            && status.sources[0].ingest.accepted_events == events
            && status.sources[0].ingest.rejected_events == 0
            && status.sources[0].budget_rejections == 0
            && status.subscriptions.len() == 2
            && status.subscriptions.iter().all(|subscriber| {
                subscriber.received_events == events
                    && subscriber.pending_events == 0
                    && subscriber.overflow_events == 0
                    && subscriber.discarded_events == 0
            }),
        "capture reported loss",
    )?;
    ensure(
        growth_samples >= 2 && !directory.join("mdf4-recording.complete").exists(),
        "recording did not grow before stop",
    )?;
    let status = recorder.finish(WAIT);
    ensure(
        status.phase == RecordingPhase::Complete
            && status.worker_exited
            && status.accepted_events == events
            && status.written_events == events
            && status.upstream_lost_events == 0
            && status.rejected_events == 0,
        "recording did not finish cleanly",
    )?;
    recorder.publish_completion()?;
    let progress = recorder.progress();
    let write_ms = millis(started);
    ensure(
        progress.sealed_bytes >= target
            && progress.sealed_bytes == disk
            && progress.sealed_events == events
            && progress.recorded_events == events
            && progress.filtered_events == 0
            && progress.active_bytes == 0
            && progress.active_flushed_bytes == 0,
        "final recording counts mismatch",
    )?;
    drop(recorder);
    drop(routing);
    drop(trace);
    drop(input);
    drop(session);
    check_budgets(&capture_budget, &writer_budget)?;
    ensure(
        capture_budget.live_bytes() == 0 && writer_budget.live_bytes() == 0,
        "managed pool lease leaked",
    )?;

    let write_rss = peak_rss_kib();
    let cancel = CancelToken::new();
    let cache = work.join("recording.cnxmfi");
    let config = IndexConfig::default();
    let started = Instant::now();
    let loaded = load_or_build(&directory, &cache, config, &cancel)?;
    let build_ms = millis(started);
    ensure(
        matches!(loaded.origin, IndexOrigin::Rebuilt(_))
            && loaded.save_error.is_none()
            && loaded.index.frames() == events
            && loaded.index.ordered(),
        "index build failed",
    )?;
    let points = loaded.index.point_count();
    let cache_bytes = fs::metadata(&cache)?.len();
    drop(loaded);

    let started = Instant::now();
    let loaded = load_or_build(&directory, &cache, config, &cancel)?;
    let reopen_ms = millis(started);
    ensure(
        loaded.origin == IndexOrigin::Cache && loaded.index.frames() == events,
        "index cache did not reopen",
    )?;
    let mut reader = loaded.index.cursor(cancel.clone());
    let started = Instant::now();
    let mut read = 0_u64;
    let mut last_segment = 0;
    while let Some(frame) = reader.read_next()? {
        verify(&frame.frame.observed, read)?;
        if frame.segment != last_segment {
            ensure(frame.segment == last_segment + 1, "segment sequence gap")?;
            last_segment = frame.segment;
        }
        read += 1;
    }
    let read_ms = millis(started);
    ensure(
        read == events && last_segment == progress.sealed_segments,
        "indexed stream count mismatch",
    )?;
    let mut ordinals = Vec::with_capacity(seeks);
    let mut times = Vec::with_capacity(seeks);
    // Deterministic full-range pseudorandom seeks, including both endpoints.
    let mut state = 0x43_41_4e_45_58_55_53_u64;
    for index in 0..seeks {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let ordinal = match index {
            0 => 0,
            1 => events - 1,
            _ => state % events,
        };
        let started = Instant::now();
        reader.seek_ordinal(ordinal)?;
        let frame = reader
            .read_next()?
            .ok_or_else(|| std::io::Error::other("seek EOF"))?;
        ordinals.push(elapsed_ns(started));
        verify(&frame.frame.observed, ordinal)?;
        let started = Instant::now();
        reader.seek_time(ordinal * 1000 + 100)?;
        let frame = reader
            .read_next()?
            .ok_or_else(|| std::io::Error::other("time seek EOF"))?;
        times.push(elapsed_ns(started));
        verify(&frame.frame.observed, ordinal)?;
    }

    Ok(serde_json::json!({
        "ok": true,
        "target_bytes": target,
        "segment_limit_bytes": segment_bytes,
        "recorded_bytes": progress.sealed_bytes,
        "disk_before_stop": disk,
        "records": events,
        "segments": progress.sealed_segments,
        "growth_samples": growth_samples,
        "samples": samples,
        "queue_peak_events": queue_peak,
        "capture_budget_bytes": capture_budget.limit_bytes(),
        "capture_peak_bytes": capture_budget.peak_bytes(),
        "writer_budget_bytes": writer_budget.limit_bytes(),
        "writer_peak_bytes": writer_budget.peak_bytes(),
        "write_peak_rss_kib": write_rss,
        "process_peak_rss_kib": peak_rss_kib(),
        "write_ms": write_ms,
        "index_build_and_save_ms": build_ms,
        "index_cache_reopen_ms": reopen_ms,
        "index_points": points,
        "index_cache_bytes": cache_bytes,
        "indexed_full_read_ms": read_ms,
        "ordinal_seek": latency_summary(&mut ordinals),
        "time_seek": latency_summary(&mut times),
    }))
}

fn main() -> ExitCode {
    let result = (|| -> Result<serde_json::Value> {
        let args = env::args_os().skip(1).collect::<Vec<_>>();
        ensure(
            args.len() == 4,
            "usage: mdf4_long_recording NEW_DIRECTORY TARGET_BYTES SEGMENT_BYTES SEEKS",
        )?;
        let work = PathBuf::from(&args[0]);
        let target: u64 = args[1].to_string_lossy().parse()?;
        let segment: u64 = args[2].to_string_lossy().parse()?;
        let seeks: usize = args[3].to_string_lossy().parse()?;
        ensure(
            (1..=MAX_TARGET).contains(&target)
                && ((1 << 20)..=MAX_SEGMENT).contains(&segment)
                && (2..=MAX_SEEKS).contains(&seeks),
            "target must be 1..16 GiB in bytes, segment 1..64 MiB, seeks 2..100000",
        )?;
        fs::create_dir(&work)?;
        run(&work, target, segment, seeks)
    })();
    match result {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("MDF4 qualification failed: {error}");
            println!(
                "{}",
                serde_json::json!({"ok": false, "error": error.to_string()})
            );
            ExitCode::FAILURE
        }
    }
}
