//! Trace export worker (REQ-TRACE-017): writes frames as ASC, BLF or CSV
//! through the existing interchange writers.
//!
//! The export never touches capture, recording or the live history
//! (REQ-TRACE-049). Everything runs on a worker thread with progress and
//! cancellation; the UI only polls an atomic counter and a result channel.
//!
//! # Output policy
//!
//! * Timestamps are written with [`TimeOrigin::Raw`], so the file carries the
//!   elapsed time of the original clock domain unchanged; channels are kept.
//! * Frames are written in capture (source sequence) order, independent of
//!   the view's sort. Bus-error and state events are not part of these formats.
//! * The file is first written to a sibling `.<name>.<pid>-<n>.canexus-part` file and
//!   renamed over the destination only after a successful finish. A cancelled
//!   or failed export removes that temporary file, so no partial file ever
//!   appears under the chosen name (a crash of the whole process can leave a
//!   stale `.canexus-part` file behind).
//! * The destination is refused when it lies inside an ECU project (a
//!   `canexus.toml` in the directory or any ancestor) unless the caller passes
//!   an explicit override, and an existing file is replaced only on request.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::{self, BufWriter, Write},
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFrame,
    event::Observed,
    interchange::{
        asc::{AscWriter, AscWriterOptions},
        blf::{BlfWriter, BlfWriterOptions},
        csv::CsvWriter,
        TimeOrigin,
    },
    recording::reader::CancelToken,
    trace_history::{SequenceAnchor, TraceHistory},
    trace_spill::{SpillError, SpillGap, SpillQuery, TraceSpill},
};

use crate::{
    capture::{Snapshot, StoppedHistory},
    dbc_library::DbcSlot,
    j1939_transport::TransferLog,
    spill_pages,
    trace_controls::{ModeControls, TraceFilters},
    trace_format::{TimeOrigins, ViewContext},
    trace_projection::TraceRow,
    trace_query::{HistorySource, QueryError},
    trace_related::{Collector, Related},
};

/// Frames written between two cancellation checks.
const CANCEL_STRIDE: u64 = 256;
/// Most distinct spill gaps kept for the report.
const MAX_REPORT_GAPS: usize = 4096;
/// Gap lines written as a trailing ASC comment.
const MAX_GAP_COMMENTS: usize = 16;
/// Longest wait for the spill writer to drain its queue before gaps are computed.
const DRAIN_WAIT: Duration = Duration::from_millis(500);
/// RAM batches pinned at once while they are written (live export).
const RAM_CHUNK_BATCHES: usize = 4;
/// Gap labels spelled out in the result message.
const MAX_GAP_LABELS: usize = 3;
/// Unscanned sequences below which the RAM view is taken without a tail scan.
const SMALL_TAIL: u64 = 8192;
/// Disk tail scans made without a RAM view before one is taken regardless.
const MAX_TAIL_ROUNDS: u32 = 2;

/// Output file format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExportFormat {
    /// Vector-style ASC text log.
    Asc,
    /// Vector BLF binary log.
    Blf,
    /// RFC 4180 CSV.
    Csv,
}

impl ExportFormat {
    pub(crate) const ALL: [Self; 3] = [Self::Asc, Self::Blf, Self::Csv];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Blf => "BLF",
            Self::Csv => "CSV",
        }
    }

    pub(crate) const fn extension(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Blf => "blf",
            Self::Csv => "csv",
        }
    }
}

/// Which frames an export covers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExportScope {
    /// The filtered rows currently computed for the view.
    Displayed,
    /// The whole retained history: RAM plus any available disk spill.
    AllRetained,
    /// The rows currently selected in the view.
    Selected,
}

impl ExportScope {
    const fn noun(self) -> &'static str {
        match self {
            Self::Displayed => "displayed rows",
            Self::AllRetained => "all retained history",
            Self::Selected => "selected rows",
        }
    }
}

/// Retained history of a stopped capture, exported without the UI thread.
#[derive(Clone)]
pub(crate) struct HistoryInput {
    pub(crate) archive: Arc<StoppedHistory>,
    pub(crate) spill: Option<Arc<TraceSpill>>,
}

/// The view's filters, applied per event ("matching rows only").
///
/// Events are judged one by one as chronological rows, exactly like the
/// whole-history query does, so a Fixed-mode view cannot use this (its count
/// and cycle filters need per-message aggregates).
pub(crate) struct ExportFilter {
    pub(crate) filters: TraceFilters,
    pub(crate) origins: TimeOrigins,
    pub(crate) dbc: Vec<DbcSlot>,
    pub(crate) transfers: TransferLog,
    /// Also write the frames that belong together with a match.
    pub(crate) related: bool,
}

impl ExportFilter {
    /// The filters of a view, or why they cannot be applied: a file with
    /// other frames than the view shows would mislead.
    pub(crate) fn of_view(
        controls: &ModeControls,
        dbc: &[DbcSlot],
        snapshot: &Snapshot,
    ) -> Result<Self, String> {
        let filters = controls.parse_filters_with(dbc)?;
        if let Some(error) = controls.signal_filter_error(dbc) {
            return Err(error);
        }
        if let Some(error) = filters.group_error() {
            return Err(format!("Pass/Stop filter unresolved: {error}"));
        }
        Ok(Self {
            filters,
            origins: snapshot.time_origins.clone(),
            dbc: dbc.to_vec(),
            transfers: snapshot.transfers.clone(),
            related: controls.related,
        })
    }

    fn context(&self) -> ViewContext<'_> {
        ViewContext {
            origins: Some(&self.origins),
            dbc: &self.dbc,
            xcp: &self.filters.xcp,
            observers: &self.filters.observers,
            transfers: Some(&self.transfers),
            ..ViewContext::default()
        }
    }

    fn matches(&self, event: &Observed<CanFrame>) -> bool {
        self.filters.matches(&TraceRow::new(event), &self.context())
    }

    fn keeps(&self, event: &Observed<CanFrame>, related: &Related) -> bool {
        self.matches(event)
            || (related.contains(event) && self.filters.may_accompany(event, &self.context()))
    }
}

/// Phases a test observer can pause a live export at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LivePhase {
    /// The upper bound was read (newest sequence at export start).
    Bound(Option<u64>),
    /// The first disk scan is done; the RAM view is requested next.
    BeforeRamView,
    /// A chunk of RAM batches is pinned and about to be written.
    RamChunk(u32),
}

/// Retained history of a capture that may still be running.
#[derive(Clone)]
pub(crate) struct LiveInput {
    pub(crate) source: HistorySource,
    /// Called at each [`LivePhase`]; tests use it to hold the export still.
    pub(crate) observer: Option<Arc<dyn Fn(LivePhase) + Send + Sync>>,
}

/// Frames to write.
pub(crate) enum ExportInput {
    /// Frames copied from the view (bounded by the Trace page size).
    Frames(Vec<Observed<CanFrame>>),
    /// Retained history, streamed in bounded pages.
    History(HistoryInput),
    /// Retained history of a running capture: a fixed upper bound, disk
    /// first, then a short tail, then RAM, never pinning RAM for long.
    Live(LiveInput),
}

/// Capture-level facts noted in the result so evicted history is never silent.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExportNotes {
    /// Events evicted from RAM since capture start.
    pub(crate) evicted: u64,
    /// Whether a disk history was available to take those evictions.
    pub(crate) disk_history: bool,
    /// Unavailable ranges of the page shown by the view.
    pub(crate) page_gaps: Vec<SpillGap>,
    /// Selected rows that are not in the loaded page and were skipped.
    pub(crate) skipped_selected: usize,
}

/// Timestamp irregularities seen while streaming; the file keeps the
/// frames' elapsed times unchanged, so these are reported, not repaired.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TimeNotes {
    /// Frames from more than one clock domain (times are not comparable).
    pub(crate) mixed_domains: bool,
    /// Frames whose timestamp quality is `Discontinuous`.
    pub(crate) discontinuous: u64,
    /// Frames earlier than their predecessor in the file.
    pub(crate) backwards: u64,
}

impl TimeNotes {
    fn any(&self) -> bool {
        self.mixed_domains || self.discontinuous > 0 || self.backwards > 0
    }

    fn text(&self) -> String {
        let mut parts = Vec::new();
        if self.mixed_domains {
            parts.push(
                "frames come from more than one clock domain, so their times are not comparable"
                    .to_owned(),
            );
        }
        if self.discontinuous > 0 {
            parts.push(format!(
                "{} frames have a discontinuous clock (reset or wrap)",
                self.discontinuous
            ));
        }
        if self.backwards > 0 {
            parts.push(format!(
                "{} frames are timestamped earlier than the frame before them",
                self.backwards
            ));
        }
        parts.join("; ")
    }
}

/// One export request.
pub(crate) struct ExportRequest {
    pub(crate) format: ExportFormat,
    pub(crate) scope: ExportScope,
    pub(crate) path: PathBuf,
    pub(crate) input: ExportInput,
    pub(crate) notes: ExportNotes,
    /// Writes only events matching the view's filters when set.
    pub(crate) filter: Option<ExportFilter>,
    /// Explicit user choice to write inside an ECU project directory.
    pub(crate) allow_project: bool,
    /// Explicit user choice to replace an existing file.
    pub(crate) overwrite: bool,
}

/// Why an export did not produce a file.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ExportError {
    /// Cancelled by the user; nothing was written under the chosen name.
    Cancelled,
    /// The destination lies in an ECU project and no override was given.
    ProjectRefused(String),
    /// Any other refusal or I/O failure.
    Failed(String),
}

impl ExportError {
    /// User-facing text.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Cancelled => "Export cancelled; no file was written.".to_owned(),
            Self::ProjectRefused(text) | Self::Failed(text) => text.clone(),
        }
    }
}

fn failed(error: impl std::fmt::Display) -> ExportError {
    ExportError::Failed(error.to_string())
}

/// Outcome of a finished export.
#[derive(Clone, Debug)]
pub(crate) struct ExportReport {
    pub(crate) frames: u64,
    pub(crate) path: PathBuf,
    format: ExportFormat,
    scope: ExportScope,
    /// Captured events known to be absent from the file (all-history scope).
    pub(crate) missing: u64,
    pub(crate) gaps: Vec<SpillGap>,
    notes: ExportNotes,
    time: TimeNotes,
    /// Events looked at (equals `frames` unless a filter was applied).
    scanned: u64,
    filtered: bool,
    /// Facts of a live export; `None` for the other inputs.
    live: Option<LiveFacts>,
}

/// What a live export can state about its own completeness.
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveFacts {
    /// Newest sequence at export start; later events are not included.
    pub(crate) bound: Option<u64>,
    /// Whether a disk history existed to take RAM evictions.
    pub(crate) disk: bool,
    /// Sequence ranges (inclusive) at or below the bound that were in
    /// neither RAM nor the disk history when they were read.
    pub(crate) unretained: Vec<(u64, u64)>,
    /// The disk history could not be read; only RAM is in the file.
    pub(crate) disk_error: Option<String>,
    /// Gap or range entries beyond the report cap that are not listed.
    pub(crate) gaps_dropped: u64,
    /// Sequences went backwards (capture cleared or restarted); the file
    /// stops there.
    pub(crate) restarted: bool,
}

impl LiveFacts {
    fn incomplete(&self) -> bool {
        !self.unretained.is_empty()
            || self.disk_error.is_some()
            || self.restarted
            || self.gaps_dropped > 0
    }

    /// Sentences common to the dialog text and the ASC comments.
    fn sentences(&self) -> Vec<String> {
        let mut out = Vec::new();
        out.push(match self.bound {
            Some(bound) => format!(
                "The capture was running: events up to sequence {bound} (the newest when the export started) are covered; newer events are not included"
            ),
            None => "The history was empty when the export started".to_owned(),
        });
        if !self.disk {
            out.push(if self.unretained.is_empty() {
                "Disk history is off: only RAM was exported".to_owned()
            } else {
                "Disk history is off: only RAM was exported; older events not retained".to_owned()
            });
        }
        if let Some(error) = &self.disk_error {
            out.push(format!(
                "Disk history could not be read ({error}); only RAM is included"
            ));
        }
        if self.restarted {
            out.push(
                "The capture was cleared or restarted during the export (sequences went backwards); events after that point are not included"
                    .to_owned(),
            );
        }
        if self.gaps_dropped > 0 {
            out.push(format!(
                "+{} more gaps are not listed (report limit)",
                self.gaps_dropped
            ));
        }
        for &(first, last) in self.unretained.iter().take(MAX_GAP_LABELS) {
            out.push(unretained_label(first, last));
        }
        if self.unretained.len() > MAX_GAP_LABELS {
            out.push(format!(
                "+{} more ranges not retained",
                self.unretained.len() - MAX_GAP_LABELS
            ));
        }
        out
    }
}

fn unretained_label(first: u64, last: u64) -> String {
    format!(
        "Not retained: sequence {first}\u{2013}{last} was evicted from RAM and is not on disk (not retained, or not yet written to the disk history)"
    )
}

impl ExportReport {
    /// Whether the report carries any gap or loss statement.
    fn has_gaps(&self) -> bool {
        self.missing > 0
            || self.time.any()
            || self.notes.skipped_selected > 0
            || !self.gaps.is_empty()
            || !self.notes.page_gaps.is_empty()
            || (self.notes.evicted > 0 && !self.notes.disk_history)
            || self.live.as_ref().is_some_and(LiveFacts::incomplete)
    }

    /// Result text shown in the dialog.
    pub(crate) fn message(&self) -> String {
        let mut text = format!(
            "Exported {} frames ({}) as {} to {}.",
            self.frames,
            self.scope.noun(),
            self.format.label(),
            self.path.display()
        );
        if let Some(live) = &self.live {
            for sentence in live.sentences() {
                text.push(' ');
                text.push_str(&sentence);
                text.push('.');
            }
        }
        if self.filtered {
            text.push_str(&format!(
                " Only events matching the view's filters were written ({} of {} events scanned).",
                self.frames, self.scanned
            ));
        }
        if self.notes.evicted > 0 && !self.notes.disk_history {
            text.push_str(&format!(
                " History gap: {} older events were evicted from RAM and no disk history was available.",
                self.notes.evicted
            ));
        }
        if self.scope == ExportScope::AllRetained && self.missing > 0 {
            text.push_str(&format!(
                " {} captured events are not in the file (evicted without disk history or lost on disk).",
                self.missing
            ));
        }
        if self.time.any() {
            text.push_str(&format!(" Timestamp warning: {}.", self.time.text()));
        }
        if self.notes.skipped_selected > 0 {
            text.push_str(&format!(
                " {} selected rows were outside the loaded page and are not in the file.",
                self.notes.skipped_selected
            ));
        }
        let mut gaps: Vec<&SpillGap> = self.gaps.iter().chain(&self.notes.page_gaps).collect();
        gaps.sort_by_key(|gap| (gap.first_sequence, gap.last_sequence));
        gaps.dedup();
        for gap in gaps.iter().take(MAX_GAP_LABELS) {
            text.push(' ');
            text.push_str(&spill_pages::gap_label(gap));
            text.push('.');
        }
        if gaps.len() > MAX_GAP_LABELS {
            text.push_str(&format!(" +{} more gaps.", gaps.len() - MAX_GAP_LABELS));
        }
        if self.format == ExportFormat::Asc
            && (self.has_gaps() || self.live.is_some() || self.filtered)
        {
            text.push_str(" The gaps are also noted as // comments at the end of the file.");
        }
        text
    }

    /// ASC `//` comment lines describing the gaps; empty when there are none.
    fn asc_comments(&self) -> Vec<String> {
        if !self.has_gaps() && self.live.is_none() && !self.filtered {
            return Vec::new();
        }
        let mut lines = vec![format!(
            "// CANexus Studio export: {} frames, {}{}",
            self.frames,
            self.scope.noun(),
            if self.has_gaps() {
                "; the history is incomplete"
            } else {
                ""
            }
        )];
        if self.filtered {
            lines.push(format!(
                "// only events matching the view's filters ({} of {} scanned)",
                self.frames, self.scanned
            ));
        }
        if let Some(live) = &self.live {
            for sentence in live.sentences() {
                lines.push(format!("// {}", one_line(&sentence)));
            }
        }
        if self.notes.evicted > 0 && !self.notes.disk_history {
            lines.push(format!(
                "// {} older events were evicted from RAM (no disk history)",
                self.notes.evicted
            ));
        }
        if self.scope == ExportScope::AllRetained && self.missing > 0 {
            lines.push(format!(
                "// {} captured events are not in this file",
                self.missing
            ));
        }
        if self.time.any() {
            lines.push(format!("// timestamp warning: {}", self.time.text()));
        }
        if self.notes.skipped_selected > 0 {
            lines.push(format!(
                "// {} selected rows were outside the loaded page and are not in this file",
                self.notes.skipped_selected
            ));
        }
        let all = self.gaps.iter().chain(&self.notes.page_gaps);
        for gap in all.take(MAX_GAP_COMMENTS) {
            lines.push(format!("// {}", one_line(&spill_pages::gap_label(gap))));
        }
        lines
    }
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Shared progress counters, read by the UI and written by the worker.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    pub(crate) fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// Estimated frame count; 0 when unknown.
    pub(crate) fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
}

/// Checks the destination (file-system access; call off the UI thread).
///
/// Returns the final path and the temporary sibling path.
pub(crate) fn check_destination(
    path: &Path,
    allow_project: bool,
    overwrite: bool,
) -> Result<(PathBuf, PathBuf), ExportError> {
    if !path.is_absolute() {
        return Err(failed("Export path must be absolute"));
    }
    let name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| failed("Export path has no file name"))?;
    let parent = path
        .parent()
        .ok_or_else(|| failed("Export path has no directory"))?;
    if !parent.is_dir() {
        return Err(failed(format!(
            "Export directory does not exist: {}",
            parent.display()
        )));
    }
    if !allow_project {
        if let Some(project) = crate::spill_ui::enclosing_project(parent) {
            return Err(ExportError::ProjectRefused(format!(
                "Export refused: {} is inside an ECU project (canexus.toml in {}). Choose another folder or confirm writing there explicitly.",
                parent.display(),
                project.display()
            )));
        }
    }
    if path.is_dir() {
        return Err(failed("Export path is a directory"));
    }
    if path.exists() && !overwrite {
        return Err(failed(
            "The file already exists; enable \"Replace existing file\" to overwrite it",
        ));
    }
    let mut part_name = OsString::from(".");
    part_name.push(name);
    static EXPORTS: AtomicU64 = AtomicU64::new(0);
    part_name.push(format!(
        ".{}-{}.canexus-part",
        std::process::id(),
        EXPORTS.fetch_add(1, Ordering::Relaxed)
    ));
    Ok((path.to_path_buf(), parent.join(part_name)))
}

enum Writer {
    Asc(AscWriter<BufWriter<File>>),
    Blf(BlfWriter<BufWriter<File>>),
    Csv(CsvWriter<BufWriter<File>>),
}

impl Writer {
    fn new(format: ExportFormat, file: File) -> io::Result<Self> {
        let out = BufWriter::new(file);
        Ok(match format {
            ExportFormat::Asc => Self::Asc(AscWriter::new(
                out,
                &AscWriterOptions {
                    origin: TimeOrigin::Raw,
                    date: None,
                },
            )?),
            ExportFormat::Blf => Self::Blf(BlfWriter::new(
                out,
                &BlfWriterOptions {
                    origin: TimeOrigin::Raw,
                    ..BlfWriterOptions::default()
                },
            )?),
            ExportFormat::Csv => Self::Csv(CsvWriter::new(out, TimeOrigin::Raw)?),
        })
    }

    fn write(&mut self, event: &Observed<CanFrame>) -> io::Result<()> {
        match self {
            Self::Asc(writer) => writer.write_frame(event),
            Self::Blf(writer) => writer.write_frame(event),
            Self::Csv(writer) => writer.write_frame(event),
        }
    }

    fn finish(self) -> io::Result<BufWriter<File>> {
        match self {
            Self::Asc(writer) => writer.finish(),
            Self::Blf(writer) => writer.finish(),
            Self::Csv(writer) => writer.finish(),
        }
    }
}

/// Frames written, gaps found and the history-level loss estimate.
#[derive(Default)]
struct Streamed {
    frames: u64,
    gaps: BTreeMap<(u64, u64), SpillGap>,
    admitted: Option<u64>,
    time: TimeNotes,
    scanned: u64,
    live: Option<LiveFacts>,
}

struct Sink<'a> {
    writer: Writer,
    progress: &'a Progress,
    cancel: &'a CancelToken,
    filter: Option<&'a ExportFilter>,
    /// The first pass, which writes nothing: it looks for the messages of
    /// several frames that have a match.
    collector: Option<Collector>,
    /// Their frames, in the second pass.
    related: Related,
    /// Events looked at, written or not.
    scanned: u64,
    frames: u64,
    time: TimeNotes,
    domain: Option<canexus_core::time::ClockDomainId>,
    last_ns: Option<u64>,
}

impl Sink<'_> {
    fn write(&mut self, event: &Observed<CanFrame>) -> Result<(), ExportError> {
        if self.scanned.is_multiple_of(CANCEL_STRIDE) && self.cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        self.scanned += 1;
        self.progress.done.store(self.scanned, Ordering::Relaxed);
        if let Some(filter) = self.filter {
            if let Some(collector) = &mut self.collector {
                collector.note(event, || filter.matches(event));
                return Ok(());
            }
            if !filter.keeps(event, &self.related) {
                return Ok(());
            }
        }
        self.writer.write(event).map_err(failed)?;
        let stamp = &event.timestamp;
        match self.domain {
            None => self.domain = Some(stamp.domain),
            Some(domain) if domain != stamp.domain => self.time.mixed_domains = true,
            Some(_) => {}
        }
        if stamp.quality == canexus_core::time::TimestampQuality::Discontinuous {
            self.time.discontinuous += 1;
        }
        if let Some(ns) = stamp.elapsed_ns() {
            if self.last_ns.is_some_and(|last| ns < last) {
                self.time.backwards += 1;
            }
            self.last_ns = Some(ns);
        }
        self.frames += 1;
        Ok(())
    }
}

/// Streams the retained history: the spill below RAM, then RAM, in
/// `page_rows`-bounded pages.
fn stream_history(
    history: &TraceHistory<CanFrame>,
    spill: Option<&TraceSpill>,
    page_rows: usize,
    sink: &mut Sink<'_>,
    gaps: &mut BTreeMap<(u64, u64), SpillGap>,
) -> Result<(), ExportError> {
    let ram_oldest = history.oldest().map(|id| id.sequence);
    let mut note = |gap: SpillGap| {
        if gaps.len() < MAX_REPORT_GAPS {
            gaps.insert((gap.first_sequence, gap.last_sequence), gap);
        }
    };
    if let Some(spill) = spill {
        for gap in spill.gaps() {
            note(gap);
        }
        let stats = spill.stats();
        let last = ram_oldest.map_or(Some(u64::MAX), |oldest| oldest.checked_sub(1));
        if let (Some(mut cursor), Some(last)) = (stats.oldest_sequence, last) {
            while cursor <= last {
                let page = spill
                    .query(&SpillQuery {
                        first_sequence: cursor,
                        last_sequence: last,
                        limit: page_rows,
                        filter: None,
                        cancel: Some(sink.cancel.clone()),
                    })
                    .map_err(|error| match error {
                        SpillError::Cancelled => ExportError::Cancelled,
                        other => failed(format!("Disk history: {other:?}")),
                    })?;
                for gap in page.gaps {
                    note(gap);
                }
                for event in &page.rows {
                    sink.write(event)?;
                }
                match page.next_sequence {
                    Some(next) if next > cursor => cursor = next,
                    _ => break,
                }
            }
        }
    }
    let mut next = ram_oldest;
    while let Some(start) = next {
        let page = history
            .sequence_page(SequenceAnchor::AtOrAfter(start), page_rows)
            .map_err(|error| failed(format!("Trace history: {error:?}")))?;
        let Some(last) = page.last() else { break };
        let last_sequence = last.id.sequence;
        for event in &page {
            sink.write(event)?;
        }
        next = if page.len() < page_rows {
            None
        } else {
            last_sequence.checked_add(1)
        };
    }
    Ok(())
}

/// Streams the history of a possibly running capture up to a fixed bound.
///
/// The bound is the newest sequence at the start. Phases, in the order of the
/// whole-history query: the disk history first with no RAM batch held, a short
/// tail scan of what was evicted meanwhile, then the RAM batches, each dropped
/// as soon as it is written. A pinned batch keeps its memory charge, so RAM is
/// taken in chunks of `RAM_CHUNK_BATCHES`: the pin is narrowed to a few
/// batches, not eliminated. Ranges at or below the bound that no source could serve are
/// returned as `unretained`; nothing is claimed complete beyond that.
fn stream_live(
    input: &LiveInput,
    sink: &mut Sink<'_>,
    gaps: &mut BTreeMap<(u64, u64), SpillGap>,
) -> Result<LiveFacts, ExportError> {
    let source = &input.source;
    let observe = |phase| {
        if let Some(observer) = &input.observer {
            observer(phase);
        }
    };
    let ram_error = |error: QueryError| match error {
        QueryError::Cancelled => ExportError::Cancelled,
        QueryError::Source(text) => failed(text),
    };
    // The bound: a short-lived view that is dropped before any scanning.
    let first = source.ram_view(sink.cancel).map_err(ram_error)?;
    let ram_newest = first.newest_sequence();
    let ram_events = first.len() as u64;
    drop(first);
    let spill_newest = source
        .spill
        .as_ref()
        .and_then(|spill| spill.stats().newest_sequence);
    let bound = match (ram_newest, spill_newest) {
        (Some(ram), Some(disk)) => Some(ram.max(disk)),
        (ram, disk) => ram.or(disk),
    };
    let mut facts = LiveFacts {
        bound,
        disk: source.spill.is_some(),
        ..LiveFacts::default()
    };
    observe(LivePhase::Bound(bound));
    let Some(bound) = bound else {
        return Ok(facts);
    };
    let spilled = source.spill.as_ref().map_or(0, |spill| {
        let stats = spill.stats();
        stats
            .written_events
            .saturating_sub(stats.quota_evicted_events)
    });
    sink.progress
        .total
        .store(ram_events.saturating_add(spilled), Ordering::Relaxed);

    let mut scan = LiveScan {
        sink,
        bound,
        last: None,
    };
    let mut disk_gaps: Vec<SpillGap> = Vec::new();
    let mut disk_ok = true;
    if let Some(spill) = &source.spill {
        disk_ok = scan.spill(spill, 0, bound, &mut disk_gaps, &mut facts)?;
    }
    observe(LivePhase::BeforeRamView);
    // Sequence ranges found missing, before subtracting the disk gaps.
    let mut holes: Vec<(u64, u64)> = Vec::new();
    let mut chunk_index: u32 = 0;
    // RAM is taken in chunks: each pass takes a fresh view, keeps only the
    // next few batches, writes them and releases them, so a slow writer never
    // pins more than `RAM_CHUNK_BATCHES` batches (and their budget charge).
    loop {
        let mut round = 0;
        let view = loop {
            if let Some(spill) = &source.spill {
                wait_for_spill_drain(spill, scan.sink.cancel);
            }
            let view = source.ram_view(scan.sink.cancel).map_err(ram_error)?;
            let (Some(spill), Some(oldest), true) =
                (&source.spill, view.oldest_sequence(), disk_ok)
            else {
                break view;
            };
            let from = scan.next_unseen();
            if round >= MAX_TAIL_ROUNDS || oldest.saturating_sub(from) <= SMALL_TAIL {
                break view;
            }
            drop(view);
            round += 1;
            let upper = (oldest - 1).min(bound);
            disk_ok = scan.spill(spill, from, upper, &mut disk_gaps, &mut facts)?;
        };
        if view
            .newest_sequence()
            .is_some_and(|newest| scan.last.is_some_and(|last| newest < last))
        {
            // The capture was cleared or restarted: sequences went backwards.
            facts.restarted = true;
            break;
        }
        let ram_oldest = view.oldest_sequence();
        // Batches evicted (and written) meanwhile sit between the last scan's
        // end and the RAM view; read them so the parts join without a gap.
        if let (true, Some(spill), Some(oldest)) = (disk_ok, &source.spill, ram_oldest) {
            let from = scan.next_unseen();
            let upper = (oldest - 1).min(bound);
            if oldest > 0 && from <= upper {
                scan.spill(spill, from, upper, &mut disk_gaps, &mut facts)?;
            }
        }
        // Whatever lies between the disk part and the RAM window (or below
        // it, without a disk history) was evicted and could not be read back.
        let hole_end = match ram_oldest {
            Some(0) => None,
            Some(oldest) => Some((oldest - 1).min(bound)),
            None => Some(bound),
        };
        if let Some(end) = hole_end {
            let from = scan.next_unseen();
            if from <= end {
                holes.push((from, end));
                scan.last = Some(end);
            }
        }
        let mut batches = view.into_batches();
        // Skip batches already written, then keep one chunk.
        let done = scan.last;
        let skip = batches
            .iter()
            .take_while(|batch| {
                batch
                    .events()
                    .last()
                    .is_some_and(|event| done.is_some_and(|last| event.id.sequence <= last))
            })
            .count();
        batches.drain(..skip);
        let more = batches.len() > RAM_CHUNK_BATCHES;
        // Dropping the rest releases their pin at once.
        batches.truncate(RAM_CHUNK_BATCHES);
        if batches.is_empty() {
            break;
        }
        observe(LivePhase::RamChunk(chunk_index));
        chunk_index += 1;
        let mut reached_bound = false;
        for batch in batches {
            for event in batch.events() {
                if event.id.sequence > bound {
                    reached_bound = true;
                    break;
                }
                scan.event(event)?;
            }
            // `batch` is released here, before the next one is written.
            if reached_bound {
                break;
            }
        }
        if reached_bound || !more || scan.last.is_some_and(|last| last >= bound) {
            break;
        }
    }
    disk_gaps.sort_by_key(|gap| (gap.first_sequence, gap.last_sequence));
    disk_gaps.dedup();
    for gap in &disk_gaps {
        if gaps.len() < MAX_REPORT_GAPS {
            gaps.insert((gap.first_sequence, gap.last_sequence), *gap);
        } else {
            facts.gaps_dropped += 1;
        }
    }
    for (from, end) in holes {
        facts.unretained.extend(subtract(from, end, &disk_gaps));
    }
    if facts.unretained.len() > MAX_REPORT_GAPS {
        facts.gaps_dropped += (facts.unretained.len() - MAX_REPORT_GAPS) as u64;
        facts.unretained.truncate(MAX_REPORT_GAPS);
    }
    Ok(facts)
}

/// Waits (bounded) until the spill writer has handled every batch accepted so
/// far, so evictions still queued are not mistaken for lost history.
pub(crate) fn wait_for_spill_drain(spill: &TraceSpill, cancel: &CancelToken) {
    let target = spill.stats().accepted_events;
    let deadline = Instant::now() + DRAIN_WAIT;
    loop {
        let stats = spill.stats();
        let handled = stats.written_events.saturating_add(stats.failed_events);
        if handled >= target || cancel.is_cancelled() || Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Sequence ranges of `first..=last` not covered by any of `gaps` (sorted).
fn subtract(first: u64, last: u64, gaps: &[SpillGap]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut cursor = first;
    for gap in gaps {
        if gap.last_sequence < cursor {
            continue;
        }
        if gap.first_sequence > last {
            break;
        }
        if gap.first_sequence > cursor {
            out.push((cursor, gap.first_sequence - 1));
        }
        match gap.last_sequence.checked_add(1) {
            Some(next) => cursor = cursor.max(next),
            None => return out,
        }
        if cursor > last {
            return out;
        }
    }
    if cursor <= last {
        out.push((cursor, last));
    }
    out
}

/// Disk, disk tail and RAM are disjoint; this keeps a race between them from
/// writing an event twice and enforces the upper bound.
struct LiveScan<'s, 'a> {
    sink: &'s mut Sink<'a>,
    bound: u64,
    last: Option<u64>,
}

impl LiveScan<'_, '_> {
    fn next_unseen(&self) -> u64 {
        self.last.map_or(0, |seen| seen.saturating_add(1))
    }

    fn event(&mut self, event: &Observed<CanFrame>) -> Result<(), ExportError> {
        let sequence = event.id.sequence;
        if sequence > self.bound || self.last.is_some_and(|last| sequence <= last) {
            return Ok(());
        }
        self.last = Some(sequence);
        self.sink.write(event)
    }

    /// Streams `first..=last` of the disk history. Returns whether the disk
    /// history could be read; a read failure is noted and RAM still exported.
    fn spill(
        &mut self,
        spill: &TraceSpill,
        first: u64,
        last: u64,
        gaps: &mut Vec<SpillGap>,
        facts: &mut LiveFacts,
    ) -> Result<bool, ExportError> {
        let cancel = self.sink.cancel.clone();
        let mut failure = None;
        let result = spill.scan(first, last, Some(&cancel), |event| {
            match self.event(&event) {
                Ok(()) => ControlFlow::Continue(()),
                Err(error) => {
                    failure = Some(error);
                    ControlFlow::Break(())
                }
            }
        });
        if let Some(error) = failure {
            return Err(error);
        }
        match result {
            Ok(found) => {
                gaps.extend(found);
                Ok(true)
            }
            Err(SpillError::Cancelled) => Err(ExportError::Cancelled),
            Err(error) => {
                facts.disk_error.get_or_insert_with(|| format!("{error:?}"));
                Ok(false)
            }
        }
    }
}

/// Writes the request to its destination. Blocking; run it on a worker.
pub(crate) fn run_export(
    request: ExportRequest,
    page_rows: usize,
    progress: &Progress,
    cancel: &CancelToken,
) -> Result<ExportReport, ExportError> {
    let (target, part) =
        check_destination(&request.path, request.allow_project, request.overwrite)?;
    let result = write_part(&request, &part, page_rows, progress, cancel);
    let streamed = match result {
        Ok(streamed) => streamed,
        Err(error) => {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
    };
    let mut report = ExportReport {
        frames: streamed.frames,
        path: target.clone(),
        format: request.format,
        scope: request.scope,
        missing: streamed
            .admitted
            .map_or(0, |admitted| admitted.saturating_sub(streamed.frames)),
        gaps: streamed.gaps.into_values().collect(),
        notes: request.notes,
        time: streamed.time,
        scanned: streamed.scanned,
        filtered: request.filter.is_some(),
        live: streamed.live,
    };
    if report.scope != ExportScope::AllRetained {
        report.missing = 0;
    }
    let finish = (|| -> Result<(), ExportError> {
        if cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        if request.format == ExportFormat::Asc {
            let comments = report.asc_comments();
            if !comments.is_empty() {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&part)
                    .map_err(failed)?;
                for line in comments {
                    writeln!(file, "{line}").map_err(failed)?;
                }
                file.sync_all().map_err(failed)?;
            }
        }
        publish(&part, &target, request.overwrite)
    })();
    if let Err(error) = finish {
        let _ = fs::remove_file(&part);
        return Err(error);
    }
    Ok(report)
}

/// Moves the finished temporary file to its final name. Without `overwrite`
/// the target is claimed atomically (a hard link fails if it exists), so a
/// file created meanwhile is never replaced.
pub(crate) fn publish(part: &Path, target: &Path, overwrite: bool) -> Result<(), ExportError> {
    const APPEARED: &str =
        "The file appeared while exporting; enable \"Replace existing file\" to overwrite it";
    if overwrite {
        return fs::rename(part, target).map_err(failed);
    }
    match fs::hard_link(part, target) {
        Ok(()) => {
            let _ = fs::remove_file(part);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(failed(APPEARED)),
        Err(_) => {
            // No hard links on this file system: best-effort check and rename.
            if target.exists() {
                return Err(failed(APPEARED));
            }
            fs::rename(part, target).map_err(failed)
        }
    }
}

fn write_part(
    request: &ExportRequest,
    part: &Path,
    page_rows: usize,
    progress: &Progress,
    cancel: &CancelToken,
) -> Result<Streamed, ExportError> {
    let file = File::create(part).map_err(failed)?;
    let mut sink = Sink {
        writer: Writer::new(request.format, file).map_err(failed)?,
        progress,
        cancel,
        filter: request.filter.as_ref(),
        collector: request
            .filter
            .as_ref()
            .filter(|filter| filter.related)
            .map(|filter| Collector::new(&filter.transfers, &filter.filters.xcp))
            .filter(|collector| !collector.is_empty()),
        related: Related::default(),
        scanned: 0,
        frames: 0,
        time: TimeNotes::default(),
        domain: None,
        last_ns: None,
    };
    let mut streamed = stream_input(&request.input, page_rows, &mut sink)?;
    if let Some(collector) = sink.collector.take() {
        sink.related = collector.finish();
        sink.scanned = 0;
        streamed = stream_input(&request.input, page_rows, &mut sink)?;
    }
    streamed.frames = sink.frames;
    streamed.scanned = sink.scanned;
    streamed.time = sink.time;
    let mut out = sink.writer.finish().map_err(failed)?;
    out.flush().map_err(failed)?;
    out.into_inner()
        .map_err(|error| failed(error.error()))?
        .sync_all()
        .map_err(failed)?;
    Ok(streamed)
}

/// Feeds every event of `input` to `sink` once.
fn stream_input(
    input: &ExportInput,
    page_rows: usize,
    sink: &mut Sink<'_>,
) -> Result<Streamed, ExportError> {
    let progress = sink.progress;
    let mut streamed = Streamed::default();
    match input {
        ExportInput::Frames(frames) => {
            progress.total.store(frames.len() as u64, Ordering::Relaxed);
            for event in frames {
                sink.write(event)?;
            }
        }
        ExportInput::Live(input) => {
            streamed.live = Some(stream_live(input, sink, &mut streamed.gaps)?);
        }
        ExportInput::History(input) => {
            let history = input.archive.history();
            let spilled = input.spill.as_ref().map_or(0, |spill| {
                let stats = spill.stats();
                stats
                    .written_events
                    .saturating_sub(stats.quota_evicted_events)
            });
            progress.total.store(
                (history.stats().retained_events as u64).saturating_add(spilled),
                Ordering::Relaxed,
            );
            // Events the user discarded are not missing from the export.
            let stats = history.stats();
            streamed.admitted = Some(stats.admitted_events.saturating_sub(stats.discarded_events));
            stream_history(
                history,
                input.spill.as_deref(),
                page_rows,
                sink,
                &mut streamed.gaps,
            )?;
        }
    }
    Ok(streamed)
}

/// A running export: worker thread, progress and result channel.
pub(crate) struct ExportJob {
    pub(crate) progress: Arc<Progress>,
    cancel: CancelToken,
    receiver: mpsc::Receiver<Result<ExportReport, ExportError>>,
}

impl ExportJob {
    /// Starts the worker; fails only if the thread cannot be spawned.
    pub(crate) fn start(request: ExportRequest, page_rows: usize) -> Result<Self, String> {
        let progress = Arc::new(Progress::default());
        let cancel = CancelToken::new();
        let (sender, receiver) = mpsc::channel();
        let (worker_progress, worker_cancel) = (Arc::clone(&progress), cancel.clone());
        thread::Builder::new()
            .name("trace-export".into())
            .spawn(move || {
                let result = run_export(request, page_rows, &worker_progress, &worker_cancel);
                let _ = sender.send(result);
            })
            .map_err(|error| format!("Cannot start export worker: {error}"))?;
        Ok(Self {
            progress,
            cancel,
            receiver,
        })
    }

    /// Requests cancellation; the worker removes its temporary file.
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    /// The result once the worker finished, without blocking.
    pub(crate) fn poll(&self) -> Option<Result<ExportReport, ExportError>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(failed("The export worker ended unexpectedly")))
            }
        }
    }
}

impl Drop for ExportJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        recording_fixtures::{frame, STEP_NS},
        spill_pages::fixture,
    };
    use canexus_core::interchange::{asc::AscReader, blf::BlfReader};
    use std::time::{Duration, Instant};

    fn frames(count: u64) -> Vec<Observed<CanFrame>> {
        (0..count).map(frame).collect()
    }

    fn request(
        format: ExportFormat,
        path: PathBuf,
        input: ExportInput,
        scope: ExportScope,
    ) -> ExportRequest {
        ExportRequest {
            format,
            scope,
            path,
            input,
            notes: ExportNotes::default(),
            filter: None,
            allow_project: false,
            overwrite: false,
        }
    }

    fn export(request: ExportRequest) -> Result<ExportReport, ExportError> {
        run_export(request, 64, &Progress::default(), &CancelToken::new())
    }

    /// Compares what a reader returns with the written frames: id, payload,
    /// timestamp (ns, Raw origin) and channel.
    fn assert_same(read: &[Observed<CanFrame>], written: &[Observed<CanFrame>], label: &str) {
        assert_eq!(read.len(), written.len(), "{label}: frame count");
        for (read, written) in read.iter().zip(written) {
            assert_eq!(read.value, written.value, "{label}: id and payload");
            assert_eq!(read.channel, written.channel, "{label}: channel");
            assert_eq!(read.direction, written.direction, "{label}: direction");
            assert_eq!(
                read.timestamp.elapsed_ns(),
                written.timestamp.elapsed_ns(),
                "{label}: timestamp"
            );
        }
    }

    fn read_back(format: ExportFormat, path: &Path) -> Vec<Observed<CanFrame>> {
        let file = io::BufReader::new(File::open(path).unwrap());
        let mut out = Vec::new();
        match format {
            ExportFormat::Asc => {
                let mut reader = AscReader::new(file);
                while let Some(event) = reader.next_frame().unwrap() {
                    out.push(event);
                }
                assert_eq!(
                    reader.stats().skipped_lines,
                    0,
                    "comments are not skipped lines"
                );
            }
            ExportFormat::Blf => {
                let mut reader = BlfReader::new(file).unwrap();
                while let Some(event) = reader.next_frame().unwrap() {
                    out.push(event);
                }
            }
            ExportFormat::Csv => unreachable!("CSV has no reader"),
        }
        out
    }

    fn csv_rows(path: &Path) -> Vec<Vec<String>> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .skip(1)
            .map(|line| line.split(',').map(str::to_owned).collect())
            .collect()
    }

    #[test]
    fn displayed_scope_round_trips_in_every_format() {
        let written = frames(700);
        for format in ExportFormat::ALL {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("out.{}", format.extension()));
            let report = export(request(
                format,
                path.clone(),
                ExportInput::Frames(written.clone()),
                ExportScope::Displayed,
            ))
            .unwrap();
            assert_eq!(report.frames, 700);
            assert!(report.message().contains("displayed rows"));
            assert_eq!(
                fs::read_dir(dir.path()).unwrap().count(),
                1,
                "no temp file left"
            );
            if format == ExportFormat::Csv {
                let rows = csv_rows(&path);
                assert_eq!(rows.len(), 700);
                for (index, row) in rows.iter().enumerate() {
                    let expected = &written[index];
                    let seconds = expected.timestamp.elapsed_ns().unwrap() as f64 / 1e9;
                    assert!((row[0].parse::<f64>().unwrap() - seconds).abs() < 1e-9);
                    assert_eq!(row[1], (expected.channel.get() + 1).to_string());
                    assert_eq!(row[2], format!("{:03X}", expected.value.id().raw()), "id");
                    let data: String = expected
                        .value
                        .data()
                        .iter()
                        .map(|b| format!("{b:02X}"))
                        .collect();
                    assert_eq!(row[11], data);
                }
            } else {
                let read = read_back(format, &path);
                assert_same(&read, &written, format.label());
                // Raw origin: frame i is i ms after tick 0.
                assert_eq!(read[5].timestamp.elapsed_ns(), Some(5 * STEP_NS));
            }
        }
    }

    #[test]
    fn all_scope_exports_disk_and_ram_history_with_gaps_reported() {
        // 400 batches of 8 into a 4-batch RAM history; a tiny quota evicts the
        // oldest spill segments so a Quota gap exists.
        let dir = tempfile::tempdir().unwrap();
        let (spill, history) = fixture::evicted_history(dir.path(), 400, 16 * 1024);
        let admitted = history.stats().admitted_events;
        let ram_oldest = history.oldest().unwrap().sequence;
        let archive = Arc::new(StoppedHistory::for_test(history));
        let out_dir = tempfile::tempdir().unwrap();
        let mut expected_gap = false;
        for format in [ExportFormat::Asc, ExportFormat::Blf, ExportFormat::Csv] {
            let path = out_dir.path().join(format!("all.{}", format.extension()));
            let report = export(request(
                format,
                path.clone(),
                ExportInput::History(HistoryInput {
                    archive: Arc::clone(&archive),
                    spill: Some(Arc::clone(&spill)),
                }),
                ExportScope::AllRetained,
            ))
            .unwrap();
            assert!(report.frames > 32, "RAM plus disk: {}", report.frames);
            assert_eq!(report.missing, admitted - report.frames);
            expected_gap = !report.gaps.is_empty();
            if format != ExportFormat::Csv {
                let read = read_back(format, &path);
                assert_eq!(read.len() as u64, report.frames);
                let sequences: Vec<u64> = read
                    .iter()
                    .map(|e| e.timestamp.elapsed_ns().unwrap() / STEP_NS)
                    .collect();
                assert!(sequences.windows(2).all(|w| w[0] < w[1]), "ascending");
                assert_eq!(*sequences.last().unwrap(), admitted - 1);
                assert!(sequences.contains(&ram_oldest), "RAM part present");
            } else {
                assert_eq!(csv_rows(&path).len() as u64, report.frames);
            }
            if report.missing > 0 {
                assert!(
                    report.message().contains("not in the file"),
                    "{}",
                    report.message()
                );
            }
            if format == ExportFormat::Asc && report.has_gaps() {
                let text = fs::read_to_string(&path).unwrap();
                assert!(text.contains("// CANexus Studio export"), "{text}");
            }
        }
        assert!(expected_gap, "the 16 KiB quota must leave a spill gap");
    }

    #[test]
    fn all_scope_without_quota_loss_exports_every_event() {
        let dir = tempfile::tempdir().unwrap();
        let (spill, history) = fixture::evicted_history(dir.path(), 40, 16 << 20);
        let admitted = history.stats().admitted_events;
        let archive = Arc::new(StoppedHistory::for_test(history));
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join("all.blf");
        let report = export(request(
            ExportFormat::Blf,
            out.clone(),
            ExportInput::History(HistoryInput {
                archive,
                spill: Some(spill),
            }),
            ExportScope::AllRetained,
        ))
        .unwrap();
        assert_eq!(report.frames, admitted);
        assert_eq!(report.missing, 0);
        assert!(report.gaps.is_empty());
        assert_eq!(read_back(ExportFormat::Blf, &out).len() as u64, admitted);
    }

    #[test]
    fn all_scope_without_disk_history_reports_the_eviction_gap() {
        let dir = tempfile::tempdir().unwrap();
        let (_spill, history) = fixture::evicted_history(dir.path(), 40, 16 << 20);
        let admitted = history.stats().admitted_events;
        let archive = Arc::new(StoppedHistory::for_test(history));
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("ram.asc");
        let mut req = request(
            ExportFormat::Asc,
            path.clone(),
            ExportInput::History(HistoryInput {
                archive,
                spill: None,
            }),
            ExportScope::AllRetained,
        );
        req.notes = ExportNotes {
            evicted: admitted - 32,
            disk_history: false,
            page_gaps: Vec::new(),
            skipped_selected: 0,
        };
        let report = export(req).unwrap();
        assert_eq!(report.frames, 32, "four 8-event batches stay in RAM");
        assert_eq!(report.missing, admitted - 32);
        let message = report.message();
        assert!(message.contains("History gap"), "{message}");
        assert!(message.contains("not in the file"), "{message}");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("// 288 older events were evicted"), "{text}");
        assert_eq!(read_back(ExportFormat::Asc, &path).len(), 32);
    }

    #[test]
    fn cancel_removes_the_temporary_file_and_writes_nothing_under_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancelled.blf");
        let cancel = CancelToken::new();
        cancel.cancel();
        let result = run_export(
            request(
                ExportFormat::Blf,
                path.clone(),
                ExportInput::Frames(frames(5000)),
                ExportScope::Displayed,
            ),
            64,
            &Progress::default(),
            &cancel,
        );
        assert_eq!(result.unwrap_err(), ExportError::Cancelled);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn cancel_during_a_worker_job_leaves_the_existing_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keep.asc");
        fs::write(&path, b"original").unwrap();
        let mut req = request(
            ExportFormat::Asc,
            path.clone(),
            ExportInput::Frames(frames(200_000)),
            ExportScope::Displayed,
        );
        req.overwrite = true;
        let job = ExportJob::start(req, 64).unwrap();
        job.cancel();
        let result = loop {
            if let Some(result) = job.poll() {
                break result;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(result.unwrap_err(), ExportError::Cancelled);
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn refuses_project_directories_without_an_explicit_choice() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("ecu");
        let nested = project.join("out");
        fs::create_dir_all(&nested).unwrap();
        fs::write(project.join("canexus.toml"), b"").unwrap();
        let path = nested.join("trace.asc");
        let build = |allow| {
            let mut req = request(
                ExportFormat::Asc,
                path.clone(),
                ExportInput::Frames(frames(3)),
                ExportScope::Displayed,
            );
            req.allow_project = allow;
            req
        };
        match export(build(false)).unwrap_err() {
            ExportError::ProjectRefused(text) => assert!(text.contains("ECU project"), "{text}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read_dir(&nested).unwrap().count(), 0, "nothing written");
        export(build(true)).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn existing_files_relative_paths_and_missing_directories_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.csv");
        fs::write(&path, b"x").unwrap();
        let build = |path: PathBuf| {
            request(
                ExportFormat::Csv,
                path,
                ExportInput::Frames(frames(1)),
                ExportScope::Displayed,
            )
        };
        let error = export(build(path.clone())).unwrap_err().message();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"x");
        assert!(export(build(PathBuf::from("relative.csv"))).is_err());
        assert!(export(build(dir.path().join("missing").join("a.csv"))).is_err());
        assert!(export(build(dir.path().to_path_buf())).is_err());
    }

    #[test]
    fn mixed_domains_discontinuities_and_backwards_time_are_reported() {
        use canexus_core::time::{ClockDomainId, EventTimestamp, TimestampQuality};
        let mut list = frames(6);
        let stamp = |event: &Observed<CanFrame>, domain, quality| {
            EventTimestamp::new(
                event.timestamp.ticks,
                domain,
                event.timestamp.resolution,
                event.timestamp.origin,
                quality,
            )
        };
        list[2].timestamp = stamp(
            &list[2],
            ClockDomainId::new(2),
            TimestampQuality::Uncorrelated,
        );
        list[4].timestamp = stamp(
            &list[4],
            list[0].timestamp.domain,
            TimestampQuality::Discontinuous,
        );
        list[5].timestamp.ticks = 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.asc");
        let mut req = request(
            ExportFormat::Asc,
            path.clone(),
            ExportInput::Frames(list),
            ExportScope::Displayed,
        );
        req.notes.skipped_selected = 0;
        let report = export(req).unwrap();
        let message = report.message();
        assert!(message.contains("more than one clock domain"), "{message}");
        assert!(
            message.contains("1 frames have a discontinuous clock"),
            "{message}"
        );
        assert!(
            message.contains("earlier than the frame before"),
            "{message}"
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("// timestamp warning"), "{text}");
        // A clean export carries no warning.
        let clean = export(request(
            ExportFormat::Csv,
            dir.path().join("c.csv"),
            ExportInput::Frames(frames(4)),
            ExportScope::Displayed,
        ))
        .unwrap();
        assert!(!clean.message().contains("warning"));
    }

    #[test]
    fn skipped_selection_is_reported_and_publish_never_replaces_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut req = request(
            ExportFormat::Csv,
            dir.path().join("s.csv"),
            ExportInput::Frames(frames(2)),
            ExportScope::Selected,
        );
        req.notes.skipped_selected = 3;
        let message = export(req).unwrap().message();
        assert!(
            message.contains("3 selected rows were outside the loaded page"),
            "{message}"
        );

        let part = dir.path().join("p.part");
        let target = dir.path().join("t.out");
        fs::write(&part, b"new").unwrap();
        fs::write(&target, b"raced").unwrap();
        assert!(publish(&part, &target, false).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"raced");
        publish(&part, &target, true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        // Temporary names are unique per export.
        let a = check_destination(&dir.path().join("x.asc"), false, false)
            .unwrap()
            .1;
        let b = check_destination(&dir.path().join("x.asc"), false, false)
            .unwrap()
            .1;
        assert_ne!(a, b);
    }

    // ---- live all-history export (REQ-TRACE-017, DEV-008) ----

    use crate::trace_query::{tests::batch_of, HistorySource, RamSource};
    use canexus_core::{
        ingest::{BoundedIngest, IngestConfig, MemoryProfile, OverflowPolicy, ResourceManager},
        trace_history::{HistoryLimits, TraceHistory},
        trace_query::HistoryProbe,
        trace_spill::TraceSpill,
        SourceId,
    };
    use std::sync::{atomic::AtomicBool, Mutex};

    const LIVE_BATCH: u64 = 8;

    fn live_batch(index: u64) -> canexus_core::ingest::SharedBatch<CanFrame> {
        let events: Vec<_> = (index * LIVE_BATCH..(index + 1) * LIVE_BATCH)
            .map(frame)
            .collect();
        batch_of(&events)
    }

    /// A stand-in capture worker: appends batches into a 4-batch RAM history
    /// (evictions go to `spill` if given) and answers history probes.
    struct FakeCapture {
        probe: HistoryProbe<CanFrame>,
        appended: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl FakeCapture {
        fn start(spill: Option<&Arc<TraceSpill>>) -> Self {
            let probe = HistoryProbe::<CanFrame>::new();
            let appended = Arc::new(AtomicU64::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let batch_bytes = LIVE_BATCH as usize * size_of::<Observed<CanFrame>>();
            let mut history = TraceHistory::new(
                SourceId::new(1),
                HistoryLimits::new(batch_bytes * 4, 4, 128).unwrap(),
            );
            if let Some(spill) = spill {
                history.set_eviction_sink(Some(spill.sink().into_eviction_sink()));
            }
            let (worker_probe, worker_appended, worker_stop) =
                (probe.clone(), Arc::clone(&appended), Arc::clone(&stop));
            let worker = thread::spawn(move || {
                let mut index = 0;
                while !worker_stop.load(Ordering::Relaxed) {
                    history.append(live_batch(index)).unwrap();
                    index += 1;
                    worker_appended.store(index, Ordering::Relaxed);
                    if worker_probe.has_request() {
                        worker_probe.serve(&history);
                    }
                    thread::sleep(Duration::from_micros(300));
                }
            });
            let capture = Self {
                probe,
                appended,
                stop,
                worker: Some(worker),
            };
            capture.wait_for(8);
            capture
        }

        fn batches(&self) -> u64 {
            self.appended.load(Ordering::Relaxed)
        }

        fn wait_for(&self, batches: u64) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while self.batches() < batches {
                assert!(Instant::now() < deadline, "capture stalled");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn source(&self, spill: Option<&Arc<TraceSpill>>) -> HistorySource {
            HistorySource {
                ram: RamSource::Live(self.probe.clone()),
                spill: spill.cloned(),
                transfers: TransferLog::default(),
            }
        }

        fn finish(mut self) -> u64 {
            self.stop.store(true, Ordering::Relaxed);
            self.worker.take().unwrap().join().unwrap();
            self.batches()
        }
    }

    impl Drop for FakeCapture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn live_request(
        path: PathBuf,
        source: HistorySource,
        observer: Option<Arc<dyn Fn(LivePhase) + Send + Sync>>,
    ) -> ExportRequest {
        request(
            ExportFormat::Blf,
            path,
            ExportInput::Live(LiveInput { source, observer }),
            ExportScope::AllRetained,
        )
    }

    fn sequences_of(path: &Path) -> Vec<u64> {
        read_back(ExportFormat::Blf, path)
            .iter()
            .map(|e| e.timestamp.elapsed_ns().unwrap() / STEP_NS)
            .collect()
    }

    fn range_len(first: u64, last: u64) -> u64 {
        last - first + 1
    }

    #[test]
    fn live_export_during_capture_respects_the_bound_and_accounts_for_every_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let spill = Arc::new(
            TraceSpill::start(fixture::config(&dir.path().join("spill"), 64 << 20)).unwrap(),
        );
        let capture = Arc::new(FakeCapture::start(Some(&spill)));
        let bound = Arc::new(Mutex::new(None));
        let started_at = capture.batches();
        let (observed_capture, observed_bound) = (Arc::clone(&capture), Arc::clone(&bound));
        let observer: Arc<dyn Fn(LivePhase) + Send + Sync> = Arc::new(move |phase| {
            if let LivePhase::Bound(value) = phase {
                *observed_bound.lock().unwrap() = value;
                // Capture keeps evicting while the export is between phases.
                let target = observed_capture.batches() + 80;
                observed_capture.wait_for(target);
            }
        });
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("live.blf");
        let report = export(live_request(
            path.clone(),
            capture.source(Some(&spill)),
            Some(observer),
        ))
        .unwrap();
        let bound = bound.lock().unwrap().expect("a bound was taken");
        let total_batches = capture.batches();
        assert!(
            total_batches * LIVE_BATCH > bound + 1 + 80 * LIVE_BATCH - LIVE_BATCH,
            "capture kept running after the bound"
        );
        assert!(bound + 1 >= started_at * LIVE_BATCH, "bound is as of start");
        let written = sequences_of(&path);
        assert_eq!(written.len() as u64, report.frames);
        assert!(written.windows(2).all(|w| w[0] < w[1]), "sequence order");
        assert!(
            written.iter().all(|sequence| *sequence <= bound),
            "no event above the bound"
        );
        // Every sequence up to the bound is written or named in a gap.
        let facts = report.live.as_ref().unwrap();
        assert_eq!(facts.bound, Some(bound));
        let named: u64 = report
            .gaps
            .iter()
            .map(|gap| range_len(gap.first_sequence, gap.last_sequence))
            .chain(facts.unretained.iter().map(|&(a, b)| range_len(a, b)))
            .sum();
        assert!(report.frames <= bound + 1);
        assert!(
            report.frames + named > bound,
            "{} written + {named} named < {}",
            report.frames,
            bound + 1
        );
        for &(first, last) in &facts.unretained {
            assert!(
                !written.iter().any(|s| (first..=last).contains(s)),
                "an unretained range overlaps written events"
            );
        }
        assert!(report
            .message()
            .contains(&format!("up to sequence {bound}")));
        assert!(report.frames > 4 * LIVE_BATCH, "disk part present");
        Arc::into_inner(capture).unwrap().finish();
        spill.stop(Duration::from_secs(10));
    }

    #[test]
    fn live_export_without_disk_history_exports_ram_and_names_the_missing_range() {
        let capture = FakeCapture::start(None);
        let out = tempfile::tempdir().unwrap();
        let mut req = live_request(out.path().join("ram.asc"), capture.source(None), None);
        req.format = ExportFormat::Asc;
        let report = export(req).unwrap();
        capture.finish();
        let facts = report.live.clone().unwrap();
        assert!(!facts.disk);
        let bound = facts.bound.unwrap();
        assert_eq!(facts.unretained.len(), 1, "{facts:?}");
        let (first, last) = facts.unretained[0];
        assert_eq!(first, 0);
        // Dense sequences: written plus named is exactly everything up to the bound.
        assert_eq!(report.frames + range_len(first, last), bound + 1);
        let written = read_back(ExportFormat::Asc, &out.path().join("ram.asc"));
        let sequences: Vec<u64> = written
            .iter()
            .map(|e| e.timestamp.elapsed_ns().unwrap() / STEP_NS)
            .collect();
        if let Some(first_written) = sequences.first() {
            assert_eq!(*first_written, last + 1);
        }
        assert!(sequences.iter().all(|sequence| *sequence <= bound));
        assert!(report.frames <= 4 * LIVE_BATCH, "RAM window only");
        let message = report.message();
        assert!(message.contains("older events not retained"), "{message}");
        assert!(message.contains("Disk history is off"), "{message}");
        let text = fs::read_to_string(out.path().join("ram.asc")).unwrap();
        assert!(text.contains("// Not retained: sequence 0"), "{text}");
        assert!(text.contains("// Disk history is off"), "{text}");
    }

    #[test]
    fn live_export_that_loses_its_whole_window_to_eviction_says_so() {
        let capture = FakeCapture::start(None);
        let (observed_appended, hold) = (Arc::clone(&capture.appended), 60);
        // Capture evicts every event at or below the bound before the RAM view.
        let observer: Arc<dyn Fn(LivePhase) + Send + Sync> = Arc::new(move |phase| {
            if matches!(phase, LivePhase::Bound(_)) {
                let target = observed_appended.load(Ordering::Relaxed) + hold;
                while observed_appended.load(Ordering::Relaxed) < target {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        });
        let out = tempfile::tempdir().unwrap();
        let report = export(live_request(
            out.path().join("gone.blf"),
            capture.source(None),
            Some(observer),
        ))
        .unwrap();
        capture.finish();
        let facts = report.live.clone().unwrap();
        let bound = facts.bound.unwrap();
        assert_eq!(report.frames, 0, "nothing at or below the bound is left");
        assert_eq!(facts.unretained, vec![(0, bound)]);
        assert!(report.message().contains("Not retained"));
    }

    /// Runs a live export against a budgeted capture, holding it at `hold`
    /// while capture evicts 60 more batches, and returns the live bytes seen
    /// there, the charge of one batch and the refused/rejected counts.
    fn tight_budget_export(
        retained: usize,
        budget_batches: usize,
        hold: fn(LivePhase) -> bool,
    ) -> (usize, usize, (u64, u64), ExportReport) {
        let config = IngestConfig::new(64, 4, 1).unwrap();
        let charge = BoundedIngest::<CanFrame>::batch_bytes(config).unwrap();
        let manager = ResourceManager::new(
            MemoryProfile::new(budget_batches * charge, charge, charge).unwrap(),
        );
        let budget = manager.capture_budget();
        let mut ingest =
            BoundedIngest::with_budget(SourceId::new(1), config, budget.clone()).unwrap();
        let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 4).unwrap();
        ingest.start().unwrap();
        let mut history = TraceHistory::new(
            SourceId::new(1),
            HistoryLimits::new(usize::MAX / 4, retained, 2048).unwrap(),
        );
        let probe = HistoryProbe::<CanFrame>::new();
        let stop = Arc::new(AtomicBool::new(false));
        let appended = Arc::new(AtomicU64::new(0));
        let (worker_probe, worker_stop, worker_appended) =
            (probe.clone(), Arc::clone(&stop), Arc::clone(&appended));
        let worker = thread::spawn(move || {
            let mut next = 0;
            let mut refused = 0_u64;
            while !worker_stop.load(Ordering::Relaxed) {
                for _ in 0..64 {
                    if ingest.push(frame(next)).is_err() {
                        refused += 1;
                    }
                    next += 1;
                }
                while let Ok(batch) = receiver.try_recv() {
                    history.append(batch).unwrap();
                    worker_appended.fetch_add(1, Ordering::Relaxed);
                }
                if worker_probe.has_request() {
                    worker_probe.serve(&history);
                }
                thread::sleep(Duration::from_micros(200));
            }
            ingest.shutdown().unwrap();
            (refused, ingest.stats().rejected_events)
        });
        while appended.load(Ordering::Relaxed) < 8 {
            thread::sleep(Duration::from_millis(1));
        }
        let held = Arc::new(Mutex::new(Vec::new()));
        let (observed_budget, observed_appended, observed_held) =
            (budget.clone(), Arc::clone(&appended), Arc::clone(&held));
        let observer: Arc<dyn Fn(LivePhase) + Send + Sync> = Arc::new(move |phase| {
            // Stands in for a long disk scan between the disk part and the
            // RAM view; capture keeps evicting meanwhile.
            if hold(phase) {
                let target = observed_appended.load(Ordering::Relaxed) + 60;
                while observed_appended.load(Ordering::Relaxed) < target {
                    thread::sleep(Duration::from_millis(1));
                }
                observed_held
                    .lock()
                    .unwrap()
                    .push(observed_budget.live_bytes());
            }
        });
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("tight.blf");
        let source = HistorySource {
            ram: RamSource::Live(probe),
            spill: None,
            transfers: TransferLog::default(),
        };
        let report = export(live_request(path.clone(), source, Some(observer))).unwrap();
        stop.store(true, Ordering::Relaxed);
        let (refused, rejected) = worker.join().unwrap();
        let held = held.lock().unwrap().clone();
        assert_eq!(held.len(), 1, "observer ran");
        let facts = report.live.clone().unwrap();
        let named: u64 = facts.unretained.iter().map(|&(a, b)| range_len(a, b)).sum();
        assert_eq!(report.frames + named, facts.bound.unwrap() + 1);
        let sequences = sequences_of(&path);
        assert!(sequences.windows(2).all(|w| w[0] < w[1]));
        (held[0], charge, (refused, rejected), report)
    }

    #[test]
    fn live_export_under_a_tight_budget_does_not_pin_ram_between_phases() {
        let (live, charge, refusals, _) =
            tight_budget_export(4, 16, |phase| phase == LivePhase::BeforeRamView);
        // 4 retained batches plus at most the batch being built or queued.
        assert!(live <= 6 * charge, "{live} bytes live, charge {charge}");
        assert_eq!(refusals, (0, 0), "capture was refused");
    }

    #[test]
    fn live_export_pins_at_most_one_ram_chunk_while_writing_and_capture_is_not_refused() {
        // 12 retained batches plus a full pin of the window would need 24 of
        // the 28 budgeted batches before any new batch is built; a chunk of
        // RAM_CHUNK_BATCHES keeps it near 16 even while the writer stalls.
        let (live, charge, refusals, _) =
            tight_budget_export(12, 28, |phase| matches!(phase, LivePhase::RamChunk(0)));
        assert!(live <= 19 * charge, "{live} bytes live, charge {charge}");
        assert_eq!(refusals, (0, 0), "capture was refused");
    }

    #[test]
    fn live_export_can_be_cancelled_between_phases_without_a_file() {
        let capture = FakeCapture::start(None);
        let cancel = CancelToken::new();
        let observer_cancel = cancel.clone();
        let observer: Arc<dyn Fn(LivePhase) + Send + Sync> = Arc::new(move |phase| {
            if phase == LivePhase::BeforeRamView {
                observer_cancel.cancel();
            }
        });
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("never.blf");
        let result = run_export(
            live_request(path.clone(), capture.source(None), Some(observer)),
            64,
            &Progress::default(),
            &cancel,
        );
        assert_eq!(result.unwrap_err(), ExportError::Cancelled);
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
        // Capture was not disturbed: it still answers.
        let before = capture.batches();
        capture.wait_for(before + 4);
        capture.finish();
    }

    #[test]
    fn live_export_reports_quota_gaps_and_evictions_that_never_reached_the_disk() {
        // Quota-limited spill: disk gaps come from the spill itself.
        let dir = tempfile::tempdir().unwrap();
        let (spill, history) = fixture::evicted_history(dir.path(), 400, 16 * 1024);
        let newest = history.newest().unwrap().sequence;
        let source = HistorySource {
            ram: RamSource::Archive(Arc::new(StoppedHistory::for_test(history))),
            spill: Some(spill),
            transfers: TransferLog::default(),
        };
        let out = tempfile::tempdir().unwrap();
        let mut req = live_request(out.path().join("q.asc"), source, None);
        req.format = ExportFormat::Asc;
        let report = export(req).unwrap();
        assert!(!report.gaps.is_empty(), "quota gap is reported");
        let facts = report.live.clone().unwrap();
        assert_eq!(facts.bound, Some(newest));
        assert!(facts.unretained.is_empty(), "{facts:?}");
        let named: u64 = report
            .gaps
            .iter()
            .map(|g| range_len(g.first_sequence, g.last_sequence))
            .sum();
        assert!(report.frames + named > newest);
        let message = report.message();
        assert!(message.contains("Gap:"), "{message}");
        assert!(message.contains("also noted as // comments"), "{message}");
        let text = fs::read_to_string(out.path().join("q.asc")).unwrap();
        assert!(text.contains("// Gap:"), "{text}");

        // A disk history that never received the evicted batches: the
        // hole is named even though a spill exists.
        let dir = tempfile::tempdir().unwrap();
        let spill = Arc::new(TraceSpill::start(fixture::config(dir.path(), 16 << 20)).unwrap());
        let batch_bytes = LIVE_BATCH as usize * size_of::<Observed<CanFrame>>();
        let mut history = TraceHistory::new(
            SourceId::new(1),
            HistoryLimits::new(batch_bytes * 4, 4, 128).unwrap(),
        );
        for index in 0..20 {
            history.append(live_batch(index)).unwrap();
        }
        let source = HistorySource {
            ram: RamSource::Archive(Arc::new(StoppedHistory::for_test(history))),
            spill: Some(Arc::clone(&spill)),
            transfers: TransferLog::default(),
        };
        let mut req = live_request(out.path().join("h.csv"), source, None);
        req.format = ExportFormat::Csv;
        let report = export(req).unwrap();
        spill.stop(Duration::from_secs(10));
        let facts = report.live.clone().unwrap();
        assert!(facts.disk);
        assert_eq!(
            facts.unretained,
            vec![(0, 20 * LIVE_BATCH - 4 * LIVE_BATCH - 1)]
        );
        assert_eq!(report.frames, 4 * LIVE_BATCH);
        let message = report.message();
        assert!(message.contains("Not retained: sequence 0"), "{message}");
        assert!(!message.contains("Disk history is off"), "{message}");
    }

    #[test]
    fn matching_rows_only_applies_the_view_filters_and_reports_the_scope() {
        let mut history = TraceHistory::new(
            SourceId::new(1),
            HistoryLimits::new(1 << 40, 1 << 20, 2048).unwrap(),
        );
        for index in 0..125 {
            history.append(live_batch(index)).unwrap();
        }
        let source = crate::trace_query::tests::archive_source(history);
        let controls = crate::trace_controls::ModeControls {
            id: "100".into(),
            ..Default::default()
        };
        let out = tempfile::tempdir().unwrap();
        let mut filtered = live_request(out.path().join("f.csv"), source.clone(), None);
        filtered.format = ExportFormat::Csv;
        filtered.filter = Some(ExportFilter {
            filters: controls.parse_filters().unwrap(),
            origins: TimeOrigins::default(),
            dbc: Vec::new(),
            transfers: TransferLog::default(),
            related: false,
        });
        let report = export(filtered).unwrap();
        // Frame i has ID 0x100 + i % 256: sequences 0, 256, 512 and 768 of 1000.
        assert_eq!((report.frames, report.scanned), (4, 1000));
        assert_eq!(csv_rows(&out.path().join("f.csv")).len(), 4);
        let message = report.message();
        assert!(message.contains("matching the view's filters"), "{message}");
        let mut all = live_request(out.path().join("a.csv"), source, None);
        all.format = ExportFormat::Csv;
        let report = export(all).unwrap();
        assert_eq!((report.frames, report.scanned), (1000, 1000));
        assert!(!report.message().contains("matching"));
    }

    #[test]
    fn matching_rows_can_bring_the_rest_of_their_message() {
        use crate::{j1939_transport::tests::config_dbc, trace_query::tests::whole_messages};
        let source = whole_messages::source();
        let snapshot = Snapshot {
            transfers: source.transfers.clone(),
            ..Snapshot::default()
        };
        let out = tempfile::tempdir().unwrap();
        let written = |controls: &ModeControls, name: &str| {
            let mut request = live_request(out.path().join(name), source.clone(), None);
            request.format = ExportFormat::Csv;
            request.filter =
                Some(ExportFilter::of_view(controls, &[config_dbc(1)], &snapshot).unwrap());
            let report = export(request).unwrap();
            (report.frames, report.scanned)
        };
        // A signal filter needs the DBC of the view.
        let mut controls = ModeControls {
            signal: "EngineConfig.First = 0".into(),
            ..ModeControls::default()
        };
        assert_eq!(written(&controls, "direct.csv"), (2, 14));
        controls.related = true;
        assert_eq!(written(&controls, "whole.csv"), (6, 14));
    }

    #[test]
    fn an_export_refuses_filters_that_cannot_be_applied() {
        let refused = |controls: &ModeControls| {
            ExportFilter::of_view(controls, &[], &Snapshot::default()).err()
        };
        let controls = ModeControls {
            signal: "Unknown.First = 0".into(),
            ..ModeControls::default()
        };
        assert!(refused(&controls).is_some());
        assert_eq!(refused(&ModeControls::default()), None);
    }

    #[test]
    fn subtract_leaves_only_ranges_no_gap_covers() {
        let gap = |first, last| SpillGap {
            first_sequence: first,
            last_sequence: last,
            events: last - first + 1,
            reason: canexus_core::trace_spill::GapReason::QuotaEvicted,
        };
        assert_eq!(subtract(0, 9, &[]), vec![(0, 9)]);
        assert_eq!(subtract(0, 9, &[gap(0, 9)]), Vec::<(u64, u64)>::new());
        assert_eq!(
            subtract(5, 20, &[gap(0, 7), gap(10, 12)]),
            vec![(8, 9), (13, 20)]
        );
        assert_eq!(subtract(5, 9, &[gap(7, u64::MAX)]), vec![(5, 6)]);
    }
}
