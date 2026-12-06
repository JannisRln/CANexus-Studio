//! Scale benchmark for offline PCAPNG recordings (DEV-031).
//!
//! Phases, each wall-clock timed: (1) write a deterministic mixed classic/FD
//! multi-segment recording through the real rolling PCAPNG writer, (2) build
//! the `SetIndex` cold, (3) persist and reload it through the index cache,
//! (4) random seeks through the replay engine, (5) an Unbounded-speed full
//! replay. Output is a human table followed by one JSON summary line.
//!
//! Timing notes: phase 1 includes fixture generation, batch admission and the
//! writer including per-segment `sync_all`. Phase 5 times only the engine
//! poll calls; verification runs outside the timed region. All reads hit a
//! warm page cache. Peak RSS is the cumulative process high-water mark
//! (`VmHWM`, Linux only), sampled after each phase.
//!
//! Usage: `replay_scale [--events N] [--segment-bytes B] [--dir PATH]
//! [--keep] [--seed S] [--stride N]`

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        index_cache::{load_or_rebuild_set, IndexOrigin},
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface,
        },
        reader::{CancelToken, IndexConfig, ReaderLimits},
        replay::{ReplayEngine, ReplayState, Speed},
        segments::{SegmentReader, SegmentSet},
        RecordingPhase,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(1);
const DOMAIN: ClockDomainId = ClockDomainId::new(3);
const CHANNELS: u32 = 4;
const ANCHOR_NS: u64 = 1_700_000_000_000_000_000;
const BATCH_EVENTS: usize = 256;
const RECORDER_QUEUE: usize = 64;
const INGEST_QUEUE: usize = 8;
const SEEKS: usize = 1000;
const REPLAY_BATCH: usize = 4096;
const DEFAULT_EVENTS: u64 = 1_000_000;
const DEFAULT_SEGMENT_BYTES: u64 = 64 << 20;
const DEFAULT_SEED: u64 = 0x0043_414e_4558_5553;

struct Args {
    events: u64,
    segment_bytes: u64,
    dir: PathBuf,
    keep: bool,
    seed: u64,
    stride: u64,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        events: DEFAULT_EVENTS,
        segment_bytes: DEFAULT_SEGMENT_BYTES,
        dir: env::temp_dir(),
        keep: false,
        seed: DEFAULT_SEED,
        stride: IndexConfig::default().stride,
    };
    let mut it = env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        let number = |text: String, name: &str| {
            text.replace('_', "")
                .parse::<u64>()
                .map_err(|_| format!("{name} must be an unsigned integer"))
        };
        match flag.as_str() {
            "--events" => args.events = number(value("--events")?, "--events")?,
            "--segment-bytes" => {
                args.segment_bytes = number(value("--segment-bytes")?, "--segment-bytes")?;
            }
            "--seed" => args.seed = number(value("--seed")?, "--seed")?,
            "--stride" => args.stride = number(value("--stride")?, "--stride")?,
            "--dir" => args.dir = PathBuf::from(value("--dir")?),
            "--keep" => args.keep = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.events == 0 || args.stride == 0 {
        return Err("--events and --stride must be greater than zero".into());
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            eprintln!(
                "Usage: replay_scale [--events N] [--segment-bytes B] [--dir PATH] [--keep] [--seed S] [--stride N]"
            );
            return ExitCode::FAILURE;
        }
    };
    let work = args
        .dir
        .join(format!("canexus-replay-scale-{}", std::process::id()));
    if let Err(error) = fs::create_dir(&work) {
        eprintln!("cannot create {}: {error}", work.display());
        return ExitCode::FAILURE;
    }
    let result = run(&args, &work);
    if args.keep {
        eprintln!("kept {}", work.display());
    } else if let Err(error) = fs::remove_dir_all(&work) {
        eprintln!("cleanup of {} failed: {error}", work.display());
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("FAILED: {message}");
            ExitCode::FAILURE
        }
    }
}

// ------------------------------------------------------------------ fixture

fn mix(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// Strictly increasing tick of ordinal `k` (1 tick = 1 ns, closed form), so a
/// seek to the timeline of `k` must return exactly ordinal `k`.
fn ticks(seed: u64, k: u64) -> u64 {
    k * 1000 + mix(seed ^ k) % 1000
}

fn resolution() -> TimestampResolution {
    TimestampResolution::new(1, 1).expect("positive resolution")
}

/// Deterministic mixed frame for ordinal `k`: about one third FD (up to 64
/// bytes, varied BRS/ESI), the rest classic with occasional remote frames.
fn fixture(seed: u64, k: u64) -> Observed<CanFrame> {
    let h = mix(seed ^ k.rotate_left(7));
    let mut payload = [0_u8; 64];
    let (flags, dlc, len) = if h.is_multiple_of(3) {
        const FD: [(u8, usize); 4] = [(9, 12), (12, 24), (13, 32), (15, 64)];
        let (dlc, len) = FD[(h >> 8) as usize % FD.len()];
        let flags = CanFrameFlags {
            bit_rate_switch: (h >> 12) & 1 == 1,
            error_state_indicator: (h >> 13) & 7 == 0,
            ..CanFrameFlags::FD
        };
        (flags, dlc, len)
    } else if (h >> 16).is_multiple_of(16) {
        let flags = CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        };
        (flags, 1 + ((h >> 20) % 8) as u8, 0)
    } else {
        let dlc = 1 + ((h >> 20) % 8) as u8;
        (CanFrameFlags::CLASSIC, dlc, usize::from(dlc))
    };
    for (i, byte) in payload[..len].iter_mut().enumerate() {
        *byte = mix(h ^ i as u64) as u8;
    }
    let id = if (h >> 24) & 1 == 1 {
        CanId::extended((h >> 28) as u32 & 0x1fff_ffff)
    } else {
        CanId::standard((h >> 28) as u16 & 0x7ff)
    }
    .expect("masked CAN ID");
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence: k,
        },
        channel: ChannelId::new((k % u64::from(CHANNELS)) as u32),
        timestamp: EventTimestamp::new(
            ticks(seed, k),
            DOMAIN,
            resolution(),
            TimestampOrigin::Hardware,
            TimestampQuality::Synchronized,
        ),
        direction: if (h >> 40) & 1 == 0 {
            EventDirection::Rx
        } else {
            EventDirection::Tx
        },
        value: CanFrame::new(id, flags, dlc, &payload[..len]).expect("valid fixture frame"),
    }
}

/// Content digest of what a reader must reproduce for one frame.
fn digest(event: &Observed<CanFrame>) -> u64 {
    let mut d = mix(event.id.sequence ^ u64::from(event.channel.get()) << 40);
    d ^= mix(u64::from(event.value.id().raw()) ^ u64::from(event.value.dlc()) << 32);
    for (i, byte) in event.value.data().iter().enumerate() {
        d = d.rotate_left(5) ^ mix(u64::from(*byte) | (i as u64) << 8);
    }
    d
}

fn interfaces() -> Vec<PcapNgInterface> {
    (0..CHANNELS)
        .map(|channel| PcapNgInterface {
            source: SOURCE,
            channel: ChannelId::new(channel),
            clock: PcapNgClock {
                domain: DOMAIN,
                resolution: resolution(),
                anchor_ticks: 0,
                anchor_unix_ns: ANCHOR_NS,
            },
        })
        .collect()
}

// ------------------------------------------------------------------ reporting

/// Peak resident set size in KiB from `/proc/self/status` (`VmHWM`).
fn peak_rss_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

struct Phase {
    name: &'static str,
    seconds: f64,
    rate: String,
    rss_kib: Option<u64>,
}

fn rss_text(kib: Option<u64>) -> String {
    kib.map_or_else(|| "n/a".into(), |k| format!("{:.1} MiB", k as f64 / 1024.0))
}

fn rss_json(kib: Option<u64>) -> String {
    kib.map_or_else(|| "null".into(), |k| k.to_string())
}

fn percentile(sorted: &[Duration], per_mille: usize) -> Duration {
    let index = (sorted.len() * per_mille).div_ceil(1000).saturating_sub(1);
    sorted[index.min(sorted.len() - 1)]
}

// ------------------------------------------------------------------ run

fn run(args: &Args, work: &Path) -> Result<(), String> {
    let seed = args.seed;
    let total = args.events;
    let mut phases: Vec<Phase> = Vec::new();

    // Phase 1: write through the real rolling writer.
    let directory = work.join("rec");
    let started = Instant::now();
    let written_digest = write_recording(args, &directory)?;
    let write_s = started.elapsed().as_secs_f64();
    let set = SegmentSet::open(&directory).map_err(|e| format!("open set: {e:?}"))?;
    if !set.is_complete() {
        return Err(format!("recording incomplete: {:?}", set.issues()));
    }
    let segment_count = set.segments().len();
    let total_bytes: u64 = set.segments().iter().map(|s| s.len).sum();
    phases.push(Phase {
        name: "write",
        seconds: write_s,
        rate: format!(
            "{:.0} ev/s, {:.1} MiB/s",
            total as f64 / write_s,
            total_bytes as f64 / write_s / 1_048_576.0
        ),
        rss_kib: peak_rss_kib(),
    });

    // Phase 2: cold index build.
    let config = IndexConfig {
        stride: args.stride,
        ..IndexConfig::default()
    };
    let limits = ReaderLimits::default();
    let started = Instant::now();
    let built = set
        .build_index(config, limits, &CancelToken::new())
        .map_err(|e| format!("build index: {e:?}"))?;
    let build_s = started.elapsed().as_secs_f64();
    if built.frames != total || set.verify_frames(&built).is_some() || !built.ordered {
        return Err(format!(
            "index mismatch: frames {} expected {total}, ordered {}",
            built.frames, built.ordered
        ));
    }
    let entries: usize = built.files.iter().map(|f| f.entries.len()).sum();
    phases.push(Phase {
        name: "index_build",
        seconds: build_s,
        rate: format!(
            "{:.0} ev/s, {:.1} MiB/s",
            total as f64 / build_s,
            total_bytes as f64 / build_s / 1_048_576.0
        ),
        rss_kib: peak_rss_kib(),
    });

    // Phase 3: persist (miss: rebuild + save) then load (hit) and compare.
    let cache = work.join("cache");
    fs::create_dir(&cache).map_err(|e| format!("cache dir: {e}"))?;
    let started = Instant::now();
    let saved = load_or_rebuild_set(
        &cache,
        &directory,
        &set,
        config,
        limits,
        &CancelToken::new(),
    )
    .map_err(|e| format!("rebuild+save: {e:?}"))?;
    let save_s = started.elapsed().as_secs_f64();
    if !matches!(saved.origin, IndexOrigin::Rebuilt(_)) || saved.save_error.is_some() {
        return Err(format!("unexpected save outcome {:?}", saved.origin));
    }
    let started = Instant::now();
    let loaded = load_or_rebuild_set(
        &cache,
        &directory,
        &set,
        config,
        limits,
        &CancelToken::new(),
    )
    .map_err(|e| format!("load: {e:?}"))?;
    let load_s = started.elapsed().as_secs_f64();
    if !matches!(loaded.origin, IndexOrigin::Cache) || loaded.index != built {
        return Err("persisted index did not load identically from the cache".into());
    }
    if set.is_stale(&loaded.index) || set.verify_frames(&loaded.index).is_some() {
        return Err("loaded index failed validation".into());
    }
    let cache_bytes: u64 = fs::read_dir(&cache)
        .map_err(|e| format!("cache dir: {e}"))?
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum();
    phases.push(Phase {
        name: "index_rebuild_save",
        seconds: save_s,
        rate: format!("cache {cache_bytes} B"),
        rss_kib: peak_rss_kib(),
    });
    phases.push(Phase {
        name: "index_load",
        seconds: load_s,
        rate: format!("{entries} entries"),
        rss_kib: peak_rss_kib(),
    });

    // Phase 4: random seeks through the replay engine (batch of one).
    let reader = SegmentReader::new(&set, loaded.index.clone(), limits)
        .map_err(|e| format!("reader: {e:?}"))?;
    let mut engine = ReplayEngine::new(reader, 1).map_err(|e| format!("engine: {e:?}"))?;
    let now = Duration::ZERO;
    engine
        .set_speed(now, Speed::Unbounded)
        .map_err(|e| format!("speed: {e:?}"))?;
    engine.play(now).map_err(|e| format!("play: {e:?}"))?;
    let mut out = Vec::with_capacity(1);
    let mut latencies = Vec::with_capacity(SEEKS);
    for n in 0..SEEKS {
        let k = mix(seed ^ 0x5eed ^ n as u64) % total;
        let target = ANCHOR_NS + ticks(seed, k);
        out.clear();
        let started = Instant::now();
        engine
            .seek(now, target)
            .map_err(|e| format!("seek: {e:?}"))?;
        engine
            .poll(now, &mut out)
            .map_err(|e| format!("poll: {e:?}"))?;
        latencies.push(started.elapsed());
        let ok = out
            .first()
            .is_some_and(|f| f.observed.id.sequence == k && f.timeline_ns == target);
        if !ok {
            return Err(format!("seek to ordinal {k} returned {:?}", out.first()));
        }
    }
    // Untimed edge checks: before the first frame and beyond the last.
    out.clear();
    engine.seek(now, 0).map_err(|e| format!("seek: {e:?}"))?;
    engine
        .poll(now, &mut out)
        .map_err(|e| format!("poll: {e:?}"))?;
    if out.first().map(|f| f.observed.id.sequence) != Some(0) {
        return Err("seek before start did not yield ordinal 0".into());
    }
    out.clear();
    engine
        .seek(now, ANCHOR_NS + ticks(seed, total - 1))
        .map_err(|e| format!("seek: {e:?}"))?;
    engine
        .poll(now, &mut out)
        .map_err(|e| format!("poll: {e:?}"))?;
    if out.first().map(|f| f.observed.id.sequence) != Some(total - 1) {
        return Err("seek to last frame did not yield the last ordinal".into());
    }
    out.clear();
    engine
        .seek(now, ANCHOR_NS + ticks(seed, total - 1) + 1)
        .map_err(|e| format!("seek: {e:?}"))?;
    engine
        .poll(now, &mut out)
        .map_err(|e| format!("poll: {e:?}"))?;
    if !out.is_empty() {
        return Err("seek beyond the end emitted a frame".into());
    }
    drop(engine);
    latencies.sort_unstable();
    let (p50, p99, max) = (
        percentile(&latencies, 500),
        percentile(&latencies, 990),
        *latencies.last().expect("seeks"),
    );
    phases.push(Phase {
        name: "seek_1000",
        seconds: latencies.iter().map(Duration::as_secs_f64).sum(),
        rate: format!(
            "p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms",
            p50.as_secs_f64() * 1e3,
            p99.as_secs_f64() * 1e3,
            max.as_secs_f64() * 1e3
        ),
        rss_kib: peak_rss_kib(),
    });

    // Phase 5: Unbounded full replay; only engine polls are timed.
    let reader =
        SegmentReader::new(&set, loaded.index, limits).map_err(|e| format!("reader: {e:?}"))?;
    let mut engine =
        ReplayEngine::new(reader, REPLAY_BATCH).map_err(|e| format!("engine: {e:?}"))?;
    engine
        .set_speed(now, Speed::Unbounded)
        .map_err(|e| format!("speed: {e:?}"))?;
    engine.play(now).map_err(|e| format!("play: {e:?}"))?;
    let mut batch = Vec::with_capacity(REPLAY_BATCH);
    let (mut count, mut replay_digest, mut order_errors) = (0_u64, 0_u64, 0_u64);
    let mut polled = Duration::ZERO;
    loop {
        batch.clear();
        let started = Instant::now();
        let status = engine
            .poll(now, &mut batch)
            .map_err(|e| format!("replay poll: {e:?}"))?;
        polled += started.elapsed();
        for frame in &batch {
            order_errors += u64::from(
                frame.observed.id.sequence != count
                    || frame.timeline_ns != ANCHOR_NS + ticks(seed, count),
            );
            replay_digest ^= digest(&frame.observed);
            count += 1;
        }
        if status.state != ReplayState::Playing || (status.emitted == 0 && batch.is_empty()) {
            break;
        }
    }
    if engine.truncated() || engine.skipped_invalid() != 0 {
        return Err("replay reported truncation or invalid packets".into());
    }
    if count != total || order_errors != 0 || replay_digest != written_digest {
        return Err(format!(
            "replay mismatch: frames {count}/{total}, order errors {order_errors}, digest match {}",
            replay_digest == written_digest
        ));
    }
    let replay_s = polled.as_secs_f64();
    phases.push(Phase {
        name: "replay_unbounded",
        seconds: replay_s,
        rate: format!(
            "{:.0} fr/s, {:.1} MiB/s",
            total as f64 / replay_s,
            total_bytes as f64 / replay_s / 1_048_576.0
        ),
        rss_kib: peak_rss_kib(),
    });

    // Output.
    println!(
        "replay_scale events={total} segments={segment_count} bytes={total_bytes} seed=0x{seed:x} profile={}",
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );
    println!(
        "{:<20} {:>10}  {:<40} {:>12}",
        "phase", "seconds", "throughput", "peak RSS"
    );
    for p in &phases {
        println!(
            "{:<20} {:>10.3}  {:<40} {:>12}",
            p.name,
            p.seconds,
            p.rate,
            rss_text(p.rss_kib)
        );
    }
    println!("verified: frame count, order/timeline, content digest, {SEEKS} seek ordinals");
    let secs = |name: &str| {
        phases
            .iter()
            .find(|p| p.name == name)
            .map_or(0.0, |p| p.seconds)
    };
    println!(
        "{{\"events\":{total},\"segments\":{segment_count},\"bytes\":{total_bytes},\"seed\":{seed},\
\"write_s\":{:.3},\"index_build_s\":{:.3},\"index_rebuild_save_s\":{:.3},\"index_load_s\":{:.6},\
\"index_entries\":{entries},\"cache_bytes\":{cache_bytes},\
\"seek_p50_us\":{},\"seek_p99_us\":{},\"seek_max_us\":{},\
\"replay_s\":{:.3},\"replay_frames_per_s\":{:.0},\"replay_bytes_per_s\":{:.0},\
\"peak_rss_kib\":{},\"verified\":true}}",
        secs("write"),
        secs("index_build"),
        secs("index_rebuild_save"),
        secs("index_load"),
        p50.as_micros(),
        p99.as_micros(),
        max.as_micros(),
        replay_s,
        total as f64 / replay_s,
        total_bytes as f64 / replay_s,
        rss_json(peak_rss_kib()),
    );
    Ok(())
}

/// Records `args.events` fixture frames and returns the XOR content digest.
fn write_recording(args: &Args, directory: &Path) -> Result<u64, String> {
    let ingest_config = IngestConfig::new(BATCH_EVENTS, INGEST_QUEUE, 1)
        .map_err(|e| format!("ingest config: {e:?}"))?;
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(ingest_config)
        .map_err(|e| format!("batch bytes: {e:?}"))?;
    // Staged + ingest queue + recorder queue + in-flight + one being admitted.
    let slots = INGEST_QUEUE + RECORDER_QUEUE + 8;
    let budget = BatchBudget::new(batch_bytes * slots);
    let mut ingest = BoundedIngest::with_budget(SOURCE, ingest_config, budget)
        .map_err(|e| format!("ingest: {e:?}"))?;
    let (_, sink) = ingest
        .subscribe(OverflowPolicy::DropNewest, INGEST_QUEUE)
        .map_err(|e| format!("subscribe: {e:?}"))?;
    ingest.start().map_err(|e| format!("start: {e:?}"))?;
    let mut recorder = RollingRecorder::start(RollingConfig {
        directory: directory.to_path_buf(),
        interfaces: interfaces(),
        filter: CanRecordingFilter::default(),
        rollover: RolloverPolicy {
            max_bytes: Some(args.segment_bytes),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(2 * (64 * 1024 + 512)),
        queue_batches: RECORDER_QUEUE,
        max_events_per_batch: BATCH_EVENTS,
    })
    .map_err(|e| format!("recorder: {e}"))?;

    let high_water = ((RECORDER_QUEUE - 2) * BATCH_EVENTS) as u64;
    let mut digest_xor = 0_u64;
    let forward = |recorder: &mut RollingRecorder, batch: SharedBatch<CanFrame>| {
        // Throttle: a full recorder queue would fence the recording.
        loop {
            let status = recorder.status();
            if status.accepted_events - status.written_events < high_water {
                break;
            }
            if status.phase != RecordingPhase::Recording {
                return Err(format!("recorder stopped: {:?}", status.phase));
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        recorder
            .try_submit(batch)
            .map_err(|e| format!("submit: {e:?}"))
    };
    for k in 0..args.events {
        let event = fixture(args.seed, k);
        digest_xor ^= digest(&event);
        ingest.push(event).map_err(|e| format!("push: {e:?}"))?;
        if (k + 1) % BATCH_EVENTS as u64 == 0 {
            while let Ok(batch) = sink.try_recv() {
                forward(&mut recorder, batch)?;
            }
        }
    }
    ingest.flush().map_err(|e| format!("flush: {e:?}"))?;
    while let Ok(batch) = sink.try_recv() {
        forward(&mut recorder, batch)?;
    }
    recorder.request_finish();
    let status = recorder.finish(Duration::from_secs(600));
    if status.phase != RecordingPhase::Complete || status.written_events != args.events {
        return Err(format!("recording did not complete: {status:?}"));
    }
    recorder
        .publish_completion()
        .map_err(|e| format!("completion marker: {e}"))?;
    Ok(digest_xor)
}
