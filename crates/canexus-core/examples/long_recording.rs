//! Opt-in long recording qualification (DEV-030, REQ-LOG-006, long recording).
//!
//! Streams deterministic synthetic classic CAN and CAN FD traffic through the
//! real rolling PCAPNG recorder under a small configured RAM budget until the
//! recording reaches a target size (default 8 GiB), then verifies with an
//! independent streaming reader pass that every record was recovered in order
//! across segment boundaries.
//!
//! Checks (any failure exits non-zero and prints a JSON line with
//! `"ok":false`):
//! - while recording, the destination directory grows (sampled on disk) and
//!   the encoded-minus-on-disk gap stays within a small bounded slack, so data
//!   is not held in RAM until Stop;
//! - the accounted pools (ingest `BatchBudget` and the recorder file-buffer
//!   `BatchBudget`) never report more live bytes than their configured limit
//!   at any sample, and their final peaks are within the limit;
//! - after `publish_completion`, `SegmentSet` is complete, and a streaming
//!   `PcapNgReader` pass over every segment (1 MiB read buffer, one frame at a
//!   time) reproduces every expected frame: count, strictly consecutive
//!   sequence numbers across segment boundaries, timeline, and an
//!   order-sensitive checksum of the payloads and identifiers;
//! - optionally (`--spill-quota`) a `TraceSpill` with its own cache quota
//!   receives the same stream; its disk use is checked against the quota and
//!   the retained rows are read back and compared with the fixture.
//!
//! Usage:
//! `long_recording [--bytes 8GiB] [--dir PATH] [--rollover 64MiB]
//! [--queue-batches N] [--spill-quota SIZE] [--seed S] [--keep]`
//!
//! Sizes accept `B`, `KiB`, `MiB`, `GiB`, `TiB` suffixes or plain bytes. The
//! recording needs about `--bytes` of free space in `--dir` (the independent
//! read needs the complete recording). Peak RSS is read from `VmHWM` on Linux
//! and reported as `null` elsewhere. Output: progress on stderr and exactly
//! one JSON summary line on stdout.

use std::{
    env,
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface,
        },
        reader::PcapNgReader,
        segments::SegmentSet,
        RecordingPhase,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_spill::{SpillConfig, SpillQuery, TraceSpill},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(1);
const DOMAIN: ClockDomainId = ClockDomainId::new(3);
const CHANNELS: u32 = 4;
const ANCHOR_NS: u64 = 1_700_000_000_000_000_000;
const BATCH_EVENTS: usize = 256;
const INGEST_QUEUE: usize = 8;
const SPILL_QUEUE: usize = 16;
const RECORDER_FILE_BUDGET: usize = 2 * (64 * 1024 + 512);
const DISK_SLACK_BYTES: u64 = 512 * 1024;
const SAMPLE_EVERY: Duration = Duration::from_millis(100);
const PROGRESS_EVERY: Duration = Duration::from_secs(5);
const READ_BUFFER: usize = 1 << 20;
const DEFAULT_BYTES: u64 = 8 << 30;
const DEFAULT_ROLLOVER: u64 = 64 << 20;
const DEFAULT_SEED: u64 = 0x0043_414e_4558_5553;

struct Args {
    bytes: u64,
    dir: PathBuf,
    rollover: u64,
    queue_batches: usize,
    spill_quota: Option<u64>,
    seed: u64,
    keep: bool,
}

fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim().replace('_', "");
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let number: u64 = digits.parse().map_err(|_| format!("bad size {text:?}"))?;
    let factor: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kib" | "k" => 1 << 10,
        "mib" | "m" => 1 << 20,
        "gib" | "g" => 1 << 30,
        "tib" | "t" => 1 << 40,
        _ => return Err(format!("unknown size unit in {text:?}")),
    };
    number
        .checked_mul(factor)
        .ok_or_else(|| format!("size {text:?} overflows"))
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        bytes: DEFAULT_BYTES,
        dir: env::temp_dir(),
        rollover: DEFAULT_ROLLOVER,
        queue_batches: 64,
        spill_quota: None,
        seed: DEFAULT_SEED,
        keep: false,
    };
    let mut it = env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--bytes" => args.bytes = parse_size(&value("--bytes")?)?,
            "--rollover" => args.rollover = parse_size(&value("--rollover")?)?,
            "--spill-quota" => args.spill_quota = Some(parse_size(&value("--spill-quota")?)?),
            "--queue-batches" => {
                args.queue_batches = value("--queue-batches")?
                    .parse()
                    .map_err(|_| "--queue-batches must be an integer".to_string())?;
            }
            "--seed" => {
                args.seed = value("--seed")?
                    .parse()
                    .map_err(|_| "--seed must be an integer".to_string())?;
            }
            "--dir" => args.dir = PathBuf::from(value("--dir")?),
            "--keep" => args.keep = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.bytes == 0 || args.rollover < 4096 || args.queue_batches < 4 {
        return Err("--bytes must be > 0, --rollover >= 4096, --queue-batches >= 4".into());
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            eprintln!(
                "Usage: long_recording [--bytes 8GiB] [--dir PATH] [--rollover 64MiB] \
                 [--queue-batches N] [--spill-quota SIZE] [--seed S] [--keep]"
            );
            return ExitCode::FAILURE;
        }
    };
    let work = args
        .dir
        .join(format!("canexus-long-recording-{}", std::process::id()));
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
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("FAILED: {message}");
            println!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&message));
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

/// Strictly increasing tick of ordinal `k` (1 tick = 1 ns).
fn ticks(seed: u64, k: u64) -> u64 {
    k * 1000 + mix(seed ^ k) % 1000
}

fn resolution() -> TimestampResolution {
    TimestampResolution::new(1, 1).expect("positive resolution")
}

/// Deterministic mixed frame for ordinal `k`: about one third CAN FD (up to
/// 64 bytes), the rest classic with occasional remote frames.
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
    let flags = event.value.flags();
    d ^= mix(u64::from(flags.format == CanFormat::Fd)
        | u64::from(flags.bit_rate_switch) << 1
        | u64::from(flags.error_state_indicator) << 2
        | u64::from(flags.remote) << 3
        | u64::from(event.direction == EventDirection::Tx) << 4);
    for (i, byte) in event.value.data().iter().enumerate() {
        d = d.rotate_left(5) ^ mix(u64::from(*byte) | (i as u64) << 8);
    }
    d
}

/// Order-sensitive running checksum over frame digests.
fn chain(state: u64, digest: u64) -> u64 {
    mix(state.rotate_left(1) ^ digest)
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

/// Escapes a message for a JSON string (quotes, backslashes, control chars).
fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

fn json_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "null".into(), |v| v.to_string())
}

/// Sum of file lengths directly inside `dir` (segments and `.partial`).
/// Each file is stat'ed by path: on Windows the size in a directory
/// enumeration entry is updated lazily for files held open.
fn directory_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| fs::metadata(entry.path()).ok())
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len())
                .sum()
        })
        .unwrap_or(0)
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

// ------------------------------------------------------------------ run

struct WriteOutcome {
    events: u64,
    checksum: u64,
    encoded_bytes: u64,
    seconds: f64,
    samples: u64,
    growth_samples: u64,
    max_buffered_events: u64,
    ingest_peak: usize,
    ingest_limit: usize,
    recorder_peak: usize,
    recorder_limit: usize,
    disk_before_stop: u64,
    spill: Option<SpillOutcome>,
}

struct SpillOutcome {
    quota: u64,
    peak_disk_bytes: u64,
    final_bytes: u64,
    written_events: u64,
    dropped_events: u64,
    quota_evicted_events: u64,
    verified_rows: u64,
    segment_bytes: u64,
}

fn run(args: &Args, work: &Path) -> Result<String, String> {
    let directory = work.join("rec");
    let outcome = write_recording(args, work, &directory)?;

    // Independent streaming read-back after finalization.
    let started = Instant::now();
    let set = SegmentSet::open(&directory).map_err(|e| format!("open set: {e:?}"))?;
    if !set.is_complete() {
        return Err(format!("recording incomplete: {:?}", set.issues()));
    }
    let segments = set.segments().len() as u64;
    let on_disk: u64 = set.segments().iter().map(|s| s.len).sum();
    let mut expected = 0_u64;
    let mut checksum = 0_u64;
    let mut boundaries = 0_u64;
    for segment in set.segments() {
        let file = File::open(&segment.path).map_err(|e| format!("open segment: {e}"))?;
        let mut reader = PcapNgReader::new(BufReader::with_capacity(READ_BUFFER, file));
        let first_of_segment = expected;
        loop {
            match reader.next_frame() {
                Ok(Some(frame)) => {
                    let want = fixture(args.seed, expected);
                    if frame.observed.id.sequence != expected
                        || frame.timeline_ns != ANCHOR_NS + ticks(args.seed, expected)
                        || digest(&frame.observed) != digest(&want)
                    {
                        return Err(format!(
                            "segment {} record {expected}: got sequence {}",
                            segment.number, frame.observed.id.sequence
                        ));
                    }
                    checksum = chain(checksum, digest(&frame.observed));
                    expected += 1;
                }
                Ok(None) => break,
                Err(error) => {
                    return Err(format!("segment {} read error: {error}", segment.number));
                }
            }
        }
        if expected == first_of_segment {
            return Err(format!("segment {} contained no frames", segment.number));
        }
        boundaries += 1;
    }
    let read_s = started.elapsed().as_secs_f64();
    if expected != outcome.events {
        return Err(format!("read {expected} records, wrote {}", outcome.events));
    }
    if checksum != outcome.checksum {
        return Err(format!(
            "checksum mismatch: wrote {:#x}, read {checksum:#x}",
            outcome.checksum
        ));
    }
    eprintln!(
        "read back {expected} records from {segments} segments in {read_s:.1} s ({:.1} MiB/s)",
        mib(on_disk) / read_s
    );

    let spill_json = match &outcome.spill {
        Some(s) => format!(
            "{{\"quota\":{},\"segment_bytes\":{},\"peak_disk_bytes\":{},\"final_bytes\":{},\
             \"written_events\":{},\"dropped_events\":{},\"quota_evicted_events\":{},\
             \"verified_rows\":{}}}",
            s.quota,
            s.segment_bytes,
            s.peak_disk_bytes,
            s.final_bytes,
            s.written_events,
            s.dropped_events,
            s.quota_evicted_events,
            s.verified_rows
        ),
        None => "null".into(),
    };
    Ok(format!(
        "{{\"ok\":true,\"target_bytes\":{},\"recording_bytes\":{},\"events\":{},\"segments\":{},\
         \"rollover\":{},\"write_seconds\":{:.3},\"write_mib_s\":{:.1},\"write_events_s\":{:.0},\
         \"read_seconds\":{:.3},\"read_mib_s\":{:.1},\"samples\":{},\"growth_samples\":{},\
         \"disk_bytes_before_stop\":{},\"encoded_bytes_before_stop\":{},\
         \"max_buffered_events\":{},\"ingest_pool\":{{\"limit\":{},\"peak\":{}}},\
         \"recorder_pool\":{{\"limit\":{},\"peak\":{}}},\"checksum\":\"{:#018x}\",\
         \"segment_boundaries_checked\":{},\"peak_rss_kib\":{},\"spill\":{}}}",
        args.bytes,
        on_disk,
        expected,
        segments,
        args.rollover,
        outcome.seconds,
        mib(on_disk) / outcome.seconds,
        outcome.events as f64 / outcome.seconds,
        read_s,
        mib(on_disk) / read_s,
        outcome.samples,
        outcome.growth_samples,
        outcome.disk_before_stop,
        outcome.encoded_bytes,
        outcome.max_buffered_events,
        outcome.ingest_limit,
        outcome.ingest_peak,
        outcome.recorder_limit,
        outcome.recorder_peak,
        checksum,
        boundaries.saturating_sub(1),
        json_u64(peak_rss_kib()),
        spill_json
    ))
}

fn write_recording(args: &Args, work: &Path, directory: &Path) -> Result<WriteOutcome, String> {
    let ingest_config = IngestConfig::new(BATCH_EVENTS, INGEST_QUEUE, 1)
        .map_err(|e| format!("ingest config: {e:?}"))?;
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(ingest_config)
        .map_err(|e| format!("batch bytes: {e:?}"))?;
    let spill_slots = if args.spill_quota.is_some() {
        SPILL_QUEUE
    } else {
        0
    };
    // Staged + ingest queue + recorder queue + spill queue + in-flight + admitting.
    let slots = INGEST_QUEUE + args.queue_batches + spill_slots + 8;
    let ingest_budget = BatchBudget::new(batch_bytes * slots);
    let recorder_budget = BatchBudget::new(RECORDER_FILE_BUDGET);
    let mut ingest = BoundedIngest::with_budget(SOURCE, ingest_config, ingest_budget.clone())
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
            max_bytes: Some(args.rollover),
            max_duration: None,
        },
        buffer_budget: recorder_budget.clone(),
        queue_batches: args.queue_batches,
        max_events_per_batch: BATCH_EVENTS,
    })
    .map_err(|e| format!("recorder: {e}"))?;

    let spill_segment = (args.rollover / 4).clamp(4096, 8 << 20);
    let spill = match args.spill_quota {
        Some(quota) => {
            let cache = work.join("cache");
            Some(
                TraceSpill::start(SpillConfig {
                    directory: cache,
                    source: SOURCE,
                    interfaces: interfaces(),
                    quota_bytes: quota.max(spill_segment * 2),
                    segment_bytes: spill_segment,
                    queue_batches: SPILL_QUEUE,
                    max_page_rows: 4096,
                })
                .map_err(|e| format!("spill: {e:?}"))?,
            )
        }
        None => None,
    };
    let spill_sink = spill.as_ref().map(TraceSpill::sink);

    let high_water = (args.queue_batches.saturating_sub(2) * BATCH_EVENTS) as u64;
    let started = Instant::now();
    let mut last_sample = Instant::now();
    let mut last_progress = Instant::now();
    let mut samples = 0_u64;
    let mut growth_samples = 0_u64;
    let mut best_disk = 0_u64;
    let mut max_buffered = 0_u64;
    let mut peak_spill_disk = 0_u64;
    let mut checksum = 0_u64;
    let mut pushed = 0_u64;

    let mut sample =
        |recorder: &RollingRecorder, pushed: u64, force_log: bool| -> Result<(u64, u64), String> {
            let status = recorder.status();
            let seg = recorder.segment_status();
            let encoded = seg.sealed_bytes + seg.active_bytes;
            let disk = directory_bytes(directory);
            let buffered = pushed.saturating_sub(status.written_events);
            max_buffered = max_buffered.max(buffered);
            let held = status.accepted_events - status.written_events;
            if held > high_water + BATCH_EVENTS as u64 {
                return Err(format!(
                    "recorder holds {held} unwritten events, above the bound {}",
                    high_water + BATCH_EVENTS as u64
                ));
            }
            samples += 1;
            if disk > best_disk {
                growth_samples += 1;
                best_disk = disk;
            }
            for (name, budget) in [("ingest", &ingest_budget), ("recorder", &recorder_budget)] {
                if budget.live_bytes() > budget.limit_bytes() {
                    return Err(format!(
                        "{name} pool live {} exceeds limit {}",
                        budget.live_bytes(),
                        budget.limit_bytes()
                    ));
                }
            }
            if let Some(spill) = &spill {
                peak_spill_disk = peak_spill_disk.max(directory_bytes(spill.directory()));
            }
            if force_log {
                eprintln!(
                    "{:>7.1}s written {:>9.1} MiB  on disk {:>9.1} MiB  buffered {:>7} events  \
                 ingest pool {}/{}  recorder pool {}/{}",
                    started.elapsed().as_secs_f64(),
                    mib(encoded),
                    mib(disk),
                    buffered,
                    ingest_budget.live_bytes(),
                    ingest_budget.limit_bytes(),
                    recorder_budget.live_bytes(),
                    recorder_budget.limit_bytes()
                );
            }
            Ok((encoded, disk))
        };

    let forward =
        |recorder: &mut RollingRecorder, batch: SharedBatch<CanFrame>| -> Result<(), String> {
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
            if let Some(sink) = &spill_sink {
                // Throttle instead of dropping so the spill is exercised fully.
                while spill
                    .as_ref()
                    .is_some_and(|s| s.stats().queued_batches + 2 >= SPILL_QUEUE)
                {
                    std::thread::sleep(Duration::from_micros(100));
                }
                sink.submit(batch.clone())
                    .map_err(|e| format!("spill submit: {e:?}"))?;
            }
            recorder
                .try_submit(batch)
                .map_err(|e| format!("submit: {e:?}"))
        };

    'produce: loop {
        for _ in 0..BATCH_EVENTS {
            let event = fixture(args.seed, pushed);
            checksum = chain(checksum, digest(&event));
            // The budget holds `slots` batches; a rejected push would be a
            // sizing bug, so it fails the run.
            ingest.push(event).map_err(|e| format!("push: {e:?}"))?;
            pushed += 1;
        }
        while let Ok(batch) = sink.try_recv() {
            forward(&mut recorder, batch)?;
        }
        if last_sample.elapsed() >= SAMPLE_EVERY {
            last_sample = Instant::now();
            let log = last_progress.elapsed() >= PROGRESS_EVERY;
            if log {
                last_progress = Instant::now();
            }
            let (enc, _) = sample(&recorder, pushed, log)?;
            if enc >= args.bytes {
                break 'produce;
            }
        }
    }
    ingest.flush().map_err(|e| format!("flush: {e:?}"))?;
    while let Ok(batch) = sink.try_recv() {
        forward(&mut recorder, batch)?;
    }
    // Last sample strictly before Stop (finish): the destination must already
    // hold (almost) everything that was encoded.
    let (enc_before_stop, disk_before_stop) = sample(&recorder, pushed, true)?;
    if disk_before_stop + DISK_SLACK_BYTES < enc_before_stop {
        return Err(format!(
            "destination lags: {disk_before_stop} B on disk vs {enc_before_stop} B encoded before Stop"
        ));
    }
    if growth_samples < 2 {
        return Err("destination did not grow during recording".into());
    }
    recorder.request_finish();
    let status = recorder.finish(Duration::from_secs(1800));
    let seconds = started.elapsed().as_secs_f64();
    if status.phase != RecordingPhase::Complete || status.written_events != pushed {
        return Err(format!("recording did not complete: {status:?}"));
    }
    recorder
        .publish_completion()
        .map_err(|e| format!("completion marker: {e}"))?;
    if ingest_budget.peak_bytes() > ingest_budget.limit_bytes()
        || recorder_budget.peak_bytes() > recorder_budget.limit_bytes()
    {
        return Err("a pool peak exceeded its limit".into());
    }

    let spill_outcome = match spill {
        Some(spill) => Some(verify_spill(
            args,
            &spill,
            pushed,
            spill_segment,
            peak_spill_disk,
        )?),
        None => None,
    };
    Ok(WriteOutcome {
        events: pushed,
        checksum,
        encoded_bytes: enc_before_stop,
        seconds,
        samples,
        growth_samples,
        max_buffered_events: max_buffered,
        ingest_peak: ingest_budget.peak_bytes(),
        ingest_limit: ingest_budget.limit_bytes(),
        recorder_peak: recorder_budget.peak_bytes(),
        recorder_limit: recorder_budget.limit_bytes(),
        disk_before_stop,
        spill: spill_outcome,
    })
}

/// Stops the spill and checks its quota, accounting and retained rows.
fn verify_spill(
    args: &Args,
    spill: &TraceSpill,
    pushed: u64,
    segment_bytes: u64,
    peak_disk: u64,
) -> Result<SpillOutcome, String> {
    let stats = spill.stop(Duration::from_secs(600));
    if stats.stop_timed_out || stats.write_errors != 0 {
        return Err(format!("spill unhealthy: {stats:?}"));
    }
    if stats.dropped_events != 0 || stats.written_events != pushed {
        return Err(format!(
            "spill lost events: written {} of {pushed}, dropped {}",
            stats.written_events, stats.dropped_events
        ));
    }
    // Committed bytes never exceed the quota. The sampled peak of bytes on
    // disk may exceed it by at most the in-flight batch (written before the
    // oldest segment is deleted), so it is checked against quota plus an upper
    // bound of one encoded batch (256 events, at most 256 B each).
    let max_batch_bytes = (BATCH_EVENTS * 256) as u64;
    if stats.bytes > stats.quota_bytes || peak_disk > stats.quota_bytes + max_batch_bytes {
        return Err(format!(
            "spill exceeded quota: {} B committed, sampled peak {peak_disk} B on disk, \
             quota {} (+{max_batch_bytes} in-flight batch)",
            stats.bytes, stats.quota_bytes
        ));
    }
    let (Some(oldest), Some(newest)) = (stats.oldest_sequence, stats.newest_sequence) else {
        return Err("spill retained nothing".into());
    };
    if newest != pushed - 1 {
        return Err(format!("spill newest {newest}, expected {}", pushed - 1));
    }
    let mut next = oldest;
    let mut rows = 0_u64;
    loop {
        let page = spill
            .query(&SpillQuery {
                first_sequence: next,
                last_sequence: newest,
                limit: 4096,
                filter: None,
                cancel: None,
            })
            .map_err(|e| format!("spill query: {e:?}"))?;
        for row in &page.rows {
            let want = fixture(args.seed, row.id.sequence);
            if row.id.sequence != next || digest(row) != digest(&want) {
                return Err(format!(
                    "spill row {} mismatch (expected {next})",
                    row.id.sequence
                ));
            }
            next += 1;
            rows += 1;
        }
        match page.next_sequence {
            Some(resume) if resume > next => next = resume,
            Some(_) => {}
            None => break,
        }
    }
    if rows != stats.written_events - stats.quota_evicted_events {
        return Err(format!(
            "spill returned {rows} rows, expected {}",
            stats.written_events - stats.quota_evicted_events
        ));
    }
    Ok(SpillOutcome {
        quota: stats.quota_bytes,
        peak_disk_bytes: peak_disk,
        final_bytes: stats.bytes,
        written_events: stats.written_events,
        dropped_events: stats.dropped_events,
        quota_evicted_events: stats.quota_evicted_events,
        verified_rows: rows,
        segment_bytes,
    })
}
