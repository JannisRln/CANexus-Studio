//! Write Console: a chronological, read-only message console (DEV-025).
//!
//! The model ([`WriteConsole`]) is headless and independent of egui. It is fed
//! only by GUI-thread events and never from the acquisition thread, so it needs
//! no locking and never blocks capture. The widget ([`show`]) is a virtualized
//! list that only reads the model; live counters belong in Bus Statistics.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, StatusKind},
    TypographyRole,
};
use chrono::{DateTime, Local};
use eframe::egui;

/// Maximum number of retained entries; the oldest entry is evicted first.
pub(crate) const CAPACITY: usize = 10_000;

/// Maximum retained bytes of one message text; longer text is truncated.
pub(crate) const MAX_TEXT_BYTES: usize = 4096;

/// Message severity. Never conveyed by color alone in the UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    /// Every severity in display order.
    pub(crate) const ALL: [Self; 3] = [Self::Info, Self::Warning, Self::Error];

    const fn index(self) -> usize {
        match self {
            Self::Info => 0,
            Self::Warning => 1,
            Self::Error => 2,
        }
    }

    /// Text label shown next to the cue.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Error => "Error",
        }
    }

    /// Non-color cue so severity stays distinguishable without color.
    pub(crate) const fn cue(self) -> &'static str {
        match self {
            Self::Info => "(i)",
            Self::Warning => "(!)",
            Self::Error => "(x)",
        }
    }

    fn status_kind(self) -> StatusKind {
        match self {
            Self::Info => StatusKind::Info,
            Self::Warning => StatusKind::Warning,
            Self::Error => StatusKind::Error,
        }
    }
}

/// One console message.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    /// Monotonic sequence number, unique for the console lifetime.
    pub(crate) seq: u64,
    /// Time since the console was created.
    pub(crate) elapsed: Duration,
    /// Local wall-clock time of the event.
    pub(crate) wall: DateTime<Local>,
    pub(crate) severity: Severity,
    /// Subsystem name such as "Measurement" or "Project".
    pub(crate) source: Cow<'static, str>,
    pub(crate) text: String,
}

/// Severity and text filter of one console view.
#[derive(Clone, Debug)]
pub(crate) struct Filter {
    /// Visible severities, indexed like [`Severity::ALL`].
    pub(crate) show: [bool; 3],
    /// Case-insensitive substring matched against source and text.
    pub(crate) text: String,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            show: [true; 3],
            text: String::new(),
        }
    }
}

impl Filter {
    /// Whether `entry` passes the severity and text filter.
    pub(crate) fn matches(&self, entry: &Entry) -> bool {
        if !self.show[entry.severity.index()] {
            return false;
        }
        let needle = self.text.trim();
        needle.is_empty()
            || contains_ci(&entry.source, needle)
            || contains_ci(entry.text.as_str(), needle)
    }

    fn is_identity(&self) -> bool {
        self.show.iter().all(|shown| *shown) && self.text.trim().is_empty()
    }
}

/// ASCII-case-insensitive substring test without allocating.
fn contains_ci(haystack: &str, needle: &str) -> bool {
    let (haystack, needle) = (haystack.as_bytes(), needle.as_bytes());
    needle.is_empty()
        || haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Bounded ring buffer of console entries.
#[derive(Debug)]
pub(crate) struct WriteConsole {
    entries: VecDeque<Entry>,
    capacity: usize,
    next_seq: u64,
    evicted: u64,
    counts: [usize; 3],
    started: Instant,
}

impl Default for WriteConsole {
    fn default() -> Self {
        Self::with_capacity(CAPACITY)
    }
}

impl WriteConsole {
    /// Creates a console retaining at most `capacity` (at least one) entries.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            entries: VecDeque::with_capacity(capacity.min(256)),
            capacity,
            next_seq: 0,
            evicted: 0,
            counts: [0; 3],
            started: Instant::now(),
        }
    }

    /// Appends a message, evicting the oldest entry when full.
    pub(crate) fn push(
        &mut self,
        severity: Severity,
        source: impl Into<Cow<'static, str>>,
        text: impl Into<String>,
    ) {
        let mut text = text.into();
        if text.len() > MAX_TEXT_BYTES {
            let mut end = MAX_TEXT_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        if self.entries.len() == self.capacity {
            if let Some(old) = self.entries.pop_front() {
                self.counts[old.severity.index()] -= 1;
                self.evicted += 1;
            }
        }
        self.counts[severity.index()] += 1;
        self.entries.push_back(Entry {
            seq: self.next_seq,
            elapsed: self.started.elapsed(),
            wall: Local::now(),
            severity,
            source: source.into(),
            text,
        });
        self.next_seq += 1;
    }

    /// Entries from oldest to newest.
    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = &Entry> + ExactSizeIterator {
        self.entries.iter()
    }

    /// Texts of one source from oldest to newest.
    #[cfg(test)]
    pub(crate) fn texts(&self, source: &str) -> Vec<String> {
        let entries = self.iter().filter(|entry| entry.source == source);
        entries.map(|entry| entry.text.clone()).collect()
    }

    /// Entry at `index` counted from the oldest retained one.
    pub(crate) fn get(&self, index: usize) -> Option<&Entry> {
        self.entries.get(index)
    }

    /// Number of retained entries.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no entry is retained.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Retained entries of `severity`.
    pub(crate) fn count(&self, severity: Severity) -> usize {
        self.counts[severity.index()]
    }

    /// Entries dropped because the buffer was full (not counting `clear`).
    pub(crate) fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Removes all entries; sequence numbers keep increasing.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.counts = [0; 3];
    }

    /// Entries passing `filter`, oldest first.
    pub(crate) fn filtered<'a>(&'a self, filter: &'a Filter) -> impl Iterator<Item = &'a Entry> {
        self.entries
            .iter()
            .filter(move |entry| filter.matches(entry))
    }
}

/// Maximum lines of one script run forwarded to the console; the rest is
/// summarized so a flooding script cannot monopolize the ring buffer.
pub(crate) const MAX_SCRIPT_LINES_PER_RUN: usize = 200;

/// Splits the stdout/stderr chunks of one script run into console lines.
///
/// Keeps one bounded partial-line buffer per stream, forwards at most
/// [`MAX_SCRIPT_LINES_PER_RUN`] lines and counts the rest.
#[derive(Debug, Default)]
pub(crate) struct RunLines {
    partial: [Vec<u8>; 2],
    forwarded: usize,
    suppressed: u64,
    done: bool,
}

impl RunLines {
    fn line(&mut self, stream: usize, bytes: &[u8], emit: &mut dyn FnMut(Severity, String)) {
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim_end_matches(['\r', '\n']);
        if text.trim().is_empty() {
            return;
        }
        if self.forwarded >= MAX_SCRIPT_LINES_PER_RUN {
            self.suppressed += 1;
            return;
        }
        self.forwarded += 1;
        emit(
            if stream == 0 {
                Severity::Info
            } else {
                Severity::Warning
            },
            text.to_owned(),
        );
    }

    /// Feeds one chunk of `stream` (0 = stdout, 1 = stderr).
    pub(crate) fn feed(
        &mut self,
        stream: usize,
        chunk: &[u8],
        emit: &mut dyn FnMut(Severity, String),
    ) {
        let stream = stream.min(1);
        for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
            let mut parts = piece.chunks(MAX_TEXT_BYTES).peekable();
            while let Some(part) = parts.next() {
                self.partial[stream].extend_from_slice(part);
                let complete = parts.peek().is_none() && part.ends_with(b"\n");
                if complete || self.partial[stream].len() >= MAX_TEXT_BYTES {
                    let line = std::mem::take(&mut self.partial[stream]);
                    self.line(stream, &line, emit);
                }
            }
        }
    }

    /// Flushes both partial lines at the end of the run and returns the number
    /// of lines that were not forwarded. Later calls return zero.
    pub(crate) fn finish(&mut self, emit: &mut dyn FnMut(Severity, String)) -> u64 {
        if self.done {
            return 0;
        }
        self.done = true;
        for stream in 0..2 {
            let line = std::mem::take(&mut self.partial[stream]);
            self.line(stream, &line, emit);
        }
        self.suppressed
    }
}

/// Last observed application state, used to turn changes into messages.
///
/// Compares by value once per GUI frame and allocates only when a message is
/// actually emitted.
#[derive(Debug, Default)]
pub(crate) struct Observer {
    layout: Option<String>,
    error: Option<String>,
    workspace: Option<String>,
    project_error: Option<String>,
    measurement: bool,
    recording: RecordingStage,
    project: Option<String>,
    loss: bool,
}

/// Coarse recording lifecycle used for transition messages.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum RecordingStage {
    #[default]
    Idle,
    Active,
    Finalizing,
    Complete,
    Failed,
}

/// Application state sampled on the GUI thread for [`Observer::observe`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Observed<'a> {
    pub(crate) layout_message: Option<&'a str>,
    /// Application or capture error currently shown.
    pub(crate) error: Option<&'a str>,
    /// Latest project save/workspace feedback and its severity.
    pub(crate) workspace_message: Option<(&'a str, Severity)>,
    pub(crate) project_error: Option<&'a str>,
    pub(crate) measurement_active: bool,
    pub(crate) recording: RecordingStage,
    pub(crate) recording_error: Option<&'a str>,
    /// Frames, lost frames and place of the finished recording.
    pub(crate) recording_result: Option<(u64, u64, &'a std::path::Path)>,
    /// Open project file name, if any.
    pub(crate) project: Option<&'a str>,
    /// Any acquisition loss (rejected or receiver loss) in the session.
    pub(crate) loss: bool,
}

fn changed(last: &mut Option<String>, now: Option<&str>) -> bool {
    if last.as_deref() == now {
        return false;
    }
    *last = now.map(str::to_owned);
    now.is_some()
}

fn classify(text: &str) -> Severity {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("unable") || lower.contains("failed") || lower.contains("cannot") {
        Severity::Error
    } else {
        Severity::Info
    }
}

impl Observer {
    /// Pushes a message for every observed change since the previous call.
    pub(crate) fn observe(&mut self, console: &mut WriteConsole, now: Observed<'_>) {
        if changed(&mut self.layout, now.layout_message) {
            if let Some(text) = now.layout_message {
                console.push(classify(text), "Layout", text);
            }
        }
        if changed(&mut self.error, now.error) {
            if let Some(text) = now.error {
                console.push(Severity::Error, "Measurement", text);
            }
        }
        if changed(&mut self.workspace, now.workspace_message.map(|m| m.0)) {
            if let Some((text, severity)) = now.workspace_message {
                console.push(severity, "Project", text);
            }
        }
        if changed(&mut self.project_error, now.project_error) {
            if let Some(text) = now.project_error {
                console.push(Severity::Error, "Project", text);
            }
        }
        if now.measurement_active != self.measurement {
            self.measurement = now.measurement_active;
            console.push(
                Severity::Info,
                "Measurement",
                if now.measurement_active {
                    "Measurement started"
                } else {
                    "Measurement stopped"
                },
            );
        }
        if now.recording != self.recording {
            let previous = std::mem::replace(&mut self.recording, now.recording);
            match now.recording {
                RecordingStage::Active if previous != RecordingStage::Active => {
                    console.push(Severity::Info, "Recording", "Recording started");
                }
                RecordingStage::Complete => {
                    let (severity, text) = match now.recording_result {
                        Some((frames, 0, place)) => (
                            Severity::Info,
                            format!("Recording stopped: {frames} frames in {}", place.display()),
                        ),
                        Some((frames, lost, place)) => (
                            Severity::Warning,
                            format!(
                                "Recording stopped: {frames} frames, {lost} lost, in {}",
                                place.display()
                            ),
                        ),
                        None => (Severity::Info, "Recording stopped".to_owned()),
                    };
                    console.push(severity, "Recording", text);
                }
                RecordingStage::Failed => console.push(
                    Severity::Error,
                    "Recording",
                    format!(
                        "Recording failed: {}",
                        now.recording_error.unwrap_or("unknown error")
                    ),
                ),
                _ => {}
            }
        }
        if self.project.as_deref() != now.project {
            match (self.project.as_deref(), now.project) {
                (_, Some(name)) => {
                    console.push(Severity::Info, "Project", format!("Project opened: {name}"));
                }
                (Some(name), None) => {
                    console.push(Severity::Info, "Project", format!("Project closed: {name}"));
                }
                (None, None) => {}
            }
            self.project = now.project.map(str::to_owned);
        }
        if now.loss != self.loss {
            self.loss = now.loss;
            if now.loss {
                console.push(
                    Severity::Warning,
                    "Measurement",
                    "Acquisition loss or overflow detected; see Bus Statistics",
                );
            } else {
                console.push(
                    Severity::Info,
                    "Measurement",
                    "Acquisition loss counters reset",
                );
            }
        }
    }
}

/// Per-widget view state of the console.
#[derive(Debug)]
pub(crate) struct ConsoleView {
    pub(crate) filter: Filter,
    /// Keep the newest message in view.
    pub(crate) follow: bool,
    /// Opt-in debugging aid: mirror all script stdout/stderr (default off).
    pub(crate) mirror_scripts: bool,
}

impl Default for ConsoleView {
    fn default() -> Self {
        Self {
            filter: Filter::default(),
            follow: true,
            mirror_scripts: false,
        }
    }
}

/// Everything the application owns for the console: model, widget state and
/// the change observer. Lives on the GUI thread only.
#[derive(Debug, Default)]
pub(crate) struct Host {
    pub(crate) console: WriteConsole,
    pub(crate) view: ConsoleView,
    pub(crate) observer: Observer,
}

impl Host {
    /// Records changes of `now` since the previous frame.
    pub(crate) fn observe(&mut self, now: Observed<'_>) {
        self.observer.observe(&mut self.console, now);
    }

    /// Draws the widget body.
    pub(crate) fn show(&mut self, ui: &mut egui::Ui) {
        show(ui, &mut self.console, &mut self.view);
    }
}

/// Text for the clipboard: one tab-separated line per visible entry.
pub(crate) fn copy_text(console: &WriteConsole, filter: &Filter) -> String {
    let mut out = String::new();
    for entry in console.filtered(filter) {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            entry.wall.format("%H:%M:%S%.3f"),
            entry.severity.label(),
            entry.source,
            entry.text
        ));
    }
    out
}

/// Draws the Write Console widget body.
pub(crate) fn show(ui: &mut egui::Ui, console: &mut WriteConsole, view: &mut ConsoleView) {
    design_system::native_scope(ui, |ui| {
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt("write-console")
                .accessibility_label("Write Console"),
            |ui| show_contents(ui, console, view),
        );
    });
}

fn show_contents(ui: &mut egui::Ui, console: &mut WriteConsole, view: &mut ConsoleView) {
    // A wrapping chrome row would fill all remaining height at narrow widths,
    // so the toolbar scrolls horizontally instead of wrapping.
    egui::ScrollArea::horizontal()
        .id_salt("write-console-toolbar")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let fill = design_system::theme_for(ui.visuals()).surface_container;
            egui::Frame::new()
                .fill(fill)
                .inner_margin(egui::Margin::symmetric(
                    design_system::Spacing::GutterSm.points() as i8,
                    4,
                ))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for severity in Severity::ALL {
                            let label = format!(
                                "{} {} {}",
                                severity.cue(),
                                severity.label(),
                                console.count(severity)
                            );
                            let shown = &mut view.filter.show[severity.index()];
                            if components::toggle_button(ui, *shown, &label, true).clicked() {
                                *shown = !*shown;
                            }
                        }
                        components::search_field(
                            ui,
                            "write-console-filter",
                            "Filter write console",
                            &mut view.filter.text,
                            "Filter text",
                        );
                        if components::button(
                            ui,
                            ButtonKind::Secondary,
                            "Clear console",
                            !console.is_empty(),
                        )
                        .clicked()
                        {
                            console.clear();
                        }
                        if components::button(
                            ui,
                            ButtonKind::Secondary,
                            "Copy visible",
                            !console.is_empty(),
                        )
                        .clicked()
                        {
                            let text = copy_text(console, &view.filter);
                            ui.ctx().copy_text(text);
                        }
                        if components::toggle_button(
                            ui,
                            view.mirror_scripts,
                            "Mirror script output",
                            true,
                        )
                        .clicked()
                        {
                            view.mirror_scripts = !view.mirror_scripts;
                        }
                        if components::toggle_button(ui, view.follow, "Follow", true).clicked() {
                            view.follow = !view.follow;
                        }
                    })
                });
        });
    if console.evicted() != 0 {
        ui.weak(format!("{} older messages dropped", console.evicted()));
    }
    if console.is_empty() {
        components::empty_state(ui, "No messages yet.");
        return;
    }
    let row_height = components::table_row_content_height(ui);
    // Without a filter rows map 1:1 to entries and no index list is built.
    let indices: Option<Vec<usize>> = (!view.filter.is_identity()).then(|| {
        console
            .iter()
            .enumerate()
            .filter(|(_, entry)| view.filter.matches(entry))
            .map(|(index, _)| index)
            .collect()
    });
    let total = indices.as_ref().map_or(console.len(), Vec::len);
    if total == 0 {
        components::empty_state(ui, "No messages match the filter.");
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("write-console-rows")
        .auto_shrink([false, false])
        .stick_to_bottom(view.follow)
        .show_rows(ui, row_height, total, |ui, range| {
            for row in range {
                let index = indices.as_ref().map_or(row, |indices| indices[row]);
                let Some(entry) = console.get(index) else {
                    continue;
                };
                ui.push_id(entry.seq, |ui| draw_row(ui, entry));
            }
        });
}

/// Width of the severity column in logical points.
const SEVERITY_COLUMN: f32 = 84.0;
/// Width of the source column in logical points; longer sources truncate.
const SOURCE_COLUMN: f32 = 140.0;

/// A left-aligned, truncating label in a fixed-width cell.
fn column(ui: &mut egui::Ui, width: f32, height: f32, label: egui::Label) -> egui::Response {
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.add(label.truncate())
        },
    )
    .inner
}

fn draw_row(ui: &mut egui::Ui, entry: &Entry) {
    ui.horizontal(|ui| {
        ui.add_space(design_system::Spacing::GutterSm.points());
        ui.label(
            egui::RichText::new(entry.wall.format("%H:%M:%S%.3f").to_string())
                .font(TypographyRole::MonoSm.font()),
        )
        .on_hover_text(format!("+{:.3} s since start", entry.elapsed.as_secs_f64()));
        let color = entry.severity.status_kind().foreground(ui.visuals());
        let height = ui.spacing().interact_size.y;
        // Fixed severity and source columns keep messages aligned across rows.
        let severity = egui::RichText::new(format!(
            "{} {}",
            entry.severity.cue(),
            entry.severity.label()
        ))
        .color(color);
        column(ui, SEVERITY_COLUMN, height, egui::Label::new(severity));
        column(
            ui,
            SOURCE_COLUMN,
            height,
            egui::Label::new(egui::RichText::new(entry.source.as_ref()).strong()),
        )
        .on_hover_text(entry.source.as_ref());
        ui.add(egui::Label::new(entry.text.as_str()).truncate());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_evicts_oldest_and_counts_stay_exact() {
        let mut console = WriteConsole::with_capacity(3);
        console.push(Severity::Error, "A", "e0");
        for i in 1..5 {
            console.push(Severity::Info, "A", format!("i{i}"));
        }
        assert_eq!(console.len(), 3);
        assert_eq!(console.evicted(), 2);
        assert_eq!(console.count(Severity::Error), 0);
        assert_eq!(console.count(Severity::Info), 3);
        let seqs: Vec<u64> = console.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, [2, 3, 4]);
    }

    #[test]
    fn default_capacity_is_bounded() {
        let mut console = WriteConsole::default();
        for i in 0..CAPACITY + 5 {
            console.push(Severity::Info, "A", i.to_string());
        }
        assert_eq!(console.len(), CAPACITY);
        assert_eq!(console.evicted(), 5);
    }

    #[test]
    fn long_text_is_truncated_on_a_char_boundary() {
        let mut console = WriteConsole::with_capacity(2);
        console.push(Severity::Info, "A", "\u{e4}".repeat(MAX_TEXT_BYTES));
        let text = &console.get(0).unwrap().text;
        assert!(text.len() <= MAX_TEXT_BYTES);
        assert!(text.chars().all(|c| c == '\u{e4}'));
    }

    #[test]
    fn filter_by_severity_and_text_is_case_insensitive() {
        let mut console = WriteConsole::default();
        console.push(Severity::Info, "Project", "Project opened");
        console.push(Severity::Warning, "Measurement", "Loss detected");
        console.push(Severity::Error, "Recording", "Disk FULL");
        let mut filter = Filter::default();
        assert_eq!(console.filtered(&filter).count(), 3);
        filter.show[Severity::Info.index()] = false;
        assert_eq!(console.filtered(&filter).count(), 2);
        filter.text = "full".into();
        let hits: Vec<_> = console.filtered(&filter).collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, "Recording");
        filter.text = "measure".into();
        filter.show[Severity::Info.index()] = true;
        assert_eq!(console.filtered(&filter).count(), 1);
    }

    #[test]
    fn clear_empties_but_sequence_keeps_increasing() {
        let mut console = WriteConsole::with_capacity(4);
        console.push(Severity::Info, "A", "x");
        console.push(Severity::Warning, "A", "y");
        console.clear();
        assert!(console.is_empty());
        assert_eq!(console.count(Severity::Warning), 0);
        console.push(Severity::Info, "A", "z");
        assert_eq!(console.get(0).unwrap().seq, 2);
    }

    #[test]
    fn a_finished_recording_names_its_place_and_losses() {
        let place = std::path::Path::new("runs/recording-1");
        for (lost, severity, text) in [
            (0, Severity::Info, "Recording stopped: 7 frames in "),
            (
                2,
                Severity::Warning,
                "Recording stopped: 7 frames, 2 lost, in ",
            ),
        ] {
            let mut console = WriteConsole::default();
            let mut observer = Observer::default();
            let done = Observed {
                recording: RecordingStage::Complete,
                recording_result: Some((7, lost, place)),
                ..Default::default()
            };
            observer.observe(&mut console, done);
            observer.observe(&mut console, done);
            assert_eq!(console.len(), 1);
            let entry = console.get(0).unwrap();
            assert_eq!(entry.severity, severity);
            assert_eq!(entry.text, format!("{text}{}", place.display()));
        }
    }

    #[test]
    fn observer_emits_transitions_once() {
        let mut console = WriteConsole::default();
        let mut observer = Observer::default();
        let idle = Observed::default();
        observer.observe(&mut console, idle);
        assert!(console.is_empty());
        let running = Observed {
            layout_message: Some("Layout saved"),
            measurement_active: true,
            recording: RecordingStage::Active,
            project: Some("a.canexus.toml"),
            loss: true,
            ..Default::default()
        };
        observer.observe(&mut console, running);
        observer.observe(&mut console, running);
        assert_eq!(console.len(), 5);
        let failed = Observed {
            recording: RecordingStage::Failed,
            recording_error: Some("disk full"),
            layout_message: Some("Unable to change panels: x"),
            project: None,
            ..Default::default()
        };
        observer.observe(&mut console, failed);
        let tail: Vec<_> = console
            .iter()
            .skip(5)
            .map(|e| (e.severity, e.source.as_ref()))
            .collect();
        assert!(tail.contains(&(Severity::Error, "Recording")));
        assert!(tail.contains(&(Severity::Error, "Layout")));
        assert!(tail.contains(&(Severity::Info, "Project")));
        assert!(tail.contains(&(Severity::Info, "Measurement")));
    }

    fn collect(lines: &mut RunLines, stream: usize, chunk: &[u8]) -> Vec<(Severity, String)> {
        let mut out = Vec::new();
        lines.feed(stream, chunk, &mut |severity, text| {
            out.push((severity, text))
        });
        out
    }

    #[test]
    fn script_lines_split_across_chunks_and_flush_at_the_end() {
        let mut lines = RunLines::default();
        assert!(collect(&mut lines, 0, b"hel").is_empty());
        let out = collect(&mut lines, 0, b"lo\r\nsecond\nthi");
        assert_eq!(
            out,
            [
                (Severity::Info, "hello".to_owned()),
                (Severity::Info, "second".to_owned())
            ]
        );
        let mut tail = Vec::new();
        assert_eq!(lines.finish(&mut |s, t| tail.push((s, t))), 0);
        assert_eq!(tail, [(Severity::Info, "thi".to_owned())]);
        assert_eq!(lines.finish(&mut |_, _| panic!("flushed twice")), 0);
    }

    #[test]
    fn script_stderr_is_a_warning() {
        let mut lines = RunLines::default();
        let out = collect(&mut lines, 1, b"oops\n");
        assert_eq!(out, [(Severity::Warning, "oops".to_owned())]);
    }

    #[test]
    fn script_flood_is_capped_and_counted() {
        let mut lines = RunLines::default();
        let mut forwarded = 0;
        for i in 0..MAX_SCRIPT_LINES_PER_RUN + 50 {
            lines.feed(0, format!("line {i}\n").as_bytes(), &mut |_, _| {
                forwarded += 1
            });
        }
        assert_eq!(forwarded, MAX_SCRIPT_LINES_PER_RUN);
        assert_eq!(lines.finish(&mut |_, _| {}), 50);
    }

    #[test]
    fn overlong_script_line_without_newline_is_bounded() {
        let mut lines = RunLines::default();
        let out = collect(&mut lines, 0, &vec![b'x'; MAX_TEXT_BYTES * 2 + 1]);
        assert_eq!(out.len(), 2);
        assert!(lines.partial[0].len() < MAX_TEXT_BYTES);
    }

    #[test]
    fn dynamic_source_names_are_supported() {
        let mut console = WriteConsole::default();
        console.push(Severity::Info, format!("Script: {}", "a.py"), "x");
        assert_eq!(console.get(0).unwrap().source, "Script: a.py");
    }

    fn run(console: &mut WriteConsole, view: &mut ConsoleView, theme: egui::Theme) {
        let context = egui::Context::default();
        design_system::legacy_host::configure_theme(&context);
        context.set_theme(theme);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 360.0),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(input, |ui| show(ui, console, view));
        output.textures_delta.clear();
    }

    #[test]
    fn widget_renders_empty_state_and_rows_without_panic() {
        let mut console = WriteConsole::default();
        let mut view = ConsoleView::default();
        run(&mut console, &mut view, egui::Theme::Dark);
        for i in 0..2_000 {
            console.push(Severity::ALL[i % 3], "Layout", format!("message {i}"));
        }
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            run(&mut console, &mut view, theme);
        }
        view.filter.text = "no such text".into();
        run(&mut console, &mut view, egui::Theme::Dark);
        view.filter.text = "message 19".into();
        view.follow = false;
        run(&mut console, &mut view, egui::Theme::Light);
    }

    fn collect_text(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect_text(s, out)),
            _ => {}
        }
    }

    fn rendered_text(console: &mut WriteConsole, view: &mut ConsoleView) -> String {
        let context = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 360.0),
            )),
            ..Default::default()
        };
        // The first pass only loads fonts; text shapes appear from the second.
        for _ in 0..3 {
            let mut warmup = context.run_ui(input.clone(), |ui| show(ui, console, view));
            warmup.textures_delta.clear();
        }
        let mut output = context.run_ui(input, |ui| show(ui, console, view));
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut texts);
        }
        texts.join("\n")
    }

    #[test]
    fn empty_console_shows_the_empty_state_text() {
        let mut console = WriteConsole::default();
        let mut view = ConsoleView::default();
        assert!(rendered_text(&mut console, &mut view).contains("No messages yet."));
        console.push(Severity::Warning, "Layout", "visible row text");
        let text = rendered_text(&mut console, &mut view);
        assert!(!text.contains("No messages yet."));
        assert!(text.contains("visible row text") && text.contains("(!) Warning"));
    }

    #[test]
    fn copy_text_contains_only_visible_entries() {
        let mut console = WriteConsole::default();
        console.push(Severity::Info, "Project", "alpha");
        console.push(Severity::Error, "Recording", "beta");
        let filter = Filter {
            show: [false, true, true],
            text: String::new(),
        };
        let text = copy_text(&console, &filter);
        assert!(text.contains("beta") && !text.contains("alpha"));
    }
}
