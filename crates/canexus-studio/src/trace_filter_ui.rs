//! egui adapter for named Trace filters. Drag payloads carry typed targets or
//! stable rule IDs; filter state is modified only after a successful drop.

use crate::toolbar_icons::icon_button;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicU64, Ordering},
};

use canexus_core::can::CanId;
use canexus_studio::design_system::{
    components::{self, StatusKind},
    theme_for,
};
use canexus_studio::toolbar_icons::{
    compact_icon, compact_icon_width, paint_icon, small_icon_button, toolbar_icon, ToolbarIcon,
};
use eframe::egui;

use crate::{
    dbc_library::DbcSlot,
    plot::SignalBinding,
    trace_controls::Column,
    trace_filter_groups::{
        self, FilterGroups, FilterKind, Group, Rule, Target, MAX_NAME, MAX_RULES,
    },
};

/// Longest text accepted by the "ID, message or signal" entry.
const ENTRY_MAX: usize = 256;
const SUGGESTIONS: usize = 5;

#[derive(Clone)]
pub(crate) enum DragPayload {
    Add(Vec<Target>),
    /// Decoded signals of one Trace frame. The targets name the DBC
    /// definition for a filter; `frame` is the observed identifier for a plot
    /// or value display. They differ after a J1939 parameter-group match.
    Signals {
        frame: CanId,
        targets: Vec<Target>,
    },
    /// Explorer selection fenced to the project and source catalog revision.
    Explorer {
        targets: Vec<Target>,
        generation: u64,
        revision: u64,
    },
    /// Typed measurement-only binding, never interpreted as a Trace filter.
    Measurement {
        binding: SignalBinding,
        generation: u64,
        revision: u64,
        data_generation: u64,
    },
    Move {
        owner: egui::Id,
        rules: Vec<u64>,
    },
    /// Offline-validated measurement bindings (ELF variables of a project
    /// ECU). Only plots and value displays accept them.
    Bindings(Vec<SignalBinding>),
    /// A signal taken from a plot or value display. Dropping it on another one
    /// moves it; with Ctrl/Cmd held it stays in the source as well.
    Shown {
        from: crate::Panel,
        binding: SignalBinding,
    },
}

#[derive(Clone, Default)]
struct RuleSelection {
    selected: BTreeSet<u64>,
    anchor: Option<u64>,
    notice: Option<String>,
}

impl RuleSelection {
    fn click(&mut self, key: u64, ordered: &[u64], modifiers: egui::Modifiers) {
        if modifiers.shift {
            if let Some((from, to)) = self.anchor.and_then(|anchor| {
                Some((
                    ordered.iter().position(|key| *key == anchor)?,
                    ordered.iter().position(|candidate| *candidate == key)?,
                ))
            }) {
                if !modifiers.command {
                    self.selected.clear();
                }
                self.selected.extend(&ordered[from.min(to)..=from.max(to)]);
                return;
            }
        }
        if modifiers.command {
            if !self.selected.remove(&key) {
                self.selected.insert(key);
            }
        } else {
            self.selected.clear();
            self.selected.insert(key);
        }
        self.anchor = Some(key);
    }
}

/// One rule list: the key of its group and its type.
type Destination = (u64, FilterKind);

/// A filter outside the Pass / Stop groups, shown as one row of the editor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FilterField {
    Column(Column),
    /// Signal value expression against the loaded DBC.
    Signal,
}

enum Action {
    RemoveGroup(u64),
    Duplicate(u64),
    Copy(u64),
    Channel(u64, Option<u32>),
    Renamed(u64),
    RemoveRules(Vec<u64>),
    /// See [`FilterGroups::move_rules`] for an absent group or type.
    Move(Option<u64>, Option<FilterKind>, Vec<u64>),
    Drop(Destination, DragPayload),
    Reject(String),
}

/// Channels that the menu of a group always offers.
const CHANNELS: u32 = 8;

/// A group copied in one Trace for another one, also on another page.
#[derive(Clone)]
struct CopiedGroup(std::sync::Arc<Group>);

fn copied_group(ctx: &egui::Context) -> Option<CopiedGroup> {
    ctx.data(|data| data.get_temp(egui::Id::unique("trace-filter-copied-group")))
}

fn copy_group(ctx: &egui::Context, group: &Group) {
    let copied = CopiedGroup(std::sync::Arc::new(group.clone()));
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique("trace-filter-copied-group"), copied));
}

fn stage_id() -> egui::Id {
    egui::Id::unique("trace-filter-staged-targets")
}

/// The last explicitly selected compatible source objects can also be added
/// through a group's menu, without a pointer drag.
pub(crate) fn stage(ui: &egui::Ui, targets: Vec<Target>) {
    stage_payload(ui, DragPayload::Add(targets));
}

fn stage_payload(ui: &egui::Ui, payload: DragPayload) {
    let count = match &payload {
        DragPayload::Add(targets)
        | DragPayload::Signals { targets, .. }
        | DragPayload::Explorer { targets, .. } => targets.len(),
        DragPayload::Measurement { .. }
        | DragPayload::Move { .. }
        | DragPayload::Bindings(_)
        | DragPayload::Shown { .. } => 0,
    };
    ui.ctx().data_mut(|data| {
        if count == 0 || count > MAX_RULES {
            data.remove::<DragPayload>(stage_id());
        } else {
            data.insert_temp(stage_id(), payload);
        }
    });
}

pub(crate) fn source_payload(ui: &egui::Ui, response: &egui::Response, targets: Vec<Target>) {
    if targets.is_empty() || targets.len() > MAX_RULES {
        return;
    }
    if response.drag_started() || response.clicked() {
        stage(ui, targets.clone());
    }
    response.dnd_set_drag_payload(DragPayload::Add(targets));
}

/// Multi-selection state for an ordered source list (Explorer or Inspector).
/// Selection is bounded; a changed list revision clears the row identities.
#[derive(Clone, Default)]
pub(crate) struct SourceSelection {
    pub(crate) revision: u64,
    indices: BTreeSet<usize>,
    anchor: Option<usize>,
    explorer_scope: Option<(u64, u64)>,
    /// Identifier of the frame whose signals are listed.
    pub(crate) frame: Option<CanId>,
}

impl SourceSelection {
    pub(crate) fn reset_if_changed(&mut self, revision: u64) {
        if self.revision != revision {
            *self = Self {
                revision,
                ..Self::default()
            };
        }
    }

    /// Binds Explorer drags to the current project and catalog lifetime.
    pub(crate) fn scope_explorer(&mut self, generation: u64, revision: u64) {
        if self.explorer_scope != Some((generation, revision)) {
            self.indices.clear();
            self.anchor = None;
            self.explorer_scope = Some((generation, revision));
        }
    }

    /// Resolves the local multi-selection without consulting shared UI state.
    pub(crate) fn targets(&self, target: impl Fn(usize) -> Option<Target>) -> Vec<Target> {
        self.indices.iter().filter_map(|row| target(*row)).collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    pub(crate) fn contains(&self, index: usize) -> bool {
        self.indices.contains(&index)
    }

    /// Build a drag batch only on a click or drag start, never for every row
    /// during virtualized rendering. Non-object rows in a range are skipped.
    pub(crate) fn respond(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        index: usize,
        target: impl Fn(usize) -> Option<Target>,
    ) {
        if response.clicked() {
            let modifiers = ui.input(|input| input.modifiers);
            if modifiers.shift {
                if let Some(anchor) = self.anchor {
                    if !modifiers.command {
                        self.indices.clear();
                    }
                    for row in anchor.min(index)..=anchor.max(index) {
                        if self.indices.len() >= MAX_RULES {
                            break;
                        }
                        if target(row).is_some() {
                            self.indices.insert(row);
                        }
                    }
                } else {
                    self.indices.insert(index);
                }
            } else if modifiers.command {
                if !self.indices.remove(&index) && self.indices.len() < MAX_RULES {
                    self.indices.insert(index);
                }
                self.anchor = Some(index);
            } else {
                self.indices.clear();
                self.indices.insert(index);
                self.anchor = Some(index);
            }
            stage_payload(ui, self.payload(self.targets(&target)));
        }
        if response.drag_started() {
            let targets: Vec<Target> = if self.indices.contains(&index) {
                self.indices.iter().filter_map(|row| target(*row)).collect()
            } else {
                target(index).into_iter().collect()
            };
            if !targets.is_empty() && targets.len() <= MAX_RULES {
                let payload = self.payload(targets);
                stage_payload(ui, payload.clone());
                response.dnd_set_drag_payload(payload);
            }
        }
    }

    fn payload(&self, targets: Vec<Target>) -> DragPayload {
        if let Some((generation, revision)) = self.explorer_scope {
            DragPayload::Explorer {
                targets,
                generation,
                revision,
            }
        } else if let Some(frame) = self.frame {
            DragPayload::Signals { frame, targets }
        } else {
            DragPayload::Add(targets)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub(crate) enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub(crate) fn from_axes(side: bool, far: bool) -> Self {
        match (side, far) {
            (true, false) => Self::Left,
            (true, true) => Self::Right,
            (false, false) => Self::Top,
            (false, true) => Self::Bottom,
        }
    }

    pub(crate) fn is_side(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    pub(crate) fn is_far(self) -> bool {
        matches!(self, Self::Bottom | Self::Right)
    }

    // Only the effective edge changes on resize. Keep the requested position.
    fn effective(self, width: f32) -> Self {
        if self.is_side() && crate::trace_side_width(true, width).is_none() {
            Self::Top
        } else {
            self
        }
    }

    /// Buttons that move the editor called `subject` to another edge.
    pub(crate) fn placement_buttons(&mut self, ui: &mut egui::Ui, subject: &str) {
        // Keep the four placements together when the row wraps.
        const PLACEMENTS_WIDTH: f32 = 128.0;
        if ui.available_size_before_wrap().x < PLACEMENTS_WIDTH {
            ui.end_row();
        }
        for (position, icon, place) in [
            (Self::Left, ToolbarIcon::DockLeft, "left"),
            (Self::Right, ToolbarIcon::DockRight, "right"),
            (Self::Top, ToolbarIcon::DockTop, "above trace"),
            (Self::Bottom, ToolbarIcon::DockBottom, "below trace"),
        ] {
            let name = format!("Dock {subject} {place}");
            if toolbar_icon(ui, icon, &name, &name, Some(position == *self), true).clicked() {
                *self = position;
                ui.ctx().request_repaint();
            }
        }
    }

    pub(crate) fn show(self, ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
        let edge = self.effective(ui.available_width());
        let id = ("trace-editor", edge);
        let panel = match edge {
            Self::Left => egui::Panel::left(id),
            Self::Right => egui::Panel::right(id),
            Self::Top => egui::Panel::top(id),
            Self::Bottom => egui::Panel::bottom(id),
        };
        let panel =
            if let Some(width) = crate::trace_side_width(edge.is_side(), ui.available_width()) {
                panel
                    .default_size(width)
                    .size_range(264.0..=ui.available_width() * 0.5)
            } else {
                let max = crate::inline_editor_limit(ui.available_height());
                panel
                    .default_size(210.0)
                    .size_range(110.0_f32.min(max)..=max)
            };
        panel.resizable(true).show(ui, body);
    }
}

impl FilterUiState {
    /// Group and placement controls; the caller supplies the wrapping row and
    /// adds its column filter controls in between.
    pub(crate) fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        edge: &mut Edge,
        groups: &mut FilterGroups,
        column_filters: impl FnOnce(&mut egui::Ui, &mut Self),
    ) {
        ui.horizontal_wrapped(|ui| {
            components::checkbox(ui, &mut groups.bypass, "Bypass").on_hover_text(
                "Temporarily ignore all Pass and Stop rules. Column filters stay active.",
            );
            let (kind, text) = if groups.bypass {
                (StatusKind::Warning, "All frames pass")
            } else {
                (StatusKind::Neutral, summary(groups))
            };
            components::status(ui, kind, text)
                .on_hover_text("Affects this view only, never capture or recording.");
            if ui
                .add(icon_button(ToolbarIcon::Add, "Group"))
                .accessible_name("Add filter group")
                .on_hover_text("Add a named group with its own Pass and Stop list")
                .clicked()
            {
                let result = groups.add_group().map(|_| ());
                self.report(result);
            }
            if let Some(CopiedGroup(group)) = copied_group(ui.ctx()) {
                let hint = format!(
                    "Paste filter group: add a copy of \"{}\" ({}) to this Trace. Its channel \
                     can be changed in the menu of the group.",
                    group.name,
                    channel_text(group.channel)
                );
                if compact_icon(ui, ToolbarIcon::Import, "Paste filter group", &hint).clicked() {
                    let result = groups.paste(&group);
                    self.report(result);
                }
            }
            column_filters(ui, self);
            edge.placement_buttons(ui, "filters");
        });
    }

    /// Shows a row for `field` even while its filter is empty.
    pub(crate) fn add_field(&mut self, field: FilterField) {
        self.keep_field(field);
        self.focus = Some(field);
    }

    pub(crate) fn keep_field(&mut self, field: FilterField) {
        if !self.fields.contains(&field) {
            self.fields.push(field);
        }
    }

    pub(crate) fn remove_field(&mut self, field: FilterField) {
        self.fields.retain(|shown| *shown != field);
    }

    pub(crate) fn clear_fields(&mut self) {
        self.fields.clear();
    }

    pub(crate) fn has_field(&self, field: FilterField) -> bool {
        self.fields.contains(&field)
    }

    /// Whether the just added `field` should take the keyboard focus, once.
    pub(crate) fn take_focus(&mut self, field: FilterField) -> bool {
        let wanted = self.focus == Some(field);
        if wanted {
            self.focus = None;
        }
        wanted
    }

    /// Reports the result of an edit made outside this editor.
    pub(crate) fn report(&mut self, result: Result<(), &'static str>) {
        self.selection.notice = result.err().map(str::to_owned);
    }
}

/// What the enabled groups do to the view, in one short phrase.
fn summary(groups: &FilterGroups) -> &'static str {
    let active = |kind| {
        groups
            .groups
            .iter()
            .any(|group| group.enabled && !group.rules(kind).is_empty())
    };
    match (active(FilterKind::Pass), active(FilterKind::Stop)) {
        (false, false) => "All frames pass",
        (true, false) => "Only Pass matches",
        (false, true) => "All except Stop",
        (true, true) => "Pass, except Stop",
    }
}

pub(crate) struct FilterUiState {
    instance: u64,
    /// Column filter rows the user added or is editing in this session.
    fields: Vec<FilterField>,
    focus: Option<FilterField>,
    selection: RuleSelection,
    /// Unsubmitted text of each "ID, message or signal" entry.
    drafts: BTreeMap<Destination, String>,
}

impl Default for FilterUiState {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            fields: Vec::new(),
            focus: None,
            instance: NEXT.fetch_add(1, Ordering::Relaxed),
            selection: RuleSelection::default(),
            drafts: BTreeMap::new(),
        }
    }
}

struct GroupEditor<'a> {
    owner: egui::Id,
    selection: &'a mut RuleSelection,
    drafts: &'a mut BTreeMap<Destination, String>,
    ordered: &'a [u64],
    staged: Option<&'a DragPayload>,
    dbc: &'a [DbcSlot],
    actions: &'a mut Vec<Action>,
}

/// Horizontal extents of the rule columns inside one row.
struct RuleColumns {
    icon: egui::Rangef,
    id: egui::Rangef,
    name: egui::Rangef,
    channel: egui::Rangef,
    remove: egui::Rangef,
}

impl RuleColumns {
    /// The name absorbs the remaining width; all other columns stay fixed so
    /// that rules of every group line up.
    fn new(ui: &egui::Ui, row: egui::Rangef) -> Self {
        let id = row.min + 22.0;
        let name = id + 78.0;
        let remove = row.max - compact_icon_width(ui);
        let channel = (remove - 48.0).max(name);
        Self {
            icon: egui::Rangef::new(row.min, id),
            id: egui::Rangef::new(id, name - 4.0),
            name: egui::Rangef::new(name, channel - 4.0),
            channel: egui::Rangef::new(channel, remove - 2.0),
            remove: egui::Rangef::new(remove, row.max),
        }
    }
}

/// Paints one left-aligned, truncated cell of a rule row.
fn paint_cell(
    ui: &egui::Ui,
    row: egui::Rect,
    column: egui::Rangef,
    text: impl Into<egui::RichText>,
    color: egui::Color32,
) {
    let galley = egui::WidgetText::from(text.into()).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        column.span().max(0.0),
        egui::TextStyle::Body,
    );
    let pos = egui::pos2(column.min, row.center().y - galley.size().y / 2.0);
    ui.painter().galley(pos, galley, color);
}

fn channel_text(channel: Option<u32>) -> String {
    channel.map_or_else(
        || "All".to_owned(),
        |channel| format!("CAN {}", u64::from(channel) + 1),
    )
}

impl GroupEditor<'_> {
    /// One rule list of a group: a labelled band, its rules and the entry.
    fn list(&mut self, ui: &mut egui::Ui, group: &mut Group, kind: FilterKind) {
        let (status, icon, title, help) = match kind {
            FilterKind::Pass => (
                StatusKind::Success,
                ToolbarIcon::Filter,
                "Show matches",
                "Show frames matching a Pass rule of any enabled group. Empty lists have no effect.",
            ),
            FilterKind::Stop => (
                StatusKind::Error,
                ToolbarIcon::Stop,
                "Hide matches",
                "Hide matching frames, even when a Pass rule of any group matches.",
            ),
        };
        let destination = (group.key, kind);
        let enabled = group.enabled;
        ui.push_id(kind.label(), |ui| {
            self.drop_target(ui, destination, |editor, ui| {
                let band = ui
                    .horizontal(|ui| {
                        ui.add_space(8.0);
                        components::status_with_icon(ui, status, icon, kind.label())
                            .on_hover_text(help);
                        ui.weak(title).on_hover_text(help);
                    })
                    .response
                    .rect;
                // The accent repeats the type next to its label, never instead of it.
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(band.min, egui::vec2(3.0, band.height())),
                    0.0,
                    status.foreground(ui.visuals()),
                );
                let rules = group.rules_mut(kind);
                if !rules.is_empty() {
                    Self::rule_header(ui);
                }
                for (index, rule) in rules.iter_mut().enumerate() {
                    editor.rule(ui, rule, enabled, index % 2 == 1);
                }
                editor.entry(ui, destination, rules.is_empty());
            });
        });
    }

    /// A quiet drop target; egui highlights it while a drag is in flight.
    fn drop_target(
        &mut self,
        ui: &mut egui::Ui,
        destination: Destination,
        contents: impl FnOnce(&mut Self, &mut egui::Ui),
    ) {
        let theme = theme_for(ui.visuals());
        let frame = egui::Frame::new()
            .fill(theme.surface_container_low)
            .inner_margin(egui::Margin::symmetric(4, 3));
        let (_, payload) = ui.dnd_drop_zone::<DragPayload, _>(frame, |ui| {
            ui.set_width(ui.available_width());
            contents(self, ui);
        });
        if let Some(payload) = payload {
            self.actions
                .push(Action::Drop(destination, (*payload).clone()));
        }
    }

    fn group(&mut self, ui: &mut egui::Ui, group: &mut Group) {
        let theme = theme_for(ui.visuals());
        let frame = egui::Frame::new()
            .stroke(egui::Stroke::new(1.0, theme.outline_variant))
            .inner_margin(egui::Margin::symmetric(4, 4));
        ui.push_id(group.key, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                let mut open = egui::collapsing_header::CollapsingState::load_with_default_open(
                    ui.ctx(),
                    ui.make_persistent_id("rules"),
                    true,
                );
                self.header(ui, group, &mut open);
                if let Some(error) = FilterGroups::group_error(group, self.dbc) {
                    components::status_with_icon(
                        ui,
                        StatusKind::Warning,
                        ToolbarIcon::Warning,
                        &error,
                    );
                }
                open.show_body_unindented(ui, |ui| {
                    if ui.available_width() >= 560.0 {
                        ui.columns(2, |columns| {
                            for (ui, kind) in columns.iter_mut().zip(FilterKind::ALL) {
                                self.list(ui, group, kind);
                            }
                        });
                    } else {
                        for kind in FilterKind::ALL {
                            self.list(ui, group, kind);
                        }
                    }
                });
            });
        });
    }

    fn header(
        &mut self,
        ui: &mut egui::Ui,
        group: &mut Group,
        open: &mut egui::collapsing_header::CollapsingState,
    ) {
        let key = group.key;
        ui.horizontal(|ui| {
            let (icon, action) = if open.is_open() {
                (ToolbarIcon::Collapse, "Collapse")
            } else {
                (ToolbarIcon::Expand, "Expand")
            };
            if compact_icon(
                ui,
                icon,
                &format!("{action} {}", group.name),
                "Show or hide the rules. A collapsed group stays active.",
            )
            .clicked()
            {
                open.toggle(ui);
                open.store(ui.ctx());
            }
            components::checkbox(ui, &mut group.enabled, "")
                .accessible_name(format!("Enable {}", group.name))
                .on_hover_text("Enable this group without changing its rules");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                components::menu(ui, "…", |ui| self.group_menu(ui, group))
                    .response
                    .accessible_name("Filter group actions")
                    .on_hover_text(
                        "Channel, copy to another Trace, duplicate, move rules or delete",
                    );
                let mut count = String::new();
                if !group.enabled {
                    count.push_str("Off · ");
                }
                if let Some(channel) = group.channel {
                    count.push_str(&channel_text(Some(channel)));
                    count.push_str(" · ");
                }
                count.push_str(&group.len().to_string());
                ui.weak(count)
                    .on_hover_text("Channel and number of the Pass and Stop rules of this group");
                let mut name = group.name.clone();
                // The name reads as a heading and turns into a field on focus.
                let id = ui.make_persistent_id("name");
                let mut edit = egui::TextEdit::singleline(&mut name)
                    .id(id)
                    .char_limit(MAX_NAME)
                    .align(egui::Align2::LEFT_CENTER)
                    .desired_width(f32::INFINITY);
                if !ui.memory(|memory| memory.has_focus(id)) {
                    edit =
                        edit.frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(4, 2)));
                }
                let response = ui
                    .add(edit)
                    .accessible_name("Filter group name")
                    .on_hover_text("Click to rename");
                if response.changed() && !name.trim().is_empty() {
                    group.name = name;
                }
                if response.lost_focus() {
                    self.actions.push(Action::Renamed(key));
                }
            });
        });
    }

    fn group_menu(&mut self, ui: &mut egui::Ui, group: &Group) {
        let key = group.key;
        ui.menu_button(format!("Channel: {}", channel_text(group.channel)), |ui| {
            let last = group.channel.map_or(0, |channel| channel.saturating_add(1));
            let channels = (0..CHANNELS.max(last)).map(Some);
            for channel in std::iter::once(None).chain(channels) {
                if ui
                    .selectable_label(group.channel == channel, channel_text(channel))
                    .clicked()
                {
                    self.actions.push(Action::Channel(key, channel));
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("Rules with another channel of their own keep it");
        if ui
            .add(icon_button(ToolbarIcon::Copy, "Copy"))
            .accessible_name("Copy filter group")
            .on_hover_text("Then choose Paste in the filters of another Trace")
            .clicked()
        {
            self.actions.push(Action::Copy(key));
            ui.close();
        }
        if ui
            .add(icon_button(ToolbarIcon::Add, "Duplicate (disabled)"))
            .clicked()
        {
            self.actions.push(Action::Duplicate(key));
            ui.close();
        }
        if ui
            .add_enabled(
                !self.selection.selected.is_empty(),
                icon_button(ToolbarIcon::Import, "Move selected rules here"),
            )
            .on_hover_text("Pass rules stay Pass rules, Stop rules stay Stop rules")
            .clicked()
        {
            let rules = self.selection.selected.iter().copied().collect();
            self.actions.push(Action::Move(Some(key), None, rules));
            ui.close();
        }
        if ui
            .add(icon_button(ToolbarIcon::Delete, "Delete group"))
            .clicked()
        {
            self.actions.push(Action::RemoveGroup(key));
            ui.close();
        }
    }

    fn rule_header(ui: &mut egui::Ui) {
        let (row, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 16.0), egui::Sense::hover());
        let columns = RuleColumns::new(ui, row.x_range());
        let color = theme_for(ui.visuals()).on_surface_variant;
        for (column, title) in [
            (columns.id, "ID"),
            (columns.name, "Name"),
            (columns.channel, "Channel"),
        ] {
            paint_cell(ui, row, column, egui::RichText::new(title).small(), color);
        }
    }

    fn rule(&mut self, ui: &mut egui::Ui, rule: &mut Rule, enabled: bool, striped: bool) {
        ui.push_id(rule.key, |ui| {
            let selected = self.selection.selected.contains(&rule.key);
            let label = rule.target.label();
            let height = ui.spacing().interact_size.y.clamp(20.0, 24.0);
            let (row, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), height),
                egui::Sense::click_and_drag(),
            );
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, &label)
            });
            let columns = RuleColumns::new(ui, row.x_range());
            if ui.is_rect_visible(row) {
                self.paint_rule(ui, row, &columns, rule, &response, enabled, striped);
            }
            let response = response.on_hover_text(format!(
                "{label}\nCtrl / Shift to select. Drag to move. Right-click for actions."
            ));
            if response.clicked() {
                self.selection
                    .click(rule.key, self.ordered, ui.input(|input| input.modifiers));
            }
            // Actions on an unselected rule leave the selection alone.
            let affected = || -> Vec<u64> {
                if selected {
                    self.selection.selected.iter().copied().collect()
                } else {
                    vec![rule.key]
                }
            };
            if response.drag_started() {
                response.dnd_set_drag_payload(DragPayload::Move {
                    owner: self.owner,
                    rules: affected(),
                });
            }
            let rules = affected();
            response.context_menu(|ui| {
                for kind in FilterKind::ALL {
                    if ui
                        .button(format!("Move to {}", kind.label()))
                        .on_hover_text("Moves to this list of the same group")
                        .clicked()
                    {
                        self.actions
                            .push(Action::Move(None, Some(kind), rules.clone()));
                        ui.close();
                    }
                }
                if ui.add(icon_button(ToolbarIcon::Delete, "Remove")).clicked() {
                    self.actions.push(Action::RemoveRules(rules.clone()));
                    ui.close();
                }
            });
            let remove = egui::Rect::from_x_y_ranges(columns.remove, row.y_range());
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(remove)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    if compact_icon(ui, ToolbarIcon::Close, "Remove rule", "Remove this rule")
                        .clicked()
                    {
                        self.actions.push(Action::RemoveRules(vec![rule.key]));
                    }
                },
            );
            if rule.target.is_signal() {
                ui.horizontal(|ui| {
                    ui.add_space(columns.id.min - row.min.x);
                    ui.weak("Value");
                    ui.add(
                        egui::TextEdit::singleline(&mut rule.condition)
                            .char_limit(crate::trace_signal_filter::SIGNAL_FILTER_MAX - 2)
                            .hint_text("Any value")
                            .desired_width(ui.available_width() - 4.0),
                    )
                    .accessible_name("Signal value condition")
                    .on_hover_text(
                        "Examples: > 100, 10..20, = \"Drive\". Leave blank for signal presence.",
                    );
                });
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_rule(
        &self,
        ui: &egui::Ui,
        row: egui::Rect,
        columns: &RuleColumns,
        rule: &Rule,
        response: &egui::Response,
        enabled: bool,
        striped: bool,
    ) {
        let theme = theme_for(ui.visuals());
        let selected = self.selection.selected.contains(&rule.key);
        let fill = if selected {
            Some(ui.visuals().selection.bg_fill)
        } else if response.hovered() {
            Some(theme.surface_container_high)
        } else {
            striped.then_some(theme.surface_container)
        };
        if let Some(fill) = fill {
            ui.painter().rect_filled(row, 0.0, fill);
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                row,
                0.0,
                egui::Stroke::new(1.0, theme.primary),
                egui::StrokeKind::Inside,
            );
        }
        let strong = match (selected, enabled) {
            (true, _) => ui.visuals().selection.stroke.color,
            (false, true) => ui.visuals().text_color(),
            (false, false) => theme.on_surface_variant,
        };
        let muted = if selected {
            strong
        } else {
            theme.on_surface_variant
        };
        let icon = if rule.target.is_signal() {
            ToolbarIcon::Pulse
        } else {
            ToolbarIcon::Table
        };
        paint_icon(
            ui.painter(),
            icon,
            egui::pos2(columns.icon.min + 9.0, row.center().y),
            0.75,
            egui::Stroke::new(1.25, muted),
        );
        paint_cell(
            ui,
            row,
            columns.id,
            egui::RichText::new(rule.target.id_text()).monospace(),
            strong,
        );
        match rule.target.object_name() {
            Some(name) => paint_cell(ui, row, columns.name, name, strong),
            // An ID rule is not bound to the DBC; the name only helps reading.
            None => {
                let name = rule.target.known_name(self.dbc).unwrap_or("—");
                paint_cell(ui, row, columns.name, name, muted);
            }
        }
        paint_cell(
            ui,
            row,
            columns.channel,
            channel_text(rule.target.channel),
            muted,
        );
    }

    /// Adds rules without a drag: typed text, or the last selected rows.
    fn entry(&mut self, ui: &mut egui::Ui, destination: Destination, empty: bool) {
        let mut draft = self.drafts.remove(&destination).unwrap_or_default();
        let response = ui
            .add(
                egui::TextEdit::singleline(&mut draft)
                    .id(ui.make_persistent_id("entry"))
                    .char_limit(ENTRY_MAX)
                    .hint_text("+ ID, message or signal")
                    .desired_width(f32::INFINITY),
            )
            .accessible_name(format!(
                "Add {} ID, message or signal",
                destination.1.label()
            ))
            .on_hover_text(
                "Hex ID (123, 18FEF100x), message or Message.Signal; separate with commas. Enter adds.",
            );
        if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            match trace_filter_groups::resolve_text(&draft, self.dbc) {
                Ok(targets) if targets.is_empty() => {}
                Ok(targets) => {
                    self.actions
                        .push(Action::Drop(destination, DragPayload::Add(targets)));
                    draft.clear();
                }
                Err(error) => self.actions.push(Action::Reject(error)),
            }
            response.request_focus();
        }
        for name in trace_filter_groups::suggest(&draft, self.dbc, SUGGESTIONS) {
            if ui
                .add(egui::Button::selectable(false, &name).truncate())
                .on_hover_text("Use this name")
                .clicked()
            {
                // Replace only the entry being typed.
                draft.truncate(draft.rfind(',').map_or(0, |comma| comma + 1));
                draft.push_str(&name);
                response.request_focus();
            }
        }
        if !draft.is_empty() {
            self.drafts.insert(destination, draft);
        }
        let staged = self.staged.and_then(|payload| match payload {
            DragPayload::Add(targets)
            | DragPayload::Signals { targets, .. }
            | DragPayload::Explorer { targets, .. } => Some((payload, targets.len())),
            DragPayload::Measurement { .. }
            | DragPayload::Move { .. }
            | DragPayload::Bindings(_)
            | DragPayload::Shown { .. } => None,
        });
        if let Some((payload, count)) = staged {
            if ui
                .add(small_icon_button(
                    ToolbarIcon::Add,
                    format!("Add selection ({count})"),
                ))
                .accessible_name("Add selected source objects")
                .on_hover_text("Add the selected messages or signals to this list")
                .clicked()
            {
                self.actions
                    .push(Action::Drop(destination, payload.clone()));
            }
        } else if empty {
            ui.weak("or drop frames and signals here")
                .on_hover_text("Drag from Trace, Inspector or Signal Explorer.");
        }
    }
}

pub(crate) fn show(
    ui: &mut egui::Ui,
    state: &mut FilterUiState,
    groups: &mut FilterGroups,
    dbc: &[DbcSlot],
    explorer_scope: (u64, u64),
) {
    let owner = egui::Id::unique(("trace-filter-groups", state.instance));
    let FilterUiState {
        selection, drafts, ..
    } = state;
    drafts.retain(|(key, _), _| groups.groups.iter().any(|group| group.key == *key));
    let ordered: Vec<_> = groups
        .groups
        .iter()
        .flat_map(Group::all_rules)
        .map(|rule| rule.key)
        .collect();
    selection.selected.retain(|key| ordered.contains(key));
    let staged = ui
        .ctx()
        .data(|data| data.get_temp::<DragPayload>(stage_id()));
    let mut actions = Vec::new();
    if let Err(error) = groups.compile(dbc) {
        components::status(ui, StatusKind::Error, &format!("No rows pass: {error}"))
            .on_hover_text("Fix the binding, disable the group or switch on Bypass.");
    }
    if groups.unreadable {
        ui.horizontal(|ui| {
            if compact_icon(
                ui,
                ToolbarIcon::Close,
                "Dismiss filter notice",
                "Hide this notice",
            )
            .clicked()
            {
                groups.unreadable = false;
            }
            components::status(ui, StatusKind::Warning, "Saved groups were not readable")
                .on_hover_text(
                    "The Pass / Stop groups of this view were saved in another format and are not \
                     active. Saving the view replaces them.",
                );
        });
    }
    show_file_problems(ui, groups);
    if let Some(notice) = &selection.notice {
        components::status(ui, StatusKind::Warning, notice);
    }
    let mut editor = GroupEditor {
        owner,
        selection,
        drafts,
        ordered: &ordered,
        staged: staged.as_ref(),
        dbc,
        actions: &mut actions,
    };
    for group in &mut groups.groups {
        editor.group(ui, group);
    }
    if groups.groups.is_empty() {
        ui.weak("No filter groups. Add one with + Group.");
    }
    // Below the groups, so that selecting a rule never moves the rows.
    if !selection.selected.is_empty() {
        ui.horizontal(|ui| {
            ui.label(format!("{} selected", selection.selected.len()));
            if ui
                .add(small_icon_button(ToolbarIcon::Delete, "Remove"))
                .accessible_name("Remove selected rules")
                .on_hover_text("Remove selected rules from their groups")
                .clicked()
            {
                actions.push(Action::RemoveRules(
                    selection.selected.iter().copied().collect(),
                ));
            }
        });
    }
    for action in actions {
        let result = match action {
            Action::RemoveGroup(key) => {
                groups.remove_group(key);
                Ok(())
            }
            Action::Duplicate(key) => groups.duplicate_group(key),
            Action::Copy(key) => {
                if let Some(group) = groups.groups.iter().find(|group| group.key == key) {
                    copy_group(ui.ctx(), group);
                }
                Ok(())
            }
            Action::Channel(key, channel) => {
                groups.set_channel(key, channel, dbc);
                Ok(())
            }
            Action::Renamed(key) => {
                groups.renamed(key);
                Ok(())
            }
            Action::RemoveRules(keys) => {
                groups.remove_rules(&keys);
                Ok(())
            }
            Action::Reject(notice) => {
                selection.notice = Some(notice);
                continue;
            }
            Action::Move(group, kind, rules) => groups.move_rules(group, kind, &rules),
            Action::Drop(destination, payload) => {
                receive(groups, destination, payload, owner, explorer_scope)
            }
        };
        selection.notice = result.err().map(str::to_owned);
    }
}

/// Groups that this person has switched on or that the project has, but that
/// cannot be used.
fn show_file_problems(ui: &mut egui::Ui, groups: &mut FilterGroups) {
    for (file, broken) in &mut groups.broken {
        ui.horizontal_wrapped(|ui| {
            components::checkbox(ui, &mut broken.enabled, "")
                .accessible_name(format!("Enable {file}"))
                .on_hover_text("An unreadable group that is switched on shows no rows");
            components::status_with_icon(
                ui,
                StatusKind::Warning,
                ToolbarIcon::Warning,
                &format!("{file}.toml is not readable: {}", broken.reason),
            )
            .on_hover_text("The file is kept. Correct or delete it in the folder of this Trace.");
        });
    }
    if groups.missing.is_empty() {
        return;
    }
    let names: Vec<_> = groups.missing.iter().map(String::as_str).collect();
    let text = format!("No longer there, but switched on: {}", names.join(", "));
    ui.horizontal(|ui| {
        if compact_icon(
            ui,
            ToolbarIcon::Close,
            "Dismiss missing filter groups",
            "Do not switch these groups on again if they come back",
        )
        .clicked()
        {
            groups.missing.clear();
        }
        components::status(ui, StatusKind::Warning, &text).on_hover_text(
            "Somebody deleted these filter groups, or they are on another branch. The view may \
             show more than before.",
        );
    });
}

fn receive(
    groups: &mut FilterGroups,
    (group, kind): Destination,
    payload: DragPayload,
    owner: egui::Id,
    explorer_scope: (u64, u64),
) -> Result<(), &'static str> {
    match payload {
        DragPayload::Add(targets) | DragPayload::Signals { targets, .. } => {
            groups.add_targets(group, kind, &targets)
        }
        DragPayload::Explorer {
            targets,
            generation,
            revision,
        } if (generation, revision) == explorer_scope => groups.add_targets(group, kind, &targets),
        DragPayload::Explorer { .. } => Err("Selection is stale; select the source objects again"),
        DragPayload::Move {
            owner: source,
            rules,
        } if source == owner => groups.move_rules(Some(group), Some(kind), &rules),
        DragPayload::Move { .. } => Err("Move rules within the same Trace"),
        DragPayload::Measurement { .. } | DragPayload::Bindings(_) | DragPayload::Shown { .. } => {
            Err("Measurement bindings are not Trace filters")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_trace_preserves_preferred_side_and_explicit_bottom() {
        for edge in [Edge::Left, Edge::Right] {
            assert_eq!(edge.effective(739.0), Edge::Top);
            assert_eq!(edge.effective(740.0), edge);
        }
        assert_eq!(Edge::Bottom.effective(320.0), Edge::Bottom);
    }

    #[test]
    fn rendering_filter_groups_does_not_change_view_configuration() {
        use canexus_studio::design_system::{configure_density, configure_theme, Density};

        let ctx = egui::Context::default();
        configure_theme(&ctx);
        let mut state = FilterUiState::default();
        let mut groups = FilterGroups::starter();
        groups.add_group().unwrap();
        let before = groups.clone();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                configure_density(&ctx, density);
                for scale in [1.0, 1.5, 2.0] {
                    ctx.set_pixels_per_point(scale);
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        show(ui, &mut state, &mut groups, &[], (0, 0));
                    });
                    output.textures_delta.clear();
                    assert_eq!(groups, before);
                    assert!(state.selection.selected.is_empty());
                }
            }
        }
    }

    /// An overflowing row would widen the resizable side editor every frame.
    #[test]
    fn side_editor_keeps_its_width_with_rules_and_scrolling() {
        use crate::dbc_library::{import_text, ChannelScope, DEMO_DBC};
        use canexus_core::dbc::DbcSourceId;
        use canexus_studio::design_system::{configure_density, configure_theme, Density};
        use std::sync::Arc;

        let slots = [DbcSlot {
            entry: Arc::new(
                import_text(DbcSourceId::new(1), "demo".into(), None, DEMO_DBC, false).unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        }];
        let targets =
            trace_filter_groups::resolve_text("123, 1ABCDE, EngineStatus.Throttle", &slots)
                .unwrap();
        for density in [None, Some(Density::Compact), Some(Density::Comfortable)] {
            let ctx = egui::Context::default();
            if let Some(density) = density {
                configure_theme(&ctx);
                configure_density(&ctx, density);
            } else {
                canexus_studio::design_system::legacy_host::configure_theme(&ctx);
            }
            let mut state = FilterUiState::default();
            let mut groups = FilterGroups::default();
            groups.add_to_kind(FilterKind::Pass, &targets).unwrap();
            groups.add_to_kind(FilterKind::Stop, &targets).unwrap();
            // Tall and short: the latter needs a scroll bar.
            for height in [900.0, 260.0] {
                let mut widths = Vec::new();
                for _ in 0..12 {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1100.0, height),
                        )),
                        ..Default::default()
                    };
                    let mut output = ctx.run_ui(input, |ui| {
                        ui.push_id(height as u32, |ui| {
                            let mut edge = Edge::Left;
                            edge.show(ui, |ui| {
                                state.toolbar(ui, &mut edge, &mut groups, |_, _| {});
                                egui::ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        show(ui, &mut state, &mut groups, &slots, (0, 0));
                                    });
                            });
                            widths.push(1100.0 - ui.available_width());
                        });
                    });
                    output.textures_delta.clear();
                }
                assert!(
                    (widths[11] - widths[1]).abs() < 0.5,
                    "{density:?} {height}: {widths:?}"
                );
            }
        }
    }

    #[test]
    fn drops_reach_one_list_and_foreign_rules_are_rejected() {
        let mut groups = FilterGroups::default();
        let key = groups.add_group().unwrap();
        let owner = egui::Id::unique("a");
        let targets = trace_filter_groups::resolve_text("123", &[]).unwrap();
        assert_eq!(summary(&groups), "All frames pass");
        let drop = |groups: &mut FilterGroups, kind, payload| {
            receive(groups, (key, kind), payload, owner, (0, 0))
        };
        drop(
            &mut groups,
            FilterKind::Stop,
            DragPayload::Add(targets.clone()),
        )
        .unwrap();
        assert_eq!(summary(&groups), "All except Stop");
        let rule = groups.groups[0].stop[0].key;
        let moved = |owner| DragPayload::Move {
            owner,
            rules: vec![rule],
        };
        let before = groups.clone();
        assert!(drop(&mut groups, FilterKind::Pass, moved(egui::Id::unique("b"))).is_err());
        assert_eq!(groups, before);
        drop(&mut groups, FilterKind::Pass, moved(owner)).unwrap();
        assert_eq!(summary(&groups), "Only Pass matches");
        drop(&mut groups, FilterKind::Stop, DragPayload::Add(targets)).unwrap();
        assert_eq!(summary(&groups), "Pass, except Stop");
    }

    #[test]
    fn signals_of_a_frame_keep_the_observed_identifier_for_displays() {
        let target = Target {
            id: 0x18F0_0400,
            extended: true,
            channel: Some(0),
            dbc: None,
        };
        let frame = CanId::extended(0x18F0_0421).unwrap();
        let mut selection = SourceSelection::default();
        selection.reset_if_changed(1);
        selection.frame = Some(frame);
        let payload = selection.payload(vec![target.clone()]);
        assert!(matches!(
            &payload,
            DragPayload::Signals { frame: observed, targets }
                if *observed == frame && *targets == [target.clone()]
        ));
        // A filter takes the definition, which covers every sender.
        let mut groups = FilterGroups::default();
        let group = groups.add_group().unwrap();
        receive(
            &mut groups,
            (group, FilterKind::Pass),
            payload,
            egui::Id::unique("a"),
            (0, 0),
        )
        .unwrap();
        assert_eq!(groups.groups[0].pass[0].target, target);
        // The next frame starts without an identifier.
        selection.reset_if_changed(2);
        assert!(selection.frame.is_none());
    }

    #[test]
    fn explorer_scope_change_invalidates_local_selection() {
        let mut a = SourceSelection::default();
        let mut b = SourceSelection::default();
        a.scope_explorer(1, 2);
        b.scope_explorer(1, 2);
        a.indices.insert(7);
        b.indices.insert(8);
        a.scope_explorer(1, 2);
        assert!(a.contains(7));
        a.scope_explorer(2, 2);
        assert!(a.is_empty());
        assert!(b.contains(8));
        b.scope_explorer(1, 3);
        assert!(b.is_empty());
    }
}
