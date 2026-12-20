//! Import of interchange logs (`.asc`, `.blf`, `.mf4`) for offline replay.
//!
//! REQ-TX-018 (Proposed): the desktop opens supported recording formats.
//!
//! # Approach
//!
//! The log is converted to a temporary PCAPNG file in the OS temp directory
//! and then opened through the existing PCAPNG path (index, seek, range, loop,
//! Trace, Signals, Plot). Chosen over a bespoke seekable `FrameSource` adapter
//! because the interchange readers are forward-only streams: seeking would need
//! a second index implementation, and every replay feature would depend on it.
//! Converting reuses the tested index and seek code and keeps memory constant:
//!
//! * Pass 1 streams the file once and collects the (source, channel) pairs,
//!   because a PCAPNG interface table must be known before the first packet.
//! * Pass 2 streams again and writes batches of [`BATCH_FRAMES`] frames.
//! * Memory is one reader buffer, one batch and the interface list (at most
//!   [`MAX_INTERFACES`]), independent of file size. Disk use is roughly one
//!   packet block per frame (about 100 bytes classic, 130 bytes FD).
//! * Frames keep their source timestamps: the interchange readers produce
//!   `Imported` origin with tick = nanosecond in clock domain 0; the PCAPNG
//!   packet comment preserves origin, ticks and sequence exactly.
//!
//! Nothing is written next to the source file or into a project: the output
//! lives in a fresh directory under the OS temp directory, removed when the
//! import fails or is cancelled and when the recording is closed (the owning
//! [`TempDir`] drops after the PCAPNG reader).

use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufReader},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    interchange::{
        asc::AscReader,
        blf::BlfReader,
        mdf4::{Mdf4Reader, Mdf4StartTime},
    },
    recording::{
        pcapng::{PcapNgClock, PcapNgInterface, PcapNgWriter},
        reader::CancelToken,
        RecordingWriter,
    },
    time::{ClockDomainId, TimestampResolution},
    SourceId,
};

use crate::offline_source::{
    io_error, open_file, Counting, ImportWall, ImportedSource, OpenError, OpenedRecording, Phase,
    Progress, RecordingSource, SourceChannels, SourceMetadata,
};
use crate::trace_format::{WallSource, MIN_PLAUSIBLE_UNIX_NS};

/// Frames per written batch.
pub const BATCH_FRAMES: usize = 256;
/// Most distinct (source, channel) pairs accepted in one log.
pub const MAX_INTERFACES: usize = 1024;
/// Frames between cancellation checks.
const CANCEL_STRIDE: u64 = 256;
/// Diagnostics spelled out in the warning text.
const LISTED_DIAGNOSTICS: usize = 3;
/// Prefix of the temporary directories.
const TEMP_PREFIX: &str = "canexus-import-";
/// Random characters `tempfile` appends to [`TEMP_PREFIX`] (its default).
const RANDOM_SUFFIX_LEN: usize = 6;
/// Name of the only file the importer writes into its directory.
const OUTPUT_NAME: &str = "import.pcapng";
/// Age after which a leftover import directory is considered abandoned.
/// Active imports of other instances are always younger than this.
pub const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Diagnostic for leftover-directory handling; release builds stay silent.
fn debug_log(message: &str) {
    if cfg!(debug_assertions) {
        eprintln!("[import] {message}");
    }
}

/// Refuses a relative temporary directory: the output must never land under
/// the current working directory.
fn require_absolute(parent: &Path, path: &Path) -> Result<(), OpenError> {
    if parent.is_absolute() {
        Ok(())
    } else {
        Err(OpenError::Failed(format!(
            "Cannot import {}: the temporary directory {} is relative; set TMPDIR to an absolute path",
            path.display(),
            parent.display()
        )))
    }
}

/// Removes import directories left behind by a crashed or killed run.
///
/// Only entries named exactly `canexus-import-` plus six ASCII alphanumerics
/// are considered, and only real directories (symbolic links are never
/// followed) whose modification time is at least [`STALE_AFTER`] before `now`.
/// Inside such a directory only `import.pcapng` may exist; any other entry
/// keeps the whole directory. Returns the number of directories removed.
/// Errors are ignored apart from a debug log. Blocking: run it on a background
/// thread, never on the UI thread.
pub fn sweep_stale_imports(parent: &Path, now: SystemTime) -> usize {
    if !parent.is_absolute() {
        debug_log("sweep skipped: temporary directory is relative");
        return 0;
    }
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) => {
            debug_log(&format!("sweep skipped: {error}"));
            return 0;
        }
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_import_dir_name) {
            continue;
        }
        match sweep_one(&entry.path(), now) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(error) => debug_log(&format!(
                "sweep of {} failed: {error}",
                entry.path().display()
            )),
        }
    }
    removed
}

/// `canexus-import-` followed by exactly [`RANDOM_SUFFIX_LEN`] ASCII alphanumerics.
fn is_import_dir_name(name: &str) -> bool {
    name.strip_prefix(TEMP_PREFIX).is_some_and(|suffix| {
        suffix.len() == RANDOM_SUFFIX_LEN && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Removes one stale import directory; `Ok(false)` when it is kept.
fn sweep_one(dir: &Path, now: SystemTime) -> io::Result<bool> {
    // `symlink_metadata` does not follow links, so a symlink is never a directory here.
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir() {
        return Ok(false);
    }
    // A modification time in the future yields age zero and keeps the directory.
    let age = now.duration_since(metadata.modified()?).unwrap_or_default();
    if age < STALE_AFTER {
        return Ok(false);
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = fs::symlink_metadata(&path)?;
        if entry.file_name() != OUTPUT_NAME || !kind.is_file() {
            debug_log(&format!(
                "kept {}: unexpected entry {}",
                dir.display(),
                path.display()
            ));
            return Ok(false);
        }
        files.push(path);
    }
    for file in files {
        fs::remove_file(file)?;
    }
    fs::remove_dir(dir)?;
    Ok(true)
}

/// Interchange formats the desktop can import.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportFormat {
    /// Vector ASCII trace.
    Asc,
    /// Vector binary log.
    Blf,
    /// ASAM MDF 4 bus logging.
    Mdf4,
}

impl ImportFormat {
    const fn name(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Blf => "BLF",
            Self::Mdf4 => "MF4",
        }
    }
}

/// Format selected by the file extension (case-insensitive), if importable.
#[must_use]
pub fn format_of(path: &Path) -> Option<ImportFormat> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "asc" => Some(ImportFormat::Asc),
        "blf" => Some(ImportFormat::Blf),
        "mf4" => Some(ImportFormat::Mdf4),
        _ => None,
    }
}

type Input = BufReader<Counting<File>>;

enum LogReader {
    Asc(Box<AscReader<Input>>),
    Blf(Box<BlfReader<Input>>),
    Mdf4(Box<Mdf4Reader<Input>>),
}

impl LogReader {
    fn open(
        path: &Path,
        format: ImportFormat,
        progress: &Arc<Progress>,
    ) -> Result<(Self, u64), OpenError> {
        let file = File::open(path).map_err(|error| io_error(path, &error))?;
        let len = file
            .metadata()
            .map_err(|error| io_error(path, &error))?
            .len();
        let input = BufReader::new(Counting {
            inner: file,
            progress: Arc::clone(progress),
        });
        let failed = |error: &dyn std::fmt::Display| {
            OpenError::Failed(format!("Cannot import {}: {error}", path.display()))
        };
        let reader = match format {
            ImportFormat::Asc => Self::Asc(Box::new(AscReader::new(input))),
            ImportFormat::Blf => {
                Self::Blf(Box::new(BlfReader::new(input).map_err(|e| failed(&e))?))
            }
            ImportFormat::Mdf4 => {
                Self::Mdf4(Box::new(Mdf4Reader::new(input).map_err(|e| failed(&e))?))
            }
        };
        Ok((reader, len))
    }

    /// Next frame; a fatal reader error carries its line or offset.
    fn next(&mut self, path: &Path) -> Result<Option<Observed<CanFrame>>, OpenError> {
        let failed = |error: &dyn std::fmt::Display| {
            OpenError::Failed(format!("Import of {} failed: {error}", path.display()))
        };
        match self {
            Self::Asc(reader) => reader.next_frame().map_err(|e| failed(&e)),
            Self::Blf(reader) => reader.next_frame().map_err(|e| failed(&e)),
            Self::Mdf4(reader) => reader.next_frame().map_err(|e| failed(&e)),
        }
    }

    /// Start time stored in the log, if the format has one and it is plausible
    /// (a writer's zero or 1970 placeholder is not a wall clock). ASC dates are
    /// read after the frames, which guarantees the header line was seen.
    fn start_wall(&self) -> Option<ImportWall> {
        let (unix_ns, source) = match self {
            Self::Asc(reader) => (reader.start_naive_unix_ns()?, WallSource::FileLocalUnzoned),
            Self::Blf(reader) => (reader.header().start.unix_ns_utc()?, WallSource::FileUtc),
            Self::Mdf4(reader) => match reader.header().start_time()? {
                Mdf4StartTime::Utc(ns) => (ns, WallSource::FileUtc),
                Mdf4StartTime::LocalUnknownZone(ns) => (ns, WallSource::FileLocalUnzoned),
            },
        };
        (unix_ns >= MIN_PLAUSIBLE_UNIX_NS).then_some(ImportWall { unix_ns, source })
    }

    /// Skipped-record warnings, e.g. "ASC: 12 lines skipped (first: ...)".
    fn warnings(&self) -> Vec<String> {
        let more = |total: u64, listed: usize| {
            let rest = total.saturating_sub(listed as u64);
            if rest == 0 {
                String::new()
            } else {
                format!(", {rest} more not listed")
            }
        };
        let mut warnings = Vec::new();
        match self {
            Self::Asc(reader) => {
                let stats = reader.stats();
                if stats.skipped_lines != 0 {
                    let listed: Vec<String> = stats
                        .diagnostics
                        .iter()
                        .take(LISTED_DIAGNOSTICS)
                        .map(|d| format!("line {}: {}", d.line, d.reason))
                        .collect();
                    warnings.push(format!(
                        "ASC: {} lines skipped ({}{})",
                        stats.skipped_lines,
                        listed.join("; "),
                        more(stats.skipped_lines, listed.len())
                    ));
                }
            }
            Self::Blf(reader) => {
                let stats = reader.stats();
                if stats.skipped_objects != 0 {
                    let listed: Vec<String> = stats
                        .diagnostics
                        .iter()
                        .take(LISTED_DIAGNOSTICS)
                        .map(|d| {
                            format!(
                                "object {} (type {}, offset {}): {}",
                                d.index, d.object_type, d.offset, d.reason
                            )
                        })
                        .collect();
                    warnings.push(format!(
                        "BLF: {} objects skipped ({}{})",
                        stats.skipped_objects,
                        listed.join("; "),
                        more(stats.skipped_objects, listed.len())
                    ));
                }
            }
            Self::Mdf4(reader) => {
                let stats = reader.stats();
                if stats.skipped_groups != 0 {
                    let listed: Vec<String> = stats
                        .group_diagnostics
                        .iter()
                        .take(LISTED_DIAGNOSTICS)
                        .map(|d| {
                            format!(
                                "group at offset {} ({} records): {}",
                                d.offset, d.records, d.reason
                            )
                        })
                        .collect();
                    warnings.push(format!(
                        "MF4: {} channel groups skipped ({}{})",
                        stats.skipped_groups,
                        listed.join("; "),
                        more(stats.skipped_groups, listed.len())
                    ));
                }
                if stats.skipped_records != 0 {
                    let listed: Vec<String> = stats
                        .record_diagnostics
                        .iter()
                        .take(LISTED_DIAGNOSTICS)
                        .map(|d| format!("record {} (offset {}): {}", d.index, d.offset, d.reason))
                        .collect();
                    warnings.push(format!(
                        "MF4: {} records skipped ({}{})",
                        stats.skipped_records,
                        listed.join("; "),
                        more(stats.skipped_records, listed.len())
                    ));
                }
            }
        }
        warnings
    }
}

fn check_cancel(cancel: &CancelToken) -> Result<(), OpenError> {
    if cancel.is_cancelled() {
        Err(OpenError::Cancelled)
    } else {
        Ok(())
    }
}

/// Builds one shared batch through the bounded ingest (the only public way).
fn make_batch(
    events: &[Observed<CanFrame>],
    source: SourceId,
) -> Result<SharedBatch<CanFrame>, OpenError> {
    let internal = |what: &str| OpenError::Failed(format!("Import batch failed: {what}"));
    let config = IngestConfig::new(events.len(), 1, 1).map_err(|_| internal("config"))?;
    let bytes = BoundedIngest::<CanFrame>::batch_bytes(config).map_err(|_| internal("size"))?;
    let mut ingest = BoundedIngest::with_budget(source, config, BatchBudget::new(bytes))
        .map_err(|_| internal("budget"))?;
    let (_, receiver) = ingest
        .subscribe(OverflowPolicy::DropNewest, 1)
        .map_err(|_| internal("subscribe"))?;
    ingest.start().map_err(|_| internal("start"))?;
    for &event in events {
        ingest.push(event).map_err(|_| internal("push"))?;
    }
    receiver
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| internal("publish"))
}

/// Converts the log into `<temp parent>/canexus-import-*/import.pcapng` and
/// opens it. Blocking; cancellable; removes its output on failure.
///
/// `on_batch` is invoked after each written batch (test hook).
pub(crate) fn open_import_in(
    path: &Path,
    format: ImportFormat,
    label: &str,
    parent: &Path,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
    on_batch: &mut dyn FnMut(u64),
) -> Result<OpenedRecording, OpenError> {
    require_absolute(parent, path)?;
    // Pass 1: interface table.
    let (mut reader, len) = LogReader::open(path, format, progress)?;
    progress.begin(Phase::Scanning, len);
    let mut seen = HashSet::new();
    let mut interfaces: Vec<(SourceId, ChannelId)> = Vec::new();
    let mut frames = 0_u64;
    while let Some(event) = reader.next(path)? {
        frames += 1;
        if frames.is_multiple_of(CANCEL_STRIDE) {
            check_cancel(cancel)?;
        }
        if seen.insert((event.id.source, event.channel)) {
            if interfaces.len() >= MAX_INTERFACES {
                return Err(OpenError::Failed(format!(
                    "Import of {} failed: more than {MAX_INTERFACES} distinct channels",
                    path.display()
                )));
            }
            interfaces.push((event.id.source, event.channel));
        }
    }
    check_cancel(cancel)?;
    let wall = reader.start_wall();
    drop(reader);
    if frames == 0 {
        return Err(OpenError::Failed(format!(
            "{} contains no CAN frames ({} import)",
            path.display(),
            format.name()
        )));
    }
    // Interchange readers stamp domain 0, 1 ns ticks, so ticks are Unix ns at anchor 0.
    let clock = PcapNgClock {
        domain: ClockDomainId::new(0),
        resolution: TimestampResolution::new(1, 1)
            .ok_or_else(|| OpenError::Failed("Import clock resolution is invalid".into()))?,
        anchor_ticks: 0,
        anchor_unix_ns: 0,
    };
    let table: Vec<PcapNgInterface> = interfaces
        .iter()
        .map(|&(source, channel)| PcapNgInterface {
            source,
            channel,
            clock,
        })
        .collect();

    // Pass 2: write the temporary PCAPNG. Any early return drops `temp`.
    let temp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .rand_bytes(RANDOM_SUFFIX_LEN)
        .tempdir_in(parent)
        .map_err(|error| {
            OpenError::Failed(format!(
                "Cannot create import directory in {}: {error}",
                parent.display()
            ))
        })?;
    let output = temp.path().join(OUTPUT_NAME);
    let write_error = |error: std::io::Error| {
        OpenError::Failed(format!(
            "Import of {} failed: write error: {error}",
            path.display()
        ))
    };
    let mut writer = PcapNgWriter::create_new(&output, &table).map_err(write_error)?;
    let (mut reader, len) = LogReader::open(path, format, progress)?;
    progress.begin(Phase::Converting, len);
    let mut batch = Vec::with_capacity(BATCH_FRAMES);
    let (mut written, mut batches) = (0_u64, 0_u64);
    let mut flush = |batch: &mut Vec<Observed<CanFrame>>,
                     writer: &mut PcapNgWriter<_>|
     -> Result<(), OpenError> {
        if let Some(first) = batch.first() {
            let shared = make_batch(batch, first.id.source)?;
            writer.write_batch(&shared).map_err(write_error)?;
            batches += 1;
            on_batch(batches);
            batch.clear();
        }
        check_cancel(cancel)
    };
    while let Some(event) = reader.next(path)? {
        batch.push(event);
        written += 1;
        if batch.len() == BATCH_FRAMES {
            flush(&mut batch, &mut writer)?;
        }
    }
    flush(&mut batch, &mut writer)?;
    writer.finalize().map_err(write_error)?;
    drop(writer);
    let mut warnings = reader.warnings();
    drop(reader);

    // Open through the regular PCAPNG path (index pass).
    progress.begin(Phase::Indexing, 0);
    let mut opened = open_file(
        &output,
        label.to_owned(),
        cancel,
        progress,
        Default::default(),
    )?;
    warnings.append(&mut opened.warnings);
    let source = match opened.source {
        RecordingSource::File(source) => {
            RecordingSource::Imported(Box::new(ImportedSource::new(source, wall, temp)))
        }
        other => other,
    };
    Ok(OpenedRecording {
        source,
        frames: opened.frames.min(written),
        label: format!("{label} (imported {})", format.name()),
        metadata: SourceMetadata {
            path: path.to_path_buf(),
            format: format.name(),
            data_bytes: len,
            data_files: 1,
            index_points: opened.metadata.index_points,
            ordered: opened.metadata.ordered,
            channels: Some(SourceChannels::observed(&interfaces)),
        },
        warnings,
        bus_events: Default::default(),
        bus_event_correlations: Default::default(),
        xcp_contexts: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{BufWriter, Cursor, Write},
        path::PathBuf,
        thread,
        time::Instant,
    };

    use canexus_core::{
        interchange::{
            asc::{AscWriter, AscWriterOptions},
            blf::{BlfSystemTime, BlfWriter, BlfWriterOptions},
            mdf4::{Mdf4Writer, Mdf4WriterOptions},
            TimeOrigin,
        },
        recording::replay::FrameSource,
        time::TimestampOrigin,
    };

    use super::*;
    use crate::{
        offline_source::{open_recording_in, OpenJob},
        recording_fixtures::{frame, STEP_NS},
    };

    const COUNT: u64 = 700;

    fn write_log(dir: &Path, format: ImportFormat, count: u64) -> PathBuf {
        let path = dir.join(match format {
            ImportFormat::Asc => "log.asc",
            ImportFormat::Blf => "log.blf",
            ImportFormat::Mdf4 => "log.mf4",
        });
        let out = BufWriter::new(File::create(&path).unwrap());
        let origin = TimeOrigin::FirstFrame;
        macro_rules! fill {
            ($writer:expr) => {{
                let mut writer = $writer;
                for i in 0..count {
                    writer.write_frame(&frame(i)).unwrap();
                }
                writer.finish().unwrap().flush().unwrap();
            }};
        }
        match format {
            ImportFormat::Asc => {
                fill!(AscWriter::new(out, &AscWriterOptions { origin, date: None }).unwrap())
            }
            ImportFormat::Blf => fill!(BlfWriter::new(
                out,
                &BlfWriterOptions {
                    origin,
                    ..BlfWriterOptions::default()
                }
            )
            .unwrap()),
            ImportFormat::Mdf4 => fill!(Mdf4Writer::new(
                out,
                &Mdf4WriterOptions {
                    origin,
                    ..Mdf4WriterOptions::default()
                }
            )
            .unwrap()),
        }
        path
    }

    fn open_in(
        path: &Path,
        parent: &Path,
        cancel: &CancelToken,
    ) -> Result<OpenedRecording, OpenError> {
        open_recording_in(path, parent, cancel, &Arc::new(Progress::default()))
    }

    fn entries(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn each_format_imports_with_source_timestamps_and_cleans_up_on_close() {
        for format in [ImportFormat::Asc, ImportFormat::Blf, ImportFormat::Mdf4] {
            let dir = tempfile::tempdir().unwrap();
            let log = write_log(dir.path(), format, COUNT);
            let temp = tempfile::tempdir().unwrap();
            let mut opened = open_in(&log, temp.path(), &CancelToken::new()).unwrap();
            assert_eq!(opened.frames, COUNT, "{format:?}");
            assert!(opened.label.contains("imported"));
            assert_eq!(opened.metadata.path, log);
            assert_eq!(opened.metadata.format, format.name());
            assert_eq!(
                opened.metadata.data_bytes,
                fs::metadata(&log).unwrap().len()
            );
            assert!(opened.metadata.index_points > 0);
            let channels = opened.metadata.channels.as_ref().unwrap();
            assert!(channels.observed);
            assert!(channels.count > 0);
            assert!(!channels.capped);
            assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
            assert_eq!(entries(temp.path()), 1, "one import directory");
            // Nothing is written next to the source.
            assert_eq!(entries(dir.path()), 1);
            let mut seen = 0_u64;
            while let Some(recorded) = opened.source.next_frame().unwrap() {
                let event = recorded.observed;
                let expected = frame(seen);
                assert_eq!(event.value, expected.value, "{format:?} frame {seen}");
                assert_eq!(event.channel, expected.channel);
                assert_eq!(event.timestamp.origin, TimestampOrigin::Imported);
                // FirstFrame origin: frame i is i ms after the first.
                assert_eq!(event.timestamp.ticks, seen * STEP_NS, "{format:?}");
                seen += 1;
            }
            assert_eq!(seen, COUNT);
            assert!(opened.source.bounds().is_some());
            drop(opened);
            assert_eq!(entries(temp.path()), 0, "{format:?}: temp removed on close");
        }
    }

    #[test]
    fn asc_skipped_lines_are_reported_with_counts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("skips.asc");
        let mut text = String::from("date x\nbase hex  timestamps absolute\n");
        for i in 0..3 {
            text.push_str(&format!("{}.000000 1 123 Rx d 1 0{i}\n", i + 1));
            text.push_str("this is not a can line\n");
        }
        fs::write(&log, text).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let opened = open_in(&log, temp.path(), &CancelToken::new()).unwrap();
        assert_eq!(opened.frames, 3);
        let warning = opened.warnings.join("|");
        assert!(warning.starts_with("ASC: "), "{warning}");
        assert!(warning.contains("lines skipped"), "{warning}");
        assert!(warning.contains("line "), "{warning}");
    }

    #[test]
    fn corrupt_files_fail_with_line_or_offset_and_leave_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let long = dir.path().join("long.asc");
        fs::write(
            &long,
            format!("1.000000 1 123 Rx d 1 00\n{}\n", "x".repeat(10_000)),
        )
        .unwrap();
        let blf = dir.path().join("bad.blf");
        fs::write(&blf, b"definitely not a BLF file, just text padding.....").unwrap();
        let good = write_log(dir.path(), ImportFormat::Mdf4, COUNT);
        let truncated = dir.path().join("cut.mf4");
        let bytes = fs::read(&good).unwrap();
        fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
        let empty = dir.path().join("empty.asc");
        fs::write(&empty, "date x\n").unwrap();
        for (path, needle) in [
            (long, "ASC line 2"),
            (blf, "BLF offset"),
            (truncated, "MDF4 offset"),
            (empty, "no CAN frames"),
        ] {
            let Err(OpenError::Failed(message)) = open_in(&path, temp.path(), &CancelToken::new())
            else {
                panic!("{} must fail", path.display());
            };
            assert!(message.contains(needle), "{message}");
            assert_eq!(entries(temp.path()), 0, "temp removed after {message}");
        }
    }

    #[test]
    fn cancel_mid_conversion_removes_the_temp_directory() {
        let dir = tempfile::tempdir().unwrap();
        let log = write_log(dir.path(), ImportFormat::Asc, 2_000);
        let temp = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let parent = temp.path();
        let mut seen_dir = false;
        let result = open_import_in(
            &log,
            ImportFormat::Asc,
            "log.asc",
            parent,
            &cancel,
            &Arc::new(Progress::default()),
            &mut |batches| {
                seen_dir |= entries(parent) == 1;
                if batches == 2 {
                    trigger.cancel();
                }
            },
        );
        assert_eq!(result.err(), Some(OpenError::Cancelled));
        assert!(seen_dir, "output existed while converting");
        assert_eq!(entries(parent), 0);
        // Pre-cancelled imports never create a directory.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(open_in(&log, parent, &cancelled).is_err());
        assert_eq!(entries(parent), 0);
    }

    #[test]
    fn dropping_a_job_cancels_the_import_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let log = write_log(dir.path(), ImportFormat::Blf, 20_000);
        let temp = tempfile::tempdir().unwrap();
        let job = OpenJob::start_in(log, temp.path().to_path_buf()).unwrap();
        drop(job);
        // The worker notices the cancel at its next check (or already finished
        // and dropped its result); either way no directory may survive.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            if entries(temp.path()) == 0 {
                return;
            }
        }
        panic!("temp directory was not removed");
    }

    #[test]
    fn progress_and_phases_cover_the_import() {
        let dir = tempfile::tempdir().unwrap();
        let log = write_log(dir.path(), ImportFormat::Asc, COUNT);
        let temp = tempfile::tempdir().unwrap();
        let progress = Arc::new(Progress::default());
        let opened = open_recording_in(&log, temp.path(), &CancelToken::new(), &progress).unwrap();
        let (done, total) = progress.get();
        assert_eq!(progress.phase(), Phase::Indexing);
        assert!(total > 0 && done <= total);
        drop(opened);
    }

    #[test]
    fn replay_session_plays_an_import_and_shutdown_removes_the_temp_directory() {
        let dir = tempfile::tempdir().unwrap();
        let log = write_log(dir.path(), ImportFormat::Mdf4, COUNT);
        let temp = tempfile::tempdir().unwrap();
        let opened = open_in(&log, temp.path(), &CancelToken::new()).unwrap();
        let session = crate::offline_source::OfflineSession::start(opened).unwrap();
        session.set_speed(canexus_core::recording::replay::Speed::Unbounded);
        session.play();
        let deadline = Instant::now() + Duration::from_secs(10);
        while session.status().emitted < COUNT && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.status().emitted, COUNT);
        session.shutdown(Duration::from_secs(5));
        assert_eq!(entries(temp.path()), 0);
    }

    /// Creates `<parent>/<name>` holding `import.pcapng`, aged by `age`.
    fn leftover(parent: &Path, name: &str, age: Duration) -> PathBuf {
        let dir = parent.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(OUTPUT_NAME), b"pcapng bytes").unwrap();
        open_dir(&dir)
            .set_modified(SystemTime::now() - age)
            .unwrap();
        dir
    }

    /// Opens a directory handle so its modification time can be set.
    #[cfg(not(windows))]
    fn open_dir(dir: &Path) -> File {
        File::open(dir).unwrap()
    }

    /// Opens a directory handle so its modification time can be set.
    /// Windows needs `FILE_FLAG_BACKUP_SEMANTICS` and write-attribute access.
    #[cfg(windows)]
    fn open_dir(dir: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .unwrap()
    }

    const OLD: Duration = Duration::from_secs(25 * 60 * 60);
    const LEFTOVER: &str = "canexus-import-a1B2c3";

    #[test]
    fn stale_leftover_is_swept_and_a_fresh_one_is_kept() {
        let parent = tempfile::tempdir().unwrap();
        let stale = leftover(parent.path(), LEFTOVER, OLD);
        let fresh = leftover(
            parent.path(),
            "canexus-import-Zz9Zz9",
            Duration::from_secs(60),
        );
        assert_eq!(sweep_stale_imports(parent.path(), SystemTime::now()), 1);
        assert!(!stale.exists(), "stale directory removed");
        assert!(fresh.join(OUTPUT_NAME).exists(), "fresh directory kept");
        // Boundary: exactly STALE_AFTER old is removable.
        let boundary = leftover(parent.path(), "canexus-import-000000", STALE_AFTER);
        assert_eq!(sweep_stale_imports(parent.path(), SystemTime::now()), 1);
        assert!(!boundary.exists());
    }

    #[test]
    fn a_stale_directory_with_an_unexpected_entry_is_kept() {
        let parent = tempfile::tempdir().unwrap();
        let dir = leftover(parent.path(), LEFTOVER, OLD);
        fs::write(dir.join("notes.txt"), b"not ours").unwrap();
        let nested = leftover(parent.path(), "canexus-import-nested", OLD);
        fs::create_dir(nested.join("sub")).unwrap();
        assert_eq!(sweep_stale_imports(parent.path(), SystemTime::now()), 0);
        assert!(dir.join("notes.txt").exists());
        assert!(dir.join(OUTPUT_NAME).exists(), "nothing removed partially");
        assert!(nested.join("sub").is_dir());
    }

    #[test]
    fn names_and_entry_kinds_outside_the_pattern_are_ignored() {
        let parent = tempfile::tempdir().unwrap();
        let others = [
            "other-a1B2c3",
            "canexus-import-a1B2c",
            "canexus-import-a1B2c3d",
            "canexus-import-a1B2c-",
        ];
        let kept: Vec<PathBuf> = others
            .iter()
            .map(|name| leftover(parent.path(), name, OLD))
            .collect();
        // A regular file with a matching name is not a directory.
        let file = parent.path().join("canexus-import-fileXX");
        fs::write(&file, b"x").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        assert_eq!(sweep_stale_imports(parent.path(), SystemTime::now()), 0);
        assert!(kept.iter().all(|dir| dir.join(OUTPUT_NAME).exists()));
        assert!(file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_never_followed_or_removed() {
        let outside = tempfile::tempdir().unwrap();
        let target = leftover(outside.path(), "target-dir", OLD);
        let parent = tempfile::tempdir().unwrap();
        let link = parent.path().join("canexus-import-linked1");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(sweep_stale_imports(parent.path(), SystemTime::now()), 0);
        assert!(target.join(OUTPUT_NAME).exists(), "link target untouched");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn relative_temp_directories_are_refused_without_writing_anything() {
        let relative = Path::new("canexus-relative-temp-under-test");
        let parent = tempfile::tempdir().unwrap();
        assert_eq!(sweep_stale_imports(relative, SystemTime::now()), 0);
        let dir = tempfile::tempdir().unwrap();
        let log = write_log(dir.path(), ImportFormat::Asc, 10);
        let Err(OpenError::Failed(message)) = open_import_in(
            &log,
            ImportFormat::Asc,
            "log.asc",
            relative,
            &CancelToken::new(),
            &Arc::new(Progress::default()),
            &mut |_| {},
        ) else {
            panic!("relative temporary directory must be refused");
        };
        assert!(message.contains("relative"), "{message}");
        assert!(
            !relative.exists(),
            "nothing created under the working directory"
        );
        assert_eq!(entries(parent.path()), 0);
    }

    #[test]
    fn waiting_for_a_cancelled_job_returns_after_its_output_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let log = write_log(dir.path(), ImportFormat::Blf, 20_000);
        let temp = tempfile::tempdir().unwrap();
        let job = OpenJob::start_in(log, temp.path().to_path_buf()).unwrap();
        job.cancel();
        assert!(job.wait_finished(Duration::from_secs(10)));
        // No polling: the worker has already removed its directory.
        assert_eq!(entries(temp.path()), 0);
        assert!(job.wait_finished(Duration::ZERO), "finished stays finished");
    }

    /// Writes a log of `COUNT` frames whose header carries 2026-12-07
    /// 14:03:21.123 (ASC: written as a 12-hour local date line).
    fn write_dated_log(dir: &Path, format: ImportFormat) -> PathBuf {
        let path = dir.join(match format {
            ImportFormat::Asc => "dated.asc",
            ImportFormat::Blf => "dated.blf",
            ImportFormat::Mdf4 => "dated.mf4",
        });
        let origin = TimeOrigin::FirstFrame;
        let frames: Vec<_> = (0..20).map(frame).collect();
        match format {
            ImportFormat::Asc => {
                let options = AscWriterOptions {
                    origin,
                    date: Some("Mon Dec 07 02:03:21.123 pm 2026".into()),
                };
                let mut writer = AscWriter::new(Vec::new(), &options).unwrap();
                frames.iter().for_each(|f| writer.write_frame(f).unwrap());
                fs::write(&path, writer.finish().unwrap()).unwrap();
            }
            ImportFormat::Blf => {
                let options = BlfWriterOptions {
                    origin,
                    start: BlfSystemTime {
                        year: 2026,
                        month: 12,
                        day_of_week: 1,
                        day: 7,
                        hour: 14,
                        minute: 3,
                        second: 21,
                        millisecond: 123,
                    },
                    ..BlfWriterOptions::default()
                };
                let mut writer = BlfWriter::new(Cursor::new(Vec::new()), &options).unwrap();
                frames.iter().for_each(|f| writer.write_frame(f).unwrap());
                fs::write(&path, writer.finish().unwrap().into_inner()).unwrap();
            }
            ImportFormat::Mdf4 => {
                let options = Mdf4WriterOptions {
                    origin,
                    ..Mdf4WriterOptions::default()
                };
                let mut writer = Mdf4Writer::new(Cursor::new(Vec::new()), &options).unwrap();
                frames.iter().for_each(|f| writer.write_frame(f).unwrap());
                let mut bytes = writer.finish().unwrap().into_inner();
                // The writer stores no start; patch ##HD data (block offset 64,
                // 24-byte header, six links) like a recorder that knows it.
                let start = 1_796_652_201_123_000_000_u64;
                bytes[136..144].copy_from_slice(&start.to_le_bytes());
                fs::write(&path, bytes).unwrap();
            }
        }
        path
    }

    #[test]
    fn logs_with_a_start_time_map_absolute_time_and_others_do_not() {
        use crate::{
            offline_source::OfflinePlayer,
            trace_format::{TimeMode, ViewContext, Zone},
        };
        for format in [ImportFormat::Asc, ImportFormat::Blf, ImportFormat::Mdf4] {
            let dir = tempfile::tempdir().unwrap();
            let temp = tempfile::tempdir().unwrap();
            let log = write_dated_log(dir.path(), format);
            let opened = open_in(&log, temp.path(), &CancelToken::new()).unwrap();
            let hint = opened
                .source
                .wall_hint()
                .unwrap_or_else(|| panic!("{format:?}"));
            assert_eq!(
                hint.source,
                if format == ImportFormat::Asc {
                    WallSource::FileLocalUnzoned
                } else {
                    WallSource::FileUtc
                }
            );
            let mut player =
                OfflinePlayer::with_wall_hint(opened.source, opened.frames, 64, Some(hint))
                    .unwrap();
            player.set_speed(
                Duration::ZERO,
                canexus_core::recording::replay::Speed::Unbounded,
            );
            player.play(Duration::ZERO);
            for _ in 0..10_000 {
                player.poll(Duration::ZERO);
            }
            let snapshot = player.snapshot(Default::default());
            assert!(!snapshot.rows.is_empty(), "{format:?}: no rows");
            let ctx = ViewContext {
                origins: Some(&snapshot.time_origins),
                time_mode: TimeMode::Absolute,
                zone: Zone::Utc,
                ..ViewContext::default()
            };
            let first = snapshot.rows.first().unwrap();
            let cell = ctx.time_cell(&first.timestamp);
            // Frame 0 is the origin of the file: its time is the start time.
            assert_eq!(cell, "2026-12-07 14:03:21.123000", "{format:?}");
        }
        // Writers without a start time (placeholder date, zero SYSTEMTIME,
        // zero MDF4 start) give no mapping.
        for format in [ImportFormat::Asc, ImportFormat::Blf, ImportFormat::Mdf4] {
            let dir = tempfile::tempdir().unwrap();
            let temp = tempfile::tempdir().unwrap();
            let log = write_log(dir.path(), format, 20);
            let opened = open_in(&log, temp.path(), &CancelToken::new()).unwrap();
            assert_eq!(opened.source.wall_hint(), None, "{format:?}");
        }
    }

    #[test]
    fn extensions_select_the_format() {
        assert_eq!(format_of(Path::new("a.ASC")), Some(ImportFormat::Asc));
        assert_eq!(format_of(Path::new("a.blf")), Some(ImportFormat::Blf));
        assert_eq!(format_of(Path::new("a.mf4")), Some(ImportFormat::Mdf4));
        assert_eq!(format_of(Path::new("a.pcapng")), None);
        assert_eq!(format_of(Path::new("dir")), None);
    }
}
