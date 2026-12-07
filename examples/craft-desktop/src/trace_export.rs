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
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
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

use crate::{capture::StoppedHistory, spill_pages};

/// Frames written between two cancellation checks.
const CANCEL_STRIDE: u64 = 256;
/// Most distinct spill gaps kept for the report.
const MAX_REPORT_GAPS: usize = 4096;
/// Gap lines written as a trailing ASC comment.
const MAX_GAP_COMMENTS: usize = 16;
/// Gap labels spelled out in the result message.
const MAX_GAP_LABELS: usize = 3;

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

/// Frames to write.
pub(crate) enum ExportInput {
    /// Frames copied from the view (bounded by the Trace page size).
    Frames(Vec<Observed<CanFrame>>),
    /// Retained history, streamed in bounded pages.
    History(HistoryInput),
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
        if self.format == ExportFormat::Asc && self.has_gaps() {
            text.push_str(" The gaps are also noted as // comments at the end of the file.");
        }
        text
    }

    /// ASC `//` comment lines describing the gaps; empty when there are none.
    fn asc_comments(&self) -> Vec<String> {
        if !self.has_gaps() {
            return Vec::new();
        }
        let mut lines = vec![format!(
            "// CANexus Studio export: {} frames, {}; the history is incomplete",
            self.frames,
            self.scope.noun()
        )];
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
}

struct Sink<'a> {
    writer: Writer,
    progress: &'a Progress,
    cancel: &'a CancelToken,
    frames: u64,
    time: TimeNotes,
    domain: Option<canexus_core::time::ClockDomainId>,
    last_ns: Option<u64>,
}

impl Sink<'_> {
    fn write(&mut self, event: &Observed<CanFrame>) -> Result<(), ExportError> {
        if self.frames.is_multiple_of(CANCEL_STRIDE) && self.cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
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
        self.progress.done.store(self.frames, Ordering::Relaxed);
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
        frames: 0,
        time: TimeNotes::default(),
        domain: None,
        last_ns: None,
    };
    let mut streamed = Streamed::default();
    match &request.input {
        ExportInput::Frames(frames) => {
            progress.total.store(frames.len() as u64, Ordering::Relaxed);
            for event in frames {
                sink.write(event)?;
            }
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
            streamed.admitted = Some(history.stats().admitted_events);
            stream_history(
                history,
                input.spill.as_deref(),
                page_rows,
                &mut sink,
                &mut streamed.gaps,
            )?;
        }
    }
    streamed.frames = sink.frames;
    streamed.time = sink.time;
    let mut out = sink.writer.finish().map_err(failed)?;
    out.flush().map_err(failed)?;
    out.into_inner()
        .map_err(|error| failed(error.error()))?
        .sync_all()
        .map_err(failed)?;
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
    use std::time::Duration;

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
}
