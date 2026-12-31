mod access_panel;
mod area_fit;
mod build_identity;
mod bus_stats;
mod bus_stats_panel;
mod canopen_description;
mod canopen_live;
mod canopen_network;
mod canopen_panel;
mod canopen_sources;
mod capture;
mod channel_map_ui;
mod channel_names;
mod command_palette;
mod computed_signals;
mod craft_next_host;
mod dbc_library;
mod dbc_observer;
mod demo_project;
mod demo_traffic;
mod diagnostics;
mod diagnostics_panel;
mod external_observers;
mod extra_trace;
mod file_picker;
mod generator_panel;
mod hardware_source;
mod import;
mod inspector_diff;
mod j1939_frames;
mod j1939_transport;
mod j1939_widgets;
mod keymap;
#[cfg(test)]
mod live_offline;
mod macros;
mod msg_timing;
mod native_monitors;
mod native_renderer;
mod offline_source;
mod parameter_set_menu;
mod plot;
mod plugin_ui;
mod project_navigation;
mod project_pages;
mod project_record;
mod project_start;
mod project_ui;
mod property_inspector;
mod recording_controller;
#[cfg(test)]
mod recording_fixtures;
mod recording_ui;
mod replay_bus;
mod replay_find;
mod replay_scripts;
mod replay_triggers;
mod replay_uds;
mod replay_window;
mod script_modules;
mod script_tx;
mod script_ui;
mod send_engine;
mod send_list_file;
mod send_model;
mod send_panel;
mod sequence_host;
mod sequence_model;
mod sequence_panel;
mod service_link;
mod shell_preferences;
mod signal_favorites;
mod signal_picker;
mod signal_store;
mod signals;
mod spill_pages;
mod spill_ui;
mod symbol_favorites;
mod system_diagnostics;
mod timing_section;
mod trace_bookmarks;
mod trace_bus_events;
mod trace_change;
mod trace_change_marks;
mod trace_clear;
mod trace_controls;
mod trace_export;
mod trace_filter_files;
mod trace_filter_groups;
mod trace_filter_ui;
mod trace_format;
mod trace_observers;
mod trace_pins;
mod trace_presets;
mod trace_profile;
mod trace_projection;
mod trace_query;
mod trace_query_view;
mod trace_related;
mod trace_search;
mod trace_signal_filter;
mod trace_signals;
mod trace_style;
mod trace_timing;
mod trace_tools;
mod trace_unseen;
mod trace_values;
mod trigger_actions;
mod trigger_host;
mod trigger_model;
mod trigger_panel;
mod tx_service;
mod uds_live;
use canexus_plugin_uds::capture as uds_capture;
mod value_scale;
mod value_table;
mod vehicle_sim;
mod virtual_xcp;
mod workspace_layout;
mod write_console;
mod xcp_commands;
#[cfg(test)]
#[path = "project_pages/xcp/tests/fixture.rs"]
mod xcp_fixture;
mod xcp_names;
mod xcp_symbols;
mod xy_plot;

use crate::toolbar_icons::{icon_button, small_icon_button};
use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{EventDirection, Observed, RawEventId},
    ingest::ResourceManager,
    plugin_host::trace_view,
    trace_history::SequenceAnchor,
};
use canexus_studio::{app_icon, design_system, toolbar_icons};
use capture::{Capture, CapturePressure, PageRequests, Snapshot, TriggerLink, TxLink, ROW_LIMIT};
use craft_ui::{
    docking::{Action, DockContent, Layout, Node, Permissions, Placement, Target},
    layout::{SplitAxis, SplitSize},
};
use design_system::{
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
    legacy_host::configure_theme,
};
use eframe::egui;
use native_renderer::configure_renderer;
use shell_preferences::Group as ToolbarGroup;
use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use toolbar_icons::{toolbar_icon, ToolbarIcon};
use trace_controls::{Column, ModeControls, TraceControls};
use trace_filter_ui::FilterField;
use trace_format::{NumberBase, TimeMode, ViewContext};
use trace_projection::{project_rows, same_identity, TraceMode, TraceRow};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Panel {
    Trace,
    ComparisonTrace,
    Inspector,
    Diagnostics,
    Odx,
    Canopen,
    Signals,
    Plot,
    Send,
    Trigger,
    BusStatistics,
    /// Hidden by default: application-service approvals and audit (DEV-017).
    AccessAudit,
    /// A portable widget with its own instance binding in the active page.
    ProjectWidget(u16),
}

fn panel_label(panel: &Panel) -> &'static str {
    match panel {
        Panel::Trace => "Trace",
        Panel::ComparisonTrace => "Comparison Trace",
        Panel::Inspector => "Inspector",
        Panel::Diagnostics => "Diagnostics",
        Panel::Odx => "ODX Browser",
        Panel::Canopen => "CANopen",
        Panel::Signals => "Signals",
        Panel::Plot => "Plot",
        Panel::Send => "Send",
        Panel::Trigger => "Trigger",
        Panel::BusStatistics => "Bus Statistics",
        Panel::AccessAudit => "Access & Audit",
        Panel::ProjectWidget(_) => "Project widget",
    }
}

const SEQUENCE_WIDTH: f32 = 112.0;
const COLUMNS: [(Column, &str, f32); 1] = [(Column::Sequence, "Sequence", SEQUENCE_WIDTH)];

const OPTIONAL_COLUMNS: [(Column, &str, f32); 13] = [
    (Column::Time, "Time (s)", 90.0),
    (Column::Delta, "Delta ID+ch (s)", 100.0),
    (Column::Channel, "Channel", 72.0),
    (Column::Dir, "Dir", 52.0),
    (Column::Id, "CAN ID", 100.0),
    (Column::Name, "Name", 150.0),
    (Column::Format, "Format", 85.0),
    (Column::Flags, "Flags", 100.0),
    (Column::Dlc, "DLC", 48.0),
    (Column::Length, "Length", 64.0),
    (Column::Data, "Data", 82.0),
    (Column::Count, "Count", 72.0),
    (Column::Cycle, "Cycle (ms)", 90.0),
];

#[derive(Clone, Copy)]
struct TraceColumnDrag {
    panel: Panel,
    column: Column,
}

fn visible_columns(
    mode: TraceMode,
    columns: &workspace_layout::TraceColumns,
) -> Vec<(Column, &'static str, f32)> {
    columns
        .order
        .iter()
        .filter_map(|&column| {
            if !columns.visible(column) || !column.applies_in(mode) {
                return None;
            }
            let (_, label, _) = COLUMNS
                .iter()
                .chain(OPTIONAL_COLUMNS.iter())
                .find(|(candidate, _, _)| *candidate == column)?;
            Some((column, *label, columns.width(column)))
        })
        .collect()
}

/// Columns drawn by a view: the profile's fixed set, or the view's own
/// layout for the Classic profile. Widths always come from the layout.
fn profile_columns(
    profile: trace_profile::TraceProfile,
    mode: TraceMode,
    columns: &workspace_layout::TraceColumns,
    layouts: &[trace_profile::ProfileLayout],
) -> Vec<(Column, &'static str, f32)> {
    let Some(shown) = trace_profile::shown_columns(layouts, profile, mode) else {
        let mut visible = visible_columns(mode, columns);
        if visible.is_empty() {
            // Rows need one cell to stay visible and selectable.
            visible.push((
                Column::Sequence,
                column_label(Column::Sequence),
                columns.width(Column::Sequence),
            ));
        }
        return visible;
    };
    shown
        .into_iter()
        .map(|column| (column, column_label(column), columns.width(column)))
        .collect()
}

/// Header of a column that shows the age of Fixed rows.
const AGE_LABEL: &str = "Age (s)";

/// Header label of `column`.
fn column_label(column: Column) -> &'static str {
    match column {
        Column::Interpretation => return "Interpretation",
        Column::Age => return AGE_LABEL,
        Column::Status => return "Status",
        Column::Change => return "Change",
        Column::Reference => return "vs Reference",
        Column::Plugin { .. } => return "Plugin value",
        _ => {}
    }
    COLUMNS
        .iter()
        .chain(OPTIONAL_COLUMNS.iter())
        .find(|(candidate, _, _)| *candidate == column)
        .map_or("", |(_, label, _)| *label)
}

struct Trace {
    mode: TraceMode,
    controls: TraceControls,
    columns: workspace_layout::TraceColumns,
    selected: Option<Observed<CanFrame>>,
    /// Mode in which `selected` was chosen. A Fixed selection follows the
    /// latest frame of its message while the view stays Fixed; any other
    /// selection is one exact occurrence and is never replaced by a newer
    /// or same-named frame (REQ-TRACE-072).
    selected_in: TraceMode,
    /// Immutable user-selected comparison frame, scoped to this view/session.
    diff_reference: Option<Observed<CanFrame>>,
    /// Presentation-time change highlight state of the Fixed rows.
    change_marks: trace_change_marks::ChangeMarks,
    /// Payloads shown last in Fixed rows, to emphasize changed bytes.
    shown_payloads: trace_style::ShownPayloads,
    /// Bus-event display state of this view (REQ-TRACE-019).
    bus_events: trace_bus_events::BusEventView,
    jump_to_live_pending: bool,
    page_anchor: SequenceAnchor,
    /// Display edge to show once a page requested by scrolling past the
    /// opposite edge has arrived; keeps the rows next to the page boundary
    /// in view instead of jumping to an arbitrary offset.
    edge_landing: Option<PageEdge>,
    /// Vertical offset of the chronological table in the last frame; tells
    /// scrolling up from rows arriving below the viewport.
    last_offset: f32,
    /// Whether this view's filter row is shown. Per view and transient; the
    /// Comparison Trace starts collapsed to leave rows visible in small windows.
    filters_open: bool,
    /// Whether the column editor is shown; toggled from the paging row.
    columns_open: bool,
    /// Whether the observer editor is shown.
    observers_open: bool,
    /// Per-view placement preference; narrow panes keep the inline editors.
    tool_edge: trace_filter_ui::Edge,
    /// Unseen-event reference of this view; see `trace_unseen`.
    unseen: trace_unseen::UnseenTracker,
    /// Label of the last report, drawn while the view is not following live.
    unseen_label: Option<String>,
    /// Reused by the Delta column so no map is allocated per frame.
    delta_scratch: std::cell::RefCell<trace_projection::DeltaScratch>,
    /// Selection, search and export of this view (REQ-TRACE-012/013/017).
    tools: trace_tools::TraceTools,
    filter_ui: trace_filter_ui::FilterUiState,
    /// Inline decoded signal expansion of this view (REQ-TRACE-014/056).
    expansion: trace_signals::Expansion,
    /// Whole-history query of this view (REQ-TRACE-048/051).
    query: trace_query_view::ViewQuery,
    /// Whether the last frame was served by the query.
    query_active: bool,
    /// Set while the user cleared this view; hides the earlier frames.
    cleared: Option<trace_clear::ViewClear>,
    /// Bookmarks shared by both views (REQ-TRACE-020).
    bookmarks: trace_bookmarks::Shared,
    /// Trace View descriptors of the active plugins, refreshed by the
    /// application each frame (REQ-TRACE-067).
    provider_catalogs: Rc<[trace_view::Catalog]>,
    /// Requested plugin context action: provider, view and action IDs.
    provider_request: Option<(String, String, String)>,
    /// Graphics and Numeric widgets on screen, refreshed by the application
    /// each frame.
    measurement_widgets: Rc<trace_signals::MeasurementWidgets>,
    /// Signals the user asked to add to one of them.
    add_to_widget: Option<trace_signals::AddRequest>,
    /// Frame chosen in the row menu to be shown in a plot.
    show_in_plot: Option<Observed<CanFrame>>,
    /// Frame whose message is to be shown in the Bus Statistics.
    show_in_statistics: Option<Observed<CanFrame>>,
    /// A section to time, taken by the application.
    time_section: Option<timing_section::Bounds>,
    /// Latest reply or error of this view's plugin context action.
    provider_reply: Option<String>,
    /// Provider and view of a submitted action whose reply is outstanding.
    provider_pending: Option<(String, String)>,
    /// Computed plugin column values, shared by all Traces.
    provider_values: trace_values::SharedValues,
    /// Displayed frames whose plugin values are outstanding; taken by the
    /// application each frame.
    provider_rows: Vec<Observed<CanFrame>>,
}

impl Default for Trace {
    fn default() -> Self {
        Self {
            mode: TraceMode::Chronological,
            controls: TraceControls::default(),
            columns: workspace_layout::TraceColumns::default(),
            selected: None,
            selected_in: TraceMode::Chronological,
            diff_reference: None,
            change_marks: trace_change_marks::ChangeMarks::default(),
            shown_payloads: trace_style::ShownPayloads::default(),
            bus_events: trace_bus_events::BusEventView::default(),
            jump_to_live_pending: false,
            page_anchor: SequenceAnchor::Latest,
            edge_landing: None,
            last_offset: 0.0,
            filters_open: false,
            columns_open: false,
            observers_open: false,
            tool_edge: trace_filter_ui::Edge::Left,
            unseen: trace_unseen::UnseenTracker::default(),
            unseen_label: None,
            delta_scratch: Default::default(),
            tools: Default::default(),
            filter_ui: Default::default(),
            expansion: Default::default(),
            query: Default::default(),
            query_active: false,
            cleared: None,
            bookmarks: trace_bookmarks::BookmarkStore::shared(),
            provider_catalogs: Rc::from(Vec::new()),
            provider_request: None,
            measurement_widgets: Rc::from(Vec::new()),
            add_to_widget: None,
            show_in_plot: None,
            show_in_statistics: None,
            time_section: None,
            provider_reply: None,
            provider_pending: None,
            provider_values: Default::default(),
            provider_rows: Vec::new(),
        }
    }
}

impl Trace {
    /// The selected plugin Trace View: `None` for a built-in profile, the
    /// fallback reason while its provider does not resolve.
    fn provider_view(&self) -> Option<Result<trace_profile::ProviderView, String>> {
        self.controls
            .provider
            .as_ref()
            .map(|binding| trace_profile::resolve_provider(&self.provider_catalogs, binding))
    }

    /// Columns drawn in `mode`: a resolved plugin view, else the built-in
    /// profile (the stored one also serves as the fallback).
    fn drawn_columns(
        &self,
        provider: Option<&trace_profile::ProviderView>,
        mode: TraceMode,
    ) -> Vec<(Column, &'static str, f32)> {
        let mut columns = match provider {
            Some(provider) => provider
                .columns(mode)
                .into_iter()
                .map(|column| (column, column_label(column), self.columns.width(column)))
                .collect(),
            None => profile_columns(
                self.controls.display.profile,
                mode,
                &self.columns,
                &self.controls.layouts,
            ),
        };
        // The age takes the place of the timestamp; it is not a second column.
        if self.shows_age(mode) {
            for (column, label, _) in &mut columns {
                if *column == Column::Time {
                    *label = AGE_LABEL;
                }
            }
        }
        // A pinned comparison reference adds its column, after Change when
        // shown; clearing the reference removes it again (REQ-TRACE-069).
        if self.diff_reference.is_some() {
            let at = columns
                .iter()
                .position(|(column, _, _)| *column == Column::Change)
                .map_or(columns.len(), |index| index + 1);
            columns.insert(
                at,
                (
                    Column::Reference,
                    column_label(Column::Reference),
                    self.columns.width(Column::Reference),
                ),
            );
        }
        columns
    }

    /// Whether the current view draws the Delta column. Profiles and plugin
    /// views define their own columns, so the Classic layout alone does not
    /// decide it.
    fn delta_drawn(&self) -> bool {
        let provider = self.provider_view().and_then(Result::ok);
        self.drawn_columns(provider.as_ref(), self.mode)
            .iter()
            .any(|(column, _, _)| *column == Column::Delta)
    }

    /// Profile whose row semantics apply: a plugin view uses the semantic
    /// name fallback and Age reference; its summary comes from the view.
    fn effective_display(
        &self,
        provider: Option<&trace_profile::ProviderView>,
    ) -> (trace_profile::TraceProfile, trace_profile::SummaryPolicy) {
        match provider {
            Some(provider) => (trace_profile::TraceProfile::Semantic, provider.summary()),
            None => (self.controls.display.profile, self.controls.display.summary),
        }
    }

    fn jump_to_live(&mut self) {
        self.mode = TraceMode::Chronological;
        let controls = self.controls.get_mut(self.mode);
        controls.sort_only(Column::Sequence, false);
        controls.follow = true;
        self.jump_to_live_pending = true;
        self.page_anchor = SequenceAnchor::Latest;
        self.edge_landing = None;
    }

    /// Applies a header sort; `further` adds the column to the ones sorted by
    /// instead of replacing them. Manual chronological sorting pauses only this
    /// Trace's live following; Fixed row ordering remains independent.
    fn set_sort(&mut self, column: Column, further: bool) {
        let sequence_drawn = {
            let provider = self.provider_view().and_then(Result::ok);
            self.drawn_columns(provider.as_ref(), self.mode)
                .iter()
                .any(|(column, _, _)| *column == Column::Sequence)
        };
        let controls = self.controls.get_mut(self.mode);
        let alone = controls.sort == column && controls.then.is_empty();
        if further {
            controls.cycle_sort(column);
        } else if alone && controls.descending && !sequence_drawn {
            // Without a Sequence header the third click restores its order.
            controls.sort_only(Column::Sequence, false);
        } else {
            controls.sort_only(column, alone && !controls.descending);
        }
        if self.mode == TraceMode::Chronological {
            controls.follow = false;
        }
        self.jump_to_live_pending = false;
    }

    /// Whether the Time column shows ages. Only Fixed rows have one.
    fn shows_age(&self, mode: TraceMode) -> bool {
        mode == TraceMode::Fixed && self.controls.display.age
    }

    /// Hides everything `live` holds from this view and returns to the live
    /// end. Capture, recording, the shared history, filters and columns stay.
    fn clear_view(&mut self, live: &Snapshot) {
        self.cleared = Some(trace_clear::ViewClear::at(live));
        self.selected = None;
        self.bus_events.selected = None;
        self.tools.selection.reset();
        self.change_marks.clear();
        self.shown_payloads.clear();
        self.expansion.clear();
        self.query.reset();
        self.page_anchor = SequenceAnchor::Latest;
        self.edge_landing = None;
        self.reset_unseen();
    }

    /// Shows frames hidden by [`Self::clear_view`] again when the user
    /// navigates to one of them.
    fn reveal(&mut self, sequence: u64) {
        if sequence < self.first_visible() {
            self.cleared = None;
        }
    }

    /// First sequence this view shows.
    fn first_visible(&self) -> u64 {
        self.cleared
            .as_ref()
            .map_or(0, trace_clear::ViewClear::first_visible)
    }

    /// Hides the cleared frames in this view's copy of the snapshot. A clear
    /// of an earlier session or replay window is dropped.
    fn apply_clear(&mut self, snapshot: &mut Snapshot) {
        self.cleared.take_if(|clear| !clear.applies_to(snapshot));
        if let Some(clear) = &mut self.cleared {
            clear.apply(snapshot);
        }
    }

    /// Whether this view is away from the live end: frozen, paged back, or
    /// (chronological only) Follow off. Fixed rows update in place, so Follow
    /// does not apply there.
    fn is_paused(&self, frozen: bool) -> bool {
        frozen
            || self.page_anchor != SequenceAnchor::Latest
            || (self.mode == TraceMode::Chronological && !self.controls.get(self.mode).follow)
    }

    /// Updates the unseen-event label from the live snapshot in O(1).
    fn refresh_unseen(&mut self, frozen: bool, live: &Snapshot) {
        let paused = self.is_paused(frozen);
        self.unseen.observe(paused, live);
        let filters = self.controls.get(self.mode).any_filter_active() || self.changed_only();
        self.unseen_label = self
            .unseen
            .report(live, filters)
            .map(|report| report.label());
    }

    /// Whether the Changed-only filter applies to the current mode.
    fn changed_only(&self) -> bool {
        self.mode == TraceMode::Fixed && self.controls.changed_only
    }

    /// Forgets the unseen-event reference, e.g. on Jump to Live or a new session.
    fn reset_unseen(&mut self) {
        self.unseen = Default::default();
        self.unseen_label = None;
    }

    fn reset_columns(&mut self) {
        self.columns = workspace_layout::TraceColumns::default();
    }

    /// Rows of the current view without DBC names or a measurement start.
    #[cfg(test)]
    fn rows<'a>(&self, snapshot: &'a Snapshot) -> Result<Vec<TraceRow<'a>>, &'static str> {
        self.rows_in(snapshot, 0, &ViewContext::default())
    }

    /// Rows of view `index`. With a whole-history query the snapshot already
    /// holds the filtered, sorted and aggregated page; otherwise this
    /// projects, filters and sorts the current page. DBC names are looked up
    /// only while a Name filter or sort needs them.
    fn rows_in<'a>(
        &self,
        snapshot: &'a Snapshot,
        index: usize,
        ctx: &ViewContext<'_>,
    ) -> Result<Vec<TraceRow<'a>>, &'static str> {
        let controls = self.controls.get(self.mode);
        controls.parse_filters()?;
        if let Some(query) = &snapshot.query[index] {
            if self.changed_only() {
                // Changed-only requires filtering the whole result before
                // pagination, not merely filtering the materialised page.
                return Err(CHANGED_ONLY_QUERY);
            }
            return Ok(snapshot
                .rows
                .iter()
                .zip(query.stats.iter())
                .map(|(event, stat)| TraceRow {
                    event,
                    first_sequence: stat.first_sequence,
                    count: stat.count,
                    cycle_ticks: stat.cycle_ticks,
                    delta_ns: stat.delta_ns,
                    previous: stat.previous.as_ref(),
                    gap_since_previous: stat.gap_since_previous,
                    accompanies: stat.accompanies,
                })
                .collect());
        }
        let mut rows = project_rows(snapshot.rows.iter(), self.mode);
        let chronological_changes = self.mode == TraceMode::Chronological
            && !matches!(self.provider_view(), Some(Ok(_)))
            && trace_profile::shown_columns(
                &self.controls.layouts,
                self.controls.display.profile,
                self.mode,
            )
            .is_some_and(|columns| columns.contains(&Column::Change));
        if chronological_changes {
            trace_projection::annotate_previous(&mut rows);
        }
        if self.mode == TraceMode::Fixed || chronological_changes {
            // Unavailable history between two occurrences breaks the
            // comparison continuity of their row (REQ-TRACE-069).
            trace_projection::fence_gaps(&mut rows, &snapshot.gaps[index.min(1)]);
        }
        if self.mode == TraceMode::Chronological
            && (self.delta_drawn() || controls.sort_place(Column::Delta).is_some())
        {
            trace_projection::annotate_same_id_deltas(
                &mut rows,
                &mut self.delta_scratch.borrow_mut(),
            );
        }
        // Page path only: the signal filter decodes at most one page here.
        let filters = controls.parse_filters_with(ctx.dbc)?;
        rows.retain(|row| filters.matches(row, ctx));
        if self.changed_only() {
            let unknown = self.controls.changed_unknown;
            rows.retain(
                |row| match trace_change::row_change(ctx.dbc, ctx.transfers, row) {
                    trace_change::Change::Changed { .. } => true,
                    trace_change::Change::Unknown(_) => unknown,
                    trace_change::Change::Unchanged => false,
                },
            );
        }
        if self.mode == TraceMode::Fixed && controls.sort == Column::Sequence {
            if controls.descending {
                rows.reverse();
            }
            return Ok(rows);
        }
        if !controls.then.is_empty() {
            trace_query::sort_page(&mut rows, controls, self.mode, ctx);
            return Ok(rows);
        }
        if controls.sort == Column::Data {
            rows.sort_unstable_by(|a, b| {
                (a.event.value.data(), a.first_sequence)
                    .cmp(&(b.event.value.data(), b.first_sequence))
            });
        } else if controls.sort == Column::Name {
            rows.sort_by_cached_key(|row| (ctx.frame_name(row.event), row.first_sequence));
        } else {
            rows.sort_unstable_by_key(|row| {
                (
                    trace_controls::numeric_sort_key(controls.sort, row),
                    row.first_sequence,
                )
            });
        }
        if controls.descending {
            rows.reverse();
        }
        Ok(rows)
    }

    /// Selects an exact raw observation without substituting a Fixed aggregate.
    fn select_exact_plot_sample(&mut self, snapshot: &Snapshot, id: RawEventId) -> bool {
        if self.mode != TraceMode::Chronological {
            return false;
        }
        let Some(event) = snapshot.rows.iter().find(|event| event.id == id) else {
            return false;
        };
        self.selected = Some(*event);
        self.selected_in = TraceMode::Chronological;
        self.expansion.clear_signal_focus();
        self.bus_events.selected = None;
        true
    }

    /// Selects `event` for the Inspector with the intent of the current
    /// mode: the message in Fixed, the exact occurrence otherwise.
    fn select(&mut self, event: Observed<CanFrame>) {
        self.selected = Some(event);
        self.selected_in = self.mode;
        self.bus_events.selected = None;
    }

    /// Keeps the selection intent across mode changes (REQ-TRACE-072). While
    /// Fixed, a message selection tracks the frame its row shows; after a
    /// switch to Chronological it stays on exactly that last shown frame.
    /// An exact occurrence is never touched.
    fn sync_selection(&mut self, rows: &[Observed<CanFrame>]) {
        let Some(selected) = self.selected else {
            return;
        };
        if self.selected_in != TraceMode::Fixed {
            return;
        }
        match self.mode {
            TraceMode::Fixed => {
                if let Some(latest) = rows
                    .iter()
                    .rev()
                    .find(|event| same_identity(event, &selected))
                {
                    self.selected = Some(*latest);
                    self.expansion.follow_signal_focus(latest);
                }
            }
            TraceMode::Chronological => self.selected_in = TraceMode::Chronological,
        }
    }

    /// Sequence of a selected exact occurrence that the Fixed row of its
    /// message does not show (an older frame, or a message without a row in
    /// this page). `None` outside Fixed or for a message selection.
    fn historical_selection(&self, rows: &[Observed<CanFrame>]) -> Option<u64> {
        let selected = self.selected.as_ref()?;
        if self.mode != TraceMode::Fixed || self.selected_in == TraceMode::Fixed {
            return None;
        }
        let shown = rows
            .iter()
            .rev()
            .find(|event| same_identity(event, selected));
        (shown.map(|event| event.id) != Some(selected.id)).then_some(selected.id.sequence)
    }

    /// Opens the exact source frame `event` in Chronological: selects that
    /// occurrence and requests a page at its sequence. Filters and sort of
    /// either mode are left unchanged; a view that cannot page there says so.
    fn show_source_frame(&mut self, panel: Panel, event: Observed<CanFrame>) {
        self.show_source_sequence(panel, event.id.sequence);
        self.select(event);
    }

    /// Shows a match of a search in the recording. The replay stands there, so
    /// it is at the end of the view, also with filters.
    fn show_found(&mut self, event: Observed<CanFrame>) {
        self.page_anchor = SequenceAnchor::Latest;
        self.edge_landing = None;
        self.expansion.clear_signal_focus();
        self.controls.get_mut(self.mode).follow = true;
        self.select(event);
    }

    /// Pages to a frame that is known only by its sequence.
    fn show_source_sequence(&mut self, panel: Panel, sequence: u64) {
        self.mode = TraceMode::Chronological;
        self.expansion.clear_signal_focus();
        self.bookmarks
            .borrow_mut()
            .request_source_jump(panel, sequence);
    }

    fn inspected_frame<'a>(&'a self, snapshot: &'a Snapshot) -> Option<&'a Observed<CanFrame>> {
        let selected = self.selected.as_ref()?;
        if self.mode == TraceMode::Fixed && self.selected_in == TraceMode::Fixed {
            snapshot
                .rows
                .iter()
                .rev()
                .find(|event| same_identity(event, selected))
        } else {
            // An exact occurrence stays inspectable while the session's RAM
            // history retains it, even outside the displayed page; it is the
            // selected frame itself, never a substitute (REQ-TRACE-072).
            snapshot
                .rows
                .iter()
                .find(|event| event.id == selected.id)
                .or_else(|| {
                    snapshot
                        .oldest
                        .zip(snapshot.newest)
                        .is_some_and(|(oldest, newest)| {
                            (oldest..=newest).contains(&selected.id.sequence)
                        })
                        .then_some(selected)
                })
        }
    }
}

/// Whether a viewport that was following live has actually moved above its
/// vertical end. Short content and sub-point layout jitter do not count.
fn left_vertical_end(
    was_following: bool,
    content_height: f32,
    viewport_height: f32,
    offset: f32,
) -> bool {
    const END_TOLERANCE: f32 = 1.0;
    let max_offset = content_height - viewport_height;
    was_following && max_offset > END_TOLERANCE && offset < max_offset - END_TOLERANCE
}

/// Display edge of a Trace table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PageEdge {
    Top,
    Bottom,
}

impl PageEdge {
    const fn opposite(self) -> Self {
        match self {
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

/// Edge a wheel gesture pushes against: the view already rests at that end
/// and the wheel still scrolls beyond it. Positive `wheel` scrolls up.
fn pushed_edge(
    content_height: f32,
    viewport_height: f32,
    offset: f32,
    wheel: f32,
) -> Option<PageEdge> {
    const EDGE_TOLERANCE: f32 = 1.0;
    let max_offset = (content_height - viewport_height).max(0.0);
    if wheel > 0.0 && offset <= EDGE_TOLERANCE {
        Some(PageEdge::Top)
    } else if wheel < 0.0 && offset >= max_offset - EDGE_TOLERANCE {
        Some(PageEdge::Bottom)
    } else {
        None
    }
}

/// Anchors of the retained pages before and after the shown sequence page.
fn adjacent_pages(snapshot: &Snapshot) -> (Option<SequenceAnchor>, Option<SequenceAnchor>) {
    let first = snapshot.rows.first().map(|event| event.id.sequence);
    let last = snapshot.rows.last().map(|event| event.id.sequence);
    let older = first
        .filter(|first| snapshot.oldest.is_some_and(|oldest| oldest < *first))
        .map(SequenceAnchor::Before);
    let newer = last
        .filter(|last| snapshot.newest.is_some_and(|newest| *last < newest))
        .and_then(|last| last.checked_add(1))
        .map(SequenceAnchor::AtOrAfter);
    (older, newer)
}

/// Page to load when scrolling past `edge`; a descending sequence sort shows
/// the newest rows at the top.
fn edge_page(
    edge: PageEdge,
    descending: bool,
    older: Option<SequenceAnchor>,
    newer: Option<SequenceAnchor>,
) -> Option<SequenceAnchor> {
    match (edge, descending) {
        (PageEdge::Top, false) | (PageEdge::Bottom, true) => older,
        (PageEdge::Bottom, false) | (PageEdge::Top, true) => newer,
    }
}

/// Vertical wheel movement this frame, excluding Shift (horizontal) and
/// Ctrl/Cmd (zoom) gestures.
fn vertical_wheel(ctx: &egui::Context) -> f32 {
    ctx.input(|input| {
        input
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::MouseWheel {
                    delta, modifiers, ..
                } if !modifiers.shift && !modifiers.command && !modifiers.ctrl => Some(delta.y),
                _ => None,
            })
            .sum()
    })
}

/// Scroll-state salt per Trace mode, so modes never share a scroll offset.
fn trace_scroll_id_salt(mode: TraceMode) -> &'static str {
    match mode {
        TraceMode::Chronological => "trace-rows-chronological",
        TraceMode::Fixed => "trace-rows-fixed",
    }
}

fn apply_saved_trace_preferences(
    primary: &mut Trace,
    comparison: &mut Trace,
    primary_preferences: Option<trace_controls::TracePreferences>,
    comparison_preferences: Option<trace_controls::TracePreferences>,
) {
    if let Some(preferences) = primary_preferences {
        primary.controls.restore_preferences(preferences);
    }
    if let Some(preferences) = comparison_preferences {
        comparison.controls.restore_preferences(preferences);
    }
    primary.filters_open |= has_active_filters(primary);
    comparison.filters_open |= has_active_filters(comparison);
}

/// Whether any mode of `trace` has an active column filter, so a restored
/// filter is never hidden behind a collapsed row.
fn has_active_filters(trace: &Trace) -> bool {
    [TraceMode::Chronological, TraceMode::Fixed]
        .into_iter()
        .any(|mode| {
            !active_filter_columns(trace.controls.get(mode), mode).is_empty()
                || trace.controls.get(mode).signal_filter_active()
                || {
                    let groups = &trace.controls.get(mode).groups;
                    !groups.groups.is_empty() && !groups.is_starter()
                }
        })
}

fn trace_panel_visible(layout: &Layout<Panel>, panel: Panel) -> bool {
    fn visible(node: &Node<Panel>, panel: Panel) -> bool {
        match node {
            Node::Tabs { panels, active } => panels.get(*active) == Some(&panel),
            Node::Split { first, second, .. } => visible(first, panel) || visible(second, panel),
            Node::Stack { entries } => entries
                .iter()
                .any(|entry| entry.panel == panel && entry.open),
            Node::Dock { columns, .. } => columns
                .iter()
                .flat_map(|column| &column.groups)
                .any(|group| !group.minimized && group.active_panel() == Some(&panel)),
            _ => false,
        }
    }
    layout.contains(&panel)
        && (layout
            .root
            .as_ref()
            .is_some_and(|root| visible(root, panel))
            || layout
                .floating
                .iter()
                .any(|window| !window.minimized && visible(&window.root, panel)))
}

struct Panels<'a> {
    snapshot: &'a Snapshot,
    raw_snapshot: &'a Snapshot,
    project_bindings: Option<&'a mut [project_pages::Binding]>,
    plugins: &'a mut plugin_ui::PluginUi,
    project_page: Option<&'a str>,
    maximized_panel: Option<Panel>,
    widget_chrome_action: &'a mut Option<project_pages::WidgetChromeAction>,
    project: &'a mut project_ui::ProjectUi,
    measurement_configuration_locked: bool,
    measurement_model: Option<&'a canexus_project::WorkspaceDefinition>,
    hardware: &'a mut hardware_source::HardwareUi,
    uses_hardware: bool,
    extra_traces: &'a mut HashMap<Panel, extra_trace::ExtraTrace>,
    comparison_snapshot: &'a Snapshot,
    /// Per-view freeze flags: `[primary, comparison]` (REQ-TRACE-023/054).
    frozen: [bool; 2],
    primary: &'a mut Trace,
    comparison: &'a mut Trace,
    inspector_source: &'a mut Panel,
    inspector_states: &'a mut HashMap<Panel, property_inspector::InspectorState>,
    presets: &'a mut trace_presets::TracePresets,
    jump_to_live: &'a mut Option<Panel>,
    /// Trace panel whose header freeze button was clicked this frame.
    freeze_toggle: &'a mut Option<Panel>,
    /// Trace panel whose clear button was used this frame.
    clear_request: &'a mut Option<(Panel, ClearAction)>,
    diagnostics: &'a mut diagnostics_panel::DiagnosticsPanel,
    canopen: &'a mut canopen_panel::CanopenPanel,
    canopen_live: &'a canopen_live::Snapshot,
    canopen_capture_active: bool,
    canopen_read: &'a send_engine::canopen::SdoStatus,
    canopen_service: Option<service_link::LiveService>,
    signals: &'a mut signals::SignalWorkspace,
    send: &'a mut send_panel::SendPanel,
    tx: Option<TxLink>,
    trigger: &'a mut trigger_panel::TriggerPanel,
    trigger_link: Option<TriggerLink>,
    trigger_last: Option<TriggerLink>,
    trigger_jump: &'a mut Option<u64>,
    plot_jump: &'a mut Option<(u64, RawEventId)>,
    bus_stats: &'a bus_stats::BusStatsSnapshot,
    bus_stats_capture_active: bool,
    timing_view: &'a mut bus_stats_panel::TimingView,
    write_console: &'a mut write_console::Host,
    generators: &'a mut generator_panel::GeneratorHost,
    /// Generator rows a trigger may start, while its form is open.
    generator_rows: &'a [(send_engine::RowId, String)],
    service: Option<service_link::ServiceLink>,
}

/// Shared read-only inputs of a Trace table.
#[derive(Clone, Copy)]
struct TableResources<'a> {
    /// DBC slots in priority order.
    dbc: &'a [dbc_library::DbcSlot],
    /// Message timing of the live position, `None` while the view is frozen.
    timing: Option<&'a msg_timing::TimingSnapshot>,
    /// Folder of the open project, the default export location.
    project_dir: Option<&'a Path>,
    /// The view is frozen, so scrolling must not load other pages.
    frozen: bool,
}

/// What the clear button of a Trace view asks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClearAction {
    Clear,
    ShowAll,
}

/// Requests a Trace toolbar hands back to the application: Jump to Live,
/// freeze and clear.
type TraceRequests<'a> = (
    &'a mut Option<Panel>,
    &'a mut Option<Panel>,
    &'a mut Option<(Panel, ClearAction)>,
);

struct TraceContext<'a> {
    presets: &'a mut trace_presets::TracePresets,
    /// DBC slots in priority order, for the Name column (looked up per visible row).
    dbc: &'a [dbc_library::DbcSlot],
    explorer_scope: (u64, u64),
    /// Folder of the open project: the default Trace export location.
    project_dir: Option<&'a Path>,
    /// Message timing for the Semantic Status column; `None` while frozen.
    timing: Option<&'a msg_timing::TimingSnapshot>,
}

impl DockContent<Panel> for Panels<'_> {
    fn permissions(&self, panel: &Panel) -> Permissions {
        panel_permissions(panel)
    }

    fn group_header(
        &mut self,
        ui: &mut egui::Ui,
        _panels: &[Panel],
        active: &Panel,
        _floating: bool,
    ) {
        if let Some((page, binding)) = self.project_page.zip(
            self.project_bindings
                .as_deref()
                .and_then(|bindings| bindings.iter().find(|binding| binding.panel() == *active)),
        ) {
            if let Some(action) = project_pages::widget_header_actions(ui, binding, page) {
                *self.widget_chrome_action = Some(action);
            }
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, panel: &Panel) {
        // Docked widgets carry their actions in the tab strip (`group_header`);
        // only a maximized widget, shown without tabs, keeps the chrome row.
        if let Some((page, binding)) = self
            .project_page
            .zip(
                self.project_bindings
                    .as_deref()
                    .and_then(|bindings| bindings.iter().find(|binding| binding.panel() == *panel)),
            )
            .filter(|_| self.maximized_panel == Some(*panel))
        {
            if let Some(action) = project_pages::widget_chrome(
                ui,
                binding,
                page,
                self.maximized_panel == Some(*panel),
            ) {
                *self.widget_chrome_action = Some(action);
            }
        }
        let project_dir = self
            .project
            .open_project()
            .map(|project| project.instance.context().project_dir().to_path_buf());
        let mut content = |ui: &mut egui::Ui| match panel {
            Panel::Trace | Panel::ComparisonTrace => {
                let inspector_source = &mut *self.inspector_source;
                let frozen = self.frozen;
                let trace = if *panel == Panel::Trace {
                    &mut *self.primary
                } else {
                    &mut *self.comparison
                };
                let view_frozen = frozen[usize::from(*panel == Panel::ComparisonTrace)];
                let context = TraceContext {
                    presets: self.presets,
                    dbc: self.signals.dbc_library().slots(),
                    explorer_scope: self.signals.selection_scope(),
                    project_dir: project_dir.as_deref(),
                    timing: (!view_frozen).then_some(&self.bus_stats.timing),
                };
                if *panel == Panel::ComparisonTrace {
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .id_salt(*panel)
                            .accessibility_label("Comparison Trace"),
                        |ui| {
                            Self::trace(
                                ui,
                                (self.comparison_snapshot, 1, frozen[1]),
                                trace,
                                panel,
                                inspector_source,
                                context,
                                (
                                    &mut *self.jump_to_live,
                                    &mut *self.freeze_toggle,
                                    &mut *self.clear_request,
                                ),
                            )
                        },
                    );
                } else {
                    ui.push_id(*panel, |ui| {
                        Self::trace(
                            ui,
                            (self.snapshot, 0, frozen[0]),
                            trace,
                            panel,
                            inspector_source,
                            context,
                            (
                                &mut *self.jump_to_live,
                                &mut *self.freeze_toggle,
                                &mut *self.clear_request,
                            ),
                        )
                    });
                }
            }
            Panel::Diagnostics => {
                self.diagnostics.show_project(
                    ui,
                    self.raw_snapshot,
                    self.tx.as_ref(),
                    self.project,
                );
            }
            Panel::Odx => self.diagnostics.show_odx(ui, self.project),
            Panel::Canopen => self.canopen.show(
                ui,
                (
                    self.canopen_live,
                    self.project.open_project().map(|p| &p.definition),
                ),
                self.canopen_capture_active,
                self.canopen_read,
                self.tx.as_ref(),
                self.canopen_service.as_ref(),
            ),
            Panel::Signals => {
                self.signals.show_explorer_with_uds(ui, |ui, search| {
                    self.diagnostics.explorer(ui, self.project, search)
                });
            }
            Panel::Plot => {
                self.signals.show_plot(ui);
                if let Some(request) = self.signals.take_inspection() {
                    *self.plot_jump = Some(request);
                    ui.ctx().request_repaint();
                }
            }
            Panel::Send => self
                .send
                .show(ui, self.tx.as_ref(), self.signals.dbc_library()),
            Panel::Trigger => {
                let mut rows = self.generator_rows.to_vec();
                rows.extend(self.send.row_names());
                if let Some(sequence) = self.trigger.show(
                    ui,
                    self.trigger_link.as_ref(),
                    self.trigger_last.as_ref(),
                    self.signals.dbc_library(),
                    &rows,
                ) {
                    *self.trigger_jump = Some(sequence);
                }
            }
            Panel::BusStatistics => bus_stats_panel::show(
                ui,
                self.bus_stats,
                self.snapshot,
                self.bus_stats_capture_active,
                self.timing_view,
            ),
            Panel::AccessAudit => access_panel::AccessPanel::show(ui, self.service.as_ref()),
            Panel::ProjectWidget(_) => {
                if let Some(extra) = self.extra_traces.get_mut(panel) {
                    if let Some(notice) = &extra.notice {
                        ui.label(notice);
                    }
                    let (trace, snapshot, frozen) = extra.parts();
                    let context = TraceContext {
                        presets: self.presets,
                        dbc: self.signals.dbc_library().slots(),
                        explorer_scope: self.signals.selection_scope(),
                        project_dir: project_dir.as_deref(),
                        timing: (!frozen).then_some(&self.bus_stats.timing),
                    };
                    ui.push_id(*panel, |ui| {
                        Self::trace(
                            ui,
                            (snapshot, 0, frozen),
                            trace,
                            panel,
                            self.inspector_source,
                            context,
                            (
                                &mut *self.jump_to_live,
                                &mut *self.freeze_toggle,
                                &mut *self.clear_request,
                            ),
                        );
                    });
                } else if self.signals.has_project_graphics(*panel) {
                    ui.push_id(*panel, |ui| {
                        if let Some(request) = self.signals.show_project_graphics(ui, *panel) {
                            *self.plot_jump = Some(request);
                            ui.ctx().request_repaint();
                        }
                    });
                } else if self.project_bindings.as_deref().is_some_and(|bindings| {
                    bindings
                        .iter()
                        .any(|binding| binding.panel() == *panel && binding.follows_trace())
                }) {
                    self.show_inspector(ui, *panel);
                } else if let Some(binding) =
                    self.project_bindings.as_deref_mut().and_then(|bindings| {
                        bindings
                            .iter_mut()
                            .find(|binding| binding.panel() == *panel)
                    })
                {
                    ui.push_id(*panel, |ui| {
                        if binding.is_measurement_configuration() {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                self.project.measurement_configuration(
                                    ui,
                                    project_ui::ChannelSetupContext {
                                        hardware: self.hardware,
                                        locked: self.measurement_configuration_locked,
                                        uses_hardware: self.uses_hardware,
                                    },
                                );
                                if let Some(model) = self.measurement_model {
                                    project_pages::measurement_widget_list(ui, model);
                                }
                            });
                        } else if let Some((widget, generator)) = binding.generator() {
                            let Some(project) = self.project.open_project() else {
                                ui.label("Open a project to configure this widget.");
                                return;
                            };
                            generator.show(
                                ui,
                                widget,
                                &generator_panel::Project::new(
                                    project,
                                    self.signals.dbc_library().slots(),
                                ),
                                self.generators,
                                self.tx.as_ref(),
                            );
                        } else {
                            binding.render_extra(
                                ui,
                                self.project_page.unwrap_or_default(),
                                self.raw_snapshot,
                                self.tx.as_ref(),
                                self.project,
                                self.plugins,
                                self.write_console,
                                self.signals,
                                self.inspector_source,
                            );
                        }
                    });
                } else {
                    ui.label("Widget instance unavailable");
                }
            }
            Panel::Inspector => self.show_inspector(ui, *panel),
        };
        if matches!(panel, Panel::Trace | Panel::ComparisonTrace) {
            // Trace toolbars and tables are framed edge to edge by their own chrome.
            content(ui);
        } else {
            // Widget bodies keep a gutter so text never touches the dock edge.
            let gutter = design_system::Spacing::GutterSm.points() as i8;
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(gutter, gutter / 2))
                .show(ui, content);
        }
    }

    fn logical_label(&self, panel: &Panel) -> String {
        if let Some(binding) = self
            .project_bindings
            .as_deref()
            .and_then(|bindings| bindings.iter().find(|binding| binding.panel() == *panel))
        {
            return binding.title().to_owned();
        }
        match panel {
            Panel::Trace => "Trace",
            Panel::ComparisonTrace => "Comparison Trace",
            Panel::Inspector => "Inspector",
            Panel::Diagnostics => "Diagnostics",
            Panel::Odx => "ODX Browser",
            Panel::Canopen => "CANopen",
            Panel::Signals => "Signals",
            Panel::Plot => "Plot",
            Panel::Send => "Send",
            Panel::Trigger => "Trigger",
            Panel::BusStatistics => "Bus Statistics",
            Panel::AccessAudit => "Access & Audit",
            Panel::ProjectWidget(_) => "Project widget",
        }
        .into()
    }
}

/// Widget kind that a panel outside project pages stands for.
fn panel_kind(panel: &Panel) -> &'static str {
    match panel {
        Panel::Trace | Panel::ComparisonTrace => "builtin.trace",
        Panel::Inspector => "builtin.inspector",
        Panel::Diagnostics => "builtin.diagnostics",
        Panel::Odx => "builtin.odx",
        Panel::Canopen => "builtin.canopen",
        Panel::Signals => "builtin.signals",
        Panel::Plot => "builtin.graphics",
        Panel::Send => "builtin.send",
        Panel::Trigger => "builtin.trigger",
        Panel::BusStatistics => "builtin.bus_statistics",
        Panel::AccessAudit => "builtin.access_audit",
        Panel::ProjectWidget(_) => "",
    }
}

impl craft_next_host::PanelFacts for Panels<'_> {
    fn tab_icon(&self, panel: &Panel) -> ToolbarIcon {
        self.binding(panel).map_or_else(
            || project_pages::widget_icon(panel_kind(panel)),
            project_pages::Binding::icon,
        )
    }

    fn least_text(&self, panel: &Panel) -> [u16; 2] {
        self.binding(panel).map_or_else(
            || project_pages::least_text(panel_kind(panel)),
            project_pages::Binding::least_text,
        )
    }
}

impl Panels<'_> {
    fn binding(&self, panel: &Panel) -> Option<&project_pages::Binding> {
        self.project_bindings
            .as_deref()
            .and_then(|bindings| bindings.iter().find(|binding| binding.panel() == *panel))
    }
}

/// Default share of the left column given to the primary Trace.
const DEFAULT_TRACE_SPLIT: f32 = 0.55;

/// The Comparison Trace starts with its filter row collapsed so about six frame
/// rows stay visible at the default 1260x760 window.
const COMPARISON_FILTERS_OPEN_BY_DEFAULT: bool = false;

/// Shown instead of rows when Changed only meets a whole-history query.
const CHANGED_ONLY_QUERY: &str = "Changed-only filtering of whole-history queries is not yet \
     supported. Turn off Changed only to see the query result.";

/// Whether filters and Fixed counts of view `index` cover the whole retained
/// history: a query serves it, or nothing is retained yet (for example right
/// after a restart) so page and history are the same empty set.
fn whole_history_scope(snapshot: &Snapshot, index: usize) -> bool {
    snapshot.query[index].is_some() || snapshot.retained == 0
}

/// What to do next in a Trace without rows, or why it has none. `None` while
/// the reason is open (a search or page is still loading) or shown elsewhere.
fn empty_trace_hint(
    snapshot: &Snapshot,
    index: usize,
    filtered: bool,
    start_key: Option<&str>,
) -> Option<Cow<'static, str>> {
    if snapshot.waiting_for_release || snapshot.error.is_some() {
        // The status bar reports both.
        return None;
    }
    if let Some(query) = snapshot.query[index]
        .as_ref()
        .filter(|_| snapshot.retained != 0)
    {
        let state = &query.state;
        let finished = state.searching.is_none() && !state.loading_page && state.error.is_none();
        return (finished && filtered && state.total_matches == 0)
            .then_some("No frame passes the filters.".into());
    }
    if snapshot.retained != 0 {
        let page = [&snapshot.rows, &snapshot.comparison_rows][index];
        return (filtered && !page.is_empty())
            .then_some("No frame on this page passes the filters.".into());
    }
    let text = if snapshot.cleared != 0 {
        "View cleared. New frames appear here."
    } else if snapshot.replay.is_some() {
        "The recording is open. Press Play to show its frames."
    } else if snapshot.probe.is_some() {
        "Waiting for the first frame."
    } else {
        let key = start_key.map_or(String::new(), |key| format!(" ({key})"));
        let text = format!(
            "No frames yet. Start the measurement{key} or open a recording from the File menu."
        );
        return Some(text.into());
    };
    Some(text.into())
}

/// Reserves one status line independently of the length of live feedback.
fn stable_status_strip(ui: &mut egui::Ui, id: &str, content: impl FnOnce(&mut egui::Ui)) {
    egui::ScrollArea::horizontal()
        .id_salt(id)
        .auto_shrink([false, true])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| ui.horizontal(content));
}

/// Accessible name of the Comparison Trace filter toggle; it reports the active count.
fn comparison_filters_accessible_name(active: usize) -> String {
    match active {
        0 => "Comparison Filters".to_owned(),
        n => format!("Comparison Filters ({n} active)"),
    }
}

/// Field expressions and named groups have independent reset semantics.
#[derive(Debug, PartialEq, Eq)]
struct FilterSummary {
    fields: usize,
    groups: usize,
    bypass: bool,
    unreadable: bool,
    missing: bool,
}

impl FilterSummary {
    fn new(controls: &ModeControls, mode: TraceMode) -> Self {
        Self {
            fields: active_filter_columns(controls, mode).len()
                + usize::from(controls.signal_filter_active()),
            groups: controls.groups.active_count(),
            bypass: controls.groups.bypass,
            unreadable: controls.groups.unreadable
                || controls.groups.broken.values().any(|file| file.enabled),
            missing: !controls.groups.missing.is_empty(),
        }
    }

    fn total(&self) -> usize {
        self.fields + self.groups
    }

    fn group_label(&self) -> Option<String> {
        if self.bypass {
            Some("Pass / Stop · Off".into())
        } else if self.unreadable {
            Some("Pass / Stop · Not readable".into())
        } else if self.missing {
            Some("Pass / Stop · Group missing".into())
        } else {
            (self.groups > 0).then(|| format!("Pass / Stop ({})", self.groups))
        }
    }
}

fn collapsed_filters(ui: &mut egui::Ui, trace: &mut Trace, mode: TraceMode) {
    let summary = FilterSummary::new(trace.controls.get(mode), mode);
    if summary.total() == 0 && summary.group_label().is_none() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        if summary.fields > 0 {
            if toolbar_icon(
                ui,
                ToolbarIcon::ClearFilter,
                "Clear filters",
                "Clear column and signal filters. Pass / Stop groups stay unchanged.",
                None,
                true,
            )
            .clicked()
            {
                trace.controls.get_mut(mode).clear_filters();
                trace.filter_ui.clear_fields();
                ui.ctx().request_repaint();
            }
            if ui
                .button(format!("Column filters ({})", summary.fields))
                .on_hover_text("Edit column and signal filters of this Trace")
                .clicked()
            {
                trace.open_filters();
            }
        }
        if let Some(label) = summary.group_label() {
            if ui
                .button(label)
                .on_hover_text("Edit Pass / Stop groups and bypass")
                .clicked()
            {
                trace.open_filters();
            }
        }
    });
}

impl Trace {
    fn open_filters(&mut self) {
        self.open_tool(|trace| &mut trace.filters_open);
    }

    /// Shows one of the editors. A side has room for one at a time.
    fn open_tool(&mut self, open: impl FnOnce(&mut Self) -> &mut bool) {
        if self.tool_edge.is_side() {
            self.filters_open = false;
            self.columns_open = false;
            self.observers_open = false;
        }
        *open(self) = true;
    }
}

/// Label of the filter toggle; a collapsed view reports its active filter count.
fn filters_toggle_label(open: bool, active: usize) -> String {
    match (open, active) {
        (true, _) => "Filters".to_owned(),
        (false, 0) => "Filters".to_owned(),
        (false, n) => format!("Filters ({n} active)"),
    }
}

impl Panels<'_> {
    /// Render the same Inspector for standalone and portable widget instances,
    /// or a Frame Difference, which follows a Trace in the same way.
    fn show_inspector(&mut self, ui: &mut egui::Ui, panel: Panel) {
        canexus_studio::design_system::native_scope(ui, |ui| {
            ui.push_id(panel, |ui| {
                let bindings = self.project_bindings.as_deref().unwrap_or_default();
                let mut bindings = bindings.iter();
                if bindings.any(|binding| binding.panel() == panel && binding.is_difference()) {
                    self.inspector_body(ui, panel, true);
                } else {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.inspector_body(ui, panel, false));
                }
            });
        });
    }

    fn inspector_body(&mut self, ui: &mut egui::Ui, panel: Panel, difference: bool) {
        use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
        use property_inspector::FramePin;

        let choices: Vec<_> = self.project_bindings.as_deref().map_or_else(
            || {
                vec![
                    (Panel::Trace, "Trace"),
                    (Panel::ComparisonTrace, "Comparison Trace"),
                ]
            },
            |bindings| {
                bindings
                    .iter()
                    .filter(|binding| {
                        binding.is_trace() || (!difference && binding.database_view().is_some())
                    })
                    .map(|binding| (binding.panel(), binding.title()))
                    .collect()
            },
        );
        let mut followed = *self.inspector_source;
        // The selection of a Database is no frame.
        if difference && !choices.iter().any(|(source, _)| *source == followed) {
            followed = choices.first().map_or(followed, |(source, _)| *source);
        }
        let state = self.inspector_states.entry(panel).or_default();
        ds::chrome(ui, ds::ChromeKind::WidgetToolbar, |ui| {
            let selected = state.local_source.map_or("Follow selection", |source| {
                choices
                    .iter()
                    .find(|(candidate, _)| *candidate == source)
                    .map_or("Unavailable source", |(_, name)| *name)
            });
            let mut local = state.local_source;
            ds::combo(ui, "inspector-source", "Source", selected, |ui| {
                ui.selectable_value(&mut local, None, "Follow selection");
                for (source, name) in &choices {
                    ui.selectable_value(&mut local, Some(*source), *name);
                }
            });
            state.select_source(local);
            if state.pin.is_some()
                && ds::button(ui, ButtonKind::Quiet, "Unpin frame", true).clicked()
            {
                state.pin = None;
            }
        });
        let source = state.source(followed);
        let Some((_, name)) = choices.iter().find(|(candidate, _)| *candidate == source) else {
            ds::status(ui, StatusKind::Warning, "Source unavailable");
            ds::empty_state(
                ui,
                if difference {
                    "Choose an available Trace on this page."
                } else {
                    "Choose an available Trace or Database on this page."
                },
            );
            return;
        };
        if let Some(view) = self.project_bindings.as_deref().and_then(|bindings| {
            bindings
                .iter()
                .find(|binding| binding.panel() == source)?
                .database_view()
        }) {
            self.project.database_inspector(ui, view, self.signals);
            return;
        }
        let (trace, snapshot, frozen) = if let Some(extra) = self.extra_traces.get_mut(&source) {
            extra.parts()
        } else if self.project_bindings.is_some() {
            ds::status(ui, StatusKind::Warning, "Trace view unavailable");
            return;
        } else if source == Panel::ComparisonTrace {
            (
                &mut *self.comparison,
                self.comparison_snapshot,
                self.frozen[1],
            )
        } else {
            (&mut *self.primary, self.snapshot, self.frozen[0])
        };
        let controls = trace.controls.get(trace.mode);
        let (xcp, observers) = (controls.xcp.clone(), controls.observers.clone());
        let view = ViewContext {
            observers: &observers,
            origins: Some(&snapshot.time_origins),
            dbc: self.signals.dbc_library().slots(),
            xcp: &xcp,
            transfers: Some(&snapshot.transfers),
            base: trace.controls.display.base,
            zone: trace_format::Zone::for_view(trace.controls.display.utc),
            timing: (!frozen).then_some(&self.bus_stats.timing),
            ..ViewContext::default()
        };
        if difference {
            let all = &mut state.show_unchanged;
            inspector_diff::widget(ui, source, trace, snapshot, &view, all);
            return;
        }
        // Source frame of a multi-frame message chosen in the Inspector.
        let mut jump = None;
        if let Some(pin) = state.pin {
            ds::status(ui, StatusKind::Info, "Pinned frame · read only");
            if let Some(event) = pin.resolve(source, snapshot) {
                let provenance = snapshot.original_provenance.get(&(event.id, event.channel));
                inspector(ui, name, true, Some(event), provenance, &view, &mut jump);
                if let Some(sequence) = jump {
                    trace.show_source_sequence(source, sequence);
                }
            } else {
                ds::status(ui, StatusKind::Warning, "Pinned frame unavailable");
                ds::empty_state(
                    ui,
                    "The exact observation is outside this snapshot or session.",
                );
            }
            return;
        }
        if let Some(event) = trace.bus_events.selected {
            let correlation = snapshot
                .bus_event_correlations
                .get(&(event.id, event.channel))
                .copied();
            if trace_bus_events::inspector(ui, &event, correlation, &view) {
                trace.bus_events.selected = None;
            }
        } else {
            let selected = trace.inspected_frame(snapshot).copied();
            // The selected occurrence is never replaced by another frame of
            // the same message (REQ-TRACE-072); say where it is instead.
            if let Some(sequence) = trace.historical_selection(&snapshot.rows) {
                ds::status(
                    ui,
                    StatusKind::Info,
                    &format!("Occurrence #{sequence}; the Fixed row shows a newer frame"),
                );
            } else if selected.is_none() {
                if let Some(event) = trace.selected {
                    ds::status(
                        ui,
                        StatusKind::Warning,
                        &format!("Occurrence #{} is no longer retained", event.id.sequence),
                    );
                }
            } else if let Some(event) = selected.filter(|event| {
                !(trace.mode == TraceMode::Fixed && trace.selected_in == TraceMode::Fixed)
                    && !snapshot.rows.iter().any(|row| row.id == event.id)
            }) {
                ds::status(
                    ui,
                    StatusKind::Info,
                    &format!("Occurrence #{}, outside this page", event.id.sequence),
                );
            }
            if trace.mode == TraceMode::Fixed {
                if let Some(event) = trace.selected {
                    if ds::button(ui, ButtonKind::Secondary, "Show source frame", true)
                        .on_hover_text(
                            "Open the exact frame in Chronological; filters stay unchanged",
                        )
                        .clicked()
                    {
                        let event = selected.unwrap_or(event);
                        trace.show_source_frame(source, event);
                    }
                }
            }
            if ds::button(ui, ButtonKind::Secondary, "Pin frame", selected.is_some()).clicked() {
                if let Some(event) = selected {
                    state.pin = Some(FramePin::new(source, snapshot, &event));
                }
            }
            if let Some(event) = selected.as_ref() {
                trace.expansion.show_signal_focus(ui, event, view.dbc);
            }
            let view = ViewContext {
                signal_bytes: selected.as_ref().map_or(0, |event| {
                    trace.expansion.selected_bytes(event, view.dbc, false)
                }),
                ..view
            };
            let provenance = selected
                .as_ref()
                .and_then(|event| snapshot.original_provenance.get(&(event.id, event.channel)));
            let clear_selection = inspector(
                ui,
                name,
                trace.selected.is_some(),
                selected.as_ref(),
                provenance,
                &view,
                &mut jump,
            );
            if let Some(sequence) = jump {
                trace.show_source_sequence(source, sequence);
            }
            if clear_selection {
                trace.selected = None;
                trace.expansion.clear_signal_focus();
            }
            if let Some(event) = trace.inspected_frame(snapshot).copied() {
                let rel = trace_bookmarks::rel_hint(view.relative_ns(&event.timestamp));
                trace
                    .bookmarks
                    .borrow_mut()
                    .action_button(ui, source, &event, rel);
                inspector_diff::show(ui, &mut trace.diff_reference, &event, &view);
                if ds::button(ui, ButtonKind::Secondary, "Show exact frame in Plot", true).clicked()
                {
                    self.signals.request_frame(&event);
                    ui.ctx().request_repaint();
                }
                if let Some(notice) = self.signals.frame_notice(event.id) {
                    ds::status(ui, StatusKind::Warning, notice);
                }
            }
        }
        ds::status(ui, StatusKind::Neutral, &format!("Following {name}"));
    }

    /// Paging actions have stable geometry, independent of changing status text.
    fn page_controls(
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        trace: &mut Trace,
        index: usize,
        frozen: bool,
    ) {
        if let Some(query) = snapshot.query[index].clone() {
            Self::query_page_controls(ui, &query.state, trace, frozen);
            return;
        }
        let pending = snapshot.anchors[index] != trace.page_anchor;
        let (older, newer) = adjacent_pages(snapshot);
        if toolbar_icon(
            ui,
            ToolbarIcon::Older,
            "Older page",
            "Older page — show the preceding retained events.",
            None,
            !frozen && !pending && older.is_some(),
        )
        .clicked()
        {
            trace.page_anchor = older.expect("enabled");
            trace.edge_landing = None;
            trace.controls.get_mut(trace.mode).follow = false;
        }
        if toolbar_icon(
            ui,
            ToolbarIcon::Newer,
            "Newer page",
            "Newer page — show the next retained events.",
            None,
            !frozen && !pending && newer.is_some(),
        )
        .clicked()
        {
            trace.page_anchor = newer.expect("enabled");
            trace.edge_landing = None;
            trace.controls.get_mut(trace.mode).follow = false;
        }
        // Reserve this control in both page paths, even when it is disabled.
        toolbar_icon(
            ui,
            ToolbarIcon::Refresh,
            "Refresh search",
            "Refresh search is available for whole-history queries.",
            None,
            false,
        );
    }

    /// Shows actionable page problems, not routine live-query progress.
    fn page_status(
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        trace: &Trace,
        index: usize,
        frozen: bool,
    ) {
        if let Some(query) = &snapshot.query[index] {
            if query.state.error.is_some()
                || (!query.state.auto_refresh
                    && (query.state.searching.is_some() || query.state.loading_page))
            {
                ui.label(query.state.headline());
            }
            for warning in query.state.header_warnings() {
                ui.label(warning);
            }
            if frozen {
                ui.label("Frozen: filter and sort changes apply after Resume.");
            }
            Self::gap_labels(ui, &snapshot.gaps[index]);
            return;
        }
        let pending = snapshot.anchors[index] != trace.page_anchor;
        if pending {
            ui.label("Loading Trace page");
        } else if snapshot.rows.is_empty() && snapshot.retained != 0 {
            ui.label("Requested range unavailable; Jump to Live");
        }
        Self::gap_labels(ui, &snapshot.gaps[index]);
    }

    /// Labels of unavailable disk ranges, summarised past a few.
    fn gap_labels(ui: &mut egui::Ui, gaps: &[canexus_core::trace_spill::SpillGap]) {
        for gap in gaps.iter().take(spill_pages::MAX_GAP_LABELS) {
            ui.label(spill_pages::gap_label(gap));
        }
        if gaps.len() > spill_pages::MAX_GAP_LABELS {
            ui.label(format!(
                "+{} more gaps",
                gaps.len() - spill_pages::MAX_GAP_LABELS
            ));
        }
    }

    /// Paging row of a view backed by a whole-history query: the same two
    /// buttons step through the pages of the sorted result.
    fn query_page_controls(
        ui: &mut egui::Ui,
        state: &trace_query_view::QueryState,
        trace: &mut Trace,
        frozen: bool,
    ) {
        let ready = state.searching.is_none() && !state.loading_page;
        if toolbar_icon(
            ui,
            ToolbarIcon::Older,
            "Older page",
            "Older page — preceding page of query results.",
            None,
            !frozen && ready && state.page > 0,
        )
        .clicked()
        {
            trace.query.go_page(-1);
            trace.controls.get_mut(trace.mode).follow = false;
        }
        if toolbar_icon(
            ui,
            ToolbarIcon::Newer,
            "Newer page",
            "Newer page — next page of query results.",
            None,
            !frozen && ready && state.page + 1 < state.pages,
        )
        .clicked()
        {
            trace.query.go_page(1);
            trace.controls.get_mut(trace.mode).follow = false;
        }
        let stale = state.newer_events > 0 || state.released > 0;
        let details = format!(
            "Refresh search — update the whole-history query.\n{}\n{} events indexed\n{}",
            state.headline(),
            state.scanned,
            state.warnings().join("\n")
        );
        if toolbar_icon(
            ui,
            ToolbarIcon::Refresh,
            "Refresh search",
            &details,
            None,
            !frozen && ready && !state.auto_refresh && stale,
        )
        .clicked()
        {
            trace.query.request_refresh();
        }
    }

    fn trace(
        ui: &mut egui::Ui,
        (snapshot, page_index, frozen): (&Snapshot, usize, bool),
        trace: &mut Trace,
        panel: &Panel,
        inspector_source: &mut Panel,
        context: TraceContext<'_>,
        (jump_to_live, freeze_toggle, clear_request): TraceRequests<'_>,
    ) {
        design_system::native_scope(ui, |ui| {
            trace_tools::TraceTools::note_hover(ui, *panel);
            Self::trace_toolbar(
                ui,
                (snapshot, page_index, frozen),
                trace,
                panel,
                &mut *context.presets,
                (jump_to_live, freeze_toggle, clear_request),
            );
            context.presets.show_dialog(ui, trace, *panel);
            Self::trace_status(ui, snapshot, page_index, frozen, trace, *panel);
            let mode = trace.mode;
            let groups = &trace.controls.get(mode).groups;
            if groups.active() {
                if let Err(error) = groups.compile(context.dbc) {
                    ui.colored_label(ui.visuals().error_fg_color, format!("Pass/Stop filter unresolved: {error}. Disable the affected group or correct its binding."));
                }
            }
            ui.push_id(mode == TraceMode::Fixed, |ui| {
                Self::trace_view(
                    ui,
                    (snapshot, frozen),
                    mode,
                    trace,
                    inspector_source,
                    panel,
                    context,
                )
            });
        });
    }

    /// Pinned signal rows above the Fixed semantic rows (REQ-TRACE-065):
    /// each resolves against the drawn, filtered rows; reorder and unpin are
    /// view-only. Selecting a pin selects its source frame.
    fn pinned_rows(
        ui: &mut egui::Ui,
        trace: &mut Trace,
        dbc: &[dbc_library::DbcSlot],
        rows: &[trace_projection::TraceRow<'_>],
        ages: &trace_profile::AgeReference,
        inspector_source: &mut Panel,
        panel: &Panel,
    ) {
        let mut action: Option<(usize, i8)> = None;
        let count = trace.controls.pins.len();
        ui.label(
            egui::RichText::new(format!("Pinned signals ({count})"))
                .small()
                .strong(),
        );
        for (index, pin) in trace.controls.pins.iter().enumerate() {
            let resolved = trace_pins::resolve(dbc, rows, ages, pin);
            ui.push_id((*panel, "pin", index), |ui| {
                ui.horizontal(|ui| {
                    let name = format!("{}.{}", pin.message, pin.signal);
                    if ui
                        .add_enabled(index > 0, egui::Button::new("↑").small())
                        .on_hover_text("Move pin up")
                        .accessible_name(format!("Move {name} up"))
                        .clicked()
                    {
                        action = Some((index, -1));
                    }
                    if ui
                        .add_enabled(index + 1 < count, egui::Button::new("↓").small())
                        .on_hover_text("Move pin down")
                        .accessible_name(format!("Move {name} down"))
                        .clicked()
                    {
                        action = Some((index, 1));
                    }
                    if ui
                        .add(small_icon_button(ToolbarIcon::Pin, "Unpin"))
                        .accessible_name(format!("Unpin {name}"))
                        .clicked()
                    {
                        action = Some((index, 0));
                    }
                    let link = ui
                        .add(egui::Button::new(&name).frame(false))
                        .on_hover_text("Select the source frame of this pinned signal");
                    if link.clicked() {
                        if let Some(event) = resolved.sequence.and_then(|sequence| {
                            rows.iter().find(|row| row.event.id.sequence == sequence)
                        }) {
                            // Field-wise: the pin list is borrowed by the loop.
                            // A pin's source frame is one exact occurrence.
                            trace.expansion.clear_signal_focus();
                            trace.selected = Some(*event.event);
                            trace.selected_in = TraceMode::Chronological;
                            trace.bus_events.selected = None;
                            *inspector_source = *panel;
                        }
                    }
                    let text = resolved.value.text();
                    if resolved.value.is_value() {
                        ui.monospace(text);
                    } else {
                        ds::status(ui, StatusKind::Warning, &text);
                    }
                    let age = resolved.age_ns.map_or_else(
                        || "\u{2014}".to_owned(),
                        |ns| trace_format::format_seconds(i128::from(ns), 3),
                    );
                    if let Some(change) = &resolved.change {
                        // Previous → current (Δ) since the previous
                        // occurrence; neutral text, changes are not alarms.
                        ui.label(egui::RichText::new(change.text()).small())
                            .on_hover_text(
                                "Previous → current value since the previous occurrence of \
                                 this message on this page, with the delta of numeric values",
                            );
                    }
                    ui.weak(format!(
                        "Age {age} s · Ch {} · ID {}",
                        pin.channel,
                        pin.id_text()
                    ));
                });
            });
        }
        match action {
            Some((index, 0)) => {
                trace.controls.pins.remove(index);
            }
            Some((index, step)) => trace_pins::shift(&mut trace.controls.pins, index, step < 0),
            None => {}
        }
        ui.separator();
    }

    /// Profile and summary selectors of one view (REQ-TRACE-061/063): kept
    /// apart from the mode buttons; neither touches capture or other views.
    fn profile_controls(ui: &mut egui::Ui, trace: &mut Trace, panel: &Panel) {
        let prefix = if *panel == Panel::ComparisonTrace {
            "Comparison "
        } else {
            ""
        };
        let resolved = trace.provider_view();
        let views = trace_profile::provider_views(&trace.provider_catalogs);
        let selected_text = match (&resolved, trace.controls.provider.as_ref()) {
            (Some(Ok(view)), _) => view.label(),
            (Some(Err(_)), Some(binding)) => format!("{} (unavailable)", binding.view_id),
            _ => trace.controls.display.profile.label().to_owned(),
        };
        let controls = &mut trace.controls;
        let profile = egui::ComboBox::from_id_salt((*panel, "trace-profile"))
            .selected_text(selected_text.clone())
            .show_ui(ui, |ui| {
                for option in trace_profile::TraceProfile::ALL {
                    let current = controls.provider.is_none() && controls.display.profile == option;
                    if ui
                        .selectable_label(current, option.label())
                        .on_hover_text(option.description())
                        .clicked()
                    {
                        controls.display.profile = option;
                        controls.provider = None;
                    }
                }
                if !views.is_empty() {
                    ui.separator();
                    ui.label("Plugin views");
                }
                for view in &views {
                    let current = controls.provider.as_ref().is_some_and(|binding| {
                        binding.plugin_id == view.plugin_id && binding.view_id == view.view.id
                    });
                    if ui
                        .selectable_label(current, view.label())
                        .on_hover_text(if view.computes_values() {
                            "Host-rendered Trace View of an active plugin with columns the \
                                 plugin computes from the displayed frames; it cannot change \
                                 capture or the rows."
                        } else {
                            "Host-rendered Trace View described by an active plugin; \
                                 the plugin cannot change capture or the rows."
                        })
                        .clicked()
                        && !current
                    {
                        controls.provider = Some(trace_view::Binding {
                            plugin_id: view.plugin_id.clone(),
                            view_id: view.view.id.clone(),
                            settings_version: view.view.settings_version,
                            settings: Vec::new(),
                        });
                    }
                }
            })
            .response;
        let display = &mut trace.controls.display;
        profile
            .accessible_name(format!("{prefix}Trace profile"))
            .on_hover_text(match &resolved {
                Some(Ok(view)) => format!("Plugin view: {}", view.label()),
                _ => format!(
                    "Profile: {}. {}",
                    display.profile.label(),
                    display.profile.description()
                ),
            });
        // Recoverable fallback: the binding and its settings stay saved.
        if let Some(Err(reason)) = &resolved {
            ds::status(ui, StatusKind::Warning, "Plugin view unavailable").on_hover_text(format!(
                "{reason}; showing the {} profile. The selection and its settings are kept \
                 in the project and return when the provider is active again.",
                display.profile.label()
            ));
        }
        if let Some(Ok(view)) = resolved.as_ref().filter(|resolved| {
            resolved
                .as_ref()
                .is_ok_and(trace_profile::ProviderView::computes_values)
        }) {
            if let Some(problem) = trace.provider_values.borrow().problem(&view.plugin_id) {
                ds::status(ui, StatusKind::Warning, "Plugin values unavailable")
                    .on_hover_text(problem);
            }
        }
        if let (Some(Ok(_)), Some(reply)) = (&resolved, trace.provider_reply.as_ref()) {
            ui.label(egui::RichText::new(reply).small())
                .on_hover_text("Reply of the last plugin context action of this view.");
        }
        let display = &mut trace.controls.display;
        let resolved_plugin = matches!(resolved, Some(Ok(_)));
        // The summary policy only affects the Interpretation column.
        let summarized =
            trace_profile::shown_columns(&trace.controls.layouts, display.profile, trace.mode)
                .is_some_and(|columns| columns.contains(&Column::Interpretation));
        if !resolved_plugin && summarized {
            let summary = egui::ComboBox::from_id_salt((*panel, "trace-summary"))
                .selected_text(format!("Summary: {}", display.summary.label()))
                .show_ui(ui, |ui| {
                    for option in trace_profile::SummaryPolicy::ALL {
                        ui.selectable_value(&mut display.summary, option, option.label());
                    }
                })
                .response;
            summary
                .accessible_name(format!("{prefix}Signal summary"))
                .on_hover_text(
                    "Signal values in collapsed rows: None, Selected (first two) or All \
                     (at most eight). Expand a row for every signal.",
                );
        }
        if trace.mode == TraceMode::Fixed {
            let highlight = &mut trace.controls.highlight_ms;
            let text = highlight.map_or_else(
                || "Highlight changes: Off".to_owned(),
                |ms| format!("Highlight changes: {ms} ms"),
            );
            egui::ComboBox::from_id_salt((*panel, "trace-change-highlight"))
                .selected_text(text)
                .show_ui(ui, |ui| {
                    ui.selectable_value(highlight, None, "Off");
                    for ms in trace_controls::HIGHLIGHT_MS {
                        ui.selectable_value(highlight, Some(ms), format!("{ms} ms"));
                    }
                })
                .response
                .accessible_name(format!("{prefix}Highlight changes"))
                .on_hover_text(
                    "Briefly tint a Fixed row when a new frame that differs from the previous \
                     occurrence is shown at the live page. The duration is display time, not \
                     measurement time; rows seen for the first time, paging back and frozen \
                     views do not flash. The Change column names what changed. Changes are \
                     not alarms.",
                );
            let controls = &mut trace.controls;
            let selected = match (controls.changed_only, controls.changed_unknown) {
                (false, _) => "Rows: All",
                (true, false) => "Rows: Changed",
                (true, true) => "Rows: Changed + Unknown",
            };
            egui::ComboBox::from_id_salt((*panel, "trace-changed-only"))
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for (label, only, unknown) in [
                        ("All", false, controls.changed_unknown),
                        ("Changed", true, false),
                        ("Changed + Unknown", true, true),
                    ] {
                        let current = controls.changed_only == only
                            && (!only || controls.changed_unknown == unknown);
                        if ui.selectable_label(current, label).clicked() {
                            controls.changed_only = only;
                            controls.changed_unknown = unknown;
                        }
                    }
                })
                .response
                .accessible_name(format!("{prefix}Changed only"))
                .on_hover_text(
                    "Changed keeps only Fixed rows whose newest frame differs from the \
                     previous occurrence of the same message on this page. Changed + Unknown \
                     also keeps rows that cannot be compared (first on the page, history gap, \
                     clock change, undecodable) as an explicit category; their Change cell \
                     says why. View only: capture and recording are unaffected.",
                );
        }
    }

    /// Only interactive controls belong to this wrapping row. Live counters
    /// and worker messages must never move a button under the pointer.
    fn trace_toolbar(
        ui: &mut egui::Ui,
        (snapshot, page_index, frozen): (&Snapshot, usize, bool),
        trace: &mut Trace,
        panel: &Panel,
        presets: &mut trace_presets::TracePresets,
        (jump_to_live, freeze_toggle, clear_request): TraceRequests<'_>,
    ) {
        let row = ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            // Tighter spacing keeps the groups on one line.
            ui.spacing_mut().item_spacing.x = 2.0;
            let mode = trace.mode;
            // What the rows show: order, profile and columns.
            // One toggle switches between chronological and fixed-position
            // display, like the mode button of established bus analyzers.
            let is_fixed = trace.mode == TraceMode::Fixed;
            let fixed = toolbar_icon(
                ui,
                ToolbarIcon::FixedMode,
                if *panel == Panel::ComparisonTrace {
                    "Comparison Fixed"
                } else {
                    "Fixed"
                },
                if is_fixed {
                    "Fixed position: one row per message, updated in place. \
                     Click for chronological order."
                } else {
                    "Chronological: every frame in arrival order. \
                     Click for fixed position (one row per message)."
                },
                Some(is_fixed),
                true,
            );
            if fixed.clicked() {
                trace.mode = if is_fixed {
                    TraceMode::Chronological
                } else {
                    TraceMode::Fixed
                };
            }
            Self::profile_controls(ui, trace, panel);
            let columns = toolbar_icon(
                ui,
                ToolbarIcon::Columns,
                "Columns",
                "Columns — configure visibility, widths, presets, time and number format.",
                Some(trace.columns_open),
                true,
            );
            if *panel == Panel::ComparisonTrace {
                columns.clone().accessible_name("Comparison Columns");
            }
            if columns.clicked() {
                if trace.columns_open {
                    trace.columns_open = false;
                } else {
                    trace.open_tool(|trace| &mut trace.columns_open);
                }
            }
            ui.separator();
            // Which rows: filters, bus events, XCP and the search.
            let controls = trace.controls.get_mut(mode);
            let active = FilterSummary::new(controls, mode).total();
            let filter_name = filters_toggle_label(trace.filters_open, active);
            let filter_icon = if active > 0 {
                ToolbarIcon::ActiveFilter
            } else {
                ToolbarIcon::Filter
            };
            let filter_tooltip = format!(
                "View filters — {active} active. Show or hide filter settings; capture is unchanged."
            );
            let toggle = toolbar_icon(
                ui,
                filter_icon,
                &filter_name,
                &filter_tooltip,
                Some(trace.filters_open),
                true,
            );
            if *panel == Panel::ComparisonTrace {
                toggle
                    .clone()
                    .accessible_name(comparison_filters_accessible_name(active));
            }
            if toggle.clicked() {
                if trace.filters_open {
                    trace.filters_open = false;
                } else {
                    trace.open_filters();
                }
            }
            trace_bus_events::toolbar(
                ui,
                &mut trace.bus_events,
                mode,
                *panel == Panel::ComparisonTrace,
            );
            Self::xcp_toggle(ui, trace, panel);
            Self::observers_toggle(ui, trace, panel, &snapshot.transfers);
            trace.tools.find_button(ui, *panel);
            ui.separator();
            // Where the view stands: live end, pause and pages.
            // Always here: inside a short filter editor it could scroll away.
            let controls = trace.controls.get_mut(mode);
            let response = ui.add_enabled(
                mode == TraceMode::Chronological,
                egui::Checkbox::new(&mut controls.follow, "Follow"),
            );
            // Following needs the newest page, sequence order and a resumed
            // view, so ticking it is the same as Jump to Live.
            if response.changed() && controls.follow {
                *jump_to_live = Some(*panel);
            }
            let jump = toolbar_icon(
                ui,
                ToolbarIcon::Live,
                "Jump to Live",
                "Jump to Live — resume and follow the latest matching frame; filters are retained.",
                None,
                true,
            );
            let clicked = jump.clicked();
            if *panel == Panel::ComparisonTrace {
                jump.accessible_name("Comparison Jump to Live");
            }
            if clicked {
                *jump_to_live = Some(*panel);
            }
            let label = match (*panel, frozen) {
                (Panel::ComparisonTrace, true) => "Resume comparison view",
                (Panel::ComparisonTrace, false) => "Freeze comparison view",
                (_, true) => "Resume view",
                (_, false) => "Freeze view",
            };
            let icon = if frozen {
                ToolbarIcon::Resume
            } else {
                ToolbarIcon::Freeze
            };
            let tooltip = if frozen {
                "Resume view — capture and recording continue independently."
            } else {
                "Freeze view — capture and recording continue."
            };
            if toolbar_icon(ui, icon, label, tooltip, None, true).clicked() {
                *freeze_toggle = Some(*panel);
            }
            // Directly in the row: a group would stack its buttons at the edge.
            Self::page_controls(ui, snapshot, trace, page_index, frozen);
            ui.separator();
            Self::trace_more_menu(ui, trace, panel, presets, clear_request);
            trace.bookmarks.borrow_mut().toolbar(ui, *panel);
            ui.cursor().min
        });
        // The status feedback uses what is left of the last toolbar row.
        let room = egui::Rect::from_min_max(
            row.inner,
            egui::pos2(
                row.response.rect.right(),
                row.inner.y + ui.spacing().interact_size.y,
            ),
        );
        ui.data_mut(|data| data.insert_temp(Self::status_room_id(*panel), room));
    }

    fn status_room_id(panel: Panel) -> egui::Id {
        egui::Id::unique(("trace-status-room", panel))
    }

    /// Shows or hides the XCP frames of the project's ECUs. Absent without
    /// such an ECU, where it could not do anything.
    fn xcp_toggle(ui: &mut egui::Ui, trace: &mut Trace, panel: &Panel) {
        let controls = trace.controls.get(trace.mode);
        if controls.xcp.is_empty() {
            return;
        }
        let shown = !controls.hide_xcp;
        let response = ds::icon_toggle_button(ui, shown, ToolbarIcon::Network, "XCP", true)
            .on_hover_text(if shown {
                "XCP frames of the project ECUs are shown. Click to leave them out of this Trace; \
                 the measurement and recordings keep them."
            } else {
                "XCP frames of the project ECUs are left out of this Trace. Click to show them."
            });
        if *panel == Panel::ComparisonTrace {
            response.clone().accessible_name("Comparison XCP");
        }
        if response.clicked() {
            trace.controls.set_hide_xcp(shown);
        }
    }

    /// Shows or hides the editor of the observers that explain the frames.
    fn observers_toggle(
        ui: &mut egui::Ui,
        trace: &mut Trace,
        panel: &Panel,
        transfers: &j1939_transport::TransferLog,
    ) {
        let off = trace.controls.get(trace.mode).observers.disabled(transfers);
        let name = match off {
            0 => "Observers".to_owned(),
            off => format!("Observers ({off} off)"),
        };
        let response = toolbar_icon(
            ui,
            ToolbarIcon::Reveal,
            &name,
            &format!(
                "{name} — choose which protocols name and color the frames of this Trace. No \
                 frame is hidden."
            ),
            Some(trace.observers_open),
            true,
        );
        if *panel == Panel::ComparisonTrace {
            response
                .clone()
                .accessible_name(format!("Comparison {name}"));
        }
        if response.clicked() {
            if trace.observers_open {
                trace.observers_open = false;
            } else {
                trace.open_tool(|trace| &mut trace.observers_open);
            }
        }
    }

    /// Actions used now and then, so that the toolbar keeps to the frequent
    /// ones.
    fn trace_more_menu(
        ui: &mut egui::Ui,
        trace: &mut Trace,
        panel: &Panel,
        presets: &mut trace_presets::TracePresets,
        clear_request: &mut Option<(Panel, ClearAction)>,
    ) {
        trace.tools.poll_export(ui);
        // Time and age share one column; this item switches between them.
        let age_applies = trace.mode == TraceMode::Fixed && {
            let provider = trace.provider_view().and_then(Result::ok);
            trace
                .drawn_columns(provider.as_ref(), TraceMode::Fixed)
                .iter()
                .any(|(column, _, _)| *column == Column::Time)
        };
        let menu = ui.menu_button(
            toolbar_icons::icon_atom(ToolbarIcon::More, toolbar_icons::BUTTON_ICON_SIZE),
            |ui| {
                let icon = |ui: &mut egui::Ui, icon, label: &str, enabled| {
                    ds::icon_button(ui, ButtonKind::Quiet, icon, label, enabled)
                };
                if icon(ui, ToolbarIcon::Export, "Export…", true)
                    .on_hover_text(
                        "Export displayed rows, all retained history or the selection as ASC, \
                         BLF or CSV.",
                    )
                    .clicked()
                {
                    trace.tools.open_export();
                    ui.close();
                }
                presets.menu(ui, trace, *panel);
                ui.separator();
                if icon(ui, ToolbarIcon::Delete, "Clear view", true)
                    .on_hover_text(
                        "Hide everything captured so far from this Trace only. Capture, \
                         recording and other views continue.",
                    )
                    .clicked()
                {
                    *clear_request = Some((*panel, ClearAction::Clear));
                    ui.close();
                }
                if icon(
                    ui,
                    ToolbarIcon::Reset,
                    "Show cleared frames",
                    trace.cleared.is_some(),
                )
                .clicked()
                {
                    *clear_request = Some((*panel, ClearAction::ShowAll));
                    ui.close();
                }
                ui.separator();
                ui.add_enabled(
                    age_applies,
                    egui::Checkbox::new(&mut trace.controls.display.age, "Age instead of time"),
                )
                .on_hover_text(
                    "The Time column shows the seconds since the newest frame of each row.",
                )
                .on_disabled_hover_text(
                    "Age needs the Fixed position display with a visible Time column.",
                );
            },
        );
        menu.response
            .on_hover_text("Export, presets, clear view, age")
            .accessible_name(if *panel == Panel::ComparisonTrace {
                "Comparison More Trace actions"
            } else {
                "More Trace actions"
            });
    }

    /// Transient warnings and explicit user-action feedback.
    ///
    /// The feedback floats over the free end of the toolbar, or over the right
    /// end of the table header if it does not fit there, without reserving
    /// layout space: an idle Trace has no empty band between toolbar
    /// and table, and appearing or disappearing status never moves controls or
    /// rows. Over the header it has an opaque backdrop.
    /// The overlay is display-only: clicks reach the header underneath.
    fn trace_status(
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        index: usize,
        frozen: bool,
        trace: &mut Trace,
        panel: Panel,
    ) {
        let id = ui.scope_id().with(("trace-status-overlay", panel));
        // In the free end of the toolbar if the text of the last frame fits
        // there, so that it does not cover the column titles.
        let width_id = id.with("width");
        let (room, width) = ui.data(|data| {
            (
                data.get_temp::<egui::Rect>(Self::status_room_id(panel)),
                data.get_temp::<f32>(width_id),
            )
        });
        let room = room.filter(|room| width.is_some_and(|width| width + 12.0 <= room.width()));
        let (pivot, anchor) = match room {
            Some(room) => (
                egui::Align2::RIGHT_CENTER,
                egui::pos2(room.right() - 6.0, room.center().y),
            ),
            None => (
                egui::Align2::RIGHT_TOP,
                egui::pos2(ui.max_rect().right(), ui.cursor().top()),
            ),
        };
        let max_width = ui.available_width();
        let fill = ui.visuals().panel_fill;
        let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
        egui::Area::new(id)
            .order(egui::Order::Foreground)
            .pivot(pivot)
            .fixed_pos(anchor)
            // Pointer input passes through to the header below, so sorting and
            // column resizing keep working while feedback is shown.
            .interactable(false)
            .show(ui.ctx(), |ui| {
                ui.set_max_width(max_width);
                let backdrop = ui.painter().add(egui::Shape::Noop);
                let inner = egui::ScrollArea::horizontal()
                    .id_salt("trace-status")
                    .max_width(max_width)
                    .auto_shrink([true, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            trace_bus_events::loss_status(ui, snapshot.bus_events.upstream_dropped);
                            if snapshot.receiver_loss != 0 || snapshot.rejected != 0 {
                                ds::status(
                                    ui,
                                    StatusKind::Warning,
                                    &format!(
                                        "Capture drops: {}",
                                        snapshot.receiver_loss.saturating_add(snapshot.rejected)
                                    ),
                                );
                            }
                            if let Some(text) = &trace.unseen_label {
                                ui.label(text);
                            }
                            Self::page_status(ui, snapshot, trace, index, frozen);
                            if trace.controls.get(trace.mode).leaves_out_xcp() {
                                ds::status(ui, StatusKind::Neutral, "XCP hidden");
                            }
                            trace.tools.status(ui);
                            trace.bookmarks.borrow_mut().status(ui, panel);
                        })
                    });
                let rect = inner.inner.response.rect;
                if width.is_none_or(|width| (width - rect.width()).abs() > 0.5) {
                    ui.data_mut(|data| data.insert_temp(width_id, rect.width()));
                }
                if rect.width() > 1.0 && room.is_none() {
                    ui.painter().set(
                        backdrop,
                        egui::epaint::RectShape::new(
                            inner.inner.response.rect.expand(2.0),
                            2.0,
                            fill,
                            stroke,
                            egui::StrokeKind::Outside,
                        ),
                    );
                }
            });
    }

    fn trace_view(
        ui: &mut egui::Ui,
        (snapshot, frozen): (&Snapshot, bool),
        mode: TraceMode,
        trace: &mut Trace,
        inspector_source: &mut Panel,
        panel: &Panel,
        context: TraceContext<'_>,
    ) {
        let dbc = context.dbc;
        let project_dir = context.project_dir;
        let timing = context.timing;
        if !trace.filters_open {
            collapsed_filters(ui, trace, mode);
        }
        if trace.filters_open || trace.columns_open || trace.observers_open {
            let edge = trace.tool_edge;
            edge.show(ui, |ui| {
                if trace.filters_open {
                    let mut groups = trace.controls.get(mode).groups.clone();
                    let whole_history = whole_history_scope(
                        snapshot,
                        usize::from(*panel == Panel::ComparisonTrace),
                    );
                    trace
                        .filter_ui
                        .toolbar(ui, &mut trace.tool_edge, &mut groups, |ui, state| {
                            column_filter_controls(
                                ui,
                                state,
                                trace.controls.get_mut(mode),
                                mode,
                                !dbc.is_empty(),
                                *panel == Panel::ComparisonTrace,
                                whole_history,
                            );
                        });
                    if groups != trace.controls.get(mode).groups {
                        trace.controls.set_groups(groups);
                        ui.ctx().request_repaint();
                    }
                }
                if trace.observers_open {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Observers");
                        if !trace.filters_open {
                            trace.tool_edge.placement_buttons(ui, "observers");
                        }
                    });
                }
                if trace.tool_edge.is_side() && trace.filters_open {
                    // The editor may just have moved from an edge with room
                    // for several.
                    trace.open_filters();
                } else if trace.tool_edge.is_side() && trace.observers_open {
                    trace.open_tool(|trace| &mut trace.observers_open);
                }
                egui::ScrollArea::vertical()
                    .id_salt("trace-tools")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        Self::trace_settings(
                            ui,
                            (mode, &snapshot.transfers),
                            trace,
                            panel,
                            context,
                        );
                    });
            });
        }
        Self::trace_table(
            ui,
            snapshot,
            mode,
            trace,
            inspector_source,
            panel,
            TableResources {
                dbc,
                project_dir,
                timing,
                frozen,
            },
        );
    }

    fn trace_settings(
        ui: &mut egui::Ui,
        (mode, transfers): (TraceMode, &j1939_transport::TransferLog),
        trace: &mut Trace,
        panel: &Panel,
        context: TraceContext<'_>,
    ) {
        let dbc = context.dbc;
        if trace.filters_open {
            column_filter_rows(
                ui,
                &mut trace.filter_ui,
                trace.controls.get_mut(mode),
                mode,
                dbc,
                *panel == Panel::ComparisonTrace,
            );
            let mut groups = trace.controls.get(mode).groups.clone();
            trace_filter_ui::show(
                ui,
                &mut trace.filter_ui,
                &mut groups,
                dbc,
                context.explorer_scope,
            );
            if groups != trace.controls.get(mode).groups {
                trace.controls.set_groups(groups);
                ui.ctx().request_repaint();
            }
        }
        if trace.observers_open {
            let mut observers = trace.controls.get(mode).observers.clone();
            if trace_observers::show(ui, &mut observers, transfers) {
                trace.controls.set_observers(observers);
                ui.ctx().request_repaint();
            }
        }
        if trace.columns_open {
            Self::column_settings(ui, mode, trace, panel);
        }
    }

    /// The one column editor of a Trace. It always lists the columns of the
    /// selected view: those of a fixed-column profile, or the free layout of
    /// Classic.
    fn column_settings(ui: &mut egui::Ui, mode: TraceMode, trace: &mut Trace, panel: &Panel) {
        ui.horizontal_wrapped(|ui| {
            let display = &mut trace.controls.display;
            ui.label("Time");
            egui::ComboBox::from_id_salt("trace-time-mode")
                .selected_text(display.time_mode.label())
                .show_ui(ui, |ui| {
                    for mode in TimeMode::ALL {
                        ui.selectable_value(&mut display.time_mode, mode, mode.label());
                    }
                });
            if display.time_mode == TimeMode::Absolute {
                ui.checkbox(&mut display.utc, "UTC").on_hover_text(
                    "Show wall-clock time in UTC instead of the host's local zone. \
                     ASC dates carry no zone and are shown as written.",
                );
            }
            ui.label("ID and data");
            ui.selectable_value(&mut display.base, NumberBase::Hex, "Hex");
            ui.selectable_value(&mut display.base, NumberBase::Dec, "Dec");
        });
        let profile = trace.controls.display.profile;
        let plugin = trace.provider_view().and_then(Result::ok);
        if let Some(view) = &plugin {
            ds::note(
                ui,
                &format!("The plugin view {} defines its own columns.", view.label()),
            );
        } else if let Some(columns) = profile.columns(mode) {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Columns of {}", profile.label()))
                    .on_hover_text(
                        "Each view profile keeps its own columns for the chronological and \
                         the fixed display.",
                    );
                let layouts = &mut trace.controls.layouts;
                for &column in columns {
                    let mut shown =
                        !trace_profile::hidden_columns(layouts, profile, mode).contains(&column);
                    if ui.checkbox(&mut shown, column_label(column)).changed() {
                        // Hiding the last column is refused; the box re-reads it.
                        trace_profile::set_hidden(layouts, profile, mode, column, !shown);
                    }
                }
            });
            if ui
                .add(icon_button(ToolbarIcon::Reset, "Reset columns"))
                .on_hover_text(format!(
                    "Show the default columns of {}. Widths stay.",
                    profile.label()
                ))
                .clicked()
            {
                trace_profile::reset_columns(&mut trace.controls.layouts, profile, mode);
            }
        } else {
            Self::classic_columns(ui, mode, trace);
        }
        Self::column_widths(ui, mode, trace, panel, plugin.as_ref());
    }

    /// Free column layout of the Classic profile.
    fn classic_columns(ui: &mut egui::Ui, mode: TraceMode, trace: &mut Trace) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Columns of Classic").on_hover_text(
                "Rows are selected in the Sequence cell, or in the first column while Sequence \
                 is hidden.",
            );
            for &(column, label, _) in COLUMNS.iter().chain(&OPTIONAL_COLUMNS) {
                if !column.applies_in(mode) {
                    continue;
                }
                if let Some(visible) = trace.columns.visible_mut(column) {
                    ui.checkbox(visible, label);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Analysis columns")
                .on_hover_text("Show message name, direction and DLC with a wide data column.")
                .clicked()
            {
                trace.columns = workspace_layout::TraceColumns::analysis();
            }
            if ui
                .add(icon_button(ToolbarIcon::Reset, "Reset columns"))
                .clicked()
            {
                trace.reset_columns();
            }
        });
    }

    /// Exact widths of the drawn columns. An advanced control: its disclosure
    /// is transient, scoped to this Trace and mode, not project data.
    fn column_widths(
        ui: &mut egui::Ui,
        mode: TraceMode,
        trace: &mut Trace,
        panel: &Panel,
        plugin: Option<&trace_profile::ProviderView>,
    ) {
        let widths_id = ui.make_persistent_id("trace-column-widths");
        let mut widths_open = ui
            .data(|data| data.get_temp::<bool>(widths_id))
            .unwrap_or(false);
        let widths = ui
            .selectable_label(widths_open, "Column widths")
            .on_hover_text("Show exact column width controls (40–500 px).");
        if *panel == Panel::ComparisonTrace {
            widths.clone().accessible_name("Comparison Column widths");
        }
        if widths.clicked() {
            widths_open = !widths_open;
            ui.data_mut(|data| data.insert_temp(widths_id, widths_open));
        }
        if widths_open {
            let drawn = trace.drawn_columns(plugin, mode);
            ui.horizontal_wrapped(|ui| {
                for (column, label, _) in drawn {
                    ui.label(label);
                    ui.add(
                        egui::DragValue::new(trace.columns.width_mut(column))
                            .range(40.0..=500.0)
                            .suffix(" px"),
                    );
                }
            });
        }
    }

    fn trace_table(
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        mode: TraceMode,
        trace: &mut Trace,
        inspector_source: &mut Panel,
        panel: &Panel,
        resources: TableResources<'_>,
    ) {
        let TableResources {
            dbc,
            project_dir,
            timing,
            frozen,
        } = resources;
        trace.sync_selection(&snapshot.rows);
        ui.add_space(2.0);
        // Measured outside the scroll area, whose content may grow without bound.
        let viewport = ui.available_width();
        // A plugin view is resolved once per frame; a fallback draws the
        // stored built-in profile and keeps the binding.
        let provider = trace.provider_view().and_then(Result::ok);
        let (profile, summary) = trace.effective_display(provider.as_ref());
        let provider_values = Rc::clone(&trace.provider_values);
        let provider_values = provider_values.borrow();
        let plugin_cells = provider
            .as_ref()
            .filter(|provider| provider.computes_values())
            .map(|provider| provider_values.cells(&provider.plugin_id, &provider.view));
        trace.provider_rows.clear();
        // Copied once per frame (bounded) so the row menus may edit the choices.
        let choices = trace.controls.choices.clone();
        // A floating bar would cover the last row and take its clicks.
        let bar = ui.spacing().scroll;
        ui.spacing_mut().scroll.floating_allocated_width = bar.bar_width;
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.spacing_mut().scroll = bar;
            // Table cells share exact boundaries, with no gaps between headers
            // and rows. Long payloads are single-line, not variable-height rows.
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 1.0);
            let line_height = trace_signals::line_height(ui);
            // Virtual row content must not inherit the taller toolbar control minimum.
            ui.spacing_mut().interact_size.y = line_height;
            ui.horizontal(|ui| {
                // Aligns the headers with the disclosure and symbol cells of
                // each row.
                let (lead, _) = ui.allocate_exact_size(
                    egui::vec2(trace_style::LEAD_WIDTH, line_height),
                    egui::Sense::hover(),
                );
                paint_header_fill(ui, lead);
                let mut header_columns = trace.drawn_columns(provider.as_ref(), mode);
                stretch_columns(&mut header_columns, viewport);
                let visible: Vec<_> = header_columns.iter().map(|&(column, _, _)| column).collect();
                let other_filters = fields_without_header(mode, !dbc.is_empty(), &visible);
                for (column, label, width) in header_columns {
                    // Filtering an age column still filters by time.
                    let filter_label = column_label(column);
                    let label = if trace.mode == TraceMode::Fixed && column == Column::Sequence {
                        "First retained".to_owned()
                    } else {
                        provider
                            .as_ref()
                            .filter(|_| column != Column::Time || !trace.shows_age(mode))
                            .and_then(|provider| provider.title(column))
                            .unwrap_or_else(|| label.to_owned())
                    };
                    let sorting = {
                        let controls = trace.controls.get(mode);
                        let place = controls.sort_place(column);
                        place.map(|(place, descending)| Sorting {
                            descending,
                            // Only several columns need to be told apart.
                            place: (!controls.then.is_empty()).then_some(place + 1),
                        })
                    };
                    let active_filter = trace.controls.get(mode).column_filter_active(column);
                    // Draw sort/filter indicators as geometry, not font-dependent glyphs.
                    // Keep the accessible name (and keyboard contract) unchanged.
                    let accessible_label = match sorting {
                        Some(sorting) => format!("{label} {sorting}"),
                        None => label.clone(),
                    };
                    let background = ui.painter().add(egui::Shape::Noop);
                    let header = trace_header_button(
                        ui,
                        (*panel, trace_scroll_id_salt(mode), column),
                        [width, line_height],
                    )
                    .accessible_name(accessible_label);
                    // Keyboard and accessibility focus must reveal a column
                    // even when a side editor narrows the horizontal viewport.
                    if header.gained_focus() {
                        header.scroll_to_me(Some(egui::Align::Center));
                    }
                    paint_trace_header(ui, &header, background, sorting);
                    let filter_shown = column.filterable()
                        && (active_filter
                            || header.has_focus()
                            || ui.rect_contains_pointer(header.rect)
                            || header.rect.width() >= HEADER_FILTER_SHOWN_FROM);
                    let areas = trace_header_areas(
                        header.rect, column_align(column), filter_shown, sorting,
                    );
                    paint_trace_header_label(ui, areas.label, &label, column);
                    let filter_clicked = column.filterable()
                        && trace_header_filter(
                            ui, &header, areas.filter, &label, (filter_shown, active_filter),
                        );
                    header.clone().on_hover_text(if column.sortable() {
                        format!(
                            "{}Click to sort, Shift+click to sort by a further column; funnel, right-click or Shift+F10 to filter",
                            column_tooltip(column)
                        )
                    } else {
                        column_tooltip(column).to_owned()
                    });
                    if header.clicked() && column.sortable() {
                        let further = ui.input(|input| input.modifiers.shift);
                        trace.set_sort(column, further);
                    }
                    // Only a Classic layout can be rearranged; the other
                    // profiles keep their fixed column order.
                    let reorderable =
                        provider.is_none() && profile == trace_profile::TraceProfile::Classic;
                    if reorderable {
                        header.dnd_set_drag_payload(TraceColumnDrag {
                            panel: *panel,
                            column,
                        });
                    }
                    if reorderable && header.dragged() {
                        if let Some(pointer_pos) = ui.ctx().pointer_interact_pos() {
                            // Keep the old drag ghost in a tooltip layer that
                            // does not compete with the header's click target.
                            egui::Area::new(header.id.with("drag-preview"))
                                .order(egui::Order::Tooltip)
                                .fixed_pos(pointer_pos)
                                .pivot(egui::Align2::CENTER_CENTER)
                                .interactable(false)
                                .show(ui.ctx(), |ui| {
                                    ui.add_sized([width, line_height], egui::Button::new(label.clone()));
                                });
                        }
                    }
                    let popup_id = header.id.with("popup");
                    let keyboard_open_id = header.id.with("keyboard-filter-open");
                    let focus_editor_id = header.id.with("keyboard-filter-focus-editor");
                    let keyboard_open = ui.ctx().data(|data| {
                        data.get_temp::<bool>(keyboard_open_id).unwrap_or(false)
                    });
                    let focused = ui.ctx().memory(|memory| memory.focused()) == Some(header.id);
                    let shortcut_pressed = focused
                        && ui.ctx().input(|input| {
                            input.events.iter().any(|event| matches!(event,
                                egui::Event::Key { key: egui::Key::F10, pressed: true, modifiers, .. }
                                    if modifiers.shift
                            ) || matches!(event,
                                egui::Event::Key { key: egui::Key::Menu, pressed: true, .. }
                            ))
                        });
                    // The click that closes an open editor must not reopen it.
                    let open_editor = shortcut_pressed
                        || (filter_clicked && !egui::Popup::is_id_open(ui.ctx(), popup_id));
                    if open_editor {
                        ui.ctx().data_mut(|data| {
                            data.insert_temp(keyboard_open_id, true);
                            data.insert_temp(focus_editor_id, true);
                        });
                    }
                    let keyboard_open = keyboard_open || open_editor;
                    let mut picked = None;
                    if keyboard_open {
                        let popup = egui::Popup::menu(&header)
                            .open_memory(if open_editor {
                                Some(egui::SetOpenCommand::Bool(true))
                            } else {
                                None
                            })
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
                        popup.show(|ui| {
                            let focus_editor = ui.ctx().data_mut(|data| {
                                data.get_temp::<bool>(focus_editor_id).unwrap_or(false)
                            });
                            picked = column_filter_menu(
                                ui,
                                trace.controls.get_mut(mode),
                                column,
                                filter_label,
                                focus_editor,
                                &other_filters,
                            );
                            if focus_editor {
                                ui.ctx().data_mut(|data| data.remove::<bool>(focus_editor_id));
                            }
                        });
                        if !egui::Popup::is_id_open(ui.ctx(), popup_id) {
                            let restore_focus = ui.ctx().input(|input| input.key_pressed(egui::Key::Escape));
                            ui.ctx().data_mut(|data| data.remove::<bool>(keyboard_open_id));
                            if restore_focus {
                                header.request_focus();
                            }
                        }
                    } else {
                        egui::Popup::context_menu(&header)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .show(|ui| {
                                picked = column_filter_menu(
                                    ui,
                                    trace.controls.get_mut(mode),
                                    column,
                                    filter_label,
                                    false,
                                    &other_filters,
                                );
                            });
                    }
                    if let Some(field) = picked {
                        // The new row takes the focus in the filter editor.
                        trace.open_filters();
                        trace.filter_ui.add_field(field);
                        ui.ctx().request_repaint();
                    }
                    if let Some(source) = header.dnd_release_payload::<TraceColumnDrag>() {
                        if reorderable && source.panel == *panel {
                            trace.columns.move_column(source.column, column);
                        }
                    }
                }
            });
            ui.separator();
            // Copied (one frame) so the row menus may set or clear it.
            let reference = trace.diff_reference;
            let xcp = trace.controls.get(mode).xcp.clone();
            let observers = trace.controls.get(mode).observers.clone();
            let view = ViewContext {
                origins: Some(&snapshot.time_origins),
                zone: trace_format::Zone::for_view(trace.controls.display.utc),
                dbc,
                transfers: Some(&snapshot.transfers),
                time_mode: if mode == TraceMode::Fixed && trace.controls.display.time_mode == TimeMode::Delta {
                    // "Previous displayed row" only has a meaning in time order.
                    TimeMode::Relative
                } else {
                    trace.controls.display.time_mode
                },
                age: trace.shows_age(mode),
                base: trace.controls.display.base,
                previous: None,
                profile,
                summary,
                newest: None,
                timing: None,
                choices: &choices,
                reference: reference.as_ref(),
                plugin: plugin_cells,
                xcp: &xcp,
                observers: &observers,
                latest: mode == TraceMode::Fixed,
                signal_bytes: 0,
            };
            let rows = match trace.rows_in(snapshot, usize::from(*panel == Panel::ComparisonTrace), &view) {
                Ok(rows) => rows,
                Err(error) => {
                    ui.label(error);
                    Vec::new()
                }
            };
            // Change highlighting runs on presentation time (REQ-TRACE-069).
            let now = ui.input(|input| input.time);
            let highlight_ms = trace.controls.highlight_ms.filter(|_| mode == TraceMode::Fixed);
            if let Some(duration) = highlight_ms {
                let live = trace.page_anchor == SequenceAnchor::Latest;
                trace.change_marks.observe(dbc, view.transfers, &rows, live, now);
                if let Some(remaining) = trace.change_marks.next_expiry(now, duration) {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_secs_f64(remaining));
                }
            }
            // The Fixed age and Status columns read the drawn page
            // and, only at the live page, the current message timing.
            let age_reference = if mode == TraceMode::Fixed
                && (profile.is_semantic() || view.age)
            {
                trace_profile::AgeReference::from_timestamps(
                    rows.iter().map(|row| &row.event.timestamp),
                )
            } else {
                trace_profile::AgeReference::default()
            };
            let view = ViewContext {
                newest: Some(&age_reference),
                timing: timing.filter(|_| trace.page_anchor == SequenceAnchor::Latest),
                ..view
            };
            let pins_apply =
                mode == TraceMode::Fixed && profile.is_semantic();
            if pins_apply && !trace.controls.pins.is_empty() {
                Self::pinned_rows(ui, trace, dbc, &rows, &age_reference, inspector_source, panel);
            }
            trace.tools.selection.sync_mode(mode);
            let mut row_columns = trace.drawn_columns(provider.as_ref(), mode);
            stretch_columns(&mut row_columns, viewport);
            let anchor = anchor_column(&row_columns);
            let search_scroll = trace.tools.frame(
                ui,
                &trace_tools::FrameInput {
                    panel: *panel,
                    snapshot,
                    page_index: usize::from(*panel == Panel::ComparisonTrace),
                    rows: &rows,
                    columns: &row_columns,
                    view: &view,
                    controls: Some(trace.controls.get(mode)),
                    project_dir,
                    selected: trace.selected.map(|event| event.id),
                },
            );
            if let Some(event) = trace.tools.take_found() {
                trace.show_found(event);
            }
            {
                let selected = trace
                    .selected
                    .as_ref()
                    .map(|event| (event, trace_bookmarks::rel_hint(view.relative_ns(&event.timestamp))));
                let active = trace_tools::TraceTools::is_active(ui.ctx(), *panel);
                trace.bookmarks.borrow_mut().shortcut(ui.ctx(), *panel, active, selected);
            }
            // The one virtualized table contains frames and typed bus events.
            // Detailed loss evidence belongs to System Diagnostics.
            let descending = trace.controls.get(mode).descending;
            let bus_rows = trace.bus_events.presentation(
                snapshot,
                &rows,
                mode,
                trace.controls.get(mode),
            );
            let merged = bus_rows.merged(&rows, descending);
            if trace.bus_events.alignment_blocked() {
                ds::status(
                    ui,
                    StatusKind::Warning,
                    "Bus events remain independently placed: saved MDF4 calibration or disjoint timing bounds are unavailable.",
                );
            }
            if merged.is_empty() {
                // A zero-row Trace keeps its ordinary toolbar and column headers.
                let filtered = FilterSummary::new(trace.controls.get(mode), mode).total() != 0;
                let index = usize::from(*panel == Panel::ComparisonTrace);
                let start_key = keymap::label(ui.ctx(), CommandId::StartCapture);
                let hint = empty_trace_hint(snapshot, index, filtered, start_key.as_deref());
                if let Some(hint) = hint {
                    ui.allocate_ui(egui::vec2(viewport, line_height), |ui| {
                        ui.add_space(line_height);
                        ui.horizontal(|ui| {
                            ui.add_space(trace_style::LEAD_WIDTH);
                            ds::empty_state(ui, &hint);
                        });
                    });
                }
                return;
            }
            if search_scroll.is_some() {
                // Stepping to a match leaves the live end, like a manual scroll.
                trace.controls.get_mut(mode).follow = false;
            }
            let controls = trace.controls.get(mode);
            let follow = mode == TraceMode::Chronological
                && controls.follow
                && controls.sort == Column::Sequence
                && !controls.descending;
            // Each mode keeps its own scroll state: a Fixed offset must never be
            // inherited by a following chronological view, where it would read as
            // a manual scroll away from the live end and pause Follow.
            // Expanded frames add fixed-height child lines to the row total; the
            // layout is empty when no frame is expanded.
            // Fixed rows replace their predecessor, so their signals always show
            // it; chronological rows only together with the Change column.
            let compare_signals = pins_apply
                || row_columns
                    .iter()
                    .any(|(column, _, _)| *column == Column::Change);
            let measurement_widgets = Rc::clone(&trace.measurement_widgets);
            let signal_table = trace_signals::SignalTable {
                width: trace_style::LEAD_WIDTH
                    + row_columns.iter().map(|(_, _, width)| width).sum::<f32>(),
                compare: compare_signals,
                fixed: mode == TraceMode::Fixed,
                widgets: &measurement_widgets,
                transfers: view.transfers,
            };
            let layout = trace_signals::build_layout(
                &trace.expansion, &rows, &merged, dbc, view.transfers,
            );
            let total_lines = layout.total(merged.len());
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt(trace_scroll_id_salt(mode))
                .stick_to_bottom(follow);
            if std::mem::take(&mut trace.jump_to_live_pending) && follow {
                let height = line_height + ui.spacing().item_spacing.y;
                scroll = scroll.vertical_scroll_offset(trace_signals::live_end_offset(total_lines, height));
            }
            // Scrolling past either end of a sequence page loads the adjacent
            // retained page (live history or disk spill), like Older/Newer page.
            let page_index = usize::from(*panel == Panel::ComparisonTrace);
            let edge_paging = !frozen
                && snapshot.query[page_index].is_none()
                && mode == TraceMode::Chronological
                && controls.sort == Column::Sequence;
            let descending = controls.descending;
            let page_ready = snapshot.anchors[page_index] == trace.page_anchor;
            if page_ready && search_scroll.is_none() {
                if let Some(edge) = trace.edge_landing.take() {
                    let height = line_height + ui.spacing().item_spacing.y;
                    scroll = scroll.vertical_scroll_offset(match edge {
                        PageEdge::Top => 0.0,
                        PageEdge::Bottom => trace_signals::live_end_offset(total_lines, height),
                    });
                }
            }
            if let Some(frame_index) = search_scroll {
                // Map row -> merged position -> line (child lines shift rows).
                let height = line_height + ui.spacing().item_spacing.y;
                let line = layout.line_of(merged.position_of_frame(frame_index));
                scroll = scroll.vertical_scroll_offset(line.saturating_sub(2) as f32 * height);
            }
            let theme = design_system::theme_for(ui.visuals());
            let scroll_output = scroll.show_rows(ui, line_height, total_lines, |ui, visible| {
                let lines = layout.visible_lines(merged.len(), visible);
                let (Some(first_line), Some(last_line)) = (lines.first(), lines.last()) else {
                    return;
                };
                let first_item = first_line.owner();
                let mut item_index = first_item;
                let mut remaining = lines.as_slice();
                let mut window = merged.window(first_item..last_line.owner() + 1);
                while let Some(item) = window.next() {
                    let this_item = item_index;
                    item_index += 1;
                    let item_lines = trace_signals::take_item_lines(&mut remaining, this_item);
                    // Index in `rows` of a frame item; its predecessor in
                    // display order is the previous displayed frame.
                    let frame_index = window.frame_position().wrapping_sub(1);
                    if !matches!(item_lines.first(), Some(trace_signals::Line::Item(_))) {
                        // Only child lines of this frame are on screen.
                        if let trace_bus_events::Item::Frame(row) = item {
                            let child = trace_signals::draw_children(
                                ui, item_lines, row, dbc, &mut trace.expansion, &signal_table,
                            );
                            if child.add.is_some() {
                                trace.add_to_widget = child.add;
                            }
                            if child.signal_selected {
                                trace.select(*row.event);
                                *inspector_source = *panel;
                            }
                            if child.layout_changed || child.signal_selected {
                                ui.ctx().request_repaint();
                            }
                        }
                        continue;
                    }
                    let row = match item {
                        trace_bus_events::Item::Frame(row) => row,
                        trace_bus_events::Item::Bus(bus) => {
                            let row_id = ui.make_persistent_id((
                                "bus-event",
                                bus.id.source,
                                bus.channel,
                                bus.id.sequence,
                            ));
                            let builder = trace_signals::row_builder(ui, row_id);
                            let background = ui.painter().add(egui::Shape::Noop);
                            let scope = ui.scope_builder(builder, |ui| {
                                ui.allocate_space(egui::vec2(
                                    trace_signals::DISCLOSURE_WIDTH,
                                    line_height,
                                ));
                                let kind = trace_bus_events::row_kind(&bus.value);
                                kind.symbol(ui, line_height, None, None);
                                let selected = trace.bus_events.selected.as_ref().is_some_and(
                                    |row| row.id == bus.id && row.channel == bus.channel,
                                );
                                let projected_time = if bus_rows.placement
                                    == trace_bus_events::Placement::Correlated
                                {
                                    snapshot
                                        .bus_event_correlations
                                        .get(&(bus.id, bus.channel))
                                        .copied()
                                        .and_then(|correlation| {
                                            rows.first().and_then(|row| {
                                                trace_bus_events::projected_timestamp(
                                                    correlation,
                                                    row.event.timestamp,
                                                )
                                            })
                                        })
                                } else {
                                    None
                                };
                                if trace_bus_events::draw_row(
                                    ui,
                                    bus,
                                    &row_columns,
                                    selected,
                                    &view,
                                    trace_bus_events::RowPresentation {
                                        placement: bus_rows.placement,
                                        projected_time,
                                        count: bus_rows.count(bus),
                                    },
                                ) {
                                    trace.selected = None;
                                    trace.expansion.clear_signal_focus();
                                    trace.bus_events.selected = Some(*bus);
                                    *inspector_source = *panel;
                                }
                                (selected, kind)
                            });
                            let (selected, kind) = scope.inner;
                            let rect = scope.response.rect;
                            let fill = if selected {
                                trace_style::paint_bar(ui, rect, theme.primary);
                                trace_style::selected_fill(&theme)
                            } else {
                                kind.tint(&theme).unwrap_or_else(|| {
                                    zebra_fill(&theme, this_item)
                                })
                            };
                            ui.painter()
                                .set(background, egui::Shape::rect_filled(rect, 0.0, fill));
                            continue;
                        }
                    };
                    let event = row.event;
                    if trace.provider_rows.len() < trace_view::MAX_ROWS
                        && plugin_cells.is_some_and(|cells| cells.wanted(event))
                    {
                        // Computed off this thread; the cell is pending until then.
                        trace.provider_rows.push(*event);
                        ui.ctx().request_repaint();
                    }
                    let view = ViewContext {
                        previous: frame_index.checked_sub(1).map(|i| rows[i].event.timestamp),
                        ..view
                    };
                    let look = trace_observers::look(&view, event);
                    let kind = look.kind;
                    let color = trace_style::message_color(&trace.controls.colors, event);
                    let row_id = ui.make_persistent_id((event.id.source, row.first_sequence));
                    let builder = trace_signals::row_builder(ui, row_id);
                    let background = ui.painter().add(egui::Shape::Noop);
                    let scope = ui.scope_builder(builder, |ui| {
                        let selected = trace.selected.as_ref().is_some_and(|row| {
                            if trace.mode == TraceMode::Fixed {
                                same_identity(row, event)
                            } else {
                                row.id == event.id
                            }
                        });
                        let key = (event.id.source, row.first_sequence);
                        let can_expand = view.message_name(event)
                            .is_some();
                        let open = trace.expansion.is_expanded(&key);
                        if row.accompanies {
                            // Steps back behind the rows that match.
                            ui.multiply_opacity(RELATED_OPACITY);
                        }
                        if trace_signals::disclosure(ui, can_expand, open, row.first_sequence) {
                            trace.expansion.toggle(key);
                            ui.ctx().request_repaint();
                        }
                        kind.symbol(ui, line_height, look.symbol, look.source);
                        for (index, &(column, _, width)) in row_columns.iter().enumerate() {
                            let is_anchor = index == anchor;
                            let cell = trace_cell(row, column, &view);
                            // A frame without payload shows a muted marker
                            // instead of a blank cell; copy, filters and export
                            // keep the empty value.
                            let empty_data = column == Column::Data && cell.is_empty();
                            // A fast Fixed row shows the last computed value,
                            // muted, until the value of this frame arrives.
                            let earlier = match (column, plugin_cells) {
                                (Column::Plugin { index, .. }, Some(cells))
                                    if mode == TraceMode::Fixed =>
                                {
                                    cells.earlier(index, event)
                                }
                                _ => None,
                            };
                            let text = if let Some(earlier) = &earlier {
                                egui::RichText::new(earlier)
                                    .color(ui.visuals().weak_text_color())
                            } else if empty_data {
                                egui::RichText::new(empty_data_marker(&event.value))
                                    .color(ui.visuals().weak_text_color())
                            } else if quiet_cell(column, &cell) {
                                egui::RichText::new(&cell).color(ui.visuals().weak_text_color())
                            } else {
                                egui::RichText::new(&cell)
                                    .color(cell_color(&theme, column, kind, color.is_some()))
                            };
                            let text = if matches!(
                                column,
                                Column::Sequence
                                    | Column::Time
                                    | Column::Delta
                                    | Column::Age
                                    | Column::Id
                                    | Column::Dlc
                                    | Column::Length
                                    | Column::Count
                                    | Column::Cycle
                                    | Column::Data
                                    | Column::Plugin { numeric: true, .. }
                            ) {
                                text.font(design_system::TypographyRole::MonoMd.font())
                            } else if column == Column::Dir {
                                // Received is the ordinary case; what this
                                // application sent stands out.
                                match event.direction {
                                    canexus_core::event::EventDirection::Rx => text,
                                    canexus_core::event::EventDirection::Tx => {
                                        text.color(theme.tertiary)
                                    }
                                }
                            } else if column == Column::Status {
                                // The text carries the state; color only reinforces it.
                                match cell.as_str() {
                                    "Timeout" => text.color(theme.error),
                                    "Unknown (gap)" => text.color(theme.warning),
                                    _ => text,
                                }
                            } else {
                                text
                            };
                            let response = if is_anchor {
                                let response = anchor_cell(
                                    ui,
                                    [width, line_height],
                                    (selected, column, &format!("Frame {}", row.first_sequence)),
                                    text,
                                );
                                if response.drag_started() {
                                    let targets = if trace.tools.selection.contains(row.first_sequence) {
                                        rows.iter()
                                            .filter(|candidate| trace.tools.selection.contains(candidate.first_sequence))
                                            .take(trace_filter_groups::MAX_RULES + 1)
                                            .map(|candidate| trace_filter_groups::Target::frame(candidate.event))
                                            .collect()
                                    } else {
                                        vec![trace_filter_groups::Target::frame(event)]
                                    };
                                    trace_filter_ui::source_payload(ui, &response, targets);
                                }
                                if trace
                                    .bookmarks
                                    .borrow()
                                    .contains(event.id.source.get(), event.id.sequence)
                                {
                                    trace_bookmarks::paint_marker(ui, response.rect);
                                }
                                response
                            } else {
                                let bytes = if column == Column::Data {
                                    let (changes, due) = if mode == TraceMode::Fixed {
                                        trace.shown_payloads.changes(dbc, view.transfers, row, now)
                                    } else {
                                        (trace_style::previous_changes(dbc, view.transfers, row), None)
                                    };
                                    if let Some(due) = due {
                                        ui.ctx().request_repaint_after(
                                            std::time::Duration::from_secs_f64(due),
                                        );
                                    }
                                    let signal = trace.expansion.selected_bytes(
                                        event,
                                        dbc,
                                        mode == TraceMode::Fixed,
                                    );
                                    let plain = cell_color(&theme, column, kind, color.is_some());
                                    trace_style::data_text(&cell, changes, signal, plain, &theme)
                                } else {
                                    None
                                };
                                let text = bytes
                                    .filter(|_| !empty_data)
                                    .map_or_else(|| text.into(), egui::WidgetText::from);
                                aligned_cell(ui, width, line_height, text, column_align(column))
                            };
                            let response = if column == Column::Name {
                                response.on_hover_ui(|ui| {
                                    ui.label(&cell);
                                    if let Some(transfer) = j1939_transport::shown_transfer(
                                        view.dbc, view.transfers, event,
                                    ) {
                                        ui.label(transfer.note(view.dbc, event));
                                    }
                                })
                            } else if empty_data {
                                response
                            } else if matches!(
                                column,
                                Column::Data
                                    | Column::Interpretation
                                    | Column::Change
                                    | Column::Reference
                            ) {
                                response.on_hover_text(&cell)
                            } else if matches!(column, Column::Plugin { .. }) {
                                if earlier.is_some() {
                                    response.on_hover_text(
                                        "Value of an earlier frame of this row; the value of \
                                         the shown frame is being computed.",
                                    )
                                } else {
                                    let error = plugin_cells.and_then(|cells| cells.error(event));
                                    response.on_hover_text(error.unwrap_or(&cell))
                                }
                            } else if column == Column::Status {
                                response.on_hover_ui(|ui| trace_timing::show(ui, view.timing, event))
                            } else if column == Column::Time
                                && view.time_mode == TimeMode::Absolute
                            {
                                response.on_hover_ui(|ui| {
                                    if let Some(tip) = view.time_hover(&event.timestamp) {
                                        ui.label(tip);
                                    }
                                })
                            } else {
                                response
                            };
                            if response.clicked() {
                                trace.expansion.clear_signal_focus();
                                trace.select(*event);
                                *inspector_source = *panel;
                                let kind = trace_tools::ClickKind::from_modifiers(
                                    &ui.input(|input| input.modifiers),
                                );
                                trace
                                    .tools
                                    .selection
                                    .click(row.first_sequence, kind, &rows);
                                let targets = rows.iter()
                                    .filter(|candidate| trace.tools.selection.contains(candidate.first_sequence))
                                    .take(trace_filter_groups::MAX_RULES + 1)
                                    .map(|candidate| trace_filter_groups::Target::frame(candidate.event))
                                    .collect();
                                trace_filter_ui::stage(ui, targets);
                            }
                            response.context_menu(|ui| {
                                let controls = trace.controls.get_mut(mode);
                                let can_filter = column.filterable()
                                    && (column != Column::Cycle || row.cycle_ticks.is_some());
                                for (label, exclude) in
                                    [("Filter to value", false), ("Exclude value", true)]
                                {
                                    if ui
                                        .add_enabled(can_filter, egui::Button::new(label))
                                        .clicked()
                                    {
                                        controls.filter_row(column, row, exclude, &view);
                                        ui.close();
                                    }
                                }
                                if ui.add(icon_button(ToolbarIcon::ClearFilter, "Clear column filter")).clicked() {
                                    controls.clear_column_filter(column);
                                    ui.close();
                                }
                                ui.separator();
                                for (kind, icon, label, help) in [
                                    (
                                        trace_filter_groups::FilterKind::Pass,
                                        ToolbarIcon::Filter,
                                        "Add to Pass filter",
                                        "Show only messages of the Pass lists, including this one",
                                    ),
                                    (
                                        trace_filter_groups::FilterKind::Stop,
                                        ToolbarIcon::Stop,
                                        "Add to Stop filter",
                                        "Hide this message in this view",
                                    ),
                                ] {
                                    if ui.add(icon_button(icon, label)).on_hover_text(help).clicked() {
                                        // A row of the selection stands for all selected rows.
                                        let selection = &trace.tools.selection;
let in_selection = selection.contains(row.first_sequence);
let mut targets = Vec::new();
for candidate in rows.iter().filter(|candidate| {
    if in_selection {
        selection.contains(candidate.first_sequence)
    } else {
        candidate.first_sequence == row.first_sequence
    }
}) {
    let target = trace_filter_groups::Target::frame(candidate.event);
    if !targets.contains(&target) {
        targets.push(target);
    }
}
                                        let mut groups = trace.controls.get(mode).groups.clone();
                                        let result = groups.add_to_kind(kind, &targets);
                                        if result.is_ok() {
                                            trace.controls.set_groups(groups);
                                        } else {
                                            trace.open_filters();
                                        }
                                        trace.filter_ui.report(result);
                                        ui.ctx().request_repaint();
                                        ui.close();
                                    }
                                }
                                ui.menu_button("Row color", |ui| {
                                    // A row of the selection stands for all selected rows.
                                    let selection = &trace.tools.selection;
                                    let in_selection = selection.contains(row.first_sequence);
                                    let targets = rows.iter().filter(|candidate| {
                                        if in_selection {
                                            selection.contains(candidate.first_sequence)
                                        } else {
                                            candidate.first_sequence == row.first_sequence
                                        }
                                    });
                                    if let Some(chosen) = message_color_menu(ui, color) {
                                        let colors = &mut trace.controls.colors;
                                        match chosen {
                                            ColorChoice::Set(color) => {
                                                for target in targets {
                                                    trace_style::set_message_color(
                                                        colors, target.event, color,
                                                    );
                                                }
                                            }
                                            ColorChoice::RemoveAll => colors.clear(),
                                        }
                                        ui.close();
                                    }
                                })
                                .response
                                .on_hover_text(
                                    "Color every row of this message in this view, in both \
                                     display modes. Capture and other views stay unchanged.",
                                );
                                ui.separator();
                                if ui.add(icon_button(ToolbarIcon::Copy, "Copy cell")).clicked() {
                                    ui.ctx().copy_text(cell.clone());
                                    ui.close();
                                }
                                if ui.add(icon_button(ToolbarIcon::Copy, "Copy displayed row (TSV)")).clicked() {
                                    ui.ctx().copy_text(trace_row_tsv(row, &row_columns, &view));
                                    ui.close();
                                }
                                if ui.add(icon_button(ToolbarIcon::Properties, "Select for Inspector")).clicked() {
                                    trace.expansion.clear_signal_focus();
                                    trace.select(*event);
                                    *inspector_source = *panel;
                                    ui.close();
                                }
                                if ui
                                    .button("Show in Graphics")
                                    .on_hover_text(
                                        "Move the cursor of a Graphics widget with a signal \
                                         of this message to this frame, also on another page. \
                                         Without one, move the cursor of another Graphics \
                                         widget to the time of the frame.",
                                    )
                                    .clicked()
                                {
                                    trace.show_in_plot = Some(*event);
                                    *inspector_source = *panel;
                                    ui.close();
                                }
                                if ui
                                    .button("Show in Bus Statistics")
                                    .on_hover_text(
                                        "Show the measured cycle time, jitter and timeout of \
                                         this message",
                                    )
                                    .clicked()
                                {
                                    trace.expansion.clear_signal_focus();
                                    trace.select(*event);
                                    trace.show_in_statistics = Some(*event);
                                    *inspector_source = *panel;
                                    ui.close();
                                }
                                if let Some((first, last)) = trace.tools.selection.span() {
                                    if ui
                                        .button("Timing of the selected section")
                                        .on_hover_text(
                                            "Show the timing of all messages from the first to \
                                             the last selected frame in the Bus Statistics, \
                                             also of frames that this view hides",
                                        )
                                        .clicked()
                                    {
                                        trace.time_section = Some(timing_section::Bounds {
                                            first,
                                            last,
                                            epoch: snapshot.epoch,
                                        });
                                        *inspector_source = *panel;
                                        ui.close();
                                    }
                                }
                                if mode == TraceMode::Fixed
                                    && ui
                                        .button("Show source frame")
                                        .on_hover_text(
                                            "Open this exact frame in Chronological; \
                                             filters stay unchanged",
                                        )
                                        .clicked()
                                {
                                    trace.show_source_frame(*panel, *event);
                                    *inspector_source = *panel;
                                    ui.close();
                                }
                                if ui
                                    .button("Set as comparison reference")
                                    .on_hover_text(
                                        "Compare frames of this message with this exact \
                                         frame in the vs Reference column, the Inspector and \
                                         the widget Frame Difference",
                                    )
                                    .clicked()
                                {
                                    trace.diff_reference = Some(*event);
                                    ui.close();
                                }
                                if trace.diff_reference.is_some()
                                    && ui.add(icon_button(ToolbarIcon::Close, "Clear comparison reference")).clicked()
                                {
                                    trace.diff_reference = None;
                                    ui.close();
                                }
                                let base = ViewContext {
                                    previous: None,
                                    ..view
                                };
                                trace
                                    .tools
                                    .context_items(ui, &rows, &row_columns, &base);
                                let rel = trace_bookmarks::rel_hint(view.relative_ns(&event.timestamp));
                                if trace.bookmarks.borrow_mut().action_button(ui, *panel, event, rel) {
                                    ui.close();
                                }
                                if let Some(request) = trace_signals::add_message_menu(
                                    ui, &measurement_widgets, event, dbc, view.transfers,
                                ) {
                                    trace.add_to_widget = Some(request);
                                    ui.close();
                                }
                                // Per-message summary signals (Selected policy).
                                if profile.is_semantic() {
                                    if let Some((message, signals)) = trace_pins::pin_candidates(dbc, event) {
                                        let chosen = trace_profile::choice_for(&trace.controls.choices, event)
                                            .filter(|choice| choice.message == message)
                                            .map(|choice| choice.signals.clone())
                                            .unwrap_or_default();
                                        ui.separator();
                                        ui.menu_button("Show in summary", |ui| {
                                            for signal in &signals {
                                                let mut shown = chosen.contains(signal);
                                                let full = !shown && chosen.len() >= trace_profile::ALL_SIGNALS;
                                                if ui
                                                    .add_enabled(!full, egui::Checkbox::new(&mut shown, signal))
                                                    .on_disabled_hover_text("At most eight summary signals per message")
                                                    .clicked()
                                                {
                                                    trace_profile::toggle_choice(&mut trace.controls.choices, event, &message, signal);
                                                }
                                            }
                                            ui.separator();
                                            if ui
                                                .add_enabled(!chosen.is_empty(), icon_button(ToolbarIcon::Reset, "Default summary"))
                                                .on_hover_text("Show the first defined signals again")
                                                .clicked()
                                            {
                                                trace.controls.choices.retain(|choice| {
                                                    trace_profile::choice_for(std::slice::from_ref(choice), event).is_none()
                                                });
                                                ui.close();
                                            }
                                        })
                                        .response
                                        .on_hover_text("Signals of this message in the collapsed Selected summary");
                                    }
                                    if let Some((_, message, _)) = trace_signals::bindable_message(dbc, view.transfers, event) {
                                        ui.menu_button("Filter by signal value", |ui| {
                                            for signal in &message.message.signals {
                                                let signal = signal.name.as_str();
                                                let text = trace_profile::signal_filter_text(dbc, view.transfers, event, signal);
                                                let label = text.clone().unwrap_or_else(|| format!("{signal} (unavailable)"));
                                                if ui
                                                    .add_enabled(text.is_some(), egui::Button::new(label))
                                                    .on_hover_text("Show only frames with this decoded value (view filter)")
                                                    .clicked()
                                                {
                                                    if let Some(text) = text {
                                                        trace.controls.get_mut(mode).signal = text;
                                                    }
                                                    ui.close();
                                                }
                                            }
                                        });
                                    }
                                }
                                // Pin one signal of this message as its own Fixed row.
                                if pins_apply {
                                    if let Some((message, signals)) = trace_pins::pin_candidates(dbc, event) {
                                        ui.separator();
                                        ui.menu_button("Pin signal", |ui| {
                                            for signal in &signals {
                                                let pin = trace_pins::SignalPin::new(event, &message, signal);
                                                let pinned = trace.controls.pins.contains(&pin);
                                                let full = trace.controls.pins.len() >= trace_pins::MAX_PINS;
                                                if ui
                                                    .add_enabled(!pinned && !full, egui::Button::new(signal))
                                                    .on_disabled_hover_text(if pinned {
                                                        "Already pinned"
                                                    } else {
                                                        "At most 16 pinned signals per view"
                                                    })
                                                    .clicked()
                                                {
                                                    trace_pins::add(&mut trace.controls.pins, pin);
                                                    ui.close();
                                                }
                                            }
                                        });
                                    }
                                }
                                // Checked plugin actions of the drawn view: an explicit
                                // request only; no row data reaches the provider.
                                if let Some(provider) = provider.as_ref().filter(|p| !p.view.actions.is_empty()) {
                                    ui.separator();
                                    for action in &provider.view.actions {
                                        if ui
                                            .button(&action.label)
                                            .on_hover_text(format!("Runs {} of {}", action.action, provider.plugin_id))
                                            .clicked()
                                        {
                                            trace.provider_request = Some((
                                                provider.plugin_id.clone(),
                                                provider.view.id.clone(),
                                                action.id.clone(),
                                            ));
                                            ui.close();
                                        }
                                    }
                                }
                            });
                        }
                        selected
                    });
                    // A recent change tints the row in a neutral accent; it
                    // is information, not an alarm (REQ-TRACE-069).
                    let recent_change = highlight_ms
                        .is_some_and(|duration| trace.change_marks.highlighted(row, now, duration));
                    let rect = scope.response.rect;
                    let selected = scope.inner
                        || trace.tools.selection.contains(row.first_sequence);
                    let fill = trace
                        .tools
                        .row_fill(row.first_sequence, ui.visuals())
                        .or_else(|| selected.then(|| trace_style::selected_fill(&theme)))
                        .or_else(|| recent_change.then_some(theme.secondary_container))
                        .or_else(|| color.map(|color| color.tint(ui.visuals())))
                        .or_else(|| kind.tint(&theme))
                        .unwrap_or_else(|| {
                            if ui.rect_contains_pointer(rect) {
                                theme.surface_container_high
                            } else {
                                zebra_fill(&theme, this_item)
                            }
                        });
                    ui.painter()
                        .set(background, egui::Shape::rect_filled(rect, 0.0, fill));
                    // The color of the message stays visible on a selected row.
                    let bar = color
                        .map(|color| color.color(ui.visuals()))
                        .or_else(|| selected.then_some(theme.primary));
                    if let Some(bar) = bar {
                        trace_style::paint_bar(ui, rect, bar);
                    }
                    let child = trace_signals::draw_children(
                        ui, item_lines, row, dbc, &mut trace.expansion, &signal_table,
                    );
                    if child.add.is_some() {
                                trace.add_to_widget = child.add;
                            }
                            if child.signal_selected {
                        trace.select(*event);
                        *inspector_source = *panel;
                    }
                    if child.layout_changed || child.signal_selected {
                        ui.ctx().request_repaint();
                    }
                }
            });
            let wheel = if edge_paging && page_ready && trace.edge_landing.is_none()
                && ui.rect_contains_pointer(scroll_output.inner_rect)
            {
                vertical_wheel(ui.ctx())
            } else {
                0.0
            };
            if let Some(edge) = pushed_edge(
                scroll_output.content_size.y,
                scroll_output.inner_rect.height(),
                scroll_output.state.clamped_offset().y,
                wheel,
            ) {
                let (older, newer) = adjacent_pages(snapshot);
                if let Some(anchor) = edge_page(edge, descending, older, newer) {
                    trace.page_anchor = anchor;
                    trace.edge_landing = Some(edge.opposite());
                    trace.controls.get_mut(mode).follow = false;
                    ui.ctx().request_repaint();
                } else if edge == PageEdge::Bottom && !descending && !follow {
                    // No newer page: scrolling reached the live end again.
                    trace.jump_to_live();
                    ui.ctx().request_repaint();
                }
            }
            let offset = scroll_output.state.clamped_offset().y;
            if left_vertical_end(
                follow,
                scroll_output.content_size.y,
                scroll_output.inner_rect.height(),
                offset,
            )
            {
                if offset < trace.last_offset {
                    trace.controls.get_mut(mode).follow = false;
                } else {
                    // Rows arrived while the wheel released the end: stay there.
                    trace.jump_to_live_pending = true;
                    ui.ctx().request_repaint();
                }
            }
            if mode == TraceMode::Chronological {
                trace.last_offset = offset;
            }
        });
        ui.spacing_mut().scroll = bar;
    }
}

/// A row of the macro menu with its actions at the far end.
fn macro_row<R>(
    ui: &mut egui::Ui,
    actions: impl FnOnce(&mut egui::Ui) -> R,
    entry: impl FnOnce(&mut egui::Ui),
) -> R {
    ui.horizontal(|ui| {
        let end = egui::Layout::right_to_left(egui::Align::Center);
        ui.with_layout(end, |ui| {
            let result = actions(ui);
            let rest = egui::Layout::left_to_right(egui::Align::Center);
            ui.with_layout(rest, entry);
            result
        })
        .inner
    })
    .inner
}

/// The side editor must never displace the entire table in a small viewport.
fn trace_side_width(enabled: bool, available: f32) -> Option<f32> {
    (enabled && available >= 740.0).then(|| (available * 0.26).clamp(296.0, 384.0))
}

/// Paint one square table header while preserving the original Button interaction.
/// Keep header focus and filter popup identity independent of sibling allocation order.
fn trace_header_button(
    ui: &mut egui::Ui,
    identity: (Panel, &'static str, Column),
    size: [f32; 2],
) -> egui::Response {
    let scope = ui.make_persistent_id(("trace-header", identity));
    ui.scope_builder(egui::UiBuilder::new().scope_id(scope), |ui| {
        ui.add_sized(
            size,
            // The label is painted separately, aligned like the column's cells.
            egui::Button::new("")
                .corner_radius(0)
                .frame_when_inactive(false)
                .sense(egui::Sense::click_and_drag()),
        )
    })
    .inner
}

/// From this width a filterable header always shows its funnel.
const HEADER_FILTER_SHOWN_FROM: f32 = 84.0;

struct TraceHeaderAreas {
    filter: egui::Rect,
    label: egui::Rect,
}

/// How a header shows that its column is sorted by.
#[derive(Clone, Copy, Debug)]
struct Sorting {
    descending: bool,
    /// Place among several sort columns, from 1.
    place: Option<usize>,
}

impl std::fmt::Display for Sorting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.descending { "↓" } else { "↑" })?;
        self.place.map_or(Ok(()), |place| write!(f, " {place}"))
    }
}

const SORT_ARROW_WIDTH: f32 = 12.0;
/// Additional width for the place among several sort columns.
const SORT_PLACE_WIDTH: f32 = 8.0;

/// Splits a header into funnel and label. The funnel sits opposite the text:
/// right of a left-aligned title, else at the left edge, so titles keep the
/// edge of their cells. A sort indicator occupies the right edge.
fn trace_header_areas(
    rect: egui::Rect,
    align: egui::Align,
    filter_shown: bool,
    sorting: Option<Sorting>,
) -> TraceHeaderAreas {
    let numbered = sorting.is_some_and(|sorting| sorting.place.is_some());
    let indicator = SORT_ARROW_WIDTH + if numbered { SORT_PLACE_WIDTH } else { 0.0 };
    const FILTER_WIDTH: f32 = 16.0;
    let filter_width = FILTER_WIDTH.min(rect.width() / 2.0);
    let at_right = align == egui::Align::Min;
    let filter = if at_right {
        // Fixed place, so sorting does not move the funnel.
        let right = (rect.right() - indicator).max(rect.left() + filter_width);
        rect.with_max_x(right).with_min_x(right - filter_width)
    } else {
        rect.with_max_x(rect.left() + filter_width)
    };
    let mut label = rect;
    if sorting.is_some() {
        label.max.x -= indicator;
    }
    if filter_shown {
        if at_right {
            label.max.x = filter.left();
        } else {
            label.min.x = filter.right();
        }
    }
    TraceHeaderAreas { filter, label }
}

/// Paints a header label with the alignment of its column's cells.
fn paint_trace_header_label(ui: &egui::Ui, area: egui::Rect, label: &str, column: Column) {
    let inset = design_system::Spacing::GutterSm.points();
    let galley = egui::WidgetText::from(
        egui::RichText::new(label).font(design_system::TypographyRole::LabelSm.font()),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (area.width() - 2.0 * inset).max(0.0),
        egui::TextStyle::Body,
    );
    let pos = egui::pos2(
        aligned_text_x(area, galley.size().x, inset, column_align(column)),
        area.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(pos, galley, ui.visuals().text_color());
}

fn paint_trace_header(
    ui: &egui::Ui,
    header: &egui::Response,
    background: egui::layers::ShapeIdx,
    sorting: Option<Sorting>,
) {
    let visuals = ui.visuals();
    let theme = design_system::theme_for(visuals);
    let fill = if sorting.is_some() || header.hovered() || header.has_focus() {
        theme.surface_container_high
    } else {
        theme.surface_container
    };
    let rect = header.rect;
    ui.painter()
        .set(background, egui::Shape::rect_filled(rect, 0.0, fill));
    paint_trace_cell_divider(ui, rect);
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        visuals.widgets.noninteractive.bg_stroke,
    );
    let ink = visuals.selection.stroke.color;
    if let Some(Sorting { descending, place }) = sorting {
        let x = rect.right() - 7.0;
        let y = rect.center().y;
        if let Some(place) = place {
            ui.painter().text(
                egui::pos2(rect.right() - SORT_ARROW_WIDTH, y),
                egui::Align2::RIGHT_CENTER,
                place,
                design_system::TypographyRole::LabelSm.font(),
                ink,
            );
        }
        let sign = if descending { 1.0 } else { -1.0 };
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(x - 3.0, y - sign * 2.0),
                egui::pos2(x + 3.0, y - sign * 2.0),
                egui::pos2(x, y + sign * 3.0),
            ],
            ink,
            egui::Stroke::NONE,
        ));
    }
}

/// Header background above the disclosure and symbol cells.
fn paint_header_fill(ui: &egui::Ui, rect: egui::Rect) {
    let theme = design_system::theme_for(ui.visuals());
    ui.painter().rect_filled(rect, 0.0, theme.surface_container);
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
}

/// Background of an ordinary row.
fn zebra_fill(theme: &design_system::ThemeTokens, item: usize) -> egui::Color32 {
    if item % 2 == 1 {
        theme.surface_container_low
    } else {
        theme.surface_container_lowest
    }
}

/// Text color of one cell: the name and the meaning carry the color of the
/// row, the values stay neutral and the technical details step back.
fn cell_color(
    theme: &design_system::ThemeTokens,
    column: Column,
    kind: trace_style::RowKind,
    colored: bool,
) -> egui::Color32 {
    let row = kind.text_color(theme);
    match column {
        Column::Sequence
        | Column::Channel
        | Column::Dir
        | Column::Format
        | Column::Flags
        | Column::Dlc
        | Column::Length
        | Column::Count => theme.on_surface_variant,
        // Only the identifier stands in for the name of an undefined frame.
        Column::Name if kind == trace_style::RowKind::Raw => theme.on_surface_variant,
        // A message the user has colored is never supporting traffic.
        _ if colored && row == theme.on_surface_variant => theme.on_surface,
        Column::Name | Column::Interpretation => row,
        _ if row == theme.on_surface_variant => row,
        _ => theme.on_surface,
    }
}

/// Choice in the Row color menu.
enum ColorChoice {
    Set(Option<trace_style::MessageColor>),
    RemoveAll,
}

fn message_color_menu(
    ui: &mut egui::Ui,
    current: Option<trace_style::MessageColor>,
) -> Option<ColorChoice> {
    let mut chosen = None;
    for color in trace_style::MessageColor::ALL {
        // The indentation of the label holds the color swatch.
        let response = ui
            .add(
                egui::Button::selectable(
                    current == Some(color),
                    format!("      {}", color.label()),
                )
                .right_text(""),
            )
            .accessible_name(color.label());
        let center = response.rect.left_center() + egui::vec2(12.0, 0.0);
        ui.painter().rect_filled(
            egui::Rect::from_center_size(center, egui::Vec2::splat(10.0)),
            2.0,
            color.color(ui.visuals()),
        );
        if response.clicked() {
            chosen = Some(ColorChoice::Set(Some(color)));
        }
    }
    ui.separator();
    if ui
        .add_enabled(current.is_some(), egui::Button::new("No color"))
        .clicked()
    {
        chosen = Some(ColorChoice::Set(None));
    }
    if ui
        .button("Remove all row colors")
        .on_hover_text("Remove the colors of all messages in this view")
        .clicked()
    {
        chosen = Some(ColorChoice::RemoveAll);
    }
    chosen
}

/// Funnel of a filterable header (see [`trace_header_areas`]); returns whether it was
/// clicked. It is a pointer target only: the header itself stays the single
/// keyboard stop and opens the same editor with Shift+F10. A narrow column
/// shows an idle funnel on hover or focus only; the title then makes room.
fn trace_header_filter(
    ui: &egui::Ui,
    header: &egui::Response,
    rect: egui::Rect,
    label: &str,
    (shown, active): (bool, bool),
) -> bool {
    let response = ui.interact(rect, header.id.with("filter"), egui::Sense::CLICK);
    let visuals = ui.visuals();
    let hovered = response.contains_pointer();
    if shown {
        let theme = design_system::theme_for(visuals);
        if hovered {
            ui.painter()
                .rect_filled(rect.shrink(1.0), 2.0, theme.surface_container_highest);
        }
        let (icon, color) = match (active, hovered) {
            (true, _) => (ToolbarIcon::ActiveFilter, visuals.selection.stroke.color),
            (false, true) => (ToolbarIcon::Filter, visuals.strong_text_color()),
            (false, false) => (
                ToolbarIcon::Filter,
                theme.on_surface_variant.gamma_multiply(0.7),
            ),
        };
        canexus_studio::toolbar_icons::paint_icon(
            ui.painter(),
            icon,
            rect.center(),
            0.7,
            egui::Stroke::new(1.25, color),
        );
    }
    response.on_hover_text(format!("Filter {label}")).clicked()
}

fn paint_trace_cell_divider(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter().line_segment(
        [rect.right_top(), rect.right_bottom()],
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
}

/// Columns with an active filter that apply in `mode` (Count and Cycle only in Fixed).
fn active_filter_columns(
    controls: &ModeControls,
    mode: TraceMode,
) -> Vec<&'static (Column, &'static str, f32)> {
    COLUMNS
        .iter()
        .chain(OPTIONAL_COLUMNS.iter())
        .filter(|&&(column, _, _)| column.applies_in(mode) && controls.column_filter_active(column))
        .collect()
}

/// Columns offered as filters, in the order of their editor rows. Hidden
/// columns are included, because their header is not available.
const FILTER_COLUMNS: [Column; 11] = [
    Column::Id,
    Column::Name,
    Column::Channel,
    Column::Dir,
    Column::Format,
    Column::Dlc,
    Column::Data,
    Column::Time,
    Column::Sequence,
    Column::Count,
    Column::Cycle,
];

/// Unit-correct name of a column filter; the Time filter is in milliseconds.
fn filter_label(field: FilterField) -> &'static str {
    match field {
        FilterField::Signal => "Signal",
        FilterField::Column(Column::Time) => "Time (ms)",
        FilterField::Column(column) => column_label(column),
    }
}

/// Fields that can be filtered in `mode`, in the order of their editor rows.
fn filter_fields(mode: TraceMode, has_dbc: bool) -> impl Iterator<Item = FilterField> {
    FILTER_COLUMNS
        .into_iter()
        .filter(move |column| column.applies_in(mode))
        .map(FilterField::Column)
        .chain(has_dbc.then_some(FilterField::Signal))
}

/// Menu items that add a filter row; returns the chosen field.
fn filter_field_items(
    ui: &mut egui::Ui,
    fields: impl Iterator<Item = FilterField>,
    shown: impl Fn(FilterField) -> bool,
) -> Option<FilterField> {
    let mut picked = None;
    for field in fields {
        let label = filter_label(field);
        if ui
            .add_enabled(!shown(field), egui::Button::new(label))
            .accessible_name(format!("Add {label} filter"))
            .clicked()
        {
            picked = Some(field);
            ui.close();
        }
    }
    picked
}

/// Filters without a header to click: hidden columns and signal values.
fn fields_without_header(mode: TraceMode, has_dbc: bool, visible: &[Column]) -> Vec<FilterField> {
    filter_fields(mode, has_dbc)
        .filter(|field| !matches!(field, FilterField::Column(column) if visible.contains(column)))
        .collect()
}

/// Strength of a row that is only listed with a related frame.
const RELATED_OPACITY: f32 = 0.7;

/// Column filter commands of the editor toolbar. They stay above the scrolling
/// rows and remain reachable even when the Trace dock is very short.
fn column_filter_controls(
    ui: &mut egui::Ui,
    state: &mut trace_filter_ui::FilterUiState,
    controls: &mut ModeControls,
    mode: TraceMode,
    has_dbc: bool,
    comparison: bool,
    whole_history: bool,
) {
    let name = if comparison {
        "Comparison Add column filter"
    } else {
        "Add column filter"
    };
    let add = toolbar_icon(
        ui,
        ToolbarIcon::AddFilter,
        name,
        "Add a filter for any column, also a hidden one, or for a signal value. Shortcut: right-click a column header.",
        None,
        true,
    );
    let picked = egui::Popup::menu(&add)
        .show(|ui| filter_field_items(ui, filter_fields(mode, has_dbc), |f| state.has_field(f)));
    if let Some(field) = picked.and_then(|picked| picked.inner) {
        state.add_field(field);
    }
    if toolbar_icon(
        ui,
        ToolbarIcon::ClearFilter,
        "Clear filters",
        "Clear column and signal filters. Pass / Stop groups stay unchanged.",
        None,
        true,
    )
    .clicked()
    {
        controls.clear_filters();
        state.clear_fields();
        ui.ctx().request_repaint();
    }
    if mode == TraceMode::Chronological {
        ds::checkbox(ui, &mut controls.related, "Related frames").on_hover_text(
            "Also list the other frames of a J1939 message, a diagnostic request, an XCP command or an SDO access with its answers when one of them matches, muted. Frames a Stop rule leaves out stay out.",
        );
    }
    ui.weak(if whole_history {
        "Whole history"
    } else {
        "Current page"
    })
    .on_hover_text("Filters affect this view only. Capture and recording continue unchanged.");
}

/// One row per active or explicitly added column filter; nothing otherwise.
fn column_filter_rows(
    ui: &mut egui::Ui,
    state: &mut trace_filter_ui::FilterUiState,
    controls: &mut ModeControls,
    mode: TraceMode,
    dbc: &[dbc_library::DbcSlot],
    comparison: bool,
) {
    let columns: Vec<_> = FILTER_COLUMNS
        .into_iter()
        .filter(|&column| {
            column.applies_in(mode)
                && (controls.column_filter_active(column)
                    || state.has_field(FilterField::Column(column)))
        })
        .collect();
    let signal = controls.signal_filter_active() || state.has_field(FilterField::Signal);
    if columns.is_empty() && !signal {
        return;
    }
    let width = trace_filter_cell_width(ui.available_width(), ui.spacing().item_spacing.x);
    ui.horizontal_wrapped(|ui| {
        for column in columns {
            trace_filter_field(ui, state, controls, column, width, comparison);
        }
    });
    if signal {
        // On its own line: a full-width cell nested in the wrapped flow would
        // start beside the last cell and widen the side editor.
        trace_signal_field(ui, state, controls, dbc, width);
    }
    ui.separator();
}

fn column_filter_menu(
    ui: &mut egui::Ui,
    controls: &mut ModeControls,
    column: Column,
    label: &str,
    focus_editor: bool,
    others: &[FilterField],
) -> Option<FilterField> {
    ui.strong(format!("{label} view filter"));
    if let Some(value) = controls.column_filter_text_mut(column) {
        ui.label(egui::RichText::new(column_filter_help(column)).small());
        let response = ui
            .add(
                ds::line_edit(value)
                    .hint_text("Filter expression")
                    .desired_width(180.0),
            )
            .accessible_name("Column filter expression");
        if focus_editor {
            response.request_focus();
        }
        if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            ui.close();
        }
        if let Some(error) = controls.column_filter_error(column) {
            let error_color = ui.visuals().error_fg_color;
            ui.label(egui::RichText::new(error).small().color(error_color));
        }
    } else if column == Column::Dir {
        let all = ui.selectable_value(&mut controls.dir, None, "All");
        if focus_editor {
            all.request_focus();
        }
        ui.selectable_value(&mut controls.dir, Some(EventDirection::Rx), "Rx");
        ui.selectable_value(&mut controls.dir, Some(EventDirection::Tx), "Tx");
    } else if column.filterable() {
        let all = ui.selectable_value(&mut controls.format, None, "All");
        if focus_editor {
            all.request_focus();
        }
        ui.selectable_value(&mut controls.format, Some(CanFormat::Classic), "Classic");
        ui.selectable_value(&mut controls.format, Some(CanFormat::Fd), "FD");
    } else {
        ui.label(egui::RichText::new(column_filter_help(column)).small());
    }
    if ui
        .add(icon_button(ToolbarIcon::ClearFilter, "Clear column filter"))
        .clicked()
    {
        controls.clear_column_filter(column);
        ui.close();
    }
    if ui.add(icon_button(ToolbarIcon::Apply, "Done")).clicked() {
        ui.close();
    }
    if others.is_empty() {
        return None;
    }
    ui.separator();
    ui.menu_button("Other filter", |ui| {
        filter_field_items(ui, others.iter().copied(), |_| false)
    })
    .inner
    .flatten()
}

/// Extra header tooltip lines for columns whose meaning needs explaining.
fn column_tooltip(column: Column) -> &'static str {
    match column {
        Column::Time => {
            "Seconds since the first frame of the capture; \"~\" marks a clock without a known first frame or with a discontinuity. In Delta mode the value is the time since the previous displayed frame row (bus event rows are skipped and show a dash); it follows display order and is negative when a later row is shown first. Fixed rows can show their age instead (Age button): seconds since the newest frame of the row, measured against the newest frame drawn in this view on the same clock. Sorting and filtering always use the time.\n"
        }
        Column::Delta => {
            "Seconds since the previous frame with the same ID on the same channel. \"—\" means no previous occurrence. In a whole-history search it counts back through all retained frames; otherwise only within this page, and it restarts at page boundaries.\n"
        }
        Column::Age => {
            "Seconds since the newest frame of this row, measured against the newest frame drawn in this view on the same clock. \"—\" when the clock is discontinuous.\n"
        }
        Column::Status => {
            "Message timing from a configured timeout (Bus Statistics → Message timing): Timeout, OK or Unknown (gap). \"—\" without a configured timeout or while this view is frozen or paged back. Measured cycles alone never raise a warning. Point at a cell for the cycle time, the measured periods and the limit; the Property Inspector shows them too.\n"
        }
        Column::Interpretation => {
            "Decoded signal values of the frame (Summary: None, Selected or All), or why the frame is not decoded. Expand the row for every signal. Not sortable or filterable.\n"
        }
        Column::Change => {
            "What changed since the previous occurrence of this message on this page: decoded signals (value transitions with deltas) or payload bytes. A J1939 message of several frames is compared at its last frame with the same message before it. Unknown when there is no previous occurrence, history between the two is unavailable (spill gap), the clock changed or a signal is unavailable; an unchanged frame says so. Changes are not alarms. Not sortable or filterable.\n"
        }
        Column::Reference => {
            "What differs from the pinned comparison reference (row menu or Inspector: Set comparison reference). Only frames of the reference's message, channel, direction and format are compared; other rows say \"Other message\". J1939 messages of several frames and diagnostic requests are compared as a whole, at their last frame. The reference is a stored copy and stays comparable after it leaves retained history. Shown only while a reference is set. Not sortable or filterable.\n"
        }
        Column::Plugin { .. } => {
            "Computed by the plugin of this view for the displayed frames. \"\u{2026}\" is not computed yet, a muted value belongs to an earlier frame of a Fixed row, \"\u{2014}\" does not apply. Not sortable or filterable.\n"
        }
        _ => "",
    }
}

/// Comparison of `event` with the view's pinned reference.
fn reference_cell(view: &ViewContext<'_>, event: &Observed<CanFrame>) -> String {
    match view.reference {
        None => "\u{2014}".to_owned(),
        Some(reference) => trace_change::reference_text(view.dbc, view.transfers, reference, event),
    }
}

fn column_filter_help(column: Column) -> &'static str {
    match column {
        Column::Sequence => "Examples: 10, 12..20, !15",
        Column::Time => "Whole milliseconds since start, e.g. 10, 12..20, !15",
        Column::Delta => "Delta has no filter; sort by it instead.",
        Column::Dir => "Choose Rx or Tx.",
        Column::Name => "Part of the DBC message or XCP packet name (case-insensitive).",
        Column::Dlc => "Examples: 8, 9..15, !0",
        Column::Length => "Length has no filter; filter by DLC instead.",
        Column::Flags => "Flags have no filter; use Format for FD.",
        Column::Channel => "Examples: 1, 2..4, !3",
        Column::Id => "Hex examples: 123, 100..1FF, 120/7F0, !123",
        Column::Format => "Choose a frame format.",
        Column::Data => "Byte examples: 12 AB, A? ??, 12/FF, =12, !12",
        Column::Count => "Examples: 2, 4..8, !1",
        Column::Cycle => "Milliseconds, e.g. 2, 4..8, !1",
        Column::Interpretation => {
            "The interpretation has no filter; filter by Name or use a signal filter."
        }
        Column::Age => "Age has no filter; filter by Time instead.",
        Column::Status => "Status has no filter.",
        Column::Change => "Change has no filter.",
        Column::Reference => "The reference comparison has no filter.",
        Column::Plugin { .. } => "Values computed by a plugin have no filter.",
    }
}

fn trace_cell(row: &TraceRow<'_>, column: Column, view: &ViewContext<'_>) -> String {
    let event = row.event;
    match column {
        Column::Sequence => row.first_sequence.to_string(),
        Column::Time if view.age => view.age_cell(&event.timestamp),
        Column::Time => view.time_cell(&event.timestamp),
        Column::Delta => view.delta_cell(row.delta_ns, &event.timestamp),
        Column::Dir => trace_format::direction_name(event.direction).to_owned(),
        Column::Name => match view.frame_name(event) {
            Some(name) => name.to_string(),
            // Semantic rows always name the frame; without a DBC message
            // the identifier stands in for the name.
            None if view.profile.names_fall_back_to_id() => view.id_cell(event.value.id()),
            None => String::new(),
        },
        Column::Interpretation => trace_observers::detail(view, event)
            .unwrap_or_else(|| trace_profile::fallback(event.value.data())),
        Column::Age => view.age_cell(&event.timestamp),
        Column::Status => trace_timing::status(view.timing, event).to_owned(),
        Column::Change => trace_change::row_change(view.dbc, view.transfers, row).text(),
        Column::Reference => reference_cell(view, event),
        Column::Plugin { index, .. } => view
            .plugin
            .map_or_else(|| "\u{2014}".to_owned(), |cells| cells.text(index, event)),
        Column::Dlc => event.value.dlc().to_string(),
        Column::Length => trace_format::length_text(&event.value),
        Column::Flags => trace_format::flags_text(event.value.flags()),
        Column::Channel => {
            let channel = u64::from(event.channel.get()) + 1;
            match event.direction {
                EventDirection::Rx => format!("CAN {channel}"),
                EventDirection::Tx => format!("CAN {channel} Tx"),
            }
        }
        Column::Id => view.id_cell(event.value.id()),
        Column::Format => format_name(event.value.flags().format).to_owned(),
        Column::Data => view.data_cell(event.value.data()),
        Column::Count => row.count.to_string(),
        Column::Cycle => row
            .cycle_ticks
            .map_or_else(|| "—".to_owned(), |ticks| ticks.to_string()),
    }
}

/// Display marker for a Data cell without payload bytes: `RTR` for a remote
/// request, otherwise an em dash (DLC 0).
fn empty_data_marker(frame: &canexus_core::can::CanFrame) -> &'static str {
    if frame.flags().remote {
        "RTR"
    } else {
        "\u{2014}"
    }
}

/// Widens columns so the table fills the pane: the semantic text columns,
/// which are otherwise truncated first, or the last column without them.
///
/// Presentation only: the stored width is unchanged and wins whenever the
/// columns are wider than the pane (then the table scrolls horizontally).
fn stretch_columns(columns: &mut [(Column, &'static str, f32)], viewport: f32) {
    let used = trace_style::LEAD_WIDTH + columns.iter().map(|&(_, _, width)| width).sum::<f32>();
    let surplus = viewport - used;
    if !viewport.is_finite() || surplus <= 0.0 {
        return;
    }
    // The interpretation lists several signals and gets the larger share.
    let share = |column| match column {
        Column::Interpretation => 3.0,
        Column::Change => 2.0,
        _ => 0.0,
    };
    let total: f32 = columns.iter().map(|&(column, _, _)| share(column)).sum();
    if total > 0.0 {
        for (column, _, width) in columns {
            *width += surplus * share(*column) / total;
        }
        return;
    }
    // Long diagnostic names need the space more than the empty end of the
    // last column, which keeps most of it for long payloads.
    let name = columns
        .split_last_mut()
        .and_then(|(_, others)| others.iter_mut().find(|column| column.0 == Column::Name))
        .map_or(0.0, |name| {
            let share = (surplus / 3.0).min(NAME_SURPLUS);
            name.2 += share;
            share
        });
    if let Some(last) = columns.last_mut() {
        last.2 += surplus - name;
    }
}

/// Most points of spare pane width that the Name column takes.
const NAME_SURPLUS: f32 = 160.0;

/// Height available to inline Trace editors (filters, columns) above the table.
///
/// Half of the pane, but never so much that fewer than [`MIN_TABLE_HEIGHT`]
/// points remain for the header and rows.
fn inline_editor_limit(available: f32) -> f32 {
    const MIN_TABLE_HEIGHT: f32 = 96.0;
    (available * 0.5).min(available - MIN_TABLE_HEIGHT).max(0.0)
}

/// Horizontal alignment shared by the header and the cells of `column`:
/// quantities line up by digit and text starts at the left edge.
fn column_align(column: Column) -> egui::Align {
    match column {
        Column::Time
        | Column::Delta
        | Column::Age
        | Column::Id
        | Column::Dlc
        | Column::Length
        | Column::Count
        | Column::Cycle
        | Column::Plugin { numeric: true, .. } => egui::Align::Max,
        Column::Name
        | Column::Interpretation
        | Column::Change
        | Column::Reference
        | Column::Plugin { numeric: false, .. }
        | Column::Data
        | Column::Channel
        | Column::Dir
        | Column::Format
        | Column::Flags
        | Column::Status => egui::Align::Min,
        Column::Sequence => egui::Align::Center,
    }
}

/// Whether a cell reports the absence of information, which is drawn muted
/// so that actual values and changes stand out.
fn quiet_cell(column: Column, text: &str) -> bool {
    text == "\u{2014}"
        || match column {
            Column::Plugin { .. } => text == trace_values::PENDING,
            Column::Change => text == "Unchanged" || text.starts_with("Unknown: "),
            Column::Reference => text == "Unchanged" || text == trace_change::OTHER_MESSAGE,
            _ => false,
        }
}

/// Left edge of text `text_width` wide inside `rect`, keeping `inset` free.
fn aligned_text_x(rect: egui::Rect, text_width: f32, inset: f32, align: egui::Align) -> f32 {
    match align {
        egui::Align::Min => rect.left() + inset,
        egui::Align::Center => rect.center().x - text_width / 2.0,
        egui::Align::Max => rect.right() - inset - text_width,
    }
}

/// Index of the column whose cell selects a row by keyboard, starts a drag
/// and carries the bookmark marker: Sequence, or the first column while
/// Sequence is hidden.
fn anchor_column(columns: &[(Column, &str, f32)]) -> usize {
    columns
        .iter()
        .position(|(column, _, _)| *column == Column::Sequence)
        .unwrap_or(0)
}

/// The focusable, draggable selection cell of a row (see [`anchor_column`]).
fn anchor_cell(
    ui: &mut egui::Ui,
    size: [f32; 2],
    (selected, column, name): (bool, Column, &str),
    text: egui::RichText,
) -> egui::Response {
    let button = |text: egui::RichText| {
        egui::Button::selectable(selected, text)
            .truncate()
            .corner_radius(0)
            .frame_when_inactive(false)
            .sense(egui::Sense::click_and_drag())
    };
    if column == Column::Sequence {
        return ui.add_sized(size, button(text));
    }
    let response = ui
        .add_sized(size, button(egui::RichText::new("")))
        .accessible_name(format!("{name}: {}", text.text()));
    paint_cell_text(ui, response.rect, text, column_align(column));
    response
}

/// Paints truncated `text` into `rect` and returns the unshortened text.
fn paint_cell_text(
    ui: &egui::Ui,
    rect: egui::Rect,
    text: impl Into<egui::WidgetText>,
    align: egui::Align,
) -> String {
    let inset = design_system::Spacing::GutterSm
        .points()
        .min(rect.width() / 4.0);
    let galley = text.into().into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (rect.width() - 2.0 * inset).max(0.0),
        egui::TextStyle::Body,
    );
    let full = galley.text().to_owned();
    if ui.is_rect_visible(rect) {
        let pos = egui::pos2(
            aligned_text_x(rect, galley.size().x, inset, align),
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(pos, galley, ui.visuals().text_color());
    }
    full
}

/// A clickable, truncated cell with an explicit text alignment.
///
/// `add_sized` centers a label's text-sized rect inside the cell, which made
/// short payloads float in the middle of the column while long ones started
/// at the edge.
fn aligned_cell(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    text: impl Into<egui::WidgetText>,
    align: egui::Align,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::CLICK);
    let accessible = paint_cell_text(ui, rect, text, align);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &accessible));
    response
}

fn trace_row_tsv(
    row: &TraceRow<'_>,
    columns: &[(Column, &str, f32)],
    view: &ViewContext<'_>,
) -> String {
    columns
        .iter()
        .map(|&(column, _, _)| trace_cell(row, column, view))
        .collect::<Vec<_>>()
        .join("\t")
}

const CAN_ID_FILTER_HELP: &str =
    "Hex ID, range 100..1FF, mask 120/7F0, list 123,456. Prefix ! to exclude.";

/// Width of one caption/control cell. A side editor stacks full-width cells; a
/// wide top or bottom editor arranges equal cells in columns.
fn trace_filter_cell_width(available: f32, gap: f32) -> f32 {
    const MIN_CELL: f32 = 230.0;
    let columns = ((available + gap) / (MIN_CELL + gap)).floor().max(1.0);
    // Rounding down keeps the last cell of a row from wrapping.
    ((available - gap * (columns - 1.0)) / columns).floor()
}

/// Keep the caption and its control together when the editor wraps.
fn trace_filter_row(ui: &mut egui::Ui, width: f32, contents: impl FnOnce(&mut egui::Ui)) {
    let size = egui::vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            contents(ui);
        },
    );
}

/// Left-aligned caption column. An active filter is marked by a bar and strong
/// text, an invalid one by the error colour next to its field.
fn trace_filter_caption(ui: &mut egui::Ui, text: &str, active: bool, invalid: bool, help: &str) {
    const CAPTION: f32 = 72.0;
    let height = ui.spacing().interact_size.y;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(CAPTION, height), egui::Sense::hover());
    let visuals = ui.visuals();
    let color = if invalid {
        visuals.error_fg_color
    } else if active {
        visuals.strong_text_color()
    } else {
        visuals.text_color()
    };
    if active || invalid {
        let bar = if invalid {
            visuals.error_fg_color
        } else {
            design_system::theme_for(visuals).primary
        };
        let bar_rect = egui::Rect::from_min_size(
            rect.min + egui::vec2(0.0, 3.0),
            egui::vec2(3.0, (height - 6.0).max(0.0)),
        );
        ui.painter().rect_filled(bar_rect, 0.0, bar);
    }
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        CAPTION - 8.0,
        egui::TextStyle::Body,
    );
    let pos = egui::pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(pos, galley, color);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    response.on_hover_text(help);
}

/// Editor row of one column filter: caption, value and removal.
fn trace_filter_field(
    ui: &mut egui::Ui,
    state: &mut trace_filter_ui::FilterUiState,
    controls: &mut ModeControls,
    column: Column,
    width: f32,
    comparison: bool,
) {
    const NUMBER: &str = "Number, range 1..10, list 1,2, ! excludes.";
    let field = FilterField::Column(column);
    let label = filter_label(field);
    let (name, hint, help) = match column {
        Column::Id if comparison => ("Comparison CAN ID", "123..1FF", CAN_ID_FILTER_HELP),
        Column::Id => ("CAN ID", "123..1FF", CAN_ID_FILTER_HELP),
        Column::Sequence => ("Sequence filter", "1..10", NUMBER),
        Column::Time => (
            "Time (ms) filter",
            "1..10",
            "Milliseconds since the first frame. Range 1..10, list 1,2, ! excludes.",
        ),
        Column::Channel => ("Channel filter", "1,2", NUMBER),
        Column::Data => (
            "Data filter",
            "A5 ??",
            "Hex bytes, A? ??, value/mask; = exact length, ! excludes.",
        ),
        Column::Dlc => ("DLC filter", "1..10", NUMBER),
        Column::Name => (
            "Name contains",
            "Part of the name",
            "Case-insensitive part of the DBC message or XCP packet name; needs a loaded DBC or a project ECU.",
        ),
        Column::Count => ("Count filter", "1..10", NUMBER),
        Column::Cycle => ("Cycle (ms) filter", "1..10", NUMBER),
        _ => ("", "", "Show only this value"),
    };
    let error = controls.column_filter_error(column);
    let active = controls.column_filter_active(column);
    let mut clear = false;
    trace_filter_row(ui, width, |ui| {
        let help = error.unwrap_or(help);
        trace_filter_caption(ui, label, active, error.is_some(), help);
        match column {
            Column::Format => {
                for (text, choice) in [
                    ("All", None),
                    ("Classic", Some(CanFormat::Classic)),
                    ("FD", Some(CanFormat::Fd)),
                ] {
                    ui.selectable_value(&mut controls.format, choice, text);
                }
                state.keep_field(field);
            }
            Column::Dir => {
                for (text, choice) in [
                    ("All", None),
                    ("Rx", Some(EventDirection::Rx)),
                    ("Tx", Some(EventDirection::Tx)),
                ] {
                    ui.selectable_value(&mut controls.dir, choice, text);
                }
                state.keep_field(field);
            }
            _ => {
                let Some(value) = controls.column_filter_text_mut(column) else {
                    return;
                };
                let edit = ds::line_edit(value)
                    .font(egui::TextStyle::Monospace)
                    .char_limit(if column == Column::Name {
                        trace_controls::NAME_FILTER_MAX
                    } else {
                        usize::MAX
                    })
                    .hint_text(hint);
                trace_filter_edit(ui, state, field, edit)
                    .accessible_name(name)
                    .on_hover_text(help);
            }
        }
        clear = trace_filter_remove(ui, label);
    });
    if clear {
        controls.clear_column_filter(column);
        state.remove_field(field);
        ui.ctx().request_repaint();
    }
}

/// Signal value filter with its DBC error or note below.
fn trace_signal_field(
    ui: &mut egui::Ui,
    state: &mut trace_filter_ui::FilterUiState,
    controls: &mut ModeControls,
    dbc: &[dbc_library::DbcSlot],
    width: f32,
) {
    let error = controls.signal_filter_error(dbc);
    let mut clear = false;
    trace_filter_row(ui, width, |ui| {
        trace_filter_caption(
            ui,
            filter_label(FilterField::Signal),
            controls.signal_filter_active(),
            error.is_some(),
            "[Message.]Signal <op> <value>, op = != < <= > >= or a range, e.g. EngineSpeed > 1000, Gear = \"Drive\", Motor.Temp 20..80. Searches the whole history with the loaded DBC.",
        );
        let edit = egui::TextEdit::singleline(&mut controls.signal)
            .char_limit(trace_signal_filter::SIGNAL_FILTER_MAX)
            .hint_text("Signal > value");
        trace_filter_edit(ui, state, FilterField::Signal, edit).accessible_name("Signal filter");
        clear = trace_filter_remove(ui, filter_label(FilterField::Signal));
    });
    if clear {
        controls.signal.clear();
        state.remove_field(FilterField::Signal);
        ui.ctx().request_repaint();
    } else if let Some(error) = controls.signal_filter_error(dbc) {
        let color = ui.visuals().error_fg_color;
        ui.label(
            egui::RichText::new(format!("{error}; the view is not filtered by it"))
                .small()
                .color(color),
        );
    } else if let Some(note) = controls.signal_filter_note(dbc) {
        ui.label(egui::RichText::new(note).small());
    }
}

/// Text field that leaves room for the remove action. A field being edited
/// keeps its row while it is empty.
fn trace_filter_edit(
    ui: &mut egui::Ui,
    state: &mut trace_filter_ui::FilterUiState,
    field: FilterField,
    edit: egui::TextEdit<'_>,
) -> egui::Response {
    let remove =
        canexus_studio::toolbar_icons::compact_icon_width(ui) + ui.spacing().item_spacing.x;
    let response = ui.add(edit.desired_width((ui.available_width() - remove).max(48.0)));
    if state.take_focus(field) {
        response.request_focus();
    }
    if response.has_focus() {
        state.keep_field(field);
    }
    response
}

fn trace_filter_remove(ui: &mut egui::Ui, label: &str) -> bool {
    canexus_studio::toolbar_icons::compact_icon(
        ui,
        ToolbarIcon::Close,
        &format!("Clear {label} filter"),
        "Remove this filter",
    )
    .clicked()
}

fn format_name(format: CanFormat) -> &'static str {
    match format {
        CanFormat::Classic => "Classic",
        CanFormat::Fd => "FD",
    }
}

#[cfg(test)]
fn payload(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut payload = String::with_capacity(bytes.len() * 3);
    for &byte in bytes {
        if !payload.is_empty() {
            payload.push(' ');
        }
        write!(payload, "{byte:02X}").expect("string write");
    }
    payload
}

/// REQ-TX-010: what the timestamp of a transmitted frame means.
fn tx_timestamp_note(event: &Observed<CanFrame>) -> Option<String> {
    (event.direction == EventDirection::Tx).then(|| {
        format!(
            "Tx timestamp: {:?} clock of the adapter's transmit observation, not a bus measurement",
            event.timestamp.origin
        )
    })
}

fn inspector(
    ui: &mut egui::Ui,
    trace_name: &str,
    has_selection: bool,
    selected: Option<&Observed<CanFrame>>,
    original_provenance: Option<&canexus_core::recording::mdf4::provenance::OriginalProvenance>,
    view: &ViewContext<'_>,
    jump: &mut Option<u64>,
) -> bool {
    use canexus_studio::design_system::{
        components::{self as ds, ButtonKind, StatusKind},
        TypographyRole,
    };

    let Some(event) = selected else {
        if has_selection {
            ds::status(
                ui,
                StatusKind::Warning,
                "The selected row is unavailable in this Trace snapshot.",
            );
        } else {
            ds::empty_state(
                ui,
                &format!("No frame selected. Select a sequence in {trace_name} to inspect it."),
            );
        }
        return has_selection
            && ds::button(ui, ButtonKind::Quiet, "Clear selection", true).clicked();
    };
    let id = match view.base {
        NumberBase::Hex => format!("0x{:X}", event.value.id().raw()),
        NumberBase::Dec => event.value.id().raw().to_string(),
    };
    ui.label(egui::RichText::new(id).font(TypographyRole::MonoMd.font()));
    if let Some(name) = view.frame_name(event) {
        ui.label(format!("Message {name}"));
    }
    ds::status(ui, StatusKind::Neutral, "Read only · observed frame");
    let (relative_ns, exact) = view.relative_ns(&event.timestamp);
    ui.strong("Frame");
    ds::property_grid(ui, "frame-properties", |ui| {
        // Keep the observation and its time together in one native label,
        // including for assistive technology following Trace selection.
        ui.label("Observation");
        ui.monospace(format!(
            "Sequence {} · {}{} ms",
            event.id.sequence,
            if exact { "" } else { "~" },
            relative_ns / 1_000_000
        ));
        ui.end_row();
        ui.label("Channel");
        ui.monospace(format!("CAN {}", u64::from(event.channel.get()) + 1));
        ui.end_row();
        ui.label("Direction");
        ui.label(format!("{:?}", event.direction));
        ui.end_row();
        ui.label("Format");
        ui.label(format_name(event.value.flags().format));
        ui.end_row();
        ui.label("Identifier");
        ui.label(if event.value.id().is_extended() {
            "Extended identifier"
        } else {
            "Standard identifier"
        });
        ui.end_row();
        ui.label("Length");
        ui.monospace(format!(
            "DLC {} · {} payload bytes",
            event.value.dlc(),
            event.value.data_len()
        ));
        ui.end_row();
    });
    trace_timing::show(ui, view.timing, event);
    ui.strong("Payload");
    let theme = design_system::theme_for(ui.visuals());
    for (index, line) in event.value.data().chunks(8).enumerate() {
        let text = view.data_cell(line);
        let signal = view.signal_bytes >> (index * 8) & 0xFF;
        let plain = ui.visuals().text_color();
        let none = trace_style::ByteChanges::default();
        match trace_style::data_text(&text, none, signal, plain, &theme) {
            Some(job) => ui.label(job),
            None => ui.monospace(text),
        };
    }
    j1939_frames::inspector_section(ui, event, view);
    *jump = j1939_transport::inspector_section(ui, event, view);
    if let Some(x) = view.transfers.and_then(|log| log.uds.exchange(event)) {
        *jump = uds_live::inspect(ui, &x).or(*jump);
    }
    // The section above already lists the signals of a reassembled message.
    if !j1939_transport::shows_message(view.dbc, view.transfers, event) {
        trace_signals::inspector_section(ui, event, view.dbc);
    }
    ds::tree_branch(
        ui,
        "advanced-frame-properties",
        "Advanced properties",
        |ui| {
            ds::property_grid(ui, "frame-flags", |ui| {
                let flags = event.value.flags();
                for (label, value) in [
                    ("Remote", flags.remote),
                    ("Bit rate switch", flags.bit_rate_switch),
                    ("Error state", flags.error_state_indicator),
                ] {
                    ui.label(label);
                    ui.label(if value { "Yes" } else { "No" });
                    ui.end_row();
                }
            });
            ui.label(trace_format::time_provenance_lines(&event.timestamp, view).join("\n"));
            if let Some(provenance) = original_provenance {
                ui.strong("Original MDF4 provenance");
                ds::property_grid(ui, "original-frame-provenance", |ui| {
                    for (label, value) in [
                        ("Source", provenance.id.source.get().to_string()),
                        ("Sequence", provenance.id.sequence.to_string()),
                        (
                            "Channel",
                            format!("CAN {}", u64::from(provenance.channel.get()) + 1),
                        ),
                        (
                            "Clock",
                            format!(
                                "{} ticks · {}/{} ns · domain {}",
                                provenance.timestamp.ticks,
                                provenance.timestamp.resolution.numerator_ns(),
                                provenance.timestamp.resolution.denominator(),
                                provenance.timestamp.domain.get()
                            ),
                        ),
                        (
                            "Origin / quality",
                            format!(
                                "{} · {:?}",
                                provenance.timestamp.origin.display_text(),
                                provenance.timestamp.quality
                            ),
                        ),
                        (
                            "Mapped uncertainty",
                            format!(
                                "{} to {} ns",
                                provenance.reference_bounds_ns.0, provenance.reference_bounds_ns.1
                            ),
                        ),
                    ] {
                        ui.label(label);
                        ui.monospace(value);
                        ui.end_row();
                    }
                });
            }
            if let Some(note) = tx_timestamp_note(event) {
                ds::status(ui, StatusKind::Info, &note);
            }
        },
    );
    false
}

/// One outstanding page request, bound to the decoded dataset and Trace view.
struct PendingPlotJump {
    panel: Panel,
    id: RawEventId,
    /// Decoded dataset of a jump from a plot; `None` from the Bus Statistics.
    generation: Option<u64>,
    epoch: u64,
    deadline: Instant,
}

struct App {
    layout: Layout<Panel>,
    native_dialogs: file_picker::NativeDialogs,
    next_dock: craft_next_host::Host,
    next_dock_smoke: Option<Instant>,
    native_monitors: native_monitors::MonitorTracker,
    layout_path: Option<PathBuf>,
    layout_message: Option<String>,
    running_macro: Option<macros::Running>,
    project_macros: macros::shared::Shared,
    /// Chronological status message log (GUI-thread events only).
    write_console: write_console::Host,
    generators: generator_panel::GeneratorHost,
    shell_preferences: shell_preferences::ShellPreferences,
    trace_presets: trace_presets::TracePresets,
    trace: Trace,
    comparison_trace: Trace,
    extra_traces: HashMap<Panel, extra_trace::ExtraTrace>,
    // Inspector follows the trace most recently selected from; hiding either pane retains its state.
    inspector_source: Panel,
    inspector_states: HashMap<Panel, property_inspector::InspectorState>,
    pending_plot_jump: Option<PendingPlotJump>,
    diagnostics: diagnostics_panel::DiagnosticsPanel,
    canopen: canopen_panel::CanopenPanel,
    canopen_sources: canopen_sources::CanopenSources,
    canopen_live: canopen_live::Snapshot,
    canopen_read: send_engine::canopen::SdoStatus,
    signals: signals::SignalWorkspace,
    send: send_panel::SendPanel,
    trigger: trigger_panel::TriggerPanel,
    /// Link of the most recent capture; readable after it ended so the final
    /// trigger status still reaches the panel.
    trigger_last: Option<TriggerLink>,
    /// Latest Bus Statistics of the running or last capture (REQ-CAN-013);
    /// cleared when a new capture starts.
    bus_stats: bus_stats::BusStatsSnapshot,
    /// Statistics of the open recording. They take the place of `bus_stats`
    /// as long as its frames take the place of the measurement.
    replay_stats: Option<bus_stats::BusStatsSnapshot>,
    /// Start of the measurement and the time it has run, kept after Stop.
    measurement_time: Option<(Instant, Duration)>,
    developer_diagnostics_open: bool,
    /// Timeout policy and shown period of the message timing table (DEV-032).
    timing_view: bus_stats_panel::TimingView,
    recording: recording_ui::RecordingUi,
    spill: spill_ui::SpillUi,
    spill_pager: spill_pages::SpillPager,
    project: project_ui::ProjectUi,
    project_first: bool,
    active_project_file: Option<PathBuf>,
    project_pages: Option<project_pages::ProjectPages>,
    /// DAQ of project ECUs, derived from the shown signals (DEV-DEC-056).
    ecu_measure: project_pages::EcuMeasurements,
    ecu_setup: project_pages::EcuSetup,
    /// Open "+ Signal" picker of a plot or value display.
    signal_picker: Option<signal_picker::SignalPicker>,
    standalone_workspace: Option<(Layout<Panel>, project_pages::Views)>,
    workspace_exit_pending: bool,
    workspace_allow_close: bool,
    plugins: plugin_ui::PluginUi,
    output: Arc<Mutex<Snapshot>>,
    page_requests: Arc<Mutex<PageRequests>>,
    resource_manager: Result<ResourceManager, String>,
    /// Independent frozen display per Trace view: `[primary, comparison]`.
    /// Freezing never stops capture, recording or the other view.
    frozen: [Option<Snapshot>; 2],
    capture: Option<Capture>,
    /// Source of the next capture (a running capture keeps its own).
    source_choice: SourceChoice,
    /// Vector XL setup; probed only when the source is selected.
    hardware: hardware_source::HardwareUi,
    error: Option<String>,
    smoke: bool,
    smoke_stopped: bool,
    preview: bool,
    preview_ready: bool,
    window_title: String,
    palette_open: bool,
    palette_query: String,
    palette_selected: usize,
    palette_focus_pending: bool,
    palette_return_focus: Option<Option<egui::Id>>,
    palette_focus_ids: Vec<egui::Id>,
    dock_focus_pending: bool,
    workspace_panels_open: bool,
    setup_section: Option<SetupSection>,
    /// Whether the ECU tree in the setup dialog is expanded.
    setup_ecus_open: bool,
    setup_focus_pending: bool,
    setup_restore_focus: Option<SetupSection>,
    about_open: bool,
    about_focus_pending: bool,
    about_restore_focus: bool,
    /// The Discard confirmation is open.
    discard_open: bool,
}

/// User-local editor navigation, independent of capture and dock layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SetupSection {
    Device,
    Channels,
    Project,
    Ecus,
    Recording,
    History,
}

impl SetupSection {
    const ALL: [Self; 6] = [
        Self::Device,
        Self::Channels,
        Self::Project,
        Self::Ecus,
        Self::Recording,
        Self::History,
    ];

    fn tab(self) -> &'static str {
        match self {
            Self::Device => "Device",
            Self::Channels => "Channels",
            Self::Project => "Project",
            Self::Ecus => "ECUs",
            Self::Recording => "Recording",
            Self::History => "Disk history",
        }
    }

    fn icon(self) -> ToolbarIcon {
        match self {
            Self::Device => ToolbarIcon::Connect,
            Self::Channels => ToolbarIcon::Pulse,
            Self::Project => ToolbarIcon::OpenProject,
            Self::Ecus => ToolbarIcon::Network,
            Self::Recording => ToolbarIcon::Record,
            Self::History => ToolbarIcon::Table,
        }
    }

    /// One line that says what the section configures.
    fn description(self) -> &'static str {
        match self {
            Self::Device => "Frame source and hardware channels of the next measurement.",
            Self::Channels => "CAN and CAN FD channels, their bitrates and the connected hardware.",
            Self::Project => "Open, create, reload or close the ECU project.",
            Self::Ecus => "Firmware, XCP route, identity and DAQ defaults of each ECU.",
            Self::Recording => "Where and how measurements are recorded, and opening recordings.",
            Self::History => "Temporary cache that keeps older Trace events reachable.",
        }
    }

    /// When a change in the section takes effect, shown in the dialog footer.
    fn scope_note(self) -> &'static str {
        match self {
            Self::Device => "Applies to the next measurement.",
            Self::Channels => {
                "Hardware is stored on this computer, everything else in the project."
            }
            Self::Project => "Opening a project never starts a measurement.",
            Self::Ecus => "Apply stages a change; Save Project writes it.",
            Self::Recording => "Applies to the next recording.",
            Self::History => "Saved automatically for this user.",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Device => "Device setup",
            Self::Channels => "Channel setup",
            Self::Project => "Project setup",
            Self::Ecus => "ECU setup",
            Self::Recording => "Recording setup",
            Self::History => "Disk history setup",
        }
    }
}

/// Frame source selectable in the capture setup.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum SourceChoice {
    /// Built-in virtual CAN / CAN FD demo traffic.
    #[default]
    Virtual,
    /// Simulated demo vehicle with DBC-described traffic and an XCP ECU.
    VirtualVehicle,
    /// Vector XL hardware channel.
    Vector,
}

impl SourceChoice {
    const ALL: [(Self, &'static str); 3] = [
        (Self::Virtual, "Virtual CAN / CAN FD (demo)"),
        (Self::VirtualVehicle, "Virtual vehicle (demo DBC + XCP ECU)"),
        (Self::Vector, "Vector (XL)"),
    ];

    fn label(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(choice, _)| *choice == self)
            .map_or("", |(_, label)| label)
    }
}

/// First-open size of the setup dialog; smaller screens clamp it.
const SETUP_DEFAULT_SIZE: [f32; 2] = [980.0, 600.0];
/// Width of the section list, and the dialog width below which it becomes tabs.
const SETUP_NAV_WIDTH: f32 = 200.0;
const SETUP_NAV_MIN_WIDTH: f32 = 640.0;

/// Toolbar tooltip: the action and its key.
fn command_tooltip(ctx: &egui::Context, id: CommandId, name: &str) -> String {
    match keymap::label(ctx, id) {
        Some(keys) => format!("{name} ({keys})"),
        None => name.to_owned(),
    }
}

/// Title of the main window without a project.
const APP_TITLE: &str = "CANexus Studio";
/// Widest Save label; reserved so the dirty marker never shifts the toolbar.
const TOOLBAR_SAVE_DIRTY_LABEL: &str = "Save Project*";
/// Opens the confirmation for releasing the captured data.
const DISCARD_LABEL: &str = "Discard…";
/// Widest Start label; reserved so the capture state never shifts the toolbar.
const TOOLBAR_RUNNING_LABEL: &str = "Running";

/// Native window title; the asterisk marks unsaved changes, as on Save.
fn window_title(project: Option<&str>, dirty: bool) -> String {
    match project {
        Some(name) => format!("{name}{} - {APP_TITLE}", if dirty { "*" } else { "" }),
        None => APP_TITLE.to_owned(),
    }
}

/// Visible Save label; the asterisk is a non-color unsaved-changes cue.
fn toolbar_save_label(dirty: bool) -> &'static str {
    if dirty {
        TOOLBAR_SAVE_DIRTY_LABEL
    } else {
        "Save Project"
    }
}

/// Visible Start label; "Running" is a non-color capture-state cue.
fn toolbar_start_label(capture_running: bool) -> &'static str {
    if capture_running {
        TOOLBAR_RUNNING_LABEL
    } else {
        "Start"
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommandId {
    /// Presentation profile of the Trace the Inspector follows.
    TraceProfile(trace_profile::TraceProfile),
    /// Cycle the followed Trace through the active plugins' views, then
    /// back to its built-in profile.
    TracePluginView,
    /// Remove every pinned signal row of the followed Trace.
    TraceClearPins,
    /// Open the exact selected frame of the followed Trace in Chronological
    /// (REQ-TRACE-072).
    TraceShowSourceFrame,
    /// Toggle the Changed-only filter of the followed Trace (REQ-TRACE-069).
    TraceChangedOnly,
    /// Pin the selected frame of the followed Trace as its comparison
    /// reference (REQ-TRACE-069).
    TraceSetReference,
    /// Clear the comparison reference of the followed Trace.
    TraceClearReference,
    /// Hide everything captured so far from the followed Trace.
    TraceClearView,
    /// Show the frames hidden by `TraceClearView` again.
    TraceShowCleared,
    /// Switch the Time column of the followed Trace between time and age.
    TraceToggleAge,
    StartCapture,
    StopCapture,
    /// Ask, then release the captured data (RAM and temporary disk history).
    DiscardMeasurement,
    SaveLayout,
    RestoreLayout,
    ResetPanels,
    DockFloatingPanels,
    FloatPanel(Panel),
    DockPanel(Panel),
    OpenSetup(SetupSection),
    NewProject,
    OpenProject,
    PluginManager,
    About,
    SystemDiagnostics,
    ShowBusStatistics,
    ShowAccessAudit,
    StopAllTransmit,
    StartRecording,
    StopRecording,
    /// Choose a recording file and open it for replay.
    OpenRecording,
    /// Open the recording completed last in this session.
    OpenLastRecording,
    /// Show the page after the shown one in the main window.
    NextPage,
    PreviousPage,
    /// Show a page of the main window by its place, from 1.
    Page(u8),
    /// Run a macro of the user, by its place in the settings.
    Macro(u8),
    /// Run a macro of the open project, by its place in the menu.
    ProjectMacro(u8),
    /// End the running macro. What its steps started goes on.
    StopMacro,
}

#[derive(Clone, Copy)]
struct Command {
    id: CommandId,
    /// Name in the settings of the user; never changes (REQ-CMD-002).
    name: &'static str,
    label: &'static str,
    keywords: &'static str,
}

impl CommandId {
    /// The stable name of the registered command; empty for a macro.
    fn name(self) -> &'static str {
        COMMANDS
            .iter()
            .find(|command| command.id == self)
            .map_or("", |command| command.name)
    }
}

const COMMANDS: &[Command] = &[
    Command {
        id: CommandId::StartCapture,
        name: "measurement.start",
        label: "Start capture",
        keywords: "capture start virtual CAN hardware Vector",
    },
    Command {
        id: CommandId::StopCapture,
        name: "measurement.stop",
        label: "Stop capture",
        keywords: "capture stop virtual CAN hardware Vector",
    },
    Command {
        id: CommandId::DiscardMeasurement,
        name: "measurement.discard",
        label: "Discard measurement data",
        keywords: "discard clear empty free release RAM memory capture trace history",
    },
    Command {
        id: CommandId::SaveLayout,
        name: "project.save",
        label: "Save workspace layout",
        keywords: "workspace layout save project",
    },
    Command {
        id: CommandId::RestoreLayout,
        name: "project.discard_changes",
        label: "Restore workspace layout",
        keywords: "workspace layout restore discard project changes",
    },
    Command {
        id: CommandId::ResetPanels,
        name: "panels.reset",
        label: "Reset workspace panels",
        keywords: "workspace panels reset default",
    },
    Command {
        id: CommandId::DockFloatingPanels,
        name: "panels.dock_all",
        label: "Dock floating panels",
        keywords: "workspace panels dock floating return",
    },
    Command {
        id: CommandId::SystemDiagnostics,
        name: "help.system_diagnostics",
        label: "System Diagnostics",
        keywords:
            "queues overflow drops memory loss retention hardware recorder developer diagnostics",
    },
    Command {
        id: CommandId::ShowBusStatistics,
        name: "bus_statistics.show",
        label: "Show Bus Statistics",
        keywords: "bus statistics load fps rate error counters TEC REC",
    },
    Command {
        id: CommandId::ShowAccessAudit,
        name: "access_audit.show",
        label: "Show Access & Audit",
        keywords: "access audit approvals revoke service permissions limits query",
    },
    // The transmit commands reach the worker through the same Send panel
    // methods as the buttons, so the application service sees one path.
    Command {
        id: CommandId::StopAllTransmit,
        name: "transmit.stop_all",
        label: "Stop all transmission",
        keywords: "transmit tx stop all send safety",
    },
    Command {
        id: CommandId::StartRecording,
        name: "recording.start",
        label: "Start recording",
        keywords: "record log logging measurement file pcapng mdf4",
    },
    Command {
        id: CommandId::StopRecording,
        name: "recording.stop",
        label: "Stop recording",
        keywords: "record log logging measurement file finish",
    },
    Command {
        id: CommandId::OpenRecording,
        name: "recording.open",
        label: "Open recording",
        keywords: "replay offline import load log file pcapng asc blf mf4 mdf4",
    },
    Command {
        id: CommandId::NextPage,
        name: "page.next",
        label: "Next page",
        keywords: "switch show tab forward",
    },
    Command {
        id: CommandId::PreviousPage,
        name: "page.previous",
        label: "Previous page",
        keywords: "switch show tab back",
    },
    Command {
        id: CommandId::Page(1),
        name: "page.1",
        label: "Page 1",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(2),
        name: "page.2",
        label: "Page 2",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(3),
        name: "page.3",
        label: "Page 3",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(4),
        name: "page.4",
        label: "Page 4",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(5),
        name: "page.5",
        label: "Page 5",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(6),
        name: "page.6",
        label: "Page 6",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(7),
        name: "page.7",
        label: "Page 7",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(8),
        name: "page.8",
        label: "Page 8",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::Page(9),
        name: "page.9",
        label: "Page 9",
        keywords: "switch show tab go to",
    },
    Command {
        id: CommandId::StopMacro,
        name: "macro.stop",
        label: "Stop macro",
        keywords: "macro sequence cancel abort end",
    },
    Command {
        id: CommandId::OpenLastRecording,
        name: "recording.open_last",
        label: "Open last recording",
        keywords: "replay offline recent log file",
    },
    Command {
        id: CommandId::TraceProfile(trace_profile::TraceProfile::Semantic),
        name: "trace.profile.semantic",
        label: "Trace: Semantic profile",
        keywords: "trace view profile semantic decoded signals interpretation summary",
    },
    Command {
        id: CommandId::TraceProfile(trace_profile::TraceProfile::Combined),
        name: "trace.profile.combined",
        label: "Trace: Combined profile",
        keywords: "trace view profile combined semantic raw evidence id data bytes",
    },
    Command {
        id: CommandId::TraceProfile(trace_profile::TraceProfile::Classic),
        name: "trace.profile.classic",
        label: "Trace: Classic profile",
        keywords: "trace view profile classic frame columns",
    },
    Command {
        id: CommandId::TraceProfile(trace_profile::TraceProfile::Raw),
        name: "trace.profile.raw",
        label: "Trace: Raw profile",
        keywords: "trace view profile raw bytes source frames dlc",
    },
    Command {
        id: CommandId::TracePluginView,
        name: "trace.plugin_view",
        label: "Trace: Next plugin view",
        keywords: "trace view profile plugin extension custom provider",
    },
    Command {
        id: CommandId::TraceClearPins,
        name: "trace.clear_pins",
        label: "Trace: Clear pinned signals",
        keywords: "trace pin unpin signal rows fixed semantic",
    },
    Command {
        id: CommandId::TraceShowSourceFrame,
        name: "trace.source_frame",
        label: "Trace: Show source frame",
        keywords: "trace source frame occurrence chronological fixed navigate selected",
    },
    Command {
        id: CommandId::TraceChangedOnly,
        name: "trace.changed_only",
        label: "Trace: Toggle Changed only",
        keywords: "trace changed only filter changes difference previous fixed",
    },
    Command {
        id: CommandId::TraceSetReference,
        name: "trace.set_reference",
        label: "Trace: Set selected frame as comparison reference",
        keywords: "trace compare reference pin baseline difference diff selected",
    },
    Command {
        id: CommandId::TraceClearReference,
        name: "trace.clear_reference",
        label: "Trace: Clear comparison reference",
        keywords: "trace compare reference unpin baseline difference diff clear",
    },
    Command {
        id: CommandId::TraceClearView,
        name: "trace.clear_view",
        label: "Trace: Clear view",
        keywords: "trace clear empty view hide frames",
    },
    Command {
        id: CommandId::TraceShowCleared,
        name: "trace.show_cleared",
        label: "Trace: Show cleared frames",
        keywords: "trace clear undo restore view frames",
    },
    Command {
        id: CommandId::TraceToggleAge,
        name: "trace.age",
        label: "Trace: Toggle Age / Time",
        keywords: "trace age time timestamp column switch fixed",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Trace),
        name: "float.trace",
        label: "Float Trace",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Trace),
        name: "dock.trace",
        label: "Dock Trace",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::ComparisonTrace),
        name: "float.comparison_trace",
        label: "Float Comparison Trace",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::ComparisonTrace),
        name: "dock.comparison_trace",
        label: "Dock Comparison Trace",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Inspector),
        name: "float.inspector",
        label: "Float Inspector",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Inspector),
        name: "dock.inspector",
        label: "Dock Inspector",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Diagnostics),
        name: "float.diagnostics",
        label: "Float Diagnostics",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Diagnostics),
        name: "dock.diagnostics",
        label: "Dock Diagnostics",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Odx),
        name: "float.odx",
        label: "Float ODX Browser",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Odx),
        name: "dock.odx",
        label: "Dock ODX Browser",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Canopen),
        name: "float.canopen",
        label: "Float CANopen",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Canopen),
        name: "dock.canopen",
        label: "Dock CANopen",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Signals),
        name: "float.signals",
        label: "Float Signals",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Signals),
        name: "dock.signals",
        label: "Dock Signals",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Plot),
        name: "float.plot",
        label: "Float Plot",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Plot),
        name: "dock.plot",
        label: "Dock Plot",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Send),
        name: "float.send",
        label: "Float Send",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Send),
        name: "dock.send",
        label: "Dock Send",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::Trigger),
        name: "float.trigger",
        label: "Float Trigger",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::Trigger),
        name: "dock.trigger",
        label: "Dock Trigger",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::BusStatistics),
        name: "float.bus_statistics",
        label: "Float Bus Statistics",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::BusStatistics),
        name: "dock.bus_statistics",
        label: "Dock Bus Statistics",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::FloatPanel(Panel::AccessAudit),
        name: "float.access_audit",
        label: "Float Access & Audit",
        keywords: "undock panel window",
    },
    Command {
        id: CommandId::DockPanel(Panel::AccessAudit),
        name: "dock.access_audit",
        label: "Dock Access & Audit",
        keywords: "redock panel window",
    },
    Command {
        id: CommandId::OpenSetup(SetupSection::Device),
        name: "setup.device",
        label: "Device setup",
        keywords: "configure hardware channels adapter",
    },
    Command {
        id: CommandId::OpenSetup(SetupSection::Channels),
        name: "setup.channels",
        label: "Channel setup",
        keywords: "measurement configuration bitrate can fd hardware mapping assignment",
    },
    Command {
        id: CommandId::OpenSetup(SetupSection::Project),
        name: "setup.project",
        label: "Project setup",
        keywords: "open project file",
    },
    Command {
        id: CommandId::OpenSetup(SetupSection::Ecus),
        name: "setup.ecus",
        label: "ECU setup",
        keywords: "xcp ecu firmware elf a2l daq epk route",
    },
    Command {
        id: CommandId::OpenSetup(SetupSection::Recording),
        name: "setup.recording",
        label: "Recording setup",
        keywords: "open recording logging replay import",
    },
    Command {
        id: CommandId::OpenSetup(SetupSection::History),
        name: "setup.history",
        label: "Disk history setup",
        keywords: "temporary cache storage quota",
    },
    Command {
        id: CommandId::NewProject,
        name: "project.new",
        label: "New project",
        keywords: "create project manifest",
    },
    Command {
        id: CommandId::OpenProject,
        name: "project.open",
        label: "Open project",
        keywords: "load switch project manifest",
    },
    Command {
        id: CommandId::PluginManager,
        name: "plugins.manage",
        label: "Plugin manager",
        keywords: "plugins extensions capabilities",
    },
    Command {
        id: CommandId::About,
        name: "help.about",
        label: "About CANexus Studio",
        keywords: "software information version build commit license",
    },
];

/// Panel that a Show command opens or brings to the front.
fn shown_panel(id: CommandId) -> Option<Panel> {
    match id {
        CommandId::ShowBusStatistics => Some(Panel::BusStatistics),
        CommandId::ShowAccessAudit => Some(Panel::AccessAudit),
        _ => None,
    }
}

fn palette_has_keyboard_focus(focused: Option<egui::Id>, palette_ids: &[egui::Id]) -> bool {
    focused.is_some_and(|id| palette_ids.contains(&id))
}

fn commands_toolbar_button(
    ui: &mut egui::Ui,
    restore_focus: bool,
) -> (egui::Rect, Option<egui::Id>) {
    let response = ui
        .button("Commands (Ctrl+K)")
        .on_hover_text("Open the command palette");
    if restore_focus {
        response.request_focus();
    }
    let rect = response.rect;
    let clicked = response.clicked().then(|| {
        response.request_focus();
        response.id
    });
    (rect, clicked)
}

fn request_command_palette(
    is_open: &mut bool,
    focus_pending: &mut bool,
    return_focus: &mut Option<Option<egui::Id>>,
    previous_focus: Option<egui::Id>,
) {
    if !*is_open {
        *return_focus = Some(previous_focus);
        *is_open = true;
        *focus_pending = true;
    }
}

fn command_unavailable_reason(
    id: CommandId,
    capture_active: bool,
    capture_stopping: bool,
    layout_enabled: bool,
) -> Option<&'static str> {
    match id {
        CommandId::StartCapture if capture_active => Some("Capture is already running."),
        CommandId::StopCapture if !capture_active => Some("No capture is running."),
        CommandId::StopCapture if capture_stopping => Some("Capture is already stopping."),
        CommandId::SaveLayout | CommandId::RestoreLayout if !layout_enabled => {
            Some("Layout persistence is disabled in this preview mode.")
        }
        _ => None,
    }
}

impl App {
    #[cfg(test)]
    fn new(smoke: bool, preview_mode: Option<TraceMode>) -> Self {
        Self::new_with_project_mode(smoke, preview_mode, false)
    }

    fn new_with_project_mode(
        smoke: bool,
        preview_mode: Option<TraceMode>,
        project_first: bool,
    ) -> Self {
        let layout_path = if smoke || preview_mode.is_some() {
            None
        } else {
            workspace_layout::default_path()
        };
        let default_columns = if project_first {
            workspace_layout::TraceColumns::default()
        } else {
            workspace_layout::TraceColumns::fixture()
        };
        let (
            layout,
            trace_columns,
            comparison_columns,
            trace_preferences,
            comparison_preferences,
            plot_preferences,
            layout_message,
        ) = match layout_path.as_deref().map(workspace_layout::load) {
            Some(Ok(Some(saved))) => (
                saved.layout,
                saved.trace_columns,
                saved.comparison_columns,
                saved.trace_preferences,
                saved.comparison_preferences,
                saved.plot_preferences,
                None,
            ),
            Some(Err(error)) => (
                default_layout(),
                default_columns.clone(),
                default_columns,
                None,
                None,
                None,
                Some(format!("Unable to load saved layout: {error}")),
            ),
            _ => (
                default_layout(),
                default_columns.clone(),
                default_columns,
                None,
                None,
                None,
                None,
            ),
        };
        let shell_path = project_first
            .then(|| layout_path.as_deref().and_then(Path::parent))
            .flatten()
            .map(|directory| directory.join("shell-preferences.json"));
        let mut app = Self {
            layout: if project_first {
                Layout {
                    root: None,
                    floating: Vec::new(),
                }
            } else {
                layout
            },
            native_dialogs: Default::default(),
            next_dock: craft_next_host::Host::default(),
            next_dock_smoke: None,
            native_monitors: native_monitors::MonitorTracker::default(),
            layout_path,
            layout_message,
            running_macro: None,
            write_console: write_console::Host::default(),
            generators: generator_panel::GeneratorHost::default(),
            shell_preferences: shell_preferences::ShellPreferences::new(shell_path),
            trace_presets: trace_presets::TracePresets::default(),
            project_macros: macros::shared::Shared::default(),
            trace: Trace {
                mode: preview_mode.unwrap_or_default(),
                columns: trace_columns,
                ..Trace::default()
            },
            comparison_trace: Trace {
                columns: comparison_columns,
                filters_open: COMPARISON_FILTERS_OPEN_BY_DEFAULT,
                ..Trace::default()
            },
            extra_traces: HashMap::new(),
            inspector_source: Panel::Trace,
            inspector_states: HashMap::new(),
            pending_plot_jump: None,
            diagnostics: diagnostics_panel::DiagnosticsPanel::default(),
            canopen: canopen_panel::CanopenPanel::default(),
            canopen_sources: canopen_sources::CanopenSources::default(),
            canopen_live: canopen_live::Snapshot::default(),
            canopen_read: send_engine::canopen::SdoStatus::default(),
            signals: signals::SignalWorkspace::new(),
            send: send_panel::SendPanel::new(),
            trigger: trigger_panel::TriggerPanel::new(),
            trigger_last: None,
            bus_stats: bus_stats::BusStatsSnapshot::default(),
            replay_stats: None,
            measurement_time: None,
            developer_diagnostics_open: false,
            timing_view: bus_stats_panel::TimingView::default(),
            recording: recording_ui::RecordingUi::new(),
            spill: spill_ui::SpillUi::new(),
            spill_pager: spill_pages::SpillPager::default(),
            project: project_ui::ProjectUi::new(),
            project_first,
            active_project_file: None,
            project_pages: None,
            ecu_measure: project_pages::EcuMeasurements::default(),
            ecu_setup: project_pages::EcuSetup::default(),
            signal_picker: None,
            standalone_workspace: None,
            workspace_exit_pending: false,
            workspace_allow_close: false,
            plugins: plugin_ui::PluginUi::new(),
            output: Arc::new(Mutex::new(Snapshot::default())),
            page_requests: Arc::new(Mutex::new(PageRequests::default())),
            resource_manager: capture::configured_manager(),
            frozen: [None, None],
            capture: None,
            source_choice: SourceChoice::Virtual,
            hardware: hardware_source::HardwareUi::new(),
            error: None,
            smoke,
            smoke_stopped: false,
            preview: preview_mode.is_some(),
            preview_ready: false,
            window_title: APP_TITLE.to_owned(),
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            palette_focus_pending: false,
            palette_return_focus: None,
            palette_focus_ids: Vec::new(),
            dock_focus_pending: false,
            workspace_panels_open: false,
            setup_section: None,
            setup_ecus_open: true,
            setup_focus_pending: false,
            setup_restore_focus: None,
            about_open: false,
            discard_open: false,
            about_focus_pending: false,
            about_restore_focus: false,
        };
        app.recording
            .set_signal_feed(app.signals.feed(signal_store::FeedOrigin::Replay));
        apply_saved_trace_preferences(
            &mut app.trace,
            &mut app.comparison_trace,
            trace_preferences,
            comparison_preferences,
        );
        app.signals
            .restore_plot_preferences(plot_preferences.unwrap_or_default());
        // Both views share one bookmark list; the file lives next to the
        // workspace layout (never in an ECU project) and is skipped in smoke
        // and preview runs, which have no layout path.
        app.comparison_trace.bookmarks = Rc::clone(&app.trace.bookmarks);
        if let Some(directory) = app.layout_path.as_deref().and_then(Path::parent) {
            app.signals
                .keep_favorites_in(directory.join("signal-favorites"));
            app.trace_presets.keep_in(directory.join("trace-presets"));
            app.project
                .symbol_favorites_mut()
                .keep_in(directory.join("symbol-favorites"));
            app.canopen
                .keep_favorites_in(directory.join("canopen-favorites"));
            let problem = app
                .trace
                .bookmarks
                .borrow_mut()
                .attach_file(directory.join(trace_bookmarks::FILE_NAME));
            if let Some(problem) = problem {
                app.trace.bookmarks.borrow_mut().notify(problem);
            }
        }
        if smoke || preview_mode.is_some() {
            app.start();
        }
        app
    }

    fn macro_menu(&mut self, ui: &mut egui::Ui) {
        // The actions stand at the far end of each row.
        ui.set_max_width(300.0);
        let keymap = keymap::current(ui.ctx());
        let shared = self.project_macros.macros().to_vec();
        if !shared.is_empty() {
            ui.weak("In the project");
        }
        for (id, (file, item)) in (0..).map(CommandId::ProjectMacro).zip(&shared) {
            ui.push_id(file, |ui| self.project_macro(ui, id, file, item));
        }
        if !shared.is_empty() && !keymap.macros().is_empty() {
            ui.separator();
            ui.weak("On this computer");
        }
        let project = self.project.open_project().is_some();
        for (index, (id, item)) in (0..).map(CommandId::Macro).zip(keymap.macros()).enumerate() {
            ui.push_id(index, |ui| {
                if !project {
                    self.menu_command(ui, id, &item.name);
                    return;
                }
                let name = &item.name;
                let label = if self.project_macros.contains(name) {
                    format!("Replace macro {name} in the project")
                } else {
                    format!("Share macro {name} with the project")
                };
                let hint = format!("{label}. Its file is written when you save the project.");
                let share = |ui: &mut egui::Ui| {
                    toolbar_icon(ui, ToolbarIcon::Export, &label, &hint, None, true).clicked()
                };
                if macro_row(ui, share, |ui| self.menu_command(ui, id, name)) {
                    self.project_macros.share(item);
                    self.layout_message = Some(format!(
                        "Macro '{name}' is in the project. Save the project to write it."
                    ));
                }
            });
        }
        if let Some(error) = self.project_macros.error() {
            ds::status(ui, StatusKind::Error, &format!("Not shared: {error}"));
        }
        if !shared.is_empty() || !keymap.macros().is_empty() {
            ui.separator();
            self.menu_command(ui, CommandId::StopMacro, "Stop macro");
        }
        ds::quiet_controls(ui);
        if ui
            .add(icon_button(ToolbarIcon::Edit, "Edit macros…"))
            .clicked()
        {
            self.shell_preferences.open_macros();
        }
    }

    /// A macro of the project in the menu, with its steps in the tooltip.
    fn project_macro(
        &mut self,
        ui: &mut egui::Ui,
        id: CommandId,
        file: &str,
        item: &Result<macros::Macro, String>,
    ) {
        let name = item.as_ref().map_or(file, |item| &item.name);
        let (mut delete, mut copy) = (false, false);
        let actions = |ui: &mut egui::Ui| {
            let label = format!("Delete macro {name} from the project");
            let hint = format!("{label}. Its file is deleted when you save the project.");
            delete = toolbar_icon(ui, ToolbarIcon::Delete, &label, &hint, None, true).clicked();
            let label = format!("Copy macro {name} to this computer");
            let hint = format!("{label}, to change it or give it a key.");
            copy = toolbar_icon(ui, ToolbarIcon::Copy, &label, &hint, None, item.is_ok()).clicked();
        };
        macro_row(ui, actions, |ui| match item {
            Ok(item) => {
                let row = ui.scope(|ui| self.menu_command(ui, id, name)).response;
                row.on_hover_text(macros::steps_text(item));
            }
            Err(error) => {
                ui.add_enabled(false, icon_button(ToolbarIcon::Bolt, name))
                    .on_disabled_hover_text(format!("{name} cannot be used: {error}"));
            }
        });
        if delete {
            self.project_macros.delete(file.to_owned());
        }
        if let Some(item) = item.as_ref().ok().filter(|_| copy) {
            self.shell_preferences.copy_macro(item);
            ui.close();
        }
    }

    /// Route menu actions through the same checked commands as the palette.
    fn menu_command(&mut self, ui: &mut egui::Ui, id: CommandId, label: &str) {
        let unavailable = self.command_availability(id);
        let response = if self.project_first {
            // Every entry has an icon, so the labels of a menu line up.
            let entry = icon_button(command_palette::icon(id), label);
            let entry = match keymap::label(ui.ctx(), id) {
                Some(keys) => entry.shortcut_text(keys),
                None => entry,
            };
            ds::quiet_controls(ui);
            // The name is the label without the key.
            ui.add_enabled(unavailable.is_none(), entry)
                .accessible_name(label)
        } else {
            ui.add_enabled(unavailable.is_none(), egui::Button::new(label))
        };
        if let Some(reason) = unavailable {
            response.on_disabled_hover_text(reason);
        } else if response.clicked() {
            if id == CommandId::About && self.palette_open {
                self.close_command_palette(ui.ctx());
            }
            self.execute_command(id);
            ui.close();
        }
    }

    /// Route the global catalog through the same page transaction as dock actions.
    fn menu_bar(
        &mut self,
        ui: &mut egui::Ui,
        native: &[plugin_ui::NativeWidgetType],
    ) -> Option<project_pages::PageAction> {
        let mut page_action = None;
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if self.project_first {
                    self.menu_command(ui, CommandId::NewProject, "New project…");
                    self.menu_command(ui, CommandId::OpenProject, "Open project…");
                    ui.separator();
                    self.menu_command(ui, CommandId::SaveLayout, "Save Project");
                    self.menu_command(ui, CommandId::RestoreLayout, "Discard Project Changes");
                    ui.separator();
                    self.menu_command(ui, CommandId::OpenRecording, "Open recording…");
                    self.menu_command(ui, CommandId::OpenLastRecording, "Open last recording");
                    self.menu_command(
                        ui,
                        CommandId::OpenSetup(SetupSection::Recording),
                        "Recording setup…",
                    );
                    self.menu_command(
                        ui,
                        CommandId::OpenSetup(SetupSection::Project),
                        "Project setup / close…",
                    );
                } else {
                    self.menu_command(
                        ui,
                        CommandId::OpenSetup(SetupSection::Project),
                        "Open project setup",
                    );
                    self.menu_command(
                        ui,
                        CommandId::OpenSetup(SetupSection::Recording),
                        "Open recording setup",
                    );
                }
            });
            ui.menu_button("View", |ui| {
                if !self.project_first && self.project.open_project().is_none() {
                    self.menu_command(ui, CommandId::SaveLayout, "Save workspace layout");
                }
                if self.project.open_project().is_none() {
                    self.menu_command(ui, CommandId::RestoreLayout, "Restore workspace layout");
                    self.menu_command(ui, CommandId::ResetPanels, "Reset workspace panels");
                }
                self.menu_command(ui, CommandId::DockFloatingPanels, "Dock floating panels");
                if !self.project_first {
                    ui.separator();
                    self.menu_command(ui, CommandId::ShowBusStatistics, "Show Bus Statistics");
                    self.menu_command(ui, CommandId::ShowAccessAudit, "Show Access & Audit");
                    if self.project.open_project().is_none()
                        && ui
                            .add(icon_button(ToolbarIcon::Dock, "Manage workspace panels"))
                            .clicked()
                    {
                        self.workspace_panels_open = !self.workspace_panels_open;
                        ui.close();
                    }
                }
                if self.project_first {
                    ui.separator();
                    self.theme_menu(ui);
                    ds::menu(ui, "Density", |ui| {
                        if design_system::density_choices(ui) {
                            self.shell_preferences.remember_appearance(ui.ctx());
                            ui.close();
                        }
                    });
                    ds::menu(ui, "Text size", |ui| {
                        if design_system::text_scale_choices(ui) {
                            self.shell_preferences.remember_appearance(ui.ctx());
                            ui.close();
                        }
                    });
                    ds::menu(ui, "Toolbars", |ui| self.toolbar_settings(ui));
                    if ds::button(ui, ButtonKind::Secondary, "Application Settings…", true)
                        .clicked()
                    {
                        self.shell_preferences.open_settings();
                        ui.close();
                    }
                }
            });
            ui.menu_button("Measurement", |ui| {
                self.menu_command(ui, CommandId::StartCapture, "Start capture");
                self.menu_command(ui, CommandId::StopCapture, "Stop capture");
                self.menu_command(ui, CommandId::StopAllTransmit, "Stop all transmission");
                self.menu_command(
                    ui,
                    CommandId::DiscardMeasurement,
                    "Discard measurement data…",
                );
                ui.separator();
                self.menu_command(ui, CommandId::StartRecording, "Start recording");
                self.menu_command(ui, CommandId::StopRecording, "Stop recording");
                ui.separator();
                for section in [SetupSection::Device, SetupSection::Channels] {
                    self.menu_command(ui, CommandId::OpenSetup(section), section.action());
                }
                if self.project_first {
                    ui.separator();
                    self.source_control(ui, true);
                }
            });
            if let Some(pages) = &self.project_pages {
                page_action = pages.widgets_menu(ui, native, self.project.workspace_busy());
            } else {
                ui.add_enabled(false, egui::Button::new("Widgets"))
                    .on_disabled_hover_text("Create or select a project page first.");
            }
            let tools = ui.menu_button("Tools", |ui| {
                for section in SetupSection::ALL {
                    self.menu_command(ui, CommandId::OpenSetup(section), section.action());
                }
                self.menu_command(ui, CommandId::PluginManager, "Plugin manager");
                if self.project_first {
                    ds::quiet_controls(ui);
                    let button = icon_button(ToolbarIcon::Bolt, "Macros")
                        .right_text(egui::containers::menu::SubMenuButton::arrow_atom(None));
                    egui::containers::menu::SubMenuButton::from_button(button)
                        .ui(ui, |ui| self.macro_menu(ui));
                }
                ui.separator();
                self.menu_command(ui, CommandId::SystemDiagnostics, "System Diagnostics…");
            });
            if self.project_first && self.setup_restore_focus.take().is_some() {
                tools.response.request_focus();
            }
            let help = ui.menu_button("Help", |ui| {
                self.menu_command(ui, CommandId::About, "About CANexus Studio");
            });
            if self.project_first {
                if std::mem::take(&mut self.about_restore_focus) {
                    help.response.request_focus();
                }
            } else {
                // Preserve the explicit standalone fixture's accessible control.
                ui.separator();
                let about = ui.add(icon_button(ToolbarIcon::Info, "About"));
                if std::mem::take(&mut self.about_restore_focus) {
                    about.request_focus();
                }
                if about.clicked() {
                    if self.palette_open {
                        self.close_command_palette(ui.ctx());
                    }
                    self.execute_command(CommandId::About);
                }
            }
        });
        if !self.project_first {
            ui.separator();
        }
        page_action
    }

    /// Launcher menu: only project selection, appearance and About are meaningful
    /// before a project is open; nothing here starts measurement.
    fn launcher_menu_bar(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                self.menu_command(ui, CommandId::NewProject, "New project…");
                self.menu_command(ui, CommandId::OpenProject, "Open project…");
            });
            ui.menu_button("View", |ui| {
                self.theme_menu(ui);
                ds::menu(ui, "Density", |ui| {
                    if design_system::density_choices(ui) {
                        self.shell_preferences.remember_appearance(ui.ctx());
                        ui.close();
                    }
                });
                ds::menu(ui, "Text size", |ui| {
                    if design_system::text_scale_choices(ui) {
                        self.shell_preferences.remember_appearance(ui.ctx());
                        ui.close();
                    }
                });
                ui.separator();
                if ds::button(ui, ButtonKind::Quiet, "Application Settings…", true).clicked() {
                    self.shell_preferences.open_settings();
                    ui.close();
                }
            });
            let help = ui.menu_button("Help", |ui| {
                self.menu_command(ui, CommandId::About, "About CANexus Studio");
            });
            if std::mem::take(&mut self.about_restore_focus) {
                help.response.request_focus();
            }
        });
    }

    /// A dialog or the palette that shortcuts must not act behind.
    fn dialog_open(&self) -> bool {
        self.about_open
            || self.discard_open
            || self.palette_open
            || self.shell_preferences.settings_open()
            || self.plugins.confirmation_open()
    }

    /// Why a command cannot run without a click on it. Behind a dialog only
    /// commands that stop something run.
    fn command_refusal(&self, id: CommandId) -> Option<&'static str> {
        if (self.dialog_open() || self.workspace_exit_pending) && !keymap::stops(id) {
            return Some("Close the open dialog first.");
        }
        self.command_availability(id)
    }

    fn macro_note(&mut self, severity: write_console::Severity, text: String) {
        self.write_console.console.push(severity, "Macro", text);
    }

    fn start_macro(&mut self, item: &macros::Macro) {
        let name = item.name.clone();
        match macros::Running::start(item, Instant::now()) {
            Ok(running) => {
                let steps = running.progress().1;
                self.running_macro = Some(running);
                let text = format!("{name}: started, {steps} steps");
                self.macro_note(write_console::Severity::Info, text);
            }
            Err(error) => {
                let text = format!("{name}: {error}");
                self.layout_message = Some(text.clone());
                self.macro_note(write_console::Severity::Error, text);
            }
        }
    }

    fn stop_macro(&mut self, reason: &str) {
        if let Some(running) = self.running_macro.take() {
            let (step, count) = running.progress();
            let text = format!(
                "{}: ended at step {step} of {count}, {reason}",
                running.name()
            );
            self.macro_note(write_console::Severity::Warning, text);
        }
    }

    /// Whether a start or stop would change nothing.
    fn command_reached(&self, id: CommandId) -> bool {
        let measuring = self.capture.as_ref().is_some_and(|c| !c.is_stopping());
        let recording = matches!(
            self.recording.recording_view().phase,
            recording_controller::RecordingPhaseView::Starting
                | recording_controller::RecordingPhaseView::Recording
        );
        match id {
            CommandId::StartCapture => measuring,
            CommandId::StopCapture | CommandId::StopAllTransmit => !measuring,
            CommandId::StartRecording => recording,
            CommandId::StopRecording => !recording,
            CommandId::Page(number) => {
                let pages = self.project_pages.as_ref();
                pages.is_some_and(|pages| pages.shown_page_number() == Some(number))
            }
            _ => false,
        }
    }

    /// Runs at most one step of the macro per frame, through the same checks as
    /// a shortcut.
    fn advance_macro(&mut self, ctx: &egui::Context) {
        // Taken out: a stop command of the macro itself does not end it.
        let Some(mut running) = self.running_macro.take() else {
            return;
        };
        let (step, count) = running.progress();
        let next = running.next(Instant::now(), |id| {
            if self.command_reached(id) {
                macros::Readiness::Reached
            } else {
                match self.command_refusal(id) {
                    None => macros::Readiness::Ready,
                    Some(reason) => macros::Readiness::Unavailable(reason),
                }
            }
        });
        let at = format!("{}: step {step} of {count}", running.name());
        let label = |id: CommandId| {
            let command = COMMANDS.iter().find(|command| command.id == id);
            command.map_or("", |command| command.label)
        };
        match next {
            macros::Next::Run(id) => {
                self.macro_note(
                    write_console::Severity::Info,
                    format!("{at}, {}", label(id)),
                );
                self.execute_command(id);
                ctx.request_repaint();
            }
            macros::Next::Skip(id) => {
                let text = format!("{at}, {} was not needed", label(id));
                self.macro_note(write_console::Severity::Info, text);
                ctx.request_repaint();
            }
            macros::Next::Wait(time) => ctx.request_repaint_after(time),
            macros::Next::Finished => {
                let text = format!("{}: finished", running.name());
                self.macro_note(write_console::Severity::Info, text);
                return;
            }
            macros::Next::Failed(reason) => {
                let text = format!("{at} {reason}");
                self.layout_message = Some(text.clone());
                self.macro_note(write_console::Severity::Error, text);
                return;
            }
        }
        self.running_macro = Some(running);
    }

    /// Runs the command whose key was pressed in any window. Behind a dialog
    /// only commands that stop something run. A key without effect says why.
    fn command_shortcuts(&mut self, ctx: &egui::Context) {
        let Some(id) = keymap::take(ctx) else {
            return;
        };
        match self.command_refusal(id) {
            None => self.execute_command(id),
            // The start page has no line for messages.
            Some(_) if self.project_first && self.project.open_project().is_none() => {}
            Some(reason) => self.layout_message = Some(reason.to_owned()),
        }
    }

    /// Launcher status: project operation state and the active appearance profile.
    fn launcher_status(&self, ui: &mut egui::Ui) {
        if self.project.is_loading() {
            ui.spinner();
            ui.label("Opening project…");
        } else {
            ui.label("Ready");
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.weak(Self::theme_density_label(ui));
        });
    }

    /// Invoke an existing checked command with the shared accessible vector icon.
    fn toolbar_command(
        &mut self,
        ui: &mut egui::Ui,
        id: CommandId,
        icon: ToolbarIcon,
        label: &str,
    ) {
        let unavailable = self.command_availability(id);
        let tooltip = command_tooltip(ui.ctx(), id, label);
        let response = toolbar_icon(ui, icon, label, &tooltip, None, unavailable.is_none());
        if let Some(reason) = unavailable {
            response.on_disabled_hover_text(reason);
        } else if response.clicked() {
            self.execute_command(id);
        }
    }

    /// Invoke an existing checked command as an icon plus visible text label.
    /// The accessible name stays `name`; state is carried by the label text.
    /// `action` is the toolbar entry (command, icon, accessible name).
    fn toolbar_labeled_command(
        &mut self,
        ui: &mut egui::Ui,
        (id, icon, name): (CommandId, ToolbarIcon, &str),
        label: &str,
        reserve: &[&str],
        accent: Option<toolbar_icons::ToolbarAccent>,
    ) {
        let unavailable = self.command_availability(id);
        let response = toolbar_icons::toolbar_labeled(
            ui,
            icon,
            label,
            reserve,
            None,
            name,
            &command_tooltip(ui.ctx(), id, name),
            accent,
            unavailable.is_none(),
        );
        if let Some(reason) = unavailable {
            response.on_disabled_hover_text(reason);
        } else if response.clicked() {
            self.execute_command(id);
        }
    }

    /// Edit only local visibility and ordering, never project or measurement state.
    fn toolbar_settings(&mut self, ui: &mut egui::Ui) {
        let groups = &mut self.shell_preferences.value.groups;
        let mut move_group = None;
        for (index, item) in groups.iter_mut().enumerate() {
            ui.push_id(item.group.index(), |ui| {
                ui.horizontal(|ui| {
                    ds::checkbox(ui, &mut item.visible, item.group.label());
                    if ds::button(ui, ButtonKind::Quiet, "Earlier", index > 0).clicked() {
                        move_group = Some((index, index - 1));
                    }
                    if ds::button(ui, ButtonKind::Quiet, "Later", index < 2).clicked() {
                        move_group = Some((index, index + 1));
                    }
                });
            });
        }
        if let Some((from, to)) = move_group {
            groups.swap(from, to);
        }
        if ds::button(ui, ButtonKind::Quiet, "Reset toolbar groups", true).clicked() {
            *groups = shell_preferences::Preferences::default().groups;
        }
    }

    /// The overflow and the visible toolbar share the same command paths.
    fn render_toolbar_group(
        &mut self,
        ui: &mut egui::Ui,
        group: ToolbarGroup,
        capture_running: bool,
        recorder_budget: Option<canexus_core::ingest::BatchBudget>,
        project_dirty: bool,
        overflow: bool,
    ) {
        let actions: &[(CommandId, ToolbarIcon, &str)] = match group {
            ToolbarGroup::Project => &[
                (
                    CommandId::NewProject,
                    ToolbarIcon::NewProject,
                    "New project",
                ),
                (
                    CommandId::OpenProject,
                    ToolbarIcon::OpenProject,
                    "Open project",
                ),
                (CommandId::SaveLayout, ToolbarIcon::Save, "Save Project"),
            ],
            ToolbarGroup::Measurement => &[
                (CommandId::StartCapture, ToolbarIcon::Start, "Start"),
                (CommandId::StopCapture, ToolbarIcon::Stop, "Stop"),
                (
                    CommandId::DiscardMeasurement,
                    ToolbarIcon::Delete,
                    DISCARD_LABEL,
                ),
            ],
            ToolbarGroup::Recording => {
                self.recording
                    .capture_controls(ui, capture_running, recorder_budget);
                return;
            }
        };
        for &(id, icon, label) in actions {
            if overflow {
                self.menu_command(ui, id, label);
            } else if id == CommandId::SaveLayout {
                self.toolbar_labeled_command(
                    ui,
                    (id, icon, label),
                    toolbar_save_label(project_dirty),
                    &[TOOLBAR_SAVE_DIRTY_LABEL],
                    None,
                );
            } else if id == CommandId::StartCapture {
                let accent = capture_running.then(|| toolbar_icons::ToolbarAccent {
                    color: design_system::success_color(ui.visuals()),
                });
                self.toolbar_labeled_command(
                    ui,
                    (id, icon, label),
                    toolbar_start_label(capture_running),
                    &[TOOLBAR_RUNNING_LABEL],
                    accent,
                );
            } else if matches!(id, CommandId::StopCapture | CommandId::DiscardMeasurement) {
                // Stop is a safety-relevant action and Discard deletes data:
                // label both like Start.
                self.toolbar_labeled_command(ui, (id, icon, label), label, &[], None);
            } else {
                self.toolbar_command(ui, id, icon, label);
            }
        }
    }

    /// Group whole actions and reserve room for the palette and overflow at narrow widths.
    fn project_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        capture_running: bool,
        recorder_budget: Option<canexus_core::ingest::BatchBudget>,
    ) {
        let metrics = design_system::current_density(ui.ctx()).metrics();
        let gap = ui.spacing().item_spacing.x;
        let button = metrics.control + gap;
        let color = ui.visuals().text_color();
        let text_width = ui.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap(
                    "Stop recording".into(),
                    design_system::TypographyRole::LabelMd.font(),
                    color,
                )
                .size()
                .x
        });
        let recording_width = text_width + 2.0 * ui.spacing().button_padding.x + 2.0 * gap;
        let save_width = toolbar_icons::labeled_width(ui, TOOLBAR_SAVE_DIRTY_LABEL, None);
        let start_width = toolbar_icons::labeled_width(ui, TOOLBAR_RUNNING_LABEL, None);
        let stop_width = toolbar_icons::labeled_width(ui, "Stop", None);
        let discard_width = toolbar_icons::labeled_width(ui, DISCARD_LABEL, None);
        let palette_width = toolbar_icons::labeled_width(ui, "Command Palette…", Some("Ctrl+K"));
        let widths = [
            2.0 * button + save_width + 3.0 * gap,
            stop_width + start_width + discard_width + 3.0 * gap,
            recording_width,
        ];
        // Reserve the palette entry and the overflow menu on the right.
        let available = ui.available_width() - palette_width - 3.0 * button;
        let project_dirty = self.project_workspace_dirty();
        self.update_window_title(ui.ctx(), project_dirty);
        let (visible, overflow) = self.shell_preferences.value.partition(available, widths);
        for group in visible {
            ui.push_id(group.index(), |ui| {
                ds::toolbar_group(ui, |ui| {
                    self.render_toolbar_group(
                        ui,
                        group,
                        capture_running,
                        recorder_budget.clone(),
                        project_dirty,
                        false,
                    );
                });
            });
            ui.separator();
        }
        let restore_focus = std::mem::take(&mut self.dock_focus_pending);
        if restore_focus {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        // Right-aligned; the palette is created first so keyboard order is unchanged.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let response = toolbar_icons::toolbar_labeled(
                ui,
                ToolbarIcon::Search,
                "Command Palette…",
                &[],
                Some("Ctrl+K"),
                "Commands (Ctrl+K)",
                "Open the command palette",
                None,
                true,
            );
            if restore_focus {
                response.request_focus();
            }
            if response.clicked() {
                response.request_focus();
                if self.palette_open {
                    self.close_command_palette(ui.ctx());
                } else {
                    request_command_palette(
                        &mut self.palette_open,
                        &mut self.palette_focus_pending,
                        &mut self.palette_return_focus,
                        Some(response.id),
                    );
                }
            }
            self.toolbar_more_menu(
                ui,
                overflow,
                capture_running,
                recorder_budget,
                project_dirty,
            );
        });
    }

    /// Names the open project and unsaved changes in the native title bar.
    fn update_window_title(&mut self, ctx: &egui::Context, dirty: bool) {
        let name = self
            .project
            .open_project()
            .map(|project| project.definition.name.as_str());
        let title = window_title(name, dirty);
        if self.window_title != title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }

    /// Overflow menu for toolbar groups that do not fit, plus local group settings.
    fn toolbar_more_menu(
        &mut self,
        ui: &mut egui::Ui,
        overflow: Vec<ToolbarGroup>,
        capture_running: bool,
        recorder_budget: Option<canexus_core::ingest::BatchBudget>,
        project_dirty: bool,
    ) {
        // Only with something in it: the settings hold the group choice as well.
        if overflow.is_empty() {
            return;
        }
        ds::icon_menu(ui, ToolbarIcon::More, "More", |ui| {
            for group in overflow {
                ui.strong(group.label());
                self.render_toolbar_group(
                    ui,
                    group,
                    capture_running,
                    recorder_budget.clone(),
                    project_dirty,
                    true,
                );
                ui.separator();
            }
            ds::menu(ui, "Toolbar groups", |ui| self.toolbar_settings(ui));
        });
    }

    /// The frame source is an explicit next-measurement configuration choice.
    ///
    /// Inside a menu the choices are inline items: egui keeps one open popup
    /// per viewport, so a ComboBox there would close the menu on open.
    fn source_control(&mut self, ui: &mut egui::Ui, in_menu: bool) {
        let selectable = self.capture.is_none();
        let before = self.source_choice;
        ui.add_enabled_ui(selectable, |ui| {
            if in_menu {
                ui.weak("Frame source of the next capture");
                for (choice, label) in SourceChoice::ALL {
                    ui.selectable_value(&mut self.source_choice, choice, label);
                }
                return;
            }
            egui::ComboBox::from_id_salt("capture-source")
                .selected_text(self.source_choice.label())
                .show_ui(ui, |ui| {
                    for (choice, label) in SourceChoice::ALL {
                        ui.selectable_value(&mut self.source_choice, choice, label);
                    }
                })
                .response
                .on_hover_text("Frame source of the next capture");
        });
        self.source_changed(before);
    }

    /// Shared effects of a source selection in the toolbar, menu or setup.
    fn source_changed(&mut self, before: SourceChoice) {
        if before != self.source_choice {
            self.hardware.clear_project_modes();
            if self.source_choice == SourceChoice::Vector {
                self.set_setup_section(Some(SetupSection::Device));
                if self.hardware.is_idle() {
                    self.hardware.start_discovery();
                }
            }
        }
    }

    fn theme_menu(&mut self, ui: &mut egui::Ui) {
        let mut theme = ui.options(|options| options.theme_preference);
        ui.menu_button(
            match theme {
                egui::ThemePreference::System => "Theme: System",
                egui::ThemePreference::Dark => "Theme: Dark",
                egui::ThemePreference::Light => "Theme: Light",
            },
            |ui| {
                for (value, label) in [
                    (egui::ThemePreference::System, "System theme"),
                    (egui::ThemePreference::Dark, "Dark theme"),
                    (egui::ThemePreference::Light, "Light theme"),
                ] {
                    if ui.selectable_value(&mut theme, value, label).clicked() {
                        ui.close();
                    }
                }
            },
        );
        ui.ctx().set_theme(theme);
        if self.project_first {
            self.shell_preferences.remember_appearance(ui.ctx());
        }
    }

    /// Keep critical acquisition loss and diagnostic access outside the scrolling detail strip.
    fn shell_diagnostics(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        let error = self.error.as_deref().or(snapshot.error.as_deref());
        let project_error = self.project.error();
        let spill_error = self.spill_pager.error();
        let resource_error = self.resource_manager.as_ref().err();
        let shell_error = self.shell_preferences.error();
        let has_error = error.is_some()
            || project_error.is_some()
            || spill_error.is_some()
            || resource_error.is_some()
            || shell_error.is_some();
        let label = if has_error {
            "Diagnostics: error"
        } else {
            "Diagnostics"
        };
        let icon = if has_error {
            ToolbarIcon::Error
        } else {
            ToolbarIcon::Pulse
        };
        let mut open_developer = false;
        ds::icon_menu(ui, icon, label, |ui| {
            if ui.button("System Diagnostics…").clicked() {
                open_developer = true;
                ui.close();
            }
            ui.label("Current application diagnostics");
            if let Some(error) = self.error.as_deref() {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            if let Some(error) = snapshot.error.as_deref() {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            if let Some(error) = project_error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            if let Some(error) = spill_error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            if let Some(error) = resource_error {
                ds::status(ui, StatusKind::Error, error);
            }
            if let Some(error) = shell_error {
                ds::status(ui, StatusKind::Error, error);
            }
            if let Some(message) = &self.layout_message {
                ui.label(message);
            }
            if let Some(message) = self.project.workspace_message() {
                ds::status(ui, self.project.workspace_message_kind(), message);
            }
            if self.source_choice == SourceChoice::Vector && self.capture.is_none() {
                if let Err(reason) = self.hardware_request() {
                    ui.colored_label(ui.visuals().warn_fg_color, reason);
                }
            }
            ui.label(self.managed_ram_text());
            ui.label(format!(
                "Trace evicted {} (history retention, not acquisition loss)",
                snapshot.evicted
            ));
            if let Some(pressure) = snapshot.pressure {
                capture_pressure_status(ui, pressure);
            }
            if let Some(spill) = &snapshot.spill {
                ui.label(spill_ui::health_text(&spill.stats()));
            }
            if snapshot.waiting_for_release {
                ui.label("Waiting for previous capture memory release");
            }
        });
        if open_developer {
            self.execute_command(CommandId::SystemDiagnostics);
        }
    }

    /// System diagnostics are read-only and use already published snapshots.
    fn developer_diagnostics_window(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        if !self.developer_diagnostics_open {
            return;
        }
        let recording = self.recording.recording_view();
        let hardware = self
            .capture
            .as_ref()
            .map(Capture::hardware_statuses)
            .unwrap_or_default();
        let mut open = self.developer_diagnostics_open;
        egui::Window::new("System Diagnostics")
            .id(egui::Id::unique("developer-diagnostics"))
            .open(&mut open)
            .default_width(660.0)
            .default_height(560.0)
            .vscroll(true)
            .show(ctx, |ui| {
                system_diagnostics::show(
                    ui,
                    &system_diagnostics::View {
                        snapshot,
                        channels: self.replay_stats.as_ref().unwrap_or(&self.bus_stats),
                        hardware: &hardware,
                        recording: &recording,
                        offline: self.recording.is_offline_open(),
                        managed_ram: self.managed_ram_text(),
                    },
                );
            });
        self.developer_diagnostics_open = open;
    }

    /// Theme and density label shared by the launcher and the application status bar.
    fn theme_density_label(ui: &egui::Ui) -> String {
        let density = match design_system::current_density(ui.ctx()) {
            design_system::Density::Compact => "Compact",
            design_system::Density::Comfortable => "Comfortable",
        };
        let theme = match ui.ctx().theme() {
            egui::Theme::Dark => "Dark",
            egui::Theme::Light => "Light",
        };
        format!("{theme} · {density}")
    }

    /// Project-first status bar: measurement state and counters at the left,
    /// theme/density and diagnostics in a fixed-width right group.
    fn application_status_bar(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        /// Width reserved for the right group so the left strip never overlaps it.
        const RIGHT_WIDTH: f32 = 200.0;
        let full = ui.available_rect_before_wrap();
        let split = (full.right() - RIGHT_WIDTH).max(full.left());
        let left = egui::Rect::from_min_max(full.min, egui::pos2(split, full.max.y));
        let right = egui::Rect::from_min_max(egui::pos2(split, full.min.y), full.max);
        let used = ui
            .scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
                self.measurement_status(ui, snapshot);
            })
            .response
            .rect;
        let height = used.height().max(ui.spacing().interact_size.y);
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_size(
                    right.min,
                    egui::vec2(right.width(), height),
                ))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
            |ui| {
                ui.weak(Self::theme_density_label(ui));
                ui.separator();
                self.shell_diagnostics(ui, snapshot);
            },
        );
    }

    /// Managed RAM summary for the project-first tooltip and Diagnostics menu.
    fn managed_ram_text(&self) -> String {
        match &self.resource_manager {
            Ok(manager) => format!(
                "Managed RAM {:.1}/{:.1} MiB",
                manager.usage().live_bytes() as f64 / (1024.0 * 1024.0),
                manager.profile().total_bytes() as f64 / (1024.0 * 1024.0),
            ),
            Err(error) => error.to_string(),
        }
    }

    /// Opens the "+ Signal" picker a plot or value display asked for and
    /// draws the open one.
    fn signal_picker_window(&mut self, ctx: &egui::Context) {
        if let Some(target) = self.signals.take_picker_request() {
            self.signal_picker = Some(signal_picker::SignalPicker::new(
                target,
                &self.signals,
                &self.project,
            ));
        }
        if let Some(picker) = &mut self.signal_picker {
            if !picker.show(ctx, &mut self.signals, &self.project) {
                self.signal_picker = None;
            }
        }
        // Later, so that Escape closes the picker first.
        self.signals.show_computed_editor(ctx);
    }

    /// Keeps the PDO signals of all device descriptions assigned in the
    /// project available to plots and value displays. Decoding is passive.
    fn update_canopen_sources(&mut self) {
        let mut reimported = self.canopen.take_reimported();
        let mut project = None;
        let mut bindings = Vec::new();
        if let Some(pages) = &mut self.project_pages {
            for page in &mut pages.detached {
                reimported |= page.canopen.take_reimported();
            }
            bindings = pages.canopen_device_bindings(self.canopen.device_bindings());
            project = Some(pages.directory());
        }
        if reimported {
            self.canopen_sources.refresh();
        }
        if let Some(loaded) = self.canopen_sources.update(project, bindings) {
            self.signals.set_frame_sources(loaded.sources, loaded.notes);
        }
    }

    /// Starts, retries and stops ECU DAQ for the signals shown in the
    /// project's plots and value displays, and shows its confirmation.
    fn update_ecu_measurements(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        // Signals added from the Symbol Explorer last frame land in their
        // plot or value display; then publish this frame's destinations.
        for (panel, bindings) in project_pages::take_graphics_additions() {
            if let Err(error) = self.signals.add_project_bindings(panel, &bindings) {
                self.layout_message = Some(format!("Signals not added: {error}"));
            }
        }
        for (panel, key) in project_pages::take_signal_removals() {
            if let Err(error) = self.signals.remove_project_signal(panel, &key) {
                self.layout_message = Some(format!("Signal not removed: {error}"));
            }
        }
        // Shown signals follow a changed XCP route of their ECU.
        let routes = project_pages::Routes::load(&self.project, ctx);
        self.signals.follow_routes(routes.ecus());
        project_pages::measurement_lists::update(&self.project);
        // The Trace names the XCP frames of these ECUs.
        for trace in [&mut self.trace, &mut self.comparison_trace]
            .into_iter()
            .chain(
                self.extra_traces
                    .values_mut()
                    .map(extra_trace::ExtraTrace::trace_mut),
            )
        {
            trace.controls.set_xcp_names(routes.names());
        }
        let targets: Vec<_> = self
            .project_pages
            .as_ref()
            .map(|pages| pages.graphics_panels().collect())
            .unwrap_or_default();
        // Every page counts, not only the visible one: open views give their
        // live signals, all other plots and value displays their saved ones.
        let live = self.signals.project_graphics_preferences();
        let panels: Vec<Panel> = live.iter().map(|(panel, _)| *panel).collect();
        let mut places = Vec::new();
        for (panel, preferences) in &live {
            let signals = self.signals.measured_signals(preferences);
            let target = targets.iter().find(|(target, ..)| target == panel);
            let place = project_pages::SignalPlace {
                title: target.map_or_else(String::new, |(_, title, _)| title.clone()),
                page: None,
                panel: target.map(|_| *panel),
                by: match target {
                    Some((.., signals::DisplayKind::Calibration)) => {
                        project_pages::MeasuredBy::Function
                    }
                    _ => project_pages::MeasuredBy::Display,
                },
            };
            places.push((place, signals));
        }
        if let Some(pages) = &self.project_pages {
            for (place, preferences) in pages.displays_outside(&panels) {
                let signals = self.signals.measured_signals(&preferences);
                places.push((place, signals));
            }
        }
        // A trigger that is on needs its signals also without a display.
        for (name, keys) in self.trigger.measured() {
            let signals = self.signals.measured_sources(&keys);
            if signals.is_empty() {
                continue;
            }
            let place = project_pages::SignalPlace {
                title: format!("Trigger {name}"),
                page: None,
                panel: None,
                by: project_pages::MeasuredBy::Function,
            };
            places.push((place, signals));
        }
        // Inputs of operating points are measured like shown signals.
        let inputs = self
            .project_pages
            .as_ref()
            .map(|pages| pages.xcp_array_inputs(&routes))
            .unwrap_or_default();
        for input in &inputs {
            places.push((input.place.clone(), vec![input.key.clone()]));
        }
        self.signals.show_inputs(
            inputs
                .iter()
                .filter_map(|input| Some((input.panel?, input.key.clone())))
                .collect(),
        );
        project_pages::set_input_values(inputs.into_iter().filter_map(|input| {
            let value = self.signals.input_value(&input.key)?;
            Some((input, value))
        }));
        places.extend(project_pages::measurement_lists::active(routes.ecus()));
        // The Symbol Explorer offers the destinations and lists the signals.
        project_pages::set_graphics_targets(targets);
        let signals = project_pages::set_measured_signals(places);
        let running = self
            .capture
            .as_ref()
            .filter(|capture| !capture.is_stopping());
        let tx = running.map(Capture::tx);
        project_pages::from_a2l::apply(&self.project, ctx);
        project_pages::conversion_dialog::show(ctx, &self.project);
        project_pages::limits::apply(&mut self.project);
        project_pages::parameter_sets::apply(&mut self.project);
        project_pages::measurement_lists::dialogs(ctx);
        self.project.conflict_dialog(ctx);
        project_pages::measurement_lists::apply(&mut self.project);
        self.ecu_measure.update(
            ctx,
            project_pages::MeasureInputs {
                project: &self.project,
                signals,
                blocks: self
                    .project_pages
                    .as_ref()
                    .map(|pages| pages.xcp_arrays())
                    .unwrap_or_default(),
                tx: tx.as_ref(),
                generation: if tx.is_some() { snapshot.epoch } else { 0 },
            },
        );
        let requested = self
            .ecu_measure
            .take_request()
            .map(|project_pages::MeasureRequest::Setup(ecu)| ecu)
            .or_else(project_pages::take_setup_request);
        if let Some(ecu) = requested {
            self.ecu_setup.select(ecu);
            self.set_setup_section(Some(SetupSection::Ecus));
        }
        let diagnostics = self
            .project_pages
            .as_mut()
            .and_then(project_pages::ProjectPages::take_j1939_diagnostics);
        if let Some((source, open)) = diagnostics {
            self.apply_page_action(project_pages::PageAction::J1939Diagnostics(source, open));
        }
    }

    /// Render the existing runtime snapshot and service state without wrapping the dock area.
    fn measurement_status(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        // Without room for everything, details that Bus Statistics and the
        // tooltips have as well give way, so that the project stays readable.
        let narrow = self.project_first && ui.available_width() < STATUS_FULL_WIDTH;
        let project_dirty = self.project.changed_on_disk() && self.project_workspace_dirty();
        // Measurement counters must not wrap and move every docked panel.
        stable_status_strip(ui, "measurement-status", |ui| {
            if self.project_first {
                // Separate state, counters, project and messages visibly (REQ-UX-024).
                let gap = if narrow { 8.0 } else { 16.0 };
                ui.spacing_mut().item_spacing.x = ui.spacing().item_spacing.x.max(gap);
            }
            let state = match &self.capture {
                Some(capture) if capture.is_stopping() => "Stopping",
                Some(_) => "Capturing",
                None => "Stopped",
            };
            if self.project_first {
                // Icon plus colour plus text for the measurement state.
                let (kind, icon) = match state {
                    "Capturing" => (StatusKind::Success, ToolbarIcon::Record),
                    "Stopping" => (StatusKind::Warning, ToolbarIcon::Warning),
                    _ => (StatusKind::Neutral, ToolbarIcon::Stop),
                };
                ds::status_with_icon(ui, kind, icon, state);
            } else {
                match state {
                    "Capturing" => {
                        ui.colored_label(
                            design_system::legacy_host::success_color(ui.visuals()),
                            state,
                        );
                    }
                    "Stopping" => {
                        ui.colored_label(ui.visuals().warn_fg_color, state);
                    }
                    _ => {
                        ui.strong(state);
                    }
                }
            }
            if snapshot.waiting_for_release {
                ui.label("Waiting for previous capture memory release");
            }
            if let Some(cap) = capture::retention_test_cap_label() {
                // A stray test variable must never silently shrink retention.
                ui.label(cap);
            }
            let loss = snapshot.rejected != 0 || snapshot.receiver_loss != 0;
            if self.project_first {
                // Essential facts only; engineering details live in the tooltip and Diagnostics.
                if let Some((_, elapsed)) = self.measurement_time {
                    let time = elapsed_text(elapsed);
                    ui.monospace(&time)
                        .on_hover_text("Time since the start of the measurement")
                        .widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::Label,
                                true,
                                format!("Measurement time {time}"),
                            )
                        });
                }
                let counter_response = counter_slot(ui, essential_counters_job(ui, snapshot));
                // The spoken text always has both loss counters.
                counter_response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Label,
                        true,
                        essential_counters_text(snapshot),
                    )
                });
                if loss {
                    // Non-color cue for observable acquisition loss (REQ-UX-024).
                    ds::status_with_icon(
                        ui,
                        StatusKind::Warning,
                        ToolbarIcon::Warning,
                        "Loss detected",
                    );
                }
                if snapshot.evicted != 0 {
                    // Eviction is retention, not acquisition loss, but must stay observable.
                    ui.strong(format!("Trace evicted {}", snapshot.evicted));
                }
                let managed = self.managed_ram_text();
                let area = ui.interact(
                    counter_response.rect,
                    counter_response.id.with("open-bus-statistics"),
                    egui::Sense::click(),
                );
                let loads = if narrow && self.capture.is_some() {
                    format!("{}\n", channel_loads_text(&self.bus_stats.channels))
                } else {
                    String::new()
                };
                area.clone().on_hover_text(format!(
                    "{loads}{}\n{managed}\nClick to open Bus Statistics.",
                    secondary_details_text(snapshot)
                ));
                if area.clicked() {
                    self.execute_command(CommandId::ShowBusStatistics);
                }
                if self.capture.is_some() && !narrow {
                    channel_loads(ui, &self.bus_stats.channels);
                }
            } else {
                let counters = format!(
                    "Accepted {}   RAM rejected {}   Queue lost {}   Trace evicted {}",
                    snapshot.accepted, snapshot.rejected, snapshot.receiver_loss, snapshot.evicted
                );
                let counter_response = if loss {
                    ui.colored_label(ui.visuals().warn_fg_color, counters)
                } else {
                    ui.label(counters)
                };
                counter_response.on_hover_text(
                    "RAM rejection and queue loss are acquisition losses. Trace eviction is history retention.",
                );
            }
            self.recording.status(ui);
            if let Some(running) = &self.running_macro {
                let (step, count) = running.progress();
                let text = format!("{} · step {step} of {count}", running.name());
                ds::status(ui, StatusKind::Info, &text);
                if ds::stop_button(ui, "Stop macro", true, true).clicked() {
                    self.execute_command(CommandId::StopMacro);
                }
            }
            if self.frozen[0].is_some() {
                ui.label("View frozen");
            }
            if self.frozen[1].is_some() {
                ui.label("Comparison view frozen");
            }
            // Before the hardware lines: several channels fill the whole strip.
            {
                let tx = self.capture.as_ref().map(Capture::tx);
                let generation = if tx.is_some() { snapshot.epoch } else { 0 };
                self.ecu_measure.status(ui, tx.as_ref(), generation);
            }
            // Hardware status shares the non-wrapping measurement line.
            for status in self
                .capture
                .as_ref()
                .map(Capture::hardware_statuses)
                .unwrap_or_default()
            {
                let line = status.line();
                if status.health.tx_armed {
                    ui.colored_label(ui.visuals().warn_fg_color, line);
                } else {
                    ui.label(line);
                }
            }
            match &self.resource_manager {
                Ok(_) if self.project_first => {}
                Ok(manager) => {
                    let usage = manager.usage();
                    ui.label(format!(
                        "Managed RAM {:.1}/{:.1} MiB",
                        usage.live_bytes() as f64 / (1024.0 * 1024.0),
                        manager.profile().total_bytes() as f64 / (1024.0 * 1024.0),
                    ))
                    .on_hover_text("Set CANEXUS_RAM_MIB before launching to override the profile.");
                }
                Err(error) => {
                    ui.label(error);
                }
            }
            let (held, peak) =
                snapshot
                    .query
                    .iter()
                    .flatten()
                    .fold((0, 0), |(held, peak), query| {
                        (
                            held + query.state.memory_bytes,
                            peak + query.state.peak_bytes,
                        )
                    });
            if held > 0 && !self.project_first {
                const MIB: f64 = 1024.0 * 1024.0;
                ui.label(format!(
                    "Search index {:.1} MiB (scan peak {:.1})",
                    held as f64 / MIB,
                    peak as f64 / MIB
                ))
                .on_hover_text(
                    "Whole-history Trace search results of both views. Held outside the managed RAM budget.",
                );
            }
            if let Some(pressure) = snapshot.pressure.filter(|_| !self.project_first) {
                capture_pressure_status(ui, pressure);
            }
            if let Some(spill) = &snapshot.spill {
                ui.label(spill_ui::health_text(&spill.stats()));
            }
            if let Some(error) = self.spill_pager.error() {
                ui.label(error);
            }
            let locked = if self.project_locked() {
                Some("Stop measurement and recording, and close replay, before reloading.")
            } else if project_dirty {
                Some(
                    "Save or discard your changes before reloading. Saving keeps both when the \
                     changed files and your changes set different things.",
                )
            } else if self.project.workspace_busy() || self.project.navigation_busy() {
                Some("Wait for the current project operation.")
            } else {
                None
            };
            if self
                .project
                .status(ui, self.signals.project_dbc_count(), narrow, locked)
            {
                self.project.request_reload();
            }
            self.spill.status(ui, self.recording.directory());
            if self.project_first {
                if let Some(message) = &self.layout_message {
                    ui.label(message);
                }
                if let Some(message) = self.project.workspace_message() {
                    ds::status(ui, self.project.workspace_message_kind(), message);
                }
            }
        });
        if !self.project_first {
            if let Some(error) = self.error.as_ref().or(snapshot.error.as_ref()) {
                ui.label(error);
            }
        }
    }

    fn about_dialog(&mut self, ctx: &egui::Context) {
        if !self.about_open {
            return;
        }
        let focus = std::mem::take(&mut self.about_focus_pending);
        let response = egui::Modal::new(egui::Id::unique("about-canexus-studio")).show(ctx, |ui| {
            ui.set_min_width(360.0);
            ui.heading("About CANexus Studio");
            ui.label("CAN / CAN FD measurement and analysis");
            ui.separator();
            ui.strong(format!("Version: {}", build_identity::VERSION));
            ui.label(format!("Build channel: {}", build_identity::CHANNEL));
            ui.label(format!("Git commit: {}", build_identity::COMMIT));
            ui.label(format!(
                "Platform: {} / {}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ));
            ui.label(format!("License: {}", env!("CARGO_PKG_LICENSE")));
            ui.hyperlink_to(
                "Project repository",
                "https://github.com/JannisRln/CANexus-Studio",
            );
            ui.separator();
            ui.horizontal(|ui| {
                if ui
                    .add(icon_button(ToolbarIcon::Copy, "Copy build information"))
                    .clicked()
                {
                    ui.ctx().copy_text(build_identity::details());
                }
                let close = ui.add(icon_button(ToolbarIcon::Close, "Close About"));
                if focus {
                    close.request_focus();
                }
                close.clicked()
            })
            .inner
        });
        if response.inner || response.should_close() {
            self.about_open = false;
            self.about_restore_focus = true;
            ctx.request_repaint();
        }
    }

    fn current_workspace_views(&self) -> project_pages::Views {
        project_pages::Views {
            primary: project_pages::TraceView::from_trace(&self.trace),
            comparison: project_pages::TraceView::from_trace(&self.comparison_trace),
            extras: self
                .extra_traces
                .iter()
                .filter(|(panel, _)| {
                    self.project_pages.as_ref().map_or_else(
                        || self.layout.contains(panel),
                        |pages| pages.contains_visible_panel(&self.layout, **panel),
                    )
                })
                .map(|(panel, trace)| (*panel, trace.settings()))
                .collect(),
            plot: self.signals.plot_preferences(),
            graphics: self.signals.project_graphics_preferences(),
            canopen: self.canopen.view_preferences(),
        }
    }

    fn install_workspace_page(
        &mut self,
        layout: Layout<Panel>,
        views: project_pages::Views,
        preserve_runtime: bool,
    ) {
        self.layout = layout;
        if !preserve_runtime {
            self.native_monitors = native_monitors::MonitorTracker::default();
        }
        views.primary.restore(&mut self.trace, false);
        views.comparison.restore(&mut self.comparison_trace, true);
        if !preserve_runtime {
            self.extra_traces.clear();
            self.inspector_states.clear();
            self.inspector_source = Panel::Trace;
        }
        let pages = self.project_pages.as_ref();
        self.inspector_states.retain(|panel, _| {
            pages.map_or(*panel == Panel::Inspector, |pages| {
                pages.contains_dynamic_panel(*panel)
            })
        });
        self.extra_traces.retain(|panel, trace| {
            let exists = pages.is_some_and(|pages| pages.contains_dynamic_panel(*panel));
            if exists
                && !pages.is_some_and(|pages| pages.contains_visible_panel(&self.layout, *panel))
            {
                trace.deactivate();
            }
            exists
        });
        for (panel, view) in views.extras {
            // A view that was reset or merged replaces the settings shown.
            self.extra_traces
                .retain(|other, trace| *other != panel || trace.settings() == view);
            self.extra_traces.entry(panel).or_insert_with(|| {
                extra_trace::ExtraTrace::new(view, Rc::clone(&self.trace.bookmarks))
            });
        }
        if let Some(pages) = pages {
            let active = pages
                .graphics_panels()
                .filter(|(panel, _, _)| pages.contains_visible_panel(&self.layout, *panel))
                .collect();
            self.signals.install_project_graphics(
                views.graphics,
                active,
                |panel| pages.contains_dynamic_panel(panel),
                preserve_runtime,
            );
        } else {
            self.signals.leave_project_graphics();
            self.signals.restore_plot_preferences(views.plot);
        }
        self.canopen.restore_view_preferences(views.canopen);
        self.frozen = [None, None];
        self.refresh_project_trace_source();
        self.pending_plot_jump = None;
        self.spill_pager.invalidate();
    }

    fn install_open_project_workspace(&mut self) {
        let file = self
            .project
            .open_project()
            .map(|project| project.instance.project_file().to_path_buf());
        if self.project_first && self.active_project_file != file {
            self.output = Arc::new(Mutex::new(Snapshot::default()));
            self.page_requests = Arc::new(Mutex::new(PageRequests::default()));
            self.spill_pager.invalidate();
            self.trace.query.reset();
            self.comparison_trace.query.reset();
            self.reset_session_view();
            self.signals.reset_session();
            self.trace.bookmarks.borrow_mut().begin_live_session();
            self.bus_stats = bus_stats::BusStatsSnapshot::default();
            self.measurement_time = None;
            self.canopen_live = canopen_live::Snapshot::default();
            self.canopen_read = send_engine::canopen::SdoStatus::default();
            self.canopen.reset_live_session();
            self.send = send_panel::SendPanel::new();
            self.trigger = trigger_panel::TriggerPanel::new();
            self.trigger_last = None;
            self.diagnostics = diagnostics_panel::DiagnosticsPanel::default();
            self.hardware.clear_project_modes();
            self.error = None;
            self.active_project_file = file;
        }
        let project = self.project.open_project().map(|project| {
            (
                project.definition.workspace.clone(),
                project_pages::Home::of(project),
            )
        });
        if let Some((model, home)) = project {
            if !self.project_first && self.standalone_workspace.is_none() {
                self.standalone_workspace =
                    Some((self.layout.clone(), self.current_workspace_views()));
            }
            self.project_pages = None;
            let personal = self.project.personal().clone();
            let model = model.map(|model| {
                let contracts = project_pages::Contracts { home: &home };
                personal.apply(&model, &contracts)
            });
            let opened = if let Some(navigation) = self.project.navigation() {
                let model = model.map(|model| navigation.apply(&model));
                project_pages::ProjectPages::open_with_windows(
                    model,
                    home,
                    navigation.windows().clone(),
                )
            } else {
                project_pages::ProjectPages::open(model, home)
            };
            match opened {
                Ok((mut pages, layout, views)) => {
                    pages.set_personal(personal);
                    self.project_pages = Some(pages);
                    self.install_workspace_page(layout, views, false);
                    // The title and the pages show it; no lasting message.
                    self.layout_message = None;
                }
                Err(error) => {
                    self.install_workspace_page(
                        Layout {
                            root: None,
                            floating: Vec::new(),
                        },
                        project_pages::Views::default(),
                        false,
                    );
                    self.layout_message = Some(format!("Unable to display project workspace: {error}. The project layout will not be overwritten."));
                }
            }
        } else {
            self.project_pages = None;
            if self.project_first {
                self.install_workspace_page(
                    Layout {
                        root: None,
                        floating: Vec::new(),
                    },
                    project_pages::Views::default(),
                    false,
                );
                self.set_setup_section(None);
                self.palette_open = false;
            } else if let Some((layout, views)) = self.standalone_workspace.take() {
                self.install_workspace_page(layout, views, false);
            }
            self.layout_message = None;
        }
    }

    fn project_trace_panels(&self) -> Vec<Panel> {
        self.project_pages.as_ref().map_or_else(Vec::new, |pages| {
            pages
                .trace_panels()
                .filter(|panel| self.layout.contains(panel))
                .collect()
        })
    }

    fn refresh_project_trace_source(&mut self) {
        if self.project_pages.is_some()
            && (!self.layout.contains(&self.inspector_source)
                || !self.extra_traces.contains_key(&self.inspector_source))
        {
            self.inspector_source = self
                .project_trace_panels()
                .first()
                .copied()
                .unwrap_or(Panel::Trace);
        }
    }

    /// The legacy palette aliases address the first two Trace instances of
    /// the current page; all project instances use their own runtime keys.
    fn resolve_command_panel(&self, panel: Panel) -> Panel {
        if let Some(pages) = &self.project_pages {
            let index = match panel {
                Panel::Trace => 0,
                Panel::ComparisonTrace => 1,
                Panel::Inspector => {
                    return pages
                        .bindings
                        .iter()
                        .find(|binding| binding.is_inspector())
                        .map_or(panel, project_pages::Binding::panel);
                }
                Panel::Plot => {
                    return pages
                        .graphics_panels()
                        .find(|(panel, _, kind)| kind.is_plot() && self.layout.contains(panel))
                        .map_or(panel, |(panel, _, _)| panel)
                }
                _ => return panel,
            };
            return self
                .project_trace_panels()
                .get(index)
                .copied()
                .unwrap_or(panel);
        }
        panel
    }

    fn workspace_panel_name(&self, panel: Panel) -> String {
        self.project_pages
            .as_ref()
            .and_then(|pages| {
                pages
                    .bindings
                    .iter()
                    .chain(pages.detached.iter().flat_map(|page| &page.bindings))
                    .find(|binding| binding.panel() == panel)
            })
            .map_or_else(
                || panel_label(&panel).to_owned(),
                |binding| binding.title().to_owned(),
            )
    }

    fn sync_project_page(&mut self) -> Result<(), String> {
        if self.project_pages.is_none() {
            return Ok(());
        }
        let views = self.current_workspace_views();
        let pages = self.project_pages.as_mut().expect("checked above");
        pages.capture(&self.layout, &views)?;
        if pages.has_pages() {
            self.project
                .queue_navigation(pages.model(), pages.windows());
        }
        let active = pages
            .graphics_panels()
            .filter(|(panel, _, _)| pages.contains_visible_panel(&self.layout, *panel))
            .collect();
        self.signals
            .update_project_graphics(active, |panel| pages.contains_dynamic_panel(panel));
        Ok(())
    }

    fn project_workspace_dirty(&mut self) -> bool {
        if let Err(error) = self.sync_project_page() {
            self.layout_message = Some(format!("Unable to validate project layout: {error}"));
            return true;
        }
        // Until merged edits of someone else are shown, comparing would take
        // the difference to them for a personal view.
        if self.project.workspace_merge_pending() {
            return true;
        }
        let Some(pages) = &mut self.project_pages else {
            return self.project.configuration_dirty();
        };
        let saved = self
            .project
            .open_project()
            .and_then(|project| project.definition.workspace.as_ref());
        let dirty = pages.dirty(saved);
        self.project.queue_personal(pages.personal());
        dirty || self.project.configuration_dirty()
    }

    /// Settings count the channels, so a channel that was added or removed
    /// gives others a new number. The shown widgets are read again.
    fn follow_project_channels(&mut self) {
        let Some((pages, project)) = self.project_pages.as_ref().zip(self.project.open_project())
        else {
            return;
        };
        if pages.home().is_of(project) {
            return;
        }
        let channels = project_pages::Home::of(project).channels;
        let result = self.sync_project_page().and_then(|()| {
            let pages = self.project_pages.as_mut().ok_or("No project is open")?;
            pages.set_channels(channels)
        });
        match result {
            Ok((layout, views)) => self.install_workspace_page(layout, views, true),
            Err(error) => {
                self.layout_message = Some(format!("Unable to follow the new channels: {error}"));
            }
        }
    }

    fn save_project_workspace(&mut self) {
        if let Some(reason) = self.command_availability(CommandId::SaveLayout) {
            self.layout_message = Some(reason.into());
            return;
        }
        self.request_page_save(project_pages::ProjectPages::project_model);
    }

    /// Saves the project with the pages that `model` selects.
    fn request_page_save(
        &mut self,
        model: impl FnOnce(
            &project_pages::ProjectPages,
        ) -> Result<Option<canexus_project::WorkspaceDefinition>, String>,
    ) {
        // Divides the project from the personal view of its pages.
        self.project_workspace_dirty();
        let result = self.sync_project_page().and_then(|()| {
            let pages = self
                .project_pages
                .as_ref()
                .ok_or("Project workspace unavailable")?;
            self.project.request_project_save(model(pages)?)
        });
        self.layout_message = match result {
            Ok(()) => None,
            Err(error) => Some(format!("Unable to save project: {error}")),
        };
    }

    fn restore_project_workspace(&mut self) {
        if self.project.save_recovery_required() {
            if self.capture.is_some()
                || self.recording.is_active()
                || self.recording.is_offline_open()
            {
                self.layout_message = Some(
                    "Stop measurement and close replay before reloading the saved project".into(),
                );
            } else {
                self.layout_message = Some(match self.project.request_discard_reload() {
                    Ok(()) => "Reloading saved project after incomplete save…".into(),
                    Err(error) => error,
                });
            }
            return;
        }
        let saved = self
            .project
            .open_project()
            .and_then(|project| project.definition.workspace.clone());
        let Some(pages) = &mut self.project_pages else {
            return;
        };
        self.layout_message = Some(match pages.restore_saved(saved) {
            Ok((layout, views)) => {
                self.install_workspace_page(layout, views, false);
                self.project.acknowledge_workspace_merge();
                self.project.discard_configuration_drafts();
                "Unsaved project changes discarded".into()
            }
            Err(error) => format!("Unable to restore project layout: {error}"),
        });
    }

    fn apply_page_command(&mut self, command: canexus_project::WorkspaceCommand) {
        self.apply_page_action(project_pages::PageAction::Workspace(command));
    }

    fn apply_page_action(&mut self, action: project_pages::PageAction) {
        if let project_pages::PageAction::Dialog(dialog) = action {
            if let Some(pages) = &mut self.project_pages {
                pages.open_dialog(dialog);
            }
            return;
        }
        if self.project.workspace_busy() {
            self.layout_message =
                Some("Wait for the current layout save before editing pages.".into());
            return;
        }
        if let project_pages::PageAction::PublishView(page) = &action {
            self.request_page_save(|pages| pages.published_model(page));
            return;
        }
        if matches!(
            action,
            project_pages::PageAction::ResetPage(_) | project_pages::PageAction::ResetWidget(_)
        ) {
            self.project_workspace_dirty();
        }
        let result = self.sync_project_page().and_then(|()| {
            let pages = self
                .project_pages
                .as_mut()
                .ok_or("Project workspace unavailable")?;
            match action {
                project_pages::PageAction::Workspace(command) => pages.apply(command),
                project_pages::PageAction::Window(command) => pages.apply_window(command),
                project_pages::PageAction::AddXcpWorkspace => pages.add_xcp_workspace(),
                project_pages::PageAction::DuplicateWidget(widget) => {
                    pages.duplicate_widget(&widget)
                }
                project_pages::PageAction::RestoreWidget(widget) => pages.restore_widget(&widget),
                project_pages::PageAction::Reveal(widget) => pages.reveal(&widget),
                project_pages::PageAction::J1939Diagnostics(source, open) => {
                    pages.open_j1939_diagnostics(&source, &open)
                }
                project_pages::PageAction::ResetPage(page) => pages.reset_page(&page),
                project_pages::PageAction::ResetWidget(widget) => pages.reset_widget(&widget),
                project_pages::PageAction::Dialog(_)
                | project_pages::PageAction::PublishView(_) => {
                    Err("This action does not change the workspace".into())
                }
            }
        });
        match result {
            Ok((layout, views)) => {
                self.install_workspace_page(layout, views, true);
                if let Some(pages) = &self.project_pages {
                    if pages.has_pages() {
                        self.project
                            .queue_navigation(pages.model(), pages.windows());
                    }
                }
                self.layout_message = None;
            }
            Err(error) => {
                self.layout_message = Some(format!("Unable to change project workspace: {error}"))
            }
        }
    }

    fn workspace_close_guard(&mut self, ctx: &egui::Context) {
        if self.project.open_project().is_none() || self.workspace_allow_close {
            return;
        }
        let closing = ctx.input(|input| input.viewport().close_requested());
        if !closing && !self.workspace_exit_pending {
            return;
        }
        let dirty = self.project_workspace_dirty();
        let busy = self.project.workspace_busy()
            || self.project.navigation_busy()
            || self.project.personal_busy();
        if closing && (dirty || busy) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.workspace_exit_pending = true;
        }
        if !self.workspace_exit_pending {
            return;
        }
        if !dirty && !busy {
            self.workspace_allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        use design_system::components::{self as ds, ButtonKind};
        let action = ds::dialog(
            ctx,
            egui::Id::unique("project-layout-close-guard"),
            "Unsaved project changes",
            |ui| {
                design_system::native_scope(ui, |ui| {
                    ui.label("Save the project before closing, or explicitly discard unsaved changes. Previously published files are not rolled back.");
                    if let Some(message) = self.project.workspace_message() {
                        ds::status(ui, self.project.workspace_message_kind(), message);
                    }
                    for file in self.project.workspace_file_results() {
                        let description = match &file.result {
                            Ok(action) => format!("{action:?}: {}", file.relative_path),
                            Err(error) => format!("Failed: {}: {error}", file.relative_path),
                        };
                        ui.label(description);
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ds::button(
                            ui,
                            ButtonKind::Primary,
                            "Save Project and close",
                            !busy && self.command_availability(CommandId::SaveLayout).is_none(),
                        )
                        .clicked()
                        {
                            1
                        } else if ds::button(
                            ui,
                            ButtonKind::Destructive,
                            "Discard and close",
                            !busy,
                        )
                        .clicked()
                        {
                            2
                        } else if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                            3
                        } else {
                            0
                        }
                    })
                    .inner
                })
                .inner
            },
        )
        .inner;
        match action {
            1 => self.save_project_workspace(),
            2 => {
                self.workspace_allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            3 => self.workspace_exit_pending = false,
            _ => {
                if ctx
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.workspace_exit_pending = false;
                }
            }
        }
    }

    fn layout_controls(&mut self, ui: &mut egui::Ui) {
        let floating = !self.layout.floating.is_empty();
        let project_open = self.project.open_project().is_some();
        for (id, label) in [
            (
                CommandId::SaveLayout,
                if project_open {
                    "Save Project"
                } else {
                    "Save layout"
                },
            ),
            (
                CommandId::RestoreLayout,
                if project_open {
                    "Discard Project Changes"
                } else {
                    "Restore layout"
                },
            ),
            (CommandId::ResetPanels, "Reset panels"),
        ] {
            let unavailable = self.command_availability(id);
            let available = unavailable.is_none();
            let button =
                if project_open && matches!(id, CommandId::SaveLayout | CommandId::RestoreLayout) {
                    design_system::native_scope(ui, |ui| {
                        design_system::components::button(
                            ui,
                            design_system::components::ButtonKind::Secondary,
                            label,
                            available,
                        )
                    })
                    .inner
                } else {
                    ui.add_enabled(available, egui::Button::new(label))
                };
            if let Some(reason) = unavailable {
                button.on_disabled_hover_text(reason);
            } else if button.clicked() {
                self.execute_command(id);
            }
        }
        if floating
            && ui
                .button("Dock floating panels")
                .on_hover_text("Return every floating panel to the main workspace.")
                .clicked()
        {
            self.execute_command(CommandId::DockFloatingPanels);
            ui.ctx().request_repaint();
        }
        if self.project.open_project().is_none()
            && ui
                .button("Workspace panels")
                .on_hover_text("Show or hide the panel-management controls.")
                .clicked()
        {
            self.workspace_panels_open = !self.workspace_panels_open;
        }
        if let Some(message) = &self.layout_message {
            ui.label(message);
        }
        if let Some(message) = self.project.workspace_message() {
            let response = design_system::components::status(
                ui,
                self.project.workspace_message_kind(),
                message,
            );
            let files = self.project.workspace_file_results();
            if !files.is_empty() {
                let details = files
                    .iter()
                    .map(|file| match &file.result {
                        Ok(action) => format!("{action:?}: {}", file.relative_path),
                        Err(error) => format!("Failed: {}: {error}", file.relative_path),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                response.on_hover_text(details);
            }
        }
    }

    fn panel_controls(&mut self, ui: &mut egui::Ui) {
        for (panel, hide, show) in [
            (Panel::Trace, "Hide Trace", "Show Trace"),
            (
                Panel::ComparisonTrace,
                "Hide Comparison Trace",
                "Show Comparison Trace",
            ),
            (Panel::Inspector, "Hide Inspector", "Show Inspector"),
            (Panel::Diagnostics, "Hide Diagnostics", "Show Diagnostics"),
            (Panel::Odx, "Hide ODX Browser", "Show ODX Browser"),
            (Panel::Canopen, "Hide CANopen", "Show CANopen"),
            (Panel::Signals, "Hide Signals", "Show Signals"),
            (Panel::Plot, "Hide Plot", "Show Plot"),
            (Panel::Send, "Hide Send", "Show Send"),
            (Panel::Trigger, "Hide Trigger", "Show Trigger"),
            (
                Panel::BusStatistics,
                "Hide Bus Statistics",
                "Show Bus Statistics",
            ),
        ] {
            let open = self.layout.contains(&panel);
            if ui.button(if open { hide } else { show }).clicked() {
                let action = if open {
                    Action::Close { panel }
                } else {
                    Action::Open {
                        panel,
                        anchor: self.layout.panels().first().map(|panel| **panel),
                    }
                };
                if let Err(error) = self
                    .layout
                    .apply_with_permissions(action, panel_permissions)
                {
                    self.layout_message = Some(format!("Unable to change panels: {error:?}"));
                }
            }
        }
        // Hidden by default and absent from the toolbar until opened (from
        // the palette); only then does it offer a way to hide it again.
        if self.layout.contains(&Panel::AccessAudit)
            && ui
                .add(icon_button(ToolbarIcon::Close, "Hide Access & Audit"))
                .clicked()
        {
            if let Err(error) = self.layout.apply_with_permissions(
                Action::Close {
                    panel: Panel::AccessAudit,
                },
                panel_permissions,
            ) {
                self.layout_message = Some(format!("Unable to change panels: {error:?}"));
            }
        }
    }

    fn set_setup_section(&mut self, section: Option<SetupSection>) {
        if section == self.setup_section {
            return;
        }
        if self.setup_section == Some(SetupSection::History) {
            self.spill.finish_edit();
        }
        if section.is_none() {
            self.setup_restore_focus = self.setup_section;
            self.setup_focus_pending = false;
        } else {
            self.setup_focus_pending = self.setup_section.is_none();
            self.setup_restore_focus = None;
        }
        self.setup_section = section;
    }

    /// Current state of a section, shown below its name in the section list.
    fn setup_detail(&self, section: SetupSection, project_dirty: bool) -> String {
        match section {
            SetupSection::Device => match self.source_choice {
                SourceChoice::Virtual => "Virtual CAN".into(),
                SourceChoice::VirtualVehicle => "Virtual vehicle".into(),
                SourceChoice::Vector => "Vector (XL)".into(),
            },
            SetupSection::Channels => match self.project.channel_count() {
                0 => "None".into(),
                1 => "1 channel".into(),
                count => format!("{count} channels"),
            },
            SetupSection::Project => match self.project.open_project() {
                Some(project) if project_dirty => format!("{} *", project.definition.name),
                Some(project) => project.definition.name.clone(),
                None => "No project".into(),
            },
            SetupSection::Ecus => match self.project.xcp_ecu_count() {
                0 => "None".into(),
                1 => "1 ECU".into(),
                count => format!("{count} ECUs"),
            },
            SetupSection::Recording => self.recording.format_label().into(),
            SetupSection::History => self.spill.summary(),
        }
    }

    fn setup_window(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        if self.recording.take_settings_alert() {
            self.set_setup_section(Some(SetupSection::Recording));
        }
        let Some(mut section) = self.setup_section else {
            return;
        };
        let mut open = true;
        let mut close_requested = false;
        let focus_tab = std::mem::take(&mut self.setup_focus_pending);
        let project_dirty = self.project.open_project().is_some() && self.project_workspace_dirty();
        let screen = ctx.content_rect().size();
        let style = ctx.global_style();
        let surface = design_system::theme_for(&style.visuals).surface;
        egui::Window::new("Measurement setup")
            .id(egui::Id::unique("measurement-setup"))
            .open(&mut open)
            .collapsible(false)
            .frame(egui::Frame::window(&style).fill(surface))
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_size([
                SETUP_DEFAULT_SIZE[0].min(screen.x - 32.0),
                SETUP_DEFAULT_SIZE[1].min(screen.y - 96.0),
            ])
            .min_size([320.0, 240.0])
            .show(ctx, |ui| {
                design_system::native_scope(ui, |ui| {
                    let gap = ui.spacing().item_spacing.y;
                    let footer = ui.spacing().interact_size.y + 3.0 * gap + 4.0;
                    let wide = ui.available_width() >= SETUP_NAV_MIN_WIDTH;
                    if !wide {
                        ui.horizontal_wrapped(|ui| {
                            for tab in SetupSection::ALL {
                                let response =
                                    ds::icon_page_tab(ui, section == tab, tab.icon(), tab.tab());
                                if response.clicked() {
                                    section = tab;
                                }
                                if focus_tab && section == tab {
                                    response.request_focus();
                                }
                            }
                        });
                        ui.separator();
                    }
                    let body = egui::vec2(
                        ui.available_width(),
                        (ui.available_height() - footer).max(120.0),
                    );
                    ui.allocate_ui_with_layout(
                        body,
                        egui::Layout::left_to_right(egui::Align::Min),
                        |ui| {
                            ui.set_min_size(body);
                            if wide {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(SETUP_NAV_WIDTH, body.y),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_width(SETUP_NAV_WIDTH);
                                        egui::ScrollArea::vertical()
                                            .id_salt("setup-navigation")
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                self.setup_navigation(
                                                    ui,
                                                    &mut section,
                                                    project_dirty,
                                                    focus_tab,
                                                );
                                            });
                                    },
                                );
                                ui.separator();
                            }
                            // A fixed area: content that is too wide is clipped
                            // here instead of growing the dialog off screen.
                            let area = ui.available_rect_before_wrap();
                            ui.advance_cursor_after_rect(area);
                            let mut content = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(area)
                                    .layout(egui::Layout::top_down(egui::Align::Min)),
                            );
                            content.shrink_clip_rect(area);
                            {
                                let ui = &mut content;
                                ui.label(
                                    egui::RichText::new(section.action())
                                        .font(design_system::TypographyRole::HeadlineMd.font())
                                        .strong(),
                                );
                                ui.weak(section.description());
                                ui.add_space(gap);
                                // Only the section scrolls; navigation and
                                // the footer actions stay reachable.
                                egui::ScrollArea::vertical()
                                    .id_salt(("setup-section", section.tab()))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if !wide && section == SetupSection::Ecus {
                                            ui.horizontal(|ui| {
                                                ui.strong("ECUs");
                                                self.add_ecu_button(ui);
                                            });
                                            self.ecu_setup.tree(ui, &self.project, true);
                                            ui.add_space(gap);
                                        }
                                        ui.push_id(section.tab(), |ui| {
                                            self.setup_contents(
                                                ui,
                                                section,
                                                project_dirty,
                                                snapshot,
                                            );
                                        });
                                    });
                            }
                        },
                    );
                    ui.separator();
                    ui.horizontal(|ui| {
                        // Trailing actions first; the note keeps the rest.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            close_requested = ds::button(ui, ButtonKind::Secondary, "Close", true)
                                .accessible_name("Close setup")
                                .clicked();
                            if project_dirty && self.project_first {
                                let unavailable = self.command_availability(CommandId::SaveLayout);
                                let save = ds::button(
                                    ui,
                                    ButtonKind::Primary,
                                    "Save Project",
                                    unavailable.is_none(),
                                );
                                if let Some(reason) = unavailable {
                                    save.on_disabled_hover_text(reason);
                                } else if save.clicked() {
                                    self.save_project_workspace();
                                }
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let (kind, note) = if project_dirty && self.project_first {
                                        (StatusKind::Warning, "Unsaved project changes")
                                    } else {
                                        (StatusKind::Neutral, section.scope_note())
                                    };
                                    let color = kind.foreground(ui.visuals());
                                    ui.add(
                                        egui::Label::new(egui::RichText::new(note).color(color))
                                            .truncate(),
                                    );
                                },
                            );
                        });
                    });
                });
            });
        let next = (open && !close_requested).then_some(section);
        if next != self.setup_section {
            self.set_setup_section(next);
            ctx.request_repaint();
        }
    }

    /// Section list of the setup dialog; the project's ECUs hang below ECUs.
    fn setup_navigation(
        &mut self,
        ui: &mut egui::Ui,
        section: &mut SetupSection,
        project_dirty: bool,
        focus_tab: bool,
    ) {
        // A low window drops the state line, so every section stays reachable
        // without scrolling.
        let gap = ui.spacing().item_spacing.y;
        let children = if self.setup_ecus_open {
            self.project.xcp_ecu_count() as f32
        } else {
            0.0
        };
        let needed = SetupSection::ALL.len() as f32 * (ds::nav_item_height(ui, true) + gap)
            + children * (ui.spacing().interact_size.y + gap);
        let with_detail = needed <= ui.available_height();
        for tab in SetupSection::ALL {
            let detail = if with_detail {
                self.setup_detail(tab, project_dirty)
            } else {
                String::new()
            };
            let ecus = tab == SetupSection::Ecus;
            let has_children = ecus && self.project.xcp_ecu_count() > 0;
            // The child row carries the selection while the tree is open.
            let selected = *section == tab && !(has_children && self.setup_ecus_open);
            let response = if ecus {
                let height = ui.spacing().interact_size.y;
                let gap = ui.spacing().item_spacing.x;
                let row = egui::vec2(ui.available_width(), ds::nav_item_height(ui, with_detail));
                let layout = egui::Layout::left_to_right(egui::Align::Center);
                ui.allocate_ui_with_layout(row, layout, |ui| {
                    let actions = if has_children { 2.0 } else { 1.0 };
                    let width = row.x - actions * (height + gap);
                    let response = ui
                        .allocate_ui(egui::vec2(width, row.y), |ui| {
                            ds::nav_item(ui, selected, tab.icon(), tab.tab(), &detail)
                        })
                        .inner;
                    if has_children {
                        let (icon, name) = if self.setup_ecus_open {
                            (ToolbarIcon::Collapse, "Collapse ECUs")
                        } else {
                            (ToolbarIcon::Expand, "Expand ECUs")
                        };
                        if toolbar_icons::toolbar_icon(ui, icon, name, name, None, true).clicked() {
                            self.setup_ecus_open = !self.setup_ecus_open;
                        }
                    }
                    if self.add_ecu_button(ui) {
                        *section = SetupSection::Ecus;
                    }
                    response
                })
                .inner
            } else {
                ds::nav_item(ui, selected, tab.icon(), tab.tab(), &detail)
            };
            if response.clicked() {
                *section = tab;
            }
            if focus_tab && *section == tab {
                response.request_focus();
            }
            if has_children
                && self.setup_ecus_open
                && self
                    .ecu_setup
                    .tree(ui, &self.project, *section == SetupSection::Ecus)
            {
                *section = SetupSection::Ecus;
            }
        }
    }

    /// The + of the ECU tree. Returns true when the Add ECU dialog was requested.
    fn add_ecu_button(&mut self, ui: &mut egui::Ui) -> bool {
        let available = self.project.open_project().is_some() && !self.project.workspace_busy();
        let clicked = toolbar_icons::toolbar_icon(
            ui,
            ToolbarIcon::Add,
            "Add ECU…",
            "Add an ECU to the project",
            None,
            available,
        )
        .clicked();
        if clicked {
            self.ecu_setup.begin_create(&self.project);
        }
        clicked
    }

    fn setup_contents(
        &mut self,
        ui: &mut egui::Ui,
        section: SetupSection,
        project_dirty: bool,
        snapshot: &Snapshot,
    ) {
        match section {
            SetupSection::Device => self.device_setup(ui),
            SetupSection::Channels => {
                let locked = self.configuration_locked();
                self.project.measurement_configuration(
                    ui,
                    project_ui::ChannelSetupContext {
                        hardware: &mut self.hardware,
                        locked,
                        uses_hardware: self.source_choice == SourceChoice::Vector,
                    },
                );
            }
            SetupSection::Project => {
                let locked = self.project_locked();
                if locked {
                    ds::notification(ui, StatusKind::Info, "Project is locked", |ui| {
                        ui.label(
                            "Stop measurement and recording, and close replay before switching projects.",
                        );
                    });
                    ui.add_space(4.0);
                }
                ui.add_enabled_ui(!locked, |ui| {
                    if project_dirty && self.project_first {
                        ds::notification(ui, StatusKind::Warning, "Unsaved changes", |ui| {
                            ui.label(
                                "Save or discard the project changes before opening, reloading or closing a project.",
                            );
                            let busy = self.project.workspace_busy();
                            if ds::button(
                                ui,
                                ButtonKind::Destructive,
                                "Discard Project Changes",
                                !busy,
                            )
                            .clicked()
                            {
                                self.restore_project_workspace();
                            }
                        });
                        ui.add_space(4.0);
                    }
                    self.project.setup(
                        ui,
                        self.signals.project_notes(),
                        project_dirty,
                        !self.project_first,
                    );
                });
            }
            SetupSection::Ecus => {
                let measuring = self.capture.is_some();
                self.ecu_setup
                    .ui(ui, &mut self.project, measuring, &self.ecu_measure);
            }
            SetupSection::Recording => self.recording.setup(ui),
            SetupSection::History => {
                self.spill
                    .setup(ui, self.capture.is_some(), snapshot.spill.as_ref());
            }
        }
    }

    /// Whether opening, reloading or closing a project must wait for the
    /// measurement, recording or replay.
    fn project_locked(&self) -> bool {
        self.capture.is_some() && (self.project_first || self.source_choice == SourceChoice::Vector)
            || self.project_first
                && (self.recording.is_active() || self.recording.is_offline_open())
    }

    /// Whether channel edits must wait for the measurement, recording or replay.
    fn configuration_locked(&self) -> bool {
        self.capture.is_some() || self.recording.is_active() || self.recording.is_offline_open()
    }

    fn device_setup(&mut self, ui: &mut egui::Ui) {
        let measuring = self.capture.is_some();
        ds::section(ui, None, ToolbarIcon::Pulse, "Frame source", None, |ui| {
            let before = self.source_choice;
            ui.add_enabled_ui(!measuring, |ui| {
                for (choice, label) in SourceChoice::ALL {
                    ds::radio(ui, &mut self.source_choice, choice, label);
                }
            });
            self.source_changed(before);
            if measuring {
                ds::note(ui, "Stop the measurement to change the source.");
            }
            match self.source_choice {
                SourceChoice::Virtual => {
                    ui.weak("Virtual CAN / CAN FD (demo) needs no physical channel setup.");
                }
                SourceChoice::VirtualVehicle => {
                    ui.weak("The simulated vehicle needs no physical channel setup.");
                }
                SourceChoice::Vector => {}
            }
        });
        if self.source_choice != SourceChoice::Vector {
            return;
        }
        ui.add_space(6.0);
        ds::section(
            ui,
            None,
            ToolbarIcon::Connect,
            "Vector channels",
            None,
            |ui| self.vector_setup(ui),
        );
    }

    fn vector_setup(&mut self, ui: &mut egui::Ui) {
        match self.project.hardware_setup() {
            Ok(None) => self.hardware.ui(ui, self.capture.is_some()),
            setup => {
                self.hardware.discovery_ui(ui, self.capture.is_some());
                if self.capture.is_some() {
                    ui.label("Project measurement setup locked during capture.");
                } else {
                    match setup {
                        Ok(Some((project, mappings))) => self.hardware.project_setup_ui(
                            ui,
                            project,
                            mappings,
                            self.project.hardware_setup_revision(),
                        ),
                        Err(error) => {
                            self.hardware.clear_project_modes();
                            ds::status(ui, StatusKind::Warning, &error);
                        }
                        Ok(None) => {}
                    }
                }
            }
        }
    }

    fn hardware_request(&self) -> Result<hardware_source::HardwareRequest, String> {
        match self.project.hardware_setup()? {
            Some((project, mappings)) => self.hardware.project_request_with_modes(
                project,
                mappings,
                self.project.hardware_setup_revision(),
            ),
            None => self.hardware.request(),
        }
    }

    /// Feeds status changes of this frame into the Write Console.
    fn observe_write_console(&mut self) {
        let (loss, capture_error) = self
            .output
            .lock()
            .map(|snapshot| {
                (
                    snapshot.rejected != 0 || snapshot.receiver_loss != 0,
                    snapshot.error.clone(),
                )
            })
            .unwrap_or_default();
        let recording = self.recording.recording_view();
        let stage = match recording.phase {
            recording_controller::RecordingPhaseView::Idle => write_console::RecordingStage::Idle,
            recording_controller::RecordingPhaseView::Starting
            | recording_controller::RecordingPhaseView::Recording => {
                write_console::RecordingStage::Active
            }
            recording_controller::RecordingPhaseView::Finalizing => {
                write_console::RecordingStage::Finalizing
            }
            recording_controller::RecordingPhaseView::Complete => {
                write_console::RecordingStage::Complete
            }
            recording_controller::RecordingPhaseView::Failed => {
                write_console::RecordingStage::Failed
            }
        };
        let workspace = self.project.workspace_message().map(|message| {
            match self.project.workspace_message_kind() {
                StatusKind::Error => (message, write_console::Severity::Error),
                StatusKind::Warning => (message, write_console::Severity::Warning),
                _ => (message, write_console::Severity::Info),
            }
        });
        self.write_console.observe(write_console::Observed {
            layout_message: self.layout_message.as_deref(),
            error: self.error.as_deref().or(capture_error.as_deref()),
            workspace_message: workspace,
            project_error: self.project.error(),
            measurement_active: self.capture.is_some(),
            recording: stage,
            recording_error: recording.error.as_deref(),
            recording_result: recording
                .directory
                .as_deref()
                .filter(|_| recording.counters_known)
                .map(|place| (recording.counters.frames, recording.counters.lost, place)),
            project: self
                .project
                .open_project()
                .and_then(|project| project.instance.project_file().file_name())
                .and_then(|name| name.to_str()),
            loss,
        });
    }

    fn start(&mut self) {
        if self.project_first
            && (self.project.open_project().is_none() || self.project.workspace_busy())
        {
            self.error = Some("Open a project before starting measurement.".into());
            return;
        }
        let hardware_request = if self.source_choice == SourceChoice::Vector {
            Some(self.hardware_request())
        } else {
            None
        };
        self.hardware.clear_project_modes();
        let source = match hardware_request {
            None if self.source_choice == SourceChoice::VirtualVehicle => {
                capture::CaptureSource::VirtualVehicle
            }
            None => capture::CaptureSource::Virtual,
            Some(result) => match result {
                Ok(request) => capture::CaptureSource::Hardware(request),
                Err(error) => {
                    self.error = Some(error);
                    return;
                }
            },
        };
        let manager = match &self.resource_manager {
            Ok(manager) => manager.clone(),
            Err(error) => {
                self.error = Some(error.clone());
                return;
            }
        };
        let spill = match self.spill.capture_request(self.recording.directory()) {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        self.release_measurement();
        // A new session never inherits armed transmission (REQ-TX-008).
        self.send.reset_session();
        self.error = None;
        match Capture::start_with_source(
            Arc::clone(&self.output),
            manager,
            Arc::clone(&self.page_requests),
            self.recording.tap(),
            self.signals.feed(signal_store::FeedOrigin::Live),
            spill,
            source,
        ) {
            Ok(capture) => {
                self.plugins.set_capture(Some(capture.service()));
                self.capture = Some(capture);
                self.measurement_time = Some((Instant::now(), Duration::ZERO));
            }
            Err(error) => self.error = Some(format!("Unable to start capture: {error}")),
        }
    }

    /// Drops the captured data of the last measurement and everything derived
    /// from it. The archive frees its RAM on its own thread, and the disk
    /// history deletes its cache with the last handle.
    fn release_measurement(&mut self) {
        self.output = Arc::new(Mutex::new(Snapshot::default()));
        self.page_requests = Arc::new(Mutex::new(PageRequests::default()));
        self.spill_pager.invalidate();
        self.trace.query.reset();
        self.comparison_trace.query.reset();
        self.reset_session_view();
        self.signals.reset_session();
        self.trace.bookmarks.borrow_mut().begin_live_session();
        self.bus_stats = bus_stats::BusStatsSnapshot::default();
        self.measurement_time = None;
        self.canopen_live = canopen_live::Snapshot::default();
        self.canopen_read = send_engine::canopen::SdoStatus::default();
        self.canopen.reset_live_session();
    }

    /// Why the captured data cannot be discarded now.
    fn discard_unavailable(&self) -> Option<&'static str> {
        if self.recording.is_offline_open() {
            return Some("Close the replay first.");
        }
        match &self.capture {
            Some(capture) if capture.is_stopping() => Some("Wait until the capture has stopped."),
            Some(_) => None,
            None => {
                let output = self.output.lock().expect("trace snapshot");
                (output.archive.is_none() && output.spill.is_none() && output.retained == 0)
                    .then_some("No captured data to discard.")
            }
        }
    }

    /// Releases the captured data. A running capture continues: its worker
    /// frees everything up to the newest event shown now, and every view and
    /// plot starts empty. Recording files are never touched.
    fn discard_measurement(&mut self) {
        if self.discard_unavailable().is_some() {
            return;
        }
        let Some(capture) = &self.capture else {
            self.release_measurement();
            self.layout_message = Some("Measurement data discarded".into());
            return;
        };
        let live = self.output.lock().expect("trace snapshot").clone();
        if let Some(newest) = live.newest {
            capture.discard_through(newest);
        }
        self.spill_pager.invalidate();
        self.trace.clear_view(&live);
        self.comparison_trace.clear_view(&live);
        self.frozen = [None, None];
        for trace in self.extra_traces.values_mut() {
            trace.clear_view(&live);
        }
        self.pending_plot_jump = None;
        for state in self.inspector_states.values_mut() {
            state.pin = None;
        }
        self.signals.reset_session();
        self.trace.bookmarks.borrow_mut().begin_live_session();
        self.layout_message = Some("Measurement data discarded; capture continues".into());
    }

    /// Clears one Trace view or shows its cleared frames again.
    fn clear_trace(&mut self, panel: Panel, action: ClearAction) {
        let live = self
            .recording
            .offline_snapshot()
            .unwrap_or_else(|| self.output.lock().expect("trace snapshot").clone());
        if let Some(extra) = self.extra_traces.get_mut(&panel) {
            match action {
                ClearAction::Clear => extra.clear_view(&live),
                ClearAction::ShowAll => extra.trace_mut().cleared = None,
            }
            return;
        }
        let (view, trace) = match panel {
            Panel::Trace => (0, &mut self.trace),
            Panel::ComparisonTrace => (1, &mut self.comparison_trace),
            _ => {
                self.layout_message = Some("No Trace is selected.".to_owned());
                return;
            }
        };
        match action {
            ClearAction::Clear => {
                trace.clear_view(&live);
                self.frozen[view] = None;
            }
            ClearAction::ShowAll => trace.cleared = None,
        }
    }

    /// Asks before the captured data is deleted; this cannot be undone.
    fn discard_dialog(&mut self, ctx: &egui::Context) {
        if !self.discard_open {
            return;
        }
        if self
            .command_availability(CommandId::DiscardMeasurement)
            .is_some()
        {
            // The state changed behind the dialog, e.g. the capture stopped.
            self.discard_open = false;
            return;
        }
        let (retained, disk) = {
            let output = self.output.lock().expect("trace snapshot");
            (output.retained, output.spill.is_some())
        };
        let running = self.capture.is_some();
        let response = ds::dialog(
            ctx,
            egui::Id::unique("discard-measurement"),
            "Discard measurement data?",
            |ui| {
                ui.set_max_width(420.0);
                ui.label(format!(
                    "{retained} frames in RAM{} and the decoded signal history are deleted. \
                     This cannot be undone.",
                    if disk {
                        ", the temporary disk history"
                    } else {
                        ""
                    }
                ));
                ui.label(if running {
                    "Capture continues with an empty history. Recording files are kept."
                } else {
                    "Recording files are kept."
                });
                ui.horizontal(|ui| {
                    let discard =
                        ds::button(ui, ButtonKind::Destructive, "Discard", true).clicked();
                    let cancel = ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked();
                    (discard, cancel)
                })
                .inner
            },
        );
        let (discard, cancel) = response.inner;
        if discard {
            self.discard_measurement();
        }
        if discard || cancel || response.should_close() {
            self.discard_open = false;
        }
    }

    fn command_availability(&self, id: CommandId) -> Option<&'static str> {
        if self.project_first
            && self.project.open_project().is_none()
            && !matches!(
                id,
                CommandId::About
                    | CommandId::SystemDiagnostics
                    | CommandId::NewProject
                    | CommandId::OpenProject
                    | CommandId::OpenSetup(SetupSection::Project)
            )
        {
            return Some("Create or open a project first.");
        }
        if matches!(id, CommandId::NewProject | CommandId::OpenProject) && !self.project_first {
            return Some("Project switching is unavailable in standalone preview mode.");
        }
        if matches!(id, CommandId::NewProject | CommandId::OpenProject)
            && self.project.workspace_busy()
        {
            return Some("Wait for the project operation to finish.");
        }
        if self.project_first && id == CommandId::StartCapture && self.project.workspace_busy() {
            return Some("Wait for the project operation to finish.");
        }
        if self.project_first
            && matches!(
                id,
                CommandId::ShowBusStatistics | CommandId::ShowAccessAudit
            )
            && self
                .project_pages
                .as_ref()
                .is_none_or(|pages| !pages.has_pages())
        {
            return Some("Create a project page first.");
        }
        if matches!(
            id,
            CommandId::NextPage | CommandId::PreviousPage | CommandId::Page(_)
        ) {
            let Some(pages) = &self.project_pages else {
                return Some("Open a project first.");
            };
            if self.project.workspace_busy() {
                return Some("Wait for the project operation to finish.");
            }
            return pages.page_for(id).err();
        }
        if self.project.open_project().is_some() {
            match id {
                CommandId::ShowBusStatistics | CommandId::ShowAccessAudit => {
                    if self.project.workspace_busy() {
                        return Some("Wait for the project operation to finish.");
                    }
                    let Some(pages) = &self.project_pages else {
                        return Some("The project workspace cannot be displayed safely.");
                    };
                    // An open widget is brought to the front instead.
                    if shown_panel(id).is_some_and(|panel| self.layout.contains(&panel)) {
                        return None;
                    }
                    let kind = if id == CommandId::ShowBusStatistics {
                        "builtin.bus_statistics"
                    } else {
                        "builtin.access_audit"
                    };
                    return pages.builtin_widget_unavailable(kind);
                }
                CommandId::SaveLayout | CommandId::RestoreLayout => {
                    if self.project_pages.is_none() {
                        return Some("The project workspace cannot be displayed safely.");
                    }
                    if self.project.workspace_busy() {
                        return Some("A project operation is already in progress.");
                    }
                    if id == CommandId::SaveLayout {
                        if self.project.save_unavailable().is_some() {
                            return Some("Resolve the project save validation or conflict first.");
                        }
                        if self.project.save_needs_stop()
                            && (self.capture.is_some()
                                || self.recording.is_active()
                                || self.recording.is_offline_open())
                        {
                            return Some("Stop measurement and close replay before saving configuration changes.");
                        }
                    }
                    return None;
                }
                CommandId::ResetPanels => {
                    return Some("Edit the project page using the widget catalog.")
                }
                _ => {}
            }
        }
        match id {
            CommandId::FloatPanel(panel) => {
                let panel = self.resolve_command_panel(panel);
                if !self.layout.contains(&panel) {
                    return Some("Panel is not open.");
                }
                if panel_is_floating(&self.layout, panel) {
                    return Some("Panel is already floating.");
                }
            }
            CommandId::DockPanel(panel)
                if !panel_is_floating(&self.layout, self.resolve_command_panel(panel)) =>
            {
                return Some("Panel is not floating.");
            }
            _ => {}
        }
        if id == CommandId::DockFloatingPanels && self.layout.floating.is_empty() {
            return Some("No floating panels to dock.");
        }
        if id == CommandId::StartCapture
            && self.capture.is_none()
            && self.source_choice == SourceChoice::Vector
            && self.hardware_request().is_err()
        {
            return Some("Complete the Vector channel setup in Device setup first.");
        }
        if id == CommandId::StartCapture && self.capture.is_none() {
            if let Some(reason) = self.spill.start_blocker(self.recording.directory()) {
                return Some(reason);
            }
        }
        if id == CommandId::DiscardMeasurement {
            return self.discard_unavailable();
        }
        if matches!(id, CommandId::Macro(_) | CommandId::ProjectMacro(_))
            && self.running_macro.is_some()
        {
            return Some("Another macro is running.");
        }
        if id == CommandId::StopMacro && self.running_macro.is_none() {
            return Some("No macro is running.");
        }
        match id {
            CommandId::StartRecording => {
                return self.recording.start_unavailable(
                    self.capture.as_ref().is_some_and(|c| !c.is_stopping()),
                    self.resource_manager.is_ok(),
                );
            }
            CommandId::StopRecording => return self.recording.stop_unavailable(),
            CommandId::OpenLastRecording => return self.recording.last_recording_unavailable(),
            _ => {}
        }
        if id == CommandId::StopAllTransmit {
            return if self.capture.as_ref().is_some_and(|c| !c.is_stopping()) {
                None
            } else {
                Some("Start a capture to transmit.")
            };
        }
        if id == CommandId::ShowAccessAudit && self.layout.contains(&Panel::AccessAudit) {
            return Some("Access & Audit is already open.");
        }
        command_unavailable_reason(
            id,
            self.capture.is_some(),
            self.capture.as_ref().is_some_and(Capture::is_stopping),
            self.layout_path.is_some(),
        )
    }

    /// Shares the Graphics and Numeric widgets on screen with every Trace and
    /// applies each view's request to add signals to one of them. The widget
    /// reports the result like that of a drop.
    fn sync_trace_measurements(&mut self) {
        let live = self.signals.measurement_widgets();
        let current = &self.trace.measurement_widgets;
        let shared = if **current == *live {
            Rc::clone(current)
        } else {
            Rc::from(live)
        };
        for trace in [&mut self.trace, &mut self.comparison_trace]
            .into_iter()
            .chain(
                self.extra_traces
                    .values_mut()
                    .map(extra_trace::ExtraTrace::trace_mut),
            )
        {
            trace.measurement_widgets = Rc::clone(&shared);
            if let Some((panel, frame, targets)) = trace.add_to_widget.take() {
                self.signals.add_from_trace(panel, frame, targets);
            }
            if let Some(event) = trace.show_in_plot.take() {
                self.signals.request_frame(&event);
            }
        }
    }

    /// Shares the active plugins' Trace View descriptors with every Trace
    /// and carries each view's explicit context-action request and reply
    /// (REQ-TRACE-067). Rebuilds the shared list only when it changed.
    /// Also hands displayed frames of plugin columns to their provider;
    /// returns whether values are still outstanding.
    fn sync_trace_providers(&mut self) -> bool {
        let values = self.plugins.trace_values();
        let mut wanted = Vec::new();
        let live = self.plugins.trace_catalogs();
        let current = &self.trace.provider_catalogs;
        let shared = if live.len() == current.len()
            && live.iter().zip(current.iter()).all(|(a, b)| *a == b)
        {
            Rc::clone(current)
        } else {
            live.into_iter().cloned().collect::<Rc<[_]>>()
        };
        let plugins = &mut self.plugins;
        let traces = [&mut self.trace, &mut self.comparison_trace]
            .into_iter()
            .chain(
                self.extra_traces
                    .values_mut()
                    .map(extra_trace::ExtraTrace::trace_mut),
            );
        for trace in traces {
            trace.provider_catalogs = Rc::clone(&shared);
            trace.provider_values = Rc::clone(&values);
            let rows = std::mem::take(&mut trace.provider_rows);
            if let Some(binding) = trace
                .controls
                .provider
                .as_ref()
                .filter(|_| !rows.is_empty())
            {
                wanted.push(plugin_ui::RowRequest {
                    plugin: binding.plugin_id.clone(),
                    view: binding.view_id.clone(),
                    rows,
                });
            }
            if let Some((plugin, view, action)) = trace.provider_request.take() {
                if plugins.invoke_trace_action(&plugin, &view, &action) {
                    trace.provider_reply = Some("Running…".to_owned());
                    trace.provider_pending = Some((plugin, view));
                } else {
                    trace.provider_reply = Some("Provider busy or not active".to_owned());
                }
            }
            if let Some((plugin, view)) = &trace.provider_pending {
                if let Some(reply) = plugins.trace_action_reply(plugin, view) {
                    trace.provider_reply = Some(reply);
                    trace.provider_pending = None;
                }
            }
        }
        plugins.request_rows(&wanted)
    }

    /// The Trace followed by the Inspector, which the Trace commands act on.
    fn selected_trace_mut(&mut self) -> Option<&mut Trace> {
        match self.inspector_source {
            Panel::Trace => Some(&mut self.trace),
            Panel::ComparisonTrace => Some(&mut self.comparison_trace),
            other => self
                .extra_traces
                .get_mut(&other)
                .map(extra_trace::ExtraTrace::trace_mut),
        }
    }

    fn execute_command(&mut self, id: CommandId) {
        if self.command_availability(id).is_some() {
            return;
        }
        // A macro must not start again what the user stops.
        if keymap::stops(id) {
            self.stop_macro("stopped by the user");
        }
        if self.project.open_project().is_some()
            && matches!(
                id,
                CommandId::ShowBusStatistics | CommandId::ShowAccessAudit
            )
        {
            if let Some(panel) = shown_panel(id).filter(|panel| self.layout.contains(panel)) {
                self.next_dock.reveal(panel);
                if let Err(error) = self
                    .layout
                    .apply_with_permissions(Action::Activate { panel }, panel_permissions)
                {
                    self.layout_message = Some(format!("Unable to show the widget: {error:?}"));
                }
                return;
            }
            let kind = if id == CommandId::ShowBusStatistics {
                "builtin.bus_statistics"
            } else {
                "builtin.access_audit"
            };
            let command = self
                .project_pages
                .as_ref()
                .expect("workspace availability checked")
                .builtin_widget_command(kind);
            match command {
                Ok(command) => self.apply_page_command(command),
                Err(error) => self.layout_message = Some(error),
            }
            return;
        }
        match id {
            CommandId::TraceProfile(profile) => {
                let source = self.inspector_source;
                self.layout_message = Some(match self.selected_trace_mut() {
                    Some(trace) => {
                        trace.controls.display.profile = profile;
                        trace.controls.provider = None;
                        format!("{}: {} profile", panel_label(&source), profile.label())
                    }
                    None => "No Trace is selected.".to_owned(),
                });
            }
            CommandId::TraceShowSourceFrame => {
                let source = self.inspector_source;
                self.layout_message = match self.selected_trace_mut() {
                    Some(trace) => match trace.selected {
                        Some(event) => {
                            trace.show_source_frame(source, event);
                            None
                        }
                        None => Some(format!("{}: no frame is selected.", panel_label(&source))),
                    },
                    None => Some("No Trace is selected.".to_owned()),
                };
            }
            CommandId::TraceSetReference => {
                let source = self.inspector_source;
                self.layout_message = Some(match self.selected_trace_mut() {
                    Some(trace) => match trace.selected {
                        Some(event) => {
                            trace.diff_reference = Some(event);
                            format!(
                                "{}: comparison reference is frame {}",
                                panel_label(&source),
                                event.id.sequence
                            )
                        }
                        None => format!("{}: no frame is selected.", panel_label(&source)),
                    },
                    None => "No Trace is selected.".to_owned(),
                });
            }
            CommandId::TraceClearReference => {
                let source = self.inspector_source;
                self.layout_message = Some(match self.selected_trace_mut() {
                    Some(trace) => match trace.diff_reference.take() {
                        Some(_) => {
                            format!("{}: comparison reference cleared", panel_label(&source))
                        }
                        None => {
                            format!("{}: no comparison reference is set.", panel_label(&source))
                        }
                    },
                    None => "No Trace is selected.".to_owned(),
                });
            }
            CommandId::TraceClearView => {
                self.clear_trace(self.inspector_source, ClearAction::Clear);
            }
            CommandId::TraceShowCleared => {
                self.clear_trace(self.inspector_source, ClearAction::ShowAll);
            }
            CommandId::TraceToggleAge => {
                let source = self.inspector_source;
                self.layout_message = Some(match self.selected_trace_mut() {
                    Some(trace) => {
                        let age = !trace.controls.display.age;
                        trace.controls.display.age = age;
                        let shown = if age { "age" } else { "time" };
                        let scope = if trace.mode == TraceMode::Fixed {
                            ""
                        } else {
                            " (applies in Fixed)"
                        };
                        format!("{}: Time column shows {shown}{scope}", panel_label(&source))
                    }
                    None => "No Trace is selected.".to_owned(),
                });
            }
            CommandId::TraceChangedOnly => {
                let source = self.inspector_source;
                self.layout_message = Some(match self.selected_trace_mut() {
                    Some(trace) => {
                        let on = !trace.controls.changed_only;
                        trace.controls.changed_only = on;
                        let state = if on { "on" } else { "off" };
                        let scope = if trace.mode == TraceMode::Fixed {
                            ""
                        } else {
                            " (applies in Fixed)"
                        };
                        format!("{}: Changed only {state}{scope}", panel_label(&source))
                    }
                    None => "No Trace is selected.".to_owned(),
                });
            }
            CommandId::TraceClearPins => {
                let source = self.inspector_source;
                self.layout_message = Some(match self.selected_trace_mut() {
                    Some(trace) => {
                        let count = std::mem::take(&mut trace.controls.pins).len();
                        format!("{}: {count} pinned signal(s) cleared", panel_label(&source))
                    }
                    None => "No Trace is selected.".to_owned(),
                });
            }
            CommandId::TracePluginView => {
                let source = self.inspector_source;
                self.layout_message = Some(match self.selected_trace_mut() {
                    Some(trace) => {
                        let views = trace_profile::provider_views(&trace.provider_catalogs);
                        let current = trace.controls.provider.as_ref().and_then(|binding| {
                            views.iter().position(|view| {
                                view.plugin_id == binding.plugin_id
                                    && view.view.id == binding.view_id
                            })
                        });
                        match current
                            .map_or(Some(0), |index| index.checked_add(1))
                            .and_then(|next| views.get(next))
                        {
                            Some(view) => {
                                trace.controls.provider = Some(trace_view::Binding {
                                    plugin_id: view.plugin_id.clone(),
                                    view_id: view.view.id.clone(),
                                    settings_version: view.view.settings_version,
                                    settings: Vec::new(),
                                });
                                format!("{}: plugin view {}", panel_label(&source), view.label())
                            }
                            None if views.is_empty() => {
                                "No active plugin describes a Trace View.".to_owned()
                            }
                            None => {
                                trace.controls.provider = None;
                                format!(
                                    "{}: {} profile",
                                    panel_label(&source),
                                    trace.controls.display.profile.label()
                                )
                            }
                        }
                    }
                    None => "No Trace is selected.".to_owned(),
                });
            }
            CommandId::About => {
                self.about_open = true;
                self.about_focus_pending = true;
            }
            CommandId::OpenSetup(section) => self.set_setup_section(Some(section)),
            CommandId::NewProject | CommandId::OpenProject => {
                self.project.show_new_project(id == CommandId::NewProject);
                self.set_setup_section(Some(SetupSection::Project));
            }
            CommandId::PluginManager => self.plugins.open(),
            CommandId::SystemDiagnostics => self.developer_diagnostics_open = true,
            CommandId::StartCapture => self.start(),
            CommandId::StopCapture => {
                if let Some(capture) = &mut self.capture {
                    capture.stop();
                }
            }
            CommandId::NextPage | CommandId::PreviousPage | CommandId::Page(_) => {
                let pages = self.project_pages.as_ref();
                if let Some(Ok(page)) = pages.map(|pages| pages.page_for(id)) {
                    let page = page.to_owned();
                    self.apply_page_command(canexus_project::WorkspaceCommand::SelectPage { page });
                }
            }
            CommandId::Macro(index) => {
                let macros = &self.shell_preferences.commands().macros;
                if let Some(item) = macros.get(usize::from(index)).cloned() {
                    self.start_macro(&item);
                }
            }
            CommandId::ProjectMacro(index) => {
                if let Some(item) = self.project_macros.get(index).cloned() {
                    self.start_macro(&item);
                }
            }
            // Ended above, like for every stop command.
            CommandId::StopMacro => {}
            CommandId::DiscardMeasurement => self.discard_open = true,
            CommandId::StartRecording => {
                if let Ok(manager) = &self.resource_manager {
                    self.recording.start_recording(manager.recorder_budget());
                }
            }
            CommandId::StopRecording => self.recording.stop_recording(),
            CommandId::OpenRecording => self.recording.request_open(),
            CommandId::OpenLastRecording => self.recording.open_last(),
            CommandId::SaveLayout => {
                if self.project.open_project().is_some() {
                    self.save_project_workspace();
                    return;
                }
                let path = self.layout_path.as_deref().expect("availability checked");
                self.layout_message = Some(
                    match workspace_layout::save_with_preferences(
                        path,
                        &self.layout,
                        &self.trace.columns,
                        &self.comparison_trace.columns,
                        (
                            Some(&self.trace.controls.preferences()),
                            Some(&self.comparison_trace.controls.preferences()),
                            Some(self.signals.plot_preferences()),
                        ),
                    ) {
                        Ok(()) => "Layout saved".into(),
                        Err(error) => format!("Unable to save layout: {error}"),
                    },
                );
            }
            CommandId::RestoreLayout => {
                if self.project.open_project().is_some() {
                    self.restore_project_workspace();
                    return;
                }
                let path = self.layout_path.as_deref().expect("availability checked");
                self.layout_message = Some(match workspace_layout::load(path) {
                    Ok(Some(saved)) => {
                        self.layout = saved.layout;
                        self.trace.columns = saved.trace_columns;
                        self.comparison_trace.columns = saved.comparison_columns;
                        apply_saved_trace_preferences(
                            &mut self.trace,
                            &mut self.comparison_trace,
                            saved.trace_preferences,
                            saved.comparison_preferences,
                        );
                        self.signals
                            .restore_plot_preferences(saved.plot_preferences.unwrap_or_default());
                        "Layout restored".into()
                    }
                    Ok(None) => "No saved layout".into(),
                    Err(error) => format!("Unable to restore layout: {error}"),
                });
            }
            CommandId::ResetPanels => {
                self.layout = default_layout();
                self.layout_message = None;
            }
            CommandId::ShowBusStatistics => {
                self.layout_message = Some(if self.layout.contains(&Panel::BusStatistics) {
                    "Bus Statistics is already open.".into()
                } else {
                    match self.layout.apply_with_permissions(
                        Action::Open {
                            panel: Panel::BusStatistics,
                            anchor: self.layout.panels().first().map(|panel| **panel),
                        },
                        panel_permissions,
                    ) {
                        Ok(_) => "Bus Statistics opened.".into(),
                        Err(error) => format!("Unable to open Bus Statistics: {error:?}"),
                    }
                });
            }
            CommandId::ShowAccessAudit => {
                self.layout_message = Some(
                    match self.layout.apply_with_permissions(
                        Action::Open {
                            panel: Panel::AccessAudit,
                            anchor: self.layout.panels().first().map(|panel| **panel),
                        },
                        panel_permissions,
                    ) {
                        Ok(_) => "Access & Audit opened.".into(),
                        Err(error) => format!("Unable to open Access & Audit: {error:?}"),
                    },
                );
            }
            CommandId::StopAllTransmit => {
                let link = self
                    .capture
                    .as_ref()
                    .filter(|capture| !capture.is_stopping())
                    .map(Capture::tx);
                self.send.stop_all(link.as_ref());
            }
            CommandId::FloatPanel(panel) => {
                let panel = self.resolve_command_panel(panel);
                let name = self.workspace_panel_name(panel);
                self.layout_message = Some(
                    match self.layout.apply_with_permissions(
                        Action::Float {
                            panel,
                            rect: [48.0, 64.0, 640.0, 420.0],
                        },
                        panel_permissions,
                    ) {
                        Ok(_) => format!("{name} floating."),
                        Err(error) => format!("Unable to float {name}: {error:?}"),
                    },
                );
            }
            CommandId::DockPanel(panel) => {
                let panel = self.resolve_command_panel(panel);
                let name = self.workspace_panel_name(panel);
                self.layout_message = Some(match dock_one_panel(&mut self.layout, panel) {
                    Ok(()) => {
                        self.dock_focus_pending = true;
                        format!("{name} docked.")
                    }
                    Err(error) => format!("Unable to dock {name}: {error:?}"),
                });
            }
            CommandId::DockFloatingPanels => {
                self.layout_message = Some(match dock_all_floating(&mut self.layout) {
                    Ok(()) => {
                        self.dock_focus_pending = true;
                        "Floating panels docked. Save the layout to keep this arrangement.".into()
                    }
                    Err(error) => format!("Unable to dock floating panels: {error:?}"),
                });
            }
        }
    }

    fn command_palette(&mut self, ctx: &egui::Context) {
        // `egui_wants_keyboard_input` includes every focused widget (buttons too).
        // Only text editors need to keep Ctrl/Command+K for their own editing.
        let editable_focused = ctx.text_edit_focused();
        let open_shortcut = (self.palette_open || !editable_focused)
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::K));
        if self.palette_open
            && (open_shortcut
                || ctx
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
        {
            self.close_command_palette(ctx);
            return;
        }
        if open_shortcut {
            request_command_palette(
                &mut self.palette_open,
                &mut self.palette_focus_pending,
                &mut self.palette_return_focus,
                ctx.memory(|memory| memory.focused()),
            );
        }
        let focus_search = std::mem::take(&mut self.palette_focus_pending);
        if !self.palette_open {
            return;
        }
        let focused = ctx.memory(|memory| memory.focused());
        let palette_has_focus =
            focus_search || palette_has_keyboard_focus(focused, &self.palette_focus_ids);
        let navigate_down = palette_has_focus
            && ctx
                .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
        let navigate_up = palette_has_focus
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
        let activate = palette_has_focus
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        let mut selected = None;
        let mut entries = Vec::new();
        let mut focus_ids = Vec::new();
        let mut keep_open = true;
        let available = self.palette_entries();
        let keymap = keymap::current(ctx);
        let width = (ctx.content_rect().width() - 48.0).clamp(280.0, 560.0);
        egui::Window::new("Command palette")
            .open(&mut keep_open)
            .id(egui::Id::unique("command-palette"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_TOP, [0.0, 40.0])
            .show(ctx, |ui| {
                design_system::native_scope(ui, |ui| {
                    ui.set_width(width);
                    let search = ui.add(
                        ds::line_edit(&mut self.palette_query)
                            .hint_text("Type a command")
                            .desired_width(f32::INFINITY)
                            .event_filter(egui::EventFilter {
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: true,
                                ..Default::default()
                            })
                            .id_salt("command-palette-search"),
                    );
                    focus_ids.push(search.id);
                    if focus_search {
                        search.request_focus();
                    }
                    let query_changed = search.changed();
                    let browsing = self.palette_query.trim().is_empty();
                    entries = command_palette::search(available, &self.palette_query);
                    if query_changed || focus_search || entries.is_empty() {
                        self.palette_selected = 0;
                    } else {
                        self.palette_selected = self.palette_selected.min(entries.len() - 1);
                        if navigate_down {
                            self.palette_selected = (self.palette_selected + 1) % entries.len();
                        }
                        if navigate_up {
                            self.palette_selected = self
                                .palette_selected
                                .checked_sub(1)
                                .unwrap_or(entries.len() - 1);
                        }
                    }
                    egui::ScrollArea::vertical()
                        .max_height((ctx.content_rect().height() - 180.0).clamp(120.0, 420.0))
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            if entries.is_empty() {
                                ds::empty_state(ui, "No matching command.");
                            }
                            let mut section = None;
                            for (index, item) in entries.iter().enumerate() {
                                if browsing && section != Some(item.category) {
                                    if section.is_some() {
                                        ui.add_space(6.0);
                                    }
                                    section = Some(item.category);
                                    project_ui::section_label(ui, item.category.label());
                                }
                                let detail = item.unavailable.unwrap_or(if browsing {
                                    ""
                                } else {
                                    item.category.label()
                                });
                                let highlighted = index == self.palette_selected;
                                let response = ui
                                    .push_id((item.category.label(), &item.label), |ui| {
                                        ds::command_row(
                                            ui,
                                            highlighted,
                                            &ds::CommandRow {
                                                icon: item.icon,
                                                label: &item.label,
                                                detail,
                                                shortcut: item.shortcut(&keymap).as_deref(),
                                                enabled: item.unavailable.is_none(),
                                            },
                                        )
                                    })
                                    .inner;
                                focus_ids.push(response.id);
                                if response.has_focus() {
                                    self.palette_selected = index;
                                }
                                if highlighted && (navigate_up || navigate_down || query_changed) {
                                    // The first entry also reveals its heading.
                                    let align = (index == 0).then_some(egui::Align::Max);
                                    response.scroll_to_me(align);
                                }
                                if response.clicked() {
                                    selected = Some(index);
                                }
                            }
                        });
                    ui.separator();
                    ui.weak("Search commands - Up/Down to select - Enter to run - Esc to close");
                });
            });
        self.palette_focus_ids = focus_ids;
        if !keep_open {
            self.close_command_palette(ctx);
            return;
        }
        // Resolved against the list after this frame's typing, so a fast Enter
        // runs the entry the new text selects.
        if let Some(entry) = selected
            .or(activate.then_some(self.palette_selected))
            .and_then(|index| entries.get(index))
            .filter(|entry| entry.unavailable.is_none())
        {
            let action = entry.action.clone();
            // Close first: the action may move the focus itself.
            self.close_command_palette(ctx);
            self.run_palette_action(action);
        }
    }

    /// Commands, other pages and addable widgets, with their availability.
    fn palette_entries(&self) -> Vec<command_palette::Entry> {
        let project_open = self.project.open_project().is_some();
        let mut entries =
            command_palette::command_entries(project_open, |id| self.command_availability(id));
        // The pages of the project are listed by their names.
        entries.retain(|entry| {
            let numbered =
                |action: &_| matches!(action, command_palette::Action::Command(CommandId::Page(_)));
            !numbered(&entry.action)
        });
        let macros = &self.shell_preferences.commands().macros;
        entries.extend(command_palette::macro_entries(macros, |id| {
            self.command_availability(id)
        }));
        let macros = self.project_macros.macros();
        entries.extend(command_palette::project_macro_entries(macros, |id| {
            self.command_availability(id)
        }));
        if let Some(pages) = self.project_pages.as_ref().filter(|_| project_open) {
            let busy = self
                .project
                .workspace_busy()
                .then_some("Wait for the project operation to finish.");
            entries.extend(pages.palette_entries(busy).into_iter().map(|mut entry| {
                // A widget that exists once per page is shown instead of refused.
                if let command_palette::Action::AddWidget(kind) = entry.action {
                    if let Some(panel) = pages
                        .only_panel(kind)
                        .filter(|_| pages.builtin_widget_unavailable(kind).is_some())
                        .filter(|panel| self.layout.contains(panel))
                    {
                        entry.action = command_palette::Action::ShowWidget(panel);
                        entry.label = entry.label.replacen("Add ", "Show ", 1);
                        entry.keywords.push_str(" add open");
                        entry.unavailable = None;
                    }
                }
                entry
            }));
        }
        entries
    }

    /// Runs a palette entry through the command or page path the menus use.
    fn run_palette_action(&mut self, action: command_palette::Action) {
        match action {
            command_palette::Action::Command(id) => self.execute_command(id),
            command_palette::Action::OpenPage(page) => {
                self.apply_page_command(canexus_project::WorkspaceCommand::SelectPage { page });
            }
            command_palette::Action::AddWidget(kind) => {
                let Some(pages) = &self.project_pages else {
                    return;
                };
                match pages.builtin_widget_command(kind) {
                    Ok(command) => self.apply_page_command(command),
                    Err(error) => self.layout_message = Some(error),
                }
            }
            command_palette::Action::ShowWidget(panel) => {
                self.next_dock.reveal(panel);
                if let Err(error) = self
                    .layout
                    .apply_with_permissions(Action::Activate { panel }, panel_permissions)
                {
                    self.layout_message = Some(format!("Unable to show the widget: {error:?}"));
                }
            }
        }
    }

    fn close_command_palette(&mut self, ctx: &egui::Context) {
        self.palette_open = false;
        self.palette_query.clear();
        self.palette_focus_pending = false;
        self.palette_focus_ids.clear();
        if let Some(previous_focus) = self.palette_return_focus.take() {
            match previous_focus {
                Some(id) => ctx.memory_mut(|memory| memory.request_focus(id)),
                None => {
                    if let Some(id) = ctx.memory(|memory| memory.focused()) {
                        ctx.memory_mut(|memory| memory.surrender_focus(id));
                    }
                }
            }
        }
    }

    /// Freezes or resumes one Trace view (0 primary, 1 comparison) from the
    /// live snapshot. The other view, capture and recording are untouched.
    fn toggle_freeze(&mut self, view: usize, live: &Snapshot) {
        if self.frozen[view].is_some() {
            self.frozen[view] = None;
            return;
        }
        let mut frozen = if view == 0 {
            live.clone()
        } else {
            live.comparison_view()
        };
        // A freeze taken while a search runs keeps the last finished page.
        let trace = if view == 0 {
            &mut self.trace
        } else {
            &mut self.comparison_trace
        };
        trace.query.patch_frozen(&mut frozen, view);
        trace.apply_clear(&mut frozen);
        self.frozen[view] = Some(frozen);
    }

    fn jump_to_live(&mut self, panel: Panel) {
        if let Some(trace) = self.extra_traces.get_mut(&panel) {
            trace.jump_to_live();
            return;
        }
        let view = usize::from(panel == Panel::ComparisonTrace);
        let trace = match panel {
            Panel::Trace => &mut self.trace,
            Panel::ComparisonTrace => &mut self.comparison_trace,
            Panel::Inspector
            | Panel::Diagnostics
            | Panel::Odx
            | Panel::Canopen
            | Panel::Signals
            | Panel::Plot
            | Panel::Send
            | Panel::Trigger
            | Panel::BusStatistics
            | Panel::AccessAudit
            | Panel::ProjectWidget(_) => return,
        };
        trace.jump_to_live();
        trace.reset_unseen();
        self.frozen[view] = None;
    }

    /// Shows the primary Trace page starting at a bookmarked sequence.
    fn show_sequence(&mut self, sequence: u64) {
        let panel = self.resolve_command_panel(Panel::Trace);
        if self.project_pages.is_none() || self.layout.contains(&panel) {
            self.show_sequence_in(panel, sequence);
        }
    }

    /// Pages the given Trace view to `sequence`, pausing Follow for that view
    /// only (shared by trigger jumps and bookmark jumps).
    fn show_sequence_in(&mut self, panel: Panel, sequence: u64) {
        if let Some(trace) = self.extra_traces.get_mut(&panel) {
            if self.layout.contains(&panel) {
                trace.show_sequence(sequence);
            }
            return;
        }
        if !matches!(panel, Panel::Trace | Panel::ComparisonTrace) {
            return;
        }
        let view = usize::from(panel == Panel::ComparisonTrace);
        let trace = if view == 1 {
            &mut self.comparison_trace
        } else {
            &mut self.trace
        };
        trace.reveal(sequence);
        trace.page_anchor = SequenceAnchor::AtOrAfter(sequence);
        trace.controls.get_mut(trace.mode).follow = false;
        self.frozen[view] = None;
    }

    /// Pages an independent chronological view without changing its filters
    /// or silently unfreezing it. The exact source/sequence is checked again
    /// when the asynchronous page is available.
    fn request_plot_jump(&mut self, snapshot: &Snapshot, request: (u64, RawEventId)) {
        let (generation, id) = request;
        self.request_frame_jump(snapshot, id, Some(generation));
    }

    /// Tells the view a jump came from how it went: the plot of `generation`,
    /// else the Bus Statistics.
    fn report_jump(&mut self, generation: Option<u64>, message: &str) {
        match generation {
            Some(_) => self.signals.report_link(message),
            None => self.timing_view.notice = Some(message.to_owned()),
        }
    }

    fn request_frame_jump(&mut self, snapshot: &Snapshot, id: RawEventId, generation: Option<u64>) {
        self.pending_plot_jump = None;
        if generation.is_some() && self.signals.data_generation() != generation {
            self.report_jump(
                generation,
                "Raw frame navigation cancelled; dataset changed.",
            );
            return;
        }
        let retained = snapshot
            .oldest
            .zip(snapshot.newest)
            .is_some_and(|(lo, hi)| (lo..=hi).contains(&id.sequence));
        if !retained {
            self.report_jump(
                generation,
                "Raw frame is outside retained Trace history. In a recording, jump to that \
                 time first.",
            );
            return;
        }
        if self.project_pages.is_some() {
            let panels = self.project_trace_panels();
            let target = panels.iter().copied().find(|panel| {
                trace_panel_visible(&self.layout, *panel)
                    && self
                        .extra_traces
                        .get(panel)
                        .is_some_and(extra_trace::ExtraTrace::can_page_for_plot)
            });
            if let Some(panel) = target {
                self.show_sequence_in(panel, id.sequence);
                self.pending_plot_jump = Some(PendingPlotJump {
                    panel,
                    id,
                    generation,
                    epoch: snapshot.epoch,
                    deadline: Instant::now() + Duration::from_secs(5),
                });
                self.report_jump(generation, "Loading exact raw frame…");
                return;
            }
            for panel in panels {
                if self
                    .extra_traces
                    .get_mut(&panel)
                    .is_some_and(|trace| trace.select_exact_plot_sample(id))
                {
                    self.inspector_source = panel;
                    self.report_jump(generation, "Exact raw frame selected in Trace Inspector.");
                    return;
                }
            }
            // A Trace behind another tab or on another page.
            let elsewhere = self
                .project_pages
                .as_ref()
                .and_then(|pages| pages.trace_for_frame(|panel| self.extra_traces.get(&panel)));
            let mut panel = elsewhere.and_then(|widget| self.reveal_widget(&widget));
            if panel.is_none() {
                panel = self.list_frames_in_a_trace();
            }
            if let Some(trace) = panel.and_then(|panel| self.extra_traces.get_mut(&panel)) {
                trace.catch_up(snapshot);
            }
            if let Some(panel) = panel.filter(|panel| self.extra_traces.contains_key(panel)) {
                self.show_sequence_in(panel, id.sequence);
                self.pending_plot_jump = Some(PendingPlotJump {
                    panel,
                    id,
                    generation,
                    epoch: snapshot.epoch,
                    deadline: Instant::now() + Duration::from_secs(5),
                });
                self.report_jump(generation, "Loading exact raw frame…");
                return;
            }
            self.report_jump(
                generation,
                "Open an unfiltered chronological Trace, resume it and clear any query to \
                 page to the frame.",
            );
            return;
        }
        let target = [Panel::Trace, Panel::ComparisonTrace]
            .into_iter()
            .find(|panel| {
                let view = usize::from(*panel == Panel::ComparisonTrace);
                let trace = if view == 0 {
                    &self.trace
                } else {
                    &self.comparison_trace
                };
                self.layout.contains(panel)
                    && trace.mode == TraceMode::Chronological
                    && self.frozen[view].is_none()
                    && snapshot.query[view].is_none()
                    && !has_active_filters(trace)
            });
        let Some(panel) = target else {
            // Frozen or filtered views may still inspect an exact frame already
            // in their displayed page, without changing filters or Follow.
            let primary = self.frozen[0].as_ref().unwrap_or(snapshot);
            let comparison = self.frozen[1]
                .clone()
                .unwrap_or_else(|| snapshot.comparison_view());
            if self.layout.contains(&Panel::Trace)
                && self.trace.select_exact_plot_sample(primary, id)
            {
                self.inspector_source = Panel::Trace;
                self.report_jump(generation, "Exact raw frame selected in Trace Inspector.");
                return;
            }
            if self.layout.contains(&Panel::ComparisonTrace)
                && self
                    .comparison_trace
                    .select_exact_plot_sample(&comparison, id)
            {
                self.inspector_source = Panel::ComparisonTrace;
                self.report_jump(
                    generation,
                    "Exact raw frame selected in Comparison Trace Inspector.",
                );
                return;
            }
            self.report_jump(
                generation,
                "Open an unfiltered chronological Trace, resume it and clear any query to \
                 page to the frame.",
            );
            return;
        };
        self.show_sequence_in(panel, id.sequence);
        self.pending_plot_jump = Some(PendingPlotJump {
            panel,
            id,
            generation,
            epoch: snapshot.epoch,
            deadline: Instant::now() + Duration::from_secs(5),
        });
        self.report_jump(generation, "Loading exact raw frame…");
    }

    /// Lets a Trace of this page that shows the latest frame per message list
    /// the single frames, if it can go to every one of them then.
    fn list_frames_in_a_trace(&mut self) -> Option<Panel> {
        let mut panels = self.project_trace_panels();
        panels.sort_by_key(|panel| !trace_panel_visible(&self.layout, *panel));
        let panel = panels.into_iter().find(|panel| {
            let trace = self.extra_traces.get(panel);
            self.layout.contains(panel)
                && trace.is_some_and(extra_trace::ExtraTrace::can_list_every_frame)
        })?;
        if !trace_panel_visible(&self.layout, panel) {
            let widget = self.project_pages.as_ref()?.widget_of(panel)?.to_owned();
            self.reveal_widget(&widget)?;
        }
        let trace = self.extra_traces.get_mut(&panel)?.trace_mut();
        trace.mode = TraceMode::Chronological;
        trace.expansion.clear_signal_focus();
        Some(panel)
    }

    /// Shows a widget of the main window; `None` if that is not possible.
    fn reveal_widget(&mut self, widget: &str) -> Option<Panel> {
        self.apply_page_action(project_pages::PageAction::Reveal(widget.to_owned()));
        let panel = self.project_pages.as_ref()?.panel_of(widget)?;
        trace_panel_visible(&self.layout, panel).then_some(panel)
    }

    /// Shows a frame of a Trace in a plot with one of its signals. A plot
    /// behind another tab or on another page is brought into view.
    fn show_frame_in_plot(&mut self, event: &Observed<CanFrame>) {
        let mut shown = self.signals.plot_for_frame(event);
        let elsewhere = self.project_pages.as_ref().filter(|_| shown.is_none());
        let other = elsewhere.and_then(|pages| {
            pages.plot_with(|binding| self.signals.binding_shows(binding, event))
        });
        // Without a signal of the message, any plot can show the time.
        let by_time = shown.is_none() && other.is_none();
        if by_time {
            shown = self.signals.plot_for_time();
        }
        let widget = self.project_pages.as_ref().and_then(|pages| {
            match shown {
                // Also a plot in a window of its own.
                Some(panel) if !self.layout.contains(&panel) => None,
                Some(panel) if trace_panel_visible(&self.layout, panel) => None,
                Some(panel) => pages.widget_of(panel).map(str::to_owned),
                None => other.or_else(|| pages.plot_with(|_| true)),
            }
        });
        let panel = match widget {
            Some(widget) => self.reveal_widget(&widget),
            None => shown,
        };
        self.signals.focus_frame_in(panel, event, by_time);
        if let Some(notice) = self.signals.frame_notice(event.id) {
            if let Some(trace) = self.selected_trace_mut() {
                trace.tools.notify(notice.to_owned());
            }
        }
    }

    /// The frame a Trace wants to be shown in the Bus Statistics.
    fn take_statistics_request(&mut self) -> Option<Observed<CanFrame>> {
        let extra = self.extra_traces.values_mut();
        [&mut self.trace, &mut self.comparison_trace]
            .into_iter()
            .chain(extra.map(extra_trace::ExtraTrace::trace_mut))
            .find_map(|trace| trace.show_in_statistics.take())
    }

    /// The section a Trace wants to be timed.
    fn take_section_request(&mut self) -> Option<timing_section::Bounds> {
        let extra = self.extra_traces.values_mut();
        [&mut self.trace, &mut self.comparison_trace]
            .into_iter()
            .chain(extra.map(extra_trace::ExtraTrace::trace_mut))
            .find_map(|trace| trace.time_section.take())
    }

    /// Times a section of the Trace in the Bus Statistics.
    fn time_section(
        &mut self,
        bounds: timing_section::Bounds,
        snapshot: &Snapshot,
        ctx: &egui::Context,
    ) {
        let dbc = self.signals.dbc_library().slots();
        self.timing_view.time(bounds, snapshot, dbc, ctx);
        self.show_statistics();
    }

    /// Brings the Bus Statistics into view with the message of `event`; adds
    /// the widget if the project has none.
    fn show_frame_in_statistics(&mut self, event: &Observed<CanFrame>) {
        let stats = self.replay_stats.as_ref().unwrap_or(&self.bus_stats);
        self.timing_view.focus(&stats.timing, event);
        self.show_statistics();
    }

    /// Brings the Bus Statistics into view, also on another page; adds the
    /// widget if the project has none.
    fn show_statistics(&mut self) {
        let elsewhere = self
            .project_pages
            .as_ref()
            .filter(|_| !self.layout.contains(&Panel::BusStatistics))
            .and_then(project_pages::ProjectPages::statistics_widget);
        match elsewhere {
            Some(widget) => {
                self.reveal_widget(&widget);
            }
            None => self.execute_command(CommandId::ShowBusStatistics),
        }
    }

    /// Whether the frames are still those of the request.
    fn jump_is_current(&self, request: &PendingPlotJump, snapshot: &Snapshot) -> bool {
        match request.generation {
            None => snapshot.epoch == request.epoch,
            generation => self.signals.data_generation() == generation,
        }
    }

    fn poll_plot_jump(&mut self, snapshot: &Snapshot) {
        let Some(request) = self.pending_plot_jump.take() else {
            return;
        };
        if matches!(request.panel, Panel::ProjectWidget(_)) {
            let anchor = SequenceAnchor::AtOrAfter(request.id.sequence);
            // A paused replay delivers the signals of another page again; the
            // frames stay the same.
            let same_frames = snapshot.epoch == request.epoch
                && (snapshot.replay.is_some() || self.jump_is_current(&request, snapshot));
            if !same_frames || !self.layout.contains(&request.panel) {
                self.report_jump(
                    request.generation,
                    "Raw frame navigation cancelled; dataset or Trace view changed.",
                );
                return;
            }
            let Some(extra) = self.extra_traces.get_mut(&request.panel) else {
                self.report_jump(
                    request.generation,
                    "Raw frame navigation cancelled; Trace was closed.",
                );
                return;
            };
            if !extra.can_page_for_plot() {
                self.report_jump(
                    request.generation,
                    "Raw frame navigation cancelled; Trace view changed.",
                );
                return;
            }
            let (trace, page, _) = extra.parts();
            if trace.page_anchor != anchor {
                self.report_jump(
                    request.generation,
                    "Raw frame navigation cancelled; Trace view changed.",
                );
                return;
            }
            if page.anchors[0] != anchor {
                if Instant::now() < request.deadline {
                    self.pending_plot_jump = Some(request);
                } else {
                    self.report_jump(
                        request.generation,
                        "Exact raw frame page was not available.",
                    );
                }
                return;
            }
            if trace.select_exact_plot_sample(page, request.id) {
                self.inspector_source = request.panel;
                self.report_jump(
                    request.generation,
                    "Exact raw frame selected in Trace Inspector.",
                );
            } else {
                self.report_jump(
                    request.generation,
                    "Exact raw frame unavailable in the retained page.",
                );
            }
            return;
        }
        let current = self.jump_is_current(&request, snapshot);
        let view = usize::from(request.panel == Panel::ComparisonTrace);
        let trace = if view == 0 {
            &mut self.trace
        } else {
            &mut self.comparison_trace
        };
        let anchor = SequenceAnchor::AtOrAfter(request.id.sequence);
        if !current
            || trace.page_anchor != anchor
            || trace.mode != TraceMode::Chronological
            || self.frozen[view].is_some()
            || snapshot.query[view].is_some()
            || !self.layout.contains(&request.panel)
            || has_active_filters(trace)
        {
            self.report_jump(
                request.generation,
                "Raw frame navigation cancelled; dataset or Trace view changed.",
            );
            return;
        }
        if snapshot.anchors[view] != anchor {
            if Instant::now() < request.deadline {
                self.pending_plot_jump = Some(request);
            } else {
                self.report_jump(
                    request.generation,
                    "Exact raw frame page was not available.",
                );
            }
            return;
        }
        let page = if view == 0 {
            snapshot.clone()
        } else {
            snapshot.comparison_view()
        };
        if trace.select_exact_plot_sample(&page, request.id) {
            self.inspector_source = request.panel;
            self.report_jump(
                request.generation,
                "Exact raw frame selected in Trace Inspector.",
            );
        } else {
            self.report_jump(
                request.generation,
                "Exact raw frame unavailable in the retained page.",
            );
        }
    }

    /// Runs a pending bookmark jump and saves changed bookmarks.
    fn apply_bookmark_requests(&mut self, snapshot: &Snapshot) {
        let bookmarks = Rc::clone(&self.trace.bookmarks);
        let request = bookmarks.borrow_mut().take_jump();
        if let Some(request) = request {
            let view = usize::from(request.panel == Panel::ComparisonTrace);
            // A frozen view keeps its freeze, and a whole-history query is
            // not paged by sequence: say so and leave Follow and freeze alone.
            if self.extra_traces.get(&request.panel).map_or_else(
                || self.frozen[view].is_some(),
                extra_trace::ExtraTrace::is_frozen,
            ) {
                bookmarks
                    .borrow_mut()
                    .notify_in(request.panel, request.frozen_text());
                bookmarks.borrow_mut().flush();
                return;
            }
            if self.extra_traces.get(&request.panel).map_or_else(
                || snapshot.query[view].is_some(),
                extra_trace::ExtraTrace::has_query,
            ) {
                bookmarks
                    .borrow_mut()
                    .notify_in(request.panel, request.query_text());
                bookmarks.borrow_mut().flush();
                return;
            }
            let retention = trace_bookmarks::Retention {
                ram_oldest: snapshot.oldest,
                ram_newest: snapshot.newest,
                spill_oldest: snapshot
                    .spill
                    .as_ref()
                    .and_then(|spill| spill.stats().oldest_sequence),
                replay: self.recording.is_offline_open(),
            };
            match trace_bookmarks::resolve(request.sequence, &retention) {
                trace_bookmarks::JumpTarget::Ram(sequence)
                | trace_bookmarks::JumpTarget::Spilled(sequence) => {
                    self.show_sequence_in(request.panel, sequence);
                }
                other => {
                    if let Some(text) = request.failure_text(other) {
                        bookmarks.borrow_mut().notify_in(request.panel, text);
                    }
                }
            }
        }
        bookmarks.borrow_mut().flush();
    }

    fn apply_view_change(&mut self, change: recording_ui::ViewChange) {
        match change {
            recording_ui::ViewChange::SourceSwitched => {
                self.reset_session_view();
                self.signals.reset_session();
                self.trace.bookmarks.borrow_mut().switch_scope(
                    self.recording.offline_identity().cloned().map_or(
                        trace_bookmarks::Scope::Live,
                        trace_bookmarks::Scope::Recording,
                    ),
                );
            }
            // A seek clears the replay window: old page anchors would be empty.
            recording_ui::ViewChange::Seeked => {
                for trace in self.extra_traces.values_mut() {
                    trace.rewind();
                }
                self.trace.page_anchor = SequenceAnchor::Latest;
                self.trace.edge_landing = None;
                self.comparison_trace.page_anchor = SequenceAnchor::Latest;
                self.comparison_trace.edge_landing = None;
                // The replay window changed; old comparison references are invalid.
                self.pending_plot_jump = None;
                self.trace.diff_reference = None;
                self.comparison_trace.diff_reference = None;
                self.trace.reset_unseen();
                self.comparison_trace.reset_unseen();
            }
        }
    }

    fn reset_session_view(&mut self) {
        for trace in self.extra_traces.values_mut() {
            trace.reset();
        }
        self.pending_plot_jump = None;
        for state in self.inspector_states.values_mut() {
            state.pin = None;
        }
        self.trace.cleared = None;
        self.comparison_trace.cleared = None;
        self.trace.selected = None;
        self.comparison_trace.selected = None;
        self.trace.diff_reference = None;
        self.comparison_trace.diff_reference = None;
        for trace in [&mut self.trace, &mut self.comparison_trace] {
            trace.change_marks.clear();
            trace.shown_payloads.clear();
        }
        self.trace.expansion.clear();
        self.comparison_trace.expansion.clear();
        self.trace.tools.reset_session();
        self.comparison_trace.tools.reset_session();
        self.trace.bus_events.selected = None;
        self.comparison_trace.bus_events.selected = None;
        self.trace.jump_to_live_pending = false;
        self.comparison_trace.jump_to_live_pending = false;
        self.trace.reset_unseen();
        self.comparison_trace.reset_unseen();
        self.trace.page_anchor = SequenceAnchor::Latest;
        self.trace.edge_landing = None;
        self.comparison_trace.page_anchor = SequenceAnchor::Latest;
        self.comparison_trace.edge_landing = None;
        self.inspector_source = Panel::Trace;
        self.refresh_project_trace_source();
        self.frozen = [None, None];
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, _: &mut egui::RawInput) {
        craft_next_host::before_input(ctx);
    }

    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let allow_close = self.project.open_project().is_none()
            || self.workspace_allow_close
            || (!self.project_workspace_dirty()
                && !self.project.workspace_busy()
                && !self.project.navigation_busy()
                && !self.project.personal_busy());
        if craft_next_host::close_guard(ctx, allow_close) {
            self.workspace_exit_pending = true;
            ctx.request_repaint();
        }
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        // eframe's default clear is translucent black, including in Light mode.
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.native_dialogs.poll();
        self.next_dock.begin_pass(ui.ctx(), frame);
        keymap::install(ui.ctx(), self.shell_preferences.commands());
        // Before the views, so that Ctrl+Shift+K does not also open the palette.
        if !self.shell_preferences.reads_key() {
            keymap::note(ui.ctx());
        }
        if design_system::text_scale_keys(ui.ctx()) {
            self.shell_preferences.remember_appearance(ui.ctx());
        }
        if self.project_first {
            self.shell_preferences.tick(ui.ctx());
        }
        if self.project_first
            && self
                .shell_preferences
                .settings_window(ui.ctx(), self.project.open_project().is_some())
        {
            self.execute_command(CommandId::PluginManager);
        }
        if !self.about_open
            && !self.discard_open
            && !self.shell_preferences.settings_open()
            && !self.plugins.confirmation_open()
            && (!self.project_first || self.project.open_project().is_some())
        {
            self.command_palette(ui.ctx());
        }
        self.plugins.poll(ui.ctx());
        if self.project.is_creating() {
            self.project
                .set_folder_registrations(self.plugins.folder_registrations());
        }
        if self.sync_trace_providers() {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
        self.sync_trace_measurements();
        let selected = self.selected_trace_mut().and_then(|trace| trace.selected);
        self.timing_view.selected = selected;
        let discovery_completed = self.hardware.poll();
        if self.hardware.is_discovering() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        let recording_base = self.recording.directory().to_owned();
        if self.spill.tick(ui.ctx(), &recording_base) {
            for trace in self.extra_traces.values_mut() {
                trace.reset();
            }
            self.spill_pager.invalidate();
            self.trace.query.reset();
            self.comparison_trace.query.reset();
        }
        if let Some(capture) = &self.capture {
            // Includes the final snapshot published when the capture ends.
            capture.configure_message_timing(
                self.signals.dbc_library().slots(),
                self.timing_view.choice.timeout,
            );
            self.bus_stats = capture.bus_statistics();
            if let Some((started, elapsed)) = &mut self.measurement_time {
                if !capture.is_stopping() {
                    *elapsed = started.elapsed();
                    // The status bar counts seconds also on a silent bus.
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }
            }
            self.canopen_live = capture.canopen_snapshot();
            self.canopen_read = capture.tx().canopen_status();
        }
        self.replay_stats = self
            .recording
            .offline_statistics(
                self.signals.dbc_library().slots(),
                self.timing_view.choice.timeout,
            )
            .filter(|_| self.capture.is_none());
        if self.capture.as_ref().is_some_and(Capture::is_finished) {
            // The final snapshot may have been published after the fetch above.
            if let Some(capture) = &self.capture {
                self.bus_stats = capture.bus_statistics();
                self.canopen_live = capture.canopen_snapshot();
                self.canopen_read = capture.tx().canopen_status();
            }
            self.capture = None;
            self.plugins.set_capture(None);
        }
        let capture_running = self.capture.as_ref().is_some_and(|c| !c.is_stopping());
        if let Some(change) = self.recording.tick(self.capture.is_some()) {
            self.apply_view_change(change);
        }
        let replay = self.replay_stats.as_mut();
        for stats in replay.into_iter().chain([&mut self.bus_stats]) {
            stats.timing.period = self.timing_view.choice.period;
        }
        // Decode either the live capture or the open replay, never both.
        let project_changed = if let Some(dbcs) = self.project.poll() {
            self.signals.apply_project_dbcs(dbcs);
            self.canopen_sources.refresh();
            self.plugins.set_project(self.project.open_project());
            self.install_open_project_workspace();
            if self.project_first && self.setup_section == Some(SetupSection::Project) {
                self.set_setup_section(None);
            }
            true
        } else {
            false
        };
        if self.project.personal_busy() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        self.follow_project_channels();
        // Frames of a deleted generator widget or page must not stay on the bus.
        let live_tx = self.capture.as_ref().map(Capture::tx);
        let pages = self.project_pages.as_ref();
        self.generators.stop_removed(live_tx.as_ref(), |widget| {
            pages.is_some_and(|pages| pages.contains_widget(widget))
        });
        let generator_rows = match pages.filter(|_| self.trigger.is_editing()) {
            Some(pages) => self.generators.trigger_rows(&pages.generators()),
            None => Vec::new(),
        };
        // A minimized widget that still sends says so (REQ-UX-028).
        let mut sending = generator_panel::ActiveJobs::new();
        if let (Some(tx), Some(pages)) = (&live_tx, pages) {
            self.generators.count_active(
                tx,
                pages.minimized(canexus_project::interactive_generator::WIDGET_KIND),
                &mut sending,
            );
            for widget in pages.minimized("builtin.send") {
                let jobs = tx.transmit_jobs();
                if jobs > 0 {
                    sending.insert(widget.to_owned(), jobs);
                }
            }
        }
        // Creation may already have completed read-only discovery on its worker.
        // Adopt that snapshot; otherwise refresh discovery for an opened project
        // with logical channels. Neither discovery nor mapping starts capture.
        let initial_discovery = self.project.take_initial_discovery();
        if self.capture.is_none() {
            if let Some(found) = initial_discovery {
                self.hardware.adopt(found);
                self.project
                    .offer_auto_mapping(self.hardware.discovered_channels());
            } else if project_changed
                && self
                    .project
                    .open_project()
                    .is_some_and(|project| !project.definition.channels.is_empty())
            {
                self.hardware.start_discovery();
                ui.ctx().request_repaint_after(Duration::from_millis(50));
            } else if discovery_completed {
                self.project
                    .offer_auto_mapping(self.hardware.discovered_channels());
            }
        }
        // A saved DBC list or scope edit re-imports the project DBCs only.
        if let Some(dbcs) = self.project.take_saved_dbcs() {
            self.signals.apply_project_dbcs(dbcs);
        }
        // Opt-in scripts during a replay (DEV-042); a live capture takes
        // precedence.
        let replay_scripts = self
            .recording
            .offline_scripts(self.capture.is_none() && self.project.scripts_during_replay());
        self.project.poll_scripts(
            self.capture
                .as_ref()
                .filter(|capture| !capture.is_stopping())
                .and_then(Capture::live_service)
                .or(replay_scripts),
            self.capture.is_some(),
            self.signals.dbc_library(),
            &self.canopen_sources,
            ui.ctx(),
        );
        self.observe_write_console();
        self.project
            .set_script_console_mirror(self.write_console.view.mirror_scripts);
        let console = &mut self.write_console.console;
        self.project
            .drain_script_console(&mut |severity, source, text| {
                console.push(severity, source, text)
            });
        if self.project_first && self.project.open_project().is_none() {
            self.command_shortcuts(ui.ctx());
            // Never go on in the next project.
            self.stop_macro("the project was closed");
            self.update_window_title(ui.ctx(), false);
            design_system::native_scope(ui, |ui| {
                ds::chrome(ui, ChromeKind::Menu, |ui| self.launcher_menu_bar(ui));
            });
            egui::Panel::bottom("launcher-status").show(ui, |ui| {
                design_system::native_scope(ui, |ui| {
                    ds::chrome(ui, ChromeKind::StatusBar, |ui| self.launcher_status(ui));
                });
            });
            match self.project.welcome(ui) {
                Some(project_ui::WelcomeAction::Settings) => self.shell_preferences.open_settings(),
                Some(project_ui::WelcomeAction::About) => self.execute_command(CommandId::About),
                None => {}
            }
            if self.project.take_demo_requested() && self.capture.is_none() {
                self.hardware.clear_project_modes();
                self.source_choice = SourceChoice::VirtualVehicle;
            }
            self.about_dialog(ui.ctx());
            if self.project.is_loading() {
                ui.ctx().request_repaint_after(Duration::from_millis(30));
            }
            self.native_dialogs.show(ui.ctx(), Some(frame));
            return;
        }
        self.command_shortcuts(ui.ctx());
        self.advance_macro(ui.ctx());
        if let Some((submitted, saved)) = self.project.take_workspace_merge() {
            if self.sync_project_page().is_ok()
                && self
                    .project_pages
                    .as_mut()
                    .is_some_and(|pages| !pages.dirty(submitted.as_ref()))
            {
                if let Some(pages) = &mut self.project_pages {
                    match pages.restore_saved(saved) {
                        Ok((layout, views)) => {
                            self.install_workspace_page(layout, views, true);
                            self.project.acknowledge_workspace_merge();
                            self.layout_message =
                                Some("Independent external page edits merged".into());
                        }
                        Err(error) => {
                            self.layout_message = Some(format!(
                                "Merged layout saved but cannot be displayed: {error}"
                            ))
                        }
                    }
                }
            } else {
                self.layout_message = Some(
                    "Merged layout saved; newer local edits retained. Restore saved layout to resolve before saving again.".into(),
                );
            }
        }
        // Invalidate ephemeral project modes even when Device setup is hidden.
        if self.source_choice == SourceChoice::Vector && self.project.hardware_setup().is_err() {
            self.hardware.clear_project_modes();
        }
        if let Some(disabled) = self.project.take_dbc_overrides() {
            self.signals.set_project_dbc_overrides(disabled);
        }
        self.trace_presets
            .follow(self.project.open_project(), self.project.trace_presets());
        for (id, table) in self.trace_presets.take_shared_changes() {
            let result = self.project.stage_trace_preset(&id, table);
            self.trace_presets.shared_accepted(result);
        }
        self.project_macros
            .follow(self.project.open_project(), self.project.macros());
        for (id, table) in self.project_macros.take_changes() {
            let result = self.project.stage_macro(&id, table);
            self.project_macros.accepted(result);
        }
        self.project.follow_symbol_favorites();
        self.canopen.follow_favorites(self.project.open_project());
        self.signals.poll();
        self.signals.set_measuring(capture_running);
        self.update_canopen_sources();
        self.signals
            .set_active_origin(if self.recording.is_offline_open() {
                signal_store::FeedOrigin::Replay
            } else {
                signal_store::FeedOrigin::Live
            });
        // An open offline recording replaces the live snapshot as the Trace source.
        let offline = self.recording.offline_snapshot();
        let mut snapshot = offline
            .clone()
            .unwrap_or_else(|| self.output.lock().expect("trace snapshot").clone());
        if self.capture.is_none() && offline.is_none() {
            let anchors = *self.page_requests.lock().expect("Trace page requests");
            match snapshot.refresh_archive_pages(anchors) {
                Ok(true) => *self.output.lock().expect("trace snapshot") = snapshot.clone(),
                Ok(false) => {}
                Err(error) => self.error = Some(error),
            }
        }
        if self.plugins.observe(&snapshot.transfers.external) {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
        let raw_snapshot = snapshot.clone();
        self.spill_pager.sync(
            &mut snapshot,
            [self.trace.page_anchor, self.comparison_trace.page_anchor],
            Some(ui.ctx()),
        );
        // Raw retained rows before a query replaces the page (Fixed shows one
        // row per identity, which can be fewer than the preview threshold).
        let raw_rows = snapshot.rows.len();
        self.refresh_project_trace_source();
        let dbc_slots = self.signals.dbc_library().slots();
        for (index, trace) in [&mut self.trace, &mut self.comparison_trace]
            .into_iter()
            .enumerate()
        {
            if self.project_pages.is_some() {
                trace.query.reset();
                trace.query_active = false;
                continue;
            }
            // The two views share the snapshot but are cleared separately.
            let mut view = snapshot.clone();
            trace.apply_clear(&mut view);
            let mode = trace.mode;
            let controls = trace.controls.get(mode);
            let input = trace_query_view::SyncInput {
                controls,
                mode,
                delta_visible: trace.delta_drawn(),
                dbc: dbc_slots,
                follow_tail: mode == TraceMode::Chronological
                    && controls.follow
                    && controls.sort == Column::Sequence
                    && !controls.descending,
                frozen: self.frozen[index].is_some(),
                first_visible: trace.first_visible(),
            };
            trace.query.sync(&input, &mut view, index, Some(ui.ctx()));
            if index == 0 {
                snapshot.rows = view.rows;
            } else {
                snapshot.comparison_rows = view.comparison_rows;
            }
            snapshot.query[index] = view.query[index].take();
            snapshot.gaps[index] = std::mem::take(&mut view.gaps[index]);
            // A query taking over replaces the sequence page and its
            // unseen-event reference.
            let active = snapshot.query[index].is_some();
            if active && !trace.query_active {
                trace.page_anchor = SequenceAnchor::Latest;
                trace.reset_unseen();
            }
            trace.query_active = active;
        }
        let pages = self.project_pages.as_ref();
        let maximized_panel = pages.and_then(|pages| pages.maximized_panel(&self.layout));
        let visible = |panel| {
            maximized_panel.map_or_else(
                || trace_panel_visible(&self.layout, panel),
                |maximized| maximized == panel,
            )
        };
        self.extra_traces
            .retain(|panel, _| pages.is_some_and(|pages| pages.contains_dynamic_panel(*panel)));
        for (panel, trace) in &mut self.extra_traces {
            if (self.layout.contains(panel)
                && (visible(*panel)
                    || pages.is_some_and(|pages| {
                        pages.bindings.iter().any(|binding| {
                            binding.follows_trace()
                                && visible(binding.panel())
                                && self
                                    .inspector_states
                                    .get(&binding.panel())
                                    .map_or(self.inspector_source, |state| {
                                        state.source(self.inspector_source)
                                    })
                                    == *panel
                        })
                    })))
                || pages.is_some_and(|pages| {
                    pages.detached_trace_visible(*panel, &self.inspector_states)
                })
                || (pages.is_some_and(|pages| pages.contains_visible_panel(&self.layout, *panel))
                    && self
                        .pending_plot_jump
                        .as_ref()
                        .is_some_and(|request| request.panel == *panel))
            {
                trace.sync(&raw_snapshot, dbc_slots, ui.ctx());
            } else {
                trace.deactivate();
            }
        }
        self.poll_plot_jump(&snapshot);
        self.signals.poll_frame_link(ui.ctx());
        // The preview is ready once enough frames were captured and, after the
        // capture stopped, the primary view's query (if any) has settled.
        let query_settled = snapshot.query[0].as_ref().is_none_or(|query| {
            query.state.searching.is_none()
                && !query.state.loading_page
                && !snapshot.rows.is_empty()
        });
        let preview_frame = self.preview
            && !self.preview_ready
            && raw_rows >= 16
            && (self.capture.is_some() || query_settled);
        if preview_frame {
            if let Some(capture) = &mut self.capture {
                capture.stop();
            } else {
                self.trace.selected = snapshot
                    .rows
                    .iter()
                    .rev()
                    .find(|row| row.value.flags().format == CanFormat::Fd)
                    .copied();
            }
        }
        let recorder_budget = self
            .resource_manager
            .as_ref()
            .ok()
            .map(ResourceManager::recorder_budget);
        let native_widgets = self.plugins.widget_types();
        let menu_page_command = if self.project_first {
            design_system::native_scope(ui, |ui| {
                ds::chrome(ui, ChromeKind::Menu, |ui| {
                    self.menu_bar(ui, &native_widgets)
                })
                .inner
            })
            .inner
        } else {
            self.menu_bar(ui, &native_widgets)
        };
        if self.project_first {
            design_system::native_scope(ui, |ui| {
                ds::chrome(ui, ChromeKind::GlobalToolbar, |ui| {
                    self.project_toolbar(ui, capture_running, recorder_budget.clone());
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.strong("Measurement");
                ui.separator();
                self.source_control(ui, false);
                let start_reason = self.command_availability(CommandId::StartCapture);
                let start = ui.add_enabled(
                    start_reason.is_none(),
                    icon_button(ToolbarIcon::Start, "Start"),
                );
                if let Some(reason) = start_reason {
                    start.on_disabled_hover_text(reason);
                } else if start.clicked() {
                    self.execute_command(CommandId::StartCapture);
                }
                let stop_reason = self.command_availability(CommandId::StopCapture);
                let stop = ui.add_enabled(
                    stop_reason.is_none(),
                    icon_button(ToolbarIcon::Stop, "Stop"),
                );
                if let Some(reason) = stop_reason {
                    stop.on_disabled_hover_text(reason);
                } else if stop.clicked() {
                    self.execute_command(CommandId::StopCapture);
                }
                let discard_reason = self.command_availability(CommandId::DiscardMeasurement);
                let discard = ui.add_enabled(
                    discard_reason.is_none(),
                    icon_button(ToolbarIcon::Delete, DISCARD_LABEL),
                );
                if let Some(reason) = discard_reason {
                    discard.on_disabled_hover_text(reason);
                } else if discard.clicked() {
                    self.execute_command(CommandId::DiscardMeasurement);
                }
                self.recording
                    .capture_controls(ui, capture_running, recorder_budget.clone());
                // The originating tab or Dock button may have disappeared. Return
                // keyboard focus to a stable root control after a successful redock.
                let restore_focus = std::mem::take(&mut self.dock_focus_pending);
                if restore_focus {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                let (_, commands_clicked) = commands_toolbar_button(ui, restore_focus);
                if let Some(button_id) = commands_clicked {
                    if self.palette_open {
                        self.close_command_palette(ui.ctx());
                    } else {
                        request_command_palette(
                            &mut self.palette_open,
                            &mut self.palette_focus_pending,
                            &mut self.palette_return_focus,
                            Some(button_id),
                        );
                    }
                }
                ui.separator();
                self.theme_menu(ui);
            });
        }
        if !self.project_first {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.strong("Workspace");
                self.layout_controls(ui);
                if ui
                    .add(icon_button(ToolbarIcon::Plugin, "Plugins"))
                    .clicked()
                {
                    self.execute_command(CommandId::PluginManager);
                }
                ui.separator();
                ui.strong("Setup");
                let restore_focus = self.setup_restore_focus.take();
                for section in SetupSection::ALL {
                    let response = ui
                        .button(section.action())
                        .on_hover_text("Open or close this configuration tab");
                    if restore_focus == Some(section) {
                        response.request_focus();
                    }
                    if response.clicked() {
                        let target = (self.setup_section != Some(section)).then_some(section);
                        self.set_setup_section(target);
                    }
                }
            });
        }
        if let Some(pages) = &self.project_pages {
            if !self.project.workspace_busy() {
                self.plugins.prune_docked(pages.model());
            }
        }
        let page_command = if self.project_first {
            None
        } else {
            let busy = self.project.workspace_busy();
            self.project_pages.as_mut().and_then(|pages| {
                ui.add_enabled_ui(!busy, |ui| pages.controls(ui, &native_widgets, &sending))
                    .inner
            })
        };
        if self.workspace_panels_open && self.project.open_project().is_none() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Panels");
                    self.panel_controls(ui);
                });
            });
        }
        if let Some(command) = self
            .project_pages
            .as_mut()
            .and_then(|pages| pages.widget_dialog(ui.ctx()))
        {
            self.apply_page_command(command);
        }
        self.plugins.window(ui.ctx());
        self.update_ecu_measurements(ui.ctx(), &snapshot);
        self.signal_picker_window(ui.ctx());
        self.setup_window(ui.ctx(), &snapshot);
        self.recording.dialogs(ui.ctx());
        self.developer_diagnostics_window(ui.ctx(), &snapshot);
        self.recording.open_status(ui);
        if self.source_choice == SourceChoice::Vector && self.capture.is_none() {
            if let Err(reason) = self.hardware_request() {
                ui.colored_label(ui.visuals().warn_fg_color, reason);
            }
        }
        if let Some(change) = self.recording.replay_bar(ui) {
            self.apply_view_change(change);
        }
        if self.project_first {
            egui::Panel::bottom("application-status").show(ui, |ui| {
                design_system::native_scope(ui, |ui| {
                    ds::chrome(ui, ChromeKind::StatusBar, |ui| {
                        self.application_status_bar(ui, &snapshot);
                    });
                });
            });
        } else {
            self.measurement_status(ui, &snapshot);
            ui.separator();
        }
        let page_command = if self.project_first {
            let busy = self.project.workspace_busy();
            self.project_pages.as_mut().and_then(|pages| {
                egui::Panel::bottom("application-pages")
                    .show(ui, |ui| {
                        ui.add_enabled_ui(!busy, |ui| pages.controls(ui, &native_widgets, &sending))
                            .inner
                    })
                    .inner
            })
        } else {
            page_command
        };
        if self.project_first {
            self.shell_preferences.tick(ui.ctx());
        }
        let page_command = menu_page_command.or(page_command);
        // Only a running, not yet stopping capture can transmit.
        let tx = self
            .capture
            .as_ref()
            .filter(|capture| !capture.is_stopping())
            .map(Capture::tx);
        if tx.is_none() {
            self.send.reset_session();
        }
        self.diagnostics.update_sampling(
            ui,
            &raw_snapshot,
            tx.as_ref(),
            &mut self.project,
            &mut self.signals,
        );
        let live_trigger_link = self
            .capture
            .as_ref()
            .filter(|capture| !capture.is_stopping())
            .map(Capture::triggers);
        // Opt-in replay evaluation (DEV-041); a live capture takes precedence.
        let replay_trigger_link = self
            .recording
            .offline_triggers(live_trigger_link.is_none() && self.trigger.replay_enabled());
        self.trigger
            .set_replay_source(replay_trigger_link.is_some());
        let trigger_link = live_trigger_link.or(replay_trigger_link);
        if let Some(capture) = &self.capture {
            self.trigger_last = Some(capture.triggers());
        } else if let Some(link) = &trigger_link {
            self.trigger_last = Some(link.clone());
        }
        let changes = self
            .signals
            .follow_computed(self.project.open_project(), self.project.computed());
        for (id, table) in changes {
            let result = self.project.stage_computed(&id, table);
            self.signals.computed_accepted(&id, result);
        }
        if self.trigger.take_pick_request() {
            self.signals.pick_for_trigger(true);
        } else if !self.trigger.is_picking() {
            self.signals.pick_for_trigger(false);
        }
        if let Some(signal) = self.signals.take_trigger_signal() {
            self.trigger.picked(signal);
        }
        let changes = self
            .project
            .open_project()
            .map(|project| {
                let mut names = trigger_panel::project::Names {
                    project: generator_panel::Project::new(
                        project,
                        self.signals.dbc_library().slots(),
                    ),
                    generators: &mut self.generators,
                    values: &|input| self.signals.value_signal(input),
                };
                self.trigger
                    .follow_project(self.project.triggers(), &mut names)
            })
            .unwrap_or_default();
        for (id, table) in changes {
            let result = self.project.stage_trigger(&id, table);
            self.trigger.change_accepted(&id, result);
        }
        // Trigger actions reach the worker and the recorder even while the
        // Send and Trigger tabs are hidden.
        self.send.publish_jobs(tx.as_ref());
        let tx_after = tx.clone();
        self.trigger
            .sync(trigger_link.as_ref(), self.trigger_last.as_ref());
        if let Some(link) = &trigger_link {
            for request in link.take_logging() {
                let outcome = match request.kind {
                    trigger_host::LoggingKind::Start => self.recording.trigger_start(
                        capture_running,
                        recorder_budget.clone(),
                        request.origin.at,
                    ),
                    trigger_host::LoggingKind::Stop => self.recording.trigger_stop(),
                };
                self.trigger.report_logging(request, outcome);
            }
            for request in link.take_scripts() {
                let outcome = match self.trigger.script_expression(request.script) {
                    Some(expression) => self.project.start_script_for_trigger(&expression),
                    None => trigger_host::ScriptOutcome::NotFound,
                };
                self.trigger.report_script(request, outcome);
            }
        }
        self.trigger
            .set_project_scripts(self.project.script_expressions());
        // The worker publishes bounded service snapshots only while the panel is visible.
        let service_link = self
            .capture
            .as_ref()
            .filter(|capture| !capture.is_stopping())
            .map(Capture::service);
        if let Some(link) = &service_link {
            link.set_visible(false);
        }
        let canopen_service = self
            .capture
            .as_ref()
            .filter(|capture| !capture.is_stopping())
            .and_then(Capture::live_service);
        let mut trigger_jump = None;
        let mut plot_jump = None;
        let mut jump_to_live = None;
        let mut freeze_toggle = None;
        let mut clear_request = None;
        let frozen = [self.frozen[0].is_some(), self.frozen[1].is_some()];
        for (trace, frozen) in [&mut self.trace, &mut self.comparison_trace]
            .into_iter()
            .zip(frozen)
        {
            trace.refresh_unseen(frozen, &snapshot);
        }
        let cleared_view = (self.frozen[0].is_none() && self.trace.cleared.is_some()).then(|| {
            let mut view = snapshot.clone();
            self.trace.apply_clear(&mut view);
            view
        });
        let shown = self.frozen[0]
            .as_ref()
            .or(cleared_view.as_ref())
            .unwrap_or(&snapshot);
        let comparison_snapshot = self.frozen[1].clone().unwrap_or_else(|| {
            let mut view = snapshot.comparison_view();
            self.comparison_trace.apply_clear(&mut view);
            view
        });
        let has_detached_pages = self
            .project_pages
            .as_ref()
            .is_some_and(|pages| !pages.detached.is_empty());
        let monitor_update =
            self.native_monitors
                .poll(frame, ui.ctx(), &mut self.layout, has_detached_pages);
        if monitor_update.recovered > 0 {
            self.layout_message = Some(format!(
                "Recovered {} floating window(s) onto a connected display.",
                monitor_update.recovered
            ));
        }
        let dock_id = self.project_pages.as_ref().map_or_else(
            || egui::Id::unique("analysis-workspace"),
            project_pages::ProjectPages::dock_id,
        );
        let maximized_panel = self
            .project_pages
            .as_ref()
            .and_then(|pages| pages.maximized_panel(&self.layout));
        let project_page = self
            .project_pages
            .as_ref()
            .filter(|pages| pages.has_root_pages())
            .map(|pages| pages.model().active_page().to_owned());
        let mut widget_chrome_action = None;
        let configuration_locked = self.configuration_locked();
        macro_rules! make_panels {
            ($bindings:expr, $model:expr, $page:expr, $max:expr, $chrome:expr, $inspector:expr, $canopen:expr) => {
                Panels {
                    snapshot: shown,
                    extra_traces: &mut self.extra_traces,
                    raw_snapshot: &raw_snapshot,
                    plugins: &mut self.plugins,
                    project: &mut self.project,
                    measurement_configuration_locked: configuration_locked,
                    measurement_model: $model,
                    hardware: &mut self.hardware,
                    uses_hardware: self.source_choice == SourceChoice::Vector,
                    project_bindings: $bindings,
                    project_page: $page,
                    maximized_panel: $max,
                    widget_chrome_action: $chrome,
                    comparison_snapshot: &comparison_snapshot,
                    frozen,
                    primary: &mut self.trace,
                    comparison: &mut self.comparison_trace,
                    inspector_source: $inspector,
                    inspector_states: &mut self.inspector_states,
                    presets: &mut self.trace_presets,
                    jump_to_live: &mut jump_to_live,
                    freeze_toggle: &mut freeze_toggle,
                    clear_request: &mut clear_request,
                    diagnostics: &mut self.diagnostics,
                    canopen: $canopen,
                    canopen_live: &self.canopen_live,
                    canopen_capture_active: capture_running,
                    canopen_read: &self.canopen_read,
                    canopen_service: canopen_service.clone(),
                    signals: &mut self.signals,
                    send: &mut self.send,
                    tx: tx.clone(),
                    trigger: &mut self.trigger,
                    trigger_link: trigger_link.clone(),
                    trigger_last: self.trigger_last.clone(),
                    trigger_jump: &mut trigger_jump,
                    plot_jump: &mut plot_jump,
                    bus_stats: self.replay_stats.as_ref().unwrap_or(&self.bus_stats),
                    bus_stats_capture_active: capture_running,
                    timing_view: &mut self.timing_view,
                    write_console: &mut self.write_console,
                    generators: &mut self.generators,
                    generator_rows: &generator_rows,
                    service: service_link.clone(),
                }
            };
        }

        let empty_work_area = self
            .project_pages
            .as_ref()
            .filter(|pages| self.project_first && pages.root_empty_hint().is_some())
            .is_some();
        let mut empty_work_area_action = None;
        let next_layout = {
            let (model, bindings) = self
                .project_pages
                .as_mut()
                .map(project_pages::ProjectPages::render_parts)
                .unzip();
            let mut panels = make_panels!(
                bindings,
                model,
                project_page.as_deref(),
                maximized_panel,
                &mut widget_chrome_action,
                &mut self.inspector_source,
                &mut self.canopen
            );
            if let Some(panel) = maximized_panel {
                ui.push_id((dock_id, "maximized", panel), |ui| panels.body(ui, &panel));
                None
            } else {
                let work_area = ui.available_rect_before_wrap();
                let drawn =
                    self.next_dock
                        .show(ui, dock_id, &self.layout, &mut panels, &monitor_update);
                if empty_work_area {
                    // Shown after the dock so its background cannot cover the first actions.
                    let busy = self.project.workspace_busy();
                    let card = egui::Rect::from_center_size(
                        work_area.center(),
                        egui::vec2(work_area.width().min(560.0), 160.0),
                    );
                    empty_work_area_action = self.project_pages.as_ref().and_then(|pages| {
                        ui.scope_builder(egui::UiBuilder::new().max_rect(card), |ui| {
                            pages.empty_work_area(ui, busy)
                        })
                        .inner
                    });
                }
                match drawn {
                    Ok(drawn) => {
                        if let Some(error) = drawn.error {
                            self.layout_message = Some(error);
                        }
                        drawn.replacement
                    }
                    Err(error) => {
                        ui.label(&error);
                        self.layout_message = Some(error);
                        None
                    }
                }
            }
        };
        let mut detached_commands = Vec::new();
        let mut detached_changed = false;
        let mut geometries = Vec::new();
        if let Some(pages) = &mut self.project_pages {
            let model = pages.model().clone();
            let namespace = pages.window_namespace();
            let placement = pages.windows().clone();
            let personal = pages.personal_changes().clone();
            let busy = self.project.workspace_busy();
            let context = ui.ctx().clone();
            // A widget dialog opens in the window showing its widget's page.
            let mut dialog = pages.take_dialog();
            for window in &mut pages.detached {
                let page = window.window.active.clone();
                let owns_dialog = dialog.as_ref().is_some_and(|pending| {
                    model.pages().iter().any(|candidate| {
                        candidate.id == page
                            && candidate
                                .widgets
                                .iter()
                                .any(|instance| instance.id == pending.widget())
                    })
                });
                let window_id = window.window.id;
                let viewport = egui::ViewportId::from_hash_of((namespace, window_id));
                let area = egui::Id::unique((namespace, window_id, &page));
                let size = window.initial_size.unwrap_or([900, 600]);
                let title = format!("CANexus Studio | Window {window_id}");
                let mut builder = app_icon::detached_window(egui::ViewportBuilder::default())
                    .with_title(title)
                    .with_inner_size([size[0] as f32, size[1] as f32])
                    .with_min_inner_size([320.0, 240.0]);
                if let Some(position) = window.initial_position {
                    if native_monitors::page_position_reachable(
                        position,
                        size,
                        &monitor_update.monitors,
                    ) {
                        builder = builder.with_position([position[0] as f32, position[1] as f32]);
                    }
                }
                let mut next_detached_layout = None;
                let (command, chrome, geometry) = context.show_viewport_immediate(
                    viewport,
                    builder,
                    |ui, class| {
                        keymap::note(ui.ctx());
                        if ui.input(|input| input.viewport().close_requested()) {
                            if busy {
                                ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
                            } else {
                                return (
                                    Some(project_pages::PageAction::Window(project_pages::WindowCommand::Close(window_id))),
                                    None, None,
                                );
                            }
                        }
                        if class == egui::ViewportClass::EmbeddedWindow {
                            ui.label("Native windows are unavailable on this backend; using an embedded window.");
                        }
                        if owns_dialog {
                            if let Some(command) =
                                project_pages::show_widget_dialog(&mut dialog, &model, ui.ctx())
                            {
                                detached_commands
                                    .push(project_pages::PageAction::Workspace(command));
                            }
                        }
                        let menu_command = design_system::native_scope(ui, |ui| {
                            ds::chrome(ui, ChromeKind::Menu, |ui| {
                                egui::MenuBar::new().ui(ui, |ui| {
                                    window.widgets_menu(ui, &model, &native_widgets, busy)
                                }).inner
                            }).inner
                        }).inner;
                        egui::Panel::bottom("detached-status").show(ui, |ui| {
                            design_system::native_scope(ui, |ui| {
                            ds::chrome(ui, ChromeKind::StatusBar, |ui| {
                                acquisition_loss_status(ui, &snapshot);
                                ui.separator();
                                let state = match &self.capture {
                                    Some(capture) if capture.is_stopping() => "Stopping",
                                    Some(_) => "Capturing",
                                    None => "Stopped",
                                };
                                ui.label(state);
                                if snapshot.error.is_some() {
                                    ds::status(ui, StatusKind::Error, "Capture error");
                                }
                            });
                            });
                        });
                        let command = egui::Panel::bottom("detached-pages").show(ui, |ui| {
                            ui.add_enabled_ui(!busy, |ui| window.controls(ui, &model, &placement, &personal, &native_widgets, &sending)).inner
                        }).inner;
                        let command = menu_command.or(command);
                        let mut chrome = None;
                        let maximized = window.maximized.filter(|panel| window.layout.contains(panel));
                        let mut panels = make_panels!(
                            Some(window.bindings.as_mut_slice()),
                            Some(&model),
                            Some(page.as_str()),
                            maximized,
                            &mut chrome,
                            &mut window.inspector_source,
                            &mut window.canopen
                        );
                        if let Some(panel) = maximized {
                            ui.push_id((area, "maximized", panel), |ui| panels.body(ui, &panel));
                        } else {
                            match self.next_dock.show(
                                ui, area, &window.layout, &mut panels, &monitor_update,
                            ) {
                                Ok(drawn) => {
                                    next_detached_layout = drawn.replacement;
                                    if let Some(error) = drawn.error {
                                        self.layout_message = Some(error);
                                    }
                                }
                                Err(error) => {
                                    ui.label(&error);
                                    self.layout_message = Some(error);
                                }
                            }
                        }
                        let geometry = if class == egui::ViewportClass::EmbeddedWindow {
                            None
                        } else {
                            native_monitors::ViewportGeometry::read(ui.ctx())
                        };
                        (command, chrome, geometry)
                    },
                );
                if let Some(geometry) = geometry {
                    let monitors = monitor_update.viewport_monitors(geometry);
                    let size = geometry.size();
                    if geometry.reachable(&monitors) {
                        geometries.push((
                            window_id,
                            size,
                            monitor_update.comparable_position(geometry),
                        ));
                    } else if let Some([x, y]) =
                        native_monitors::recover_page_position(size, &monitors)
                    {
                        context.send_viewport_cmd_to(
                            viewport,
                            egui::ViewportCommand::OuterPosition(egui::pos2(x as f32, y as f32)),
                        );
                    } else if monitors.is_empty() {
                        geometries.push((window_id, size, None));
                    }
                }
                if let Some(layout) = next_detached_layout {
                    window.layout = layout;
                    detached_changed = true;
                }
                if let Some(command) = command {
                    detached_commands.push(command);
                } else if let Some(chrome) = chrome {
                    match chrome {
                        project_pages::WidgetChromeAction::ToggleMaximize(panel) => {
                            window.maximized = (window.maximized != Some(panel)).then_some(panel);
                            context.request_repaint_of(viewport);
                        }
                        project_pages::WidgetChromeAction::Page(action) => {
                            detached_commands.push(action);
                        }
                    }
                }
            }
            pages.return_dialog(dialog);
            for (id, size, position) in geometries {
                pages.observe_window(id, size, position);
            }
            if pages.has_pages() {
                self.project
                    .queue_navigation(pages.model(), pages.windows());
            }
        }
        // Register Send row edits made in this pass before the worker can
        // act on an old definition.
        self.send.publish_jobs(tx_after.as_ref());
        if let (Some(tx), Some(pages), Some(project)) =
            (&tx_after, &self.project_pages, self.project.open_project())
        {
            self.generators.publish_trigger_rows(
                &self.trigger.tx_rows(),
                &pages.generators(),
                &generator_panel::Project::new(project, self.signals.dbc_library().slots()),
                tx,
            );
        }
        let dock_changed = if let Some(layout) = next_layout {
            self.layout = layout;
            true
        } else {
            false
        };
        if dock_changed || detached_changed {
            if let Err(error) = self.sync_project_page() {
                self.layout_message = Some(format!("Unable to validate project layout: {error}"));
            }
        }
        if let Some(sequence) = trigger_jump {
            self.show_sequence(sequence);
            ui.ctx().request_repaint();
        }
        self.apply_bookmark_requests(&snapshot);
        if let Some(request) = plot_jump {
            self.request_plot_jump(&snapshot, request);
            ui.ctx().request_repaint();
        }
        if let Some(id) = self.timing_view.jump.take() {
            self.request_frame_jump(&snapshot, id, None);
            ui.ctx().request_repaint();
        }
        if let Some(event) = self.take_statistics_request() {
            self.show_frame_in_statistics(&event);
            ui.ctx().request_repaint();
        }
        let dbc = self.signals.dbc_library().slots();
        self.timing_view.follow(&snapshot, dbc, ui.ctx());
        if let Some(bounds) = self.take_section_request() {
            self.time_section(bounds, &snapshot, ui.ctx());
            ui.ctx().request_repaint();
        }
        if let Some(event) = self.signals.take_frame_request() {
            self.show_frame_in_plot(&event);
            ui.ctx().request_repaint();
        }
        if let Some(panel) = freeze_toggle {
            if let Some(trace) = self.extra_traces.get_mut(&panel) {
                trace.toggle_freeze();
            } else {
                self.toggle_freeze(usize::from(panel == Panel::ComparisonTrace), &snapshot);
            }
            ui.ctx().request_repaint();
        }
        if let Some((panel, action)) = clear_request {
            self.clear_trace(panel, action);
            ui.ctx().request_repaint();
        }
        if let Some(panel) = jump_to_live {
            self.jump_to_live(panel);
            ui.ctx().request_repaint();
        }
        if let Some(command) = page_command.or(empty_work_area_action) {
            self.apply_page_action(command);
            ui.ctx().request_repaint();
        } else if let Some(action) = widget_chrome_action {
            match action {
                project_pages::WidgetChromeAction::ToggleMaximize(panel) => {
                    if let Some(pages) = &mut self.project_pages {
                        pages.toggle_maximized(panel, &self.layout);
                    }
                }
                project_pages::WidgetChromeAction::Page(action) => {
                    self.apply_page_action(action);
                }
            }
            ui.ctx().request_repaint();
        }
        for command in detached_commands {
            self.apply_page_action(command);
            ui.ctx().request_repaint();
        }
        self.workspace_close_guard(ui.ctx());
        let anchors = [self.trace.page_anchor, self.comparison_trace.page_anchor];
        {
            let slot = self
                .recording
                .offline_pages()
                .unwrap_or(&self.page_requests);
            let mut requests = slot.lock().expect("Trace page requests");
            if *requests != anchors {
                *requests = anchors;
                ui.ctx().request_repaint();
            }
        }
        if self.capture.is_some()
            || self.recording.is_active()
            || self.signals.is_loading()
            || self.canopen_sources.is_loading()
            || self.project.is_loading()
            || self.pending_plot_jump.is_some()
        {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
        if preview_frame && self.capture.is_none() {
            self.preview_ready = true;
            ui.ctx().request_repaint();
            eprintln!("CANexus Studio preview ready");
        }
        self.about_dialog(ui.ctx());
        self.discard_dialog(ui.ctx());
        if self.smoke {
            assert!(self.error.is_none() && snapshot.error.is_none());
            if !self.smoke_stopped
                && snapshot
                    .rows
                    .iter()
                    .any(|row| row.value.flags().format == CanFormat::Fd)
            {
                self.capture.as_mut().expect("capture running").stop();
                self.smoke_stopped = true;
            }
            if self.smoke_stopped && self.capture.is_none() {
                if let Some(started) = self.next_dock_smoke {
                    if !self.next_dock.native_split_rendered() {
                        assert!(
                            started.elapsed() < Duration::from_secs(15),
                            "Native mixed-split workspace did not render"
                        );
                        ui.ctx().request_repaint_after(Duration::from_millis(50));
                        return;
                    }
                    println!(
                        "Rendered three visible widget bodies in a native mixed-split workspace."
                    );
                }
                assert!(snapshot
                    .rows
                    .iter()
                    .any(|row| row.value.flags().format == CanFormat::Classic));
                assert!(snapshot.rows.len() <= ROW_LIMIT);
                assert_eq!(snapshot.accepted, snapshot.rows.len() as u64);
                println!(
                    "Opened CANexus, captured Classic and FD, rendered live trace and stopped."
                );
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        self.native_dialogs.show(ui.ctx(), Some(frame));
    }
}

/// Describe only observed loss evidence; IDs delimit a batch, not a dense interval.
fn loss_details_text(loss: canexus_core::ingest::BatchLoss) -> String {
    let stamp = |value: Option<canexus_core::time::EventTimestamp>| {
        value.map_or_else(
            || "unavailable".into(),
            |ts| {
                format!(
                    "{} ticks · {:?} · {}/{} ns/tick · {:?}",
                    ts.ticks,
                    ts.domain,
                    ts.resolution.numerator_ns(),
                    ts.resolution.denominator(),
                    ts.quality
                )
            },
        )
    };
    let channel = loss.channel.map_or_else(
        || "mixed or unavailable".into(),
        |channel| format!("CAN {}", u64::from(channel.get()) + 1),
    );
    format!(
        "Reason: {:?} · Source: {:?} · Observations: {} · Sequence bounds: {}–{} · Channel: {}\nFirst observation: {}\nLast observation: {}",
        loss.reason,
        loss.source,
        loss.event_count,
        loss.first_sequence,
        loss.last_sequence,
        channel,
        stamp(loss.first_timestamp),
        stamp(loss.last_timestamp),
    )
}

/// Distinguish acquisition losses from ordinary history eviction.
fn acquisition_loss_status(ui: &mut egui::Ui, snapshot: &Snapshot) {
    let label = format!(
        "RAM rejected: {} / Queue lost: {}",
        snapshot.rejected, snapshot.receiver_loss
    );
    let kind = if snapshot.rejected != 0 || snapshot.receiver_loss != 0 {
        StatusKind::Warning
    } else {
        StatusKind::Neutral
    };
    let response = ds::status(ui, kind, &label);
    response.on_hover_text("Memory rejection and capture receiver queue drops are acquisition losses. They are not CAN Error Frames or ordinary Trace history eviction.");
}

/// Essential project-first counters: accepted events and acquisition losses.
fn essential_counters_text(snapshot: &Snapshot) -> String {
    format!(
        "Accepted {}   RAM rejected {}   Queue lost {}",
        snapshot.accepted, snapshot.rejected, snapshot.receiver_loss
    )
}

/// What the status bar draws for [`essential_counters_text`]: without loss only
/// that there is none, with loss every counter that is not zero in the warning
/// colour.
fn essential_counters_job(ui: &egui::Ui, snapshot: &Snapshot) -> egui::text::LayoutJob {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let muted = ui.visuals().weak_text_color();
    let strong = ui.visuals().strong_text_color();
    let warn = ui.visuals().warn_fg_color;
    let mut job = egui::text::LayoutJob::default();
    let mut push = |text: &str, color: egui::Color32| {
        job.append(text, 0.0, egui::TextFormat::simple(font.clone(), color));
    };
    push("Accepted ", muted);
    push(&snapshot.accepted.to_string(), strong);
    if snapshot.rejected == 0 && snapshot.receiver_loss == 0 {
        push("   No loss", muted);
    }
    for (name, value) in [
        ("RAM rejected", snapshot.rejected),
        ("Queue lost", snapshot.receiver_loss),
    ] {
        if value != 0 {
            push(&format!("   {name} {value}"), warn);
        }
    }
    job
}

/// `h:mm:ss` of the measurement time.
fn elapsed_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// Channels named in the status bar; Bus Statistics has all of them.
const STATUS_CHANNELS: usize = 4;

/// Load of one channel, or its frame rate where the bit rate is unknown.
fn channel_load_text(channel: &bus_stats::ChannelStats) -> String {
    let load = channel.bus_load_percent.map_or_else(
        || format!("{:.0} fps", channel.rx_fps + channel.tx_fps),
        |load| format!("{load:.0} %"),
    );
    format!("CAN {} {load}", u64::from(channel.channel) + 1)
}

/// Below this width of the status strip its details are left out.
const STATUS_FULL_WIDTH: f32 = 1060.0;

fn channel_loads_text(channels: &[bus_stats::ChannelStats]) -> String {
    let mut text = channels
        .iter()
        .take(STATUS_CHANNELS)
        .map(channel_load_text)
        .collect::<Vec<_>>()
        .join("  ");
    if channels.len() > STATUS_CHANNELS {
        text.push_str(&format!("  +{}", channels.len() - STATUS_CHANNELS));
    }
    text
}

fn channel_loads(ui: &mut egui::Ui, channels: &[bus_stats::ChannelStats]) {
    if channels.is_empty() {
        return;
    }
    counter_slot_of(
        ui,
        "channel-loads",
        16,
        egui::RichText::new(channel_loads_text(channels)).monospace(),
    )
    .on_hover_text(
        "Estimated bus load per channel, or frames per second where the bit rate is unknown. \
         Details: Bus Statistics.",
    );
}

/// Secondary engineering details shown in the counter tooltip.
fn secondary_details_text(snapshot: &Snapshot) -> String {
    let mut text = format!(
        "RAM rejection and queue loss are acquisition losses, not CAN Error Frames. Trace evicted {} is history retention. Bus event queue drops: {}. Bus history evicted: {}.",
        snapshot.evicted, snapshot.bus_events.upstream_dropped, snapshot.bus_events.evicted
    );
    if let Some(pressure) = snapshot.pressure {
        text.push('\n');
        text.push_str(&capture_pressure_text(pressure));
    }
    text.push_str("\nFull details: Tools → System Diagnostics.");
    text
}

/// Show a monospace counter label in a slot that only ever grows, so digits changing
/// never shift the controls after it.
fn counter_slot(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    // Reserve room for "Accepted 0000000   No loss".
    counter_slot_of(ui, "counter-slot-width", 26, text)
}

/// [`counter_slot`] named `name` with room for `characters`.
fn counter_slot_of(
    ui: &mut egui::Ui,
    name: &str,
    characters: u8,
    text: impl Into<egui::WidgetText>,
) -> egui::Response {
    let id = ui.scope_id().with(name);
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let char_width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, '0'));
    let minimum = char_width * f32::from(characters);
    let remembered: f32 = ui.ctx().data(|data| data.get_temp(id)).unwrap_or(minimum);
    let height = ui.spacing().interact_size.y;
    let response = ui
        .allocate_ui_with_layout(
            egui::vec2(remembered.max(minimum), height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend)),
        )
        .inner;
    let width = response.rect.width().max(remembered).max(minimum);
    ui.ctx().data_mut(|data| data.insert_temp(id, width));
    response
}

fn capture_pressure_text(pressure: CapturePressure) -> String {
    format!(
        "Receiver queue peak {}/{} batches · shared batch backing peak {}, soft target {}, hard ceiling {}",
        pressure.queue_peak_batches,
        pressure.queue_capacity_batches,
        bus_stats_panel::byte_size(pressure.shared_batch_peak_bytes),
        bus_stats_panel::byte_size(pressure.shared_batch_target_bytes),
        bus_stats_panel::byte_size(pressure.shared_batch_limit_bytes),
    )
}

fn capture_pressure_status(ui: &mut egui::Ui, pressure: CapturePressure) {
    ui.label(capture_pressure_text(pressure));
}

fn first_docked_panel(node: &Node<Panel>) -> Option<Panel> {
    match node {
        Node::Split { first, second, .. } => {
            first_docked_panel(first).or_else(|| first_docked_panel(second))
        }
        Node::Tabs { panels, .. } => panels.first().copied(),
        Node::Stack { entries } => entries.first().map(|entry| entry.panel),
        Node::Dock { columns, .. } => columns
            .iter()
            .flat_map(|column| &column.groups)
            .flat_map(|group| &group.panels)
            .next()
            .copied(),
        _ => None,
    }
}

fn panel_is_floating(layout: &Layout<Panel>, panel: Panel) -> bool {
    layout.floating.iter().any(|window| window.contains(&panel))
}

/// Redocks one panel without moving the other tabs in its floating window.
/// If all panels were floated, the selected panel becomes the docked root.
fn dock_one_panel(
    layout: &mut Layout<Panel>,
    panel: Panel,
) -> Result<(), craft_ui::docking::DockError> {
    if !panel_is_floating(layout, panel) {
        return Err(craft_ui::docking::DockError::MissingPanel);
    }
    let mut docked = layout.clone();
    if let Some(root) = &docked.root {
        let anchor = first_docked_panel(root).ok_or(craft_ui::docking::DockError::MissingTarget)?;
        docked.apply_with_permissions(
            Action::MovePanel {
                panel,
                to: Target::At {
                    anchor,
                    placement: Placement::Tab { before: None },
                },
            },
            panel_permissions,
        )?;
        docked.apply_with_permissions(Action::Activate { panel }, panel_permissions)?;
    } else {
        docked.apply_with_permissions(Action::Close { panel }, panel_permissions)?;
        docked.root = Some(Node::Tabs {
            panels: vec![panel],
            active: 0,
        });
        docked.validate()?;
    }
    *layout = docked;
    Ok(())
}

/// Returns all floating panels to the main workspace in a single layout change.
fn dock_all_floating(layout: &mut Layout<Panel>) -> Result<(), craft_ui::docking::DockError> {
    let mut docked = layout.clone();
    while let Some(panel) = docked
        .floating
        .first()
        .and_then(|window| window.panels().next())
        .copied()
    {
        if docked.root.is_none() {
            // Take the first window's tree as the new root so its split/tab topology survives.
            // This also gives remaining windows a target after the last root panel was floated.
            let window = docked.floating.remove(0);
            docked.root = Some(window.root);
            docked.validate()?;
        } else {
            let anchor = first_docked_panel(docked.root.as_ref().expect("root checked above"))
                .ok_or(craft_ui::docking::DockError::MissingTarget)?;
            docked.apply_with_permissions(
                Action::MoveWindow {
                    panel,
                    to: Target::At {
                        anchor,
                        placement: Placement::Tab { before: None },
                    },
                },
                panel_permissions,
            )?;
        }
    }
    *layout = docked;
    Ok(())
}

fn panel_permissions(_: &Panel) -> Permissions {
    Permissions::default()
}

fn default_layout() -> Layout<Panel> {
    let tabs = |panel| Node::Tabs {
        panels: vec![panel],
        active: 0,
    };
    Layout {
        root: Some(Node::Split {
            axis: SplitAxis::Horizontal,
            size: SplitSize::Ratio(0.73),
            first: Box::new(Node::Split {
                axis: SplitAxis::Vertical,
                size: SplitSize::Ratio(DEFAULT_TRACE_SPLIT),
                first: Box::new(tabs(Panel::Trace)),
                // Signals and Plot share the Comparison Trace tab group so
                // the Trace panels keep their size.
                second: Box::new(Node::Tabs {
                    panels: vec![Panel::ComparisonTrace, Panel::Signals, Panel::Plot],
                    active: 0,
                }),
            }),
            second: Box::new(Node::Tabs {
                panels: vec![
                    Panel::Inspector,
                    Panel::Diagnostics,
                    Panel::Send,
                    Panel::Trigger,
                    Panel::BusStatistics,
                ],
                active: 0,
            }),
        }),
        floating: Vec::new(),
    }
}

fn main() -> eframe::Result {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("CANexus Studio {}", build_identity::VERSION);
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--build-info") {
        println!("{}", build_identity::json());
        return Ok(());
    }
    let next_dock_smoke = args.iter().any(|arg| arg == "--craft-next-window-smoke");

    let smoke = args.iter().any(|arg| arg == "--smoke");
    let smoke = smoke || next_dock_smoke;
    let preview_light = args.iter().any(|arg| arg == "--preview-light");
    // Explicit standalone fixtures keep the native rendering qualification
    // independent of project configuration. Normal launches are project-first.
    let demo_workspace = args.iter().any(|arg| arg == "--demo-workspace");
    let preview_mode = if smoke {
        None
    } else {
        args.iter().find_map(|arg| match arg.as_str() {
            "--preview" => Some(TraceMode::Chronological),
            "--preview-fixed" => Some(TraceMode::Fixed),
            _ => None,
        })
    };
    let mut options = eframe::NativeOptions {
        viewport: app_icon::main_window(egui::ViewportBuilder::default())
            .with_inner_size([1260.0, 760.0])
            .with_min_inner_size([740.0, 420.0]),
        ..Default::default()
    };
    configure_renderer(&mut options);
    // Leftovers of crashed imports are swept off the UI thread; failures are ignored.
    let _ = std::thread::Builder::new()
        .name("import-sweep".into())
        .spawn(|| {
            import::sweep_stale_imports(&std::env::temp_dir(), std::time::SystemTime::now());
        });
    eframe::run_native(
        APP_TITLE,
        options,
        Box::new(move |creation| {
            configure_theme(&creation.egui_ctx);
            if preview_mode.is_some() {
                creation.egui_ctx.set_theme(if preview_light {
                    egui::Theme::Light
                } else {
                    egui::Theme::Dark
                });
            }
            let project_first = !smoke && preview_mode.is_none() && !demo_workspace;
            let mut app = App::new_with_project_mode(smoke, preview_mode, project_first);
            if project_first {
                app.shell_preferences.apply_appearance(&creation.egui_ctx);
            }
            app.next_dock = craft_next_host::Host::install(&creation.egui_ctx)?;
            if next_dock_smoke {
                app.layout = craft_next_host::smoke_layout();
                app.next_dock_smoke = Some(Instant::now());
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use command_palette::matching_commands;

    /// Command that Enter runs for `query` at the highlighted row.
    fn keyboard_activated_command(
        query: &str,
        selected: usize,
        activate: bool,
    ) -> Option<CommandId> {
        activate
            .then(|| matching_commands(query).get(selected).map(|item| item.id))
            .flatten()
    }

    #[test]
    fn header_funnel_never_overlaps_the_title_or_sort_indicator() {
        for align in [egui::Align::Min, egui::Align::Center, egui::Align::Max] {
            for width in [72.0, 90.0, 300.0] {
                for (sorting, indicator) in [
                    (None, 0.0),
                    (
                        Some(Sorting {
                            descending: false,
                            place: None,
                        }),
                        12.0,
                    ),
                    (
                        Some(Sorting {
                            descending: true,
                            place: Some(3),
                        }),
                        20.0,
                    ),
                ] {
                    let rect =
                        egui::Rect::from_min_size(egui::pos2(5.0, 0.0), egui::vec2(width, 20.0));
                    let areas = trace_header_areas(rect, align, true, sorting);
                    assert!(rect.contains_rect(areas.filter) && rect.contains_rect(areas.label));
                    assert!(
                        areas.filter.right() <= areas.label.left()
                            || areas.label.right() <= areas.filter.left()
                    );
                    if sorting.is_some() {
                        assert!(
                            areas.filter.right().max(areas.label.right())
                                <= rect.right() - indicator
                        );
                    }
                }
            }
        }
    }
    use canexus_core::{
        event::RawEventId,
        time::{ClockDomainId, TimestampResolution},
        virtual_can::{fixtures, VirtualCanAdapter},
        SourceId,
    };
    use craft_ui::docking::Floating;

    #[test]
    fn loss_details_report_count_not_sequence_span() {
        let detail = loss_details_text(canexus_core::ingest::BatchLoss {
            source: SourceId::new(1),
            first_sequence: 10,
            last_sequence: 30,
            event_count: 2,
            reason: canexus_core::ingest::LossReason::QueueFull,
            first_timestamp: None,
            last_timestamp: None,
            channel: None,
        });
        assert!(detail.contains("QueueFull"));
        assert!(detail.contains("Observations: 2"));
        assert!(detail.contains("10–30"));
        assert!(detail.contains("First observation: unavailable"));
        assert!(detail.contains("Channel: mixed or unavailable"));
    }

    #[test]
    fn essential_and_secondary_status_text_are_split() {
        let snapshot = Snapshot {
            accepted: 61,
            evicted: 3,
            ..Snapshot::default()
        };
        let essential = essential_counters_text(&snapshot);
        assert_eq!(essential, "Accepted 61   RAM rejected 0   Queue lost 0");
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            // Short without loss; a loss is named with its number.
            assert_eq!(
                essential_counters_job(ui, &snapshot).text,
                "Accepted 61   No loss"
            );
            let lossy = Snapshot {
                accepted: 61,
                receiver_loss: 7,
                ..Snapshot::default()
            };
            assert_eq!(
                essential_counters_job(ui, &lossy).text,
                "Accepted 61   Queue lost 7"
            );
        });
        output.textures_delta.clear();
        assert_eq!(elapsed_text(Duration::from_secs(3_725)), "1:02:05");
        assert!(!essential.contains("evicted") && !essential.contains("Receiver"));
        let secondary = secondary_details_text(&snapshot);
        assert!(secondary.contains("Trace evicted 3"));
        assert!(secondary.contains("Diagnostics"));
    }

    fn run_ui_frame(
        context: &egui::Context,
        input: egui::RawInput,
        mut content: impl FnMut(&mut egui::Ui),
    ) {
        let mut output = context.run_ui(input, |ui| content(ui));
        output.textures_delta.clear();
    }

    #[test]
    fn trace_header_identity_survives_sibling_and_column_changes() {
        let context = egui::Context::default();
        let mut expected = None;
        for step in 0..3 {
            run_ui_frame(&context, egui::RawInput::default(), |ui| {
                ui.horizontal(|ui| {
                    let mode = trace_scroll_id_salt(TraceMode::Chronological);
                    let size = [100.0, 20.0];
                    if step > 0 {
                        ui.label("Additional status");
                        trace_header_button(ui, (Panel::Trace, mode, Column::Time), size);
                    }
                    let primary =
                        trace_header_button(ui, (Panel::Trace, mode, Column::Sequence), size);
                    let comparison = trace_header_button(
                        ui,
                        (Panel::ComparisonTrace, mode, Column::Sequence),
                        size,
                    );
                    assert_ne!(primary.id, comparison.id);
                    let ids = (primary.id, comparison.id);
                    if let Some(expected) = expected {
                        assert_eq!(ids, expected);
                    } else {
                        expected = Some(ids);
                    }
                });
            });
        }
    }

    #[test]
    fn last_trace_column_fills_the_pane_without_shrinking() {
        let base = trace_style::LEAD_WIDTH;
        let mut columns = vec![
            (Column::Sequence, "Sequence", 100.0),
            (Column::Data, "Data", 82.0),
        ];
        stretch_columns(&mut columns, base + 400.0);
        assert_eq!(columns[0].2, 100.0);
        assert_eq!(columns[1].2, 300.0);
        let mut wide = vec![
            (Column::Sequence, "Sequence", 100.0),
            (Column::Data, "Data", 500.0),
        ];
        stretch_columns(&mut wide, base + 300.0);
        assert_eq!(wide[1].2, 500.0);
        let mut empty: Vec<(Column, &'static str, f32)> = Vec::new();
        stretch_columns(&mut empty, 800.0);
        // A Name column takes a bounded part of the spare width.
        for (spare, name, data) in [(90.0, 130.0, 160.0), (900.0, 260.0, 840.0)] {
            let mut named = vec![(Column::Name, "Name", 100.0), (Column::Data, "Data", 100.0)];
            stretch_columns(&mut named, base + 200.0 + spare);
            assert_eq!((named[0].2, named[1].2), (name, data));
        }
        stretch_columns(&mut wide, f32::INFINITY);
        assert_eq!(wide[1].2, 500.0);
    }

    #[test]
    fn inline_trace_editors_leave_room_for_the_table() {
        assert_eq!(inline_editor_limit(400.0), 200.0);
        assert_eq!(inline_editor_limit(150.0), 54.0);
        assert_eq!(inline_editor_limit(60.0), 0.0);
        assert_eq!(inline_editor_limit(0.0), 0.0);
    }

    #[test]
    fn short_and_long_payload_cells_start_at_the_same_edge() {
        let context = egui::Context::default();
        let mut cells = Vec::new();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            for text in ["12 34", "A5 A5 F7 AF 10 00 CF A5 A5 A5 A5 A5 A5 A5 A5"] {
                let response = aligned_cell(
                    ui,
                    120.0,
                    20.0,
                    egui::RichText::new(text).monospace(),
                    egui::Align::Min,
                );
                cells.push(response.rect);
            }
        });
        output.textures_delta.clear();
        let mut starts = Vec::new();
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                starts.push(text.pos.x);
            }
        }
        assert_eq!(cells.len(), 2);
        // The whole cell stays the click target.
        assert!(cells.iter().all(|rect| (rect.width() - 120.0).abs() < 0.5));
        assert_eq!(starts.len(), 2, "{starts:?}");
        assert!((starts[0] - starts[1]).abs() < 0.5, "{starts:?}");
        assert!(starts[0] >= cells[0].left() && starts[0] < cells[0].left() + 8.0);
    }

    #[test]
    fn trace_status_overlay_lets_header_clicks_through() {
        let context = egui::Context::default();
        let mut trace = Trace {
            unseen_label: Some("123456789 new since pause".to_owned()),
            ..Default::default()
        };
        let snapshot = Snapshot::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0));
        let header = std::cell::Cell::new(egui::Rect::NOTHING);
        let clicked = std::cell::Cell::new(false);
        let mut frame = |events: Vec<egui::Event>| {
            run_ui_frame(
                &context,
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: events.clone(),
                    ..Default::default()
                },
                |ui| {
                    Panels::trace_status(ui, &snapshot, 0, false, &mut trace, Panel::Trace);
                    let response =
                        ui.add_sized([ui.available_width(), 24.0], egui::Button::new("Header"));
                    header.set(response.rect);
                    clicked.set(clicked.get() || response.clicked());
                },
            );
        };
        frame(Vec::new());
        frame(Vec::new());
        // Right end of the header, where the status overlay is drawn.
        let point = egui::pos2(header.get().right() - 10.0, header.get().center().y);
        frame(vec![egui::Event::PointerMoved(point)]);
        frame(vec![egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        frame(vec![egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(clicked.get(), "status overlay swallowed a header click");
    }

    #[test]
    fn live_status_changes_do_not_move_trace_controls_or_table() {
        for width in [340.0, 900.0] {
            let context = egui::Context::default();
            let mut trace = Trace {
                mode: TraceMode::Fixed,
                filters_open: false,
                ..Default::default()
            };
            let mut snapshot = Snapshot::default();
            let mut expected = None;
            for step in 0..4 {
                if step == 2 {
                    trace.unseen_label = Some("123456789 new since pause".to_owned());
                    snapshot.query[0] = Some(Arc::new(trace_query_view::QueryView {
                        stats: Arc::default(),
                        state: trace_query_view::QueryState {
                            searching: Some(0.95),
                            auto_refresh: true,
                            total_matches: 123_456_789,
                            newer_events: 999_999,
                            ..Default::default()
                        },
                    }));
                }
                let mut anchors = None;
                run_ui_frame(
                    &context,
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 600.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        Panels::trace_toolbar(
                            ui,
                            (&snapshot, 0, false),
                            &mut trace,
                            &Panel::Trace,
                            &mut trace_presets::TracePresets::default(),
                            (&mut None, &mut None, &mut None),
                        );
                        let toolbar_end = ui.label("Toolbar anchor").rect;
                        Panels::trace_status(ui, &snapshot, 0, false, &mut trace, Panel::Trace);
                        let table_start = ui.label("Table anchor").rect;
                        let spacing = ui.spacing().item_spacing.y;
                        assert!(
                            (table_start.min.y - toolbar_end.max.y - spacing).abs() < 0.5,
                            "idle or live status reserved a band at width {width}, step {step}"
                        );
                        anchors = Some((toolbar_end, table_start));
                    },
                );
                if step == 1 {
                    expected = anchors;
                } else if step == 3 {
                    assert_eq!(anchors, expected, "geometry changed at width {width}");
                }
            }
        }
    }

    #[test]
    fn dock_all_floating_panels_recovers_the_docked_root() {
        let floating_root = Node::Split {
            axis: SplitAxis::Vertical,
            size: SplitSize::Ratio(0.5),
            first: Box::new(Node::Tabs {
                panels: vec![Panel::Trace],
                active: 0,
            }),
            second: Box::new(Node::Tabs {
                panels: vec![Panel::ComparisonTrace],
                active: 0,
            }),
        };
        let mut layout = Layout {
            root: None,
            floating: vec![
                Floating::new(floating_root, [20.0, 30.0, 500.0, 400.0]),
                Floating::single(vec![Panel::Inspector], 0, [100.0, 120.0, 300.0, 240.0]),
            ],
        };

        dock_all_floating(&mut layout).unwrap();

        assert!(layout.floating.is_empty());
        assert!(matches!(layout.root.as_ref(), Some(Node::Split { .. })));
        layout.validate().unwrap();
        let directory = tempfile::tempdir().unwrap();
        workspace_layout::save_with_trace_preferences(
            &directory.path().join("workspace.json"),
            &layout,
            &workspace_layout::TraceColumns::default(),
            &workspace_layout::TraceColumns::default(),
            None,
            None,
        )
        .unwrap();
    }

    #[test]
    fn dock_all_floating_panels_merges_into_an_existing_docked_root() {
        let mut layout = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Trace],
                active: 0,
            }),
            floating: vec![Floating::single(
                vec![Panel::ComparisonTrace, Panel::Inspector],
                0,
                [20.0, 30.0, 500.0, 400.0],
            )],
        };

        dock_all_floating(&mut layout).unwrap();

        assert!(layout.floating.is_empty());
        assert!(
            matches!(layout.root.as_ref(), Some(Node::Tabs { panels, .. }) if panels == &[Panel::Trace, Panel::ComparisonTrace, Panel::Inspector])
        );
        layout.validate().unwrap();
    }

    #[test]
    fn signal_panels_render_with_the_demo_dbc_and_a_selection() {
        use crate::signal_store::FeedOrigin;
        let mut workspace = signals::SignalWorkspace::new();
        assert!(workspace.feed(FeedOrigin::Live).is_some());
        let context = egui::Context::default();
        // Empty state: no DBC, no selection.
        run_ui_frame(&context, egui::RawInput::default(), |ui| {
            workspace.show_explorer(ui);
            workspace.show_plot(ui);
        });
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        workspace.select_by_name("FdTemp");
        workspace.inject_virtual_frames(6);
        for _ in 0..3 {
            run_ui_frame(&context, egui::RawInput::default(), |ui| {
                ui.set_min_size(egui::vec2(800.0, 500.0));
                workspace.show_explorer(ui);
                workspace.show_plot(ui);
            });
        }
        assert_eq!(workspace.selected_count(), 2);
    }

    #[test]
    fn command_registry_filters_by_meaningful_labels_and_keywords() {
        assert_eq!(matching_commands("  virtual ").len(), 2);
        assert_eq!(matching_commands("layout").len(), 2);
        assert_eq!(
            matching_commands("dock floating")[0].id,
            CommandId::DockFloatingPanels
        );
        assert_eq!(matching_commands("nothing matches").len(), 0);
        assert_eq!(matching_commands("").len(), COMMANDS.len());
        let mut ids = COMMANDS.iter().map(|item| item.id).collect::<Vec<_>>();
        ids.sort_by_key(|id| format!("{id:?}"));
        ids.dedup();
        assert_eq!(ids.len(), COMMANDS.len());
    }

    #[test]
    fn shell_project_commands_share_palette_availability() {
        let mut app = App::new_with_project_mode(false, None, true);
        for (query, id) in [
            ("new project", CommandId::NewProject),
            ("open project", CommandId::OpenProject),
        ] {
            assert!(matching_commands(query)
                .iter()
                .any(|command| command.id == id));
            assert!(app.command_availability(id).is_none());
        }
        assert!(app.command_availability(CommandId::PluginManager).is_some());
        app.execute_command(CommandId::NewProject);
        assert_eq!(app.setup_section, Some(SetupSection::Project));
        assert!(app.capture.is_none());
        assert!(App::new(false, None)
            .command_availability(CommandId::NewProject)
            .is_some());
    }

    #[test]
    fn the_palette_opens_pages_adds_widgets_and_shows_an_open_one() {
        use command_palette::{search, Action as Entry};

        let directory = tempfile::tempdir().unwrap();
        let file = demo_project::materialize(directory.path()).unwrap();
        let mut app = App::new_with_project_mode(false, None, true);
        app.project = project_ui::ProjectUi::with_store_path(None);
        app.project.request_open(&file.display().to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.project.is_loading() {
            let _ = app.project.poll();
            assert!(Instant::now() < deadline, "project load timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        app.install_open_project_workspace();
        let best = |app: &App, query: &str| {
            let entry = search(app.palette_entries(), query)
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("nothing found for {query}"));
            assert_eq!(entry.unavailable, None, "{query}");
            entry.action
        };

        // Widgets are found by the terms of their protocol, too.
        for (query, kind) in [
            ("uds", "builtin.diagnostics"),
            ("iso-tp", "builtin.diagnostics"),
            ("pdx", "builtin.odx"),
            ("rdbi", "builtin.odx"),
            ("sdo", "builtin.canopen"),
            ("dm1", "builtin.j1939.diagnostics"),
            ("oscilloscope", "builtin.graphics"),
            ("python", "builtin.scripts"),
        ] {
            assert_eq!(best(&app, query), Entry::AddWidget(kind), "{query}");
        }

        // Bus Statistics is added once and then brought to the front.
        let show = best(&app, "bus statistics");
        assert_eq!(show, Entry::Command(CommandId::ShowBusStatistics));
        app.run_palette_action(show.clone());
        assert!(app.layout.contains(&Panel::BusStatistics));
        let trace = app.resolve_command_panel(Panel::Trace);
        assert!(
            trace_panel_visible(&app.layout, trace),
            "the tool does not hide the Trace"
        );
        // Transmit shares the place of the tools and covers it.
        let add = best(&app, "add transmit");
        assert_eq!(add, Entry::AddWidget("builtin.send"));
        app.run_palette_action(add);
        let widgets = app.layout.panels().len();
        assert!(!trace_panel_visible(&app.layout, Panel::BusStatistics));
        app.run_palette_action(show);
        assert!(trace_panel_visible(&app.layout, Panel::BusStatistics));
        assert_eq!(app.layout.panels().len(), widgets);

        let add = best(&app, "add numeric");
        assert_eq!(add, Entry::AddWidget("builtin.numeric"));
        app.run_palette_action(add);
        assert_eq!(
            app.layout.panels().len(),
            widgets + 1,
            "{:?}",
            app.layout_message
        );

        // A widget that exists once per page is shown when asked for again.
        let widgets = app.layout.panels().len();
        assert!(!trace_panel_visible(&app.layout, Panel::Send));
        let show = best(&app, "add transmit");
        assert!(matches!(show, Entry::ShowWidget(_)), "{show:?}");
        app.run_palette_action(show);
        assert!(trace_panel_visible(&app.layout, Panel::Send));
        assert_eq!(app.layout.panels().len(), widgets);

        let page = best(&app, "page xcp");
        let pages = app.project_pages.as_ref().unwrap().model().pages();
        let place = pages.iter().position(|page| page.id == "xcp").unwrap() + 1;
        let shows_xcp = Entry::Command(CommandId::Page(place as u8));
        assert_eq!(page, shows_xcp);
        app.run_palette_action(page);
        assert_eq!(
            app.project_pages.as_ref().unwrap().model().active_page(),
            "xcp"
        );
        // The page on screen is not offered again.
        assert!(!app
            .palette_entries()
            .iter()
            .any(|entry| entry.action == shows_xcp));
        assert!(app.capture.is_none());
    }

    #[test]
    fn pages_are_shown_by_place_and_by_direction() {
        let event = captured_fixture().rows[0];
        let (mut app, _directory) = app_with_plot(&event);
        let ids: Vec<_> = {
            let pages = app.project_pages.as_ref().unwrap().model().pages();
            pages.iter().map(|page| page.id.clone()).collect()
        };
        app.execute_command(CommandId::Page(1));
        assert_eq!(active_page(&app), ids[0]);
        let shown = Some("This page is already shown.");
        assert_eq!(app.command_availability(CommandId::Page(1)), shown);
        for id in ids.iter().skip(1).chain([&ids[0]]) {
            app.execute_command(CommandId::NextPage);
            assert_eq!(active_page(&app), id);
        }
        app.execute_command(CommandId::PreviousPage);
        assert_eq!(active_page(&app), ids.last().unwrap());
        let missing = CommandId::Page(9);
        assert!(ids.len() < 9 && app.command_availability(missing).is_some());

        // In a macro the shown page is not an error, and a missing one is.
        app.shell_preferences.commands_mut().macros = vec![macros::Macro {
            name: "Pages".into(),
            keys: None,
            steps: ["page.1", "page.1", "page.next", "page.9"]
                .map(|name| macros::Step::Run(name.into()))
                .to_vec(),
        }];
        app.execute_command(CommandId::Macro(0));
        let ctx = egui::Context::default();
        for page in [&ids[0], &ids[0], &ids[1], &ids[1]] {
            app.advance_macro(&ctx);
            assert_eq!(active_page(&app), page);
        }
        assert_eq!(app.running_macro.as_ref().unwrap().progress(), (4, 4));
    }

    #[test]
    fn system_diagnostics_command_is_read_only_and_discoverable() {
        let mut app = App::new(false, None);
        let before = app.layout.clone();
        assert!(matching_commands("system diagnostics")
            .iter()
            .any(|command| command.id == CommandId::SystemDiagnostics));
        assert!(app
            .command_availability(CommandId::SystemDiagnostics)
            .is_none());
        app.execute_command(CommandId::SystemDiagnostics);
        assert!(app.developer_diagnostics_open);
        assert_eq!(app.layout, before);
        assert!(app.capture.is_none());
    }

    #[test]
    fn about_command_is_read_only_and_discoverable() {
        let mut app = App::new(false, None);
        let before = app.layout.clone();
        assert_eq!(
            keyboard_activated_command("about canexus studio", 0, true),
            Some(CommandId::About)
        );
        assert!(app.command_availability(CommandId::About).is_none());
        app.execute_command(CommandId::About);
        assert!(app.about_open);
        assert!(app.about_focus_pending);
        assert!(app.capture.is_none());
        assert_eq!(app.layout, before);
    }

    /// Collects every painted text with its place.
    fn texts(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Text(text) => {
                out.push((text.galley.text().to_owned(), text.visual_bounding_rect()));
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }

    #[test]
    fn setup_dialog_keeps_actions_on_screen_in_every_section_and_size() {
        let snapshot = Snapshot::default();
        let demo = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/demo-project/canexus.toml"
        );
        for (size, project) in [
            ([420.0, 420.0], None),
            ([740.0, 420.0], None),
            ([1260.0, 760.0], None),
            ([420.0, 420.0], Some(demo)),
            ([740.0, 420.0], Some(demo)),
            ([1260.0, 760.0], Some(demo)),
        ] {
            for section in SetupSection::ALL {
                let mut app = App::new(false, None);
                if let Some(path) = project {
                    app.project = project_ui::ProjectUi::with_store_path(None);
                    app.project.request_open(path);
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while app.project.open_project().is_none() {
                        app.project.poll();
                        assert!(Instant::now() < deadline, "{:?}", app.project.error());
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                let ctx = egui::Context::default();
                configure_theme(&ctx);
                app.set_setup_section(Some(section));
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size.into());
                let mut painted = Vec::new();
                for _ in 0..5 {
                    let input = egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    };
                    let mut output = ctx.run_ui(input, |ui| app.setup_window(ui.ctx(), &snapshot));
                    output.textures_delta.clear();
                    painted.clear();
                    for clipped in &output.shapes {
                        texts(&clipped.shape, &mut painted);
                    }
                }
                assert_eq!(app.setup_section, Some(section));
                let labels = SetupSection::ALL.map(SetupSection::tab);
                for label in labels.into_iter().chain(["Close", section.action()]) {
                    assert!(
                        painted
                            .iter()
                            .any(|(text, rect)| text == label && screen.contains_rect(*rect)),
                        "{label} is not visible in {section:?} at {size:?}: {painted:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn setup_navigation_is_independent_of_trace_and_dock_state() {
        let mut app = App::new(false, None);
        let before = app.layout.clone();
        app.trace.controls.get_mut(TraceMode::Chronological).id = "123".into();
        assert_eq!(app.setup_section, None);
        for section in SetupSection::ALL {
            let command = CommandId::OpenSetup(section);
            assert_eq!(
                keyboard_activated_command(section.action(), 0, true),
                Some(command)
            );
            assert!(app.command_availability(command).is_none());
            app.execute_command(command);
            assert_eq!(app.setup_section, Some(section));
        }
        app.set_setup_section(None);
        assert_eq!(app.layout, before);
        assert_eq!(app.trace.controls.get(TraceMode::Chronological).id, "123");
    }

    #[test]
    fn an_empty_trace_says_what_to_do_or_why_it_is_empty() {
        let mut snapshot = Snapshot::default();
        let hint =
            |snapshot: &Snapshot, filtered| empty_trace_hint(snapshot, 0, filtered, Some("F9"));
        assert!(hint(&snapshot, false).unwrap().contains("F9"));
        snapshot.cleared = 4;
        assert!(hint(&snapshot, false).unwrap().starts_with("View cleared"));
        snapshot.cleared = 0;
        // Rows exist but the page has not arrived: no guess about filters.
        snapshot.retained = 4;
        assert_eq!(hint(&snapshot, true), None);
        let mut query = trace_query_view::QueryState {
            searching: Some(0.5),
            ..Default::default()
        };
        for (searching, matches, filtered, expected) in [
            (Some(0.5), 0, true, None),
            (None, 0, true, Some("No frame passes the filters.")),
            (None, 0, false, None),
            (None, 3, true, None),
        ] {
            query.searching = searching;
            query.total_matches = matches;
            snapshot.query[0] = Some(Arc::new(trace_query_view::QueryView {
                stats: Arc::from([]),
                state: query.clone(),
            }));
            assert_eq!(hint(&snapshot, filtered).as_deref(), expected);
        }
        snapshot.waiting_for_release = true;
        assert_eq!(hint(&snapshot, true), None);
    }

    #[test]
    fn recording_commands_use_the_state_of_the_recorder() {
        let app = App::new(false, None);
        assert_eq!(app.command_availability(CommandId::OpenRecording), None);
        for id in [
            CommandId::StartRecording,
            CommandId::StopRecording,
            CommandId::OpenLastRecording,
        ] {
            assert!(app.command_availability(id).is_some(), "{id:?}");
        }
    }

    #[test]
    fn command_availability_explains_inapplicable_actions() {
        assert!(command_unavailable_reason(CommandId::StartCapture, false, false, true).is_none());
        assert!(command_unavailable_reason(CommandId::StartCapture, true, false, true).is_some());
        assert!(command_unavailable_reason(CommandId::StopCapture, false, false, true).is_some());
        assert!(command_unavailable_reason(CommandId::StopCapture, true, true, true).is_some());
        assert!(command_unavailable_reason(CommandId::SaveLayout, false, false, false).is_some());
        assert!(
            command_unavailable_reason(CommandId::RestoreLayout, false, false, false).is_some()
        );
        assert!(command_unavailable_reason(CommandId::ResetPanels, false, false, false).is_none());
    }

    #[test]
    fn dock_floating_command_availability_and_execution_use_current_layout() {
        let mut app = App::new(false, None);
        app.layout.floating.clear();
        assert_eq!(
            app.command_availability(CommandId::DockFloatingPanels),
            Some("No floating panels to dock.")
        );

        app.layout = Layout {
            root: None,
            floating: vec![Floating::single(
                vec![Panel::Trace],
                0,
                [20.0, 30.0, 500.0, 400.0],
            )],
        };
        assert_eq!(
            app.command_availability(CommandId::DockFloatingPanels),
            None
        );
        app.execute_command(CommandId::DockFloatingPanels);

        assert!(app.layout.floating.is_empty());
        assert!(
            matches!(app.layout.root.as_ref(), Some(Node::Tabs { panels, .. }) if panels == &[Panel::Trace])
        );
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Floating panels docked. Save the layout to keep this arrangement.")
        );
    }

    #[test]
    fn keyboard_float_and_dock_commands_keep_independent_trace_preferences() {
        let mut app = App::new(false, None);
        app.layout = default_layout();
        app.trace.controls.get_mut(TraceMode::Chronological).id = "123".into();
        app.comparison_trace
            .controls
            .get_mut(TraceMode::Chronological)
            .id = "456".into();

        let float = CommandId::FloatPanel(Panel::ComparisonTrace);
        let dock = CommandId::DockPanel(Panel::ComparisonTrace);
        assert_eq!(
            keyboard_activated_command("float comparison trace", 0, true),
            Some(float)
        );
        assert_eq!(
            keyboard_activated_command("dock comparison trace", 0, true),
            Some(dock)
        );
        assert!(app.command_availability(float).is_none());
        assert!(app.command_availability(dock).is_some());
        app.execute_command(float);
        assert!(panel_is_floating(&app.layout, Panel::ComparisonTrace));
        assert!(!panel_is_floating(&app.layout, Panel::Trace));
        let floated = app.layout.clone();
        app.execute_command(float);
        assert_eq!(app.layout, floated);
        assert!(app.command_availability(dock).is_none());
        app.execute_command(dock);
        assert!(app.dock_focus_pending);
        assert!(!panel_is_floating(&app.layout, Panel::ComparisonTrace));
        assert!(app.layout.contains(&Panel::ComparisonTrace));
        app.layout.validate().unwrap();
        assert_eq!(app.trace.controls.get(TraceMode::Chronological).id, "123");
        assert_eq!(
            app.comparison_trace
                .controls
                .get(TraceMode::Chronological)
                .id,
            "456"
        );
        assert!(app
            .command_availability(CommandId::FloatPanel(Panel::AccessAudit))
            .is_some());
    }

    #[test]
    fn individual_redock_recovers_empty_root_without_moving_other_floating_tabs() {
        let mut layout = Layout {
            root: None,
            floating: vec![Floating::single(
                vec![Panel::Trace, Panel::ComparisonTrace],
                0,
                [20.0, 30.0, 500.0, 400.0],
            )],
        };
        let window_id = layout.floating[0].id;
        dock_one_panel(&mut layout, Panel::Trace).unwrap();
        assert_eq!(layout.floating[0].id, window_id);
        assert!(panel_is_floating(&layout, Panel::ComparisonTrace));
        assert!(!panel_is_floating(&layout, Panel::Trace));
        let before = layout.clone();
        assert!(dock_one_panel(&mut layout, Panel::Trace).is_err());
        assert_eq!(layout, before);
        dock_one_panel(&mut layout, Panel::ComparisonTrace).unwrap();
        assert!(layout.floating.is_empty());
        assert!(matches!(
            layout.root.as_ref(),
            Some(Node::Tabs { panels, active }) if panels == &[Panel::Trace, Panel::ComparisonTrace] && *active == 1
        ));
        layout.validate().unwrap();
    }

    #[test]
    fn saved_trace_preferences_apply_on_startup_and_absent_legacy_keys_preserve_live_state() {
        let mut primary = Trace::default();
        let mut comparison = Trace::default();
        let mut primary_preferences = trace_controls::TracePreferences::default();
        primary_preferences.chronological.id = "123".into();
        primary_preferences.chronological.sort = Column::Id;
        let mut comparison_preferences = trace_controls::TracePreferences::default();
        comparison_preferences.fixed.data = "12 AB".into();
        comparison_preferences.fixed.sort = Column::Data;

        apply_saved_trace_preferences(
            &mut primary,
            &mut comparison,
            Some(primary_preferences),
            Some(comparison_preferences),
        );
        assert_eq!(primary.controls.get(TraceMode::Chronological).id, "123");
        assert_eq!(
            primary.controls.get(TraceMode::Chronological).sort,
            Column::Id
        );
        assert_eq!(comparison.controls.get(TraceMode::Fixed).data, "12 AB");
        assert_eq!(comparison.controls.get(TraceMode::Fixed).sort, Column::Data);

        primary.controls.get_mut(TraceMode::Fixed).id = "456".into();
        primary.controls.get_mut(TraceMode::Fixed).sort = Column::Count;
        apply_saved_trace_preferences(&mut primary, &mut comparison, None, None);
        assert_eq!(primary.controls.get(TraceMode::Fixed).id, "456");
        assert_eq!(primary.controls.get(TraceMode::Fixed).sort, Column::Count);
    }

    #[test]
    fn palette_navigation_is_owned_only_while_a_palette_widget_is_focused() {
        let palette_search = egui::Id::unique("palette-search-focus-test");
        let unrelated_button = egui::Id::unique("unrelated-button-focus-test");
        assert!(palette_has_keyboard_focus(
            Some(palette_search),
            &[palette_search]
        ));
        assert!(!palette_has_keyboard_focus(
            Some(unrelated_button),
            &[palette_search]
        ));
        assert!(!palette_has_keyboard_focus(None, &[palette_search]));
    }

    #[test]
    fn escape_dismisses_palette_even_after_focus_leaves_it() {
        let context = egui::Context::default();
        let mut app = App::new(false, None);
        let previous = egui::Id::unique("palette-return-focus");
        let outside = egui::Id::unique("outside-palette");
        for focus in [None, Some(outside)] {
            app.palette_open = true;
            app.palette_focus_pending = false;
            app.palette_query = "restore".into();
            app.palette_return_focus = Some(Some(previous));
            run_ui_frame(&context, egui::RawInput::default(), |_| {
                context.memory_mut(|memory| {
                    if let Some(id) = focus {
                        memory.request_focus(id);
                    }
                });
            });
            run_ui_frame(
                &context,
                egui::RawInput {
                    events: vec![egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |_| app.command_palette(&context),
            );
            assert!(!app.palette_open);
            assert!(app.palette_query.is_empty());
            assert!(app.palette_return_focus.is_none());
        }
    }

    #[test]
    fn palette_activation_matches_search_text_entered_in_the_same_egui_frame() {
        let context = egui::Context::default();
        let mut query = String::new();
        let mut activated = None;
        run_ui_frame(&context, egui::RawInput::default(), |ui| {
            ui.add(egui::TextEdit::singleline(&mut query).id_salt("palette-frame-test-search"))
                .request_focus();
        });

        run_ui_frame(
            &context,
            egui::RawInput {
                events: vec![
                    egui::Event::Text("layout restore".into()),
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                // Consume Enter before the editor processes the frame, as the palette does.
                let activate = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                ui.add(egui::TextEdit::singleline(&mut query).id_salt("palette-frame-test-search"));
                activated = keyboard_activated_command(&query, 0, activate);
            },
        );

        assert_eq!(activated, Some(CommandId::RestoreLayout));
    }

    #[test]
    fn commands_toolbar_button_focuses_and_opens_the_palette() {
        let context = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 400.0));
        let raw_input = |events| egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        let mut button_rect = egui::Rect::NOTHING;
        let mut button_id = None;
        let mut palette_open = false;
        let mut focus_pending = false;
        let mut return_focus = None;

        run_ui_frame(&context, raw_input(Vec::new()), |ui| {
            let (rect, _) = commands_toolbar_button(ui, false);
            button_rect = rect;
        });
        let pointer = button_rect.center();
        run_ui_frame(
            &context,
            raw_input(vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]),
            |ui| {
                commands_toolbar_button(ui, false);
            },
        );
        run_ui_frame(
            &context,
            raw_input(vec![egui::Event::PointerButton {
                pos: pointer,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]),
            |ui| {
                let (_, clicked) = commands_toolbar_button(ui, false);
                if let Some(id) = clicked {
                    button_id = Some(id);
                    request_command_palette(
                        &mut palette_open,
                        &mut focus_pending,
                        &mut return_focus,
                        Some(id),
                    );
                }
            },
        );
        run_ui_frame(&context, raw_input(Vec::new()), |ui| {
            commands_toolbar_button(ui, false);
        });

        let button_id = button_id.expect("toolbar click opens the command palette");
        assert!(palette_open);
        assert!(focus_pending);
        assert_eq!(return_focus, Some(Some(button_id)));
        assert_eq!(context.memory(|memory| memory.focused()), Some(button_id));

        // A redocked panel can invalidate the saved focus ID. Refocus the
        // toolbar without reopening the palette.
        context.memory_mut(|memory| memory.surrender_focus(button_id));
        run_ui_frame(&context, raw_input(Vec::new()), |ui| {
            let (_, clicked) = commands_toolbar_button(ui, true);
            assert!(clicked.is_none());
        });
        assert_eq!(context.memory(|memory| memory.focused()), Some(button_id));
    }

    /// Polls the capture's service snapshot until `done` holds.
    fn wait_for_snapshot(
        app: &App,
        done: impl Fn(&service_link::ServiceSnapshot) -> bool,
    ) -> Arc<service_link::ServiceSnapshot> {
        let link = app.capture.as_ref().expect("capture running").service();
        link.set_visible(true);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            link.request(service_link::ServiceRequest::Refresh);
            std::thread::sleep(Duration::from_millis(15));
            let snapshot = link.snapshot();
            if snapshot.serial > 0 && done(&snapshot) {
                return snapshot;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the service snapshot never reached the expected state"
            );
        }
    }

    /// Removes the process-global numbers of handles (they differ per run).
    fn without_ids(mut text: String) -> String {
        for tag in ["ProjectHandle(", "Generation("] {
            let mut from = 0;
            while let Some(found) = text[from..].find(tag) {
                let start = from + found + tag.len();
                let digits = text[start..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .count();
                text.replace_range(start..start + digits, "_");
                from = start;
            }
        }
        text
    }

    /// Audit lines of all rings without their global sequence numbers.
    fn audit_shape(snapshot: &service_link::ServiceSnapshot) -> Vec<String> {
        let strip = |line: &service_link::AuditLine| {
            line.text
                .split_once(' ')
                .map_or(line.text.clone(), |(_, rest)| rest.to_owned())
        };
        let mut lines: Vec<String> = Vec::new();
        for (ring, list) in [
            ("control", &snapshot.control),
            ("routine", &snapshot.routine),
            ("rejected", &snapshot.rejected),
        ] {
            lines.extend(
                list.iter()
                    .map(|line| without_ids(format!("{ring}: {}", strip(line)))),
            );
        }
        lines
    }

    fn stop_and_join(app: &mut App) {
        let capture = app.capture.as_mut().expect("capture running");
        capture.stop();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !app.capture.as_ref().is_some_and(Capture::is_finished) {
            assert!(std::time::Instant::now() < deadline, "capture did not end");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn palette_and_buttons_stop_jobs_without_revoking_measurement_readiness() {
        let stopped = |s: &service_link::ServiceSnapshot| {
            s.control
                .iter()
                .any(|line| line.text.contains("OwnerStopAllTx"))
        };
        let mut buttons = App::new(false, None);
        buttons.start();
        let link = buttons.capture.as_ref().unwrap().tx();
        wait_for_snapshot(&buttons, |s| !s.approvals.is_empty());
        buttons.send.stop_all(Some(&link));
        let by_buttons = wait_for_snapshot(&buttons, stopped);

        let mut palette = App::new(false, None);
        palette.start();
        wait_for_snapshot(&palette, |s| !s.approvals.is_empty());
        assert!(palette
            .command_availability(CommandId::StopAllTransmit)
            .is_none());
        palette.execute_command(CommandId::StopAllTransmit);
        let by_palette = wait_for_snapshot(&palette, stopped);

        for snapshot in [&by_buttons, &by_palette] {
            assert!(!snapshot.approvals.is_empty());
            assert!(audit_shape(snapshot)
                .iter()
                .any(|line| line.contains("tx.arm")));
        }
        buttons.execute_command(CommandId::StopCapture);
        palette.execute_command(CommandId::StopCapture);
        stop_and_join(&mut buttons);
        stop_and_join(&mut palette);
    }

    #[test]
    fn f9_starts_and_shift_f9_stops_but_start_waits_for_dialogs() {
        let press = |app: &mut App, modifiers| {
            let input = egui::RawInput {
                events: vec![keymap::key_event(egui::Key::F9, modifiers)],
                ..Default::default()
            };
            // A new context has no held key from the previous press.
            run_ui_frame(&egui::Context::default(), input, |ui| {
                keymap::note(ui.ctx());
                app.command_shortcuts(ui.ctx());
            });
        };
        let mut app = App::new(false, None);
        app.about_open = true;
        press(&mut app, egui::Modifiers::NONE);
        assert!(app.capture.is_none());
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Close the open dialog first.")
        );

        app.about_open = false;
        press(&mut app, egui::Modifiers::NONE);
        assert!(app.capture.is_some());
        // A second Start keeps the running measurement and says why.
        press(&mut app, egui::Modifiers::NONE);
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Capture is already running.")
        );

        // Stop also works behind a dialog.
        app.about_open = true;
        press(&mut app, egui::Modifiers::SHIFT);
        assert!(app.capture.as_ref().is_some_and(Capture::is_stopping));
        stop_and_join(&mut app);
    }

    #[test]
    fn a_changed_key_runs_its_command_and_the_start_page_only_opens_projects() {
        let ctx = egui::Context::default();
        let mut custom = keymap::Custom::default();
        let keys = "Ctrl+Shift+D".parse().unwrap();
        custom.assign(CommandId::SystemDiagnostics, keys).unwrap();
        keymap::install(&ctx, &custom);
        let press = |app: &mut App, key, modifiers| {
            let input = egui::RawInput {
                events: vec![keymap::key_event(key, modifiers)],
                ..Default::default()
            };
            run_ui_frame(&ctx, input, |ui| {
                keymap::note(ui.ctx());
                app.command_shortcuts(ui.ctx());
            });
        };
        let both = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        let mut app = App::new(false, None);
        press(&mut app, egui::Key::D, both);
        assert!(app.developer_diagnostics_open);

        let mut launcher = App::new_with_project_mode(false, None, true);
        launcher.project = project_ui::ProjectUi::with_store_path(None);
        press(&mut launcher, egui::Key::F9, egui::Modifiers::NONE);
        assert!(launcher.capture.is_none() && launcher.layout_message.is_none());
        press(&mut launcher, egui::Key::N, egui::Modifiers::COMMAND);
        assert_eq!(launcher.setup_section, Some(SetupSection::Project));
    }

    /// An app with one macro and a function that draws frames until `done`.
    fn app_with_macro(steps: &[&str]) -> App {
        let steps = steps.iter().map(|name| match name.parse() {
            Ok(ms) => macros::Step::WaitMs(ms),
            Err(_) => macros::Step::Run((*name).to_owned()),
        });
        let mut app = App::new(false, None);
        app.shell_preferences.commands_mut().macros = vec![macros::Macro {
            name: "Run".into(),
            keys: None,
            steps: steps.collect(),
        }];
        app
    }

    fn advance_until(app: &mut App, done: impl Fn(&App) -> bool) {
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(app) {
            assert!(Instant::now() < deadline, "macro timed out");
            app.advance_macro(&ctx);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_macro_runs_commands_of_two_modules_in_order_and_logs_them() {
        let mut app = app_with_macro(&[
            "measurement.start",
            "measurement.start",
            "20",
            "help.system_diagnostics",
            "measurement.stop",
        ]);
        app.execute_command(CommandId::Macro(0));
        assert!(app.capture.is_none(), "steps run frame by frame");
        let another = app.command_availability(CommandId::Macro(0));
        assert_eq!(another, Some("Another macro is running."));
        advance_until(&mut app, |app| app.running_macro.is_none());
        assert!(app.developer_diagnostics_open);
        assert!(app.capture.as_ref().is_some_and(Capture::is_stopping));
        let log = app.write_console.console.texts("Macro");
        assert_eq!(
            log,
            [
                "Run: started, 5 steps",
                "Run: step 1 of 5, Start capture",
                "Run: step 2 of 5, Start capture was not needed",
                "Run: step 4 of 5, System Diagnostics",
                "Run: step 5 of 5, Stop capture",
                "Run: finished",
            ]
        );
        stop_and_join(&mut app);
    }

    #[test]
    fn a_macro_of_the_project_runs_with_the_same_checks_and_can_be_copied() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("canexus.toml");
        std::fs::write(&manifest, "schema_version = 1\n[project]\nname = 'Bench'\n").unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let mut app = app_with_macro(&["measurement.start"]);
        let files = [
            ("a", "schema_version = 1\nid = 'a'\nname = 'Discard'\nsteps = [{ run = 'measurement.discard' }]"),
            ("b", "schema_version = 1\nid = 'b'\nname = 'Run'\nsteps = [{ wait_ms = 60000 }]"),
            ("c", "schema_version = 1\nid = 'c'\nname = 'Unreadable'"),
        ];
        app.project_macros.follow(Some(&project), files.into_iter());
        let palette = |app: &App| -> Vec<_> {
            let entries = app.palette_entries();
            let macros = entries
                .iter()
                .filter(|entry| entry.category == command_palette::Category::Macros);
            macros.map(|entry| entry.label.clone()).collect()
        };
        assert_eq!(
            palette(&app),
            ["Stop macro", "Run", "Discard (project)", "Run (project)"]
        );

        app.execute_command(CommandId::ProjectMacro(1));
        assert!(app.running_macro.is_none());
        let refused = "Discard: No command measurement.discard for macros in this version";
        assert_eq!(app.layout_message.as_deref(), Some(refused));
        app.execute_command(CommandId::ProjectMacro(0));
        assert!(app.running_macro.is_none());
        app.execute_command(CommandId::ProjectMacro(2));
        assert!(app.running_macro.is_some());
        for id in [CommandId::Macro(0), CommandId::ProjectMacro(2)] {
            assert_eq!(
                app.command_availability(id),
                Some("Another macro is running.")
            );
        }
        app.execute_command(CommandId::StopMacro);

        // The own macro of the same name stays as it is.
        let mut own = app.shell_preferences.commands().macros.clone();
        let item = app.project_macros.get(2).unwrap();
        macros::editor::Editor::default().add_copy(&mut own, item);
        assert_eq!(own[1].name, "Run 2");
        assert_eq!((&own[1].steps, own[1].keys), (&item.steps, None));
        assert_eq!(macros::validate(&own), Ok(()));
    }

    #[test]
    fn a_stop_by_the_user_also_ends_the_macro() {
        for stop in [CommandId::StopCapture, CommandId::StopMacro] {
            let mut app = app_with_macro(&["measurement.start", "60000", "measurement.start"]);
            app.execute_command(CommandId::Macro(0));
            advance_until(&mut app, |app| {
                let running = app.running_macro.as_ref();
                running.is_some_and(|running| running.progress().0 == 2)
            });
            app.execute_command(stop);
            assert!(app.running_macro.is_none());
            let log = app.write_console.console.texts("Macro");
            assert_eq!(
                log.last().map(String::as_str),
                Some("Run: ended at step 2 of 3, stopped by the user")
            );
            // Ending the macro alone leaves the measurement running.
            let stopping = app.capture.as_ref().is_some_and(Capture::is_stopping);
            assert_eq!(stopping, stop == CommandId::StopCapture);
            app.execute_command(CommandId::StopCapture);
            stop_and_join(&mut app);
        }
    }

    #[test]
    fn a_macro_waits_behind_a_dialog_and_does_not_start_with_an_unknown_command() {
        let mut app = app_with_macro(&["measurement.start"]);
        app.execute_command(CommandId::Macro(0));
        app.about_open = true;
        app.advance_macro(&egui::Context::default());
        assert!(app.capture.is_none() && app.running_macro.is_some());
        app.execute_command(CommandId::StopMacro);

        let mut app = app_with_macro(&["measurement.start", "measurement.discard"]);
        app.execute_command(CommandId::Macro(0));
        assert!(app.running_macro.is_none() && app.capture.is_none());
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Run: No command measurement.discard for macros in this version")
        );
    }

    #[test]
    fn stop_all_is_unavailable_without_a_capture() {
        let mut app = App::new(false, None);
        assert!(app
            .command_availability(CommandId::StopAllTransmit)
            .is_some());
        app.execute_command(CommandId::StopAllTransmit);
        assert!(app.capture.is_none());
    }

    #[test]
    fn the_access_audit_panel_is_hidden_by_default_and_opens_from_the_palette() {
        let mut app = App::new(false, None);
        assert!(!app.layout.contains(&Panel::AccessAudit));
        assert!(!default_layout().contains(&Panel::AccessAudit));
        assert!(app
            .command_availability(CommandId::ShowAccessAudit)
            .is_none());
        app.execute_command(CommandId::ShowAccessAudit);
        assert!(app.layout.contains(&Panel::AccessAudit));
        assert!(app
            .command_availability(CommandId::ShowAccessAudit)
            .is_some());
        assert_eq!(panel_label(&Panel::AccessAudit), "Access & Audit");
    }

    #[test]
    fn the_access_audit_panel_draws_without_and_with_a_capture() {
        let context = egui::Context::default();
        run_ui_frame(&context, egui::RawInput::default(), |ui| {
            access_panel::AccessPanel::show(ui, None);
        });
        let mut app = App::new(false, None);
        app.start();
        let link = app.capture.as_ref().unwrap().service();
        let tx = app.capture.as_ref().unwrap().tx();
        wait_for_snapshot(&app, |s| !s.approvals.is_empty());
        for _ in 0..3 {
            run_ui_frame(&context, egui::RawInput::default(), |ui| {
                ui.set_min_size(egui::vec2(800.0, 500.0));
                access_panel::AccessPanel::show(ui, Some(&link));
            });
        }
        app.send.stop_all(Some(&tx));
        stop_and_join(&mut app);
    }

    fn captured_fixture() -> Snapshot {
        let fixture = fixtures::mixed_classic_fd();
        let mut adapter = VirtualCanAdapter::new(
            SourceId::new(1),
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            &fixture,
        )
        .unwrap();
        adapter.start().unwrap();
        adapter.advance_to(25).unwrap();
        let rows = std::iter::from_fn(|| adapter.next_due().unwrap()).collect();
        Snapshot {
            rows,
            ..Snapshot::default()
        }
    }

    #[test]
    fn hidden_trace_tab_or_collapsed_stack_is_not_a_visible_consumer() {
        let layout = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Trace, Panel::ComparisonTrace],
                active: 0,
            }),
            floating: Vec::new(),
        };
        assert!(trace_panel_visible(&layout, Panel::Trace));
        assert!(!trace_panel_visible(&layout, Panel::ComparisonTrace));
        let layout = Layout {
            root: Some(Node::Stack {
                entries: vec![
                    craft_ui::docking::StackEntry {
                        panel: Panel::Trace,
                        open: false,
                        height: None,
                    },
                    craft_ui::docking::StackEntry {
                        panel: Panel::ComparisonTrace,
                        open: true,
                        height: None,
                    },
                ],
            }),
            floating: Vec::new(),
        };
        assert!(!trace_panel_visible(&layout, Panel::Trace));
        assert!(trace_panel_visible(&layout, Panel::ComparisonTrace));
    }

    #[test]
    fn production_start_requires_project_and_has_no_standalone_panels() {
        let mut app = App::new_with_project_mode(false, None, true);
        assert!(app.layout.root.is_none());
        assert!(app.layout.floating.is_empty());
        assert!(app.project.open_project().is_none());
        assert!(app.command_availability(CommandId::StartCapture).is_some());
        assert!(app.command_availability(CommandId::SaveLayout).is_some());
        app.start();
        assert!(app.capture.is_none());
    }

    #[test]
    fn standalone_inspector_keeps_comparison_source() {
        let mut app = App::new(false, None);
        app.inspector_source = Panel::ComparisonTrace;
        app.refresh_project_trace_source();
        assert_eq!(app.inspector_source, Panel::ComparisonTrace);
    }

    #[test]
    fn inspector_state_survives_move_but_not_duplicate_removal_or_project_replacement() {
        use canexus_project::WorkspaceCommand;

        let directory = tempfile::tempdir().unwrap();
        let (pages, layout, views) = project_pages::ProjectPages::open(
            Some(project_pages::sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let original = pages
            .bindings
            .iter()
            .find(|binding| binding.is_inspector())
            .unwrap()
            .panel();
        let source = views.extras[0].0;
        let mut app = App::new(false, None);
        app.project_pages = Some(pages);
        app.install_workspace_page(layout, views, false);
        let snapshot = captured_fixture();
        let state = app.inspector_states.entry(original).or_default();
        state.select_source(Some(source));
        state.pin = Some(property_inspector::FramePin::new(
            source,
            &snapshot,
            &snapshot.rows[0],
        ));
        app.apply_page_command(WorkspaceCommand::AddPage {
            id: "target".into(),
            name: "Target".into(),
        });
        app.apply_page_command(WorkspaceCommand::MoveWidget {
            widget: "inspector-1".into(),
            page: "target".into(),
            tabs: "root".into(),
        });
        assert!(app.layout.contains(&original));
        assert_eq!(app.inspector_states[&original].source(Panel::Trace), source);
        assert!(app.inspector_states[&original].pin.is_some());
        app.apply_page_command(WorkspaceCommand::DuplicateWidget {
            widget: "inspector-1".into(),
            new_id: "inspector-copy".into(),
            title: "Copy".into(),
            page: "target".into(),
            tabs: "root".into(),
        });
        let copy = app
            .project_pages
            .as_ref()
            .unwrap()
            .bindings
            .iter()
            .find(|binding| binding.is_inspector() && binding.panel() != original)
            .unwrap()
            .panel();
        assert!(!app.inspector_states.contains_key(&copy));
        app.apply_page_command(WorkspaceCommand::RemoveWidget {
            widget: "inspector-1".into(),
        });
        assert!(!app.inspector_states.contains_key(&original));
        assert!(app.layout.contains(&copy));
        app.inspector_states
            .entry(copy)
            .or_default()
            .select_source(Some(source));
        app.install_workspace_page(app.layout.clone(), app.current_workspace_views(), false);
        assert!(app.inspector_states.is_empty());
    }

    #[test]
    fn frame_property_grid_renders_in_both_themes_densities_and_scales() {
        use canexus_studio::design_system::{configure_density, native_scope, Density};

        let snapshot = captured_fixture();
        let context = egui::Context::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                configure_density(&context, density);
                for scale in [1.0, 1.5, 2.0] {
                    context.set_pixels_per_point(scale);
                    run_ui_frame(&context, egui::RawInput::default(), |ui| {
                        native_scope(ui, |ui| {
                            assert!(!inspector(
                                ui,
                                "Trace",
                                true,
                                Some(&snapshot.rows[0]),
                                None,
                                &ViewContext::default(),
                                &mut None,
                            ));
                            assert!(!inspector(
                                ui,
                                "Trace",
                                false,
                                None,
                                None,
                                &ViewContext::default(),
                                &mut None,
                            ));
                        });
                    });
                }
            }
        }
    }

    #[test]
    fn project_trace_runtime_survives_page_switch_move_and_duplicate() {
        use canexus_project::WorkspaceCommand;

        let directory = tempfile::tempdir().unwrap();
        let (pages, layout, views) = project_pages::ProjectPages::open(
            Some(project_pages::sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let first = views.extras[0].0;
        let second = views.extras[1].0;
        let mut app = App::new(false, None);
        app.project_pages = Some(pages);
        app.install_workspace_page(layout, views, false);
        let ctx = egui::Context::default();
        let raw = captured_fixture();
        let trace = app.extra_traces.get_mut(&first).unwrap();
        trace.sync(&raw, &[], &ctx);
        trace.show_sequence(42);
        trace.toggle_freeze();

        app.apply_page_command(WorkspaceCommand::AddPage {
            id: "target".into(),
            name: "Target".into(),
        });
        assert!(!app.layout.contains(&first));
        assert!(app.extra_traces[&first].is_frozen());
        app.apply_page_command(WorkspaceCommand::MoveWidget {
            widget: "trace-1".into(),
            page: "target".into(),
            tabs: "root".into(),
        });
        assert!(app.layout.contains(&first));
        assert!(app.extra_traces[&first].is_frozen());
        assert_eq!(
            app.extra_traces
                .get_mut(&first)
                .unwrap()
                .parts()
                .0
                .page_anchor,
            SequenceAnchor::AtOrAfter(42)
        );
        app.apply_page_command(WorkspaceCommand::DuplicateWidget {
            widget: "trace-1".into(),
            new_id: "trace-copy".into(),
            title: "Copy".into(),
            page: "target".into(),
            tabs: "root".into(),
        });
        let copy = app.project_trace_panels()[1];
        assert_ne!(copy, first);
        assert_ne!(copy, second);
        assert!(!app.extra_traces[&copy].is_frozen());
        app.apply_page_command(WorkspaceCommand::RemoveWidget {
            widget: "trace-1".into(),
        });
        assert!(!app.extra_traces.contains_key(&first));
        assert!(app.extra_traces.contains_key(&second));
        assert!(app.extra_traces.contains_key(&copy));
    }

    #[test]
    fn plot_link_selects_exact_raw_id_and_never_a_fixed_aggregate() {
        let snapshot = captured_fixture();
        let event = snapshot.rows[0];
        let mut trace = Trace::default();
        assert!(trace.select_exact_plot_sample(&snapshot, event.id));
        assert_eq!(trace.inspected_frame(&snapshot), Some(&event));
        let foreign = RawEventId {
            source: SourceId::new(event.id.source.get() + 1),
            sequence: event.id.sequence,
        };
        assert!(!trace.select_exact_plot_sample(&snapshot, foreign));
        assert_eq!(trace.selected, Some(event));
        trace.mode = TraceMode::Fixed;
        assert!(!trace.select_exact_plot_sample(&snapshot, event.id));
    }

    /// The sample project with a signal of `event` in its plot on page
    /// "measurement"; page "analysis" with two Traces is shown.
    fn app_with_plot(event: &Observed<CanFrame>) -> (App, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let model = project_pages::sample_project_workspace().unwrap();
        let (active, mut pages) = model.clone().into_parts();
        for widget in pages.iter_mut().flat_map(|page| &mut page.widgets) {
            if widget.id == "graphics-1" {
                let id = event.value.id();
                let binding = plot::DbcSignalBinding {
                    path: None,
                    channel: Some(event.channel.get()),
                    message: id.raw(),
                    extended: id.is_extended(),
                    signal: "Any".into(),
                };
                let view = plot::PlotPreferences {
                    bindings: vec![plot::SignalBinding::Dbc(binding)],
                    ..Default::default()
                };
                widget.configuration = serde_json::to_string(&view).unwrap();
            }
        }
        let model = model.replace_layout(active, pages).unwrap();
        let (pages, layout, views) =
            project_pages::ProjectPages::open(Some(model), directory.path().to_path_buf()).unwrap();
        let mut app = App::new(false, None);
        app.project_pages = Some(pages);
        app.install_workspace_page(layout, views, false);
        (app, directory)
    }

    fn active_page(app: &App) -> &str {
        app.project_pages.as_ref().unwrap().model().active_page()
    }

    #[test]
    fn a_plot_sample_is_shown_in_a_trace_on_another_page() {
        let mut snapshot = captured_fixture();
        let id = snapshot.rows[0].id;
        snapshot.oldest = Some(id.sequence);
        snapshot.newest = snapshot.rows.last().map(|event| event.id.sequence);
        snapshot.replay = Some(replay_find::Finder::default());
        let (mut app, _directory) = app_with_plot(&snapshot.rows[0]);
        let ctx = egui::Context::default();
        let panel = |app: &App, id: &str| app.project_pages.as_ref().unwrap().panel_of(id);
        let first = panel(&app, "trace-1").unwrap();
        app.extra_traces
            .get_mut(&first)
            .unwrap()
            .sync(&snapshot, &[], &ctx);
        app.apply_page_command(canexus_project::WorkspaceCommand::SelectPage {
            page: "measurement".into(),
        });
        // The replay jumped while the Trace was not shown.
        snapshot.epoch += 1;
        let generation = app.signals.data_generation().unwrap();
        app.request_plot_jump(&snapshot, (generation, id));
        assert_eq!(active_page(&app), "analysis");
        assert!(trace_panel_visible(&app.layout, first));
        assert_eq!(app.pending_plot_jump.as_ref().unwrap().panel, first);
        let trace = app.extra_traces.get_mut(&first).unwrap();
        trace.sync(&snapshot, &[], &ctx);
        let anchor = SequenceAnchor::AtOrAfter(id.sequence);
        assert_eq!(trace.trace_mut().page_anchor, anchor);

        // A filtered Trace is passed over for the next one.
        trace
            .trace_mut()
            .controls
            .get_mut(TraceMode::Chronological)
            .id = "123".into();
        app.apply_page_command(canexus_project::WorkspaceCommand::SelectPage {
            page: "measurement".into(),
        });
        app.request_plot_jump(&snapshot, (generation, id));
        let second = panel(&app, "trace-2").unwrap();
        assert!(trace_panel_visible(&app.layout, second));
        assert_eq!(app.pending_plot_jump.as_ref().unwrap().panel, second);
    }

    #[test]
    fn the_bus_statistics_and_a_trace_lead_to_each_other() {
        let mut snapshot = captured_fixture();
        let event = snapshot.rows[0];
        snapshot.oldest = Some(event.id.sequence);
        snapshot.newest = snapshot.rows.last().map(|event| event.id.sequence);
        let (mut app, _directory) = app_with_plot(&event);
        let panel = |app: &App, id: &str| app.project_pages.as_ref().unwrap().panel_of(id);
        let first = panel(&app, "trace-1").unwrap();

        // From the statistics. The result is told there, not in a plot.
        app.request_frame_jump(&snapshot, event.id, None);
        assert!(trace_panel_visible(&app.layout, first));
        assert_eq!(app.pending_plot_jump.as_ref().unwrap().panel, first);
        assert!(app.timing_view.notice.is_some());
        app.signals.reset_session();
        app.poll_plot_jump(&snapshot);
        assert!(app.pending_plot_jump.is_some(), "independent of signals");
        snapshot.epoch += 1;
        app.poll_plot_jump(&snapshot);
        assert!(app.pending_plot_jump.is_none());

        // Every Trace shows only the latest frames: one of them, in front,
        // lists all. Not one with a filter.
        let ids = ["trace-1", "trace-2"];
        let traces = ids.map(|id| panel(&app, id).unwrap());
        for trace in app.extra_traces.values_mut() {
            trace.trace_mut().mode = TraceMode::Fixed;
        }
        let filter = |app: &mut App, id: &str| {
            let trace = app.extra_traces.get_mut(&first).unwrap().trace_mut();
            trace.controls.get_mut(TraceMode::Fixed).id = id.into();
        };
        let page = active_page(&app).to_owned();
        filter(&mut app, "123");
        app.request_frame_jump(&snapshot, event.id, None);
        let other = app.pending_plot_jump.take().map(|request| request.panel);
        assert_ne!(other, Some(first));
        app.apply_page_command(canexus_project::WorkspaceCommand::SelectPage { page });
        filter(&mut app, "");
        for panel in traces {
            if let Some(trace) = app.extra_traces.get_mut(&panel) {
                trace.trace_mut().mode = TraceMode::Fixed;
            }
        }
        app.request_frame_jump(&snapshot, event.id, None);
        let shown = app.pending_plot_jump.as_ref().unwrap().panel;
        assert!(trace_panel_visible(&app.layout, shown));
        let trace = app.extra_traces.get_mut(&shown).unwrap().trace_mut();
        assert_eq!(trace.mode, TraceMode::Chronological);

        // And back: a message without a cycle time says why.
        app.timing_view.notice = None;
        let trace = app.extra_traces.get_mut(&first).unwrap();
        trace.trace_mut().show_in_statistics = Some(event);
        let request = app.take_statistics_request().unwrap();
        assert!(app.take_statistics_request().is_none());
        app.show_frame_in_statistics(&request);
        assert!(app.layout.contains(&Panel::BusStatistics));
        assert!(app.timing_view.notice.is_some());

        // A section of the Trace belongs to its measurement.
        let ctx = egui::Context::default();
        let bounds = timing_section::Bounds {
            first: event.id.sequence,
            last: event.id.sequence + 1,
            epoch: snapshot.epoch,
        };
        let trace = app.extra_traces.get_mut(&first).unwrap();
        trace.trace_mut().time_section = Some(bounds);
        let request = app.take_section_request().unwrap();
        assert!(app.take_section_request().is_none());
        app.time_section(request, &snapshot, &ctx);
        app.timing_view.follow(&snapshot, &[], &ctx);
        assert!(app.timing_view.notice.is_none());
        snapshot.epoch += 1;
        app.timing_view.follow(&snapshot, &[], &ctx);
        assert!(app.timing_view.notice.is_some());
    }

    #[test]
    fn a_trace_frame_is_shown_in_a_plot_on_another_page() {
        let snapshot = captured_fixture();
        let event = snapshot.rows[0];
        let other = *snapshot
            .rows
            .iter()
            .find(|row| row.value.id() != event.value.id())
            .unwrap();
        let (mut app, _directory) = app_with_plot(&event);
        app.signals.request_frame(&event);
        let request = app.signals.take_frame_request().unwrap();
        app.show_frame_in_plot(&request);
        assert_eq!(active_page(&app), "measurement");
        assert_eq!(app.signals.frame_notice(event.id), None);
        // Nothing shows the other message: the same plot shows its time.
        app.apply_page_command(canexus_project::WorkspaceCommand::SelectPage {
            page: "analysis".into(),
        });
        app.show_frame_in_plot(&other);
        assert_eq!(active_page(&app), "measurement");
        assert_eq!(app.signals.frame_notice(other.id), None);
    }

    #[test]
    fn plot_jump_waits_for_exact_page_and_preserves_other_view() {
        let mut app = App::new(false, None);
        app.layout = default_layout();
        app.trace = Trace::default();
        let mut snapshot = captured_fixture();
        let id = snapshot.rows[0].id;
        snapshot.oldest = Some(id.sequence);
        snapshot.newest = snapshot.rows.last().map(|event| event.id.sequence);
        let other_anchor = SequenceAnchor::Before(42);
        app.comparison_trace.page_anchor = other_anchor;
        let anchor = SequenceAnchor::AtOrAfter(id.sequence);
        app.request_plot_jump(&snapshot, (app.signals.data_generation().unwrap(), id));
        assert_eq!(app.trace.page_anchor, anchor);
        assert_eq!(app.comparison_trace.page_anchor, other_anchor);
        assert!(!app.trace.controls.get(app.trace.mode).follow);
        assert!(app.pending_plot_jump.is_some());
        // A stale page cannot complete the request, even if it happens to contain the ID.
        app.poll_plot_jump(&snapshot);
        assert!(app.pending_plot_jump.is_some());
        assert!(app.trace.selected.is_none());
        snapshot.anchors[0] = anchor;
        app.poll_plot_jump(&snapshot);
        assert!(app.pending_plot_jump.is_none());
        assert_eq!(app.trace.selected.map(|event| event.id), Some(id));
        assert_eq!(app.inspector_source, Panel::Trace);
    }

    #[test]
    fn plot_jump_rejects_foreign_source_and_cancels_on_generation_change() {
        let mut app = App::new(false, None);
        app.layout = default_layout();
        app.trace = Trace::default();
        let mut snapshot = captured_fixture();
        let id = snapshot.rows[0].id;
        snapshot.oldest = Some(id.sequence);
        snapshot.newest = snapshot.rows.last().map(|event| event.id.sequence);
        let foreign = RawEventId {
            source: SourceId::new(id.source.get() + 1),
            sequence: id.sequence,
        };
        app.request_plot_jump(&snapshot, (app.signals.data_generation().unwrap(), foreign));
        snapshot.anchors[0] = SequenceAnchor::AtOrAfter(id.sequence);
        app.poll_plot_jump(&snapshot);
        assert!(app.pending_plot_jump.is_none());
        assert!(app.trace.selected.is_none());

        app.request_plot_jump(&snapshot, (app.signals.data_generation().unwrap(), id));
        app.signals.reset_session();
        app.poll_plot_jump(&snapshot);
        assert!(app.pending_plot_jump.is_none());
        assert!(app.trace.selected.is_none());
    }

    #[test]
    fn trace_marks_transmitted_frames_and_inspector_explains_their_timestamp() {
        let snapshot = captured_fixture();
        let rx = snapshot
            .rows
            .iter()
            .find(|row| row.direction == EventDirection::Rx)
            .unwrap();
        let tx = snapshot
            .rows
            .iter()
            .find(|row| row.direction == EventDirection::Tx)
            .unwrap();
        let cell = |event| {
            trace_cell(
                &TraceRow {
                    event,
                    first_sequence: event.id.sequence,
                    count: 1,
                    cycle_ticks: None,
                    delta_ns: None,
                    previous: None,
                    gap_since_previous: false,
                    accompanies: false,
                },
                Column::Channel,
                &ViewContext::default(),
            )
        };
        assert_eq!(cell(rx), "CAN 1");
        assert_eq!(cell(tx), "CAN 1 Tx");
        let context = egui::Context::default();
        run_ui_frame(&context, egui::RawInput::default(), |ui| {
            assert!(!inspector(
                ui,
                "Trace",
                true,
                Some(tx),
                None,
                &ViewContext::default(),
                &mut None,
            ));
        });
        assert!(tx_timestamp_note(tx)
            .unwrap()
            .contains("Synthetic clock of the adapter's transmit observation"));
        assert_eq!(tx_timestamp_note(rx), None);
    }

    #[test]
    fn bus_event_rows_toolbar_and_inspector_render_and_fixed_mode_keeps_the_toggle_inert() {
        use canexus_core::{
            can::bus_event::{CanBusEvent, CanBusState},
            event::RawEventId,
        };
        let frame = captured_fixture().rows[0];
        let event = Observed {
            id: RawEventId {
                source: frame.id.source,
                sequence: 3,
            },
            channel: frame.channel,
            timestamp: frame.timestamp,
            direction: EventDirection::Rx,
            value: CanBusEvent::StateChange {
                state: CanBusState::ErrorPassive,
                tec: 128,
                rec: 0,
            },
        };
        let context = egui::Context::default();
        run_ui_frame(&context, egui::RawInput::default(), |ui| {
            let mut columns = workspace_layout::TraceColumns::default();
            for hide_data in [false, true] {
                if hide_data {
                    if let Some(visible) = columns.visible_mut(Column::Data) {
                        *visible = false;
                    }
                }
                let shown = visible_columns(TraceMode::Chronological, &columns);
                assert!(!trace_bus_events::draw_row(
                    ui,
                    &event,
                    &shown,
                    false,
                    &ViewContext::default(),
                    trace_bus_events::RowPresentation {
                        placement: trace_bus_events::Placement::Timestamp,
                        projected_time: None,
                        count: None,
                    },
                ));
            }
            assert!(!trace_bus_events::inspector(
                ui,
                &event,
                None,
                &ViewContext::default()
            ));
            let mut view = trace_bus_events::BusEventView::default();
            trace_bus_events::toolbar(ui, &mut view, TraceMode::Fixed, false);
            trace_bus_events::loss_status(ui, 7);
            trace_bus_events::toolbar(ui, &mut view, TraceMode::Chronological, true);
            assert!(view.show && view.selected.is_none());
        });
    }

    #[test]
    fn app_starts_disarmed_with_send_in_the_right_hand_group() {
        let app = App::new(true, None);
        assert!(!app.send.is_armed());
        assert!(app.layout.contains(&Panel::Send));
    }

    #[test]
    fn trigger_panel_is_in_the_default_layout_and_bookmarks_page_the_primary_trace() {
        let mut app = App::new(false, None);
        assert!(app.layout.contains(&Panel::Trigger));
        assert_eq!(app.trigger.definition_count(), 0, "no persisted triggers");
        app.frozen[0] = Some(Snapshot::default());
        app.show_sequence(42);
        assert_eq!(app.trace.page_anchor, SequenceAnchor::AtOrAfter(42));
        assert_eq!(app.comparison_trace.page_anchor, SequenceAnchor::Latest);
        assert!(app.frozen[0].is_none());
        assert!(!app.trace.controls.get_mut(app.trace.mode).follow);
    }

    /// The captured fixture with its first message repeated at the end;
    /// returns the snapshot and both frames, older first.
    fn repeated_message() -> (Snapshot, Observed<CanFrame>, Observed<CanFrame>) {
        let snapshot = captured_fixture();
        let older = snapshot.rows[0];
        let mut newer = older;
        newer.id.sequence = snapshot.rows.last().unwrap().id.sequence + 1;
        let rows = snapshot.rows.iter().copied().chain([newer]).collect();
        (Snapshot { rows, ..snapshot }, older, newer)
    }

    #[test]
    fn selection_intent_survives_mode_changes_without_substitution() {
        let (snapshot, older, newer) = repeated_message();
        let latest = *snapshot
            .rows
            .iter()
            .rev()
            .find(|event| same_identity(event, &older))
            .unwrap();
        assert_eq!(latest.id, newer.id);

        // A Chronological selection is one exact occurrence: Fixed shows it,
        // never the newer frame of its row, and says so.
        let mut trace = Trace::default();
        trace.select(older);
        trace.mode = TraceMode::Fixed;
        trace.sync_selection(&snapshot.rows);
        assert_eq!(
            trace.inspected_frame(&snapshot).map(|e| e.id),
            Some(older.id)
        );
        assert_eq!(
            trace.historical_selection(&snapshot.rows),
            Some(older.id.sequence)
        );
        // Back in Chronological it is still that occurrence.
        trace.mode = TraceMode::Chronological;
        trace.sync_selection(&snapshot.rows);
        assert_eq!(trace.selected.map(|e| e.id), Some(older.id));
        assert_eq!(trace.historical_selection(&snapshot.rows), None);

        // A Fixed selection follows its row, and after a switch stays on
        // exactly the frame the row last showed.
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            ..Trace::default()
        };
        trace.select(older);
        trace.sync_selection(&snapshot.rows);
        assert_eq!(trace.selected.map(|e| e.id), Some(latest.id));
        assert_eq!(trace.historical_selection(&snapshot.rows), None);
        trace.mode = TraceMode::Chronological;
        trace.sync_selection(&snapshot.rows);
        assert_eq!(trace.selected_in, TraceMode::Chronological);
        assert_eq!(
            trace.inspected_frame(&snapshot).map(|e| e.id),
            Some(latest.id)
        );
        // The occurrence no longer follows newer frames when back in Fixed.
        trace.mode = TraceMode::Fixed;
        let earlier = Snapshot {
            rows: snapshot.rows[..=snapshot
                .rows
                .iter()
                .position(|event| event.id == older.id)
                .unwrap()]
                .into(),
            ..Snapshot::default()
        };
        trace.sync_selection(&earlier.rows);
        assert_eq!(trace.selected.map(|e| e.id), Some(latest.id));
        assert_eq!(trace.inspected_frame(&earlier), None, "not retained");
        // Retained but outside the page: the exact frame itself, not the
        // row's frame.
        let retained = Snapshot {
            oldest: Some(0),
            newest: Some(latest.id.sequence),
            ..earlier
        };
        assert_eq!(
            trace.inspected_frame(&retained).map(|e| e.id),
            Some(latest.id)
        );
    }

    #[test]
    fn show_source_frame_opens_the_exact_occurrence_without_clearing_filters() {
        let (snapshot, older, _) = repeated_message();
        let mut app = App::new(false, None);
        app.trace.mode = TraceMode::Fixed;
        app.trace.controls.get_mut(TraceMode::Chronological).id = "0x7FF".into();
        app.trace.show_source_frame(Panel::Trace, older);
        assert_eq!(app.trace.mode, TraceMode::Chronological);
        assert_eq!(app.trace.selected.map(|e| e.id), Some(older.id));
        assert_eq!(app.trace.selected_in, TraceMode::Chronological);
        let retained = Snapshot {
            oldest: Some(0),
            newest: Some(10_000),
            ..snapshot.clone()
        };
        app.apply_bookmark_requests(&retained);
        assert_eq!(
            app.trace.page_anchor,
            SequenceAnchor::AtOrAfter(older.id.sequence)
        );
        assert!(!app.trace.controls.get(TraceMode::Chronological).follow);
        assert_eq!(
            app.trace.controls.get(TraceMode::Chronological).id,
            "0x7FF",
            "filters are not cleared"
        );

        // Evicted: the selection stays, the notice names the source frame.
        app.trace.page_anchor = SequenceAnchor::Latest;
        app.trace.show_source_frame(Panel::Trace, older);
        let evicted = Snapshot {
            oldest: Some(older.id.sequence + 1),
            newest: Some(older.id.sequence + 10),
            ..Snapshot::default()
        };
        app.apply_bookmark_requests(&evicted);
        assert_eq!(app.trace.page_anchor, SequenceAnchor::Latest);
        assert_eq!(app.trace.selected.map(|e| e.id), Some(older.id));

        // Command palette: the followed Trace's selection.
        let mut app = App::new(false, None);
        assert!(matching_commands("source frame")
            .iter()
            .any(|command| command.id == CommandId::TraceShowSourceFrame));
        app.inspector_source = Panel::ComparisonTrace;
        app.execute_command(CommandId::TraceShowSourceFrame);
        assert!(app
            .layout_message
            .as_deref()
            .is_some_and(|text| text.contains("no frame is selected")));
        app.comparison_trace.mode = TraceMode::Fixed;
        app.comparison_trace.select(older);
        app.execute_command(CommandId::TraceShowSourceFrame);
        assert_eq!(app.comparison_trace.mode, TraceMode::Chronological);
        assert_eq!(
            app.trace.mode,
            TraceMode::Chronological,
            "other view untouched"
        );
        assert_eq!(app.comparison_trace.selected.map(|e| e.id), Some(older.id));
    }

    #[test]
    fn bookmark_jump_pages_one_view_and_reports_evicted_events() {
        let mut app = App::new(false, None);
        assert!(Rc::ptr_eq(
            &app.trace.bookmarks,
            &app.comparison_trace.bookmarks
        ));
        app.frozen = [Some(Snapshot::default()), None];
        let snapshot = Snapshot {
            oldest: Some(100),
            newest: Some(200),
            ..Snapshot::default()
        };
        let bookmarks = Rc::clone(&app.trace.bookmarks);
        bookmarks
            .borrow_mut()
            .request_jump(Panel::ComparisonTrace, 150);
        app.apply_bookmark_requests(&snapshot);
        assert_eq!(
            app.comparison_trace.page_anchor,
            SequenceAnchor::AtOrAfter(150)
        );
        assert_eq!(app.trace.page_anchor, SequenceAnchor::Latest);
        assert!(app.frozen[0].is_some(), "other view keeps its freeze");
        assert!(
            !app.comparison_trace
                .controls
                .get_mut(app.comparison_trace.mode)
                .follow
        );
        assert!(app.trace.controls.get_mut(app.trace.mode).follow);

        // A frozen view is not jumped: freeze and Follow stay as they were.
        bookmarks.borrow_mut().request_jump(Panel::Trace, 150);
        app.apply_bookmark_requests(&snapshot);
        assert_eq!(app.trace.page_anchor, SequenceAnchor::Latest);
        assert!(app.frozen[0].is_some());
        assert!(app.trace.controls.get_mut(app.trace.mode).follow);

        // Evicted: no paging.
        app.frozen[0] = None;
        bookmarks.borrow_mut().request_jump(Panel::Trace, 5);
        app.apply_bookmark_requests(&snapshot);
        assert_eq!(app.trace.page_anchor, SequenceAnchor::Latest);
        assert!(app.trace.controls.get_mut(app.trace.mode).follow);
    }

    #[test]
    fn bookmark_jump_with_an_active_query_changes_nothing() {
        let mut app = App::new(false, None);
        let mut snapshot = Snapshot {
            oldest: Some(100),
            newest: Some(200),
            ..Snapshot::default()
        };
        snapshot.query[0] = Some(Arc::new(trace_query_view::QueryView {
            stats: Arc::from(Vec::new()),
            state: Default::default(),
        }));
        app.trace
            .bookmarks
            .borrow_mut()
            .request_jump(Panel::Trace, 150);
        app.apply_bookmark_requests(&snapshot);
        assert_eq!(app.trace.page_anchor, SequenceAnchor::Latest);
        assert!(app.trace.controls.get_mut(app.trace.mode).follow);
        assert!(app.frozen[0].is_none());
    }

    #[test]
    fn trace_filters_and_sorts_captured_rows() {
        let snapshot = captured_fixture();
        let mut trace = Trace::default();
        trace.controls.get_mut(trace.mode).id = "0X1ABCDE".into();
        assert_eq!(
            trace.rows(&snapshot).unwrap()[0].event.id,
            RawEventId {
                source: SourceId::new(1),
                sequence: 1
            }
        );
        trace.controls.get_mut(trace.mode).id = "bogus".into();
        assert!(trace.rows(&snapshot).is_err());
        let controls = trace.controls.get_mut(trace.mode);
        controls.id.clear();
        controls.sort = Column::Id;
        controls.descending = true;
        controls.format = Some(CanFormat::Classic);
        trace.columns.id = false;
        assert!(!trace.columns.visible(Column::Id));
        assert_eq!(
            trace
                .rows(&snapshot)
                .unwrap()
                .iter()
                .map(|row| row.event.id.sequence)
                .collect::<Vec<_>>(),
            [2, 0, 3]
        );
    }

    #[test]
    fn id_expressions_are_independent_across_trace_panels_and_modes() {
        let snapshot = captured_fixture();
        let mut primary = Trace::default();
        let mut comparison = Trace::default();
        primary.controls.get_mut(TraceMode::Chronological).id = "120/7F0".into();
        primary.controls.get_mut(TraceMode::Fixed).id = "!123".into();
        comparison.controls.get_mut(TraceMode::Chronological).id = "123,1ABCDE".into();

        let rows = primary.rows(&snapshot).unwrap();
        assert!(!rows.is_empty());
        assert!(rows
            .iter()
            .all(|row| row.event.value.id().raw() & 0x7f0 == 0x120));
        let rows = comparison.rows(&snapshot).unwrap();
        assert!(rows.iter().any(|row| row.event.value.id().raw() == 0x123));
        assert!(rows
            .iter()
            .any(|row| row.event.value.id().raw() == 0x1a_bcde));
        assert!(rows
            .iter()
            .all(|row| matches!(row.event.value.id().raw(), 0x123 | 0x1a_bcde)));

        primary.mode = TraceMode::Fixed;
        assert!(primary
            .rows(&snapshot)
            .unwrap()
            .iter()
            .all(|row| row.event.value.id().raw() != 0x123));
        primary.controls.get_mut(TraceMode::Fixed).clear_filters();
        assert_eq!(primary.controls.get(TraceMode::Chronological).id, "120/7F0");
        assert_eq!(
            comparison.controls.get(TraceMode::Chronological).id,
            "123,1ABCDE"
        );
    }

    #[test]
    fn row_filter_actions_use_displayed_values_without_changing_other_columns() {
        let snapshot = captured_fixture();
        let mut trace = Trace::default();
        let rows = project_rows(snapshot.rows.iter(), TraceMode::Chronological);
        let row = &rows[0];
        let controls = trace.controls.get_mut(TraceMode::Chronological);
        controls.channel = "1".into();
        controls.filter_row(Column::Id, row, false, &ViewContext::default());
        assert_eq!(controls.id, format!("{:X}", row.event.value.id().raw()));
        assert_eq!(controls.channel, "1");
        assert!(!controls.follow);
        controls.clear_column_filter(Column::Channel);
        assert!(controls
            .parse_filters()
            .unwrap()
            .matches(row, &ViewContext::default()));
        controls.filter_row(Column::Id, row, true, &ViewContext::default());
        assert!(!controls
            .parse_filters()
            .unwrap()
            .matches(row, &ViewContext::default()));
        controls.clear_column_filter(Column::Id);
        controls.filter_row(Column::Data, row, false, &ViewContext::default());
        assert!(controls.data.starts_with('='));
        assert!(controls
            .parse_filters()
            .unwrap()
            .matches(row, &ViewContext::default()));
        controls.filter_row(Column::Data, row, true, &ViewContext::default());
        assert!(!controls
            .parse_filters()
            .unwrap()
            .matches(row, &ViewContext::default()));
        controls.clear_column_filter(Column::Data);
        controls.filter_row(Column::Format, row, true, &ViewContext::default());
        assert!(!controls
            .parse_filters()
            .unwrap()
            .matches(row, &ViewContext::default()));
        controls.clear_column_filter(Column::Format);
        controls.filter_row(Column::Cycle, row, false, &ViewContext::default());
        assert!(controls.cycle_ms.is_empty());
        assert!(controls
            .parse_filters()
            .unwrap()
            .matches(row, &ViewContext::default()));
        assert!(trace.controls.get(TraceMode::Fixed).id.is_empty());
    }

    #[test]
    fn row_copy_respects_visible_column_order_and_fixed_projection() {
        let snapshot = captured_fixture();
        let rows = project_rows(snapshot.rows.iter(), TraceMode::Fixed);
        let row = &rows[0];
        let columns = [
            (Column::Data, "Data", 82.0),
            (Column::Sequence, "Sequence", SEQUENCE_WIDTH),
            (Column::Count, "Count", 72.0),
        ];
        assert_eq!(
            trace_row_tsv(row, &columns, &ViewContext::default()),
            format!(
                "{}\t{}\t{}",
                payload(row.event.value.data()),
                row.first_sequence,
                row.count
            )
        );
    }

    #[test]
    fn column_projection_keeps_sequence_and_fixed_columns_mode_specific() {
        let columns = workspace_layout::TraceColumns {
            sequence: true,
            time: false,
            count: false,
            delta: false,
            dir: false,
            name: false,
            dlc: false,
            ..workspace_layout::TraceColumns::default()
        };
        let chronological = visible_columns(TraceMode::Chronological, &columns)
            .into_iter()
            .map(|(column, _, _)| column)
            .collect::<Vec<_>>();
        assert_eq!(
            chronological,
            [
                Column::Sequence,
                Column::Channel,
                Column::Id,
                Column::Format,
                Column::Data
            ]
        );

        let fixed = visible_columns(TraceMode::Fixed, &columns)
            .into_iter()
            .map(|(column, _, _)| column)
            .collect::<Vec<_>>();
        assert_eq!(
            fixed,
            [
                Column::Sequence,
                Column::Channel,
                Column::Id,
                Column::Format,
                Column::Data,
                Column::Cycle
            ]
        );
    }

    #[test]
    fn column_order_width_and_reset_are_independent_per_trace() {
        let mut primary = Trace::default();
        let mut comparison = Trace::default();
        primary.columns.width_data = 180.0;
        primary.columns.move_column(Column::Data, Column::Sequence);
        comparison.columns.width_data = 240.0;
        comparison.columns.move_column(Column::Id, Column::Time);

        assert_eq!(primary.columns.width(Column::Data), 180.0);
        assert_eq!(comparison.columns.width(Column::Data), 240.0);
        assert_eq!(primary.columns.order[0], Column::Data);
        assert_eq!(comparison.columns.order[1], Column::Id);

        primary.reset_columns();
        assert_eq!(primary.columns, workspace_layout::TraceColumns::default());
        assert_eq!(comparison.columns.width(Column::Data), 240.0);
        assert_eq!(comparison.columns.order[1], Column::Id);
    }

    #[test]
    fn side_tools_are_per_view_and_fall_back_in_narrow_panes() {
        let mut primary = Trace::default();
        let comparison = Trace::default();
        primary.tool_edge = trace_filter_ui::Edge::Right;
        primary.controls.get_mut(TraceMode::Chronological).id = "123".into();
        assert_eq!(
            trace_side_width(primary.tool_edge.is_side(), 1000.0),
            Some(296.0)
        );
        assert_eq!(
            trace_side_width(primary.tool_edge.is_side(), 740.0),
            Some(296.0)
        );
        assert_eq!(trace_side_width(primary.tool_edge.is_side(), 739.0), None);
        assert_eq!(
            trace_side_width(comparison.tool_edge.is_side(), 1000.0),
            Some(296.0)
        );
        assert!(!comparison.filters_open);
        assert!(!comparison.columns_open);
        assert_eq!(primary.controls.get(TraceMode::Chronological).id, "123");
    }

    #[test]
    fn light_and_dark_clear_colors_match_the_opaque_panel_background() {
        let context = egui::Context::default();
        configure_theme(&context);
        let app = App::new(false, None);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            run_ui_frame(&context, egui::RawInput::default(), |ui| {
                let visuals = ui.visuals();
                assert_eq!(
                    eframe::App::clear_color(&app, visuals),
                    visuals.panel_fill.to_normalized_gamma_f32()
                );
                assert_eq!(visuals.panel_fill.a(), 255);
                assert_eq!(visuals.dark_mode, theme == egui::Theme::Dark);
            });
        }
    }

    #[test]
    fn comparison_view_collapses_filters_by_default_without_touching_state() {
        assert!(!Trace::default().filters_open, "primary starts collapsed");
        const { assert!(!COMPARISON_FILTERS_OPEN_BY_DEFAULT) };
        const { assert!(DEFAULT_TRACE_SPLIT > 0.4 && DEFAULT_TRACE_SPLIT < 0.7) };
        let mut collapsed = Trace {
            filters_open: false,
            ..Trace::default()
        };
        collapsed.controls.get_mut(TraceMode::Chronological).id = "123".to_owned();
        // Collapsing only hides the editor: the filter stays active and counted.
        let controls = collapsed.controls.get(TraceMode::Chronological);
        assert_eq!(
            active_filter_columns(controls, TraceMode::Chronological).len(),
            1
        );
        assert_eq!(filters_toggle_label(false, 1), "Filters (1 active)");
        assert_eq!(filters_toggle_label(false, 0), "Filters");
        assert_eq!(filters_toggle_label(true, 3), "Filters");
        // The other view and the other mode keep their own state.
        assert!(Trace::default()
            .controls
            .get(TraceMode::Chronological)
            .id
            .is_empty());
        let fixed = collapsed.controls.get(TraceMode::Fixed);
        assert!(active_filter_columns(fixed, TraceMode::Fixed).is_empty());
    }

    #[test]
    fn filter_cells_fill_a_side_editor_and_never_overflow_a_row() {
        assert_eq!(trace_filter_cell_width(300.0, 8.0), 300.0);
        for available in [120.0, 264.0, 476.0, 740.0, 1094.0] {
            let width = trace_filter_cell_width(available, 8.0);
            let columns = ((available + 8.0) / (width + 8.0)).floor();
            assert!(columns >= 1.0 && width * columns + 8.0 * (columns - 1.0) <= available);
        }
    }

    #[test]
    fn new_project_trace_widget_starts_with_filters_collapsed() {
        let mut trace = Trace {
            filters_open: true,
            ..Trace::default()
        };
        project_pages::TraceView::default().restore(&mut trace, false);
        assert!(!trace.filters_open, "new widget starts collapsed");
        let mut source = Trace::default();
        source.controls.get_mut(TraceMode::Chronological).id = "123".into();
        project_pages::TraceView::from_trace(&source).restore(&mut trace, false);
        assert!(trace.filters_open, "saved active filters stay visible");
    }

    #[test]
    fn field_reset_preserves_named_groups_and_bypass_is_explicit() {
        let mode = TraceMode::Chronological;
        let mut trace = Trace::default();
        let controls = trace.controls.get_mut(mode);
        assert_eq!(FilterSummary::new(controls, mode).total(), 0);
        let key = controls.groups.groups[0].key;
        controls
            .groups
            .add_targets(
                key,
                trace_filter_groups::FilterKind::Pass,
                &[trace_filter_groups::Target {
                    id: 0x123,
                    extended: false,
                    channel: None,
                    dbc: None,
                }],
            )
            .unwrap();
        controls.groups.groups[0].enabled = true;
        controls.id = "123".into();
        controls.signal = "Speed > 0".into();
        assert_eq!(FilterSummary::new(controls, mode).total(), 3);
        controls.clear_filters();
        let groups_only = FilterSummary::new(controls, mode);
        assert_eq!(groups_only.fields, 0);
        assert_eq!(
            groups_only.group_label().as_deref(),
            Some("Pass / Stop (1)")
        );
        controls.groups.bypass = true;
        let bypassed = FilterSummary::new(controls, mode);
        assert_eq!(bypassed.total(), 0);
        assert_eq!(bypassed.group_label().as_deref(), Some("Pass / Stop · Off"));
    }

    #[test]
    fn opening_side_filters_closes_the_column_settings() {
        let mut trace = Trace {
            columns_open: true,
            ..Trace::default()
        };
        trace.open_filters();
        assert!(trace.filters_open && !trace.columns_open);
        trace.open_tool(|trace| &mut trace.observers_open);
        assert!(trace.observers_open && !trace.filters_open);
        trace.tool_edge = trace_filter_ui::Edge::Top;
        trace.open_filters();
        assert!(trace.observers_open && trace.filters_open, "room for both");
    }

    #[test]
    fn header_menu_offers_filters_that_have_no_header() {
        let visible = [Column::Id, Column::Time, Column::Channel, Column::Data];
        let column = FilterField::Column;
        let fields = fields_without_header(TraceMode::Chronological, true, &visible);
        assert!(fields.contains(&column(Column::Dlc)) && fields.contains(&FilterField::Signal));
        assert!(!fields.contains(&column(Column::Id)), "has its own header");
        assert!(!fields.contains(&column(Column::Count)), "Fixed mode only");
        let fields = fields_without_header(TraceMode::Fixed, false, &visible);
        assert!(fields.contains(&column(Column::Count)));
        assert!(!fields.contains(&FilterField::Signal), "needs a DBC");
        assert!(fields_without_header(TraceMode::Fixed, false, &FILTER_COLUMNS).is_empty());
    }

    #[test]
    fn filter_rows_offer_every_filterable_column_and_only_show_used_ones() {
        for (column, _, _) in COLUMNS.iter().chain(&OPTIONAL_COLUMNS) {
            assert_eq!(
                column.filterable(),
                FILTER_COLUMNS.contains(column),
                "{column:?}"
            );
        }
        let ctx = egui::Context::default();
        configure_theme(&ctx);
        let mut state = trace_filter_ui::FilterUiState::default();
        let mut controls = ModeControls::default();
        let height = |state: &mut _, controls: &mut _| {
            let mut height = 0.0;
            run_ui_frame(&ctx, egui::RawInput::default(), |ui| {
                height = ui
                    .scope(|ui| {
                        column_filter_rows(
                            ui,
                            state,
                            controls,
                            TraceMode::Chronological,
                            &[],
                            false,
                        );
                    })
                    .response
                    .rect
                    .height();
            });
            height
        };
        assert!(height(&mut state, &mut controls) < 1.0);
        // A filter of a hidden column is visible as soon as it is active.
        controls.dlc = "8".into();
        let one = height(&mut state, &mut controls);
        assert!(one > 10.0);
        // Emptying it by keyboard would drop the row only once focus is gone.
        controls.dlc.clear();
        state.add_field(FilterField::Column(Column::Dlc));
        assert!(height(&mut state, &mut controls) > 10.0);
        assert!(!state.take_focus(FilterField::Column(Column::Dlc)), "once");
        state.clear_fields();
        assert!(height(&mut state, &mut controls) < 1.0);
    }

    #[test]
    fn restored_active_filters_expand_the_filter_row_and_none_leaves_it_collapsed() {
        let mut primary = Trace::default();
        let mut comparison = Trace {
            filters_open: COMPARISON_FILTERS_OPEN_BY_DEFAULT,
            ..Trace::default()
        };
        apply_saved_trace_preferences(&mut primary, &mut comparison, None, None);
        assert!(
            !comparison.filters_open,
            "no active filter keeps it collapsed"
        );

        let mut saved = trace_controls::TracePreferences::default();
        saved.fixed.data = "12 AB".into();
        apply_saved_trace_preferences(&mut primary, &mut comparison, None, Some(saved));
        assert!(comparison.filters_open, "restored filter must be visible");
        assert!(!primary.filters_open);
        assert_eq!(
            comparison_filters_accessible_name(2),
            "Comparison Filters (2 active)"
        );
        assert_eq!(comparison_filters_accessible_name(0), "Comparison Filters");
    }

    #[test]
    fn primary_and_comparison_traces_keep_independent_view_state() {
        let snapshot = captured_fixture();
        let mut primary = Trace::default();
        let mut comparison = Trace::default();
        primary.mode = TraceMode::Fixed;
        primary.controls.get_mut(TraceMode::Fixed).id =
            format!("{:X}", snapshot.rows[0].value.id().raw());
        primary.controls.get_mut(TraceMode::Fixed).sort = Column::Count;
        primary.selected = Some(snapshot.rows[0]);

        comparison.mode = TraceMode::Chronological;
        comparison.controls.get_mut(TraceMode::Chronological).id =
            format!("{:X}", snapshot.rows[1].value.id().raw());
        comparison.controls.get_mut(TraceMode::Chronological).sort = Column::Time;
        comparison.selected = Some(snapshot.rows[1]);

        assert_eq!(primary.rows(&snapshot).unwrap().len(), 1);
        assert_eq!(comparison.rows(&snapshot).unwrap().len(), 1);
        primary.columns.count = false;
        comparison.columns.data = false;
        assert!(!primary.columns.visible(Column::Count));
        assert!(primary.columns.visible(Column::Data));
        assert!(!comparison.columns.visible(Column::Data));
        assert!(comparison.columns.visible(Column::Count));
        assert!(!primary.columns.visible(Column::Sequence), "opt-in");
        assert_eq!(primary.mode, TraceMode::Fixed);
        assert_eq!(comparison.mode, TraceMode::Chronological);
        assert_eq!(primary.controls.get(TraceMode::Fixed).sort, Column::Count);
        assert_eq!(
            comparison.controls.get(TraceMode::Chronological).sort,
            Column::Time
        );
        assert_eq!(primary.selected, Some(snapshot.rows[0]));
        assert_eq!(comparison.selected, Some(snapshot.rows[1]));
    }

    #[test]
    fn replay_seek_resets_page_anchors_but_keeps_selection() {
        let snapshot = captured_fixture();
        let mut app = App::new(false, None);
        app.trace.page_anchor = SequenceAnchor::Before(7);
        app.comparison_trace.page_anchor = SequenceAnchor::AtOrAfter(3);
        app.trace.selected = Some(snapshot.rows[0]);
        app.apply_view_change(recording_ui::ViewChange::Seeked);
        assert_eq!(app.trace.page_anchor, SequenceAnchor::Latest);
        assert_eq!(app.comparison_trace.page_anchor, SequenceAnchor::Latest);
        assert_eq!(app.trace.selected, Some(snapshot.rows[0]));
    }

    #[test]
    fn replay_seek_and_source_switch_reset_the_unseen_reference() {
        let at = |accepted: u64| Snapshot {
            accepted,
            newest: Some(accepted.saturating_sub(1)),
            oldest: Some(0),
            ..Snapshot::default()
        };
        for change in [
            recording_ui::ViewChange::Seeked,
            recording_ui::ViewChange::SourceSwitched,
        ] {
            let mut app = App::new(false, None);
            app.trace.controls.get_mut(app.trace.mode).follow = false;
            app.trace.refresh_unseen(false, &at(10));
            app.trace.refresh_unseen(false, &at(12));
            assert!(app.trace.unseen_label.is_some());
            app.apply_view_change(change);
            assert!(app.trace.unseen_label.is_none());
            // The reference restarts at the next observation, not at 10.
            app.trace.refresh_unseen(false, &at(20));
            assert_eq!(app.trace.unseen_label.as_deref(), Some("0 new since pause"));
        }
    }

    #[test]
    fn unfreezing_while_paged_back_keeps_the_view_paused() {
        let at = |accepted: u64| Snapshot {
            accepted,
            newest: Some(accepted.saturating_sub(1)),
            oldest: Some(0),
            ..Snapshot::default()
        };
        let mut trace = Trace {
            page_anchor: SequenceAnchor::Before(5),
            ..Trace::default()
        };
        trace.refresh_unseen(true, &at(10));
        trace.refresh_unseen(false, &at(13));
        assert_eq!(trace.unseen_label.as_deref(), Some("3 new since pause"));
    }

    /// Fixed rows update in place, and the Follow checkbox is disabled in
    /// Fixed mode by design, so Follow off alone does not pause a Fixed view.
    #[test]
    fn fixed_mode_ignores_follow_but_not_freeze_or_paging() {
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            ..Trace::default()
        };
        trace.controls.get_mut(TraceMode::Fixed).follow = false;
        assert!(!trace.is_paused(false));
        assert!(trace.is_paused(true));
        trace.page_anchor = SequenceAnchor::Before(1);
        assert!(trace.is_paused(false));
    }

    #[test]
    fn any_filter_column_marks_the_unseen_count_as_an_upper_bound() {
        let live = Snapshot {
            accepted: 5,
            newest: Some(4),
            oldest: Some(0),
            ..Snapshot::default()
        };
        for column in [
            Column::Sequence,
            Column::Time,
            Column::Channel,
            Column::Id,
            Column::Data,
            Column::Count,
            Column::Cycle,
            Column::Format,
        ] {
            for mode in [TraceMode::Chronological, TraceMode::Fixed] {
                let mut trace = Trace {
                    mode,
                    page_anchor: SequenceAnchor::Before(1),
                    ..Trace::default()
                };
                let controls = trace.controls.get_mut(mode);
                match controls.column_filter_text_mut(column) {
                    Some(text) => *text = "1".into(),
                    None => controls.format = Some(CanFormat::Fd),
                }
                trace.refresh_unseen(false, &Snapshot::default());
                trace.refresh_unseen(false, &live);
                let label = trace.unseen_label.expect("paused view");
                assert!(label.starts_with("Up to"), "{column:?} {mode:?}: {label}");
            }
        }
    }

    #[test]
    fn unseen_count_is_per_view_and_resets_on_jump_to_live() {
        let mut app = App::new(false, None);
        let at = |accepted: u64| Snapshot {
            accepted,
            newest: Some(accepted.saturating_sub(1)),
            oldest: Some(0),
            ..Snapshot::default()
        };
        app.trace.refresh_unseen(false, &at(10));
        app.comparison_trace.refresh_unseen(false, &at(10));
        assert!(app.trace.unseen_label.is_none());
        app.trace.controls.get_mut(app.trace.mode).follow = false;
        app.trace.refresh_unseen(false, &at(10));
        app.trace.refresh_unseen(false, &at(14));
        app.comparison_trace.refresh_unseen(false, &at(14));
        assert_eq!(app.trace.unseen_label.as_deref(), Some("4 new since pause"));
        assert!(app.comparison_trace.unseen_label.is_none());
        // A freeze pauses every view, including one that follows.
        app.comparison_trace.refresh_unseen(true, &at(14));
        app.comparison_trace.refresh_unseen(true, &at(16));
        assert_eq!(
            app.comparison_trace.unseen_label.as_deref(),
            Some("2 new since pause")
        );
        app.jump_to_live(Panel::Trace);
        assert!(app.trace.unseen_label.is_none());
        app.trace.refresh_unseen(false, &at(20));
        assert!(app.trace.unseen_label.is_none());
        // Paging back also pauses the view.
        app.trace.page_anchor = SequenceAnchor::Before(5);
        app.trace.refresh_unseen(false, &at(20));
        app.trace.refresh_unseen(false, &at(21));
        assert_eq!(app.trace.unseen_label.as_deref(), Some("1 new since pause"));
    }

    #[test]
    fn freeze_is_independent_per_view_and_never_touches_capture() {
        let mut app = App::new(false, None);
        let live = captured_fixture();
        app.toggle_freeze(0, &live);
        assert!(app.frozen[0].is_some() && app.frozen[1].is_none());
        app.toggle_freeze(1, &live);
        assert!(app.frozen[1].is_some());
        // The comparison freeze holds the comparison rows, not the primary ones.
        assert!(Arc::ptr_eq(
            &app.frozen[1].as_ref().unwrap().rows,
            &live.comparison_rows
        ));
        app.toggle_freeze(0, &live);
        assert!(app.frozen[0].is_none() && app.frozen[1].is_some());
        // Each view's unseen reference follows only its own freeze.
        let at = |accepted: u64| Snapshot {
            accepted,
            newest: Some(accepted.saturating_sub(1)),
            oldest: Some(0),
            ..Snapshot::default()
        };
        for (trace, frozen) in [(&mut app.trace, false), (&mut app.comparison_trace, true)] {
            trace.refresh_unseen(frozen, &at(10));
            trace.refresh_unseen(frozen, &at(13));
        }
        assert!(app.trace.unseen_label.is_none());
        assert_eq!(
            app.comparison_trace.unseen_label.as_deref(),
            Some("3 new since pause")
        );
        // Jump to Live on the primary leaves the comparison freeze alone.
        app.jump_to_live(Panel::Trace);
        assert!(app.frozen[1].is_some());
        assert!(app.capture.is_none());
        app.reset_session_view();
        assert!(app.frozen.iter().all(Option::is_none));
    }

    #[test]
    fn jump_to_live_resumes_display_without_changing_other_trace_preferences() {
        let snapshot = captured_fixture();
        let mut app = App::new(false, None);
        app.frozen[0] = Some(snapshot.clone());
        app.trace.mode = TraceMode::Fixed;
        app.trace.controls.get_mut(TraceMode::Fixed).sort = Column::Count;
        let chronological = app.trace.controls.get_mut(TraceMode::Chronological);
        chronological.id = "123".into();
        chronological.sort = Column::Id;
        chronological.descending = true;
        chronological.follow = false;
        app.comparison_trace.mode = TraceMode::Fixed;
        app.comparison_trace.selected = Some(snapshot.rows[0]);

        app.jump_to_live(Panel::Trace);

        assert!(app.frozen[0].is_none());
        assert!(app.capture.is_none());
        assert_eq!(app.trace.mode, TraceMode::Chronological);
        let chronological = app.trace.controls.get(TraceMode::Chronological);
        assert_eq!(chronological.id, "123");
        assert_eq!(chronological.sort, Column::Sequence);
        assert!(!chronological.descending);
        assert!(chronological.follow);
        assert!(app.trace.jump_to_live_pending);
        assert_eq!(app.trace.controls.get(TraceMode::Fixed).sort, Column::Count);
        assert_eq!(app.comparison_trace.mode, TraceMode::Fixed);
        assert_eq!(app.comparison_trace.selected, Some(snapshot.rows[0]));
        assert!(!app.comparison_trace.jump_to_live_pending);
    }

    #[test]
    fn chronological_manual_sort_pauses_only_that_trace() {
        let mut primary = Trace::default();
        let comparison = Trace::default();
        primary.set_sort(Column::Id, false);

        assert_eq!(
            primary.controls.get(TraceMode::Chronological).sort,
            Column::Id
        );
        assert!(!primary.controls.get(TraceMode::Chronological).follow);
        assert!(comparison.controls.get(TraceMode::Chronological).follow);

        // Toggling direction remains a manual sort and keeps following paused.
        primary.set_sort(Column::Id, false);
        assert!(primary.controls.get(TraceMode::Chronological).descending);
        assert!(!primary.controls.get(TraceMode::Chronological).follow);
    }

    #[test]
    fn fixed_manual_sort_does_not_change_follow_state() {
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            ..Trace::default()
        };
        trace.set_sort(Column::Data, false);
        assert_eq!(trace.controls.get(TraceMode::Fixed).sort, Column::Data);
        assert!(trace.controls.get(TraceMode::Fixed).follow);
    }

    #[test]
    fn a_further_header_click_adds_turns_and_removes_a_sort_column() {
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            ..Trace::default()
        };
        let order = |trace: &Trace| -> Vec<_> {
            let columns = trace.controls.get(TraceMode::Fixed).sort_columns();
            columns
                .map(|level| (level.column, level.descending))
                .collect()
        };
        // The capture order leaves no equal rows, so the click replaces it.
        trace.set_sort(Column::Channel, true);
        trace.set_sort(Column::Id, true);
        trace.set_sort(Column::Id, true);
        assert_eq!(
            order(&trace),
            [(Column::Channel, false), (Column::Id, true)]
        );
        trace.set_sort(Column::Count, true);
        // A fourth column is not taken.
        trace.set_sort(Column::Dlc, true);
        assert_eq!(order(&trace).len(), trace_controls::MAX_SORT_COLUMNS);
        trace.set_sort(Column::Id, true);
        assert_eq!(
            order(&trace),
            [(Column::Channel, false), (Column::Count, false)]
        );
        trace.set_sort(Column::Channel, true);
        trace.set_sort(Column::Channel, true);
        assert_eq!(order(&trace), [(Column::Count, false)]);
        trace.set_sort(Column::Id, true);
        // Without Shift the clicked column sorts alone, ascending at first.
        trace.set_sort(Column::Count, false);
        assert_eq!(order(&trace), [(Column::Count, false)]);
        trace.set_sort(Column::Count, true);
        trace.set_sort(Column::Count, true);
        assert_eq!(order(&trace), [(Column::Sequence, false)]);
    }

    #[test]
    fn one_page_sorts_by_several_columns() {
        let snapshot = captured_fixture();
        let mut trace = Trace {
            mode: TraceMode::Chronological,
            ..Trace::default()
        };
        trace.set_sort(Column::Channel, true);
        trace.set_sort(Column::Data, true);
        trace.set_sort(Column::Data, true);
        let rows = trace.rows(&snapshot).unwrap();
        let shown: Vec<_> = rows
            .iter()
            .map(|row| (row.event.channel.get(), row.event.value.data().to_vec()))
            .collect();
        assert!(shown.len() > 2);
        let mut expected = shown.clone();
        expected.sort_by(|a, b| (a.0, &b.1).cmp(&(b.0, &a.1)));
        assert_eq!(shown, expected);
    }

    /// Chronological page `first..=last` of a session holding `0..=newest`.
    fn live_page(first: u64, last: u64, newest: u64, anchor: SequenceAnchor) -> Snapshot {
        let template = captured_fixture().rows[0];
        Snapshot {
            rows: (first..=last)
                .map(|sequence| {
                    let mut event = template;
                    event.id.sequence = sequence;
                    event
                })
                .collect(),
            anchors: [anchor, SequenceAnchor::Latest],
            oldest: Some(0),
            newest: Some(newest),
            ..Snapshot::default()
        }
    }

    /// Draws one Trace frame with the pointer over the rows, optionally turning
    /// the wheel; returns the view a Jump to Live was requested for and the
    /// painted texts.
    fn trace_frame(
        context: &egui::Context,
        trace: &mut Trace,
        snapshot: &Snapshot,
        frozen: bool,
        events: Vec<egui::Event>,
        wheel: f32,
    ) -> (Option<Panel>, Vec<(String, egui::Rect)>) {
        trace_frame_in(1200.0, context, trace, snapshot, frozen, events, wheel)
    }

    /// [`trace_frame`] in a window of this width.
    fn trace_frame_in(
        width: f32,
        context: &egui::Context,
        trace: &mut Trace,
        snapshot: &Snapshot,
        frozen: bool,
        mut events: Vec<egui::Event>,
        wheel: f32,
    ) -> (Option<Panel>, Vec<(String, egui::Rect)>) {
        if wheel != 0.0 {
            events.push(egui::Event::PointerMoved(egui::pos2(300.0, 250.0)));
            events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, wheel),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 400.0),
            )),
            events,
            ..Default::default()
        };
        let (mut source, mut jump, mut freeze) = (Panel::Trace, None, None);
        let mut presets = trace_presets::TracePresets::default();
        let mut output = context.run_ui(input, |ui| {
            let context = TraceContext {
                presets: &mut presets,
                dbc: &[],
                explorer_scope: (0, 0),
                project_dir: None,
                timing: None,
            };
            Panels::trace(
                ui,
                (snapshot, 0, frozen),
                trace,
                &Panel::Trace,
                &mut source,
                context,
                (&mut jump, &mut freeze, &mut None),
            );
        });
        output.textures_delta.clear();
        let mut painted = Vec::new();
        for clipped in &output.shapes {
            texts(&clipped.shape, &mut painted);
        }
        (jump, painted)
    }

    fn follows(trace: &Trace) -> bool {
        trace.controls.get(TraceMode::Chronological).follow
    }

    #[test]
    fn the_horizontal_bar_leaves_the_last_row_clickable() {
        let context = egui::Context::default();
        configure_theme(&context);
        // A few rows and more than fit into the panel.
        for newest in [2, 99] {
            let mut trace = Trace::default();
            let page = live_page(0, newest, newest, SequenceAnchor::Latest);
            let mut frame = |events| {
                let shown =
                    trace_frame_in(420.0, &context, &mut trace, &page, false, events, 0.0).1;
                (trace.selected.map(|event| event.id.sequence), shown)
            };
            for _ in 0..4 {
                frame(Vec::new());
            }
            let row = frame(Vec::new())
                .1
                .into_iter()
                .map(|(_, rect)| rect)
                .max_by(|a, b| a.bottom().total_cmp(&b.bottom()))
                .unwrap();
            // The lower edge of the last row, where the bar was.
            let at = egui::pos2(150.0, row.bottom() - 2.0);
            frame(vec![egui::Event::PointerMoved(at)]);
            let click = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(vec![click(true)]);
            frame(vec![click(false)]);
            assert_eq!(frame(Vec::new()).0, Some(newest));
        }
    }

    #[test]
    fn scrolling_down_at_the_live_end_keeps_following_a_growing_trace() {
        let context = egui::Context::default();
        configure_theme(&context);
        let mut trace = Trace::default();
        let latest = SequenceAnchor::Latest;
        let mut newest = 99;
        for step in 0..40 {
            let wheel = if step > 3 { -1.0 } else { 0.0 };
            newest += 5;
            let page = live_page(0, newest, newest, latest);
            trace_frame(&context, &mut trace, &page, false, Vec::new(), wheel);
            assert!(follows(&trace), "paused at step {step}");
        }
        // Scrolling up still pauses.
        for _ in 0..6 {
            newest += 5;
            let page = live_page(0, newest, newest, latest);
            trace_frame(&context, &mut trace, &page, false, Vec::new(), 40.0);
        }
        assert!(!follows(&trace));
        assert_eq!(trace.page_anchor, latest);
    }

    #[test]
    fn scrolling_down_to_the_newest_page_resumes_following() {
        let context = egui::Context::default();
        configure_theme(&context);
        let anchor = SequenceAnchor::AtOrAfter(100);
        let mut trace = Trace {
            page_anchor: anchor,
            ..Trace::default()
        };
        trace.controls.get_mut(TraceMode::Chronological).follow = false;
        // Newer events exist: the next page is loaded, still paused.
        let page = live_page(100, 104, 200, anchor);
        trace_frame(&context, &mut trace, &page, false, Vec::new(), 0.0);
        trace_frame(&context, &mut trace, &page, false, Vec::new(), -20.0);
        let anchor = SequenceAnchor::AtOrAfter(105);
        assert_eq!(trace.page_anchor, anchor);
        assert!(!follows(&trace));
        // This page ends at the newest event: back to the live end.
        let page = live_page(105, 109, 109, anchor);
        trace_frame(&context, &mut trace, &page, false, Vec::new(), 0.0);
        trace_frame(&context, &mut trace, &page, false, Vec::new(), -20.0);
        assert_eq!(trace.page_anchor, SequenceAnchor::Latest);
        assert!(follows(&trace));
    }

    #[test]
    fn scrolling_a_frozen_trace_never_changes_its_page() {
        let context = egui::Context::default();
        configure_theme(&context);
        let mut trace = Trace::default();
        let page = live_page(100, 104, 104, SequenceAnchor::Latest);
        trace_frame(&context, &mut trace, &page, true, Vec::new(), 0.0);
        trace_frame(&context, &mut trace, &page, true, Vec::new(), 20.0);
        assert_eq!(trace.page_anchor, SequenceAnchor::Latest);
        assert!(follows(&trace));
    }

    #[test]
    fn ticking_follow_returns_to_the_live_end() {
        let context = egui::Context::default();
        configure_theme(&context);
        let anchor = SequenceAnchor::Before(105);
        let mut trace = Trace {
            page_anchor: anchor,
            ..Trace::default()
        };
        trace.controls.get_mut(TraceMode::Chronological).follow = false;
        let page = live_page(100, 104, 200, anchor);
        let (_, painted) = trace_frame(&context, &mut trace, &page, false, Vec::new(), 0.0);
        let pos = painted
            .iter()
            .find(|(text, _)| text == "Follow")
            .expect("Follow checkbox")
            .1
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let press = vec![egui::Event::PointerMoved(pos), button(true)];
        trace_frame(&context, &mut trace, &page, false, press, 0.0);
        let (jump, _) = trace_frame(&context, &mut trace, &page, false, vec![button(false)], 0.0);
        assert_eq!(jump, Some(Panel::Trace), "same as Jump to Live");
        // Unticking only pauses.
        trace.jump_to_live();
        let page = live_page(100, 104, 104, SequenceAnchor::Latest);
        trace_frame(&context, &mut trace, &page, false, vec![button(true)], 0.0);
        let (jump, _) = trace_frame(&context, &mut trace, &page, false, vec![button(false)], 0.0);
        assert_eq!(jump, None);
        assert!(!follows(&trace));
    }

    #[test]
    fn wheel_past_an_edge_is_detected_only_at_that_edge() {
        // Up at the top and down at the bottom push past the page.
        assert_eq!(pushed_edge(1_000.0, 400.0, 0.0, 3.0), Some(PageEdge::Top));
        assert_eq!(
            pushed_edge(1_000.0, 400.0, 600.0, -3.0),
            Some(PageEdge::Bottom)
        );
        assert_eq!(
            pushed_edge(1_000.0, 400.0, 599.5, -3.0),
            Some(PageEdge::Bottom)
        );
        // Scrolling away from an edge or inside the page never pages.
        assert_eq!(pushed_edge(1_000.0, 400.0, 0.0, -3.0), None);
        assert_eq!(pushed_edge(1_000.0, 400.0, 600.0, 3.0), None);
        assert_eq!(pushed_edge(1_000.0, 400.0, 300.0, 3.0), None);
        assert_eq!(pushed_edge(1_000.0, 400.0, 0.0, 0.0), None);
        // A page shorter than the viewport rests at both edges.
        assert_eq!(pushed_edge(300.0, 400.0, 0.0, 3.0), Some(PageEdge::Top));
        assert_eq!(pushed_edge(300.0, 400.0, 0.0, -3.0), Some(PageEdge::Bottom));
    }

    #[test]
    fn edge_paging_follows_the_sequence_sort_direction() {
        let older = Some(SequenceAnchor::Before(10));
        let newer = Some(SequenceAnchor::AtOrAfter(20));
        assert_eq!(edge_page(PageEdge::Top, false, older, newer), older);
        assert_eq!(edge_page(PageEdge::Bottom, false, older, newer), newer);
        assert_eq!(edge_page(PageEdge::Top, true, older, newer), newer);
        assert_eq!(edge_page(PageEdge::Bottom, true, older, newer), older);
        assert_eq!(edge_page(PageEdge::Top, false, None, newer), None);
        assert_eq!(PageEdge::Top.opposite(), PageEdge::Bottom);
    }

    #[test]
    fn adjacent_pages_exist_only_inside_the_retained_range() {
        let mut snapshot = captured_fixture();
        let first = snapshot.rows.first().unwrap().id.sequence;
        let last = snapshot.rows.last().unwrap().id.sequence;
        snapshot.oldest = Some(first);
        snapshot.newest = Some(last);
        assert_eq!(adjacent_pages(&snapshot), (None, None));
        // Older retained events exist below the page only past the first row.
        snapshot.rows = snapshot.rows[1..].into();
        let first = snapshot.rows.first().unwrap().id.sequence;
        snapshot.newest = Some(last + 5);
        assert_eq!(
            adjacent_pages(&snapshot),
            (
                Some(SequenceAnchor::Before(first)),
                Some(SequenceAnchor::AtOrAfter(last + 1))
            )
        );
        assert_eq!(adjacent_pages(&Snapshot::default()), (None, None));
    }

    #[test]
    fn vertical_scroll_pauses_only_when_following_content_leaves_the_end() {
        assert!(left_vertical_end(true, 1_000.0, 400.0, 500.0));
        assert!(!left_vertical_end(true, 1_000.0, 400.0, 600.0));
        assert!(!left_vertical_end(false, 1_000.0, 400.0, 500.0));
        // Content that fits the viewport has no scrollable end to leave.
        assert!(!left_vertical_end(true, 300.0, 400.0, 0.0));
        // Ignore sub-point layout jitter at the end.
        assert!(!left_vertical_end(true, 1_000.0, 400.0, 599.5));
    }

    #[test]
    fn trace_modes_use_distinct_scroll_state() {
        assert_ne!(
            trace_scroll_id_salt(TraceMode::Chronological),
            trace_scroll_id_salt(TraceMode::Fixed)
        );
    }

    #[test]
    fn manual_sort_then_jump_to_live_resumes_latest_sequence_follow() {
        let mut trace = Trace::default();
        trace.set_sort(Column::Time, false);
        assert!(!trace.controls.get(TraceMode::Chronological).follow);

        trace.jump_to_live();
        assert_eq!(trace.mode, TraceMode::Chronological);
        assert_eq!(
            trace.controls.get(TraceMode::Chronological).sort,
            Column::Sequence
        );
        assert!(!trace.controls.get(TraceMode::Chronological).descending);
        assert!(trace.controls.get(TraceMode::Chronological).follow);
        assert_eq!(trace.page_anchor, SequenceAnchor::Latest);
        assert!(trace.jump_to_live_pending);
    }

    #[test]
    fn comparison_jump_to_live_does_not_replace_or_stop_the_capture_session() {
        let mut app = App::new(false, None);
        app.start();
        assert!(app.capture.is_some());
        let output = Arc::clone(&app.output);
        app.frozen = [Some(Snapshot::default()), Some(Snapshot::default())];
        app.trace.mode = TraceMode::Fixed;

        app.jump_to_live(Panel::ComparisonTrace);

        assert!(app.frozen[1].is_none());
        assert!(app.frozen[0].is_some(), "the primary freeze is independent");
        assert!(Arc::ptr_eq(&app.output, &output));
        assert!(app
            .capture
            .as_ref()
            .is_some_and(|capture| !capture.is_stopping()));
        assert_eq!(app.trace.mode, TraceMode::Fixed);
        assert!(!app.trace.jump_to_live_pending);
        assert!(app.comparison_trace.jump_to_live_pending);
    }

    #[test]
    fn starting_a_session_clears_both_selections_but_keeps_comparison_view_settings() {
        let snapshot = captured_fixture();
        let mut app = App::new(false, None);
        app.comparison_trace.mode = TraceMode::Fixed;
        app.comparison_trace.controls.get_mut(TraceMode::Fixed).id = "123".into();
        app.comparison_trace.controls.get_mut(TraceMode::Fixed).sort = Column::Count;
        app.comparison_trace.columns.count = false;
        app.comparison_trace.selected = Some(snapshot.rows[0]);
        app.trace.selected = Some(snapshot.rows[1]);
        app.inspector_source = Panel::ComparisonTrace;
        app.frozen[0] = Some(snapshot);

        app.reset_session_view();

        assert_eq!(app.trace.selected, None);
        assert_eq!(app.comparison_trace.selected, None);
        assert_eq!(app.inspector_source, Panel::Trace);
        assert!(app.frozen[0].is_none());
        assert_eq!(app.comparison_trace.mode, TraceMode::Fixed);
        assert_eq!(
            app.comparison_trace.controls.get(TraceMode::Fixed).id,
            "123"
        );
        assert_eq!(
            app.comparison_trace.controls.get(TraceMode::Fixed).sort,
            Column::Count
        );
        assert!(!app.comparison_trace.columns.visible(Column::Count));
    }

    #[test]
    fn fixed_overwrite_preserves_tied_order_and_updates_inspector_without_rendering_trace() {
        let snapshot = captured_fixture();
        let selected = snapshot.rows[0];
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            selected: Some(selected),
            selected_in: TraceMode::Fixed,
            ..Trace::default()
        };
        trace.controls.get_mut(trace.mode).sort = Column::Format;
        let before: Vec<_> = trace
            .rows(&snapshot)
            .unwrap()
            .iter()
            .map(|row| row.first_sequence)
            .collect();
        let mut overwrite = selected;
        overwrite.id.sequence = 4;
        let updated = Snapshot {
            rows: snapshot.rows.iter().copied().chain([overwrite]).collect(),
            ..snapshot
        };
        let after: Vec<_> = trace
            .rows(&updated)
            .unwrap()
            .iter()
            .map(|row| row.first_sequence)
            .collect();
        assert_eq!(before, after);
        assert_eq!(trace.inspected_frame(&updated), Some(&overwrite));
        trace.mode = TraceMode::Chronological;
        assert_eq!(trace.inspected_frame(&updated), Some(&selected));
        assert_eq!(trace.inspected_frame(&Snapshot::default()), None);
    }

    #[test]
    fn inspector_selection_survives_view_filters_but_requires_a_retained_row() {
        let snapshot = captured_fixture();
        let selected = snapshot.rows[0];

        for mode in [TraceMode::Chronological, TraceMode::Fixed] {
            let other_id = snapshot
                .rows
                .iter()
                .find(|event| event.value.id() != selected.value.id())
                .expect("fixture has more than one CAN ID")
                .value
                .id()
                .raw();
            let mut trace = Trace {
                mode,
                selected: Some(selected),
                ..Trace::default()
            };
            trace.controls.get_mut(mode).id = format!("{other_id:X}");

            let visible = trace.rows(&snapshot).unwrap();
            assert!(!visible.iter().any(|row| {
                if mode == TraceMode::Fixed {
                    same_identity(row.event, &selected)
                } else {
                    row.event.id == selected.id
                }
            }));
            assert!(trace.inspected_frame(&snapshot).is_some());
            assert_eq!(trace.inspected_frame(&Snapshot::default()), None);
        }
    }

    #[test]
    fn trace_sorts_payload_bytes_and_fixed_aggregates() {
        let fixture = captured_fixture();
        let mut trace = Trace::default();
        trace.controls.get_mut(trace.mode).sort = Column::Data;
        assert!(trace
            .rows(&fixture)
            .unwrap()
            .windows(2)
            .all(|pair| { pair[0].event.value.data() <= pair[1].event.value.data() }));

        let mut repeat = fixture.rows[0];
        repeat.id.sequence = 4;
        repeat.timestamp.ticks += 30;
        let snapshot = Snapshot {
            rows: fixture.rows.iter().copied().chain([repeat]).collect(),
            ..fixture
        };
        trace.mode = TraceMode::Fixed;
        let controls = trace.controls.get_mut(trace.mode);
        controls.sort = Column::Count;
        controls.descending = true;
        assert_eq!(trace.rows(&snapshot).unwrap()[0].count, 2);
        trace.controls.get_mut(trace.mode).sort = Column::Cycle;
        let rows = trace.rows(&snapshot).unwrap();
        assert_eq!(rows[0].cycle_ticks, Some(30));
        assert!(rows[1..].iter().all(|row| row.cycle_ticks.is_none()));
    }

    fn demo_dbc_slots() -> Vec<dbc_library::DbcSlot> {
        let mut library = dbc_library::DbcLibrary::default();
        let id = library.allocate_id();
        let entry = dbc_library::import_text(id, "demo".into(), None, dbc_library::DEMO_DBC, false)
            .unwrap();
        library.add(entry, dbc_library::ChannelScope::All).unwrap();
        library.slots().to_vec()
    }

    #[test]
    fn new_columns_render_direction_dlc_length_flags_and_dbc_names() {
        let snapshot = captured_fixture();
        let dbc = demo_dbc_slots();
        let view = ViewContext {
            dbc: &dbc,
            ..ViewContext::default()
        };
        let rows = project_rows(snapshot.rows.iter(), TraceMode::Chronological);
        let cell = |index: usize, column| trace_cell(&rows[index], column, &view);
        assert_eq!(cell(0, Column::Dir), "Rx");
        assert_eq!(cell(0, Column::Name), "EngineStatus");
        assert_eq!(cell(0, Column::Dlc), "2");
        assert_eq!(cell(0, Column::Length), "", "length equals DLC");
        assert_eq!(cell(0, Column::Flags), "");
        // FD frame: DLC 15 carries 64 bytes; extended ID resolves in the DBC.
        assert_eq!(cell(1, Column::Name), "FdSensorBlock");
        assert_eq!(cell(1, Column::Dlc), "15");
        assert_eq!(cell(1, Column::Length), "64");
        assert_eq!(cell(1, Column::Flags), "FD BRS");
        // Transmitted remote frame: no payload bytes although DLC is 8.
        let tx = rows
            .iter()
            .position(|row| row.event.direction == EventDirection::Tx)
            .unwrap();
        assert_eq!(cell(tx, Column::Dir), "Tx");
        assert_eq!(cell(tx, Column::Length), "0");
        assert_eq!(cell(tx, Column::Flags), "RTR");
        // No DBC: the Name cell is empty.
        let none = ViewContext::default();
        assert_eq!(trace_cell(&rows[0], Column::Name, &none), "");
        // Semantic: the identifier names an undefined frame, and the
        // interpretation shows its payload without a DBC notice.
        let semantic = ViewContext {
            profile: trace_profile::TraceProfile::Semantic,
            ..ViewContext::default()
        };
        assert_eq!(
            trace_cell(&rows[0], Column::Name, &semantic),
            semantic.id_cell(rows[0].event.value.id())
        );
        assert_eq!(
            trace_cell(&rows[0], Column::Interpretation, &semantic),
            trace_cell(&rows[0], Column::Data, &semantic)
        );
        let decoded = ViewContext {
            profile: trace_profile::TraceProfile::Semantic,
            ..view
        };
        assert_eq!(
            cell(0, Column::Name),
            trace_cell(&rows[0], Column::Name, &decoded)
        );
        let summary = trace_cell(&rows[0], Column::Interpretation, &decoded);
        assert!(summary.contains(" = "), "{summary}");
        // Age against the newest drawn frame of the clock; Status needs a
        // configured timeout.
        let reference = trace_profile::AgeReference::from_timestamps(
            rows.iter().map(|row| &row.event.timestamp),
        );
        let aged = ViewContext {
            newest: Some(&reference),
            ..decoded
        };
        let newest = rows
            .iter()
            .max_by_key(|row| row.event.timestamp.ticks)
            .unwrap();
        assert_eq!(trace_cell(newest, Column::Age, &aged), "0.000");
        assert_eq!(trace_cell(newest, Column::Age, &decoded), "\u{2014}");
        assert_eq!(trace_cell(newest, Column::Status, &aged), "\u{2014}");
        // Every row of the 64-byte FD frame stays one bounded line.
        let fd = trace_cell(&rows[1], Column::Interpretation, &decoded);
        assert!(!fd.contains('\n') && fd.chars().count() <= trace_profile::MAX_SUMMARY_CHARS);
    }

    #[test]
    fn fixed_rows_compare_with_the_previous_occurrence_of_their_message() {
        let (snapshot, older, newer) = repeated_message();
        let dbc = demo_dbc_slots();
        let rows = trace_projection::project_rows(snapshot.rows.iter(), TraceMode::Fixed);
        let row = rows
            .iter()
            .find(|row| same_identity(row.event, &older))
            .unwrap();
        assert_eq!(row.event.id, newer.id);
        assert_eq!(row.previous.map(|event| event.id), Some(older.id));
        let view = ViewContext {
            dbc: &dbc,
            ..ViewContext::default()
        };
        // The repeat carries the same payload: unchanged, not a change.
        assert_eq!(trace_cell(row, Column::Change, &view), "Unchanged");
        let once = rows
            .iter()
            .find(|row| row.count == 1)
            .expect("a message seen once");
        assert!(trace_cell(once, Column::Change, &view).starts_with("Unknown:"));
        // A changed payload of the same message names the change.
        let mut changed = newer;
        let mut data = newer.value.data().to_vec();
        data[0] ^= 0x01;
        changed.value = CanFrame::new(
            newer.value.id(),
            newer.value.flags(),
            newer.value.dlc(),
            &data,
        )
        .unwrap();
        let text = trace_change::compare(&dbc, Some(&older), &changed).text();
        assert!(
            !text.starts_with("Unknown") && text != "Unchanged",
            "{text}"
        );
        // Chronological rows have no previous occurrence.
        assert!(
            trace_projection::project_rows(snapshot.rows.iter(), TraceMode::Chronological)
                .iter()
                .all(|row| row.previous.is_none())
        );
    }

    #[test]
    fn chronological_change_column_uses_capture_order_before_view_filters() {
        let older = trace_projection::test_event(1);
        let unrelated = Observed {
            channel: canexus_core::event::ChannelId::new(1),
            ..trace_projection::test_event(2)
        };
        let newer = trace_projection::test_event(3);
        let snapshot = Snapshot {
            rows: [older, unrelated, newer].into_iter().collect(),
            ..Snapshot::default()
        };
        let mut trace = Trace::default();
        let view = ViewContext::default();
        for profile in [
            trace_profile::TraceProfile::Semantic,
            trace_profile::TraceProfile::Combined,
            trace_profile::TraceProfile::Raw,
        ] {
            trace.controls.display.profile = profile;
            assert!(trace_profile::set_hidden(
                &mut trace.controls.layouts,
                profile,
                TraceMode::Chronological,
                Column::Change,
                false,
            ));
            let controls = trace.controls.get_mut(TraceMode::Chronological);
            controls.descending = true;
            controls.sequence.clear();
            let rows = trace.rows_in(&snapshot, 0, &view).unwrap();
            assert_eq!(rows[0].event.id, newer.id);
            assert_eq!(rows[0].previous, Some(&older));
            assert!(trace_cell(&rows[0], Column::Change, &view).starts_with("Byte 0"));
            assert!(rows[1].previous.is_none());

            // Excluding the earlier row must not change its successor's
            // comparison reference.
            trace.controls.get_mut(TraceMode::Chronological).sequence =
                newer.id.sequence.to_string();
            let rows = trace.rows_in(&snapshot, 0, &view).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].previous, Some(&older));
            assert!(trace_profile::set_hidden(
                &mut trace.controls.layouts,
                profile,
                TraceMode::Chronological,
                Column::Change,
                true,
            ));
            let rows = trace.rows_in(&snapshot, 0, &view).unwrap();
            assert!(rows[0].previous.is_none());
        }
    }

    #[test]
    fn fixed_query_rows_use_materialised_predecessor_and_gap_evidence() {
        let older = trace_projection::test_event(1);
        let newer = trace_projection::test_event(3);
        let stats = |gap_since_previous| {
            Arc::new(trace_query_view::QueryView {
                stats: vec![trace_query::RowStat {
                    first_sequence: 1,
                    count: 2,
                    cycle_ticks: Some(20),
                    delta_ns: None,
                    previous: Some(older),
                    gap_since_previous,
                    accompanies: false,
                }]
                .into(),
                state: Default::default(),
            })
        };
        let mut snapshot = Snapshot {
            rows: vec![newer].into(),
            ..Snapshot::default()
        };
        let trace = Trace {
            mode: TraceMode::Fixed,
            ..Trace::default()
        };
        snapshot.query[0] = Some(stats(false));
        let rows = trace.rows(&snapshot).unwrap();
        assert_eq!(rows[0].previous, Some(&older));
        assert!(trace_change::row_change(&[], None, &rows[0]).is_changed());
        snapshot.query[0] = Some(stats(true));
        let rows = trace.rows(&snapshot).unwrap();
        assert!(matches!(
            trace_change::row_change(&[], None, &rows[0]),
            trace_change::Change::Unknown(_)
        ));
    }

    #[test]
    fn changed_only_keeps_changed_fixed_rows_and_refuses_whole_history_queries() {
        let (snapshot, older, newer) = repeated_message();
        let dbc = demo_dbc_slots();
        let view = ViewContext {
            dbc: &dbc,
            ..ViewContext::default()
        };
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            ..Trace::default()
        };
        assert!(trace.rows_in(&snapshot, 0, &view).unwrap().len() > 1);
        // An unchanged repeat and messages seen once are all hidden.
        trace.controls.changed_only = true;
        assert!(trace.rows_in(&snapshot, 0, &view).unwrap().is_empty());
        // A changed occurrence of the same message is kept, alone.
        let mut changed = newer;
        changed.id.sequence = newer.id.sequence + 1;
        let mut data = newer.value.data().to_vec();
        data[0] ^= 0x01;
        changed.value = CanFrame::new(
            newer.value.id(),
            newer.value.flags(),
            newer.value.dlc(),
            &data,
        )
        .unwrap();
        let rows = snapshot.rows.iter().copied().chain([changed]).collect();
        let with_change = Snapshot {
            rows,
            ..snapshot.clone()
        };
        let kept = trace.rows_in(&with_change, 0, &view).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].event.id, changed.id);
        assert!(same_identity(kept[0].event, &older));
        // Changed + Unknown keeps the rows that cannot be compared as an
        // explicit category; the unchanged repeat stays hidden.
        trace.controls.changed_unknown = true;
        let with_unknown = trace.rows_in(&with_change, 0, &view).unwrap();
        assert!(with_unknown.len() > 1);
        assert!(with_unknown.iter().all(|row| {
            !matches!(
                trace_change::row_change(&dbc, None, row),
                trace_change::Change::Unchanged
            )
        }));
        assert!(with_unknown.iter().any(|row| row.event.id == changed.id));
        trace.controls.changed_unknown = false;
        // Chronological is never narrowed by the Fixed filter.
        trace.mode = TraceMode::Chronological;
        assert_eq!(
            trace.rows_in(&with_change, 0, &view).unwrap().len(),
            with_change.rows.len()
        );
        // A whole-history query cannot be compared: explicit, not empty.
        trace.mode = TraceMode::Fixed;
        let mut queried = with_change.clone();
        queried.query[0] = Some(Arc::new(trace_query_view::QueryView {
            stats: Arc::from(Vec::new()),
            state: Default::default(),
        }));
        assert_eq!(
            trace.rows_in(&queried, 0, &view).err(),
            Some(CHANGED_ONLY_QUERY)
        );
        // Preference round trip; absent when off.
        let saved = trace.controls.preferences();
        let mut restored = trace_controls::TraceControls::default();
        restored.restore_preferences(saved);
        assert!(restored.changed_only);
        restored.changed_only = false;
        let json = serde_json::to_string(&restored.preferences()).unwrap();
        assert!(!json.contains("changed_only"), "{json}");
    }

    #[test]
    fn pinned_reference_adds_a_comparison_column_for_its_message() {
        let (snapshot, older, newer) = repeated_message();
        let dbc = demo_dbc_slots();
        let mut trace = Trace::default();
        let columns = |trace: &Trace, mode| {
            trace
                .drawn_columns(None, mode)
                .into_iter()
                .map(|(column, _, _)| column)
                .collect::<Vec<_>>()
        };
        assert!(!columns(&trace, TraceMode::Chronological).contains(&Column::Reference));
        trace.diff_reference = Some(older);
        assert!(columns(&trace, TraceMode::Chronological).contains(&Column::Reference));
        trace.controls.display.profile = trace_profile::TraceProfile::Semantic;
        assert!(trace_profile::set_hidden(
            &mut trace.controls.layouts,
            trace_profile::TraceProfile::Semantic,
            TraceMode::Fixed,
            Column::Change,
            false,
        ));
        let fixed = columns(&trace, TraceMode::Fixed);
        let change = fixed.iter().position(|c| *c == Column::Change).unwrap();
        assert_eq!(fixed[change + 1], Column::Reference);

        let view = ViewContext {
            dbc: &dbc,
            reference: Some(&older),
            ..ViewContext::default()
        };
        let rows = project_rows(snapshot.rows.iter(), TraceMode::Chronological);
        let cell = |event: &Observed<CanFrame>| {
            let row = rows.iter().find(|row| row.event.id == event.id).unwrap();
            trace_cell(row, Column::Reference, &view)
        };
        assert_eq!(cell(&older), "Reference");
        assert_eq!(cell(&newer), "Unchanged");
        let other = rows
            .iter()
            .find(|row| !same_identity(row.event, &older))
            .unwrap();
        assert_eq!(trace_cell(other, Column::Reference, &view), "Other message");
        // A changed payload names the difference, and the stored copy keeps
        // comparing after the reference left the page.
        let mut changed = newer;
        let mut data = newer.value.data().to_vec();
        data[0] ^= 0x01;
        changed.value = CanFrame::new(
            newer.value.id(),
            newer.value.flags(),
            newer.value.dlc(),
            &data,
        )
        .unwrap();
        let text = trace_cell(&TraceRow::new(&changed), Column::Reference, &view);
        assert!(
            !text.starts_with("Unknown") && text != "Unchanged",
            "{text}"
        );
        // Without a reference the column says nothing is compared.
        let none = ViewContext::default();
        assert_eq!(
            trace_cell(&TraceRow::new(&newer), Column::Reference, &none),
            "\u{2014}"
        );

        // Commands set the selected frame and clear it again.
        let mut app = App::new(false, None);
        app.execute_command(CommandId::TraceSetReference);
        assert!(app.trace.diff_reference.is_none(), "nothing selected");
        app.trace.select(newer);
        app.execute_command(CommandId::TraceSetReference);
        assert_eq!(app.trace.diff_reference.map(|e| e.id), Some(newer.id));
        app.execute_command(CommandId::TraceClearReference);
        assert!(app.trace.diff_reference.is_none());
    }

    #[test]
    fn changed_only_command_toggles_the_followed_trace() {
        let mut app = App::new(false, None);
        assert!(COMMANDS
            .iter()
            .any(|command| command.id == CommandId::TraceChangedOnly));
        app.execute_command(CommandId::TraceChangedOnly);
        assert!(app.trace.controls.changed_only);
        app.execute_command(CommandId::TraceChangedOnly);
        assert!(!app.trace.controls.changed_only);
    }

    #[test]
    fn hidden_profile_columns_leave_classic_and_other_views_unchanged() {
        let mut trace = Trace::default();
        trace.controls.display.profile = trace_profile::TraceProfile::Combined;
        assert!(trace_profile::set_hidden(
            &mut trace.controls.layouts,
            trace_profile::TraceProfile::Combined,
            TraceMode::Fixed,
            Column::Dlc,
            true,
        ));
        let drawn: Vec<_> = trace
            .drawn_columns(None, TraceMode::Fixed)
            .into_iter()
            .map(|(column, _, _)| column)
            .collect();
        assert!(!drawn.contains(&Column::Dlc) && drawn.contains(&Column::Data));
        assert!(trace
            .drawn_columns(None, TraceMode::Chronological)
            .iter()
            .any(|(column, _, _)| *column == Column::Dlc));
        let classic_before = trace.columns.clone();
        trace.controls.display.profile = trace_profile::TraceProfile::Classic;
        assert_eq!(
            trace.drawn_columns(None, TraceMode::Fixed),
            visible_columns(TraceMode::Fixed, &classic_before)
        );
        let other = Trace::default();
        assert!(other.controls.layouts.is_empty(), "per view");
        // The menu renders for every fixed-column profile and mode.
        let context = egui::Context::default();
        for profile in trace_profile::TraceProfile::ALL {
            for mode in [TraceMode::Chronological, TraceMode::Fixed] {
                trace.controls.display.profile = profile;
                trace.mode = mode;
                run_ui_frame(&context, egui::RawInput::default(), |ui| {
                    Panels::profile_controls(ui, &mut trace, &Panel::Trace);
                });
            }
        }
    }

    #[test]
    fn every_profile_mode_and_summary_renders_the_trace_table() {
        let snapshot = captured_fixture();
        let dbc = demo_dbc_slots();
        let context = egui::Context::default();
        for profile in trace_profile::TraceProfile::ALL {
            for summary in trace_profile::SummaryPolicy::ALL {
                for mode in [TraceMode::Chronological, TraceMode::Fixed] {
                    let mut trace = Trace {
                        mode,
                        ..Trace::default()
                    };
                    trace.controls.display.profile = profile;
                    trace.controls.display.summary = summary;
                    let columns_before = trace.columns.clone();
                    let mut source = Panel::Trace;
                    run_ui_frame(&context, egui::RawInput::default(), |ui| {
                        Panels::profile_controls(ui, &mut trace, &Panel::Trace);
                        Panels::trace_table(
                            ui,
                            &snapshot,
                            mode,
                            &mut trace,
                            &mut source,
                            &Panel::Trace,
                            TableResources {
                                dbc: &dbc,
                                project_dir: None,
                                timing: None,
                                frozen: false,
                            },
                        );
                    });
                    assert_eq!(trace.controls.display.profile, profile);
                    assert_eq!(
                        trace.columns, columns_before,
                        "{profile:?} keeps the layout"
                    );
                }
            }
        }
    }

    /// Trace View descriptor of an independently packaged provider, as the
    /// native panel fixture describes it (REQ-TRACE-067).
    fn provider_catalog() -> trace_view::Catalog {
        const ACTIONS: &[canexus_core::plugin_host::Action<'static>] =
            &[canexus_core::plugin_host::Action {
                id: "read",
                title: "Read",
                max_request_bytes: 0,
                max_reply_bytes: 16,
            }];
        trace_view::Catalog::from_reply(
            "example.echo",
            [1, 0, 0],
            br#"{"schema_version":1,"views":[{"id":"counter-trace","title":"Counter overview","settings_version":1,"modes":["fixed","chronological"],"columns":[{"field":"name","title":"Message"},{"field":"interpretation"},{"field":"age"},{"field":"id"}],"summary":"all","actions":[{"id":"counter","label":"Show plugin counter","action":"read"}]}]}"#,
            ACTIONS,
        )
        .unwrap()
    }

    #[test]
    fn plugin_views_are_host_rendered_and_fall_back_without_losing_the_binding() {
        let catalog = provider_catalog();
        let mut trace = Trace::default();
        trace.controls.display.profile = trace_profile::TraceProfile::Raw;
        trace.controls.provider = Some(trace_view::Binding::new(&catalog, &catalog.views()[0]));
        // No provider is active: the stored built-in profile draws, the binding stays.
        let fallback = trace.provider_view().unwrap().unwrap_err();
        assert!(fallback.contains("example.echo"), "{fallback}");
        assert_eq!(
            trace.drawn_columns(None, TraceMode::Fixed),
            profile_columns(
                trace_profile::TraceProfile::Raw,
                TraceMode::Fixed,
                &trace.columns,
                &[]
            )
        );
        trace.provider_catalogs = Rc::from(vec![catalog]);
        let provider = trace.provider_view().unwrap().unwrap();
        let fixed: Vec<_> = trace
            .drawn_columns(Some(&provider), TraceMode::Fixed)
            .into_iter()
            .map(|(column, _, _)| column)
            .collect();
        let chronological: Vec<_> = trace
            .drawn_columns(Some(&provider), TraceMode::Chronological)
            .into_iter()
            .map(|(column, _, _)| column)
            .collect();
        // Sequence appears only when declared; fixed-only fields are omitted.
        assert_eq!(
            fixed,
            [
                Column::Name,
                Column::Interpretation,
                Column::Age,
                Column::Id
            ]
        );
        assert_eq!(
            chronological,
            [Column::Name, Column::Interpretation, Column::Id]
        );
        assert_eq!(provider.title(Column::Name).as_deref(), Some("Message"));
        assert_eq!(
            trace.effective_display(Some(&provider)),
            (
                trace_profile::TraceProfile::Semantic,
                trace_profile::SummaryPolicy::All
            )
        );
        // The binding is per instance and persists with the view preferences.
        let saved = trace.controls.preferences();
        let mut restored = TraceControls::default();
        restored.restore_preferences(saved);
        assert_eq!(restored.provider, trace.controls.provider);

        // Every mode renders, with and without the provider, and keeps the layout.
        let snapshot = captured_fixture();
        let dbc = demo_dbc_slots();
        let context = egui::Context::default();
        for live in [true, false] {
            for mode in [TraceMode::Chronological, TraceMode::Fixed] {
                trace.mode = mode;
                if !live {
                    trace.provider_catalogs = Rc::from(Vec::new());
                }
                let columns_before = trace.columns.clone();
                let mut source = Panel::Trace;
                run_ui_frame(&context, egui::RawInput::default(), |ui| {
                    Panels::profile_controls(ui, &mut trace, &Panel::Trace);
                    Panels::trace_table(
                        ui,
                        &snapshot,
                        mode,
                        &mut trace,
                        &mut source,
                        &Panel::Trace,
                        TableResources {
                            dbc: &dbc,
                            project_dir: None,
                            timing: None,
                            frozen: false,
                        },
                    );
                });
                assert_eq!(trace.columns, columns_before);
                assert!(trace.controls.provider.is_some());
            }
        }
    }

    #[test]
    fn plugin_columns_request_displayed_frames_and_draw_their_values() {
        use canexus_core::plugin_host::{trace_view::Value, Action};
        let actions = [Action {
            id: trace_view::ROWS_ACTION,
            title: "Values",
            max_request_bytes: trace_view::MAX_ROWS_REQUEST_BYTES,
            max_reply_bytes: 4096,
        }];
        let catalog = trace_view::Catalog::from_reply(
            "example.values",
            [1, 0, 0],
            br#"{"schema_version":1,"views":[{"id":"v","title":"Values","settings_version":1,"modes":["fixed","chronological"],"columns":[{"value":{"id":"volt","kind":"number","unit":"V","decimals":1},"title":"Supply"},{"field":"id"},{"value":{"id":"note","kind":"text"},"title":"Note"}]}]}"#,
            &actions,
        )
        .unwrap();
        let snapshot = captured_fixture();
        let context = egui::Context::default();
        for mode in [TraceMode::Chronological, TraceMode::Fixed] {
            let mut trace = Trace {
                mode,
                ..Trace::default()
            };
            trace.controls.provider = Some(trace_view::Binding::new(&catalog, &catalog.views()[0]));
            trace.provider_catalogs = Rc::from(vec![catalog.clone()]);
            let provider = trace.provider_view().unwrap().unwrap();
            let volt = Column::Plugin {
                index: 0,
                numeric: true,
            };
            let note = Column::Plugin {
                index: 1,
                numeric: false,
            };
            assert_eq!(provider.columns(mode), [volt, Column::Id, note]);
            assert_eq!(provider.title(volt).as_deref(), Some("Supply (V)"));
            assert_eq!(provider.title(note).as_deref(), Some("Note"));
            assert!(!volt.sortable() && !volt.filterable());
            let mut source = Panel::Trace;
            let mut draw = |trace: &mut Trace| {
                run_ui_frame(&context, egui::RawInput::default(), |ui| {
                    Panels::profile_controls(ui, trace, &Panel::Trace);
                    Panels::trace_table(
                        ui,
                        &snapshot,
                        mode,
                        trace,
                        &mut source,
                        &Panel::Trace,
                        TableResources {
                            dbc: &[],
                            project_dir: None,
                            timing: None,
                            frozen: false,
                        },
                    );
                });
            };
            // No frame is requested before the plugin is active.
            draw(&mut trace);
            assert!(trace.provider_rows.is_empty());
            trace.provider_values.borrow_mut().open("example.values");
            draw(&mut trace);
            let wanted = trace.provider_rows.clone();
            assert!(!wanted.is_empty() && wanted.len() <= trace_view::MAX_ROWS);
            assert!(wanted.iter().all(|row| snapshot.rows.contains(row)));
            let values = vec![vec![Value::Number(1.25), Value::Missing]; wanted.len()];
            trace.provider_values.borrow_mut().insert(
                "example.values",
                "v",
                wanted.clone(),
                values,
            );
            draw(&mut trace);
            assert!(
                trace.provider_rows.iter().all(|row| !wanted.contains(row)),
                "computed frames are not requested again"
            );
            let store = trace.provider_values.borrow();
            let view = ViewContext {
                plugin: Some(store.cells("example.values", &provider.view)),
                ..ViewContext::default()
            };
            let rows = project_rows(std::slice::from_ref(&wanted[0]).iter(), mode);
            assert_eq!(trace_cell(&rows[0], volt, &view), "1.2");
            assert_eq!(trace_cell(&rows[0], note, &view), "\u{2014}");
        }
    }

    #[test]
    fn pinned_signals_render_in_fixed_semantic_and_clear_per_view() {
        let snapshot = captured_fixture();
        let dbc = demo_dbc_slots();
        let pinnable = snapshot
            .rows
            .iter()
            .find_map(|event| {
                trace_pins::pin_candidates(&dbc, event)
                    .and_then(|(message, signals)| Some((event, message, signals.first()?.clone())))
            })
            .expect("fixture frame with a DBC signal");
        let pin = trace_pins::SignalPin::new(pinnable.0, &pinnable.1, &pinnable.2);
        let mut absent = pin.clone();
        absent.channel = 99;
        let context = egui::Context::default();
        for profile in [
            trace_profile::TraceProfile::Semantic,
            trace_profile::TraceProfile::Classic,
        ] {
            for mode in [TraceMode::Chronological, TraceMode::Fixed] {
                let mut trace = Trace {
                    mode,
                    ..Trace::default()
                };
                trace.controls.display.profile = profile;
                trace.controls.pins = vec![pin.clone(), absent.clone()];
                let mut source = Panel::Trace;
                run_ui_frame(&context, egui::RawInput::default(), |ui| {
                    Panels::trace_table(
                        ui,
                        &snapshot,
                        mode,
                        &mut trace,
                        &mut source,
                        &Panel::Trace,
                        TableResources {
                            dbc: &dbc,
                            project_dir: None,
                            timing: None,
                            frozen: false,
                        },
                    );
                });
                // Pins are view state only; drawing never changes them.
                assert_eq!(trace.controls.pins, [pin.clone(), absent.clone()]);
            }
        }
        let mut app = App::new(false, None);
        app.trace.controls.pins = vec![pin.clone()];
        app.comparison_trace.controls.pins = vec![pin.clone()];
        app.inspector_source = Panel::Trace;
        assert!(matching_commands("unpin")
            .iter()
            .any(|command| command.id == CommandId::TraceClearPins));
        app.execute_command(CommandId::TraceClearPins);
        assert!(app.trace.controls.pins.is_empty());
        assert_eq!(app.comparison_trace.controls.pins.len(), 1);
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Trace: 1 pinned signal(s) cleared")
        );
        // Pins persist per view with its preferences.
        let mut restored = TraceControls::default();
        restored.restore_preferences(app.comparison_trace.controls.preferences());
        assert_eq!(restored.pins, [pin]);
    }

    #[test]
    fn the_plugin_view_command_cycles_views_and_returns_to_the_profile() {
        let mut app = App::new(false, None);
        assert!(matching_commands("plugin view")
            .iter()
            .any(|command| command.id == CommandId::TracePluginView));
        app.execute_command(CommandId::TracePluginView);
        assert_eq!(
            app.layout_message.as_deref(),
            Some("No active plugin describes a Trace View.")
        );
        app.trace.provider_catalogs = Rc::from(vec![provider_catalog()]);
        app.inspector_source = Panel::Trace;
        app.execute_command(CommandId::TracePluginView);
        assert_eq!(
            app.trace
                .controls
                .provider
                .as_ref()
                .map(|b| b.view_id.as_str()),
            Some("counter-trace")
        );
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Trace: plugin view Counter overview (example.echo)")
        );
        // The comparison view is independent.
        assert!(app.comparison_trace.controls.provider.is_none());
        app.execute_command(CommandId::TracePluginView);
        assert!(app.trace.controls.provider.is_none());
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Trace: Classic profile")
        );
        // A built-in profile command also leaves the plugin view.
        app.execute_command(CommandId::TracePluginView);
        app.execute_command(CommandId::TraceProfile(
            trace_profile::TraceProfile::Semantic,
        ));
        assert!(app.trace.controls.provider.is_none());
        // A context action request without an active provider reports why.
        app.trace.provider_request = Some((
            "example.echo".into(),
            "counter-trace".into(),
            "counter".into(),
        ));
        app.sync_trace_providers();
        assert_eq!(
            app.trace.provider_reply.as_deref(),
            Some("Provider busy or not active")
        );
        // The application refreshes the shared catalogs from the active plugins.
        assert!(app.trace.provider_catalogs.is_empty());
    }

    #[test]
    fn profiles_choose_columns_and_commands_switch_the_followed_trace() {
        let layout = workspace_layout::TraceColumns::default();
        let classic = profile_columns(
            trace_profile::TraceProfile::Classic,
            TraceMode::Chronological,
            &layout,
            &[],
        );
        assert_eq!(classic, visible_columns(TraceMode::Chronological, &layout));
        let semantic = profile_columns(
            trace_profile::TraceProfile::Semantic,
            TraceMode::Fixed,
            &layout,
            &[],
        );
        let labels: Vec<_> = semantic.iter().map(|(_, label, _)| *label).collect();
        assert_eq!(
            labels,
            [
                "Name",
                "Interpretation",
                "Cycle (ms)",
                "Time (s)",
                "Channel",
                "Dir",
                "Status",
                "Count",
                "CAN ID"
            ]
        );
        assert!(semantic
            .iter()
            .all(|(_, label, width)| !label.is_empty() && *width >= 40.0));
        // The Classic layout is untouched by the other profiles.
        assert!(!layout.visible(Column::Interpretation));

        let mut app = App::new(false, None);
        assert!(matching_commands("semantic")
            .iter()
            .any(|command| command.id
                == CommandId::TraceProfile(trace_profile::TraceProfile::Semantic)));
        app.inspector_source = Panel::ComparisonTrace;
        app.execute_command(CommandId::TraceProfile(trace_profile::TraceProfile::Raw));
        assert_eq!(
            app.comparison_trace.controls.display.profile,
            trace_profile::TraceProfile::Raw
        );
        assert_eq!(
            app.trace.controls.display.profile,
            trace_profile::TraceProfile::Classic
        );
        assert_eq!(
            app.layout_message.as_deref(),
            Some("Comparison Trace: Raw profile")
        );
    }

    #[test]
    fn dir_name_and_dlc_filters_narrow_rows_and_survive_preferences() {
        let snapshot = captured_fixture();
        let dbc = demo_dbc_slots();
        let view = ViewContext {
            dbc: &dbc,
            ..ViewContext::default()
        };
        let mut trace = Trace::default();
        let count = |trace: &Trace| trace.rows_in(&snapshot, 0, &view).unwrap().len();
        let total = count(&trace);
        let controls = trace.controls.get_mut(TraceMode::Chronological);
        controls.dir = Some(EventDirection::Tx);
        assert_eq!(count(&trace), 1);
        let controls = trace.controls.get_mut(TraceMode::Chronological);
        controls.dir = None;
        controls.name = " SENSOR ".into();
        assert_eq!(count(&trace), 1, "case-insensitive contains");
        let controls = trace.controls.get_mut(TraceMode::Chronological);
        controls.name.clear();
        controls.dlc = "8..15".into();
        assert_eq!(count(&trace), 2);
        let controls = trace.controls.get_mut(TraceMode::Chronological);
        controls.dlc = "!0".into();
        assert_eq!(count(&trace), total - 1);
        // Name filter without a DBC matches nothing instead of everything.
        let controls = trace.controls.get_mut(TraceMode::Chronological);
        controls.dlc.clear();
        controls.name = "Engine".into();
        assert_eq!(trace.rows(&snapshot).unwrap().len(), 0);
        assert_eq!(count(&trace), 1);

        let saved = trace.controls.preferences();
        let mut restored = TraceControls::default();
        restored.restore_preferences(saved);
        assert_eq!(restored.get(TraceMode::Chronological).name, "Engine");
        assert!(restored.get(TraceMode::Fixed).name.is_empty());
        // The right-click filter writes the same state the filter row edits.
        let rows = project_rows(snapshot.rows.iter(), TraceMode::Chronological);
        let mut controls = ModeControls::default();
        controls.filter_row(Column::Dir, &rows[0], false, &view);
        assert_eq!(controls.dir, Some(EventDirection::Rx));
        controls.filter_row(Column::Dir, &rows[0], true, &view);
        assert_eq!(controls.dir, Some(EventDirection::Tx));
        controls.filter_row(Column::Name, &rows[0], false, &view);
        assert_eq!(controls.name, "EngineStatus");
        controls.filter_row(Column::Dlc, &rows[1], true, &view);
        assert_eq!(controls.dlc, "!15");
    }

    #[test]
    fn new_columns_sort_by_their_own_keys() {
        let snapshot = captured_fixture();
        let dbc = demo_dbc_slots();
        let view = ViewContext {
            dbc: &dbc,
            ..ViewContext::default()
        };
        let mut trace = Trace::default();
        let sorted = |trace: &mut Trace, column, descending| {
            let controls = trace.controls.get_mut(TraceMode::Chronological);
            controls.sort = column;
            controls.descending = descending;
            trace.rows_in(&snapshot, 0, &view).unwrap()
        };
        let rows = sorted(&mut trace, Column::Dlc, true);
        assert_eq!(rows[0].event.value.dlc(), 15);
        let rows = sorted(&mut trace, Column::Dir, true);
        assert_eq!(rows[0].event.direction, EventDirection::Tx);
        let rows = sorted(&mut trace, Column::Length, true);
        assert_eq!(rows[0].event.value.data_len(), 64);
        let rows = sorted(&mut trace, Column::Flags, true);
        assert!(
            rows[0].event.value.flags().remote,
            "RTR has the highest flag bit"
        );
        let rows = sorted(&mut trace, Column::Flags, false);
        assert_eq!(
            rows[0].event.value.flags(),
            canexus_core::can::CanFrameFlags::CLASSIC
        );
        // Unnamed frames sort first ascending; names compare as text.
        let rows = sorted(&mut trace, Column::Name, false);
        let names: Vec<_> = rows
            .iter()
            .map(|row| view.message_name(row.event))
            .collect();
        assert_eq!(
            names,
            [
                None,
                Some("BrakeStatus"),
                Some("EngineStatus"),
                Some("FdSensorBlock")
            ]
        );
    }

    #[test]
    fn delta_column_is_filled_in_every_profile_that_draws_it() {
        let mut snapshot = captured_fixture();
        let mut rows: Vec<_> = snapshot.rows.to_vec();
        let mut again = rows[0];
        again.id.sequence = 100;
        again.timestamp.ticks += 40;
        rows.push(again);
        snapshot.rows = rows.into();
        let view = ViewContext::default();
        for profile in [
            trace_profile::TraceProfile::Semantic,
            trace_profile::TraceProfile::Combined,
        ] {
            let mut trace = Trace::default();
            trace.controls.display.profile = profile;
            // The Classic layout hides Delta by default and must not matter.
            assert!(!trace.columns.visible(Column::Delta));
            assert!(!trace.delta_drawn(), "opt-in");
            assert!(trace_profile::set_hidden(
                &mut trace.controls.layouts,
                profile,
                TraceMode::Chronological,
                Column::Delta,
                false,
            ));
            assert!(trace.delta_drawn());
            let rows = trace.rows_in(&snapshot, 0, &view).unwrap();
            assert_eq!(
                trace_cell(rows.last().unwrap(), Column::Delta, &view),
                "0.040"
            );
            trace.mode = TraceMode::Fixed;
            assert!(!trace.delta_drawn());
        }
        let mut raw = Trace::default();
        raw.controls.display.profile = trace_profile::TraceProfile::Raw;
        assert!(!raw.delta_drawn());
    }

    #[test]
    fn semantic_text_columns_share_the_spare_pane_width() {
        let base = trace_style::LEAD_WIDTH;
        let mut columns = vec![
            (Column::Interpretation, "Interpretation", 300.0),
            (Column::Change, "Change", 200.0),
            (Column::Id, "CAN ID", 100.0),
        ];
        stretch_columns(&mut columns, base + 700.0);
        assert_eq!(columns[0].2, 360.0);
        assert_eq!(columns[1].2, 240.0);
        assert_eq!(columns[2].2, 100.0);
    }

    #[test]
    fn sequence_is_opt_in_and_rows_keep_a_selection_cell() {
        let mut trace = Trace::default();
        let columns = trace.drawn_columns(None, TraceMode::Chronological);
        assert_eq!(columns[0].0, Column::Time);
        assert_eq!(anchor_column(&columns), 0);
        // The third click on a header restores the hidden Sequence order.
        trace.set_sort(Column::Time, false);
        trace.set_sort(Column::Time, false);
        assert!(trace.controls.get(trace.mode).descending);
        trace.set_sort(Column::Time, false);
        let controls = trace.controls.get(trace.mode);
        assert_eq!(controls.sort, Column::Sequence);
        assert!(!controls.descending);
        // A shown Sequence stays the anchor wherever it is moved.
        trace.columns.sequence = true;
        trace.columns.move_column(Column::Sequence, Column::Time);
        let columns = trace.drawn_columns(None, TraceMode::Chronological);
        assert_eq!(columns[anchor_column(&columns)].0, Column::Sequence);
        assert_ne!(anchor_column(&columns), 0);
        // Hiding every Classic column still leaves one selectable cell.
        for (column, _, _) in OPTIONAL_COLUMNS {
            *trace.columns.visible_mut(column).unwrap() = false;
        }
        trace.columns.sequence = false;
        let columns = trace.drawn_columns(None, TraceMode::Chronological);
        assert_eq!(columns.len(), 1);
        // The standalone fixture keeps its sequence numbers.
        assert!(workspace_layout::TraceColumns::fixture().visible(Column::Sequence));
    }

    #[test]
    fn cell_colors_follow_the_kind_and_the_choice_of_the_user() {
        use canexus_core::observer::{Role, Status};
        use trace_style::RowKind;
        let theme = design_system::theme_for(&egui::Visuals::light());
        let color = |column, kind, colored| cell_color(&theme, column, kind, colored);
        let quiet = theme.on_surface_variant;
        for column in [Column::Name, Column::Data, Column::Id, Column::Time] {
            assert_eq!(color(column, RowKind::Message, false), theme.on_surface);
            assert_eq!(
                color(
                    column,
                    RowKind::Observed(Role::Data, Status::Neutral),
                    false
                ),
                quiet
            );
            // A color of the user makes supporting traffic readable again.
            assert_eq!(
                color(column, RowKind::Observed(Role::Data, Status::Neutral), true),
                theme.on_surface
            );
        }
        assert_eq!(color(Column::Channel, RowKind::Message, true), quiet);
        assert_eq!(color(Column::Name, RowKind::Raw, false), quiet);
        assert_eq!(color(Column::Data, RowKind::Raw, false), theme.on_surface);
        // The failure is named in color; its bytes stay neutral.
        let failed = RowKind::Observed(Role::Response, Status::Bad);
        assert_eq!(color(Column::Name, failed, true), theme.error);
        assert_eq!(color(Column::Data, failed, false), theme.on_surface);
    }

    #[test]
    fn quiet_cells_never_hide_values_or_changes() {
        assert!(quiet_cell(Column::Delta, "—"));
        assert!(quiet_cell(Column::Change, "Unchanged"));
        assert!(!quiet_cell(Column::Change, "EngineSpeed 1→2 rpm (Δ+1)"));
        assert!(!quiet_cell(Column::Name, "Unchanged"));
        assert!(!quiet_cell(Column::Status, "Timeout"));
    }

    #[test]
    fn delta_column_is_chronological_only_and_per_id_and_channel() {
        let mut snapshot = captured_fixture();
        let mut rows: Vec<_> = snapshot.rows.to_vec();
        // Repeat the first frame 40 ticks later on the same channel.
        let mut again = rows[0];
        again.id.sequence = 100;
        again.timestamp.ticks += 40;
        rows.push(again);
        snapshot.rows = rows.into();
        let mut trace = Trace::default();
        trace.columns.delta = true;
        let view = ViewContext::default();
        let rows = trace.rows_in(&snapshot, 0, &view).unwrap();
        let last = rows.last().unwrap();
        assert_eq!(trace_cell(last, Column::Delta, &view), "0.040");
        assert_eq!(trace_cell(&rows[0], Column::Delta, &view), "—");
        let chronological = visible_columns(TraceMode::Chronological, &trace.columns);
        assert!(chronological.iter().any(|(c, _, _)| *c == Column::Delta));
        let fixed = visible_columns(TraceMode::Fixed, &trace.columns);
        assert!(fixed.iter().all(|(c, _, _)| *c != Column::Delta));
        // Sorting by Delta puts unknown deltas first, the repeated frame last.
        let controls = trace.controls.get_mut(TraceMode::Chronological);
        controls.sort = Column::Delta;
        let sorted = trace.rows_in(&snapshot, 0, &view).unwrap();
        assert_eq!(sorted.last().unwrap().event.id.sequence, 100);
    }

    #[test]
    fn time_mode_and_radix_are_per_view_and_persist_with_preferences() {
        let mut primary = Trace::default();
        let comparison = Trace::default();
        primary.controls.display.time_mode = TimeMode::Delta;
        primary.controls.display.base = NumberBase::Dec;
        assert_eq!(
            comparison.controls.display,
            trace_controls::ViewDisplay::default()
        );
        assert_eq!(comparison.controls.display.time_mode, TimeMode::Relative);
        assert_eq!(comparison.controls.display.base, NumberBase::Hex);
        let saved = primary.controls.preferences();
        let json = serde_json::to_string(&saved).unwrap();
        let mut restored = Trace::default();
        restored
            .controls
            .restore_preferences(serde_json::from_str(&json).unwrap());
        assert_eq!(restored.controls.display.time_mode, TimeMode::Delta);
        assert_eq!(restored.controls.display.base, NumberBase::Dec);
        // Preferences saved before these fields existed load with defaults.
        let old: trace_controls::TracePreferences =
            serde_json::from_str(r#"{"chronological":{"id":"123"}}"#).unwrap();
        assert_eq!(old.time_mode, TimeMode::Relative);
        assert_eq!(old.number_base, NumberBase::Hex);
        assert_eq!(old.chronological.id, "123");
    }

    #[test]
    fn selecting_a_tab_or_page_is_not_an_unsaved_change() {
        let directory = tempfile::tempdir().unwrap();
        let file = demo_project::materialize(directory.path()).unwrap();
        let mut app = App::new_with_project_mode(false, None, true);
        app.project = project_ui::ProjectUi::with_store_path(None);
        app.project.request_open(&file.display().to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.project.is_loading() {
            let _ = app.project.poll();
            assert!(Instant::now() < deadline, "project load timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        app.install_open_project_workspace();
        assert!(!app.project_workspace_dirty());
        let panels: Vec<Panel> = app.layout.panels().into_iter().copied().collect();
        for panel in panels {
            app.layout
                .apply_with_permissions(Action::Activate { panel }, panel_permissions)
                .unwrap();
            assert!(!app.project_workspace_dirty(), "{panel:?}");
        }
        app.apply_page_command(canexus_project::WorkspaceCommand::SelectPage {
            page: "xcp".into(),
        });
        assert!(!app.project_workspace_dirty());
        // A real change still counts.
        app.execute_command(CommandId::ShowBusStatistics);
        assert!(app.project_workspace_dirty());
    }

    /// REQ-GIT-016, REQ-GIT-018.
    #[test]
    fn a_personal_view_is_kept_outside_the_project_until_it_becomes_the_default() {
        let directory = tempfile::tempdir().unwrap();
        let file = demo_project::materialize(directory.path()).unwrap();
        let folder = file.parent().unwrap();
        let shared = || {
            let files = std::fs::read_dir(folder.join("canexus/pages/main")).unwrap();
            let mut files: Vec<_> = files.map(|entry| entry.unwrap().path()).collect();
            files.sort();
            let texts = files.iter().map(std::fs::read_to_string);
            texts.collect::<Result<String, _>>().unwrap()
        };
        let own = folder.join("canexus/local/pages/main.toml");
        let settle = |app: &mut App| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let opened = app.project.poll().is_some();
                if opened {
                    app.install_open_project_workspace();
                }
                let dirty = app.project_workspace_dirty();
                if !opened && !app.project.is_loading() && !app.project.personal_busy() {
                    return dirty;
                }
                assert!(Instant::now() < deadline, "project operation timed out");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let open = || {
            let mut app = App::new_with_project_mode(false, None, true);
            app.project = project_ui::ProjectUi::with_store_path(None);
            app.project.request_open(&file.display().to_string());
            assert!(!settle(&mut app));
            app
        };
        let view = |app: &App| {
            let model = app.project_pages.as_ref().unwrap().model();
            let page = model.pages().iter().find(|page| page.id == "main").unwrap();
            let trace = page
                .widgets
                .iter()
                .find(|w| w.kind == "builtin.trace")
                .unwrap();
            (trace.clone(), page.minimized.clone())
        };
        let before = shared();
        let mut app = open();
        assert!(!folder.join("canexus/local").exists());
        let default = view(&app);
        let hidden = {
            let pages = app.project_pages.as_ref().unwrap();
            let page = &pages.model().pages()[0];
            page.widgets
                .iter()
                .find(|w| w.id != default.0.id)
                .unwrap()
                .id
                .clone()
        };
        app.apply_page_command(canexus_project::WorkspaceCommand::MinimizeWidget {
            widget: hidden.clone(),
        });
        for trace in app.extra_traces.values_mut() {
            trace.trace_mut().controls.display.time_mode = TimeMode::Absolute;
        }
        assert!(!settle(&mut app), "a personal view is no unsaved change");
        let changed = view(&app);
        assert_eq!(changed.1, std::slice::from_ref(&hidden));
        assert_ne!(changed, default);
        assert!(std::fs::read_to_string(&own).unwrap().contains("time_mode"));

        // Saving the project saves only its own changes.
        app.apply_page_command(canexus_project::WorkspaceCommand::RenameWidget {
            widget: hidden.clone(),
            title: "Renamed".into(),
        });
        assert!(settle(&mut app));
        app.save_project_workspace();
        assert!(!settle(&mut app));
        let saved = shared();
        assert_eq!(saved.lines().count(), before.lines().count());
        let different = saved.lines().zip(before.lines()).filter(|(a, b)| a != b);
        assert_eq!(
            different.map(|(a, _)| a).collect::<Vec<_>>(),
            ["title = \"Renamed\""]
        );
        assert_eq!(view(&app), changed);

        // The next start shows the same, also for unsaved project changes.
        let mut app = open();
        assert_eq!(view(&app), changed);
        let widget = changed.0.id.clone();
        app.apply_page_action(project_pages::PageAction::ResetWidget(widget));
        assert!(!settle(&mut app));
        assert_eq!(view(&app), (default.0.clone(), changed.1.clone()));

        app.apply_page_action(project_pages::PageAction::PublishView("main".into()));
        assert!(!settle(&mut app));
        assert!(shared().contains("minimized = true"));
        assert!(!own.exists(), "the personal view is the default now");

        app.apply_page_action(project_pages::PageAction::RestoreWidget(hidden.clone()));
        assert!(!settle(&mut app));
        assert!(own.exists() && view(&app).1.is_empty());
        app.apply_page_action(project_pages::PageAction::ResetPage("main".into()));
        assert!(!settle(&mut app));
        assert_eq!(view(&app).1, [hidden]);
        assert!(!own.exists());
    }

    #[test]
    fn the_window_title_names_the_project_and_unsaved_changes() {
        assert_eq!(window_title(None, false), "CANexus Studio");
        assert_eq!(window_title(Some("Demo"), false), "Demo - CANexus Studio");
        assert_eq!(window_title(Some("Demo"), true), "Demo* - CANexus Studio");
    }

    #[test]
    fn toolbar_labels_carry_state_without_color() {
        assert_eq!(toolbar_save_label(false), "Save Project");
        assert_eq!(toolbar_save_label(true), "Save Project*");
        assert_eq!(toolbar_start_label(false), "Start");
        assert_eq!(toolbar_start_label(true), "Running");
    }

    #[test]
    fn time_filter_uses_milliseconds_since_the_views_measurement_start() {
        let snapshot = captured_fixture();
        let mut origins = trace_format::TimeOrigins::default();
        // The fixture starts at tick 0 (ms); an origin of 10 ms shifts the filter.
        origins.record_first(&snapshot.rows[1..]);
        let view = ViewContext {
            origins: Some(&origins),
            ..ViewContext::default()
        };
        let mut trace = Trace::default();
        trace.controls.get_mut(TraceMode::Chronological).time_ms = "15".into();
        let rows = trace.rows_in(&snapshot, 0, &view).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event.timestamp.ticks, 25);
        assert_eq!(trace_cell(&rows[0], Column::Time, &view), "0.015");
        assert!(trace.rows(&snapshot).unwrap().is_empty());
    }

    fn wait_for_rows(app: &App, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = app.output.lock().unwrap().clone();
            assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
            if ready(&snapshot) {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "capture made no progress");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn discarding_releases_the_history_while_running_and_after_stop() {
        let mut app = App::new(false, None);
        let id = CommandId::DiscardMeasurement;
        assert!(app.command_availability(id).is_some(), "nothing captured");
        app.start();
        let before = wait_for_rows(&app, |s| s.retained >= 40);
        // The command only asks; nothing is deleted before the confirmation.
        app.execute_command(id);
        assert!(app.discard_open);
        assert!(app.output.lock().unwrap().retained >= before.retained);
        app.discard_measurement();
        let boundary = app.trace.first_visible();
        assert!(boundary > before.newest.unwrap());
        let after = wait_for_rows(&app, |s| s.oldest.is_some_and(|oldest| oldest >= boundary));
        assert!(after.retained < before.retained);
        assert_eq!(after.evicted, 0, "a discard is not an eviction");
        assert_eq!(after.epoch, before.epoch);
        // Capture continues. A frame counts as accepted before the history has
        // it, so the first frame after the discard may be counted in `before`.
        wait_for_rows(&app, |s| s.accepted > before.accepted);

        stop_and_join(&mut app);
        assert!(app.command_availability(id).is_some(), "still stopping");
        app.capture = None;
        assert!(app.command_availability(id).is_none());
        let archive = Arc::downgrade(app.output.lock().unwrap().archive.as_ref().unwrap());
        app.discard_measurement();
        assert!(archive.upgrade().is_none(), "the archive is released");
        assert_eq!(app.output.lock().unwrap().retained, 0);
        assert_eq!(app.trace.first_visible(), 0);
        assert!(app.command_availability(id).is_some());
    }

    #[test]
    fn the_discard_dialog_deletes_only_after_confirmation() {
        let context = egui::Context::default();
        configure_theme(&context);
        let mut app = App::new(false, None);
        app.output.lock().unwrap().retained = 5;
        app.execute_command(CommandId::DiscardMeasurement);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            run_ui_frame(&context, input, |ui| app.discard_dialog(ui.ctx()));
        };
        frame(&mut app, Vec::new());
        frame(&mut app, Vec::new());
        assert!(app.discard_open);
        let escape = |pressed| egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut app, vec![escape(true), escape(false)]);
        assert!(!app.discard_open);
        assert_eq!(app.output.lock().unwrap().retained, 5);
    }

    #[test]
    fn clear_commands_act_on_the_followed_trace_only() {
        let mut app = App::new(false, None);
        *app.output.lock().unwrap() = live_page(0, 99, 99, SequenceAnchor::Latest);
        app.inspector_source = Panel::ComparisonTrace;
        app.frozen[1] = Some(Snapshot::default());
        app.execute_command(CommandId::TraceClearView);
        assert_eq!(app.comparison_trace.first_visible(), 100);
        assert!(app.trace.cleared.is_none());
        assert!(app.frozen[1].is_none());
        app.execute_command(CommandId::TraceShowCleared);
        assert!(app.comparison_trace.cleared.is_none());
    }

    #[test]
    fn age_replaces_the_timestamp_in_the_same_column() {
        let (snapshot, older, _) = repeated_message();
        let mut trace = Trace {
            mode: TraceMode::Fixed,
            ..Trace::default()
        };
        for profile in trace_profile::TraceProfile::ALL {
            trace.controls.display.profile = profile;
            trace.controls.display.age = false;
            let time = trace.drawn_columns(None, TraceMode::Fixed);
            assert!(time.iter().all(|(column, _, _)| *column != Column::Age));
            let at = time
                .iter()
                .position(|(column, _, _)| *column == Column::Time)
                .expect("time column");
            trace.controls.display.age = true;
            let age = trace.drawn_columns(None, TraceMode::Fixed);
            assert_eq!(age.len(), time.len());
            assert_eq!((age[at].0, age[at].1), (Column::Time, "Age (s)"));
            // Chronological rows have no age.
            assert!(trace
                .drawn_columns(None, TraceMode::Chronological)
                .iter()
                .all(|(_, label, _)| *label != "Age (s)"));
        }
        let reference = trace_profile::AgeReference::from_timestamps(
            snapshot.rows.iter().map(|event| &event.timestamp),
        );
        let row = TraceRow::new(&older);
        let view = ViewContext {
            newest: Some(&reference),
            age: true,
            ..ViewContext::default()
        };
        assert_eq!(
            trace_cell(&row, Column::Time, &view),
            view.age_cell(&older.timestamp)
        );
        // The choice belongs to the view, is saved and keeps the time mode.
        trace.controls.display.time_mode = TimeMode::Absolute;
        let mut restored = TraceControls::default();
        restored.restore_preferences(trace.controls.preferences());
        assert!(restored.display.age);
        assert_eq!(restored.display.time_mode, TimeMode::Absolute);
    }
}
