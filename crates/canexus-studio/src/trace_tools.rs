//! egui glue of the Trace view tools: row selection, copy, search bar and the
//! export dialog (REQ-TRACE-012, -013, -017).
//!
//! All state is per Trace view ([`TraceTools`] lives in the view). Nothing
//! here allocates per stored frame: selection holds sequence keys, search
//! caches its matches, and an export copies at most one Trace page of frames.
//!
//! # Keyboard order
//!
//! Export and Find occupy the toolbar tail. The search bar is opened by the
//! Find button, Ctrl+F or the context menu and sits between the column
//! headers and rows. The export dialog exists only while open.

use crate::toolbar_icons::icon_button;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFrame,
    event::{Observed, RawEventId},
};
use canexus_studio::design_system::components::{self, StatusKind};
use eframe::egui;

use crate::{
    capture::{Snapshot, ROW_LIMIT},
    replay_find::{BarInput, FindBar},
    toolbar_icons::{toolbar_icon, ToolbarIcon},
    trace_controls::Column,
    trace_export::{
        ExportError, ExportFilter, ExportFormat, ExportInput, ExportJob, ExportNotes,
        ExportRequest, ExportScope, HistoryInput, LiveInput,
    },
    trace_format::ViewContext,
    trace_projection::{TraceMode, TraceRow},
    trace_query::HistorySource,
    trace_search::{SearchMode, SearchState, MAX_QUERY_CHARS},
    Panel,
};

/// Most rows one copy command puts on the clipboard.
pub(crate) const MAX_COPY_ROWS: usize = 1_000;
/// Most rows one view keeps selected; the selection is bounded, not the page.
pub(crate) const MAX_SELECTED: usize = 10_000;
/// How long a toolbar notice stays visible.
const NOTICE_SECONDS: u64 = 8;

/// How a row click changes the selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClickKind {
    /// Select only this row.
    Plain,
    /// Ctrl/Cmd+click: toggle this row.
    Toggle,
    /// Shift+click: select the displayed range from the anchor row.
    Range,
}

impl ClickKind {
    pub(crate) fn from_modifiers(modifiers: &egui::Modifiers) -> Self {
        if modifiers.shift {
            Self::Range
        } else if modifiers.command {
            Self::Toggle
        } else {
            Self::Plain
        }
    }
}

/// Multi-row selection of one view, keyed by the row's first sequence.
#[derive(Default)]
pub(crate) struct Selection {
    keys: BTreeSet<u64>,
    anchor: Option<u64>,
    mode: Option<TraceMode>,
    /// Selection of the mode not shown. Chronological keys are occurrence
    /// sequences and Fixed keys message rows; they are never translated
    /// into each other, so each mode keeps its own (REQ-TRACE-072).
    parked: Option<(TraceMode, BTreeSet<u64>, Option<u64>)>,
    /// Set when an add was refused because of [`MAX_SELECTED`].
    pub(crate) capped: bool,
}

impl Selection {
    /// Swaps in the selection of `mode` when the view switches between Trace
    /// modes: row identities differ between Chronological and Fixed, so the
    /// shown mode's selection is parked and the other's restored unchanged.
    pub(crate) fn sync_mode(&mut self, mode: TraceMode) {
        if self.mode == Some(mode) {
            return;
        }
        let current = (std::mem::take(&mut self.keys), self.anchor.take());
        self.capped = false;
        let restored = match self.parked.take() {
            Some((parked, keys, anchor)) if parked == mode => Some((keys, anchor)),
            _ => None,
        };
        if let Some(previous) = self.mode {
            self.parked = Some((previous, current.0, current.1));
        }
        if let Some((keys, anchor)) = restored {
            self.keys = keys;
            self.anchor = anchor;
        }
        self.mode = Some(mode);
    }

    /// Forgets the selections of both modes (a new session restarts row
    /// identities).
    pub(crate) fn reset(&mut self) {
        self.clear();
        self.parked = None;
    }

    pub(crate) fn contains(&self, key: u64) -> bool {
        self.keys.contains(&key)
    }

    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Numbers of the first and the last selected frame, if there are two.
    /// A row of the other mode stands for all frames of its message.
    pub(crate) fn span(&self) -> Option<(u64, u64)> {
        let chronological = self.mode == Some(TraceMode::Chronological);
        let ends = self.keys.first().copied().zip(self.keys.last().copied());
        ends.filter(|(first, last)| chronological && first < last)
    }

    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.anchor = None;
        self.capped = false;
    }

    fn add(&mut self, key: u64) {
        if self.keys.len() < MAX_SELECTED || self.keys.contains(&key) {
            self.keys.insert(key);
        } else {
            self.capped = true;
        }
    }

    /// Applies a click on the row `key` of the displayed `rows`.
    pub(crate) fn click(&mut self, key: u64, kind: ClickKind, rows: &[TraceRow<'_>]) {
        self.capped = false;
        match kind {
            ClickKind::Plain => {
                self.keys.clear();
                self.add(key);
                self.anchor = Some(key);
            }
            ClickKind::Toggle => {
                if !self.keys.remove(&key) {
                    self.add(key);
                }
                self.anchor = Some(key);
            }
            ClickKind::Range => {
                let position =
                    |wanted: u64| rows.iter().position(|row| row.first_sequence == wanted);
                match (self.anchor.and_then(position), position(key)) {
                    (Some(from), Some(to)) => {
                        let (low, high) = (from.min(to), from.max(to));
                        for row in &rows[low..=high] {
                            self.add(row.first_sequence);
                        }
                    }
                    // No usable anchor in the displayed rows: behave as Plain.
                    _ => {
                        self.keys.clear();
                        self.add(key);
                        self.anchor = Some(key);
                    }
                }
            }
        }
    }
}

/// Result of [`rows_tsv`].
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Copied {
    pub(crate) text: String,
    /// Rows on the clipboard text.
    pub(crate) copied: usize,
    /// Rows that qualified; above `copied` when the cap applied.
    pub(crate) total: usize,
}

impl Copied {
    /// Notice to show, mentioning the cap when it cut the copy.
    pub(crate) fn notice(&self, what: &str) -> String {
        if self.copied < self.total {
            format!(
                "Copied the first {} of {} {what} (copy limit {MAX_COPY_ROWS}); use Export… for all rows.",
                self.copied, self.total
            )
        } else {
            format!("Copied {} {what} as TSV.", self.copied)
        }
    }
}

/// Tab-separated text of the qualifying `rows` in display order, one line per
/// row with the visible `columns` and no header, at most `cap` rows.
pub(crate) fn rows_tsv(
    rows: &[TraceRow<'_>],
    mut keep: impl FnMut(&TraceRow<'_>) -> bool,
    columns: &[(Column, &str, f32)],
    view: &ViewContext<'_>,
    cap: usize,
) -> Copied {
    let mut text = String::new();
    let (mut copied, mut total) = (0, 0);
    for (index, row) in rows.iter().enumerate() {
        if !keep(row) {
            continue;
        }
        total += 1;
        if copied == cap {
            continue;
        }
        let view = ViewContext {
            previous: index
                .checked_sub(1)
                .map(|previous| rows[previous].event.timestamp),
            ..*view
        };
        if copied > 0 {
            text.push('\n');
        }
        text.push_str(&crate::trace_row_tsv(row, columns, &view));
        copied += 1;
    }
    Copied {
        text,
        copied,
        total,
    }
}

/// Export dialog state of one view.
pub(crate) struct ExportUi {
    open: bool,
    format: ExportFormat,
    scope: ExportScope,
    path: String,
    picker: crate::file_picker::FilePicker,
    allow_project: bool,
    overwrite: bool,
    /// All-history export writes only events matching the view's filters.
    matching_only: bool,
    /// The last attempt was refused for lying inside an ECU project.
    project_refused: bool,
    job: Option<ExportJob>,
    message: Option<String>,
}

impl Default for ExportUi {
    fn default() -> Self {
        Self {
            open: false,
            format: ExportFormat::Asc,
            scope: ExportScope::Displayed,
            path: String::new(),
            picker: Default::default(),
            allow_project: false,
            overwrite: false,
            matching_only: false,
            project_refused: false,
            job: None,
            message: None,
        }
    }
}

/// Default export file in the project folder: `trace-YYYYMMDD-HHMMSS.<ext>`.
fn default_export_path(
    project_dir: &Path,
    format: ExportFormat,
    now: chrono::DateTime<chrono::Local>,
) -> PathBuf {
    project_dir.join(format!(
        "trace-{}.{}",
        now.format("%Y%m%d-%H%M%S"),
        format.extension()
    ))
}

/// Replaces a known export extension of `path` with that of `format`.
fn retarget_extension(path: &str, format: ExportFormat) -> String {
    let current = Path::new(path);
    let known = current
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ExportFormat::ALL
                .iter()
                .any(|format| format.extension().eq_ignore_ascii_case(extension))
        });
    if known {
        current
            .with_extension(format.extension())
            .to_string_lossy()
            .into_owned()
    } else {
        path.to_owned()
    }
}

/// Per-view tools: selection, search and export.
#[derive(Default)]
pub(crate) struct TraceTools {
    pub(crate) selection: Selection,
    pub(crate) search: SearchState,
    export: ExportUi,
    notice: Option<(String, Instant)>,
    find: FindBar,
    /// Match of the last search in the recording, for the view to show.
    found: Option<Observed<CanFrame>>,
}

/// What the view lends to the tools for one frame.
pub(crate) struct FrameInput<'a, 'r> {
    pub(crate) panel: Panel,
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) page_index: usize,
    pub(crate) rows: &'a [TraceRow<'r>],
    pub(crate) columns: &'a [(Column, &'a str, f32)],
    pub(crate) view: &'a ViewContext<'a>,
    /// Filters of the view's active mode, for "matching rows only" exports.
    pub(crate) controls: Option<&'a crate::trace_controls::ModeControls>,
    /// Folder of the open project; exports default to it.
    pub(crate) project_dir: Option<&'a Path>,
    /// Frame chosen in the view.
    pub(crate) selected: Option<RawEventId>,
}

fn active_panel_id() -> egui::Id {
    egui::Id::unique("trace-tools-active-panel")
}

impl TraceTools {
    /// Remembers the Trace panel under the pointer as the target of Ctrl+F,
    /// F3 and Ctrl+C. Call with the panel's full area.
    pub(crate) fn note_hover(ui: &egui::Ui, panel: Panel) {
        if ui.rect_contains_pointer(ui.max_rect()) {
            ui.ctx()
                .data_mut(|data| data.insert_temp(active_panel_id(), panel));
        }
    }

    pub(crate) fn is_active(ctx: &egui::Context, panel: Panel) -> bool {
        ctx.data(|data| data.get_temp::<Panel>(active_panel_id()))
            .unwrap_or(Panel::Trace)
            == panel
    }

    pub(crate) fn notify(&mut self, text: String) {
        self.notice = Some((text, Instant::now()));
    }

    /// Row background of selected and matching rows, if any.
    pub(crate) fn row_fill(&self, key: u64, visuals: &egui::Visuals) -> Option<egui::Color32> {
        if self.selection.contains(key) {
            Some(crate::trace_style::selected_fill(
                &canexus_studio::design_system::theme_for(visuals),
            ))
        } else if self.search.open && self.search.is_current(key) {
            Some(StatusKind::Warning.container(visuals).0)
        } else if self.search.open && self.search.is_match(key) {
            Some(
                StatusKind::Warning
                    .container(visuals)
                    .0
                    .gamma_multiply(0.55),
            )
        } else {
            None
        }
    }

    /// Takes the result of a finished export and shows it, also while the
    /// dialog is shut.
    pub(crate) fn poll_export(&mut self, ui: &egui::Ui) {
        if let Some(job) = &self.export.job {
            if let Some(result) = job.poll() {
                self.export.job = None;
                self.export.project_refused = matches!(result, Err(ExportError::ProjectRefused(_)));
                self.export.message = Some(match result {
                    Ok(report) => report.message(),
                    Err(error) => error.message(),
                });
                self.export.open = true;
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    /// Opens the export window.
    pub(crate) fn open_export(&mut self) {
        self.export.open = true;
    }

    /// Toolbar toggle of the search in the loaded rows.
    pub(crate) fn find_button(&mut self, ui: &mut egui::Ui, panel: Panel) {
        let comparison = panel == Panel::ComparisonTrace;
        let name = if comparison {
            "Comparison Find"
        } else {
            "Find"
        };
        if toolbar_icon(
            ui,
            ToolbarIcon::Search,
            name,
            "Find in loaded rows (Ctrl+F)",
            Some(self.search.open),
            true,
        )
        .clicked()
        {
            if self.search.open {
                self.search.close();
            } else {
                self.search.open();
            }
        }
    }

    /// Draws changing selection and export feedback outside the toolbar.
    pub(crate) fn status(&mut self, ui: &mut egui::Ui) {
        if !self.selection.is_empty() {
            components::status(
                ui,
                StatusKind::Info,
                &format!("{} selected", self.selection.len()),
            );
        }
        if self.selection.capped {
            components::status(
                ui,
                StatusKind::Warning,
                &format!("Selection limit {MAX_SELECTED} reached"),
            );
        }
        if let Some((text, at)) = &self.notice {
            let remaining = Duration::from_secs(NOTICE_SECONDS).saturating_sub(at.elapsed());
            if !remaining.is_zero() {
                ui.label(text);
                ui.ctx().request_repaint_after(remaining);
            } else {
                self.notice = None;
            }
        }
        if self.export.job.is_some() {
            components::status(ui, StatusKind::Info, "Exporting…");
        }
    }

    /// Items appended to the row context menu, after the existing ones.
    pub(crate) fn context_items(
        &mut self,
        ui: &mut egui::Ui,
        rows: &[TraceRow<'_>],
        columns: &[(Column, &str, f32)],
        view: &ViewContext<'_>,
    ) {
        ui.separator();
        if ui
            .add(icon_button(ToolbarIcon::Copy, "Copy displayed rows (TSV)"))
            .clicked()
        {
            self.copy_rows(ui.ctx(), rows, columns, view, false);
            ui.close();
        }
        if ui
            .add_enabled(
                !self.selection.is_empty(),
                icon_button(ToolbarIcon::Copy, "Copy selected rows (TSV)"),
            )
            .clicked()
        {
            self.copy_rows(ui.ctx(), rows, columns, view, true);
            ui.close();
        }
        if ui
            .add_enabled(
                !self.selection.is_empty(),
                icon_button(ToolbarIcon::Close, "Clear selection"),
            )
            .clicked()
        {
            self.selection.clear();
            ui.close();
        }
        if ui
            .add(icon_button(
                ToolbarIcon::Search,
                "Find in loaded rows (Ctrl+F)",
            ))
            .clicked()
        {
            self.search.open();
            ui.close();
        }
        if ui
            .add(icon_button(ToolbarIcon::Export, "Export…"))
            .clicked()
        {
            self.export.open = true;
            ui.close();
        }
    }

    fn copy_rows(
        &mut self,
        ctx: &egui::Context,
        rows: &[TraceRow<'_>],
        columns: &[(Column, &str, f32)],
        view: &ViewContext<'_>,
        selected_only: bool,
    ) {
        let selection = &self.selection;
        let copied = rows_tsv(
            rows,
            |row| !selected_only || selection.contains(row.first_sequence),
            columns,
            view,
            MAX_COPY_ROWS,
        );
        let what = if selected_only {
            "selected rows"
        } else {
            "displayed rows"
        };
        let mut notice = copied.notice(what);
        if selected_only && selection.len() > copied.total {
            notice.push_str(&format!(
                " {} selected rows are outside the loaded page.",
                selection.len() - copied.total
            ));
        }
        if copied.copied > 0 {
            ctx.copy_text(copied.text);
        }
        self.notify(notice);
    }

    /// Forgets everything tied to the previous session's row identities
    /// (sequences restart per session): selection, search and notices.
    pub(crate) fn reset_session(&mut self) {
        self.selection.reset();
        self.search.close();
        self.notice = None;
    }

    /// Per-frame work after the rows were computed: shortcuts, the search
    /// bar and the export dialog. Returns the display index of a frame row
    /// to scroll into view.
    pub(crate) fn frame(&mut self, ui: &mut egui::Ui, input: &FrameInput<'_, '_>) -> Option<usize> {
        let ctx = ui.ctx().clone();
        let active = Self::is_active(&ctx, input.panel);
        if active {
            let open_search = ctx.input_mut(|i| {
                i.consume_shortcut(&egui::KeyboardShortcut::new(
                    egui::Modifiers::COMMAND,
                    egui::Key::F,
                ))
            });
            if open_search {
                self.search.open();
            }
            let copy = !ctx.egui_wants_keyboard_input()
                && !self.selection.is_empty()
                && ctx.input(|i| {
                    i.events.iter().any(|event| {
                        matches!(event, egui::Event::Copy)
                            || matches!(
                                event,
                                egui::Event::Key {
                                    key: egui::Key::C,
                                    pressed: true,
                                    modifiers,
                                    ..
                                } if modifiers.command && !modifiers.shift
                            )
                    })
                });
            if copy {
                self.copy_rows(&ctx, input.rows, input.columns, input.view, true);
            }
        }
        let scroll = if self.search.open {
            self.search_bar(ui, input, active)
        } else {
            None
        };
        self.export_dialog(&ctx, input);
        scroll
    }

    /// A match of a search in the recording that the view shall show.
    pub(crate) fn take_found(&mut self) -> Option<Observed<CanFrame>> {
        self.found.take()
    }

    fn search_bar(
        &mut self,
        ui: &mut egui::Ui,
        input: &FrameInput<'_, '_>,
        active: bool,
    ) -> Option<usize> {
        let comparison = input.panel == Panel::ComparisonTrace;
        let (mut previous, mut next) = (false, false);
        if active {
            ui.ctx().input_mut(|i| {
                previous = i.consume_key(egui::Modifiers::SHIFT, egui::Key::F3);
                next = i.consume_key(egui::Modifiers::NONE, egui::Key::F3);
            });
        }
        let mut close = false;
        let mut first_match = false;
        let fixed = self.selection.mode == Some(TraceMode::Fixed);
        let Self {
            search,
            find,
            found,
            ..
        } = self;
        ui.horizontal_wrapped(|ui| {
            let hint = match search.mode {
                SearchMode::Text => "Text in visible columns",
                SearchMode::Hex => "Hex bytes, ?? wildcard",
            };
            let width = ui.available_width().clamp(0.0, 200.0);
            let field = components::text_field(
                ui,
                "Find",
                egui::TextEdit::singleline(&mut search.query)
                    .char_limit(MAX_QUERY_CHARS)
                    .hint_text(hint)
                    .desired_width(width),
                false,
            )
            .accessible_name(if comparison {
                "Comparison Find in loaded rows"
            } else {
                "Find in loaded rows"
            });
            if search.focus_request {
                field.request_focus();
                search.focus_request = false;
            }
            if field.changed() {
                search.reset_position();
                first_match = true;
            }
            if field.lost_focus() {
                let (enter, shift, escape) = ui.input(|i| {
                    (
                        i.key_pressed(egui::Key::Enter),
                        i.modifiers.shift,
                        i.key_pressed(egui::Key::Escape),
                    )
                });
                if escape {
                    close = true;
                } else if enter {
                    if shift {
                        previous = true;
                    } else {
                        next = true;
                    }
                    field.request_focus();
                }
            }
            for (mode, label) in [(SearchMode::Text, "Text"), (SearchMode::Hex, "Hex")] {
                if components::toggle_button(ui, search.mode == mode, label, true).clicked()
                    && search.mode != mode
                {
                    search.mode = mode;
                    search.reset_position();
                    first_match = true;
                }
            }
            if toolbar_icon(
                ui,
                ToolbarIcon::Older,
                "Previous match",
                "Previous match (Shift+F3)",
                None,
                true,
            )
            .clicked()
            {
                previous = true;
            }
            if toolbar_icon(
                ui,
                ToolbarIcon::Newer,
                "Next match",
                "Next match (F3)",
                None,
                true,
            )
            .clicked()
            {
                next = true;
            }
            if toolbar_icon(
                ui,
                ToolbarIcon::Close,
                "Close search",
                "Close search (Esc)",
                None,
                true,
            )
            .clicked()
            {
                close = true;
            }
            let finder = input.snapshot.replay.as_ref().filter(|_| !fixed);
            if let Some((finder, controls)) = finder.zip(input.controls) {
                let current = search
                    .current_key()
                    .and_then(|key| input.rows.iter().find(|row| row.first_sequence == key));
                let retained = |id: &RawEventId| {
                    let window = input.snapshot.oldest.zip(input.snapshot.newest);
                    window.is_some_and(|(oldest, newest)| (oldest..=newest).contains(&id.sequence))
                };
                let bar = BarInput {
                    epoch: input.snapshot.epoch,
                    search,
                    controls,
                    columns: input.columns,
                    view: input.view,
                    from: current
                        .map(|row| row.event.id)
                        .or(input.selected)
                        .filter(retained),
                };
                if let Some(event) = find.show(ui, finder, &bar) {
                    *found = Some(event);
                }
            }
            ui.label(search.count_label());
        });
        if found.is_some() {
            search.reset_position();
        }
        if close {
            self.search.close();
            return None;
        }
        let format_key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::mem::discriminant(&input.view.time_mode).hash(&mut hasher);
            input.view.age.hash(&mut hasher);
            std::mem::discriminant(&input.view.base).hash(&mut hasher);
            std::mem::discriminant(&input.view.zone).hash(&mut hasher);
            if let crate::trace_format::Zone::Fixed(seconds) = input.view.zone {
                seconds.hash(&mut hasher);
            }
            for slot in input.view.dbc {
                slot.entry.generation.hash(&mut hasher);
                slot.enabled.hash(&mut hasher);
                match slot.scope {
                    crate::dbc_library::ChannelScope::All => None::<u32>.hash(&mut hasher),
                    crate::dbc_library::ChannelScope::Channel(channel) => {
                        Some(channel).hash(&mut hasher);
                    }
                }
            }
            input.view.observers.hash(&mut hasher);
            // Plugin answers and values arrive after their rows.
            input
                .view
                .transfers
                .map(|transfers| transfers.external.revision())
                .hash(&mut hasher);
            input
                .view
                .plugin
                .map(|plugin| plugin.revision)
                .hash(&mut hasher);
            hasher.finish()
        };
        if first_match || previous || next {
            self.search.prioritize_navigation();
        }
        if self
            .search
            .refresh(input.rows, input.columns, input.view, format_key)
        {
            ui.ctx()
                .request_repaint_after(crate::trace_search::REFRESH_INTERVAL);
        }
        if first_match {
            self.search.step(true);
        } else if previous {
            self.search.step(false);
        } else if next {
            self.search.step(true);
        }
        self.search.take_scroll(input.rows)
    }

    fn export_dialog(&mut self, ctx: &egui::Context, input: &FrameInput<'_, '_>) {
        if !self.export.open {
            return;
        }
        if self.export.job.is_none() && self.export.path.trim().is_empty() {
            if let Some(dir) = input.project_dir {
                // Owner direction (DEV-DEC-033): exports default to the
                // project folder, so writing there is the explicit default.
                self.export.path =
                    default_export_path(dir, self.export.format, chrono::Local::now())
                        .to_string_lossy()
                        .into_owned();
                self.export.allow_project = true;
            }
        }
        let comparison = input.panel == Panel::ComparisonTrace;
        let snapshot = input.snapshot;
        let displayed = input.rows.len();
        let selection = &self.selection;
        let selected = input
            .rows
            .iter()
            .filter(|row| selection.contains(row.first_sequence))
            .count();
        // A stopped archive or a running capture can both be exported.
        let history_ready = snapshot.archive.is_some() || snapshot.probe.is_some();
        let live = snapshot.archive.is_none() && snapshot.probe.is_some();
        let fixed = self.selection.mode == Some(TraceMode::Fixed);
        let can_filter = input.controls.is_some() && !fixed;
        let mut open = true;
        let mut start = false;
        let mut cancel = false;
        let mut close = false;
        let title = if comparison {
            "Export Comparison Trace"
        } else {
            "Export Trace"
        };
        let export = &mut self.export;
        egui::Window::new(title)
            .id(egui::Id::unique(("trace-export-window", input.panel)))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                let running = export.job.is_some();
                ui.add_enabled_ui(!running, |ui| {
                    ui.strong("Format");
                    ui.horizontal(|ui| {
                        for format in ExportFormat::ALL {
                            if ui
                                .selectable_value(&mut export.format, format, format.label())
                                .changed()
                            {
                                export.path = retarget_extension(&export.path, export.format);
                            }
                        }
                    });
                    ui.strong("Scope");
                    ui.radio_value(
                        &mut export.scope,
                        ExportScope::Displayed,
                        format!("Displayed rows of this view ({displayed})"),
                    )
                    .on_hover_text(
                        "The filtered rows of the loaded page, in capture order. Fixed mode exports the latest frame of each message.",
                    );
                    ui.add_enabled_ui(history_ready, |ui| {
                        ui.radio_value(
                            &mut export.scope,
                            ExportScope::AllRetained,
                            format!(
                                "All retained history ({} in RAM{})",
                                // Frames cleared from the view are exported too.
                                snapshot.retained + snapshot.cleared,
                                if snapshot.spill.is_some() { " + disk" } else { "" }
                            ),
                        )
                    })
                    .response
                    .on_hover_text(
                        "Every retained event up to the newest one when the export starts, in capture order, including frames cleared from this view and independent of its filters unless \"matching rows only\" is ticked. While the capture runs, evicted events that are not on disk are reported as gaps; capture is not affected.",
                    )
                    .on_disabled_hover_text(
                        "No capture history is available in this view.",
                    );
                    // Variable-count widgets stay in a scope so egui auto-ids
                    // of the widgets around them do not move.
                    ui.scope(|ui| {
                        if export.scope != ExportScope::AllRetained {
                            return;
                        }
                        ui.add_enabled_ui(can_filter, |ui| {
                            ui.checkbox(
                                &mut export.matching_only,
                                "Matching rows only (apply this view's filters; unticked: all events)",
                            )
                        })
                        .response
                        .on_disabled_hover_text(
                            "Filters are evaluated per event; Fixed mode aggregates need the displayed-rows scope.",
                        );
                        if live {
                            ui.label(
                                egui::RichText::new(
                                    "The capture is running: the file covers events up to now; newer events are not included.",
                                )
                                .small(),
                            );
                        }
                    });
                    ui.add_enabled_ui(selected > 0, |ui| {
                        ui.radio_value(
                            &mut export.scope,
                            ExportScope::Selected,
                            format!("Selected rows ({selected})"),
                        )
                    })
                    .response
                    .on_disabled_hover_text(
                        "Click rows; Ctrl+click toggles, Shift+click selects a range.",
                    );
                    ui.label(
                        egui::RichText::new(
                            "Frames are written in capture order from the source clock (ASC rounds to microseconds, BLF and CSV keep nanoseconds) with their channels. Displayed and selected rows in Fixed mode export the latest frame of each message. Bus error and state events are not included.",
                        )
                        .small(),
                    );
                    ui.strong("File");
                    ui.add(
                        egui::TextEdit::singleline(&mut export.path)
                            .hint_text("Absolute path of the output file")
                            .desired_width(360.0),
                    )
                    .accessible_name("Export file path");
                    export.picker.browse(
                        ui,
                        &mut export.path,
                        "Choose trace export file",
                        || craft_dialogs::FileDialog::save().filter("Trace", &[export.format.extension()]),
                    );
                    ui.checkbox(&mut export.overwrite, "Replace existing file");
                    if export.project_refused || export.allow_project {
                        ui.checkbox(
                            &mut export.allow_project,
                            "Write inside the ECU project directory anyway",
                        );
                    }
                });
                if let Some(job) = &export.job {
                    let done = job.progress.done();
                    let total = job.progress.total();
                    let fraction = if total == 0 {
                        0.0
                    } else {
                        (done as f32 / total as f32).min(1.0)
                    };
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .text(format!("{done} / ~{total} frames")),
                    );
                }
                if let Some(message) = &export.message {
                    ui.label(message);
                }
                ui.horizontal(|ui| {
                    if export.job.is_some() {
                        if ui.add(icon_button(ToolbarIcon::Close, "Cancel export")).clicked() {
                            cancel = true;
                        }
                    } else {
                        let ready = !export.path.trim().is_empty();
                        if ui
                            .add_enabled(ready, icon_button(ToolbarIcon::Export, "Start export"))
                            .clicked()
                        {
                            start = true;
                        }
                        if ui.add(icon_button(ToolbarIcon::Close, "Close")).clicked() {
                            close = true;
                        }
                    }
                });
            });
        if !open || close {
            self.export.open = false;
        }
        if cancel {
            if let Some(job) = &self.export.job {
                job.cancel();
            }
        }
        if start {
            self.start_export(input);
        }
    }

    fn start_export(&mut self, input: &FrameInput<'_, '_>) {
        let snapshot = input.snapshot;
        let export = &mut self.export;
        let scope = export.scope;
        let frames = |keep: &dyn Fn(&TraceRow<'_>) -> bool| {
            let mut frames: Vec<_> = input
                .rows
                .iter()
                .filter(|row| keep(row))
                .map(|row| *row.event)
                .collect();
            frames.sort_by_key(|event| event.id.sequence);
            frames
        };
        let mut selected_in_page = 0;
        let data = match scope {
            ExportScope::Displayed => ExportInput::Frames(frames(&|_| true)),
            ExportScope::Selected => {
                let selection = &self.selection;
                let list = frames(&|row| selection.contains(row.first_sequence));
                selected_in_page = list.len();
                ExportInput::Frames(list)
            }
            ExportScope::AllRetained => match (&snapshot.archive, &snapshot.probe) {
                (Some(archive), _) => ExportInput::History(HistoryInput {
                    archive: archive.clone(),
                    spill: snapshot.spill.clone(),
                }),
                (None, Some(_)) => match HistorySource::from_snapshot(snapshot) {
                    Some(source) => ExportInput::Live(LiveInput {
                        source,
                        observer: None,
                    }),
                    None => {
                        export.message = Some("No capture history is available.".into());
                        return;
                    }
                },
                (None, None) => {
                    export.message =
                        Some("All retained history needs a running or stopped capture.".into());
                    return;
                }
            },
        };
        let live = matches!(data, ExportInput::Live(_));
        let filter = if scope == ExportScope::AllRetained && export.matching_only {
            let Some(controls) = input.controls else {
                export.message = Some("This view has no filters to apply.".into());
                return;
            };
            if self.selection.mode == Some(TraceMode::Fixed) {
                export.message = Some(
                    "Matching rows only needs Chronological mode; Fixed mode aggregates messages."
                        .into(),
                );
                return;
            }
            match ExportFilter::of_view(controls, input.view.dbc, snapshot) {
                Ok(filter) => Some(filter),
                Err(error) => {
                    export.message = Some(format!("Fix the view's filters first: {error}"));
                    return;
                }
            }
        } else {
            None
        };
        if matches!(&data, ExportInput::Frames(frames) if frames.is_empty()) {
            export.message = Some("Nothing to export for this scope.".into());
            return;
        }
        let request = ExportRequest {
            format: export.format,
            scope,
            path: PathBuf::from(export.path.trim()),
            input: data,
            notes: ExportNotes {
                // A live export measures its own gaps from the sequences.
                evicted: if live { 0 } else { snapshot.evicted },
                disk_history: snapshot.spill.is_some(),
                page_gaps: snapshot.gaps[input.page_index.min(1)].to_vec(),
                skipped_selected: if scope == ExportScope::Selected {
                    self.selection.len().saturating_sub(selected_in_page)
                } else {
                    0
                },
            },
            filter,
            allow_project: export.allow_project,
            overwrite: export.overwrite,
        };
        match ExportJob::start(request, ROW_LIMIT) {
            Ok(job) => {
                export.job = Some(job);
                export.message = None;
                export.project_refused = false;
            }
            Err(error) => export.message = Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        recording_fixtures::frame,
        trace_projection::{project_rows, TraceMode},
        visible_columns,
        workspace_layout::TraceColumns,
    };

    fn rows_of(
        events: &[canexus_core::event::Observed<canexus_core::can::CanFrame>],
    ) -> Vec<TraceRow<'_>> {
        project_rows(events.iter(), TraceMode::Chronological)
    }

    #[test]
    fn click_selects_toggles_and_ranges_in_display_order() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let rows = rows_of(&events);
        let mut selection = Selection::default();
        selection.sync_mode(TraceMode::Chronological);
        selection.click(2, ClickKind::Plain, &rows);
        assert_eq!(selection.len(), 1);
        assert_eq!(selection.span(), None);
        selection.click(5, ClickKind::Range, &rows);
        assert_eq!(selection.len(), 4, "2..=5");
        assert_eq!(selection.span(), Some((2, 5)));
        selection.click(3, ClickKind::Toggle, &rows);
        assert!(!selection.contains(3) && selection.contains(4));
        // A range from the new anchor (3) back to 1.
        selection.click(1, ClickKind::Range, &rows);
        assert!(selection.contains(1) && selection.contains(2) && selection.contains(3));
        selection.click(8, ClickKind::Plain, &rows);
        assert_eq!(selection.len(), 1);
        // Each mode keeps its own selection; keys are never translated.
        selection.sync_mode(TraceMode::Fixed);
        assert!(selection.is_empty());
        selection.click(5, ClickKind::Plain, &rows);
        selection.sync_mode(TraceMode::Chronological);
        assert!(selection.contains(8) && !selection.contains(5));
        assert_eq!(selection.len(), 1);
        // The anchor came back with it: a range extends from 8.
        selection.click(6, ClickKind::Range, &rows);
        assert_eq!(selection.len(), 3, "6..=8");
        selection.sync_mode(TraceMode::Fixed);
        assert!(selection.contains(5) && selection.len() == 1);
        selection.reset();
        selection.sync_mode(TraceMode::Chronological);
        assert!(selection.is_empty(), "a reset drops both modes");
    }

    #[test]
    fn selection_is_bounded() {
        let events: Vec<_> = (0..4).map(frame).collect();
        let rows = rows_of(&events);
        let mut selection = Selection::default();
        for key in 0..MAX_SELECTED as u64 {
            selection.click(key, ClickKind::Toggle, &rows);
        }
        assert_eq!(selection.len(), MAX_SELECTED);
        selection.click(MAX_SELECTED as u64 + 1, ClickKind::Toggle, &rows);
        assert_eq!(selection.len(), MAX_SELECTED);
        assert!(selection.capped);
    }

    #[test]
    fn copy_is_tsv_of_visible_columns_and_capped_with_a_notice() {
        let events: Vec<_> = (0..30).map(frame).collect();
        let rows = rows_of(&events);
        let columns = visible_columns(TraceMode::Chronological, &TraceColumns::default());
        let view = ViewContext::default();
        let all = rows_tsv(&rows, |_| true, &columns, &view, MAX_COPY_ROWS);
        assert_eq!((all.copied, all.total), (30, 30));
        let lines: Vec<_> = all.text.lines().collect();
        assert_eq!(lines.len(), 30);
        assert_eq!(lines[3].split('\t').count(), columns.len());
        assert!(lines[3].contains("103"), "{}", lines[3]);
        assert_eq!(
            all.notice("displayed rows"),
            "Copied 30 displayed rows as TSV."
        );

        let capped = rows_tsv(&rows, |_| true, &columns, &view, 10);
        assert_eq!((capped.copied, capped.total), (10, 30));
        assert_eq!(capped.text.lines().count(), 10);
        let notice = capped.notice("displayed rows");
        assert!(notice.contains("first 10 of 30"), "{notice}");
        assert!(notice.contains("Export"), "{notice}");

        let picked = rows_tsv(
            &rows,
            |row| row.first_sequence == 4 || row.first_sequence == 9,
            &columns,
            &view,
            MAX_COPY_ROWS,
        );
        assert_eq!(picked.text.lines().count(), 2);
        assert!(picked.text.lines().next().unwrap().contains("104"));
    }

    #[test]
    fn export_extension_follows_the_chosen_format() {
        assert_eq!(
            retarget_extension("/tmp/run.asc", ExportFormat::Blf),
            "/tmp/run.blf"
        );
        assert_eq!(
            retarget_extension("/tmp/run.txt", ExportFormat::Blf),
            "/tmp/run.txt"
        );
        assert_eq!(retarget_extension("", ExportFormat::Csv), "");
    }

    fn run_frame(
        ctx: &egui::Context,
        tools: &mut TraceTools,
        snapshot: &Snapshot,
        rows: &[TraceRow<'_>],
        events: Vec<egui::Event>,
    ) -> Option<usize> {
        let columns = visible_columns(TraceMode::Chronological, &TraceColumns::default());
        let view = ViewContext::default();
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut scroll = None;
        let mut output = ctx.run_ui(raw, |ui| {
            tools.poll_export(ui);
            scroll = tools.frame(
                ui,
                &FrameInput {
                    panel: Panel::Trace,
                    snapshot,
                    page_index: 0,
                    rows,
                    columns: &columns,
                    view: &view,
                    controls: None,
                    project_dir: None,
                    selected: None,
                },
            );
        });
        output.textures_delta.clear();
        scroll
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn ctrl_f_opens_the_search_and_f3_steps_with_wrap() {
        let ctx = egui::Context::default();
        let snapshot = Snapshot::default();
        let events: Vec<_> = (0..6).map(frame).collect();
        let rows = rows_of(&events);
        let mut tools = TraceTools::default();
        run_frame(&ctx, &mut tools, &snapshot, &rows, vec![]);
        assert!(!tools.search.open, "closed until Ctrl+F");
        run_frame(
            &ctx,
            &mut tools,
            &snapshot,
            &rows,
            vec![key(egui::Key::F, egui::Modifiers::COMMAND)],
        );
        assert!(tools.search.open);
        tools.search.mode = SearchMode::Hex;
        tools.search.query = "02 03".into();
        run_frame(&ctx, &mut tools, &snapshot, &rows, vec![]);
        assert_eq!(tools.search.match_count(), 6);
        let none = egui::Modifiers::NONE;
        let scroll = run_frame(
            &ctx,
            &mut tools,
            &snapshot,
            &rows,
            vec![key(egui::Key::F3, none)],
        );
        assert_eq!(scroll, Some(0));
        for expected in 1..6 {
            let scroll = run_frame(
                &ctx,
                &mut tools,
                &snapshot,
                &rows,
                vec![key(egui::Key::F3, none)],
            );
            assert_eq!(scroll, Some(expected));
        }
        let wrapped = run_frame(
            &ctx,
            &mut tools,
            &snapshot,
            &rows,
            vec![key(egui::Key::F3, none)],
        );
        assert_eq!(wrapped, Some(0), "F3 wraps to the first match");
        let back = run_frame(
            &ctx,
            &mut tools,
            &snapshot,
            &rows,
            vec![key(egui::Key::F3, egui::Modifiers::SHIFT)],
        );
        assert_eq!(back, Some(5), "Shift+F3 wraps to the last match");
    }

    #[test]
    fn f3_navigates_retained_live_rows_without_affecting_another_view() {
        let ctx = egui::Context::default();
        let other_ctx = egui::Context::default();
        let snapshot = Snapshot::default();
        let events: Vec<_> = (0..10).map(frame).collect();
        let initial = rows_of(&events[..5]);
        let retained = rows_of(&events[5..]);
        let mut tools = TraceTools::default();
        let mut other = TraceTools::default();
        for view in [&mut tools, &mut other] {
            view.search.open();
            view.search.mode = SearchMode::Hex;
            view.search.query = "02 03".into();
            view.search.min_interval = Duration::from_secs(3600);
        }
        run_frame(&ctx, &mut tools, &snapshot, &initial, vec![]);
        run_frame(&other_ctx, &mut other, &snapshot, &initial, vec![]);
        assert_eq!(
            run_frame(
                &ctx,
                &mut tools,
                &snapshot,
                &initial,
                vec![key(egui::Key::F3, egui::Modifiers::NONE)],
            ),
            Some(0)
        );
        assert_eq!(
            run_frame(
                &ctx,
                &mut tools,
                &snapshot,
                &retained,
                vec![key(egui::Key::F3, egui::Modifiers::NONE)],
            ),
            Some(0)
        );
        assert!(tools.search.is_current(5));
        assert!(!tools.search.is_match(0));
        assert!(other.search.is_match(0));
        assert!(!other.search.is_current(5));
    }

    #[test]
    fn ctrl_c_copies_the_selected_rows_only() {
        let ctx = egui::Context::default();
        let snapshot = Snapshot::default();
        let events: Vec<_> = (0..6).map(frame).collect();
        let rows = rows_of(&events);
        let mut tools = TraceTools::default();
        tools.selection.sync_mode(TraceMode::Chronological);
        tools.selection.click(1, ClickKind::Plain, &rows);
        tools.selection.click(3, ClickKind::Range, &rows);
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::Copy],
                ..Default::default()
            },
            |ui| {
                let columns = visible_columns(TraceMode::Chronological, &TraceColumns::default());
                tools.frame(
                    ui,
                    &FrameInput {
                        panel: Panel::Trace,
                        snapshot: &snapshot,
                        page_index: 0,
                        rows: &rows,
                        columns: &columns,
                        view: &ViewContext::default(),
                        controls: None,
                        project_dir: None,
                        selected: None,
                    },
                );
            },
        );
        output.textures_delta.clear();
        let copied: Vec<_> = output
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(copied.len(), 1, "{copied:?}");
        assert_eq!(copied[0].lines().count(), 3, "rows 1..=3");
        assert!(tools
            .notice
            .as_ref()
            .unwrap()
            .0
            .contains("Copied 3 selected rows"));
    }

    #[test]
    fn dialog_export_runs_on_a_worker_and_reports_through_the_toolbar() {
        let ctx = egui::Context::default();
        let snapshot = Snapshot::default();
        let events: Vec<_> = (0..40).map(frame).collect();
        let rows = rows_of(&events);
        let dir = tempfile::tempdir().unwrap();
        let mut tools = TraceTools::default();
        tools.export.open = true;
        tools.export.format = ExportFormat::Csv;
        tools.export.path = dir.path().join("view.csv").display().to_string();
        // AllRetained is not available for a live snapshot.
        tools.export.scope = ExportScope::AllRetained;
        let input = FrameInput {
            panel: Panel::Trace,
            snapshot: &snapshot,
            page_index: 0,
            rows: &rows,
            columns: &[],
            view: &ViewContext::default(),
            controls: None,
            project_dir: None,
            selected: None,
        };
        tools.start_export(&input);
        assert!(tools.export.job.is_none());
        assert!(tools
            .export
            .message
            .as_ref()
            .unwrap()
            .contains("stopped capture"));
        tools.export.scope = ExportScope::Displayed;
        tools.start_export(&input);
        assert!(tools.export.job.is_some());
        let deadline = Instant::now() + Duration::from_secs(10);
        while tools.export.job.is_some() {
            assert!(Instant::now() < deadline, "export did not finish");
            run_frame(&ctx, &mut tools, &snapshot, &rows, vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
        let message = tools.export.message.clone().unwrap();
        assert!(message.contains("Exported 40 frames"), "{message}");
        let text = std::fs::read_to_string(dir.path().join("view.csv")).unwrap();
        assert_eq!(text.lines().count(), 41);
    }

    #[test]
    fn default_export_path_is_a_timestamped_file_in_the_project_folder() {
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 12, 14, 9, 5, 7)
            .unwrap();
        let path = default_export_path(Path::new("/ecu"), ExportFormat::Blf, now);
        assert_eq!(path, Path::new("/ecu").join("trace-20261214-090507.blf"));
    }

    #[test]
    fn open_project_prefills_the_export_into_the_project_folder() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("canexus.toml"), b"").unwrap();
        let snapshot = Snapshot::default();
        let events: Vec<_> = (0..5).map(frame).collect();
        let rows = rows_of(&events);
        let ctx = egui::Context::default();
        let mut tools = TraceTools::default();
        tools.export.open = true;
        tools.export.format = ExportFormat::Csv;
        let input = FrameInput {
            panel: Panel::Trace,
            snapshot: &snapshot,
            page_index: 0,
            rows: &rows,
            columns: &[],
            view: &ViewContext::default(),
            controls: None,
            project_dir: Some(project.path()),
            selected: None,
        };
        ctx.run_ui(egui::RawInput::default(), |ui| {
            tools.export_dialog(ui.ctx(), &input)
        })
        .textures_delta
        .clear();
        let path = PathBuf::from(&tools.export.path);
        assert_eq!(path.parent(), Some(project.path()));
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("csv"));
        assert!(tools.export.allow_project);
        // A path the user already chose is never replaced.
        tools.export.path = "/elsewhere/x.csv".into();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            tools.export_dialog(ui.ctx(), &input)
        })
        .textures_delta
        .clear();
        assert_eq!(tools.export.path, "/elsewhere/x.csv");
        // The default target is accepted without a refusal round trip.
        tools.export.path = path.display().to_string();
        tools.export.scope = ExportScope::Displayed;
        tools.start_export(&input);
        assert!(tools.export.job.is_some(), "{:?}", tools.export.message);
        let deadline = Instant::now() + Duration::from_secs(10);
        while tools.export.job.is_some() {
            assert!(Instant::now() < deadline, "export did not finish");
            run_frame(&ctx, &mut tools, &snapshot, &rows, vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(path.is_file(), "{:?}", tools.export.message);
    }

    #[test]
    fn selected_find_match_keeps_selection_fill_in_both_themes() {
        let ctx = egui::Context::default();
        let snapshot = Snapshot::default();
        let events: Vec<_> = (0..4).map(frame).collect();
        let rows = rows_of(&events);
        let mut tools = TraceTools::default();
        tools.selection.sync_mode(TraceMode::Chronological);
        tools.selection.click(1, ClickKind::Plain, &rows);
        tools.search.open();
        tools.search.mode = SearchMode::Hex;
        tools.search.query = "02 03".into();
        run_frame(&ctx, &mut tools, &snapshot, &rows, vec![]);
        assert!(tools.search.is_match(1));
        canexus_studio::design_system::configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let style = ctx.style_of(theme);
            let visuals = &style.visuals;
            assert_eq!(
                tools.row_fill(1, visuals),
                Some(crate::trace_style::selected_fill(
                    &canexus_studio::design_system::theme_for(visuals),
                ))
            );
            assert_eq!(
                tools.row_fill(2, visuals),
                Some(
                    StatusKind::Warning
                        .container(visuals)
                        .0
                        .gamma_multiply(0.55)
                )
            );
        }
    }

    #[test]
    fn switching_modes_clears_the_selection_limit_notice() {
        let mut selection = Selection::default();
        selection.sync_mode(TraceMode::Chronological);
        selection.capped = true;
        selection.sync_mode(TraceMode::Chronological);
        assert!(selection.capped);
        selection.sync_mode(TraceMode::Fixed);
        assert!(!selection.capped);
        assert!(selection.is_empty());
    }

    #[test]
    fn session_reset_drops_selection_and_search() {
        let events: Vec<_> = (0..4).map(frame).collect();
        let rows = rows_of(&events);
        let mut tools = TraceTools::default();
        tools.selection.sync_mode(TraceMode::Chronological);
        tools.selection.click(2, ClickKind::Plain, &rows);
        tools.search.open();
        tools.search.query = "02".into();
        tools.notify("x".into());
        tools.reset_session();
        assert!(tools.selection.is_empty());
        assert!(!tools.search.open && !tools.search.is_match(2));
        assert!(tools.notice.is_none());
        assert!(tools.row_fill(2, &egui::Visuals::dark()).is_none());
    }
}
