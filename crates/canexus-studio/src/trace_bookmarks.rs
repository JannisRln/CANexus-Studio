//! Trace bookmarks (REQ-TRACE-020, Proposed).
//!
//! A bookmark remembers one Trace row by event sequence, with the original
//! clock-domain timestamp and an optional short note. Bookmarks are user-local
//! state: they never touch an ECU project.
//!
//! * Bookmarks of an opened recording are keyed by the file identity (path,
//!   size and modification time; of a recording directory its first segment) and kept in `trace-bookmarks.json` in the
//!   per-user state directory, next to the workspace layout.
//! * Bookmarks of a live capture belong to that session. They are kept in
//!   memory only and cleared when a new capture session starts or the source
//!   changes.
//!
//! The model is pure (no egui, no I/O except the explicit load, save and CSV
//! helpers) so it is unit-tested directly. The small egui hooks at the end of
//! the file draw into the existing Trace toolbar, row and Inspector without
//! adding focusable controls while no bookmark exists.

use crate::toolbar_icons::{icon_button, small_icon_button, ToolbarIcon};
use crate::{trace_export, Panel};
use canexus_core::{can::CanFrame, event::Observed};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{mpsc, Mutex},
    time::{Duration, Instant, UNIX_EPOCH},
};

/// Most bookmarks kept per session or recording.
pub(crate) const MAX_BOOKMARKS: usize = 500;
/// Longest note in characters; longer input is truncated.
pub(crate) const MAX_NOTE_CHARS: usize = 80;
/// Most recordings remembered in the state file; the oldest are dropped.
const MAX_RECORDINGS: usize = 32;
/// Largest accepted state file.
///
/// Compact JSON of the worst case (32 recordings x 500 bookmarks with
/// full-width numbers and 80-character notes) is about 5.3 MB, so the
/// writer additionally trims the oldest recordings until the file fits.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// File name inside the user state directory.
pub(crate) const FILE_NAME: &str = "trace-bookmarks.json";
const FILE_VERSION: u32 = 1;
const MESSAGE_SECONDS: u64 = 6;

/// Tooltip of the Bookmarks list while a live capture is the source.
pub(crate) const LIVE_TOOLTIP: &str = "Bookmarks of this capture session. They are kept in memory only and are cleared when a new capture session starts or the source changes.";
/// Tooltip of the Bookmarks list while a recording is open.
pub(crate) const RECORDING_TOOLTIP: &str = "Bookmarks of this recording, saved in your user state folder (never in an ECU project). They are matched by path, size and modification time; a changed file starts without bookmarks.";

/// Identity of an opened recording file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct RecordingKey {
    /// Canonical path when resolvable, otherwise the path as opened.
    pub(crate) path: String,
    /// File size in bytes.
    pub(crate) size: u64,
    /// Modification time in nanoseconds since the Unix epoch, if known.
    pub(crate) modified_ns: Option<u64>,
}

impl RecordingKey {
    /// Reads the identity of `path` (one `stat`).
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|elapsed| u64::try_from(elapsed.as_nanos()).ok());
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        Ok(Self {
            path: resolved.to_string_lossy().into_owned(),
            size: meta.len(),
            modified_ns,
        })
    }
}

/// Which session the current bookmarks belong to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Scope {
    /// A live capture session (memory only).
    Live,
    /// An opened recording file.
    Recording(RecordingKey),
}

/// One bookmarked row.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Bookmark {
    /// Source that assigned the sequence.
    pub(crate) source: u64,
    /// Event sequence within the source.
    pub(crate) sequence: u64,
    /// Raw clock ticks of the event.
    pub(crate) ticks: u64,
    /// Clock domain of `ticks`.
    pub(crate) domain: u64,
    /// Tick resolution numerator in nanoseconds.
    pub(crate) res_num: u64,
    /// Tick resolution denominator.
    pub(crate) res_den: u64,
    /// Raw CAN identifier.
    pub(crate) id: u32,
    /// Whether the identifier is extended (29 bit).
    pub(crate) extended: bool,
    /// Time since the first frame of the clock domain at bookmark time, when
    /// the Trace could tell. Display hint only; `ticks` is authoritative.
    #[serde(default)]
    pub(crate) rel_ns: Option<i64>,
    /// Optional short note.
    #[serde(default)]
    pub(crate) note: String,
}

/// Removes control characters and truncates to [`MAX_NOTE_CHARS`].
pub(crate) fn sanitize_note(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_NOTE_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Relative-time hint from a Trace `relative_ns` result; `None` unless exact.
pub(crate) fn rel_hint(relative: (i128, bool)) -> Option<i64> {
    relative.1.then(|| i64::try_from(relative.0).ok()).flatten()
}

impl Bookmark {
    /// Creates a bookmark of `event` without a note.
    pub(crate) fn from_event(event: &Observed<CanFrame>, rel_ns: Option<i64>) -> Self {
        Self {
            source: event.id.source.get(),
            sequence: event.id.sequence,
            ticks: event.timestamp.ticks,
            domain: event.timestamp.domain.get(),
            res_num: event.timestamp.resolution.numerator_ns(),
            res_den: event.timestamp.resolution.denominator(),
            id: event.value.id().raw(),
            extended: event.value.id().is_extended(),
            rel_ns,
            note: String::new(),
        }
    }

    fn key(&self) -> (u64, u64) {
        (self.source, self.sequence)
    }

    /// Identifier text, for example `0x123`.
    pub(crate) fn id_text(&self) -> String {
        if self.extended {
            format!("0x{:08X}", self.id)
        } else {
            format!("0x{:X}", self.id)
        }
    }

    /// Time text: relative to the first frame when known, otherwise the raw
    /// clock-domain time marked with `~`.
    pub(crate) fn time_text(&self) -> String {
        if let Some(ns) = self.rel_ns {
            return seconds_text(i128::from(ns));
        }
        let ns =
            u128::from(self.ticks) * u128::from(self.res_num) / u128::from(self.res_den.max(1));
        format!(
            "~{} (clock {})",
            seconds_text(i128::try_from(ns).unwrap_or(i128::MAX)),
            self.domain
        )
    }

    fn sanitized(mut self) -> Option<Self> {
        if self.res_num == 0 || self.res_den == 0 {
            return None;
        }
        self.note = sanitize_note(&self.note);
        Some(self)
    }
}

fn seconds_text(ns: i128) -> String {
    let sign = if ns < 0 { "-" } else { "" };
    let ns = ns.unsigned_abs();
    format!(
        "{sign}{}.{:06} s",
        ns / 1_000_000_000,
        (ns % 1_000_000_000) / 1_000
    )
}

/// Result of adding a bookmark.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AddOutcome {
    /// The bookmark was stored.
    Added,
    /// The row was already bookmarked; nothing changed.
    Duplicate,
    /// [`MAX_BOOKMARKS`] reached; nothing was stored.
    Full,
}

/// What the Trace still holds, for resolving a jump.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Retention {
    /// Oldest sequence in the RAM window.
    pub(crate) ram_oldest: Option<u64>,
    /// Newest sequence in the RAM window.
    pub(crate) ram_newest: Option<u64>,
    /// Oldest sequence still on the disk spill, if there is one.
    pub(crate) spill_oldest: Option<u64>,
    /// The source is a replayed recording whose window slides with playback.
    pub(crate) replay: bool,
}

/// Where a bookmark can be shown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JumpTarget {
    /// In the RAM window; page there.
    Ram(u64),
    /// On the disk spill; the pager serves it (gaps stay labelled).
    Spilled(u64),
    /// Evicted and not on the spill.
    NoLongerRetained,
    /// Replay only: outside the current replay window; seek there first.
    OutsideReplayWindow,
}

impl JumpTarget {
    /// Message for a target that cannot be shown.
    pub(crate) fn failure_text(self) -> Option<&'static str> {
        match self {
            Self::NoLongerRetained => Some("Bookmarked event no longer retained."),
            Self::OutsideReplayWindow => Some(
                "Bookmarked event is outside the current replay window; seek to its time first.",
            ),
            Self::Ram(_) | Self::Spilled(_) => None,
        }
    }
}

/// Resolves the jump target of `sequence`.
pub(crate) fn resolve(sequence: u64, retention: &Retention) -> JumpTarget {
    let outside = if retention.replay {
        JumpTarget::OutsideReplayWindow
    } else {
        JumpTarget::NoLongerRetained
    };
    match (retention.ram_oldest, retention.ram_newest) {
        (Some(oldest), Some(newest)) if (oldest..=newest).contains(&sequence) => {
            JumpTarget::Ram(sequence)
        }
        (Some(oldest), _) if sequence < oldest => match retention.spill_oldest {
            Some(spill) if sequence >= spill && !retention.replay => JumpTarget::Spilled(sequence),
            _ => outside,
        },
        (None, _) => match retention.spill_oldest {
            Some(spill) if sequence >= spill && !retention.replay => JumpTarget::Spilled(sequence),
            _ => outside,
        },
        _ => outside,
    }
}

/// A pending jump requested by the UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct JumpRequest {
    /// Trace view to move.
    pub(crate) panel: Panel,
    /// Bookmarked sequence.
    pub(crate) sequence: u64,
    /// Whether the jump opens the exact source frame of a Fixed row rather
    /// than a bookmark; only the notices differ (REQ-TRACE-072).
    pub(crate) source_frame: bool,
}

impl JumpRequest {
    /// Notice when the view is frozen.
    pub(crate) const fn frozen_text(self) -> &'static str {
        if self.source_frame {
            "Resume the view to page to the source frame; it stays selected."
        } else {
            "Resume the view to jump to this bookmark."
        }
    }

    /// Notice when a whole-history filter or sort serves the view.
    pub(crate) const fn query_text(self) -> &'static str {
        if self.source_frame {
            "Source frame selected; filters/sort unchanged, so the page does not move. \
             Clear them to page to it."
        } else {
            "Clear filters/sort to jump to this bookmark."
        }
    }

    /// Notice when the sequence cannot be paged to.
    pub(crate) fn failure_text(self, target: JumpTarget) -> Option<&'static str> {
        if !self.source_frame {
            return target.failure_text();
        }
        match target {
            JumpTarget::NoLongerRetained => Some("Source frame no longer retained."),
            JumpTarget::OutsideReplayWindow => {
                Some("Source frame is outside the current replay window; seek to its time first.")
            }
            JumpTarget::Ram(_) | JumpTarget::Spilled(_) => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ArchivedRecording {
    key: RecordingKey,
    bookmarks: Vec<Bookmark>,
}

#[derive(Debug, Deserialize, Serialize)]
struct FileModel {
    version: u32,
    recordings: Vec<ArchivedRecording>,
}

/// Shared handle used by both Trace views and the app.
pub(crate) type Shared = Rc<RefCell<BookmarkStore>>;

/// Bookmarks of the current source plus the remembered recordings.
pub(crate) struct BookmarkStore {
    scope: Scope,
    /// Sorted by `(source, sequence)`, unique.
    items: Vec<Bookmark>,
    archive: Vec<ArchivedRecording>,
    path: Option<PathBuf>,
    dirty: bool,
    pending_jump: Option<JumpRequest>,
    message: Option<(String, Instant, Option<Panel>)>,
    /// Recordings this process changed; merged into the file on every save so
    /// entries written by another instance survive.
    touched: Vec<RecordingKey>,
    /// Set when the state file was too large to read: nothing is written.
    persistence_disabled: bool,
    edit: Option<((u64, u64), String)>,
    export_path: String,
    picker: crate::file_picker::FilePicker,
    export_overwrite: bool,
    export_job: Option<mpsc::Receiver<Result<(), String>>>,
}

impl Default for BookmarkStore {
    fn default() -> Self {
        Self {
            scope: Scope::Live,
            items: Vec::new(),
            archive: Vec::new(),
            path: None,
            dirty: false,
            pending_jump: None,
            message: None,
            touched: Vec::new(),
            persistence_disabled: false,
            edit: None,
            export_path: String::new(),
            picker: Default::default(),
            export_overwrite: false,
            export_job: None,
        }
    }
}

impl BookmarkStore {
    /// Creates a shared store.
    pub(crate) fn shared() -> Shared {
        Rc::new(RefCell::new(Self::default()))
    }

    /// The bookmarks of the current source, ordered by sequence.
    #[cfg(test)]
    pub(crate) fn items(&self) -> &[Bookmark] {
        &self.items
    }

    /// Current scope.
    #[cfg(test)]
    pub(crate) fn scope(&self) -> &Scope {
        &self.scope
    }

    /// Whether the row `(source, sequence)` is bookmarked.
    pub(crate) fn contains(&self, source: u64, sequence: u64) -> bool {
        self.items
            .binary_search_by_key(&(source, sequence), Bookmark::key)
            .is_ok()
    }

    /// Adds `bookmark` unless the row is already bookmarked or the cap is hit.
    pub(crate) fn add(&mut self, bookmark: Bookmark) -> AddOutcome {
        let Some(bookmark) = bookmark.sanitized() else {
            return AddOutcome::Full;
        };
        match self
            .items
            .binary_search_by_key(&bookmark.key(), Bookmark::key)
        {
            Ok(_) => AddOutcome::Duplicate,
            Err(_) if self.items.len() >= MAX_BOOKMARKS => AddOutcome::Full,
            Err(position) => {
                self.items.insert(position, bookmark);
                self.changed();
                AddOutcome::Added
            }
        }
    }

    /// Removes a bookmark; returns whether one existed.
    pub(crate) fn remove(&mut self, source: u64, sequence: u64) -> bool {
        match self
            .items
            .binary_search_by_key(&(source, sequence), Bookmark::key)
        {
            Ok(position) => {
                self.items.remove(position);
                self.changed();
                true
            }
            Err(_) => false,
        }
    }

    /// Replaces the note of a bookmark; returns whether it existed.
    pub(crate) fn set_note(&mut self, source: u64, sequence: u64, note: &str) -> bool {
        match self
            .items
            .binary_search_by_key(&(source, sequence), Bookmark::key)
        {
            Ok(position) => {
                self.items[position].note = sanitize_note(note);
                self.changed();
                true
            }
            Err(_) => false,
        }
    }

    /// Adds the row, or removes it if already bookmarked. Returns the message.
    pub(crate) fn toggle(&mut self, bookmark: Bookmark) -> &'static str {
        let (source, sequence) = bookmark.key();
        if self.remove(source, sequence) {
            return "Bookmark removed.";
        }
        match self.add(bookmark) {
            AddOutcome::Added => "Bookmarked.",
            AddOutcome::Duplicate => "Already bookmarked.",
            AddOutcome::Full => "Bookmark limit reached; delete one first.",
        }
    }

    fn changed(&mut self) {
        if let Scope::Recording(key) = &self.scope {
            let key = key.clone();
            self.touch(&key);
            self.dirty = true;
        }
    }

    fn touch(&mut self, key: &RecordingKey) {
        self.touched.retain(|known| known != key);
        self.touched.push(key.clone());
        while self.touched.len() > MAX_RECORDINGS * 2 {
            self.touched.remove(0);
        }
    }

    /// Starts a new live capture session: its bookmarks start empty and those
    /// of the previous session are dropped (recording bookmarks stay saved).
    pub(crate) fn begin_live_session(&mut self) {
        self.switch_scope(Scope::Live);
    }

    /// Changes the active source. The previous recording's bookmarks are
    /// stored; a live session's are dropped. Bookmarks of `scope` are loaded
    /// only when path, size and modification time all match.
    pub(crate) fn switch_scope(&mut self, scope: Scope) {
        self.stash_current();
        self.items.clear();
        self.edit = None;
        self.pending_jump = None;
        if let Scope::Recording(key) = &scope {
            // A file with the same path but another size or time is a
            // different file: its old bookmarks would point at other rows.
            let stale: Vec<RecordingKey> = self
                .archive
                .iter()
                .filter(|entry| entry.key.path == key.path && entry.key != *key)
                .map(|entry| entry.key.clone())
                .collect();
            for old in &stale {
                self.archive.retain(|entry| entry.key != *old);
                self.touch(old);
                self.dirty = true;
            }
            if let Some(entry) = self.archive.iter().find(|entry| entry.key == *key) {
                self.items.clone_from(&entry.bookmarks);
            }
        }
        self.scope = scope;
    }

    fn stash_current(&mut self) {
        let Scope::Recording(key) = &self.scope else {
            return;
        };
        self.archive.retain(|entry| entry.key != *key);
        if !self.items.is_empty() {
            self.archive.push(ArchivedRecording {
                key: key.clone(),
                bookmarks: self.items.clone(),
            });
            while self.archive.len() > MAX_RECORDINGS {
                self.archive.remove(0);
            }
        }
        // Item edits already marked the store dirty; stashing changes nothing.
    }

    /// Requests a jump of `panel` to `sequence`, run by the app next frame.
    pub(crate) fn request_jump(&mut self, panel: Panel, sequence: u64) {
        self.pending_jump = Some(JumpRequest {
            panel,
            sequence,
            source_frame: false,
        });
    }

    /// Requests a page of `panel` at the exact source frame `sequence`.
    pub(crate) fn request_source_jump(&mut self, panel: Panel, sequence: u64) {
        self.pending_jump = Some(JumpRequest {
            panel,
            sequence,
            source_frame: true,
        });
    }

    /// Takes the pending jump request, if any.
    pub(crate) fn take_jump(&mut self) -> Option<JumpRequest> {
        self.pending_jump.take()
    }

    /// Shows `text` next to the toolbar for a few seconds.
    pub(crate) fn notify(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), Instant::now(), None));
    }

    /// Like [`notify`](Self::notify) but shown only in the toolbar of `panel`.
    pub(crate) fn notify_in(&mut self, panel: Panel, text: impl Into<String>) {
        self.message = Some((text.into(), Instant::now(), Some(panel)));
    }

    /// Serializes the full state (all remembered recordings plus the current
    /// one) as compact JSON, trimmed to fit [`MAX_FILE_BYTES`].
    #[cfg(test)]
    pub(crate) fn to_file_bytes(&self) -> Result<Vec<u8>, String> {
        merge_and_trim(Vec::new(), self.snapshot_all())
    }

    #[cfg(test)]
    fn snapshot_all(&self) -> Vec<(RecordingKey, Vec<Bookmark>)> {
        let mut all: Vec<(RecordingKey, Vec<Bookmark>)> = self
            .archive
            .iter()
            .map(|entry| (entry.key.clone(), entry.bookmarks.clone()))
            .collect();
        if let Scope::Recording(key) = &self.scope {
            all.retain(|(known, _)| known != key);
            all.push((key.clone(), self.items.clone()));
        }
        all
    }

    /// Current content of every recording this process changed (empty list =
    /// deleted). Cumulative, so a skipped older save loses nothing.
    fn updates(&self) -> Vec<(RecordingKey, Vec<Bookmark>)> {
        self.touched
            .iter()
            .map(|key| {
                let items = match &self.scope {
                    Scope::Recording(current) if current == key => self.items.clone(),
                    _ => self
                        .archive
                        .iter()
                        .find(|entry| entry.key == *key)
                        .map(|entry| entry.bookmarks.clone())
                        .unwrap_or_default(),
                };
                (key.clone(), items)
            })
            .collect()
    }

    /// Replaces the remembered recordings from state-file bytes. Invalid
    /// bookmarks are dropped, all limits are enforced; a malformed file is an
    /// error and leaves the store unchanged.
    pub(crate) fn load_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.archive = parse_archive(bytes)?;
        Ok(())
    }

    /// Sets the state-file location and loads it. A missing file is normal; an
    /// unreadable one is moved aside (`.bad`) and reported, never overwritten
    /// silently.
    pub(crate) fn attach_file(&mut self, path: PathBuf) -> Option<String> {
        let loaded = match fs::File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|error| error.to_string())
                    .and_then(|_| self.load_bytes(&bytes))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
        self.path = Some(path.clone());
        match loaded {
            Ok(()) => None,
            Err(error) if error == TOO_LARGE => {
                // Not written by this version (it never writes more than the
                // cap): leave it untouched and do not overwrite it.
                self.persistence_disabled = true;
                Some(format!(
                    "Bookmark file is larger than {MAX_FILE_BYTES} bytes and was left untouched; bookmarks are not saved this session."
                ))
            }
            Err(error) => {
                let mut aside = path.clone().into_os_string();
                aside.push(".bad");
                let _ = fs::rename(&path, PathBuf::from(aside));
                Some(format!(
                    "Bookmark file was unreadable ({error}); it was moved aside and bookmarks start empty."
                ))
            }
        }
    }

    /// Writes the state file in the background if something changed.
    pub(crate) fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.persistence_disabled || self.touched.is_empty() {
            return;
        }
        save_in_background(path, self.updates());
    }

    /// CSV text of the current bookmarks (header plus one line per bookmark).
    pub(crate) fn to_csv(&self) -> String {
        let mut out = String::from("sequence,time,can_id,clock_domain,ticks,note\r\n");
        for bookmark in &self.items {
            out.push_str(&format!(
                "{},{},{},{},{},{}\r\n",
                bookmark.sequence,
                csv_field(&bookmark.time_text()),
                bookmark.id_text(),
                bookmark.domain,
                bookmark.ticks,
                csv_field(&bookmark.note)
            ));
        }
        out
    }
}

/// Quotes a CSV field and neutralises spreadsheet formula prefixes.
fn csv_field(text: &str) -> String {
    let guarded = if text.starts_with(['=', '+', '-', '@']) {
        format!("'{text}")
    } else {
        text.to_owned()
    };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// Writes `text` to `path` through the Trace export destination checks (absolute
/// path, no ECU project directory, temporary file then atomic publish).
/// Blocking file access: call off the UI thread.
pub(crate) fn write_csv(path: &Path, text: &str, overwrite: bool) -> Result<(), String> {
    let (target, part) =
        trace_export::check_destination(path, false, overwrite).map_err(|e| e.message())?;
    let written = (|| -> io::Result<()> {
        let mut file = fs::File::create(&part)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&part);
        return Err(format!("Cannot write bookmarks: {error}"));
    }
    trace_export::publish(&part, &target, overwrite).map_err(|error| {
        let _ = fs::remove_file(&part);
        error.message()
    })
}

/// Message of a file over the size cap.
const TOO_LARGE: &str = "bookmark file is too large";

fn parse_archive(bytes: &[u8]) -> Result<Vec<ArchivedRecording>, String> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(TOO_LARGE.into());
    }
    let model: FileModel = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if model.version != FILE_VERSION {
        return Err(format!(
            "unsupported bookmark file version {}",
            model.version
        ));
    }
    let mut archive = Vec::new();
    for entry in model.recordings.into_iter().take(MAX_RECORDINGS) {
        let mut items: Vec<Bookmark> = entry
            .bookmarks
            .into_iter()
            .filter_map(Bookmark::sanitized)
            .collect();
        items.sort_by_key(Bookmark::key);
        items.dedup_by_key(|bookmark| bookmark.key());
        items.truncate(MAX_BOOKMARKS);
        if !items.is_empty() {
            archive.push(ArchivedRecording {
                key: entry.key,
                bookmarks: items,
            });
        }
    }
    Ok(archive)
}

/// Merges `updates` into `existing` (per recording key: an update replaces the
/// entry, an empty update deletes it, other entries stay untouched, a stale
/// entry of the same path with another identity is dropped), then serializes
/// compact JSON, dropping the oldest recordings until it fits the cap.
fn merge_and_trim(
    mut existing: Vec<ArchivedRecording>,
    updates: Vec<(RecordingKey, Vec<Bookmark>)>,
) -> Result<Vec<u8>, String> {
    for (key, bookmarks) in updates {
        if bookmarks.is_empty() {
            existing.retain(|entry| entry.key != key);
        } else {
            existing.retain(|entry| entry.key.path != key.path);
            existing.push(ArchivedRecording { key, bookmarks });
        }
    }
    while existing.len() > MAX_RECORDINGS {
        existing.remove(0);
    }
    loop {
        let bytes = serde_json::to_vec(&FileModel {
            version: FILE_VERSION,
            recordings: existing.clone(),
        })
        .map_err(|error| error.to_string())?;
        if bytes.len() as u64 <= MAX_FILE_BYTES || existing.is_empty() {
            return Ok(bytes);
        }
        existing.remove(0);
    }
}

/// Serialises writers inside this process; `last` is the newest ticket written.
static SAVE_LOCK: Mutex<u64> = Mutex::new(0);
static SAVE_TICKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn save_in_background(path: PathBuf, updates: Vec<(RecordingKey, Vec<Bookmark>)>) {
    let ticket = SAVE_TICKET.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let spawned = std::thread::Builder::new()
        .name("bookmark-save".into())
        .spawn(move || {
            let Ok(mut last) = SAVE_LOCK.lock() else {
                return;
            };
            // Updates are cumulative, so a superseded save can be skipped.
            if ticket < *last {
                return;
            }
            *last = ticket;
            // Best effort: a failed save only loses bookmarks of this change.
            let _ = save_merged(&path, updates);
        });
    drop(spawned);
}

/// Re-reads the file under an advisory lock (`<file>.lock`, also excluding
/// other instances), merges `updates` into it and replaces it atomically.
/// Entries of recordings this process did not change are kept as found. The
/// lock is advisory and best effort: where the platform refuses it, the merge
/// still narrows the lost-update window to the read-merge-rename interval.
pub(crate) fn save_merged(
    path: &Path,
    updates: Vec<(RecordingKey, Vec<Bookmark>)>,
) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(directory)?;
    let mut lock_name = path.as_os_str().to_owned();
    lock_name.push(".lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PathBuf::from(lock_name))?;
    let _ = lock.lock();
    let existing = match fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
            match parse_archive(&bytes) {
                Ok(archive) => archive,
                Err(error) if error == TOO_LARGE => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, error));
                }
                Err(_) => {
                    let mut aside = path.as_os_str().to_owned();
                    aside.push(".bad");
                    let _ = fs::rename(path, PathBuf::from(aside));
                    Vec::new()
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let bytes = merge_and_trim(existing, updates)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    save_file(path, &bytes)
}

pub(crate) fn save_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

// --- egui hooks -------------------------------------------------------------

fn marker_color(visuals: &egui::Visuals) -> egui::Color32 {
    visuals.warn_fg_color
}

/// Draws the bookmark marker inside a Sequence cell. Painted only: the cell's
/// text and accessible name are unchanged.
pub(crate) fn paint_marker(ui: &egui::Ui, cell: egui::Rect) {
    let center = egui::pos2(cell.right() - 7.0, cell.center().y);
    ui.painter()
        .circle_filled(center, 3.0, marker_color(ui.visuals()));
}

impl BookmarkStore {
    /// Toggles the bookmark of `event` and reports through the notice line.
    pub(crate) fn toggle_event(
        &mut self,
        panel: Panel,
        event: &Observed<CanFrame>,
        rel_ns: Option<i64>,
    ) {
        let text = self.toggle(Bookmark::from_event(event, rel_ns));
        self.notify_in(panel, text);
    }

    /// Ctrl+B on the selected row of the Trace view under the pointer.
    pub(crate) fn shortcut(
        &mut self,
        ctx: &egui::Context,
        panel: Panel,
        active: bool,
        selected: Option<(&Observed<CanFrame>, Option<i64>)>,
    ) {
        if !active || ctx.egui_wants_keyboard_input() {
            return;
        }
        let pressed = ctx.input_mut(|input| {
            input.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND,
                egui::Key::B,
            ))
        });
        if pressed {
            if let Some((event, rel)) = selected {
                self.toggle_event(panel, event, rel);
            } else {
                self.notify_in(
                    panel,
                    "Select a row first, then press Ctrl+B to bookmark it.",
                );
            }
        }
    }

    /// Context-menu entry and Inspector button share this label logic.
    pub(crate) fn action_label(&self, event: &Observed<CanFrame>) -> &'static str {
        if self.contains(event.id.source.get(), event.id.sequence) {
            "Remove bookmark (Ctrl+B)"
        } else {
            "Bookmark row (Ctrl+B)"
        }
    }

    /// Button used by the row context menu and the Inspector.
    pub(crate) fn action_button(
        &mut self,
        ui: &mut egui::Ui,
        panel: Panel,
        event: &Observed<CanFrame>,
        rel_ns: Option<i64>,
    ) -> bool {
        let clicked = ui.button(self.action_label(event)).clicked();
        if clicked {
            self.toggle_event(panel, event, rel_ns);
        }
        clicked
    }

    /// Toolbar tail: the notice line and, only once a bookmark exists, the
    /// Bookmarks list. No bookmark means no new focusable control.
    pub(crate) fn toolbar(&mut self, ui: &mut egui::Ui, panel: Panel) {
        self.poll_export();
        if self.items.is_empty() {
            return;
        }
        let tooltip = match self.scope {
            Scope::Live => LIVE_TOOLTIP,
            Scope::Recording(_) => RECORDING_TOOLTIP,
        };
        let label = format!("Bookmarks ({})", self.items.len());
        let menu = ui.menu_button(label, |ui| self.list_ui(ui, panel));
        let response = menu.response.on_hover_text(tooltip);
        if panel == Panel::ComparisonTrace {
            response.accessible_name("Comparison Bookmarks");
        }
    }

    /// Draws transient feedback without changing the controls' layout.
    pub(crate) fn status(&mut self, ui: &mut egui::Ui, panel: Panel) {
        if let Some((text, at, target)) = &self.message {
            if at.elapsed() < Duration::from_secs(MESSAGE_SECONDS) {
                if target.is_none_or(|target| target == panel) {
                    ui.label(text);
                }
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            } else {
                self.message = None;
            }
        }
    }

    fn poll_export(&mut self) {
        let Some(receiver) = &self.export_job else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => {
                self.export_job = None;
                self.notify(match result {
                    Ok(()) => "Bookmarks exported as CSV.".to_owned(),
                    Err(error) => error,
                });
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.export_job = None;
                self.notify("Bookmark export stopped unexpectedly.");
            }
        }
    }

    fn start_export(&mut self) {
        if self.export_job.is_some() {
            return;
        }
        let path = PathBuf::from(self.export_path.trim());
        let text = self.to_csv();
        let overwrite = self.export_overwrite;
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("bookmark-export".into())
            .spawn(move || {
                let _ = sender.send(write_csv(&path, &text, overwrite));
            });
        match spawned {
            Ok(_) => self.export_job = Some(receiver),
            Err(error) => self.notify(format!("Cannot start bookmark export: {error}")),
        }
    }

    fn list_ui(&mut self, ui: &mut egui::Ui, panel: Panel) {
        let mut jump = None;
        let mut delete = None;
        let mut begin_edit = None;
        let mut commit = None;
        let mut cancel = false;
        egui::ScrollArea::vertical()
            .max_height(260.0)
            .show(ui, |ui| {
                for bookmark in &self.items {
                    let key = bookmark.key();
                    ui.push_id(key, |ui| {
                        ui.horizontal(|ui| {
                            ui.monospace(format!(
                                "{}  {}",
                                bookmark.time_text(),
                                bookmark.id_text()
                            ));
                            if !bookmark.note.is_empty() {
                                ui.label(&bookmark.note);
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui
                                .add(small_icon_button(ToolbarIcon::Target, "Jump"))
                                .clicked()
                            {
                                jump = Some(key);
                            }
                            if ui
                                .add(small_icon_button(ToolbarIcon::Edit, "Edit note"))
                                .clicked()
                            {
                                begin_edit = Some((key, bookmark.note.clone()));
                            }
                            if ui
                                .add(small_icon_button(ToolbarIcon::Delete, "Delete"))
                                .clicked()
                            {
                                delete = Some(key);
                            }
                        });
                        if let Some((edit_key, text)) = &mut self.edit {
                            if *edit_key == key {
                                ui.horizontal(|ui| {
                                    let field = ui.add(
                                        egui::TextEdit::singleline(text)
                                            .char_limit(MAX_NOTE_CHARS)
                                            .hint_text("Short note"),
                                    );
                                    let enter = field.lost_focus()
                                        && ui.input(|input| input.key_pressed(egui::Key::Enter));
                                    if ui
                                        .add(small_icon_button(ToolbarIcon::Save, "Save"))
                                        .clicked()
                                        || enter
                                    {
                                        commit = Some((key, text.clone()));
                                    }
                                    if ui
                                        .add(small_icon_button(ToolbarIcon::Close, "Cancel"))
                                        .clicked()
                                    {
                                        cancel = true;
                                    }
                                });
                            }
                        }
                        ui.separator();
                    });
                }
            });
        if let Some(key) = jump {
            self.request_jump(panel, key.1);
            ui.close();
        }
        if let Some(key) = delete {
            self.remove(key.0, key.1);
        }
        if let Some(edit) = begin_edit {
            self.edit = Some(edit);
        }
        if let Some((key, text)) = commit {
            self.set_note(key.0, key.1, &text);
            self.edit = None;
        }
        if cancel {
            self.edit = None;
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.export_path)
                    .hint_text("Absolute path of the CSV file")
                    .desired_width(220.0),
            );
            self.picker
                .browse(ui, &mut self.export_path, "Choose CSV export file", || {
                    craft_dialogs::FileDialog::save().filter("CSV", &["csv"])
                });
            ui.checkbox(&mut self.export_overwrite, "Replace");
            let ready = !self.export_path.trim().is_empty() && self.export_job.is_none();
            if ui
                .add_enabled(ready, icon_button(ToolbarIcon::Export, "Export CSV"))
                .clicked()
            {
                self.start_export();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bookmark(sequence: u64) -> Bookmark {
        Bookmark {
            source: 1,
            sequence,
            ticks: sequence * 1000,
            domain: 7,
            res_num: 1000,
            res_den: 1,
            id: 0x123,
            extended: false,
            rel_ns: Some(i64::try_from(sequence).unwrap() * 1_000_000),
            note: String::new(),
        }
    }

    fn key(name: &str, size: u64) -> RecordingKey {
        RecordingKey {
            path: name.to_owned(),
            size,
            modified_ns: Some(10),
        }
    }

    #[test]
    fn add_remove_and_dedupe_keep_a_sorted_unique_list() {
        let mut store = BookmarkStore::default();
        assert_eq!(store.add(bookmark(5)), AddOutcome::Added);
        assert_eq!(store.add(bookmark(2)), AddOutcome::Added);
        assert_eq!(store.add(bookmark(5)), AddOutcome::Duplicate);
        let order: Vec<u64> = store.items().iter().map(|b| b.sequence).collect();
        assert_eq!(order, [2, 5]);
        assert!(store.contains(1, 5) && !store.contains(2, 5));
        assert!(store.remove(1, 5));
        assert!(!store.remove(1, 5));
        assert_eq!(store.items().len(), 1);
    }

    #[test]
    fn toggle_adds_then_removes_and_cap_is_enforced() {
        let mut store = BookmarkStore::default();
        assert_eq!(store.toggle(bookmark(1)), "Bookmarked.");
        assert_eq!(store.toggle(bookmark(1)), "Bookmark removed.");
        for sequence in 0..MAX_BOOKMARKS as u64 {
            assert_eq!(store.add(bookmark(sequence)), AddOutcome::Added);
        }
        assert_eq!(store.add(bookmark(10_000)), AddOutcome::Full);
        assert_eq!(store.items().len(), MAX_BOOKMARKS);
    }

    #[test]
    fn notes_are_truncated_and_stripped_of_control_characters() {
        let mut store = BookmarkStore::default();
        store.add(bookmark(1));
        let long = format!("a\nb\t{}", "x".repeat(200));
        assert!(store.set_note(1, 1, &long));
        let note = &store.items()[0].note;
        assert_eq!(note.chars().count(), MAX_NOTE_CHARS);
        assert!(!note.contains('\n') && !note.contains('\t'));
        assert!(!store.set_note(1, 99, "missing"));
    }

    #[test]
    fn jump_resolution_covers_ram_spill_and_eviction() {
        let live = Retention {
            ram_oldest: Some(100),
            ram_newest: Some(200),
            spill_oldest: Some(50),
            replay: false,
        };
        assert_eq!(resolve(150, &live), JumpTarget::Ram(150));
        assert_eq!(resolve(100, &live), JumpTarget::Ram(100));
        assert_eq!(resolve(60, &live), JumpTarget::Spilled(60));
        assert_eq!(resolve(10, &live), JumpTarget::NoLongerRetained);
        assert_eq!(resolve(201, &live), JumpTarget::NoLongerRetained);
        let no_spill = Retention {
            spill_oldest: None,
            ..live
        };
        assert_eq!(resolve(60, &no_spill), JumpTarget::NoLongerRetained);
        assert_eq!(
            JumpTarget::NoLongerRetained.failure_text(),
            Some("Bookmarked event no longer retained.")
        );
        let empty = Retention::default();
        assert_eq!(resolve(1, &empty), JumpTarget::NoLongerRetained);
        let only_spill = Retention {
            spill_oldest: Some(1),
            ..empty
        };
        assert_eq!(resolve(1, &only_spill), JumpTarget::Spilled(1));
    }

    #[test]
    fn replay_outside_the_window_asks_for_a_seek() {
        let replay = Retention {
            ram_oldest: Some(100),
            ram_newest: Some(200),
            spill_oldest: None,
            replay: true,
        };
        assert_eq!(resolve(150, &replay), JumpTarget::Ram(150));
        assert_eq!(resolve(5, &replay), JumpTarget::OutsideReplayWindow);
        assert_eq!(resolve(500, &replay), JumpTarget::OutsideReplayWindow);
        assert!(JumpTarget::OutsideReplayWindow.failure_text().is_some());
    }

    #[test]
    fn persistence_round_trips_per_recording() {
        let mut store = BookmarkStore::default();
        store.switch_scope(Scope::Recording(key("/a.pcapng", 10)));
        store.add(bookmark(3));
        store.set_note(1, 3, "ignition on");
        let bytes = store.to_file_bytes().unwrap();

        let mut fresh = BookmarkStore::default();
        fresh.load_bytes(&bytes).unwrap();
        fresh.switch_scope(Scope::Recording(key("/a.pcapng", 10)));
        assert_eq!(fresh.items().len(), 1);
        assert_eq!(fresh.items()[0].note, "ignition on");
        assert_eq!(fresh.items()[0], store.items()[0]);
    }

    #[test]
    fn a_different_or_changed_file_does_not_inherit_bookmarks() {
        let mut store = BookmarkStore::default();
        store.switch_scope(Scope::Recording(key("/a.pcapng", 10)));
        store.add(bookmark(3));
        store.switch_scope(Scope::Recording(key("/b.pcapng", 10)));
        assert!(store.items().is_empty());
        // Same path, different size: a changed file, so the old rows are void.
        store.switch_scope(Scope::Recording(key("/a.pcapng", 11)));
        assert!(store.items().is_empty());
        store.switch_scope(Scope::Recording(key("/a.pcapng", 10)));
        assert!(store.items().is_empty(), "stale entry must be discarded");
        // Same path, different modification time.
        let mut other = key("/c.pcapng", 5);
        store.switch_scope(Scope::Recording(other.clone()));
        store.add(bookmark(1));
        other.modified_ns = Some(11);
        store.switch_scope(Scope::Recording(other));
        assert!(store.items().is_empty());
    }

    #[test]
    fn switching_back_to_the_same_recording_restores_its_bookmarks() {
        let mut store = BookmarkStore::default();
        store.switch_scope(Scope::Recording(key("/a.pcapng", 10)));
        store.add(bookmark(3));
        store.switch_scope(Scope::Live);
        assert!(store.items().is_empty());
        store.switch_scope(Scope::Recording(key("/a.pcapng", 10)));
        assert_eq!(store.items().len(), 1);
    }

    #[test]
    fn a_new_live_session_clears_live_bookmarks_and_never_persists_them() {
        let mut store = BookmarkStore::default();
        store.add(bookmark(1));
        assert!(!store.dirty, "live bookmarks never mark the file dirty");
        let bytes = store.to_file_bytes().unwrap();
        let model: FileModel = serde_json::from_slice(&bytes).unwrap();
        assert!(model.recordings.is_empty());
        store.begin_live_session();
        assert!(store.items().is_empty());
        assert_eq!(store.scope(), &Scope::Live);
    }

    #[test]
    fn closing_a_recording_keeps_its_saved_bookmarks_but_clears_the_view() {
        let mut store = BookmarkStore::default();
        store.switch_scope(Scope::Recording(key("/a.pcapng", 10)));
        store.add(bookmark(3));
        store.begin_live_session();
        assert!(store.items().is_empty());
        let model: FileModel = serde_json::from_slice(&store.to_file_bytes().unwrap()).unwrap();
        assert_eq!(model.recordings.len(), 1);
    }

    #[test]
    fn loading_enforces_limits_and_rejects_bad_files() {
        let mut store = BookmarkStore::default();
        assert!(store.load_bytes(b"not json").is_err());
        assert!(store
            .load_bytes(br#"{"version":99,"recordings":[]}"#)
            .is_err());
        let mut bad = bookmark(1);
        bad.res_den = 0;
        let mut long_note = bookmark(2);
        long_note.note = "n".repeat(500);
        let model = FileModel {
            version: FILE_VERSION,
            recordings: vec![ArchivedRecording {
                key: key("/a", 1),
                bookmarks: vec![bad, long_note.clone(), long_note],
            }],
        };
        store
            .load_bytes(&serde_json::to_vec(&model).unwrap())
            .unwrap();
        store.switch_scope(Scope::Recording(key("/a", 1)));
        assert_eq!(
            store.items().len(),
            1,
            "zero resolution dropped, duplicate merged"
        );
        assert_eq!(store.items()[0].note.chars().count(), MAX_NOTE_CHARS);
        let huge = vec![b' '; (MAX_FILE_BYTES + 1) as usize];
        assert!(store.load_bytes(&huge).is_err());
    }

    #[test]
    fn recording_memory_is_bounded() {
        let mut store = BookmarkStore::default();
        for index in 0..(MAX_RECORDINGS as u64 + 5) {
            store.switch_scope(Scope::Recording(key(&format!("/r{index}"), 1)));
            store.add(bookmark(1));
        }
        store.begin_live_session();
        assert_eq!(store.archive.len(), MAX_RECORDINGS);
        assert!(store.archive.iter().all(|entry| entry.key.path != "/r0"));
    }

    #[test]
    fn state_file_round_trips_on_disk_and_bad_files_are_moved_aside() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state").join(FILE_NAME);
        let mut store = BookmarkStore::default();
        store.switch_scope(Scope::Recording(key("/a", 1)));
        store.add(bookmark(4));
        save_file(&path, &store.to_file_bytes().unwrap()).unwrap();

        let mut fresh = BookmarkStore::default();
        assert_eq!(fresh.attach_file(path.clone()), None);
        fresh.switch_scope(Scope::Recording(key("/a", 1)));
        assert_eq!(fresh.items().len(), 1);

        fs::write(&path, b"garbage").unwrap();
        let mut broken = BookmarkStore::default();
        assert!(broken.attach_file(path.clone()).is_some());
        assert!(!path.exists());
        assert!(path.with_file_name(format!("{FILE_NAME}.bad")).exists());

        let mut missing = BookmarkStore::default();
        assert_eq!(
            missing.attach_file(directory.path().join("none.json")),
            None
        );
    }

    #[test]
    fn recording_key_reflects_size_and_time_of_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.bin");
        fs::write(&path, b"abc").unwrap();
        let first = RecordingKey::of(&path).unwrap();
        assert_eq!(first.size, 3);
        fs::write(&path, b"abcdef").unwrap();
        let second = RecordingKey::of(&path).unwrap();
        assert_ne!(first, second);
        assert!(RecordingKey::of(&directory.path().join("missing")).is_err());
    }

    #[test]
    fn csv_has_header_rows_quoting_and_formula_guard() {
        let mut store = BookmarkStore::default();
        store.add(bookmark(2));
        store.set_note(1, 2, "=SUM(A1), \"quoted\"");
        let csv = store.to_csv();
        let mut lines = csv.lines();
        assert_eq!(
            lines.next(),
            Some("sequence,time,can_id,clock_domain,ticks,note")
        );
        assert_eq!(
            lines.next(),
            Some("2,0.002000 s,0x123,7,2000,\"'=SUM(A1), \"\"quoted\"\"\"")
        );
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn csv_export_uses_the_trace_export_destination_checks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("marks.csv");
        write_csv(&path, "a\r\n", false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\r\n");
        let error = write_csv(&path, "b\r\n", false).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        write_csv(&path, "c\r\n", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "c\r\n");
        assert!(write_csv(Path::new("relative.csv"), "x", false).is_err());
        let leftovers = fs::read_dir(directory.path()).unwrap().count();
        assert_eq!(leftovers, 1, "no temporary file remains");
    }

    #[test]
    fn time_text_prefers_the_relative_hint_and_marks_raw_clock_time() {
        let mut mark = bookmark(3);
        assert_eq!(mark.time_text(), "0.003000 s");
        mark.rel_ns = None;
        assert_eq!(mark.time_text(), "~0.003000 s (clock 7)");
        assert_eq!(rel_hint((5, true)), Some(5));
        assert_eq!(rel_hint((5, false)), None);
        assert_eq!(mark.id_text(), "0x123");
        mark.extended = true;
        assert_eq!(mark.id_text(), "0x00000123");
    }

    #[test]
    fn source_frame_jumps_use_their_own_notices() {
        let mut store = BookmarkStore::default();
        store.request_source_jump(Panel::Trace, 9);
        let request = store.take_jump().unwrap();
        assert!(request.source_frame && request.sequence == 9);
        assert!(request.query_text().contains("filters/sort unchanged"));
        assert!(request.frozen_text().contains("source frame"));
        assert_eq!(
            request.failure_text(JumpTarget::NoLongerRetained),
            Some("Source frame no longer retained.")
        );
        assert_eq!(request.failure_text(JumpTarget::Ram(9)), None);
        store.request_jump(Panel::Trace, 9);
        let bookmark = store.take_jump().unwrap();
        assert!(!bookmark.source_frame);
        assert_eq!(
            bookmark.failure_text(JumpTarget::NoLongerRetained),
            JumpTarget::NoLongerRetained.failure_text()
        );
    }

    #[test]
    fn jump_requests_are_taken_once() {
        let mut store = BookmarkStore::default();
        store.request_jump(Panel::Trace, 4);
        assert_eq!(store.take_jump().map(|r| r.sequence), Some(4));
        assert_eq!(store.take_jump(), None);
        store.request_jump(Panel::Trace, 4);
        store.switch_scope(Scope::Live);
        assert_eq!(store.take_jump(), None, "a source change cancels the jump");
    }

    fn worst_bookmark(sequence: u64) -> Bookmark {
        Bookmark {
            source: u64::MAX,
            sequence: u64::MAX - sequence,
            ticks: u64::MAX,
            domain: u64::MAX,
            res_num: u64::MAX,
            res_den: u64::MAX,
            id: u32::MAX,
            extended: true,
            rel_ns: Some(i64::MIN),
            note: "\u{10FFFF}".repeat(MAX_NOTE_CHARS),
        }
    }

    #[test]
    fn worst_case_state_is_compact_and_fits_the_load_cap() {
        let all: Vec<(RecordingKey, Vec<Bookmark>)> = (0..MAX_RECORDINGS as u64)
            .map(|index| {
                (
                    RecordingKey {
                        path: format!("/{index}/{}", "p".repeat(200)),
                        size: u64::MAX,
                        modified_ns: Some(u64::MAX),
                    },
                    (0..MAX_BOOKMARKS as u64).map(worst_bookmark).collect(),
                )
            })
            .collect();
        let bytes = merge_and_trim(Vec::new(), all).unwrap();
        assert!(
            bytes.len() as u64 <= MAX_FILE_BYTES,
            "{} bytes exceed the load cap",
            bytes.len()
        );
        assert!(!bytes.contains(&b'\n'), "compact JSON");
        let mut store = BookmarkStore::default();
        store.load_bytes(&bytes).expect("own file must load again");
        assert!(!store.archive.is_empty());
    }

    #[test]
    fn trimming_drops_the_oldest_recordings_when_the_cap_is_exceeded() {
        let huge_path = "x".repeat(MAX_FILE_BYTES as usize / 4);
        let all: Vec<(RecordingKey, Vec<Bookmark>)> = (0..6)
            .map(|index| (key(&format!("{index}{huge_path}"), 1), vec![bookmark(1)]))
            .collect();
        let bytes = merge_and_trim(Vec::new(), all).unwrap();
        assert!(bytes.len() as u64 <= MAX_FILE_BYTES);
        let kept = parse_archive(&bytes).unwrap();
        assert!(kept.len() < 6 && !kept.is_empty());
        assert!(kept.last().unwrap().key.path.starts_with('5'));
    }

    #[test]
    fn saving_merges_with_entries_written_by_another_instance() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        // Instance B wrote a recording meanwhile.
        save_merged(&path, vec![(key("/b", 1), vec![bookmark(9)])]).unwrap();
        // Instance A only changed /a and deleted nothing else.
        let mut a = BookmarkStore::default();
        a.attach_file(path.clone());
        assert!(a.archive.len() == 1);
        a.archive.clear(); // A started before B wrote.
        a.switch_scope(Scope::Recording(key("/a", 1)));
        a.add(bookmark(3));
        a.flush();
        assert!(a.touched.len() == 1);
        save_merged(&path, a.updates()).unwrap();
        let merged = parse_archive(&fs::read(&path).unwrap()).unwrap();
        let paths: Vec<&str> = merged.iter().map(|e| e.key.path.as_str()).collect();
        assert_eq!(paths, ["/b", "/a"]);
        // Deleting A's last bookmark removes only A's entry.
        a.remove(1, 3);
        save_merged(&path, a.updates()).unwrap();
        let merged = parse_archive(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].key.path, "/b");
    }

    #[test]
    fn stashing_alone_never_marks_the_store_dirty_and_oversized_files_are_kept() {
        let mut store = BookmarkStore::default();
        store.switch_scope(Scope::Recording(key("/a", 1)));
        assert!(!store.dirty);
        store.switch_scope(Scope::Live);
        assert!(!store.dirty, "no change, no write");
        store.switch_scope(Scope::Recording(key("/a", 1)));
        store.add(bookmark(1));
        assert!(store.dirty);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        fs::write(&path, vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
        let mut big = BookmarkStore::default();
        assert!(big.attach_file(path.clone()).is_some());
        assert!(path.exists(), "oversized file is not moved to .bad");
        assert!(big.persistence_disabled);
    }
}
