//! Offline PCAPNG source: background indexing, replay-driven Trace window.
//!
//! Design (REQ-LOG-001/005, REQ-TRACE-046/047/048, REQ-ARCH-013):
//!
//! * Opening builds the sparse index on a background thread. The job is
//!   cancellable and publishes byte progress. Nothing reads files on the UI thread.
//! * Playback runs on a dedicated worker. The worker samples a monotonic
//!   wall clock about every 16 ms and calls the sans-IO `ReplayEngine` with at
//!   most [`POLL_BATCH`] frames per poll, so the work per iteration is bounded
//!   regardless of speed (including "Max").
//! * Emitted frames fill a bounded history of the most recent
//!   [`WINDOW_FRAMES`] frames. The Trace panels page, filter, sort and search
//!   it like that of a live capture, in pages of at most [`ROW_LIMIT`] rows. Seeking clears the window and
//!   restarts it at the target time, so the whole file is reachable through
//!   the seek slider while memory stays constant.
//! * Replay is virtual: frames only feed analysis views and are never transmitted.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError,
    },
    thread,
    time::{Duration, Instant},
};

use tempfile::TempDir;

use canexus_core::{
    can::{
        bus_event::{BusEventRing, BusEventSet},
        CanFrame,
    },
    event::{ChannelId, Observed, RawEventId},
    measurement::xcp_replay::{
        load_contexts, ContextError, Original, XcpDaqDecodeContext, XcpReplayDecoder,
    },
    recording::{
        bus_events::{BusEventReader, NAME as BUS_EVENT_FILE},
        reader::{
            build_index, CancelToken, FileSource, IndexConfig, IndexError, PcapNgReader, ReadError,
            ReaderLimits, RecordedFrame, TableSnapshot,
        },
        replay::{FrameSource, ReplayEngine, ReplayError, ReplayState, Speed},
        segments::{
            SegmentIssue, SegmentReader, SegmentSet, SetError, SetIndex, MAX_SET_INDEX_ENTRIES,
        },
    },
    trace_history::SequenceAnchor,
    trace_query::HistoryProbe,
    SourceId,
};

use crate::{
    bus_stats::BusStatsSnapshot,
    capture::{PageRequests, Snapshot, ROW_LIMIT},
    import,
    replay_find::Finder,
    replay_window::{ReplayWindow, WINDOW_FRAMES},
    signal_store::SignalFeed,
};

mod find;

/// Frames the replay engine may emit per poll.
pub const POLL_BATCH: usize = 512;
/// How much of the recording before the target of a jump is read at once, so
/// that the views show what led to it.
const LEAD_NS: u64 = 30_000_000_000;
/// The longest part already shown that is read again when a signal is added.
const REREAD_NS: u64 = 300_000_000_000;
/// Minimum interval between published snapshots.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(30);
/// Wake-up cadence while playing or waiting for the next frame.
const TICK: Duration = Duration::from_millis(16);
/// Idle cadence while paused (page requests are still honoured).
const IDLE_TICK: Duration = Duration::from_millis(50);
/// Pause before looking again whether the scripts took their frames.
const SCRIPT_WAIT: Duration = Duration::from_millis(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// File or segment-set source behind one `FrameSource`.
pub enum RecordingSource {
    /// One `.pcapng` file.
    File(FileSource<BufReader<File>>),
    /// A rolled segment directory.
    Set(SegmentReader),
    /// Native indexed MDF4 segment directory (no conversion).
    Mdf4(Box<canexus_core::recording::mdf4::index::IndexedReader>),
    /// A temporary PCAPNG converted from an `.asc`, `.blf` or `.mf4` log.
    Imported(Box<ImportedSource>),
}

/// Wall-clock start of an imported log: the Unix time of tick 0 of its
/// clock (interchange readers stamp nanosecond ticks since the file start in
/// clock domain 0).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ImportWall {
    /// Nanoseconds since the Unix epoch at tick 0.
    pub(crate) unix_ns: i128,
    /// How trustworthy and how zoned the value is.
    pub(crate) source: crate::trace_format::WallSource,
}

/// Wall-clock mapping of the first frame of a clock, for the Time origin.
///
/// * With an import `hint`, the log's recorded start time applies to the
///   interchange clock (domain 0, 1 ns ticks) and to nothing else.
/// * Without one the replayed PCAPNG packet time is the mapping, if it looks
///   like real Unix time (see [`MIN_PLAUSIBLE_UNIX_NS`]). Temporary imports
///   without a start store ticks as time, which is rejected here, so they
///   show Absolute as unavailable.
fn wall_clock_for(
    timestamp: &canexus_core::time::EventTimestamp,
    timeline_ns: u64,
    hint: Option<ImportWall>,
) -> Option<crate::trace_format::WallClock> {
    use crate::trace_format::{WallClock, WallSource, MIN_PLAUSIBLE_UNIX_NS};
    match hint {
        Some(wall) => (timestamp.domain == canexus_core::time::ClockDomainId::new(0)
            && timestamp.resolution.numerator_ns() == 1
            && timestamp.resolution.denominator() == 1)
            .then_some(WallClock {
                domain: timestamp.domain,
                resolution: timestamp.resolution,
                anchor_tick: 0,
                anchor_unix_ns: wall.unix_ns,
                source: wall.source,
            }),
        None => {
            let unix_ns = i128::from(timeline_ns);
            (unix_ns >= MIN_PLAUSIBLE_UNIX_NS).then_some(WallClock {
                domain: timestamp.domain,
                resolution: timestamp.resolution,
                anchor_tick: timestamp.ticks,
                anchor_unix_ns: unix_ns,
                source: WallSource::FileUtc,
            })
        }
    }
}

/// Converted log together with the temporary directory that holds it.
///
/// Field order matters: the reader (and its open file) drops before the
/// directory is removed, which Windows requires.
pub struct ImportedSource {
    source: FileSource<BufReader<File>>,
    wall: Option<ImportWall>,
    _temp: TempDir,
}

impl ImportedSource {
    /// Pairs an opened temporary PCAPNG with its owning directory.
    pub(crate) const fn new(
        source: FileSource<BufReader<File>>,
        wall: Option<ImportWall>,
        temp: TempDir,
    ) -> Self {
        Self {
            source,
            wall,
            _temp: temp,
        }
    }
}

impl RecordingSource {
    /// Start time recorded in an imported log, if the format stores one.
    pub(crate) const fn wall_hint(&self) -> Option<ImportWall> {
        match self {
            Self::Imported(source) => source.wall,
            Self::File(_) | Self::Set(_) | Self::Mdf4(_) => None,
        }
    }
}

impl FrameSource for RecordingSource {
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        match self {
            Self::File(source) => source.next_frame(),
            Self::Set(source) => source.next_frame(),
            Self::Mdf4(source) => source.next_frame(),
            Self::Imported(source) => source.source.next_frame(),
        }
    }

    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
        match self {
            Self::File(source) => source.seek_to_time(timeline_ns),
            Self::Set(source) => source.seek_to_time(timeline_ns),
            Self::Mdf4(source) => source.seek_to_time(timeline_ns),
            Self::Imported(source) => source.source.seek_to_time(timeline_ns),
        }
    }

    fn bounds(&self) -> Option<(u64, u64)> {
        match self {
            Self::File(source) => source.bounds(),
            Self::Set(source) => source.bounds(),
            Self::Mdf4(source) => source.bounds(),
            Self::Imported(source) => source.source.bounds(),
        }
    }
}

/// At most this many source/channel pairs are counted for presentation.
const MAX_DISPLAY_CHANNELS: usize = 4096;
const MAX_DISPLAY_TABLES: usize = 1024;
const MAX_DISPLAY_INTERFACES: usize = 65_536;
const CHANNEL_PREVIEW: usize = 8;

/// Bounded summary of source-qualified channels from the reader or import pass.
pub(crate) struct SourceChannels {
    pub(crate) count: usize,
    pub(crate) capped: bool,
    pub(crate) observed: bool,
    pub(crate) preview: Vec<(SourceId, ChannelId)>,
}

impl SourceChannels {
    /// Actual channel pairs observed during the bounded interchange scan.
    pub(crate) fn observed(channels: &[(SourceId, ChannelId)]) -> Self {
        Self {
            count: channels.len(),
            capped: false,
            observed: true,
            preview: channels.iter().copied().take(CHANNEL_PREVIEW).collect(),
        }
    }

    /// Declared interfaces in retained index tables, not all observed traffic.
    fn indexed<'a>(tables: impl IntoIterator<Item = &'a TableSnapshot>) -> Self {
        let mut seen = HashSet::new();
        let mut preview = Vec::new();
        let mut capped = false;
        let mut scanned = 0;
        'tables: for (table_index, table) in tables.into_iter().enumerate() {
            if table_index == MAX_DISPLAY_TABLES {
                capped = true;
                break;
            }
            for interface in table.interfaces() {
                if scanned == MAX_DISPLAY_INTERFACES {
                    capped = true;
                    break 'tables;
                }
                scanned += 1;
                let key = (interface.source, interface.channel);
                if seen.contains(&key) {
                    continue;
                }
                if seen.len() == MAX_DISPLAY_CHANNELS {
                    capped = true;
                    break 'tables;
                }
                seen.insert(key);
                if preview.len() < CHANNEL_PREVIEW {
                    preview.push(key);
                }
            }
        }
        Self {
            count: seen.len(),
            capped,
            observed: false,
            preview,
        }
    }
}

/// Read-only metadata assembled during the existing open/index operation.
pub(crate) struct SourceMetadata {
    pub(crate) path: PathBuf,
    pub(crate) format: &'static str,
    /// Original input data bytes, excluding directory companions.
    pub(crate) data_bytes: u64,
    pub(crate) data_files: u64,
    pub(crate) index_points: usize,
    pub(crate) ordered: bool,
    pub(crate) channels: Option<SourceChannels>,
}

/// Result of a successful open: a source plus explicit completeness warnings.
pub struct OpenedRecording {
    /// Ready-to-replay source.
    pub source: RecordingSource,
    /// Frames found while indexing.
    pub frames: u64,
    /// Display name (file or directory name).
    pub label: String,
    /// Source information from the existing indexing worker.
    pub(crate) metadata: SourceMetadata,
    /// Incomplete, truncated or inconsistent recording conditions.
    pub warnings: Vec<String>,
    /// Original bus-event companion, not mapped to the packet timeline.
    pub(crate) bus_events: BusEventSet,
    /// Valid MDF4 route correlations for retained bus events.
    pub(crate) bus_event_correlations:
        Arc<HashMap<(RawEventId, ChannelId), canexus_core::time::correlation::CorrelatedTimestamp>>,
    /// XCP DAQ decode contexts saved with the recording (DEV-DEC-049).
    pub(crate) xcp_contexts: Vec<XcpDaqDecodeContext>,
}

/// Why an open did not produce a source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenError {
    /// The user cancelled indexing.
    Cancelled,
    /// Explicit failure text.
    Failed(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Opening cancelled"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

/// Byte progress shared between the index job and the UI.
#[derive(Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    phase: AtomicU8,
}

/// Import phase shown next to the progress bar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    /// Indexing a PCAPNG file or set (also the final step of an import).
    Indexing = 0,
    /// Import pass 1: collecting channels.
    Scanning = 1,
    /// Import pass 2: writing the temporary PCAPNG.
    Converting = 2,
}

impl Progress {
    /// Starts a new phase with `total` bytes to process.
    pub(crate) fn begin(&self, phase: Phase, total: u64) {
        self.phase.store(phase as u8, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    /// Current phase.
    #[must_use]
    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            1 => Phase::Scanning,
            2 => Phase::Converting,
            _ => Phase::Indexing,
        }
    }

    /// Bytes indexed so far and the total to index.
    #[must_use]
    pub fn get(&self) -> (u64, u64) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

/// `Read` adapter counting bytes for progress.
pub(crate) struct Counting<R> {
    pub(crate) inner: R,
    pub(crate) progress: Arc<Progress>,
}

impl<R: io::Seek> io::Seek for Counting<R> {
    /// Seeks the inner reader; progress follows the absolute position.
    fn seek(&mut self, position: io::SeekFrom) -> io::Result<u64> {
        let absolute = self.inner.seek(position)?;
        self.progress.done.store(absolute, Ordering::Relaxed);
        Ok(absolute)
    }
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.progress
            .done
            .fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }
}

fn describe_issue(issue: &SegmentIssue) -> String {
    match issue {
        SegmentIssue::MissingMarker => {
            "No completion marker: the recording did not finish (or was interrupted)".into()
        }
        SegmentIssue::InvalidMarker => "The completion marker is unreadable".into(),
        SegmentIssue::MissingSegments { first, last } => {
            format!("Missing segment(s) {first} to {last}: frames in that range are not available")
        }
        SegmentIssue::PendingSegment { number } => {
            format!("Segment {number} was never sealed (.partial) and is not replayed")
        }
        SegmentIssue::UnfinishedSegment { number } => {
            format!("Segment {number} was never sealed; it is replayed as far as it was written")
        }
        SegmentIssue::SegmentCountMismatch { expected, found } => {
            format!("Marker declares {expected} segments but {found} were found")
        }
        SegmentIssue::ByteCountMismatch { expected, found } => {
            format!("Marker declares {expected} bytes but segments hold {found}")
        }
        SegmentIssue::FrameCountMismatch { expected, found } => {
            format!("Marker declares {expected} frames but {found} were readable")
        }
        SegmentIssue::UnsupportedEntry { name } => {
            format!("Ignored unsupported directory entry {name}")
        }
        SegmentIssue::TruncatedSegment { number } => {
            format!("Segment {number} is truncated; frames after the cut are unavailable")
        }
    }
}

fn set_error(error: &SetError) -> OpenError {
    match error {
        SetError::Cancelled => OpenError::Cancelled,
        SetError::Io(kind) => OpenError::Failed(format!("Cannot read recording: {kind}")),
        SetError::Segment { number, error } => {
            OpenError::Failed(format!("Segment {number} is unreadable: {error}"))
        }
        other => OpenError::Failed(format!("Cannot index recording: {other:?}")),
    }
}

fn read_error(error: &IndexError) -> OpenError {
    match error {
        IndexError::Cancelled => OpenError::Cancelled,
        IndexError::Read(error) => {
            OpenError::Failed(format!("Not a readable PCAPNG file: {error}"))
        }
        other => OpenError::Failed(format!("Cannot index recording: {other:?}")),
    }
}

pub(crate) fn io_error(path: &Path, error: &io::Error) -> OpenError {
    OpenError::Failed(format!("Cannot open {}: {error}", path.display()))
}

/// Opens a `.pcapng` file or segment directory and builds its index. A
/// `.asc`, `.blf` or `.mf4` log is first converted to a temporary PCAPNG
/// (see [`import`]).
///
/// Blocking; run it on a worker thread (see [`OpenJob`]). Incomplete
/// recordings still open: their problems are returned as warnings.
#[cfg(test)]
pub fn open_recording(
    path: &Path,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
) -> Result<OpenedRecording, OpenError> {
    open_recording_in(path, &std::env::temp_dir(), cancel, progress)
}

/// Like [`open_recording`]; imported logs are converted below `temp_parent`.
/// A recording directory also yields its XCP DAQ decode contexts
/// (DEV-DEC-049); an unreadable companion is an explicit warning.
pub(crate) fn open_recording_in(
    path: &Path,
    temp_parent: &Path,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
) -> Result<OpenedRecording, OpenError> {
    let mut opened = open_recording_source(path, temp_parent, cancel, progress)?;
    if path.is_dir() {
        match load_contexts(path) {
            Ok(contexts) => {
                if contexts.iter().any(|context| context.changes_cut) {
                    opened.warnings.push(
                        "Pointers changed too often to record every change; values behind \
                         pointers end early"
                            .into(),
                    );
                }
                if contexts.iter().any(XcpDaqDecodeContext::follows_pointers)
                    && !canexus_core::recording::is_marked_complete(path)
                        .map_err(|error| io_error(path, &error))?
                {
                    opened.warnings.push(
                        "The last pointer changes may be missing; values behind pointers may be \
                         wrong in the last second"
                            .into(),
                    );
                }
                opened.xcp_contexts = contexts;
            }
            Err(error) => opened.warnings.push(format!(
                "XCP DAQ decode context unreadable ({error}); XCP measurements are not replayed"
            )),
        }
    }
    Ok(opened)
}

fn open_recording_source(
    path: &Path,
    temp_parent: &Path,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
) -> Result<OpenedRecording, OpenError> {
    let metadata = fs::metadata(path).map_err(|error| io_error(path, &error))?;
    let label = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into(),
    );
    let limits = ReaderLimits::default();
    if let Some(format) = import::format_of(path).filter(|_| metadata.is_file()) {
        return import::open_import_in(
            path,
            format,
            &label,
            temp_parent,
            cancel,
            progress,
            &mut |_| {},
        );
    }
    if metadata.is_dir() {
        let is_mdf4 = is_mdf4_directory(path, cancel)?;
        let mut opened = if is_mdf4 {
            open_mdf4_set(path, label, cancel)?
        } else {
            open_set(path, label, cancel, progress, limits)?
        };
        let companion = path.join(BUS_EVENT_FILE);
        match fs::symlink_metadata(&companion) {
            Ok(_) => {
                opened.bus_events = read_bus_history(&companion, cancel)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                opened.bus_events = read_unfinished_bus_history(path, cancel)?;
            }
            Err(error) => return Err(io_error(&companion, &error)),
        }
        if opened.bus_events.evicted != 0 {
            opened.warnings.push(format!(
                "Bus-event overview retains the last 4096 records; {} earlier records remain on disk",
                opened.bus_events.evicted
            ));
        }
        if is_mdf4 && !opened.bus_events.events.is_empty() {
            use canexus_core::recording::mdf4::provenance::ProvenanceReader;
            let provenance_path = path.join("mdf4-provenance.cnxp");
            let complete = canexus_core::recording::is_marked_complete(path)
                .map_err(|error| io_error(path, &error))?;
            let reader = if complete {
                ProvenanceReader::open(path, opened.frames)
            } else {
                ProvenanceReader::open_unfinished(path)
            };
            match reader {
                Ok(reader) => {
                    let mut mapped = HashMap::new();
                    let mut unmapped = 0_u64;
                    for event in opened.bus_events.events.iter() {
                        if cancel.is_cancelled() {
                            return Err(OpenError::Cancelled);
                        }
                        match reader.correlate_timestamp(
                            event.id.source,
                            event.channel,
                            event.timestamp,
                        ) {
                            Ok(timestamp) => {
                                mapped.insert((event.id, event.channel), timestamp);
                            }
                            Err(_) => unmapped = unmapped.saturating_add(1),
                        }
                    }
                    if unmapped > 0 {
                        opened.warnings.push(format!(
                            "{unmapped} bus event(s) are outside the saved MDF4 calibration or its routes; they remain independently placed"
                        ));
                    }
                    opened.bus_event_correlations = Arc::new(mapped);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    opened.warnings.push(
                        "Bus events have no saved MDF4 route calibration and remain independently placed"
                            .into(),
                    );
                }
                Err(error) => return Err(io_error(&provenance_path, &error)),
            }
        }
        Ok(opened)
    } else {
        open_file(path, label, cancel, progress, limits)
    }
}

/// Read the companion on the cancellable indexing worker, with bounded memory.
fn read_bus_history(path: &Path, cancel: &CancelToken) -> Result<BusEventSet, OpenError> {
    let mut reader = BusEventReader::open(path).map_err(|error| io_error(path, &error))?;
    let mut ring = BusEventRing::new(4096);
    loop {
        if cancel.is_cancelled() {
            return Err(OpenError::Cancelled);
        }
        match reader
            .next_event()
            .map_err(|error| io_error(path, &error))?
        {
            Some(event) => ring.push(event),
            None => return Ok(ring.snapshot()),
        }
    }
}

/// Bus events of an interrupted recording, as far as they can be read.
fn read_unfinished_bus_history(
    directory: &Path,
    cancel: &CancelToken,
) -> Result<BusEventSet, OpenError> {
    let mut ring = BusEventRing::new(4096);
    let path = directory.join(canexus_core::recording::bus_events::PENDING);
    if let Ok(mut reader) = BusEventReader::open_unfinished(&path) {
        while let Ok(Some(event)) = reader.next_event() {
            if cancel.is_cancelled() {
                return Err(OpenError::Cancelled);
            }
            ring.push(event);
        }
    }
    Ok(ring.snapshot())
}

/// The directory of the recording that a chosen file is a segment or the
/// completion marker of; any other path as it is. One segment alone would lack
/// the others, the bus events and the XCP contexts.
fn whole_recording(path: PathBuf) -> PathBuf {
    let part = path.file_name().and_then(|name| name.to_str());
    let part = part.is_some_and(|name| {
        name.starts_with("segment-")
            || matches!(name, "recording.complete" | "mdf4-recording.complete")
    });
    let Some(directory) = path.parent().filter(|_| part && path.is_file()) else {
        return path;
    };
    // A segment that was copied somewhere else has no recording around it.
    let recorded = canexus_core::recording::is_marked_complete(directory).unwrap_or(false)
        || directory.join(BUS_EVENT_FILE).is_file()
        || directory
            .join(canexus_core::recording::bus_events::PENDING)
            .is_file();
    if recorded {
        directory.to_path_buf()
    } else {
        path
    }
}

/// The file that a recording is recognized by: of a directory its first
/// segment, which does not change any more. Imported logs have none.
fn identity_file(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        let entries = fs::read_dir(path).ok()?.filter_map(Result::ok);
        return entries
            .filter(|entry| {
                let name = entry.file_name();
                name.to_str()
                    .is_some_and(|name| name.starts_with("segment-"))
            })
            .map(|entry| entry.path())
            .min();
    }
    (import::format_of(path).is_none() && path.is_file()).then(|| path.to_path_buf())
}

fn is_mdf4_directory(path: &Path, cancel: &CancelToken) -> Result<bool, OpenError> {
    for entry in fs::read_dir(path).map_err(|error| io_error(path, &error))? {
        if cancel.is_cancelled() {
            return Err(OpenError::Cancelled);
        }
        let entry = entry.map_err(|error| io_error(path, &error))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("mdf4-recording.complete")
            || (name.starts_with("segment-")
                && (name.ends_with(".mf4") || name.ends_with(".mf4.partial")))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn open_mdf4_set(
    path: &Path,
    label: String,
    cancel: &CancelToken,
) -> Result<OpenedRecording, OpenError> {
    use canexus_core::recording::mdf4::index::{IndexConfig, IndexError, RunIndex};

    let complete = canexus_core::recording::is_marked_complete(path)
        .map_err(|error| io_error(path, &error))?;
    let index = if complete {
        RunIndex::build(path, IndexConfig::default(), cancel)
    } else {
        RunIndex::build_unfinished(path, IndexConfig::default(), cancel)
    };
    let index = Arc::new(index.map_err(|error| match error {
        IndexError::Cancelled => OpenError::Cancelled,
        IndexError::Stale if !complete => {
            OpenError::Failed("The MDF4 recording is still being written".into())
        }
        _ => OpenError::Failed(format!("Cannot open native MDF4 run: {error}")),
    })?);
    if !index.ordered() {
        return Err(OpenError::Failed(
            "Native MDF4 run timestamps are not ordered".into(),
        ));
    }
    let counts = index.completion_counts();
    Ok(OpenedRecording {
        frames: index.frames(),
        source: RecordingSource::Mdf4(Box::new(index.cursor(CancelToken::new()))),
        label,
        metadata: SourceMetadata {
            path: path.to_path_buf(),
            format: "MDF4 recording set",
            data_bytes: counts.bytes,
            data_files: counts.segments,
            index_points: index.point_count(),
            ordered: index.ordered(),
            channels: None,
        },
        warnings: index.issues().iter().map(describe_issue).collect(),
        bus_events: BusEventSet::default(),
        bus_event_correlations: Arc::new(HashMap::new()),
        xcp_contexts: Vec::new(),
    })
}

pub(crate) fn open_file(
    path: &Path,
    label: String,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
    limits: ReaderLimits,
) -> Result<OpenedRecording, OpenError> {
    let file = File::open(path).map_err(|error| io_error(path, &error))?;
    let len = file
        .metadata()
        .map_err(|error| io_error(path, &error))?
        .len();
    progress.total.store(len, Ordering::Relaxed);
    let counted = Counting {
        inner: file,
        progress: Arc::clone(progress),
    };
    let mut reader = PcapNgReader::with_limits(BufReader::new(counted), limits);
    let index = build_index(&mut reader, IndexConfig::default(), len, cancel)
        .map_err(|error| read_error(&error))?;
    drop(reader);
    let mut warnings = Vec::new();
    if index.truncated {
        warnings.push(
            "File ends inside a block (truncated recording): frames after the cut are unavailable"
                .into(),
        );
    }
    if index.invalid_packets != 0 {
        warnings.push(format!(
            "{} invalid packet(s) skipped",
            index.invalid_packets
        ));
    }
    let frames = index.frames;
    let metadata = SourceMetadata {
        path: path.to_path_buf(),
        format: "PCAPNG",
        data_bytes: len,
        data_files: 1,
        index_points: index.entries.len(),
        ordered: index.ordered,
        channels: Some(SourceChannels::indexed(&index.tables)),
    };
    let reader = PcapNgReader::with_limits(
        BufReader::new(File::open(path).map_err(|error| io_error(path, &error))?),
        limits,
    );
    // The job's cancel token is deliberately not given to the source: dropping
    // the finished job cancels it. Replay cancellation uses the engine's own token.
    let source = FileSource::new(reader, index);
    Ok(OpenedRecording {
        source: RecordingSource::File(source),
        frames,
        label,
        metadata,
        warnings,
        bus_events: BusEventSet::default(),
        bus_event_correlations: Arc::new(HashMap::new()),
        xcp_contexts: Vec::new(),
    })
}

fn open_set(
    path: &Path,
    label: String,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
    limits: ReaderLimits,
) -> Result<OpenedRecording, OpenError> {
    let set = SegmentSet::open_unfinished(path).map_err(|error| set_error(&error))?;
    match open_segments(&set, path, &label, cancel, progress, limits) {
        // A recorder still writes to it: only its sealed segments are fixed.
        Ok(None) => {
            let set = SegmentSet::open(path).map_err(|error| set_error(&error))?;
            progress.done.store(0, Ordering::Relaxed);
            open_segments(&set, path, &label, cancel, progress, limits)?
                .ok_or_else(|| set_error(&SetError::StaleIndex))
        }
        Ok(Some(opened)) => Ok(opened),
        Err(error) => Err(error),
    }
}

/// `None`: the files changed meanwhile.
fn open_segments(
    set: &SegmentSet,
    path: &Path,
    label: &str,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
    limits: ReaderLimits,
) -> Result<Option<OpenedRecording>, OpenError> {
    let total: u64 = set.segments().iter().map(|segment| segment.len).sum();
    progress.total.store(total, Ordering::Relaxed);
    let index = build_set_index(set, limits, cancel, progress)?;
    let mut warnings: Vec<String> = set.issues().iter().map(describe_issue).collect();
    warnings.extend(set.verify_frames(&index).iter().map(describe_issue));
    warnings.extend(
        index
            .truncated
            .iter()
            .map(|&number| describe_issue(&SegmentIssue::TruncatedSegment { number })),
    );
    for pending in set.pending() {
        let issue = SegmentIssue::PendingSegment {
            number: pending.number,
        };
        let text = describe_issue(&issue);
        if !warnings.contains(&text) {
            warnings.push(text);
        }
    }
    let frames = index.frames;
    let metadata = SourceMetadata {
        path: path.to_path_buf(),
        format: "PCAPNG recording set",
        data_bytes: total,
        data_files: set.segments().len() as u64,
        index_points: index.files.iter().map(|file| file.entries.len()).sum(),
        ordered: index.ordered,
        channels: Some(SourceChannels::indexed(
            index.files.iter().flat_map(|file| &file.tables),
        )),
    };
    let reader = match SegmentReader::new(set, index, limits) {
        Ok(reader) => reader,
        Err(SetError::StaleIndex) => return Ok(None),
        Err(error) => return Err(set_error(&error)),
    };
    Ok(Some(OpenedRecording {
        source: RecordingSource::Set(reader),
        frames,
        label: label.to_owned(),
        metadata,
        warnings,
        bus_events: BusEventSet::default(),
        bus_event_correlations: Arc::new(HashMap::new()),
        xcp_contexts: Vec::new(),
    }))
}

/// Builds a [`SetIndex`] segment by segment so byte progress can be shown.
fn build_set_index(
    set: &SegmentSet,
    limits: ReaderLimits,
    cancel: &CancelToken,
    progress: &Arc<Progress>,
) -> Result<SetIndex, OpenError> {
    let (mut files, mut frames, mut bounds) = (Vec::new(), 0_u64, None::<(u64, u64)>);
    let (mut truncated, mut ordered, mut entries, mut previous_last) =
        (Vec::new(), true, 0_usize, 0_u64);
    for segment in set.segments() {
        let file = File::open(&segment.path).map_err(|error| io_error(&segment.path, &error))?;
        let len = file
            .metadata()
            .map_err(|error| io_error(&segment.path, &error))?
            .len();
        let counted = Counting {
            inner: file,
            progress: Arc::clone(progress),
        };
        let mut reader = PcapNgReader::with_limits(BufReader::new(counted), limits);
        let index =
            build_index(&mut reader, IndexConfig::default(), len, cancel).map_err(|error| {
                match error {
                    IndexError::Read(error) => OpenError::Failed(format!(
                        "Segment {} is unreadable: {error}",
                        segment.number
                    )),
                    other => read_error(&other),
                }
            })?;
        if index.truncated {
            truncated.push(segment.number);
        }
        entries = entries
            .saturating_add(index.entries.len())
            .saturating_add(index.tables.len());
        if entries > MAX_SET_INDEX_ENTRIES {
            return Err(OpenError::Failed("Recording index is too large".into()));
        }
        ordered &= index.ordered;
        if let Some((first, last)) = index.bounds {
            ordered &= first >= previous_last;
            previous_last = last;
        }
        frames += index.frames;
        bounds = match (bounds, index.bounds) {
            (None, b) | (b, None) => b,
            (Some((a, b)), Some((c, d))) => Some((a.min(c), b.max(d))),
        };
        files.push(index);
    }
    Ok(SetIndex {
        files,
        frames,
        bounds,
        truncated,
        ordered,
    })
}

/// Cancellable background open.
pub struct OpenJob {
    cancel: CancelToken,
    progress: Arc<Progress>,
    result: Arc<Mutex<Option<Result<OpenedRecording, OpenError>>>>,
    identity: Arc<Mutex<Option<crate::trace_bookmarks::RecordingKey>>>,
    /// Set by the worker after it has stored its outcome (see [`wait_finished`](Self::wait_finished)).
    finished: Arc<(Mutex<bool>, Condvar)>,
}

impl OpenJob {
    /// Starts indexing `path` on a worker thread.
    pub fn start(path: PathBuf) -> io::Result<Self> {
        Self::start_in(path, std::env::temp_dir())
    }

    /// Like [`start`](Self::start); imports are converted below `temp_parent`.
    pub(crate) fn start_in(path: PathBuf, temp_parent: PathBuf) -> io::Result<Self> {
        let cancel = CancelToken::new();
        let progress = Arc::new(Progress::default());
        let result = Arc::new(Mutex::new(None));
        let identity = Arc::new(Mutex::new(None));
        let worker_identity = Arc::clone(&identity);
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let (worker_cancel, worker_progress, slot, done) = (
            cancel.clone(),
            Arc::clone(&progress),
            Arc::clone(&result),
            Arc::clone(&finished),
        );
        thread::Builder::new()
            .name("recording-index".into())
            .spawn(move || {
                let path = whole_recording(path);
                // Imported logs retain session-local bookmarks.
                // Keep path metadata and canonicalization off the GUI thread.
                let key = identity_file(&path)
                    .and_then(|file| crate::trace_bookmarks::RecordingKey::of(&file).ok());
                let outcome =
                    open_recording_in(&path, &temp_parent, &worker_cancel, &worker_progress);
                if outcome.is_ok() {
                    *lock(&worker_identity) = key;
                }
                *lock(&slot) = Some(outcome);
                let (flag, signal) = &*done;
                *lock(flag) = true;
                signal.notify_all();
            })?;
        Ok(Self {
            cancel,
            progress,
            result,
            identity,
            finished,
        })
    }

    /// Bookmark identity published before a successful open result.
    pub(crate) fn identity(&self) -> Option<crate::trace_bookmarks::RecordingKey> {
        lock(&self.identity).clone()
    }

    /// Requests cancellation; the result then becomes `OpenError::Cancelled`.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Waits at most `timeout` until the worker has finished. A cancelled
    /// import has removed its temporary output by then. Returns `true` when
    /// the worker finished. Intended for the exit path only.
    #[must_use]
    pub fn wait_finished(&self, timeout: Duration) -> bool {
        let (flag, signal) = &*self.finished;
        let deadline = Instant::now() + timeout;
        let mut done = lock(flag);
        while !*done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            done = match signal.wait_timeout(done, remaining) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        true
    }

    /// Bytes indexed and total bytes.
    #[must_use]
    pub fn progress(&self) -> (u64, u64) {
        self.progress.get()
    }

    /// Current phase (scanning, converting or indexing).
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.progress.phase()
    }

    /// Takes the result once finished.
    pub fn take_result(&self) -> Option<Result<OpenedRecording, OpenError>> {
        lock(&self.result).take()
    }
}

impl Drop for OpenJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Playback state shown by the replay toolbar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerStatus {
    /// Engine state.
    pub state: ReplayState,
    /// Current speed.
    pub speed: Speed,
    /// Position relative to the first frame.
    pub position_ns: u64,
    /// Length of the recording on its own timeline.
    pub duration_ns: u64,
    /// Frames emitted since open.
    pub emitted: u64,
    /// Frames in the recording according to the index.
    pub total_frames: u64,
    /// Playback reached a truncated tail.
    pub truncated: bool,
    /// Recoverable invalid packets skipped.
    pub skipped_invalid: u64,
    /// Active playback range relative to the first frame (inclusive).
    pub range_ns: Option<(u64, u64)>,
    /// Whether looping is enabled.
    pub looping: bool,
    /// Completed loop wraps.
    pub loop_iterations: u64,
    /// Rejection of the most recent range or loop command; the previous
    /// range and loop setting stay active. Cleared by the next accepted one.
    pub range_error: Option<ReplayError>,
}

/// Readable message for a rejected range or loop command.
#[must_use]
pub fn range_error_text(error: ReplayError) -> String {
    match error {
        ReplayError::InvalidRange => {
            "Range rejected: start must be before end; previous range kept".into()
        }
        ReplayError::RangeOutOfBounds => {
            "Range rejected: outside the recording; previous range kept".into()
        }
        ReplayError::LoopNeedsBounds => {
            "Loop rejected: it needs a range or a recording with known bounds".into()
        }
        ReplayError::Source(error) => format!("Replay stopped: {error}"),
        other => format!("Replay error: {other:?}"),
    }
}

/// Generation of a replay window, never that of another recording.
fn next_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Frames before the position that are still to be read for the views.
#[derive(Clone, Copy, Debug)]
struct Lead {
    /// Frames before this time belong to it.
    end: u64,
    /// The position, where playback continues.
    position: u64,
    /// Everything but the signals already has these frames.
    signals_only: bool,
}

/// Why frames are delivered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Delivery {
    /// They are played. Only these reach triggers and scripts.
    Played,
    /// They come before the target of a jump.
    Lead,
    /// Only the signals need them again.
    Signals,
}

/// Deterministic replay controller: engine plus bounded Trace window.
///
/// All time is supplied by the caller; it performs no sleeping or thread
/// management and is therefore testable without a UI.
pub struct OfflinePlayer<S: FrameSource> {
    engine: ReplayEngine<S>,
    window: ReplayWindow,
    /// Recorded identities of the frames of a poll, see [`Self::poll`].
    recorded: Vec<RawEventId>,
    bus_events: BusEventSet,
    bus_event_correlations:
        Arc<HashMap<(RawEventId, ChannelId), canexus_core::time::correlation::CorrelatedTimestamp>>,
    probe: HistoryProbe<CanFrame>,
    page_epoch: u64,
    finder: Finder,
    /// The search that runs, see [`find`].
    finding: Option<find::Finding>,
    scratch: Vec<RecordedFrame>,
    first_ns: u64,
    duration_ns: u64,
    total_frames: u64,
    dirty: bool,
    error: Option<String>,
    range_error: Option<ReplayError>,
    signals: Option<SignalFeed>,
    /// Decoder of recorded XCP DAQ traffic (DEV-DEC-049); `None` without
    /// a usable decode context.
    xcp: Option<XcpReplayDecoder>,
    /// First-frame time origin of the open file; never moved by seek, range or loop.
    time_origins: crate::trace_format::TimeOrigins,
    /// Start time of an imported log; `None` uses the PCAPNG packet time.
    wall_hint: Option<ImportWall>,
    /// Time before the target of a jump that is read, [`LEAD_NS`].
    pub(crate) lead_ns: u64,
    lead: Option<Lead>,
    /// Time of the first frame the views were given since the last jump.
    shown_from: u64,
    /// Time of the last frame played since the last jump.
    played_to: Option<u64>,
    /// [`SignalFeed::missing_since`] of the samples delivered.
    delivered: Option<(u64, u64)>,
    /// Opt-in trigger evaluation of the replayed frames.
    triggers: Option<crate::replay_triggers::ReplayTriggers>,
    /// Opt-in scripts that receive the replayed frames.
    scripts: Option<crate::replay_scripts::ReplayScripts>,
    /// DBC message timing of the replayed frames (DEV-032).
    timing: crate::msg_timing::TimingCollector,
    /// Frames and rates per channel (REQ-CAN-013).
    channels: crate::bus_stats::ReplayStatistics,
    /// `timing` or `channels` changed since the last look.
    statistics_dirty: bool,
    /// J1939 multi-frame messages of the replayed frames (DEV-046).
    transfers: crate::j1939_transport::TransferCollector,
    /// Diagnostic exchanges for the same log.
    uds: crate::replay_uds::ReplayUds,
}

impl<S: FrameSource> OfflinePlayer<S> {
    /// Creates a paused player at the start of the recording.
    #[cfg(test)]
    pub fn new(source: S, total_frames: u64, batch: usize) -> Result<Self, String> {
        Self::with_wall_hint(source, total_frames, batch, None)
    }

    /// Like [`new`](Self::new) with the start time of an imported log, which
    /// gives the Absolute time mode its wall-clock mapping.
    pub(crate) fn with_wall_hint(
        mut source: S,
        total_frames: u64,
        batch: usize,
        wall_hint: Option<ImportWall>,
    ) -> Result<Self, String> {
        let (first_ns, duration_ns) = source
            .bounds()
            .map_or((0, 0), |(first, last)| (first, last.saturating_sub(first)));
        // Read the file's first frame once for the time origin, then rewind;
        // the engine positions itself before its first read, so a failed peek
        // only means the origin is recorded from the first frame emitted.
        let mut time_origins = crate::trace_format::TimeOrigins::default();
        if let Ok(Some(first)) = source.next_frame() {
            time_origins.record_first_with(&[first.observed], &mut |ts| {
                wall_clock_for(ts, first.timeline_ns, wall_hint)
            });
            let _ = source.seek_to_time(first_ns);
        }
        let transfers = crate::j1939_transport::TransferCollector::default();
        let uds = transfers.log().uds.clone();
        let engine = ReplayEngine::new(source, batch)
            .map_err(|error| format!("Cannot start replay: {error:?}"))?;
        Ok(Self {
            engine,
            window: ReplayWindow::new(WINDOW_FRAMES),
            recorded: Vec::new(),
            bus_events: BusEventSet::default(),
            bus_event_correlations: Arc::new(HashMap::new()),
            probe: HistoryProbe::new(),
            page_epoch: next_epoch(),
            finder: Finder::default(),
            finding: None,
            scratch: Vec::new(),
            first_ns,
            duration_ns,
            total_frames,
            dirty: true,
            error: None,
            range_error: None,
            signals: None,
            xcp: None,
            time_origins,
            wall_hint,
            lead_ns: LEAD_NS,
            lead: None,
            shown_from: first_ns,
            played_to: None,
            delivered: None,
            triggers: None,
            scripts: None,
            timing: crate::msg_timing::TimingCollector::default(),
            channels: crate::bus_stats::ReplayStatistics::default(),
            statistics_dirty: false,
            transfers,
            uds: crate::replay_uds::ReplayUds::new(&script_channels(None), uds),
        })
    }

    /// Times replayed frames against the DBC cycle times `request` carries.
    pub(crate) fn set_timing(&mut self, request: crate::msg_timing::TimingRequest) {
        self.timing = crate::msg_timing::TimingCollector::for_replay(request);
        self.timing.refresh();
        self.statistics_dirty = true;
    }

    /// Statistics when they changed since the last call (frames, seek, range
    /// or a new timing configuration); clears the flag.
    pub(crate) fn take_statistics(&mut self) -> Option<BusStatsSnapshot> {
        if self.timing.refresh() {
            self.statistics_dirty = true;
        }
        std::mem::take(&mut self.statistics_dirty)
            .then(|| self.channels.snapshot(self.timing.snapshot()))
    }

    /// Attaches trigger evaluation; it sees every emitted frame in replay
    /// order while its enable switch is on.
    pub(crate) fn set_triggers(&mut self, triggers: crate::replay_triggers::ReplayTriggers) {
        self.triggers = Some(triggers);
    }

    /// Attaches the script session; it sees every emitted frame in replay
    /// order while its enable switch is on.
    pub(crate) fn set_scripts(&mut self, scripts: crate::replay_scripts::ReplayScripts) {
        self.scripts = Some(scripts);
    }

    /// Tells the channels the recording has.
    pub(crate) fn set_channels(&mut self, channels: &[u32]) {
        let log = self.transfers.log().uds.clone();
        self.uds = crate::replay_uds::ReplayUds::new(channels, log);
    }

    /// Applies trigger panel commands and publishes the trigger status.
    fn pump_triggers(&mut self) {
        if let Some(triggers) = &mut self.triggers {
            triggers.pump(false);
        }
    }

    /// Installs the recording's XCP DAQ decode contexts (DEV-DEC-049). An
    /// invalid set replays no XCP measurement rather than guessing a layout.
    pub(crate) fn set_xcp_contexts(
        &mut self,
        contexts: Vec<XcpDaqDecodeContext>,
    ) -> Result<(), ContextError> {
        self.xcp = None;
        if !contexts.is_empty() {
            self.xcp = Some(XcpReplayDecoder::new(contexts)?);
        }
        Ok(())
    }

    /// Delivers every emitted frame to the signal decoder and clears its
    /// samples whenever the position jumps.
    pub fn set_signal_feed(&mut self, feed: Option<SignalFeed>) -> Result<(), String> {
        let bound = feed.map(|feed| feed.bind_replay()).transpose()?;
        if let Some(previous) = &self.signals {
            previous.retire();
        }
        self.signals = bound;
        Ok(())
    }

    /// Token that cancels reads and seeks of the underlying engine.
    #[must_use]
    pub fn cancel_token(&self) -> CancelToken {
        self.engine.cancel_token()
    }

    fn fail(&mut self, error: &ReplayError) {
        self.error = Some(match error {
            ReplayError::Source(error) => format!("Replay stopped: {error}"),
            other => format!("Replay error: {other:?}"),
        });
        self.dirty = true;
    }

    /// Starts or resumes playback; a finished replay restarts from the beginning.
    pub fn play(&mut self, now: Duration) {
        let end = self.bounds().1;
        if self.engine.state() == ReplayState::Finished
            || self.lead.is_some_and(|lead| lead.position >= end)
        {
            self.seek(now, 0);
        }
        if let Err(error) = self.engine.play(now) {
            self.fail(&error);
        }
        self.dirty = true;
    }

    /// Pauses at `now`.
    pub fn pause(&mut self, now: Duration) {
        self.engine.pause(now);
        self.dirty = true;
    }

    /// Pauses playback and rewinds to the current range start in one worker action.
    pub fn stop(&mut self, now: Duration) {
        if matches!(
            self.engine.state(),
            ReplayState::Cancelled | ReplayState::Failed
        ) {
            return;
        }
        let start = self
            .engine
            .range()
            .map_or(self.first_ns, |(start, _)| start);
        self.pause(now);
        self.seek(now, start.saturating_sub(self.first_ns));
    }

    /// Changes the playback speed without moving the position.
    pub fn set_speed(&mut self, now: Duration, speed: Speed) {
        if let Err(error) = self.engine.set_speed(now, speed) {
            self.fail(&error);
        }
        self.dirty = true;
    }

    /// Invalidates pending view requests before changing the replay window.
    fn clear_window(&mut self) {
        self.window.clear();
        self.probe.close();
        self.probe = HistoryProbe::new();
        self.page_epoch = next_epoch();
    }

    /// Discards decoded samples and statistics after a position jump.
    fn restart_measurements(&mut self) {
        self.restart_signals();
        self.timing.restart();
        self.channels.restart();
        self.statistics_dirty = true;
        self.transfers.restart();
        self.uds.restart();
    }

    fn restart_signals(&mut self) {
        if let Some(feed) = &self.signals {
            feed.reset();
            self.delivered = feed.missing_since();
        }
        if let Some(decoder) = &mut self.xcp {
            decoder.clear();
        }
    }

    /// The position moved to `target`: forgets what was shown and reads the
    /// time before it with the next polls. Triggers and scripts only get what
    /// is played afterwards.
    fn jumped(&mut self, now: Duration, target: u64) {
        self.clear_window();
        self.restart_measurements();
        if let Some(triggers) = &mut self.triggers {
            triggers.jumped();
        }
        if let Some(scripts) = &mut self.scripts {
            scripts.jumped();
        }
        self.played_to = None;
        let from = target.saturating_sub(self.lead_ns);
        self.read_from(now, from, target, target, false);
    }

    /// Reads the frames from `from` up to `end` with the next polls. Playback
    /// then continues at `position`.
    fn read_from(&mut self, now: Duration, from: u64, end: u64, position: u64, signals_only: bool) {
        let from = from.max(self.bounds().0).min(end);
        self.shown_from = from;
        self.lead = (from < end).then_some(Lead {
            end,
            position,
            signals_only,
        });
        if let Err(error) = self.engine.seek_from(now, from, position) {
            self.lead = None;
            self.fail(&error);
        }
        self.dirty = true;
    }

    /// Start and end of the range, or of the recording without one.
    fn bounds(&self) -> (u64, u64) {
        let end = self.first_ns.saturating_add(self.duration_ns);
        self.engine.range().unwrap_or((self.first_ns, end))
    }

    /// Delivers the frames again if signals were added or reset while the
    /// position stands still. During playback they get what is played.
    fn refresh_signals(&mut self, now: Duration) {
        let Some(feed) = &self.signals else { return };
        let missing = feed.missing_since();
        if missing == self.delivered {
            return;
        }
        let still = matches!(
            self.engine.state(),
            ReplayState::Paused | ReplayState::Finished
        );
        if missing.is_none() || (!still && self.lead.is_none()) {
            self.delivered = missing;
            return;
        }
        if let Some(lead) = self.lead.filter(|lead| !lead.signals_only) {
            // The other views did not get all frames yet either.
            self.clear_window();
            self.restart_measurements();
            let from = lead.position.saturating_sub(self.lead_ns);
            self.read_from(now, from, lead.end, lead.position, false);
            return;
        }
        let (end, position) = match self.lead {
            Some(lead) => (lead.end, lead.position),
            None => {
                let position = self.engine.position(now);
                let played = self.played_to.map(|last| last.saturating_add(1));
                (played.unwrap_or(position), position)
            }
        };
        self.restart_signals();
        let from = self.shown_from.max(position.saturating_sub(REREAD_NS));
        self.read_from(now, from, end, position, true);
    }

    /// Jumps to `relative_ns` after the first frame, but not out of the range.
    pub fn seek(&mut self, now: Duration, relative_ns: u64) {
        let (start, end) = self.bounds();
        let target = self.first_ns.saturating_add(relative_ns);
        self.jumped(now, target.clamp(start, end));
    }

    /// Restricts playback to `range` (nanoseconds relative to the first
    /// frame) or clears it with `None`. A rejected range keeps the previous
    /// one and is reported through [`PlayerStatus::range_error`].
    pub fn set_range(&mut self, now: Duration, range: Option<(u64, u64)>) {
        let first = self.first_ns;
        let absolute =
            range.map(|(start, end)| (first.saturating_add(start), first.saturating_add(end)));
        match self.engine.set_range(now, absolute) {
            Ok(()) => {
                self.range_error = None;
                // The position may have snapped into the new range.
                let target = self.engine.position(now);
                self.jumped(now, target);
            }
            Err(ReplayError::Source(error)) => self.fail(&ReplayError::Source(error)),
            Err(error) => self.range_error = Some(error),
        }
        self.dirty = true;
    }

    /// Enables or disables looping; a rejection keeps the previous setting.
    pub fn set_loop(&mut self, now: Duration, enabled: bool) {
        match self.engine.set_loop(now, enabled) {
            Ok(()) => self.range_error = None,
            Err(error) => self.range_error = Some(error),
        }
        self.dirty = true;
    }

    /// Emits the frames due at `now` into the window (bounded work).
    ///
    /// Returns how long to wait until the next frame is due, if known.
    pub fn poll(&mut self, now: Duration) -> Option<Duration> {
        self.scratch.clear();
        if self.lead.is_none() && self.find(now) {
            return Some(Duration::ZERO);
        }
        self.refresh_signals(now);
        if let Some(lead) = self.lead {
            return self.read_lead(now, lead);
        }
        if let Some(scripts) = &mut self.scripts {
            if let Err(error) = scripts.sync(self.signals.as_ref(), self.first_ns) {
                self.error = Some(error);
                self.dirty = true;
            }
            if !scripts.ready(Instant::now()) {
                return Some(SCRIPT_WAIT);
            }
        }
        let next = match self.engine.poll(now, &mut self.scratch) {
            Ok(status) => status.next_due_in,
            Err(error) => {
                self.fail(&error);
                None
            }
        };
        let mut gaps = self.engine.last_poll_gaps().to_vec();
        // A loop wrap moves the timeline back like a seek: every pass starts
        // again for the views. Triggers and scripts still get the end of the
        // last pass with its measured values.
        if let Some(wrap) = self.engine.last_poll_wrap() {
            let wrap = wrap.min(self.scratch.len());
            let next = self.scratch.split_off(wrap);
            let later = gaps.split_off(gaps.partition_point(|&gap| gap < wrap));
            self.deliver(&gaps, Delivery::Played);
            self.scratch = next;
            gaps = later.into_iter().map(|gap| gap - wrap).collect();
            self.clear_window();
            self.restart_measurements();
            self.shown_from = self.bounds().0;
            self.played_to = None;
        }
        if let Some(last) = self.scratch.last() {
            self.played_to = Some(last.timeline_ns);
        }
        self.deliver(&gaps, Delivery::Played);
        if self.engine.state() == ReplayState::Finished {
            if let Some(triggers) = &mut self.triggers {
                triggers.finish();
            }
            if let Some(scripts) = &mut self.scripts {
                scripts.finish();
            }
        }
        // Rates fall to zero on a silent bus. While due frames still wait, the
        // position is ahead of them and says nothing about silence.
        if next.is_some_and(|due| !due.is_zero()) {
            let position = Duration::from_nanos(self.engine.position(now));
            self.statistics_dirty |= self.channels.advance(position);
        }
        next
    }

    /// Reads the next frames before the position.
    fn read_lead(&mut self, now: Duration, lead: Lead) -> Option<Duration> {
        let read = self
            .engine
            .advance(now, lead.end, lead.position, &mut self.scratch);
        match read {
            Ok(false) => {}
            Ok(true) => {
                self.lead = None;
                self.dirty = true;
            }
            Err(error) => {
                self.lead = None;
                self.fail(&error);
            }
        }
        let delivery = if lead.signals_only {
            Delivery::Signals
        } else {
            Delivery::Lead
        };
        let gaps = self.engine.last_poll_gaps().to_vec();
        self.deliver(&gaps, delivery);
        Some(Duration::ZERO)
    }

    /// Hands the frames just read, of one pass, to all that use them. Frames
    /// are missing before each index in `gaps`.
    fn deliver(&mut self, gaps: &[usize], delivery: Delivery) {
        let played = delivery == Delivery::Played;
        if self.scratch.is_empty() {
            return;
        }
        self.dirty = true;
        if let Some(triggers) = &mut self.triggers {
            triggers.prepare(played);
        }
        if let Some(scripts) = &mut self.scripts {
            scripts.prepare(played);
        }
        if let Some(feed) = &self.signals {
            let first = self.first_ns;
            // Computed signals expect the XCP values before their frames.
            if let Some(decoder) = &mut self.xcp {
                let mut gaps = gaps.iter().copied().peekable();
                for (index, frame) in self.scratch.iter().enumerate() {
                    if gaps.next_if_eq(&index).is_some() {
                        decoder.note_gap();
                    }
                    let original = frame.original_provenance.map(|original| Original {
                        id: original.id,
                        channel: original.channel,
                    });
                    let time = frame.timeline_ns.saturating_sub(first);
                    decoder.offer(&frame.observed, original, time);
                }
                for (batch, timeline) in decoder.take_batches() {
                    if let Some(scripts) = self.scripts.as_ref().filter(|_| played) {
                        scripts.values(&batch);
                    }
                    feed.submit_xcp_timeline(batch, timeline);
                }
            }
            let mut gaps = gaps.iter().copied().peekable();
            feed.submit_timeline_with_gaps(self.scratch.iter().enumerate().map(
                |(index, frame)| {
                    let time = frame.timeline_ns.saturating_sub(first);
                    (frame.observed, time, gaps.next_if_eq(&index).is_some())
                },
            ));
        }
        if let Some(triggers) = self.triggers.as_mut().filter(|_| played) {
            triggers.feed(&self.scratch);
        }
        if let Some(scripts) = self.scripts.as_mut().filter(|_| played) {
            scripts.feed(&self.scratch, gaps);
        }
        if delivery == Delivery::Signals {
            self.scratch.clear();
            return;
        }
        // A configuration offered since the last batch applies first.
        self.timing.refresh();
        for frame in &self.scratch {
            self.channels
                .observe(&frame.observed, Duration::from_nanos(frame.timeline_ns));
        }
        // From here on the frames have the numbers that the views show. The
        // timing still tells the sources of a joined file apart.
        self.recorded.clear();
        let recorded = self.scratch.iter().map(|frame| frame.observed.id);
        self.recorded.extend(recorded);
        self.window.extend(&mut self.scratch);
        // No period or message may span a record the reader skipped.
        let mut gaps = gaps.iter().copied().peekable();
        for (index, (frame, &id)) in self.scratch.iter().zip(&self.recorded).enumerate() {
            if gaps.next_if_eq(&index).is_some() {
                self.timing.note_gap();
                self.transfers.note_gap();
                self.uds.note_gap();
                self.window.note_gap(frame.observed.id.sequence);
            }
            let recorded = Observed {
                id,
                ..frame.observed
            };
            self.timing.observe_as([(&recorded, frame.observed.id)]);
            self.transfers
                .observe(std::slice::from_ref(&frame.observed));
            self.uds.observe(&frame.observed, frame.timeline_ns);
        }
        self.statistics_dirty = true;
        for frame in &self.scratch {
            // Only adds clocks not seen before; existing origins stay.
            let hint = self.wall_hint;
            self.time_origins
                .record_first_with(&[frame.observed], &mut |ts| {
                    wall_clock_for(ts, frame.timeline_ns, hint)
                });
        }
        self.scratch.clear();
    }

    /// Playback status at `now`.
    #[must_use]
    pub fn status(&self, now: Duration) -> PlayerStatus {
        PlayerStatus {
            state: match self.engine.state() {
                // A search reads up to the end of the file.
                ReplayState::Finished if self.finding.is_some() => ReplayState::Paused,
                state => state,
            },
            speed: self.engine.speed(),
            position_ns: self
                .engine
                .position(now)
                .saturating_sub(self.first_ns)
                .min(self.duration_ns),
            duration_ns: self.duration_ns,
            emitted: self.engine.emitted(),
            total_frames: self.total_frames,
            truncated: self.engine.truncated(),
            skipped_invalid: self.engine.skipped_invalid(),
            range_ns: self.engine.range().map(|(start, end)| {
                (
                    start.saturating_sub(self.first_ns),
                    end.saturating_sub(self.first_ns),
                )
            }),
            looping: self.engine.looping(),
            loop_iterations: self.engine.loop_iterations(),
            range_error: self.range_error,
        }
    }

    /// Frames currently retained for paging.
    #[cfg(test)]
    #[must_use]
    pub fn window_len(&self) -> usize {
        self.window.len()
    }

    /// True when the window or status changed since the last snapshot.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn page(&self, anchor: SequenceAnchor) -> Arc<[Observed<CanFrame>]> {
        let rows = self.window.history().sequence_page(anchor, ROW_LIMIT);
        rows.map_or_else(
            |_| Arc::default(),
            |rows| rows.into_iter().copied().collect(),
        )
    }

    /// Serves pages and queries of the views, on the replay worker even when
    /// paused.
    fn serve(&self) {
        self.probe.serve(self.window.history());
        self.probe.serve_pages(self.window.history());
    }

    /// Builds the display snapshot for the requested pages and clears the
    /// dirty flag. The `Snapshot` is the live Trace's own type.
    pub fn snapshot(&mut self, anchors: PageRequests) -> Snapshot {
        self.dirty = false;
        let rows = self.page(anchors[0]);
        let comparison_rows = if anchors[0] == anchors[1] {
            Arc::clone(&rows)
        } else {
            self.page(anchors[1])
        };
        Snapshot {
            rows,
            comparison_rows,
            anchors,
            retained: self.window.len(),
            admitted: self.window.admitted(),
            oldest: self.window.history().oldest().map(|id| id.sequence),
            newest: self.window.history().newest().map(|id| id.sequence),
            accepted: self.window.admitted(),
            epoch: self.page_epoch,
            probe: Some(self.probe.clone()),
            replay: Some(self.finder.clone()),
            error: self.error.clone(),
            time_origins: self.time_origins.clone(),
            original_provenance: self.window.provenances().clone(),
            replay_order: self.window.order(),
            bus_event_correlations: Arc::clone(&self.bus_event_correlations),
            bus_events: self.bus_events.clone(),
            transfers: self.transfers.log().clone(),
            ..Snapshot::default()
        }
    }
}

impl<S: FrameSource> Drop for OfflinePlayer<S> {
    fn drop(&mut self) {
        self.probe.close();
    }
}

enum Command {
    Play,
    Pause,
    Stop,
    Speed(Speed),
    Seek(u64),
    Range(Option<(u64, u64)>),
    Loop(bool),
    Close,
}

/// A running offline replay worker.
pub struct OfflineSession {
    commands: mpsc::Sender<Command>,
    /// The trigger panel's link to the replay trigger host.
    triggers: crate::capture::TriggerLink,
    /// "Evaluate triggers during replay" (off by default).
    triggers_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// The session scripts bind to while they run with the replay.
    scripts: crate::replay_scripts::ReplayLive,
    /// "Run scripts during replay" (off by default).
    scripts_enabled: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancelToken,
    output: Arc<Mutex<Snapshot>>,
    pages: Arc<Mutex<PageRequests>>,
    status: Arc<Mutex<PlayerStatus>>,
    /// DBC message timing configuration (DEV-032).
    timing: crate::msg_timing::TimingRequest,
    /// Published statistics of the replayed frames.
    statistics: Arc<Mutex<BusStatsSnapshot>>,
    label: String,
    metadata: SourceMetadata,
    warnings: Vec<String>,
    worker: Option<thread::JoinHandle<()>>,
    signal_feed: Option<SignalFeed>,
    finder: Finder,
}

impl OfflineSession {
    /// Starts the replay worker for an opened recording (initially paused).
    #[cfg(test)]
    pub fn start(opened: OpenedRecording) -> Result<Self, String> {
        Self::start_with_signals(opened, None)
    }

    /// Like [`start`](Self::start), also delivering replayed frames to the
    /// signal decoder.
    pub fn start_with_signals(
        opened: OpenedRecording,
        signals: Option<SignalFeed>,
    ) -> Result<Self, String> {
        let OpenedRecording {
            source,
            frames,
            label,
            metadata,
            mut warnings,
            bus_events,
            bus_event_correlations,
            xcp_contexts,
        } = opened;
        let wall_hint = source.wall_hint();
        let mut bus = crate::replay_bus::ReplayBus::new(
            &bus_events,
            &bus_event_correlations,
            matches!(source, RecordingSource::Mdf4(_)),
        );
        let mut player = OfflinePlayer::with_wall_hint(source, frames, POLL_BATCH, wall_hint)?;
        bus.set_span(player.first_ns, player.first_ns + player.duration_ns);
        player.bus_events = bus_events;
        player.bus_event_correlations = bus_event_correlations;
        if let Err(error) = player.set_xcp_contexts(xcp_contexts) {
            warnings.push(format!(
                "XCP DAQ decode context rejected ({error:?}); XCP measurements are not replayed"
            ));
        }
        player.set_signal_feed(signals)?;
        let signal_feed = player.signals.clone();
        let (mut replay_triggers, triggers, triggers_enabled) =
            crate::replay_triggers::ReplayTriggers::new();
        replay_triggers.set_bus(bus.clone());
        replay_triggers.set_signals(signal_feed.as_ref(), player.first_ns);
        player.set_triggers(replay_triggers);
        let (mut replay_scripts, scripts, scripts_enabled) =
            crate::replay_scripts::ReplayScripts::new(script_channels(metadata.channels.as_ref()));
        replay_scripts.set_bus(bus);
        player.set_scripts(replay_scripts);
        player.set_channels(&script_channels(metadata.channels.as_ref()));
        let timing = crate::msg_timing::TimingRequest::default();
        player.set_timing(timing.clone());
        let statistics = Arc::new(Mutex::new(BusStatsSnapshot::default()));
        let worker_statistics = Arc::clone(&statistics);
        let cancel = player.cancel_token();
        let finder = player.finder.clone();
        let output = Arc::new(Mutex::new(Snapshot::default()));
        let pages = Arc::new(Mutex::new(PageRequests::default()));
        let status = Arc::new(Mutex::new(player.status(Duration::ZERO)));
        let (commands, receiver) = mpsc::channel();
        let (worker_output, worker_pages, worker_status) =
            (Arc::clone(&output), Arc::clone(&pages), Arc::clone(&status));
        let worker = thread::Builder::new()
            .name("offline-replay".into())
            .spawn(move || {
                run_worker(
                    &mut player,
                    &receiver,
                    &worker_output,
                    &worker_pages,
                    &worker_status,
                    &worker_statistics,
                );
            })
            .map_err(|error| format!("Cannot start replay worker: {error}"))?;
        Ok(Self {
            commands,
            triggers,
            triggers_enabled,
            scripts,
            scripts_enabled,
            cancel,
            output,
            pages,
            status,
            timing,
            statistics,
            label,
            metadata,
            warnings,
            worker: Some(worker),
            signal_feed,
            finder,
        })
    }

    /// Closes the session and waits up to `timeout` for the worker to exit, so
    /// that a temporary import directory is removed before the process ends.
    /// Dropping alone never waits.
    pub fn shutdown(mut self, timeout: Duration) {
        let worker = self.worker.take();
        drop(self);
        if let Some(worker) = worker {
            let deadline = Instant::now() + timeout;
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }

    /// Publishes the DBC set and timeout choice for replay message timing;
    /// only a change starts new monitors. Cheap per frame.
    pub fn configure_message_timing(
        &self,
        dbc: &[crate::dbc_library::DbcSlot],
        choice: crate::msg_timing::TimeoutChoice,
    ) {
        self.timing.offer(dbc, choice);
    }

    /// Latest statistics of the replayed frames.
    #[must_use]
    pub fn statistics(&self) -> BusStatsSnapshot {
        lock(&self.statistics).clone()
    }

    /// Display name of the recording.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Source metadata published at open time; no filesystem access.
    pub(crate) fn metadata(&self) -> &SourceMetadata {
        &self.metadata
    }

    /// Last error reported by the replay worker.
    pub(crate) fn failure(&self) -> Option<String> {
        lock(&self.output).error.clone()
    }

    /// Completeness warnings from opening.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Latest published Trace snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.output).clone()
    }

    /// True once after a search moved the replay to a match.
    pub(crate) fn take_moved(&self) -> bool {
        self.finder.take_moved()
    }

    /// Page requests written by the Trace panels.
    #[must_use]
    pub fn pages(&self) -> &Arc<Mutex<PageRequests>> {
        &self.pages
    }

    /// Latest playback status.
    #[must_use]
    pub fn status(&self) -> PlayerStatus {
        *lock(&self.status)
    }

    /// The trigger panel's link to this replay's trigger host.
    pub(crate) fn trigger_link(&self) -> crate::capture::TriggerLink {
        self.triggers.clone()
    }

    /// Turns trigger evaluation of the replayed frames on or off.
    pub(crate) fn set_triggers_enabled(&self, enabled: bool) {
        self.triggers_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
    }

    /// Turns scripts on the replayed frames on or off. Returns the session
    /// they bind to, once the worker started it.
    pub(crate) fn scripts(&self, enabled: bool) -> Option<crate::service_link::LiveService> {
        self.scripts_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
        lock(&self.scripts).clone().filter(|_| enabled)
    }

    /// Starts or resumes playback.
    pub fn play(&self) {
        let _ = self.commands.send(Command::Play);
    }

    /// Pauses playback.
    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }

    /// Pauses and rewinds to the active range start without closing the source.
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    /// Changes speed.
    pub fn set_speed(&self, speed: Speed) {
        let _ = self.commands.send(Command::Speed(speed));
    }

    /// Seeks `relative_ns` after the first frame.
    pub fn seek(&self, relative_ns: u64) {
        let _ = self.commands.send(Command::Seek(relative_ns));
    }

    /// Restricts playback to `(start, end)` nanoseconds after the first
    /// frame, or clears the range with `None`. Never blocks; a rejection is
    /// reported through [`PlayerStatus::range_error`].
    pub fn set_range(&self, range: Option<(u64, u64)>) {
        let _ = self.commands.send(Command::Range(range));
    }

    /// Enables or disables looping over the active range or recording.
    pub fn set_loop(&self, enabled: bool) {
        let _ = self.commands.send(Command::Loop(enabled));
    }
}

impl Drop for OfflineSession {
    /// Cancels outstanding reads and detaches the worker without waiting.
    fn drop(&mut self) {
        if let Some(feed) = &self.signal_feed {
            feed.retire();
        }
        self.cancel.cancel();
        let _ = self.commands.send(Command::Close);
    }
}

/// Channels scripts can use: those of the recording, or the first eight if
/// its format does not list them.
fn script_channels(channels: Option<&SourceChannels>) -> Vec<u32> {
    let Some(channels) = channels.filter(|channels| channels.count > 0) else {
        return (0..CHANNEL_PREVIEW as u32).collect();
    };
    let mut numbers: Vec<_> = channels
        .preview
        .iter()
        .map(|(_, channel)| channel.get())
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

fn run_worker<S: FrameSource>(
    player: &mut OfflinePlayer<S>,
    commands: &mpsc::Receiver<Command>,
    output: &Mutex<Snapshot>,
    pages: &Mutex<PageRequests>,
    status: &Mutex<PlayerStatus>,
    statistics: &Mutex<BusStatsSnapshot>,
) {
    let origin = Instant::now();
    let mut last_publish = None::<Instant>;
    let mut last_anchors = None::<PageRequests>;
    let mut wait = IDLE_TICK;
    loop {
        match commands.recv_timeout(wait) {
            Ok(Command::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(command) => {
                let now = origin.elapsed();
                apply(player, command, now);
                while let Ok(command) = commands.try_recv() {
                    if matches!(command, Command::Close) {
                        return;
                    }
                    apply(player, command, now);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let now = origin.elapsed();
        let next_due = player.poll(now);
        player.pump_triggers();
        let current = player.status(now);
        *lock(status) = current;
        let anchors = *lock(pages);
        let publish_due = last_publish.is_none_or(|at| at.elapsed() >= PUBLISH_INTERVAL);
        if publish_due && (player.is_dirty() || last_anchors != Some(anchors)) {
            *lock(output) = player.snapshot(anchors);
            last_anchors = Some(anchors);
            last_publish = Some(Instant::now());
        }
        if publish_due {
            if let Some(current) = player.take_statistics() {
                *lock(statistics) = current;
            }
        }
        player.serve();
        wait = match (current.state, next_due) {
            _ if player.lead.is_some() || player.finding.is_some() => Duration::from_millis(1),
            (ReplayState::Playing, Some(due)) if due.is_zero() => Duration::from_millis(1),
            (ReplayState::Playing, Some(due)) => due.min(TICK),
            (ReplayState::Playing, None) => TICK,
            _ => IDLE_TICK,
        };
        if player.is_dirty() {
            wait = wait.min(PUBLISH_INTERVAL);
        }
    }
}

fn apply<S: FrameSource>(player: &mut OfflinePlayer<S>, command: Command, now: Duration) {
    if !matches!(command, Command::Speed(_)) {
        player.end_find(now);
    }
    match command {
        Command::Play => player.play(now),
        Command::Pause => player.pause(now),
        Command::Stop => player.stop(now),
        Command::Speed(speed) => player.set_speed(now, speed),
        Command::Seek(relative_ns) => player.seek(now, relative_ns),
        Command::Range(range) => player.set_range(now, range),
        Command::Loop(enabled) => player.set_loop(now, enabled),
        Command::Close => {}
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::recording_fixtures::{first_segment, frame, record, STEP_NS};
    use std::time::Instant;

    #[test]
    fn recorded_bus_history_preserves_original_event_and_honours_cancel() {
        use canexus_core::{
            can::bus_event::{CanBusEvent, CanErrorKind},
            event::{EventDirection, RawEventId},
            ingest::BatchBudget,
            recording::bus_events::BusEventRecorder,
            time::{
                ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality,
                TimestampResolution,
            },
        };
        let dir = tempfile::tempdir().unwrap();
        let recorder = BusEventRecorder::start(dir.path(), &BatchBudget::new(1_048_576)).unwrap();
        let event = Observed {
            id: RawEventId {
                source: SourceId::new(9),
                sequence: 17,
            },
            channel: ChannelId::new(2),
            timestamp: EventTimestamp::new(
                1234,
                ClockDomainId::new(8),
                TimestampResolution::new(1000, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanBusEvent::ErrorFrame {
                kind: CanErrorKind::Stuff,
            },
        };
        assert!(recorder.try_submit(event));
        assert_eq!(recorder.finish(Duration::from_secs(5)).unwrap(), 1);
        let path = dir.path().join(BUS_EVENT_FILE);
        let cancel = CancelToken::new();
        let events = read_bus_history(&path, &cancel).unwrap();
        assert_eq!(&*events.events, &[event]);
        assert_eq!(events.evicted, 0);
        cancel.cancel();
        assert!(matches!(
            read_bus_history(&path, &cancel),
            Err(OpenError::Cancelled)
        ));
    }

    pub(super) fn open(path: &Path) -> Result<OpenedRecording, OpenError> {
        open_recording(path, &CancelToken::new(), &Arc::new(Progress::default()))
    }

    pub(super) fn player(opened: OpenedRecording) -> OfflinePlayer<RecordingSource> {
        OfflinePlayer::new(opened.source, opened.frames, POLL_BATCH).unwrap()
    }

    /// Plays at maximum speed until the engine finishes; bounded loop.
    fn drain(player: &mut OfflinePlayer<RecordingSource>) {
        player.set_speed(Duration::ZERO, Speed::Unbounded);
        player.play(Duration::ZERO);
        for _ in 0..10_000 {
            player.poll(Duration::ZERO);
            if player.status(Duration::ZERO).state == ReplayState::Finished {
                return;
            }
        }
        panic!("replay did not finish");
    }

    #[test]
    fn rolled_set_reopens_with_identical_frames_order_and_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 100, 2048);
        assert!(fs::read_dir(&set).unwrap().count() > 3, "several segments");
        let opened = open(&set).unwrap();
        assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
        assert_eq!(opened.frames, 100);
        let mut player = player(opened);
        drain(&mut player);
        let rows = player.snapshot(PageRequests::default()).rows;
        let expected: Vec<_> = (0..100).map(frame).collect();
        assert_eq!(&rows[..], &expected[..]);
        let status = player.status(Duration::ZERO);
        assert_eq!(status.emitted, 100);
        assert!(!status.truncated);
    }

    #[test]
    fn replayed_frames_are_timed_against_dbc_cycle_times_and_seek_restarts() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcSlot},
            msg_timing::{TimeoutChoice, TimingRequest},
        };
        // Fixture frame i carries ID 0x100 + i % 256 on channel i % 2 at
        // i ms, so 0x100 repeats every 256 ms on channel 0.
        let dbc = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\
                   BO_ 256 Ticker: 3 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" Vector__XXX\n\
                   BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 65535;\n\
                   BA_DEF_DEF_ \"GenMsgCycleTime\" 0;\n\
                   BA_ \"GenMsgCycleTime\" BO_ 256 250;\n";
        let slot = DbcSlot {
            entry: Arc::new(
                import_text(
                    canexus_core::dbc::DbcSourceId::new(1),
                    "ticker".into(),
                    None,
                    dbc,
                    false,
                )
                .unwrap(),
            ),
            scope: ChannelScope::Channel(0),
            enabled: true,
        };
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 600, 1 << 20);
        let mut player = player(open(&set).unwrap());
        let request = TimingRequest::default();
        player.set_timing(request.clone());
        // Unconfigured until the panel offers a DBC set.
        let empty = player.take_statistics().unwrap().timing;
        assert!(empty.replay && !empty.configured);
        request.offer(std::slice::from_ref(&slot), TimeoutChoice::Cycles150);
        drain(&mut player);
        let timing = player.take_statistics().unwrap().timing;
        assert!(timing.replay && timing.configured);
        let ticker = |rows: &[crate::msg_timing::TimingRow]| {
            let mut rows = rows.iter().filter(|row| row.expected.is_some());
            let row = rows.next().unwrap().clone();
            assert!(rows.next().is_none());
            row
        };
        let row = ticker(&timing.rows);
        assert_eq!((row.channel, &*row.name), (0, "Ticker"));
        assert_eq!(row.observations, 3, "frames 0, 256 and 512");
        let periods = row.periods.unwrap();
        assert!((periods.mean_ns - 256e6).abs() < 1.0);
        assert!((row.mean_error_ns(crate::msg_timing::Period::Start).unwrap() - 6e6).abs() < 1.0);
        // The newest channel-0 frame (598 ms) is 86 ms after the last 0x100,
        // within 1.5 x 250 ms.
        assert_eq!(
            row.state,
            canexus_core::statistics::message_timing::TimeoutState::WithinLimit
        );
        assert!(player.take_statistics().is_none(), "unchanged");
        player.lead_ns = 0;
        player.seek(Duration::ZERO, 300 * STEP_NS);
        assert!(
            player.take_statistics().unwrap().timing.rows.is_empty(),
            "seek restarts"
        );
        drain(&mut player);
        let after = player.take_statistics().unwrap().timing;
        let after = ticker(&after.rows);
        assert_eq!(after.observations, 1, "only frame 512 after 300 ms");
        assert!(after.periods.is_none());
    }

    /// REQ-CAN-013 for a recording: 500 frames per second on each of two
    /// channels, with a silent second in the middle.
    #[test]
    fn replayed_frames_are_counted_per_channel_in_the_time_of_the_recording() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames: Vec<_> = (0..1_000).map(frame).collect();
        frames.extend((2_000..3_000).map(frame));
        let set = crate::recording_fixtures::record_frames(dir.path(), &frames, 1 << 20);
        for speed in [Speed::REAL_TIME, Speed::new(10_000).unwrap()] {
            let factor = if speed == Speed::REAL_TIME { 1 } else { 10 };
            let mut player = player(open(&set).unwrap());
            assert!(player
                .take_statistics()
                .is_none_or(|s| s.channels.is_empty()));
            player.set_speed(Duration::ZERO, speed);
            player.play(Duration::ZERO);
            // Polls every millisecond up to `end`, in recorded milliseconds.
            let mut at = 0;
            let mut run = |player: &mut OfflinePlayer<RecordingSource>, end: u64| {
                while at < end {
                    at += factor;
                    player.poll(Duration::from_micros(at * 1_000 / factor));
                }
                let stats = player.take_statistics().unwrap();
                assert!(stats.replay && !stats.live);
                stats.channels
            };
            let shown = run(&mut player, 990);
            assert_eq!(shown.len(), 2);
            for channel in &shown {
                assert!((channel.rx_fps - 500.0).abs() < 12.0, "{}", channel.rx_fps);
                assert!((490..=500).contains(&channel.rx_total));
                assert_eq!(channel.tx_total, 0);
            }
            let silent = run(&mut player, 1_990);
            assert!(silent.iter().all(|c| c.rx_fps == 0.0 && c.rx_total == 500));
            let shown = run(&mut player, 2_900);
            assert!(shown.iter().all(|c| (c.rx_fps - 500.0).abs() < 12.0));

            // Pausing keeps the numbers, a jump starts them anew.
            player.pause(Duration::from_secs(9));
            player.poll(Duration::from_secs(60));
            assert!(player.take_statistics().is_none(), "nothing changed");
            player.seek(Duration::from_secs(60), 0);
            assert!(player.take_statistics().unwrap().channels.is_empty());
        }

        // Without a limit, late frames are not taken for silence.
        let mut player = player(open(&set).unwrap());
        drain(&mut player);
        let shown = player.take_statistics().unwrap().channels;
        assert!(shown.iter().all(|c| c.rx_total == 1_000));
        assert!(shown.iter().all(|c| (c.rx_fps - 500.0).abs() < 12.0));
    }

    #[test]
    fn a_replay_finds_diagnostic_exchanges() {
        use crate::trace_query::tests::whole_messages;

        struct Frames(Vec<Observed<CanFrame>>, usize);
        impl FrameSource for Frames {
            fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
                let Some(&observed) = self.0.get(self.1) else {
                    return Ok(None);
                };
                self.1 += 1;
                Ok(Some(RecordedFrame {
                    observed,
                    original_provenance: None,
                    timeline_ns: observed.id.sequence * STEP_NS,
                    offset: observed.id.sequence,
                }))
            }
            fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
                self.1 = timeline_ns.div_ceil(STEP_NS) as usize;
                Ok(())
            }
            fn bounds(&self) -> Option<(u64, u64)> {
                Some((0, (self.0.len() as u64 - 1) * STEP_NS))
            }
        }

        let events = whole_messages::events();
        let mut player = OfflinePlayer::new(Frames(events.clone(), 0), 4, 32).unwrap();
        player.set_speed(Duration::ZERO, Speed::Unbounded);
        player.play(Duration::ZERO);
        player.poll(Duration::ZERO);
        let log = player.transfers.log().uds.clone();
        let found = |sequence: usize| {
            let exchange = log.exchange(&events[sequence])?;
            let frames = exchange.frames.iter().map(|id| id.sequence);
            Some((frames.collect::<Vec<_>>(), exchange.value.clone()))
        };
        assert_eq!(found(8), Some((vec![4, 5, 7, 8], None)));
        let version = Some("Software version · A".to_owned());
        assert_eq!(found(10), Some((vec![9, 10], version)));
        assert_eq!(found(3), None);

        // After a jump only what the views show again counts.
        player.lead_ns = 0;
        player.seek(Duration::ZERO, 9 * STEP_NS);
        assert_eq!(found(10), None);
        player.poll(Duration::ZERO);
        assert_eq!(found(10).unwrap().0, [9, 10]);
        assert_eq!(found(8), None);
    }

    #[test]
    fn replay_timing_never_spans_a_skipped_record() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcSlot},
            msg_timing::{TimeoutChoice, TimingRequest},
        };
        use canexus_core::recording::reader::ReadErrorKind;

        /// Frames 0x100 on channel 0 every 256 ms; the record at 512 ms is
        /// unreadable and skipped by the engine.
        struct Gappy {
            next: usize,
        }
        const TICKS: [u64; 5] = [0, 256, 512, 768, 1024];
        impl FrameSource for Gappy {
            fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
                let Some(&tick) = TICKS.get(self.next) else {
                    return Ok(None);
                };
                self.next += 1;
                if tick == 512 {
                    return Err(ReadError {
                        offset: tick,
                        kind: ReadErrorKind::InvalidPacket("corrupt"),
                    });
                }
                let mut observed = frame(tick);
                if tick == 1024 {
                    // The views give a repeated number a new one.
                    observed.id.sequence = 0;
                }
                Ok(Some(RecordedFrame {
                    observed,
                    original_provenance: (tick == 0).then_some(
                        canexus_core::recording::mdf4::provenance::OriginalProvenance {
                            id: canexus_core::event::RawEventId {
                                source: SourceId::new(77),
                                sequence: 900,
                            },
                            channel: ChannelId::new(4),
                            timestamp: canexus_core::time::EventTimestamp::new(
                                1234,
                                canexus_core::time::ClockDomainId::new(88),
                                canexus_core::time::TimestampResolution::new(125, 2).unwrap(),
                                canexus_core::time::TimestampOrigin::Hardware,
                                canexus_core::time::TimestampQuality::Estimated,
                            ),
                            reference: canexus_core::time::correlation::ClockEpoch {
                                domain: canexus_core::time::ClockDomainId::new(89),
                                generation: 1,
                            },
                            reference_bounds_ns: (10, 24),
                        },
                    ),
                    timeline_ns: tick * STEP_NS,
                    offset: tick,
                }))
            }
            fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
                self.next = TICKS.partition_point(|tick| tick * STEP_NS < timeline_ns);
                Ok(())
            }
            fn bounds(&self) -> Option<(u64, u64)> {
                Some((0, 1024 * STEP_NS))
            }
        }

        let dbc = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\
                   BO_ 256 Ticker: 3 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" Vector__XXX\n\
                   BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 65535;\n\
                   BA_DEF_DEF_ \"GenMsgCycleTime\" 0;\n\
                   BA_ \"GenMsgCycleTime\" BO_ 256 250;\n";
        let slot = DbcSlot {
            entry: Arc::new(
                import_text(
                    canexus_core::dbc::DbcSourceId::new(1),
                    "ticker".into(),
                    None,
                    dbc,
                    false,
                )
                .unwrap(),
            ),
            scope: ChannelScope::Channel(0),
            enabled: true,
        };
        let mut player = OfflinePlayer::new(Gappy { next: 0 }, 4, POLL_BATCH).unwrap();
        let request = TimingRequest::default();
        player.set_timing(request.clone());
        request.offer(std::slice::from_ref(&slot), TimeoutChoice::Cycles150);
        player.set_speed(Duration::ZERO, Speed::Unbounded);
        player.play(Duration::ZERO);
        for _ in 0..100 {
            player.poll(Duration::ZERO);
            if player.status(Duration::ZERO).state == ReplayState::Finished {
                break;
            }
        }
        let status = player.status(Duration::ZERO);
        assert_eq!(status.state, ReplayState::Finished);
        assert_eq!(status.skipped_invalid, 1);
        let snapshot = player.snapshot(Default::default());
        let first = snapshot.rows.first().unwrap();
        let provenance = snapshot
            .original_provenance
            .get(&(first.id, first.channel))
            .unwrap();
        assert_eq!(provenance.id.source, SourceId::new(77));
        assert_eq!(provenance.id.sequence, 900);
        assert_eq!(provenance.timestamp.ticks, 1234);
        assert_eq!(provenance.reference_bounds_ns, (10, 24));
        let timing = player.take_statistics().unwrap().timing;
        assert_eq!(timing.loss_fences, 1, "one fence for the skipped record");
        let row = &timing.rows[0];
        assert_eq!(row.observations, 4);
        assert_eq!(row.discontinuities, 1);
        let after = snapshot.rows[2].id.sequence;
        let gaps = snapshot.replay_order.gaps.iter().copied();
        assert_eq!(gaps.collect::<Vec<_>>(), [after]);
        assert!(snapshot.replay_order.renumbered);
        let last = snapshot.rows.last().unwrap().id;
        assert_ne!(last.sequence, 0);
        assert_eq!(row.newest, Some(last), "as shown in the Trace");
        let periods = row.periods.unwrap();
        assert_eq!(periods.count, 2, "0->256 and 768->1024, not 256->768");
        assert!((periods.mean_ns - 256e6).abs() < 1.0);
        player.seek(Duration::ZERO, 0);
        let empty = player.snapshot(Default::default());
        assert!(empty
            .original_provenance
            .get(&(first.id, first.channel))
            .is_none());
        assert!(empty.replay_order.gaps.is_empty());
    }

    #[test]
    fn replayed_frames_fire_triggers_only_when_enabled_and_seek_restarts() {
        use canexus_core::trigger::{
            Condition, FrameCondition, IdMatch, TriggerAction, TriggerBuilder, TriggerId,
        };
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 20, 1 << 20);
        let mut player = player(open(&set).unwrap());
        let (triggers, link, enabled) = crate::replay_triggers::ReplayTriggers::new();
        player.set_triggers(triggers);
        let config = TriggerBuilder::new(
            TriggerId(1),
            Condition::frame(FrameCondition::any().with_id(IdMatch::exact(
                canexus_core::can::CanId::standard(0x105).unwrap(),
            ))),
        )
        .action(TriggerAction::bookmark("0x105"))
        .build();
        link.send(crate::trigger_host::TriggerCommand::Add {
            config,
            enabled: true,
        })
        .unwrap();
        player.pump_triggers();
        drain(&mut player);
        player.pump_triggers();
        assert!(link.status().bookmarks.is_empty(), "off by default");
        enabled.store(true, std::sync::atomic::Ordering::Release);
        player.seek(Duration::ZERO, 0);
        drain(&mut player);
        if let Some(triggers) = &mut player.triggers {
            triggers.pump(true);
        }
        let status = link.status();
        assert_eq!(status.bookmarks.len(), 1);
        assert_eq!(status.bookmarks[0].sequence, Some(5));
        assert_eq!(status.engine.time_regressions, 0);

        // The frames before the target of a jump are only shown.
        player.pause(Duration::ZERO);
        player.seek(Duration::ZERO, 10 * STEP_NS);
        player.poll(Duration::ZERO);
        assert_eq!(player.window_len(), 10);
        drain(&mut player);
        if let Some(triggers) = &mut player.triggers {
            triggers.pump(true);
        }
        assert_eq!(link.status().bookmarks.len(), 1);
    }

    #[test]
    fn measured_values_fire_the_triggers_of_a_replay_the_same_at_every_speed() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcLibrary},
            recording_fixtures::record_frames,
            signal_store::{FeedOrigin, SeriesMeta, SignalHub},
        };
        use canexus_core::{
            can::{CanFrame, CanFrameFlags, CanId},
            trigger::{
                Condition, FrameCondition, IdMatch, RearmPolicy, SignalTest, TriggerAction,
                TriggerBuilder, TriggerId, ValueCondition,
            },
        };
        // One message every millisecond that counts them.
        let id = CanId::standard(0x100).unwrap();
        let frames: Vec<_> = (0..200)
            .map(|i| {
                let mut event = frame(i);
                event.channel = ChannelId::new(0);
                event.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 1, &[i as u8]).unwrap();
                event
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let set = record_frames(dir.path(), &frames, 1 << 20);
        let mut player = player(open(&set).unwrap());
        let dbc = "BO_ 256 M: 1 X\n SG_ V : 0|8@1+ (1,0) [0|255] \"\" X\n";
        let mut library = DbcLibrary::default();
        let entry = import_text(library.allocate_id(), "t".into(), None, dbc, false).unwrap();
        library.add(entry, ChannelScope::All).unwrap();
        let hub = SignalHub::with_capacity(1024).unwrap();
        hub.set_active_origin(FeedOrigin::Replay);
        let slots = library.snapshot();
        let message = slots[0].entry.message(id).unwrap();
        let signal = &message.message.signals[0];
        let meta = SeriesMeta::new(slots[0].entry.id.get(), id, &message.message, signal);
        // No display shows the signal.
        hub.with_state(|state| state.set_dbc(Arc::clone(&slots)));
        let feed = hub.feed(FeedOrigin::Replay);
        player.set_signal_feed(Some(feed)).unwrap();

        let (mut triggers, link, enabled) = crate::replay_triggers::ReplayTriggers::new();
        triggers.set_signals(player.signals.as_ref(), player.first_ns);
        player.set_triggers(triggers);
        enabled.store(true, std::sync::atomic::Ordering::Release);
        // The message 60 comes after the value 50 and before the value 100.
        let rising = |value| ValueCondition::new(meta.clone(), SignalTest::Rising(value)).unwrap();
        for (id, value) in [(1, 50.0), (2, 100.0)] {
            link.send(crate::trigger_host::TriggerCommand::Add {
                config: TriggerBuilder::new(TriggerId(id), Condition::value(rising(value)))
                    .rearm(RearmPolicy::Every)
                    .action(TriggerAction::bookmark("Value"))
                    .build(),
                enabled: true,
            })
            .unwrap();
        }
        link.send(crate::trigger_host::TriggerCommand::Add {
            config: TriggerBuilder::new(
                TriggerId(3),
                Condition::frame(
                    FrameCondition::any()
                        .with_id(IdMatch::exact(id))
                        .with_data(canexus_core::trigger::DataMatch::new(&[60], &[0xFF]).unwrap()),
                ),
            )
            .rearm(RearmPolicy::Every)
            .action(TriggerAction::bookmark("Frame"))
            .build(),
            enabled: true,
        })
        .unwrap();
        player.pump_triggers();

        let mut passes = 0;
        let mut fired = |player: &mut OfflinePlayer<RecordingSource>| {
            player.triggers.as_mut().unwrap().pump(true);
            let bookmarks = link.status().bookmarks.clone();
            let new: Vec<_> = bookmarks.iter().skip(passes).map(|b| b.sequence).collect();
            passes = bookmarks.len();
            new
        };
        let expected = [Some(50), Some(60), Some(100)];
        drain(&mut player);
        assert_eq!(fired(&mut player), expected);
        // Again in real time, a few frames per step.
        player.seek(Duration::ZERO, 0);
        player.set_speed(Duration::ZERO, Speed::Milli(1_000));
        player.play(Duration::ZERO);
        for ms in (0..=210).step_by(7) {
            player.poll(Duration::from_millis(ms));
        }
        assert_eq!(fired(&mut player), expected);
        // The values before a jump target are only shown: nothing rises.
        player.seek(Duration::ZERO, 80 * STEP_NS);
        drain(&mut player);
        assert_eq!(fired(&mut player), [Some(100)]);
        player.seek(Duration::ZERO, 120 * STEP_NS);
        drain(&mut player);
        assert_eq!(fired(&mut player), []);
        // Several passes of a loop in few steps: none loses its end.
        player.seek(Duration::ZERO, 0);
        player.set_loop(Duration::ZERO, true);
        player.play(Duration::ZERO);
        while player.status(Duration::ZERO).loop_iterations < 4 {
            player.poll(Duration::ZERO);
        }
        let passes = fired(&mut player);
        assert!(passes.len() >= 4 * expected.len());
        for (index, sequence) in passes.into_iter().enumerate() {
            assert_eq!(sequence, expected[index % expected.len()]);
        }
        assert_eq!(link.status().values_lost, 0);
    }

    #[test]
    fn recorded_bus_errors_fire_the_triggers_of_a_replay() {
        use canexus_core::{
            can::bus_event::{CanBusEvent, CanBusState, CanErrorKind},
            ingest::BatchBudget,
            recording::bus_events::BusEventRecorder,
            trigger::{
                BusCondition, BusEventMatch, Condition, TriggerAction, TriggerBuilder, TriggerId,
            },
        };
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 20, 1 << 20);
        let recorder = BusEventRecorder::start(&set, &BatchBudget::new(1_048_576)).unwrap();
        let error = CanBusEvent::ErrorFrame {
            kind: CanErrorKind::Ack,
        };
        let bus_off = CanBusEvent::StateChange {
            state: CanBusState::BusOff,
            tec: 0,
            rec: 0,
        };
        // Bus-off comes after the last frame at 19 ms.
        for (sequence, (at, value)) in [(4, error), (12, error), (25, bus_off)]
            .into_iter()
            .enumerate()
        {
            assert!(recorder.try_submit(Observed {
                id: canexus_core::event::RawEventId {
                    source: SourceId::new(1),
                    sequence: sequence as u64,
                },
                channel: frame(0).channel,
                timestamp: frame(at).timestamp,
                direction: frame(0).direction,
                value,
            }));
        }
        recorder.finish(Duration::from_secs(5)).unwrap();
        let session = OfflineSession::start(open(&set).unwrap()).unwrap();
        session.set_triggers_enabled(true);
        let link = session.triggers.clone();
        for (id, event) in [
            (1, BusEventMatch::ErrorFrame),
            (2, BusEventMatch::State(CanBusState::BusOff)),
        ] {
            let condition = Condition::Bus(BusCondition::new(event));
            link.send(crate::trigger_host::TriggerCommand::Add {
                config: TriggerBuilder::new(TriggerId(id), condition)
                    .action(TriggerAction::bookmark("bus"))
                    .build(),
                enabled: true,
            })
            .unwrap();
        }
        let wait = |fires: [u64; 2]| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let status = link.status();
                let seen: Vec<_> = status.rows.iter().map(|row| row.stats.fires).collect();
                if seen == fires {
                    return;
                }
                assert!(Instant::now() < deadline, "{seen:?} instead of {fires:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait([0, 0]);
        session.set_speed(Speed::Unbounded);
        session.play();
        wait([2, 1]);
        // Only what comes after the new position. Without the pause the jump
        // plays on at once, and `play` starts again if that already ended.
        session.pause();
        session.seek(8_000_000);
        session.play();
        wait([1, 1]);
        // The end of a range is not the end of the recording.
        session.pause();
        session.set_range(Some((0, 15_000_000)));
        session.seek(0);
        session.play();
        wait([2, 0]);
    }

    #[test]
    fn single_file_opens_and_reports_progress() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 20, 1 << 20);
        let file = first_segment(&set);
        let progress = Arc::new(Progress::default());
        let opened = open_recording(&file, &CancelToken::new(), &progress).unwrap();
        let (done, total) = progress.get();
        assert_eq!(done, total);
        assert!(total > 0);
        assert_eq!(opened.frames, 20);
        assert!(opened.warnings.is_empty());
        let mut player = player(opened);
        drain(&mut player);
        assert_eq!(player.window_len(), 20);
    }

    #[test]
    fn missing_marker_and_segments_are_reported_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 100, 2048);
        fs::remove_file(set.join("recording.complete")).unwrap();
        let warnings = open(&set).unwrap().warnings;
        assert!(warnings.iter().any(|w| w.contains("completion marker")));
        let mut segments: Vec<_> = fs::read_dir(&set)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "pcapng"))
            .collect();
        segments.sort();
        fs::remove_file(&segments[1]).unwrap();
        let opened = open(&set).unwrap();
        assert!(opened
            .warnings
            .iter()
            .any(|w| w.contains("Missing segment")));
        assert!(opened.frames > 0 && opened.frames < 100);
    }

    #[test]
    fn truncated_file_shows_partial_data_and_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 40, 1 << 20);
        let file = first_segment(&set);
        let bytes = fs::read(&file).unwrap();
        let cut = dir.path().join("cut.pcapng");
        fs::write(&cut, &bytes[..bytes.len() - 25]).unwrap();
        let opened = open(&cut).unwrap();
        assert!(opened.warnings.iter().any(|w| w.contains("truncated")));
        assert!(opened.frames > 0 && opened.frames < 40);
        let shown = opened.frames;
        let mut player = player(opened);
        drain(&mut player);
        assert_eq!(player.window_len() as u64, shown);
        assert!(player.status(Duration::ZERO).truncated);
    }

    #[test]
    fn bad_input_fails_explicitly_and_cancel_is_honoured() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            open(&dir.path().join("absent")),
            Err(OpenError::Failed(_))
        ));
        let junk = dir.path().join("junk.pcapng");
        fs::write(&junk, b"definitely not a capture file").unwrap();
        assert!(matches!(open(&junk), Err(OpenError::Failed(_))));
        let set = record(dir.path(), 20, 2048);
        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(
            open_recording(&set, &cancel, &Arc::new(Progress::default())).err(),
            Some(OpenError::Cancelled)
        );
    }

    #[test]
    fn paging_and_window_stay_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let count = (WINDOW_FRAMES + 1808) as u64;
        let set = record(dir.path(), count, 1 << 20);
        let mut player = player(open(&set).unwrap());
        drain(&mut player);
        // The oldest frames leave in the groups in which they were read.
        let retained = player.window_len();
        assert!(retained <= WINDOW_FRAMES && retained > WINDOW_FRAMES - POLL_BATCH);
        let latest = player.snapshot(PageRequests::default());
        assert_eq!(latest.rows.len(), ROW_LIMIT);
        assert_eq!(latest.retained, retained);
        assert_eq!(latest.newest, Some(count - 1));
        assert_eq!(latest.oldest, Some(count - retained as u64));
        let first = latest.rows[0].id.sequence;
        let older = player.snapshot([SequenceAnchor::Before(first); 2]);
        assert_eq!(older.rows.len(), ROW_LIMIT);
        assert_eq!(older.rows.last().unwrap().id.sequence, first - 1);
        let oldest = latest.oldest.unwrap();
        let start = player.snapshot([SequenceAnchor::AtOrAfter(oldest); 2]);
        assert_eq!(start.rows.len(), ROW_LIMIT);
        assert_eq!(start.rows[0].id.sequence, oldest);
        let before_oldest = player.snapshot([SequenceAnchor::Before(oldest); 2]);
        assert!(before_oldest.rows.is_empty());
        let mixed = player.snapshot([SequenceAnchor::Latest, SequenceAnchor::Before(first)]);
        assert!(!Arc::ptr_eq(&mixed.rows, &mixed.comparison_rows));
        assert!(!player.is_dirty());
    }

    #[test]
    fn replay_controller_state_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 100, 4096);
        let mut player = player(open(&set).unwrap());
        let ms = Duration::from_millis;
        assert_eq!(player.status(ms(0)).state, ReplayState::Paused);
        assert_eq!(player.status(ms(0)).duration_ns, 99 * STEP_NS);
        // Paused: nothing is emitted even as time passes.
        player.poll(ms(50));
        assert_eq!(player.window_len(), 0);
        player.play(ms(100));
        assert_eq!(player.status(ms(100)).state, ReplayState::Playing);
        player.poll(ms(105));
        assert_eq!(player.window_len(), 6, "frames 0..=5 are due at +5 ms");
        // Pause freezes position and emission.
        player.pause(ms(105));
        let frozen = player.status(ms(105)).position_ns;
        player.poll(ms(500));
        assert_eq!(player.window_len(), 6);
        assert_eq!(player.status(ms(900)).position_ns, frozen);
        assert_eq!(player.status(ms(900)).state, ReplayState::Paused);
        // Speed changes rate, not position.
        player.set_speed(ms(900), Speed::new(10_000).unwrap());
        assert_eq!(player.status(ms(900)).position_ns, frozen);
        player.play(ms(900));
        player.poll(ms(902));
        assert_eq!(
            player.window_len(),
            6 + 20,
            "10x: 2 ms covers 20 ms of data"
        );
        // Seek clears the window, keeps the intent, reads what was before and
        // resumes at the target.
        player.lead_ns = 20 * STEP_NS;
        player.seek(ms(902), 60 * STEP_NS);
        assert_eq!(player.window_len(), 0);
        assert_eq!(player.status(ms(902)).state, ReplayState::Playing);
        player.poll(ms(903));
        assert_eq!(player.status(ms(903)).position_ns, 60 * STEP_NS);
        let sequences = |player: &mut OfflinePlayer<RecordingSource>| {
            let rows = player.snapshot(PageRequests::default()).rows;
            rows.iter().map(|row| row.id.sequence).collect::<Vec<_>>()
        };
        assert_eq!(sequences(&mut player), (40..60).collect::<Vec<_>>());
        player.poll(ms(904));
        assert_eq!(sequences(&mut player), (40..=70).collect::<Vec<_>>());
        // Seek beyond the end finishes; Play restarts from the beginning.
        player.seek(ms(910), u64::MAX);
        player.poll(ms(911));
        assert_eq!(player.status(ms(911)).state, ReplayState::Finished);
        player.play(ms(912));
        player.poll(ms(912));
        assert_eq!(player.status(ms(912)).state, ReplayState::Playing);
        assert_eq!(
            player.snapshot(PageRequests::default()).rows[0].id.sequence,
            0
        );
    }

    #[test]
    fn a_jump_shows_the_time_before_it_in_every_state() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 2_000, 1 << 20);
        let mut player = player(open(&set).unwrap());
        let now = Duration::ZERO;
        let settle = |player: &mut OfflinePlayer<RecordingSource>| {
            for _ in 0..10 {
                player.poll(now);
            }
            let rows = player.snapshot(PageRequests::default()).rows;
            let ends = [rows.first(), rows.last()];
            (
                player.window_len(),
                ends.map(|row| row.map(|row| row.id.sequence)),
            )
        };
        // Paused, over several polls.
        player.seek(now, 1_500 * STEP_NS);
        player.poll(now);
        assert_eq!(player.window_len(), POLL_BATCH);
        assert_eq!(player.status(now).position_ns, 1_500 * STEP_NS);
        assert_eq!(settle(&mut player), (1_500, [Some(0), Some(1_499)]));
        assert_eq!(player.status(now).state, ReplayState::Paused);
        // To the end, which then counts as played.
        player.seek(now, u64::MAX);
        assert_eq!(settle(&mut player), (2_000, [Some(0), Some(1_999)]));
        assert_eq!(player.status(now).state, ReplayState::Finished);
        // A range is not left; its start has nothing before it.
        player.set_range(now, Some((100 * STEP_NS, 300 * STEP_NS)));
        assert_eq!(settle(&mut player), (201, [Some(100), Some(300)]));
        player.seek(now, 200 * STEP_NS);
        assert_eq!(settle(&mut player), (100, [Some(100), Some(199)]));
        player.stop(now);
        assert_eq!(settle(&mut player), (0, [None, None]));
        // Another jump replaces an unfinished one.
        player.set_range(now, None);
        player.seek(now, 1_900 * STEP_NS);
        player.poll(now);
        player.seek(now, 10 * STEP_NS);
        assert_eq!(settle(&mut player), (10, [Some(0), Some(9)]));
        // The statistics have the time before too.
        let statistics = player.take_statistics().unwrap();
        let frames = statistics.channels.iter().map(|c| c.rx_total + c.tx_total);
        assert_eq!(frames.sum::<u64>(), 10);
    }

    #[test]
    fn replay_stop_rewinds_the_active_range_and_invalidates_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 100, 4096);
        let mut player = player(open(&set).unwrap());
        let ms = Duration::from_millis;
        player.set_range(ms(0), Some((10 * STEP_NS, 80 * STEP_NS)));
        player.play(ms(0));
        player.poll(ms(20));
        assert!(player.window_len() > 0);
        let previous_epoch = player.snapshot(PageRequests::default()).epoch;
        apply(&mut player, Command::Stop, ms(20));
        let status = player.status(ms(20));
        assert_eq!(status.state, ReplayState::Paused);
        assert_eq!(status.position_ns, 10 * STEP_NS);
        assert_eq!(status.range_ns, Some((10 * STEP_NS, 80 * STEP_NS)));
        assert_eq!(player.window_len(), 0);
        assert_ne!(
            player.snapshot(PageRequests::default()).epoch,
            previous_epoch
        );
        player.poll(ms(100));
        assert_eq!(player.window_len(), 0);
        player.play(ms(100));
        player.poll(ms(100));
        assert_eq!(
            player.snapshot(PageRequests::default()).rows[0].id.sequence,
            10
        );
    }

    #[test]
    fn job_to_session_path_plays_after_the_job_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 30, 2048);
        let single = dir.path().join("single.pcapng");
        std::fs::copy(first_segment(&set), &single).unwrap();
        for path in [set.clone(), single] {
            let job = OpenJob::start(path.clone()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let opened = loop {
                if let Some(result) = job.take_result() {
                    break result.unwrap();
                }
                assert!(Instant::now() < deadline, "index job timed out");
                thread::sleep(Duration::from_millis(5));
            };
            // A set is recognized by its first segment.
            let file = if path == set {
                first_segment(&set)
            } else {
                path.clone()
            };
            let key = crate::trace_bookmarks::RecordingKey::of(&file).unwrap();
            assert_eq!(job.identity(), Some(key));
            // The UI drops the job (which cancels its token) before replaying.
            drop(job);
            assert_eq!(opened.metadata.path, path);
            assert!(opened.metadata.index_points > 0);
            assert!(opened.metadata.data_bytes > 0);
            assert!(opened.metadata.channels.as_ref().unwrap().count > 0);
            let expected = opened.frames as usize;
            let session = OfflineSession::start(opened).unwrap();
            assert_eq!(session.metadata().path, path);
            session.set_speed(Speed::Unbounded);
            session.play();
            while session.snapshot().rows.len() != expected {
                assert!(Instant::now() < deadline, "no frames emitted");
                assert_ne!(session.status().state, ReplayState::Failed);
                thread::sleep(Duration::from_millis(5));
            }
            assert!(session.snapshot().error.is_none());
        }
    }

    #[test]
    fn replay_signal_times_stay_recording_relative_across_a_seek() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcLibrary},
            signal_store::{FeedOrigin, SeriesMeta, SignalHub},
        };
        use canexus_core::can::CanId;
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 200, 4096);
        let mut player = player(open(&set).unwrap());
        // Frame i has ID 0x100 + i and first payload byte i; frame 100 is
        // the first one after the seek and sits on channel 0.
        let dbc = "BO_ 356 M: 3 X\n SG_ V : 0|8@1+ (1,0) [0|255] \"\" X\n";
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "t".into(), None, dbc, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let hub = SignalHub::with_capacity(64).unwrap();
        hub.set_active_origin(FeedOrigin::Replay);
        let slots = library.snapshot();
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&slots));
            let can_id = CanId::standard(356).unwrap();
            let message = slots[0].entry.message(can_id).unwrap();
            state
                .select(SeriesMeta::new(
                    id.get(),
                    can_id,
                    &message.message,
                    &message.message.signals[0],
                ))
                .unwrap();
        });
        player
            .set_signal_feed(Some(hub.feed(FeedOrigin::Replay)))
            .unwrap();
        player.seek(Duration::ZERO, 100 * STEP_NS);
        drain(&mut player);
        let deadline = Instant::now() + Duration::from_secs(10);
        let first = loop {
            let first = hub.with_state(|state| {
                state
                    .series()
                    .first()
                    .and_then(|series| series.samples().front().copied())
            });
            if let Some(first) = first {
                break first;
            }
            assert!(Instant::now() < deadline, "no decoded sample");
            thread::sleep(Duration::from_millis(5));
        };
        // 100 ms into the recording, not 0 s after the reset.
        assert_eq!(first.t, 0.1);
        assert_eq!(first.value(), 100.0);
    }

    #[test]
    fn a_signal_added_while_paused_shows_what_was_played() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcLibrary},
            signal_store::{FeedOrigin, SeriesMeta, SignalHub},
        };
        use canexus_core::can::CanId;
        // Message 0x100 comes every 256 ms, 0x101 one millisecond later.
        let dir = tempfile::tempdir().unwrap();
        let mut player = player(open(&record(dir.path(), 2_000, 1 << 20)).unwrap());
        let dbc = "BO_ 256 A: 3 X\n SG_ V : 0|8@1+ (1,0) [0|255] \"\" X\n\n\
                   BO_ 257 B: 3 X\n SG_ W : 0|8@1+ (1,0) [0|255] \"\" X\n";
        let mut library = DbcLibrary::default();
        let dbc_id = library.allocate_id();
        let entry = import_text(dbc_id, "t".into(), None, dbc, false).unwrap();
        library.add(entry, ChannelScope::All).unwrap();
        let slots = library.snapshot();
        let hub = SignalHub::with_capacity(64).unwrap();
        hub.with_state(|state| state.set_dbc(Arc::clone(&slots)));
        let select = |id: u16| {
            let id = CanId::standard(id).unwrap();
            let message = &slots[0].entry.message(id).unwrap().message;
            let meta = SeriesMeta::new(dbc_id.get(), id, message, &message.signals[0]);
            hub.with_state(|state| state.select(meta)).unwrap();
        };
        let feed = hub.feed(FeedOrigin::Replay);
        player.set_signal_feed(Some(feed)).unwrap();
        // Sample times in ms per signal, once everything read is decoded.
        let times = |player: &mut OfflinePlayer<RecordingSource>, now| {
            for _ in 0..10 {
                player.poll(now);
            }
            assert!(player.lead.is_none());
            let feed = player.signals.as_ref().unwrap();
            assert!(feed.drain(Duration::from_secs(10)));
            let mut found: Vec<Vec<u64>> = hub.with_state(|state| {
                let series = state.series().iter();
                series
                    .map(|series| {
                        let samples = series.samples().iter();
                        samples.map(|s| (s.t * 1e3).round() as u64).collect()
                    })
                    .collect()
            });
            found.sort();
            found
        };
        let sequences = |player: &mut OfflinePlayer<RecordingSource>| {
            let rows = player.snapshot(PageRequests::default()).rows;
            (rows[0].id.sequence, rows.last().unwrap().id.sequence)
        };
        let ms = Duration::from_millis;

        // The jump of an opened recording comes before the store follows it.
        select(0x100);
        player.lead_ns = 1_000 * STEP_NS;
        player.seek(ms(0), 1_500 * STEP_NS);
        player.poll(ms(0));
        hub.set_active_origin(FeedOrigin::Replay);
        let first = [512, 768, 1_024, 1_280];
        let counts = |player: &mut OfflinePlayer<RecordingSource>| {
            let admitted = player.snapshot(PageRequests::default()).admitted;
            (player.status(Duration::ZERO).emitted, admitted)
        };
        assert_eq!(times(&mut player, ms(0)), [first]);
        assert_eq!(player.window_len(), 1_000);
        // Added while paused: the Trace keeps its rows.
        let epoch = player.page_epoch;
        select(0x101);
        assert_eq!(times(&mut player, ms(0)), [first, first.map(|t| t + 1)]);
        assert_eq!(player.page_epoch, epoch);
        assert_eq!(counts(&mut player), (0, POLL_BATCH as u64 + 1_000));
        assert_eq!(sequences(&mut player), (500, 1_499));
        assert_eq!(player.status(ms(0)).position_ns, 1_500 * STEP_NS);

        // After playing on, both the time before and the played part count.
        player.play(ms(10));
        player.poll(ms(110));
        player.pause(ms(110));
        assert_eq!(sequences(&mut player), (500, 1_600));
        let played = [512, 768, 1_024, 1_280, 1_536];
        hub.with_state(|state| {
            let key = state.selection()[1].key.clone();
            state.deselect(&key);
        });
        assert_eq!(times(&mut player, ms(120)), [played]);
        select(0x101);
        let both = [played, played.map(|t| t + 1)];
        assert_eq!(times(&mut player, ms(120)), both);
        // Playback continues with the next frame, once.
        player.play(ms(130));
        player.poll(ms(135));
        assert_eq!(sequences(&mut player), (500, 1_605));
        assert_eq!(player.window_len(), 1_106);
        assert_eq!(counts(&mut player), (106, POLL_BATCH as u64 + 1_106));
        // While playing nothing is read again.
        hub.with_state(|state| {
            let key = state.selection()[1].key.clone();
            state.deselect(&key);
        });
        select(0x101);
        player.poll(ms(140));
        assert!(player.lead.is_none());
        player.pause(ms(140));
        assert_eq!(times(&mut player, ms(150)), [played]);
    }

    #[test]
    fn recorded_raw_xcp_daq_traffic_replays_typed_measurements() {
        use crate::{
            recording_fixtures::record_frames,
            signal_store::{FeedOrigin, SignalHub},
        };
        use canexus_core::{
            can::{CanFrameFlags, CanId},
            event::EventDirection,
        };
        // DEV-DEC-049: raw frames only, decoded on replay with the saved
        // DAQ context. Sequence 0 is the START response; 1.. are DTOs of
        // ODT PID 4 (u16 little endian, 0.5 x + 10) on slave 0x601.
        let mut frames: Vec<_> = (0..20).map(frame).collect();
        for (sequence, event) in frames.iter_mut().enumerate() {
            let data = if sequence == 0 {
                vec![0xff, 4]
            } else {
                vec![4, sequence as u8 * 2, 0]
            };
            event.channel = ChannelId::new(1);
            event.direction = EventDirection::Rx;
            event.value = CanFrame::new(
                CanId::standard(0x601).unwrap(),
                CanFrameFlags::CLASSIC,
                data.len() as u8,
                &data,
            )
            .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let set = record_frames(dir.path(), &frames, 1 << 20);
        let context = crate::recording_fixtures::xcp_context(0);
        canexus_core::measurement::xcp_replay::ContextLog::new(&set)
            .sync(&[Arc::new(context)])
            .unwrap();
        let opened = open(&set).unwrap();
        assert_eq!(opened.xcp_contexts.len(), 1, "{:?}", opened.warnings);
        let contexts = opened.xcp_contexts.clone();
        let mut player = player(opened);
        player.set_xcp_contexts(contexts).unwrap();
        let hub = SignalHub::with_capacity(64).unwrap();
        hub.set_active_origin(FeedOrigin::Replay);
        player
            .set_signal_feed(Some(hub.feed(FeedOrigin::Replay)))
            .unwrap();
        drain(&mut player);
        let deadline = Instant::now() + Duration::from_secs(10);
        let catalog = loop {
            let catalog = hub.with_state(|state| state.xcp_catalog());
            if !catalog.is_empty() {
                break catalog;
            }
            assert!(Instant::now() < deadline, "no XCP catalog announced");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].unit, "rpm");
        hub.with_state(|state| state.select(catalog[0].clone()))
            .unwrap();
        // Replay from the start with the object bound.
        player.seek(Duration::ZERO, 0);
        drain(&mut player);
        let samples = loop {
            let samples: Vec<_> = hub.with_state(|state| {
                state
                    .series()
                    .first()
                    .map(|series| series.samples().iter().copied().collect())
                    .unwrap_or_default()
            });
            if samples.len() == 19 {
                break samples;
            }
            assert!(Instant::now() < deadline, "{} XCP samples", samples.len());
            thread::sleep(Duration::from_millis(5));
        };
        // DTO n carries raw 2n: physical n + 10, at n ms on the recording timeline.
        assert_eq!(samples[0].value(), 11.0);
        assert_eq!(samples[0].t, 0.001);
        assert_eq!(samples[18].value(), 29.0);
        assert_eq!(samples[18].t, 0.019);
    }

    /// Every pass of a loop must decode again: DBC signals and both XCP
    /// acquisitions of the recording.
    #[test]
    fn loop_playback_decodes_every_pass_of_a_multi_acquisition_recording() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcLibrary},
            recording_fixtures::{record_frames, xcp_context},
            signal_store::{FeedOrigin, SeriesMeta, SignalHub},
        };
        use canexus_core::{
            can::{CanFrameFlags, CanId},
            event::EventDirection,
        };
        // Two acquisitions of one ECU signal: START responses at 0 and 10.
        // All other frames are DTOs, except the DBC message at 5 and 15.
        let mut frames: Vec<_> = (0..20).map(frame).collect();
        for (sequence, event) in frames.iter_mut().enumerate() {
            let (id, data) = match sequence {
                0 | 10 => (0x601, vec![0xff, 4]),
                5 | 15 => (0x100, vec![sequence as u8]),
                _ => (0x601, vec![4, sequence as u8 * 2, 0]),
            };
            event.channel = ChannelId::new(1);
            event.direction = EventDirection::Rx;
            event.value = CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                data.len() as u8,
                &data,
            )
            .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut player = player(open(&record_frames(dir.path(), &frames, 1 << 20)).unwrap());
        player
            .set_xcp_contexts(vec![xcp_context(0), xcp_context(10)])
            .unwrap();
        let hub = SignalHub::with_capacity(64).unwrap();
        hub.set_active_origin(FeedOrigin::Replay);
        player
            .set_signal_feed(Some(hub.feed(FeedOrigin::Replay)))
            .unwrap();
        let dbc = "BO_ 256 M: 1 X\n SG_ V : 0|8@1+ (1,0) [0|255] \"\" X\n";
        let mut library = DbcLibrary::default();
        let dbc_id = library.allocate_id();
        library
            .add(
                import_text(dbc_id, "t".into(), None, dbc, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let slots = library.snapshot();
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&slots));
            let id = CanId::standard(0x100).unwrap();
            let message = &slots[0].entry.message(id).unwrap().message;
            let meta = SeriesMeta::new(dbc_id.get(), id, message, &message.signals[0]);
            state.select(meta).unwrap();
        });
        // Sample times in ms per series, once the decoder has caught up.
        let times = |expected: &[&[u64]]| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut found: Vec<Vec<u64>> = hub.with_state(|state| {
                    state
                        .series()
                        .iter()
                        .map(|series| {
                            let samples = series.samples();
                            samples.iter().map(|s| (s.t * 1e3).round() as u64).collect()
                        })
                        .collect()
                });
                found.sort();
                if found == expected {
                    return;
                }
                assert!(Instant::now() < deadline, "{found:?} != {expected:?}");
                thread::sleep(Duration::from_millis(5));
            }
        };
        let at = |ms: u64| Duration::from_millis(ms);
        player.set_loop(at(0), true);
        player.play(at(0));
        // The first poll announces the recorded ECU signal.
        player.poll(at(0));
        let deadline = Instant::now() + Duration::from_secs(10);
        let ecu_signal = loop {
            if let Some(meta) = hub.with_state(|state| state.xcp_catalog().pop()) {
                break meta;
            }
            assert!(Instant::now() < deadline, "no XCP catalog announced");
            thread::sleep(Duration::from_millis(5));
        };
        hub.with_state(|state| state.select(ecu_signal)).unwrap();
        // The second acquisition continues the series of the first one after a
        // gap (at 11) within a pass. Every later pass starts anew.
        for pass in 0..3 {
            let base = 19 * pass;
            player.poll(at(base + 6));
            times(&[&[1, 2, 3, 4, 6], &[5]]);
            player.poll(at(base + 18));
            times(&[
                &[1, 2, 3, 4, 6, 7, 8, 9, 11, 11, 12, 13, 14, 16, 17, 18],
                &[5, 15],
            ]);
            assert_eq!(player.status(at(base + 18)).loop_iterations, pass);
        }
    }

    #[test]
    fn a_chosen_segment_opens_its_whole_recording() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 10, 1 << 20);
        let segment = first_segment(&set);
        assert_eq!(whole_recording(segment.clone()), set);
        assert_eq!(whole_recording(set.join("recording.complete")), set);
        assert_eq!(whole_recording(set.clone()), set);
        // The recording was cut off.
        std::fs::remove_file(set.join("recording.complete")).unwrap();
        let partial = segment.with_extension("pcapng.partial");
        std::fs::rename(&segment, &partial).unwrap();
        let pending = canexus_core::recording::bus_events::PENDING;
        std::fs::write(set.join(pending), "").unwrap();
        assert_eq!(whole_recording(partial.clone()), set);
        // Other files, and a segment that was copied out of its recording.
        let other = set.join("other.pcapng");
        let copy = dir.path().join(segment.file_name().unwrap());
        for path in [&other, &copy] {
            std::fs::copy(&partial, path).unwrap();
            assert_eq!(whole_recording(path.clone()), *path);
        }
    }

    #[test]
    fn unreadable_xcp_context_is_an_explicit_warning() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 10, 1 << 20);
        std::fs::write(
            set.join(canexus_core::measurement::xcp_replay::CONTEXT_FILE),
            b"not json\n",
        )
        .unwrap();
        let opened = open(&set).unwrap();
        assert!(opened.xcp_contexts.is_empty());
        assert!(
            opened
                .warnings
                .iter()
                .any(|w| w.contains("XCP DAQ decode context")),
            "{:?}",
            opened.warnings
        );
    }

    #[test]
    fn replayed_recording_maps_absolute_time_from_its_packet_timestamps() {
        use crate::trace_format::{TimeMode, ViewContext, Zone};
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 200, 4096);
        let mut player = player(open(&set).unwrap());
        player.lead_ns = 0;
        player.seek(Duration::ZERO, 100 * STEP_NS);
        drain(&mut player);
        let snapshot = player.snapshot(PageRequests::default());
        let ctx = ViewContext {
            origins: Some(&snapshot.time_origins),
            time_mode: TimeMode::Absolute,
            zone: Zone::Utc,
            ..ViewContext::default()
        };
        let first = snapshot.rows.first().expect("rows after the seek");
        // The fixture anchors tick 0 at 1.7e9 s (2023-11-14 22:13:20 UTC) and
        // the seek lands 100 steps (1 ms each) into the file.
        assert_eq!(ctx.time_cell(&first.timestamp), "2023-11-14 22:13:20.100");
        let hover = ctx.time_hover(&first.timestamp).unwrap();
        assert!(hover.contains("stored in the file"), "{hover}");
    }

    #[test]
    fn plausibility_floor_and_import_hint_decide_the_wall_mapping() {
        use crate::trace_format::{WallSource, MIN_PLAUSIBLE_UNIX_NS};
        let ts = frame(3).timestamp;
        // Packet time of a log converted without a start: ticks as time.
        assert!(wall_clock_for(&ts, 3 * STEP_NS, None).is_none());
        assert!(wall_clock_for(&ts, 0, None).is_none());
        let wall = wall_clock_for(&ts, 1_700_000_000_000_000_000, None).unwrap();
        assert_eq!(wall.anchor_unix_ns, 1_700_000_000_000_000_000);
        // Import hints apply to the interchange clock only.
        let hint = ImportWall {
            unix_ns: MIN_PLAUSIBLE_UNIX_NS,
            source: WallSource::FileUtc,
        };
        assert!(wall_clock_for(&ts, 0, Some(hint)).is_none(), "domain 1");
        let mut interchange = ts;
        interchange.domain = canexus_core::time::ClockDomainId::new(0);
        interchange.resolution = canexus_core::time::TimestampResolution::new(1, 1).unwrap();
        let wall = wall_clock_for(&interchange, 0, Some(hint)).unwrap();
        assert_eq!(
            (wall.anchor_tick, wall.anchor_unix_ns),
            (0, MIN_PLAUSIBLE_UNIX_NS)
        );
    }

    #[test]
    fn replay_times_are_relative_to_the_files_first_frame_across_a_seek() {
        use crate::trace_format::ViewContext;
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 200, 4096);
        let mut player = player(open(&set).unwrap());
        player.lead_ns = 0;
        player.seek(Duration::ZERO, 100 * STEP_NS);
        drain(&mut player);
        let snapshot = player.snapshot(PageRequests::default());
        let ctx = ViewContext {
            origins: Some(&snapshot.time_origins),
            ..ViewContext::default()
        };
        let first = snapshot.rows.first().expect("rows after the seek");
        let cell = ctx.time_cell(&first.timestamp);
        assert!(!cell.starts_with('~'), "{cell}");
        // The first retained frame is the one 100 steps into the file.
        let ms = ctx.relative_ms(&first.timestamp).expect("origin known");
        assert_eq!(ms, 100 * STEP_NS / 1_000_000);
        let filter = crate::trace_controls::ModeControls {
            time_ms: ms.to_string(),
            ..Default::default()
        }
        .parse_filters()
        .unwrap();
        let rows = crate::trace_projection::project_rows(
            snapshot.rows.iter(),
            crate::trace_projection::TraceMode::Chronological,
        );
        assert!(filter.matches(&rows[0], &ctx));
    }

    #[test]
    fn independent_replay_pages_are_bounded_and_invalidated_on_seek() {
        use canexus_core::trace_query::SequencePageError;

        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 200, 4096);
        let mut player = player(open(&set).unwrap());
        drain(&mut player);
        let snapshot = player.snapshot(PageRequests::default());
        let probe = snapshot.probe.as_ref().unwrap();
        assert!(snapshot.replay.is_some());
        let a = probe
            .request_page(SequenceAnchor::AtOrAfter(10), 8)
            .unwrap();
        let b = probe.request_page(SequenceAnchor::Before(150), 5).unwrap();
        let invalid = probe
            .request_page(SequenceAnchor::Latest, ROW_LIMIT + 1)
            .unwrap();
        player.serve();
        let a = a.poll().unwrap().unwrap();
        let b = b.poll().unwrap().unwrap();
        assert_eq!(a.len(), 8);
        assert_eq!(a[0], frame(10));
        assert_eq!(b.len(), 5);
        assert_eq!(b[0], frame(145));
        assert!(matches!(
            invalid.poll(),
            Err(SequencePageError::InvalidPage(
                canexus_core::trace_history::PageError::PageLimitExceeded
            ))
        ));
        let pending = probe.request_page(SequenceAnchor::Latest, 1).unwrap();
        player.seek(Duration::ZERO, 100 * STEP_NS);
        assert!(matches!(pending.poll(), Err(SequencePageError::Closed)));
        assert!(matches!(
            probe.request_page(SequenceAnchor::Latest, 1),
            Err(SequencePageError::Closed)
        ));
        let after = player.snapshot(PageRequests::default());
        assert_ne!(after.epoch, snapshot.epoch);
        let empty = after
            .probe
            .unwrap()
            .request_page(SequenceAnchor::Latest, 8)
            .unwrap();
        player.serve();
        assert!(empty.poll().unwrap().unwrap().is_empty());
    }

    #[test]
    fn filters_and_fixed_mode_cover_all_shown_frames() {
        use crate::{
            trace_controls::ModeControls,
            trace_projection::TraceMode,
            trace_query_view::{QueryState, SyncInput, ViewQuery},
        };

        let dir = tempfile::tempdir().unwrap();
        // More than one page of rows; an identifier returns every 256 frames.
        let count = 4 * ROW_LIMIT as u64;
        let set = record(dir.path(), count, 1 << 20);
        let mut player = player(open(&set).unwrap());
        player.lead_ns = u64::MAX;
        drain(&mut player);
        let ask = |player: &mut OfflinePlayer<_>, view: &mut ViewQuery, mode, id: &str| {
            let controls = ModeControls {
                id: id.to_owned(),
                ..Default::default()
            };
            let input = SyncInput {
                controls: &controls,
                mode,
                delta_visible: false,
                change_visible: false,
                dbc: &[],
                follow_tail: false,
                frozen: false,
                first_visible: 0,
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let mut snapshot = player.snapshot(PageRequests::default());
                view.sync(&input, &mut snapshot, 0, None);
                player.serve();
                let state: QueryState = snapshot.query[0].as_ref().unwrap().state.clone();
                assert_eq!(state.error, None);
                if state.searching.is_none() && !state.loading_page && !snapshot.rows.is_empty() {
                    return (snapshot, state);
                }
                assert!(Instant::now() < deadline, "the query did not finish");
                thread::sleep(Duration::from_millis(1));
            }
        };
        let mut view = ViewQuery::default();
        let (found, state) = ask(&mut player, &mut view, TraceMode::Chronological, "105");
        assert_eq!(state.total_matches, count / 256);
        assert_eq!(found.rows[0], frame(5));
        let (found, state) = ask(&mut player, &mut view, TraceMode::Fixed, "");
        assert_eq!(state.total_matches, 256);
        let stats = &found.query[0].as_ref().unwrap().stats;
        assert!(stats.iter().all(|row| row.count == count / 256));

        // After a jump only the frames up to the new position count.
        player.seek(Duration::ZERO, 299 * STEP_NS);
        while player.lead.is_some() {
            player.poll(Duration::ZERO);
        }
        let (_, state) = ask(&mut player, &mut view, TraceMode::Chronological, "105");
        assert_eq!(state.total_matches, 2);
    }

    #[test]
    fn replay_widgets_keep_independent_pages_and_freeze() {
        use crate::{extra_trace::ExtraTrace, project_pages::TraceView, trace_bookmarks};

        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 200, 4096);
        let mut player = player(open(&set).unwrap());
        drain(&mut player);
        let raw = player.snapshot(PageRequests::default());
        let ctx = eframe::egui::Context::default();
        let bookmarks = trace_bookmarks::BookmarkStore::shared();
        let mut a = ExtraTrace::new(TraceView::default(), bookmarks.clone());
        let mut b = ExtraTrace::new(TraceView::default(), bookmarks);
        a.sync(&raw, &[], &ctx);
        b.sync(&raw, &[], &ctx);
        a.show_sequence(10);
        b.show_sequence(150);
        a.sync(&raw, &[], &ctx);
        b.sync(&raw, &[], &ctx);
        player.serve();
        a.sync(&raw, &[], &ctx);
        b.sync(&raw, &[], &ctx);
        assert_eq!(a.parts().1.rows[0], frame(10));
        assert_eq!(b.parts().1.rows[0], frame(150));
        a.toggle_freeze();
        b.show_sequence(50);
        b.sync(&raw, &[], &ctx);
        player.serve();
        b.sync(&raw, &[], &ctx);
        assert!(a.is_frozen());
        assert_eq!(a.parts().1.rows[0], frame(10));
        assert_eq!(b.parts().1.rows[0], frame(50));

        player.seek(Duration::ZERO, 100 * STEP_NS);
        let after = player.snapshot(PageRequests::default());
        a.sync(&after, &[], &ctx);
        b.sync(&after, &[], &ctx);
        assert!(b.parts().1.rows.is_empty());
        // A frozen view keeps its rows until it is resumed.
        assert!(a.is_frozen());
        assert_eq!(a.parts().1.rows[0], frame(10));
        a.toggle_freeze();
        a.sync(&after, &[], &ctx);
        assert!(a.parts().1.rows.is_empty());
    }

    #[test]
    fn worker_session_plays_seeks_and_closes() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 200, 4096);
        let opened = open(&set).unwrap();
        let session = OfflineSession::start(opened).unwrap();
        assert_eq!(session.status().state, ReplayState::Paused);
        let wait_until = |what: &str, check: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !check() {
                assert!(Instant::now() < deadline, "timed out: {what}");
                thread::sleep(Duration::from_millis(5));
            }
        };
        session.set_speed(Speed::Unbounded);
        session.play();
        wait_until("finished", &|| {
            session.status().state == ReplayState::Finished
        });
        wait_until("rows", &|| session.snapshot().rows.len() == 200);
        let rows = session.snapshot().rows;
        assert_eq!(rows[0], frame(0));
        assert_eq!(rows[199].timestamp.ticks, 199);
        // Finished playback retains play intent. Pause before seeking so the
        // worker cannot replay frames between two independently queued commands.
        session.pause();
        session.seek(100 * STEP_NS);
        wait_until("only what was before is shown", &|| {
            session.snapshot().rows[..] == rows[..100]
        });
        wait_until("position", &|| {
            session.status().position_ns == 100 * STEP_NS
        });
        drop(session);
    }
    #[test]
    fn player_range_and_loop_commands_report_typed_errors() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 50, 1 << 20);
        let mut player = player(open(&set).unwrap());
        let now = Duration::ZERO;
        player.set_range(now, Some((10 * STEP_NS, 20 * STEP_NS)));
        let status = player.status(now);
        assert_eq!(status.range_ns, Some((10 * STEP_NS, 20 * STEP_NS)));
        assert_eq!(status.position_ns, 10 * STEP_NS);
        assert_eq!(status.range_error, None);
        // Rejected ranges keep the previous one and report the typed error.
        player.set_range(now, Some((20 * STEP_NS, 20 * STEP_NS)));
        assert_eq!(
            player.status(now).range_error,
            Some(ReplayError::InvalidRange)
        );
        assert_eq!(player.status(now).range_ns, status.range_ns);
        player.set_range(now, Some((10 * STEP_NS, 5_000 * STEP_NS)));
        assert_eq!(
            player.status(now).range_error,
            Some(ReplayError::RangeOutOfBounds)
        );
        assert_eq!(player.status(now).range_ns, status.range_ns);
        // Loop toggle and clearing; an accepted command clears the error.
        player.set_loop(now, true);
        assert!(player.status(now).looping);
        assert_eq!(player.status(now).range_error, None);
        player.set_range(now, None);
        let cleared = player.status(now);
        assert_eq!(cleared.range_ns, None);
        assert!(cleared.looping);
        player.set_loop(now, false);
        assert!(!player.status(now).looping);
    }

    #[test]
    fn player_loop_wraps_inside_the_range_and_counts_iterations() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 50, 1 << 20);
        let mut player = player(open(&set).unwrap());
        player.set_speed(Duration::ZERO, Speed::Unbounded);
        player.set_range(Duration::ZERO, Some((10 * STEP_NS, 20 * STEP_NS)));
        player.set_loop(Duration::ZERO, true);
        player.play(Duration::ZERO);
        for _ in 0..200 {
            player.poll(Duration::ZERO);
            if player.status(Duration::ZERO).loop_iterations >= 2 {
                break;
            }
        }
        let status = player.status(Duration::ZERO);
        assert!(status.loop_iterations >= 2);
        assert_eq!(status.state, ReplayState::Playing);
        let snapshot = player.snapshot(PageRequests::default());
        assert!(snapshot
            .rows
            .iter()
            .all(|row| (10..=20).contains(&row.timestamp.ticks)));
    }

    #[test]
    fn worker_session_applies_range_and_loop_commands() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), 50, 1 << 20);
        let session = OfflineSession::start(open(&set).unwrap()).unwrap();
        let wait_until = |what: &str, check: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !check() {
                assert!(Instant::now() < deadline, "timed out: {what}");
                thread::sleep(Duration::from_millis(5));
            }
        };
        session.set_range(Some((10 * STEP_NS, 20 * STEP_NS)));
        wait_until("range", &|| {
            session.status().range_ns == Some((10 * STEP_NS, 20 * STEP_NS))
        });
        session.set_range(Some((30 * STEP_NS, 10 * STEP_NS)));
        wait_until("error", &|| {
            session.status().range_error == Some(ReplayError::InvalidRange)
        });
        assert_eq!(
            session.status().range_ns,
            Some((10 * STEP_NS, 20 * STEP_NS))
        );
        session.set_speed(Speed::Unbounded);
        session.set_loop(true);
        session.play();
        wait_until("iterations", &|| session.status().loop_iterations >= 2);
        assert!(session.status().looping);
        session.set_loop(false);
        session.set_range(None);
        wait_until("cleared", &|| {
            let status = session.status();
            status.range_ns.is_none() && !status.looping
        });
        drop(session);
    }

    #[test]
    fn range_errors_have_readable_messages() {
        for error in [
            ReplayError::InvalidRange,
            ReplayError::RangeOutOfBounds,
            ReplayError::LoopNeedsBounds,
        ] {
            let text = range_error_text(error);
            assert!(!text.contains("Replay error"), "{text}");
        }
    }
}
