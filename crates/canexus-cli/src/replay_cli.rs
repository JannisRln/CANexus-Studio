//! Headless virtual replay command (`canexus-cli replay`).
//!
//! Drives the sans-IO `ReplayEngine` with a real monotonic clock and delivers
//! the frames as a paced in-process virtual output stream (counted and, with
//! `--output`, written to a log file). No bus or hardware transmission exists
//! here: nothing here can
//! reach physical hardware (REQ-TX-017: that needs a separate, explicitly
//! confirmed action which this command does not offer).
//!
//! Interchange inputs (ASC, BLF, MF4) are read by a forward-only source that
//! rewinds by reopening the file. Native MDF4 recording directories use
//! sparse indexed access and an optional explicitly requested external cache.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs::{self, File},
    io::{BufReader, Write},
    path::Path,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed},
    interchange::TimeOrigin,
    recording::{
        mdf4::index::{
            load_or_build, IndexConfig as Mdf4IndexConfig, IndexOrigin, IndexedReader, RunIndex,
        },
        reader::{
            build_index, CancelToken, FileSource, IndexConfig, PcapNgReader, ReadError,
            ReadErrorKind, ReaderLimits, RecordedFrame,
        },
        replay::{FrameSource as CoreFrameSource, ReplayEngine, ReplayState, Speed},
        segments::{SegmentReader, SegmentSet},
    },
};

use crate::{log_format, make_sink, open_frame_source, FrameSink, LogFormat};

/// A frame emitted later than its due time by more than this is "late" (DEV-DEC-018).
const LATE_THRESHOLD: Duration = Duration::from_millis(5);
/// Frames per engine poll.
const BATCH: usize = 256;
/// Longest single sleep so the loop stays responsive.
const MAX_SLEEP: Duration = Duration::from_millis(20);
/// Distinct virtual channels accepted (memory bound for per-channel counts).
const MAX_CHANNELS: usize = 65_536;

enum Failure {
    Usage(String),
    Runtime(String),
}

use Failure::{Runtime, Usage};

struct Options {
    input: String,
    speed: Speed,
    range_s: Option<(f64, f64)>,
    loops: u64,
    map: BTreeMap<u32, u32>,
    json: bool,
    output: Option<(String, LogFormat)>,
    index_cache: Option<String>,
}

pub(crate) fn run(arguments: &[std::ffi::OsString]) -> ExitCode {
    let result = arguments
        .iter()
        .map(|a| {
            a.to_str()
                .map(str::to_owned)
                .ok_or_else(|| Usage("arguments must be valid Unicode".into()))
        })
        .collect::<Result<Vec<_>, _>>()
        .and_then(|args| parse(&args))
        .and_then(|options| replay(&options));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Usage(message)) => {
            eprintln!("canexus-cli: {message}\n\nusage: canexus-cli replay <INPUT> [--speed X | --max] [--range START_S END_S] [--loop N] [--channel-map FILE_CH=VIRT_CH ...] [--output FILE] [--mdf4-index-cache FILE.cnxmfi] [--json]");
            ExitCode::from(2)
        }
        Err(Runtime(message)) => {
            eprintln!("canexus-cli: {message}");
            ExitCode::FAILURE
        }
    }
}

fn parse(args: &[String]) -> Result<Options, Failure> {
    let mut input = None;
    let mut speed = None;
    let mut range_s = None;
    let mut loops = 1_u64;
    let mut map = BTreeMap::new();
    let mut json = false;
    let mut output = None;
    let mut index_cache = None;
    let mut iter = args.iter().peekable();
    let number = |value: Option<&String>, what: &str| -> Result<f64, Failure> {
        let value = value.ok_or_else(|| Usage(format!("{what} needs a value")))?;
        value
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| Usage(format!("invalid {what} `{value}`")))
    };
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--mdf4-index-cache" => {
                let path = iter
                    .next()
                    .ok_or_else(|| Usage("--mdf4-index-cache needs a file".into()))?;
                if Path::new(path).extension().and_then(|ext| ext.to_str()) != Some("cnxmfi") {
                    return Err(Usage("--mdf4-index-cache requires .cnxmfi".into()));
                }
                if index_cache.replace(path.clone()).is_some() {
                    return Err(Usage("--mdf4-index-cache given twice".into()));
                }
            }
            "--output" => {
                let path = iter
                    .next()
                    .ok_or_else(|| Usage("--output needs a file".into()))?;
                let format = match log_format(path) {
                    Some(
                        f @ (LogFormat::Asc | LogFormat::Csv | LogFormat::Blf | LogFormat::Mdf4),
                    ) => f,
                    _ => {
                        return Err(Usage(format!(
                            "unsupported --output `{path}`: expected .asc, .csv, .blf or .mf4"
                        )))
                    }
                };
                if output.replace((path.clone(), format)).is_some() {
                    return Err(Usage("--output given twice".into()));
                }
            }
            "--max" => {
                if speed.replace(Speed::Unbounded).is_some() {
                    return Err(Usage("--speed and --max are mutually exclusive".into()));
                }
            }
            "--speed" => {
                let x = number(iter.next(), "--speed")?;
                let milli = (x * 1000.0).round();
                let valid =
                    milli >= f64::from(Speed::MIN_MILLI) && milli <= f64::from(Speed::MAX_MILLI);
                let parsed = if valid {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    Speed::new(milli as u32)
                } else {
                    None
                };
                let parsed =
                    parsed.ok_or_else(|| Usage(format!("--speed {x} outside 0.1..=100")))?;
                if speed.replace(parsed).is_some() {
                    return Err(Usage("--speed and --max are mutually exclusive".into()));
                }
            }
            "--range" => {
                let start = number(iter.next(), "--range START_S")?;
                let end = number(iter.next(), "--range END_S")?;
                if start >= end {
                    return Err(Usage("--range requires START_S < END_S".into()));
                }
                if range_s.replace((start, end)).is_some() {
                    return Err(Usage("--range given twice".into()));
                }
            }
            "--loop" => {
                let value = iter
                    .next()
                    .ok_or_else(|| Usage("--loop needs a value".into()))?;
                loops = value
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| Usage(format!("invalid --loop `{value}` (need N >= 1)")))?;
            }
            "--channel-map" => {
                let mut any = false;
                // Consume only `FILE_CH=VIRT_CH` tokens, so a following input path is not swallowed.
                while let Some(pair) = iter.next_if(|p| !p.starts_with("--") && p.contains('=')) {
                    let (from, to) = pair
                        .split_once('=')
                        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
                        .ok_or_else(|| {
                            Usage(format!("invalid channel map `{pair}` (FILE_CH=VIRT_CH)"))
                        })?;
                    if map.insert(from, to).is_some() {
                        return Err(Usage(format!("channel {from} mapped twice")));
                    }
                    any = true;
                }
                if !any {
                    return Err(Usage("--channel-map needs FILE_CH=VIRT_CH".into()));
                }
            }
            flag if flag.starts_with("--") => {
                return Err(Usage(format!("unknown option `{flag}`")));
            }
            path => {
                if input.replace(path.to_owned()).is_some() {
                    return Err(Usage(format!("unexpected argument `{path}`")));
                }
            }
        }
    }
    Ok(Options {
        input: input.ok_or_else(|| Usage("replay requires an input path".into()))?,
        speed: speed.unwrap_or(Speed::REAL_TIME),
        range_s,
        loops,
        map,
        json,
        output,
        index_cache,
    })
}

/// Import-time findings reported once (not multiplied by loop iterations).
#[derive(Default)]
struct Diagnostics {
    skipped: u64,
    unsupported: u64,
    issues: Vec<String>,
    index_origin: Option<&'static str>,
}

/// Forward-only interchange source: rewinds by reopening the file.
struct Interchange {
    path: String,
    format: LogFormat,
    reader: Option<crate::FrameSource>,
    base_ns: u64,
    bounds: (u64, u64),
    stash: Option<RecordedFrame>,
    error: Option<String>,
}

fn io_error() -> ReadError {
    ReadError {
        offset: 0,
        kind: ReadErrorKind::Io(std::io::ErrorKind::Other),
    }
}

fn nanos(event: &Observed<CanFrame>) -> u64 {
    let res = event.timestamp.resolution;
    let ns = u128::from(event.timestamp.ticks) * u128::from(res.numerator_ns())
        / u128::from(res.denominator());
    u64::try_from(ns).unwrap_or(u64::MAX)
}

impl Interchange {
    /// Opens the file and scans it once for bounds and diagnostics.
    fn open(path: &str, format: LogFormat) -> Result<(Self, Option<u64>, Diagnostics), String> {
        let mut reader = open_frame_source(path, format)?;
        let mut base = None;
        let mut max = 0_u64;
        let mut frames = 0_u64;
        while let Some(event) = reader.next()? {
            let ns = nanos(&event);
            let rel = ns.saturating_sub(*base.get_or_insert(ns));
            max = max.max(rel);
            frames += 1;
        }
        reader.report("replay");
        let diagnostics = Diagnostics {
            skipped: reader.skipped_items(),
            ..Diagnostics::default()
        };
        let Some(base_ns) = base else {
            return Err(format!("`{path}` contains no CAN frames"));
        };
        let source = Self {
            path: path.to_owned(),
            format,
            reader: None,
            base_ns,
            bounds: (0, max),
            stash: None,
            error: None,
        };
        Ok((source, Some(frames), diagnostics))
    }

    fn read(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(None);
        };
        match reader.next() {
            Ok(Some(observed)) => Ok(Some(RecordedFrame {
                original_provenance: None,
                timeline_ns: nanos(&observed).saturating_sub(self.base_ns),
                observed,
                offset: 0,
            })),
            Ok(None) => Ok(None),
            Err(message) => {
                self.error = Some(message);
                Err(io_error())
            }
        }
    }
}

impl CoreFrameSource for Interchange {
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        if let Some(frame) = self.stash.take() {
            return Ok(Some(frame));
        }
        self.read()
    }

    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
        self.stash = None;
        self.reader = match open_frame_source(&self.path, self.format) {
            Ok(reader) => Some(reader),
            Err(message) => {
                self.error = Some(message);
                return Err(io_error());
            }
        };
        while let Some(frame) = self.read()? {
            if frame.timeline_ns >= timeline_ns {
                self.stash = Some(frame);
                break;
            }
        }
        Ok(())
    }

    fn bounds(&self) -> Option<(u64, u64)> {
        Some(self.bounds)
    }
}

enum Source {
    File(Box<FileSource<BufReader<File>>>),
    Set(Box<SegmentReader>),
    Mdf4(Box<IndexedReader>),
    Interchange(Box<Interchange>),
}

impl CoreFrameSource for Source {
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        match self {
            Self::File(s) => s.next_frame(),
            Self::Set(s) => s.next_frame(),
            Self::Mdf4(s) => s.next_frame(),
            Self::Interchange(s) => s.next_frame(),
        }
    }

    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
        match self {
            Self::File(s) => s.seek_to_time(timeline_ns),
            Self::Set(s) => s.seek_to_time(timeline_ns),
            Self::Mdf4(s) => s.seek_to_time(timeline_ns),
            Self::Interchange(s) => s.seek_to_time(timeline_ns),
        }
    }

    fn bounds(&self) -> Option<(u64, u64)> {
        match self {
            Self::File(s) => s.bounds(),
            Self::Set(s) => s.bounds(),
            Self::Mdf4(s) => s.bounds(),
            Self::Interchange(s) => s.bounds(),
        }
    }
}

/// Identifies native MDF4 directory artifacts even if the final marker is
/// missing. Never fall back to PCAPNG for an interrupted MDF4 run.
fn is_mdf4_run(path: &Path) -> Result<bool, String> {
    for entry in fs::read_dir(path).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| {
            name == "mdf4-recording.complete"
                || name == "mdf4-recording.complete.partial"
                || (name.starts_with("segment-")
                    && (name.ends_with(".mf4") || name.ends_with(".mf4.partial")))
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_external_output(directory: &Path, output: &str) -> Result<(), String> {
    let directory = fs::canonicalize(directory).map_err(|error| error.to_string())?;
    let parent = Path::new(output)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|error| error.to_string())?;
    if parent.starts_with(directory) {
        return Err("MDF4 replay output must be outside the recording directory".into());
    }
    Ok(())
}

fn open_mdf4_run(
    options: &Options,
    path: &Path,
    cancel: CancelToken,
) -> Result<(Source, Diagnostics), String> {
    if let Some((output, _)) = &options.output {
        check_external_output(path, output)?;
    }
    let config = Mdf4IndexConfig::default();
    let (index, origin) = if let Some(cache) = &options.index_cache {
        let loaded = load_or_build(path, Path::new(cache), config, &cancel)
            .map_err(|error| format!("cannot index MDF4 run: {error}"))?;
        if let Some(error) = loaded.save_error {
            return Err(format!("cannot save requested MDF4 index cache: {error}"));
        }
        let origin = match loaded.origin {
            IndexOrigin::Cache => "cache",
            IndexOrigin::Rebuilt(_) => "rebuilt",
        };
        (loaded.index, origin)
    } else {
        let index = RunIndex::build(path, config, &cancel)
            .map_err(|error| format!("cannot index MDF4 run: {error}"))?;
        (Arc::new(index), "built")
    };
    if index.frames() == 0 {
        return Err("MDF4 run contains no CAN frames".into());
    }
    // Time ranges and loops require a nondecreasing replay timeline. Do
    // not silently reorder discontinuous native observations.
    if !index.ordered() {
        return Err("MDF4 run has unordered timestamps; timed replay is unavailable".into());
    }
    let diagnostics = Diagnostics {
        index_origin: Some(origin),
        ..Diagnostics::default()
    };
    Ok((Source::Mdf4(Box::new(index.cursor(cancel))), diagnostics))
}

fn open_source(options: &Options) -> Result<(Source, Diagnostics), String> {
    let input = &options.input;
    let path = Path::new(input);
    let cancel = CancelToken::new();
    if path.is_dir() {
        if is_mdf4_run(path)? {
            return open_mdf4_run(options, path, cancel);
        }
        if options.index_cache.is_some() {
            return Err("--mdf4-index-cache is only for native MDF4 recording directories".into());
        }
        let set = SegmentSet::open(path)
            .map_err(|error| format!("cannot open recording `{input}`: {error:?}"))?;
        let index = set
            .build_index(IndexConfig::default(), ReaderLimits::default(), &cancel)
            .map_err(|error| format!("cannot index recording `{input}`: {error:?}"))?;
        let mut diagnostics = Diagnostics {
            issues: set.issues().iter().map(|i| format!("{i:?}")).collect(),
            ..Diagnostics::default()
        };
        diagnostics.issues.extend(
            index
                .truncated
                .iter()
                .map(|n| format!("segment {n} truncated")),
        );
        if index.frames == 0 {
            return Err(format!("`{input}` contains no CAN frames"));
        }
        let reader = SegmentReader::new(&set, index, ReaderLimits::default())
            .map_err(|error| format!("cannot read recording `{input}`: {error:?}"))?;
        return Ok((Source::Set(Box::new(reader)), diagnostics));
    }
    if options.index_cache.is_some() {
        return Err("--mdf4-index-cache is only for native MDF4 recording directories".into());
    }
    let format = log_format(input).ok_or_else(|| {
        format!("unsupported input `{input}`: expected .pcapng, .asc, .blf, .mf4 or a directory")
    })?;
    match format {
        LogFormat::Pcapng => {
            let file = File::open(path).map_err(|e| format!("cannot read `{input}`: {e}"))?;
            let len = file
                .metadata()
                .map_err(|e| format!("cannot read `{input}`: {e}"))?
                .len();
            let mut reader = PcapNgReader::new(BufReader::new(file));
            let index = build_index(&mut reader, IndexConfig::default(), len, &cancel)
                .map_err(|e| format!("cannot index `{input}`: {e:?}"))?;
            if index.frames == 0 {
                return Err(format!("`{input}` contains no CAN frames"));
            }
            let stats = reader.stats();
            let mut diagnostics = Diagnostics {
                skipped: index.invalid_packets,
                unsupported: stats.unsupported_packets,
                ..Diagnostics::default()
            };
            if index.truncated {
                diagnostics.issues.push("file ends inside a block".into());
            }
            Ok((
                Source::File(Box::new(FileSource::new(reader, index))),
                diagnostics,
            ))
        }
        LogFormat::Asc | LogFormat::Blf | LogFormat::Mdf4 => {
            let (source, _, diagnostics) = Interchange::open(input, format)?;
            Ok((Source::Interchange(Box::new(source)), diagnostics))
        }
        LogFormat::Csv => Err(format!(
            "unsupported input `{input}`: expected .pcapng, .asc, .blf, .mf4 or a directory"
        )),
    }
}

#[derive(Default)]
struct Totals {
    frames: u64,
    late: u64,
    per_channel: BTreeMap<u32, u64>,
}

fn to_ns(seconds: f64) -> u64 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ns = (seconds * 1e9).round() as u64;
    ns
}

fn replay(options: &Options) -> Result<(), Failure> {
    let mut created = false;
    let result = replay_inner(options, &mut created);
    if result.is_err() && created {
        if let Some((path, _)) = &options.output {
            let _ = std::fs::remove_file(path);
        }
    }
    result
}

fn replay_inner(options: &Options, created: &mut bool) -> Result<(), Failure> {
    let (source, diagnostics) = open_source(options).map_err(Runtime)?;
    let mut engine = ReplayEngine::new(source, BATCH).map_err(|e| Runtime(format!("{e:?}")))?;
    let (first, last) = engine
        .source()
        .bounds()
        .ok_or_else(|| Runtime("replay source has no known bounds".into()))?;
    let (start, end) = match options.range_s {
        Some((s, e)) => {
            let (start, end) = (
                first.saturating_add(to_ns(s)),
                first.saturating_add(to_ns(e)),
            );
            if start > last {
                return Err(Usage(format!(
                    "--range start {s} s is after the last frame ({:.6} s)",
                    (last - first) as f64 / 1e9
                )));
            }
            (start, end.min(last))
        }
        None => (first, last),
    };
    if options.loops > 1 && end <= start {
        return Err(Usage(
            "--loop N > 1 needs a range of non-zero length".into(),
        ));
    }
    let clock = Instant::now();
    let now = || clock.elapsed();
    let setup = |e: canexus_core::recording::replay::ReplayError| Usage(format!("{e:?}"));
    engine.set_speed(now(), options.speed).map_err(setup)?;
    if options.range_s.is_some() {
        if end <= start {
            return Err(Usage("--range selects a range of zero length".into()));
        }
        engine.set_range(now(), Some((start, end))).map_err(setup)?;
    }
    let runtime = |e: canexus_core::recording::replay::ReplayError| Runtime(replay_error(&e));
    let mut sink = match &options.output {
        Some((path, format)) => {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|e| Runtime(format!("cannot create `{path}`: {e}")))?;
            *created = true;
            Some(make_sink(file, *format, TimeOrigin::Raw).map_err(Runtime)?)
        }
        None => None,
    };
    let mut anchor_wall = now();
    engine.seek(anchor_wall, start).map_err(runtime)?;
    engine.play(anchor_wall).map_err(runtime)?;

    let mut totals = Totals::default();
    let mut out: Vec<RecordedFrame> = Vec::with_capacity(BATCH);
    let mut iteration = 0_u64;
    loop {
        out.clear();
        let polled = now();
        let status = engine
            .poll(polled, &mut out)
            .map_err(|e| Runtime(source_error(&engine, &e)))?;
        emit(
            &out,
            options,
            (anchor_wall, start, polled),
            &mut sink,
            &mut totals,
        )
        .map_err(Runtime)?;
        match status.state {
            ReplayState::Finished => {
                iteration += 1;
                if iteration >= options.loops {
                    break;
                }
                if let Speed::Milli(milli) = options.speed {
                    // Keep the iteration period equal to the range length.
                    let period = scaled_wall(end - start, milli);
                    let deadline = anchor_wall + period;
                    while let Some(left) = deadline.checked_sub(now()).filter(|d| !d.is_zero()) {
                        std::thread::sleep(left.min(MAX_SLEEP));
                    }
                }
                anchor_wall = now();
                engine.seek(anchor_wall, start).map_err(runtime)?;
            }
            ReplayState::Cancelled | ReplayState::Failed => {
                return Err(Runtime("replay stopped unexpectedly".into()));
            }
            _ => {
                if status.emitted == 0 {
                    let wait = status.next_due_in.unwrap_or(Duration::from_millis(1));
                    std::thread::sleep(wait.min(MAX_SLEEP));
                }
            }
        }
    }
    let wall = clock.elapsed();
    if let Some(sink) = sink {
        sink.finish()
            .map_err(|e| Runtime(format!("write failed: {e}")))?;
    }
    finish(options, &engine, &diagnostics, &totals, iteration, wall).map_err(Runtime)
}

fn replay_error(error: &canexus_core::recording::replay::ReplayError) -> String {
    format!("replay failed: {error:?}")
}

fn source_error(
    engine: &ReplayEngine<Source>,
    error: &canexus_core::recording::replay::ReplayError,
) -> String {
    if let Source::Interchange(source) = engine.source() {
        if let Some(message) = &source.error {
            return format!("replay failed: {message}");
        }
    }
    replay_error(error)
}

fn scaled_wall(timeline_ns: u64, milli: u32) -> Duration {
    let wall = u128::from(timeline_ns) * 1000 / u128::from(milli);
    Duration::from_nanos(u64::try_from(wall).unwrap_or(u64::MAX))
}

/// Delivers one polled batch to the paced virtual output stream: counts it
/// and, with `--output`, writes it with its source timestamps unchanged.
fn emit(
    batch: &[RecordedFrame],
    options: &Options,
    pace: (Duration, u64, Duration),
    sink: &mut Option<FrameSink>,
    totals: &mut Totals,
) -> Result<(), String> {
    let (anchor_wall, anchor_ns, now) = pace;
    for frame in batch {
        let mut emitted = frame.observed;
        if let Some(to) = options.map.get(&emitted.channel.get()) {
            emitted.channel = ChannelId::new(*to);
        }
        if let Some(sink) = sink.as_mut() {
            sink.write(&emitted)
                .map_err(|e| format!("write failed: {e}"))?;
        }
        totals.frames += 1;
        if let Some(count) = totals.per_channel.get_mut(&emitted.channel.get()) {
            *count += 1;
        } else {
            if totals.per_channel.len() >= MAX_CHANNELS {
                return Err("too many distinct channels".into());
            }
            totals.per_channel.insert(emitted.channel.get(), 1);
        }
        if let Speed::Milli(milli) = options.speed {
            let due = anchor_wall + scaled_wall(frame.timeline_ns.saturating_sub(anchor_ns), milli);
            if now > due + LATE_THRESHOLD {
                totals.late += 1;
            }
        }
    }
    Ok(())
}

fn finish(
    options: &Options,
    engine: &ReplayEngine<Source>,
    diagnostics: &Diagnostics,
    totals: &Totals,
    iterations: u64,
    wall: Duration,
) -> Result<(), String> {
    let truncated = engine.truncated();
    eprintln!(
        "replay: complete frames={} iterations={iterations} wall_s={:.3} late_frames={} skipped={} unsupported={} truncated={truncated}",
        totals.frames,
        wall.as_secs_f64(),
        totals.late,
        diagnostics.skipped,
        diagnostics.unsupported
    );
    if let Some(origin) = diagnostics.index_origin {
        eprintln!("replay: MDF4 index={origin}");
    }
    for (channel, count) in &totals.per_channel {
        eprintln!("replay: channel {channel} frames={count}");
    }
    for issue in &diagnostics.issues {
        eprintln!("replay: issue: {issue}");
    }
    if !options.json {
        return Ok(());
    }
    let mut json = String::new();
    let speed = match options.speed {
        Speed::Unbounded => "\"max\"".to_owned(),
        Speed::Milli(m) => format!("{}", f64::from(m) / 1000.0),
    };
    let _ = write!(
        json,
        "{{\"input\":{},\"output\":{},\"speed\":{speed},\"frames_emitted\":{},\"per_channel\":{{",
        json_string(&options.input),
        options
            .output
            .as_ref()
            .map_or_else(|| "null".to_owned(), |(p, _)| json_string(p)),
        totals.frames
    );
    for (i, (channel, count)) in totals.per_channel.iter().enumerate() {
        let _ = write!(
            json,
            "{}\"{channel}\":{count}",
            if i > 0 { "," } else { "" }
        );
    }
    let _ = write!(
        json,
        "}},\"loop_iterations\":{iterations},\"wall_time_s\":{:.6},\"late_frames\":{},\"skipped\":{},\"unsupported\":{},\"truncated\":{truncated},\"issues\":[",
        wall.as_secs_f64(),
        totals.late,
        diagnostics.skipped,
        diagnostics.unsupported
    );
    for (i, issue) in diagnostics.issues.iter().enumerate() {
        let _ = write!(
            json,
            "{}{}",
            if i > 0 { "," } else { "" },
            json_string(issue)
        );
    }
    json.push(']');
    if let Some(origin) = diagnostics.index_origin {
        let _ = write!(json, ",\"index_origin\":{}", json_string(origin));
    }
    json.push_str("}\n");
    std::io::stdout()
        .lock()
        .write_all(json.as_bytes())
        .map_err(|e| format!("cannot write JSON: {e}"))
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
