//! Offline inventory and ordered reading of native rolling MDF4 runs.
//!
//! Only inactive directories under caller control are supported. A marker
//! is structural completion evidence, not authentication or a checksum.

use std::{
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    can::CanFrame,
    event::Observed,
    interchange::mdf4::{Mdf4ErrorKind, Mdf4Reader, Mdf4ReaderOptions, Mdf4Writer},
};

pub(in crate::recording) const MARKER: &str = "mdf4-recording.complete";
pub(super) const PENDING_MARKER: &str = "mdf4-recording.complete.partial";
const VERSION: &str = "canexus-mdf4-recording-v1";
const MAX_MARKER_BYTES: u64 = 256;
const IO_BYTES: usize = 64 * 1024;

/// Completion totals declared by the writer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompletionCounts {
    /// Sealed segment count.
    pub segments: u64,
    /// Recorded observations.
    pub recorded: u64,
    /// Intentional exclusions (not independently verifiable).
    pub filtered: u64,
    /// Total sealed file lengths.
    pub bytes: u64,
    /// A v2 marker requires the original-provenance companion.
    pub provenance: bool,
    /// Number of typed bus events in the companion, if present.
    pub bus_events: Option<u64>,
}

/// Structural completeness of an inactive directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    /// No final marker; some files may be readable.
    Incomplete,
    /// Marker and all sealed files reconcile, with no pending segments.
    Committed,
    /// Final marker exists but does not reconcile.
    Inconsistent,
}

/// Fixed-size inventory, regardless of segment count or recording length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunReport {
    /// Structural completion state.
    pub state: RunState,
    /// Parsed final marker, if valid.
    pub marker: Option<CompletionCounts>,
    /// Canonical regular sealed files, including damaged files.
    pub sealed_segments: u64,
    /// Highest sealed number.
    pub highest_sealed_index: u64,
    /// Number of missing indices through the highest sealed index.
    pub missing_segments: u64,
    /// Count of valid contiguous sealed files beginning at number one.
    pub readable_prefix_segments: u64,
    /// Total records in completely validated sealed files.
    pub sealed_frames: u64,
    /// Total bytes of completely validated sealed files.
    pub sealed_bytes: u64,
    /// Sealed files that are empty, malformed or unsupported.
    pub damaged_segments: u64,
    /// Pending regular segment files (never included in sealed totals).
    pub pending_segments: u64,
    /// Pending files that are structurally finalized and readable.
    pub finalized_pending_segments: u64,
    /// Pending files whose identification block reports unfinalized status.
    /// Native salvageability is not inferred from that flag alone.
    pub unfinalized_pending_segments: u64,
    /// Other unreadable pending files.
    pub damaged_pending_segments: u64,
    /// Unknown names, symlinks or nonregular entries.
    pub unexpected_entries: u64,
    /// Pending marker artifact exists.
    pub pending_marker: bool,
}

fn add(a: u64, b: u64) -> io::Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| io::Error::other("MDF4 inventory counter overflow"))
}

fn cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn segment_name(name: &str) -> Option<(u64, bool)> {
    let name = name.strip_prefix("segment-")?;
    let (digits, pending) = if let Some(digits) = name.strip_suffix(".mf4.partial") {
        (digits, true)
    } else {
        (name.strip_suffix(".mf4")?, false)
    };
    if digits.len() != 20 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index = digits.parse::<u64>().ok()?;
    (index != 0).then_some((index, pending))
}

pub(super) fn segment_path(directory: &Path, index: u64) -> PathBuf {
    directory.join(format!("segment-{index:020}.mf4"))
}

fn parse_marker(text: &str) -> Option<CompletionCounts> {
    let mut lines = text.lines();
    let (provenance, has_bus_events) = match lines.next()? {
        VERSION => (false, false),
        "canexus-mdf4-recording-v2" => (true, false),
        "canexus-mdf4-recording-v3" => (true, true),
        "canexus-mdf4-recording-v4" => (false, true),
        _ => return None,
    };
    let mut field = |key: &str| -> Option<u64> {
        let value = lines.next()?.strip_prefix(key)?;
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    };
    let counts = CompletionCounts {
        segments: field("segments=")?,
        recorded: field("recorded=")?,
        filtered: field("filtered=")?,
        bytes: field("bytes=")?,
        provenance,
        bus_events: if has_bus_events {
            Some(field("bus_events=")?)
        } else {
            None
        },
    };
    lines.next().is_none().then_some(counts)
}

pub(super) fn read_marker(path: &Path) -> io::Result<Option<CompletionCounts>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MARKER_BYTES {
        return Ok(None);
    }
    Ok(std::str::from_utf8(&bytes).ok().and_then(parse_marker))
}

type Reader = Mdf4Reader<BufReader<File>>;

fn read_error(error: crate::interchange::mdf4::Mdf4Error) -> io::Error {
    match error.kind {
        Mdf4ErrorKind::Io(kind) => io::Error::new(kind, error),
        Mdf4ErrorKind::Truncated => io::Error::new(io::ErrorKind::UnexpectedEof, error),
        _ => io::Error::new(io::ErrorKind::InvalidData, error),
    }
}

fn open_reader(path: &Path) -> io::Result<(Reader, u64, u64, u64)> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid("expected regular native MDF4 segment"));
    }
    let mut input = BufReader::with_capacity(IO_BYTES, File::open(path)?);
    let (data, remote, bytes) = Mdf4Writer::<File>::validate_recording_file(&mut input)?;
    if add(data, remote)? == 0 {
        return Err(invalid("empty MDF4 segment"));
    }
    let reader = Mdf4Reader::with_options(
        input,
        Mdf4ReaderOptions {
            max_data_groups: 1,
            max_channel_groups: 2,
            max_channels: 32,
            max_data_blocks: 1,
            max_block_bytes: 4096,
            max_text_bytes: 4096,
            max_record_bytes: 128,
            max_diagnostics: 0,
            ..Mdf4ReaderOptions::default()
        },
    )
    .map_err(read_error)?;
    Ok((reader, data, remote, bytes))
}

fn scan_segment(path: &Path, cancel: &AtomicBool) -> io::Result<(u64, u64)> {
    let (mut reader, expected_data, expected_remote, bytes) = open_reader(path)?;
    let (mut data, mut remote) = (0, 0);
    loop {
        cancelled(cancel)?;
        let Some(frame) = reader.next_frame().map_err(read_error)? else {
            break;
        };
        if frame.value.flags().remote {
            remote = add(remote, 1)?;
        } else {
            data = add(data, 1)?;
        }
    }
    let stats = reader.stats();
    if stats.skipped_groups != 0
        || stats.skipped_records != 0
        || data != expected_data
        || remote != expected_remote
    {
        return Err(invalid("MDF4 segment record count mismatch"));
    }
    Ok((add(data, remote)?, bytes))
}

fn structural(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    )
}

fn unfinalized(path: &Path) -> io::Result<bool> {
    // Identification status only. The dedicated native recovery API must
    // validate the complete header and record prefix before salvage.
    let mut header = [0; 64];
    match File::open(path)?.read_exact(&mut header) {
        Ok(()) => Ok(&header[..8] == b"UnFinMF "
            || (&header[..8] == b"MDF     " && header[60..62] != [0, 0])),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

/// Inspects the entire inactive run, streaming one segment at a time.
/// No file-sized allocation or list of paths is retained. Missing markers,
/// malformed sealed files and pending artifacts are reported, not repaired.
/// Direct symlinks are not followed. Unreadable I/O and cancellation are
/// errors, not successful partial reports. No concurrent path mutation.
pub fn inspect_run(directory: &Path, cancel: &AtomicBool) -> io::Result<RunReport> {
    cancelled(cancel)?;
    if !fs::symlink_metadata(directory)?.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected native MDF4 recording directory",
        ));
    }
    let mut report = RunReport {
        state: RunState::Incomplete,
        marker: None,
        sealed_segments: 0,
        highest_sealed_index: 0,
        missing_segments: 0,
        readable_prefix_segments: 0,
        sealed_frames: 0,
        sealed_bytes: 0,
        damaged_segments: 0,
        pending_segments: 0,
        finalized_pending_segments: 0,
        unfinalized_pending_segments: 0,
        damaged_pending_segments: 0,
        unexpected_entries: 0,
        pending_marker: false,
    };
    let mut marker_present = false;
    let mut provenance_present = false;
    let mut provenance_pending = false;
    let mut pending_counts = None;
    let mut first_damaged = None::<u64>;
    for entry in fs::read_dir(directory)? {
        cancelled(cancel)?;
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        let Some(name) = name.to_str() else {
            report.unexpected_entries = add(report.unexpected_entries, 1)?;
            continue;
        };
        if matches!(
            name,
            crate::recording::bus_events::NAME
                | crate::recording::bus_events::PENDING
                | crate::measurement::xcp_replay::CONTEXT_FILE
        ) && kind.is_file()
        {
            continue;
        }
        if name == super::provenance::NAME && kind.is_file() {
            provenance_present = true;
            continue;
        }
        if name == super::provenance::PENDING && kind.is_file() {
            provenance_pending = true;
            continue;
        }
        if name == MARKER {
            marker_present = true;
            if kind.is_file() {
                report.marker = read_marker(&entry.path())?;
            }
            continue;
        }
        if name == PENDING_MARKER {
            report.pending_marker = true;
            if kind.is_file() {
                pending_counts = read_marker(&entry.path())?;
            }
            continue;
        }
        let Some((index, pending)) = segment_name(name).filter(|_| kind.is_file()) else {
            report.unexpected_entries = add(report.unexpected_entries, 1)?;
            continue;
        };
        let path = entry.path();
        if pending {
            report.pending_segments = add(report.pending_segments, 1)?;
            match scan_segment(&path, cancel) {
                Ok(_) => {
                    report.finalized_pending_segments = add(report.finalized_pending_segments, 1)?;
                }
                Err(error) if structural(&error) => {
                    if unfinalized(&path)? {
                        report.unfinalized_pending_segments =
                            add(report.unfinalized_pending_segments, 1)?;
                    } else {
                        report.damaged_pending_segments = add(report.damaged_pending_segments, 1)?;
                    }
                }
                Err(error) => return Err(error),
            }
        } else {
            report.sealed_segments = add(report.sealed_segments, 1)?;
            report.highest_sealed_index = report.highest_sealed_index.max(index);
            match scan_segment(&path, cancel) {
                Ok((frames, bytes)) => {
                    report.sealed_frames = add(report.sealed_frames, frames)?;
                    report.sealed_bytes = add(report.sealed_bytes, bytes)?;
                }
                Err(error) if structural(&error) => {
                    report.damaged_segments = add(report.damaged_segments, 1)?;
                    first_damaged = Some(first_damaged.map_or(index, |old| old.min(index)));
                }
                Err(error) => return Err(error),
            }
        }
    }
    report.missing_segments = report.highest_sealed_index - report.sealed_segments;
    let limit = first_damaged.map_or(report.highest_sealed_index, |index| index - 1);
    // At most the number of present contiguous files plus one lookup, even
    // when an adversarial filename has an enormous segment number.
    for index in 1..=limit {
        cancelled(cancel)?;
        match fs::symlink_metadata(segment_path(directory, index)) {
            Ok(metadata) if metadata.file_type().is_file() => {
                report.readable_prefix_segments = index;
            }
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    if marker_present {
        let bus_events =
            crate::recording::bus_events::inspect_companion_count(directory, cancel).ok();
        cancelled(cancel)?;
        report.state = if report.marker.is_some_and(|marker| {
            marker.segments == report.sealed_segments
                && marker.recorded == report.sealed_frames
                && marker.bytes == report.sealed_bytes
                && report.missing_segments == 0
                && report.damaged_segments == 0
                && report.pending_segments == 0
                && report.unexpected_entries == 0
                && bus_events == Some(marker.bus_events)
                && !provenance_pending
                && marker.provenance == provenance_present
                && (!marker.provenance
                    || super::provenance::ProvenanceReader::open(directory, marker.recorded)
                        .is_ok())
                && (!report.pending_marker || pending_counts == Some(marker))
        }) {
            RunState::Committed
        } else {
            RunState::Inconsistent
        };
    }
    cancelled(cancel)?;
    Ok(report)
}

/// Explicit choice between fully committed input and a recovered sealed prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadMode {
    /// Reject an incomplete or inconsistent directory.
    CommittedOnly,
    /// Read only the contiguous fully validated sealed prefix. Never skip
    /// missing/damaged segments or append pending files. Original run state
    /// remains available from the reader's report.
    SealedPrefix,
}

/// Streaming ordered reader with one open segment and a run-local sequence.
/// Does not sort by timestamp or infer original source identity. The caller
/// must keep the inactive directory unchanged until the reader is dropped.
pub struct RunReader {
    directory: PathBuf,
    report: RunReport,
    remaining: u64,
    next_index: u64,
    current: Option<Reader>,
    sequence: u64,
    failed: bool,
}

impl RunReader {
    /// Performs a full bounded inventory before opening the ordered stream.
    /// Explicit prefix mode is required to consume incomplete runs.
    pub fn open(directory: &Path, mode: ReadMode, cancel: &AtomicBool) -> io::Result<Self> {
        let report = inspect_run(directory, cancel)?;
        if mode == ReadMode::CommittedOnly && report.state != RunState::Committed {
            return Err(invalid("MDF4 run is not committed"));
        }
        Ok(Self {
            directory: directory.to_owned(),
            remaining: report.readable_prefix_segments,
            report,
            next_index: 1,
            current: None,
            sequence: 0,
            failed: false,
        })
    }

    /// Original structural inventory, including incomplete status.
    #[must_use]
    pub const fn report(&self) -> RunReport {
        self.report
    }

    /// Reads the next observation in segment and file order. Imported
    /// sequence IDs are reassigned across the whole run, beginning at zero.
    /// Cancellation or read failure is terminal for this instance.
    pub fn next_frame(&mut self, cancel: &AtomicBool) -> io::Result<Option<Observed<CanFrame>>> {
        if self.failed {
            return Err(invalid("MDF4 run reader is closed after failure"));
        }
        let result = self.advance(cancel);
        self.failed = result.is_err();
        result
    }

    fn advance(&mut self, cancel: &AtomicBool) -> io::Result<Option<Observed<CanFrame>>> {
        loop {
            cancelled(cancel)?;
            if self.current.is_none() {
                if self.remaining == 0 {
                    return Ok(None);
                }
                let path = segment_path(&self.directory, self.next_index);
                let (reader, _, _, _) = open_reader(&path)?;
                self.current = Some(reader);
                self.remaining -= 1;
                if self.remaining != 0 {
                    self.next_index = add(self.next_index, 1)?;
                }
            }
            let reader = self.current.as_mut().expect("open segment");
            if let Some(mut frame) = reader.next_frame().map_err(read_error)? {
                frame.id.sequence = self.sequence;
                self.sequence = add(self.sequence, 1)?;
                return Ok(Some(frame));
            }
            if reader.stats().skipped_records != 0 || reader.stats().skipped_groups != 0 {
                return Err(invalid("MDF4 segment changed after inspection"));
            }
            self.current = None;
        }
    }
}
