//! egui adapter for named Trace filters. Drag payloads carry typed targets or
//! stable rule IDs; filter state is modified only after a successful drop.

use crate::toolbar_icons::icon_button;
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicU64, Ordering},
};

use canexus_studio::design_system::components::{self, StatusKind};
use canexus_studio::toolbar_icons::{toolbar_icon, toolbar_labeled, ToolbarIcon};
use eframe::egui;

use crate::{
    dbc_library::DbcSlot,
    plot::SignalBinding,
    trace_filter_groups::{FilterGroups, FilterKind, Group, Rule, Target, MAX_NAME, MAX_RULES},
};

#[derive(Clone)]
pub(crate) enum DragPayload {
    Add(Vec<Target>),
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

enum Action {
    AddGroup(FilterKind),
    RemoveGroup(u64),
    Duplicate(u64),
    RemoveRules(Vec<u64>),
    Drop(u64, DragPayload),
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
        DragPayload::Add(targets) | DragPayload::Explorer { targets, .. } => targets.len(),
        DragPayload::Measurement { .. } | DragPayload::Move { .. } | DragPayload::Bindings(_) => 0,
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
    pub(crate) fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        edge: &mut Edge,
        groups: &FilterGroups,
        bypass: &mut bool,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.groups_open, false, "Fields")
                .on_hover_text("Filter by ID, time, channel or payload");
            let title = if groups.bypass {
                "Pass / Stop · Off".to_owned()
            } else if groups.active_count() > 0 {
                format!("Pass / Stop ({})", groups.active_count())
            } else {
                "Pass / Stop".to_owned()
            };
            ui.selectable_value(&mut self.groups_open, true, title)
                .on_hover_text(
                    "Pass shows matching frames. Stop hides matches and takes priority.",
                );
            ui.separator();
            for (position, icon, name) in [
                (Edge::Left, ToolbarIcon::DockLeft, "Dock filters left"),
                (Edge::Right, ToolbarIcon::DockRight, "Dock filters right"),
                (Edge::Top, ToolbarIcon::DockTop, "Dock filters above trace"),
                (
                    Edge::Bottom,
                    ToolbarIcon::DockBottom,
                    "Dock filters below trace",
                ),
            ] {
                if toolbar_icon(ui, icon, name, name, Some(position == *edge), true).clicked() {
                    *edge = position;
                    ui.ctx().request_repaint();
                }
            }
            if self.groups_open {
                components::checkbox(ui, bypass, "Bypass").on_hover_text(
                    "Temporarily ignore all Pass and Stop rules. Field filters stay active.",
                );
            }
        });
    }
}

pub(crate) struct FilterUiState {
    instance: u64,
    pub(crate) groups_open: bool,
    selection: RuleSelection,
}

impl Default for FilterUiState {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            groups_open: false,
            instance: NEXT.fetch_add(1, Ordering::Relaxed),
            selection: RuleSelection::default(),
        }
    }
}

struct GroupEditor<'a> {
    owner: egui::Id,
    selection: &'a mut RuleSelection,
    ordered: &'a [u64],
    staged: Option<&'a DragPayload>,
    dbc: &'a [DbcSlot],
    actions: &'a mut Vec<Action>,
}

impl GroupEditor<'_> {
    fn group(&mut self, ui: &mut egui::Ui, group: &mut Group) {
        let key = group.key;
        ui.push_id(key, |ui| {
            let (_, payload) = components::drop_zone::<DragPayload, _>(ui, |ui| {
                ui.set_min_width(ui.available_width());
                self.header(ui, group);
                if let Some(error) = FilterGroups::group_error(group, self.dbc) {
                    components::status(ui, StatusKind::Warning, &error);
                }
                if let Some(payload) = self.staged {
                    let count = match payload {
                        DragPayload::Add(targets) | DragPayload::Explorer { targets, .. } => {
                            targets.len()
                        }
                        DragPayload::Measurement { .. }
                        | DragPayload::Move { .. }
                        | DragPayload::Bindings(_) => 0,
                    };
                    if toolbar_labeled(
                        ui,
                        ToolbarIcon::Add,
                        &format!("Add selection ({count})"),
                        &[],
                        None,
                        "Add selected source objects",
                        "Add selected messages or signals to this group",
                        None,
                        true,
                    )
                    .clicked()
                    {
                        self.actions.push(Action::Drop(key, payload.clone()));
                    }
                } else if group.rules.is_empty() {
                    ui.weak("Drop a frame or signal here")
                        .on_hover_text("Drag from Trace, Inspector or Signal Explorer.");
                }
                if !group.rules.is_empty() {
                    egui::CollapsingHeader::new(format!("Rules ({})", group.rules.len()))
                        .id_salt("rules")
                        .default_open(true)
                        .show(ui, |ui| {
                            for rule in &mut group.rules {
                                self.rule(ui, rule);
                            }
                        });
                }
            });
            if let Some(payload) = payload {
                self.actions.push(Action::Drop(key, (*payload).clone()));
            }
        });
    }

    fn header(&mut self, ui: &mut egui::Ui, group: &mut Group) {
        let key = group.key;
        ui.horizontal_wrapped(|ui| {
            let state = if group.enabled { "On" } else { "Off" };
            components::checkbox(ui, &mut group.enabled, state)
                .accessible_name(format!("Enable {}", group.name))
                .on_hover_text("Enable this group without changing its rules");
            let mut name = group.name.clone();
            let response = ui
                .add(
                    egui::TextEdit::singleline(&mut name)
                        .char_limit(MAX_NAME)
                        .desired_width(116.0),
                )
                .accessible_name("Filter group name")
                .on_hover_text("Rename group");
            if response.changed() && !name.trim().is_empty() {
                group.name = name;
            }
            components::menu(ui, "…", |ui| {
                if ui
                    .add(icon_button(ToolbarIcon::Copy, "Duplicate (disabled)"))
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
                    .clicked()
                {
                    self.actions.push(Action::Drop(
                        key,
                        DragPayload::Move {
                            owner: self.owner,
                            rules: self.selection.selected.iter().copied().collect(),
                        },
                    ));
                    ui.close();
                }
                if ui
                    .add(icon_button(ToolbarIcon::Delete, "Delete group"))
                    .clicked()
                {
                    self.actions.push(Action::RemoveGroup(key));
                    ui.close();
                }
            })
            .response
            .accessible_name("Filter group actions")
            .on_hover_text("Duplicate, move rules or delete");
        });
    }

    fn rule(&mut self, ui: &mut egui::Ui, rule: &mut Rule) {
        ui.push_id(rule.key, |ui| {
            ui.horizontal_wrapped(|ui| {
                let label = rule.target.label();
                let response = ui
                    .add(
                        egui::Button::selectable(
                            self.selection.selected.contains(&rule.key),
                            &label,
                        )
                        .truncate()
                        .sense(egui::Sense::click_and_drag()),
                    )
                    .on_hover_text(format!("{label}\nCtrl / Shift to select. Drag to move."));
                if response.clicked() {
                    self.selection
                        .click(rule.key, self.ordered, ui.input(|input| input.modifiers));
                }
                if response.drag_started() {
                    let rules = if self.selection.selected.contains(&rule.key) {
                        self.selection.selected.iter().copied().collect()
                    } else {
                        vec![rule.key]
                    };
                    response.dnd_set_drag_payload(DragPayload::Move {
                        owner: self.owner,
                        rules,
                    });
                }
                if toolbar_icon(
                    ui,
                    ToolbarIcon::Close,
                    "Remove rule",
                    "Remove this rule",
                    None,
                    true,
                )
                .clicked()
                {
                    self.actions.push(Action::RemoveRules(vec![rule.key]));
                }
            });
            if rule.target.is_signal() {
                ui.add(
                    egui::TextEdit::singleline(&mut rule.condition)
                        .char_limit(crate::trace_signal_filter::SIGNAL_FILTER_MAX - 2)
                        .hint_text("Any value"),
                )
                .accessible_name("Signal value condition")
                .on_hover_text(
                    "Examples: > 100, 10..20, = \"Drive\". Leave blank for signal presence.",
                );
            }
        });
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
    let selection = &mut state.selection;
    let group_list = &groups.groups;
    let ordered: Vec<_> = [FilterKind::Pass, FilterKind::Stop]
        .into_iter()
        .flat_map(|kind| group_list.iter().filter(move |group| group.kind == kind))
        .flat_map(|group| &group.rules)
        .map(|rule| rule.key)
        .collect();
    selection.selected.retain(|key| ordered.contains(key));
    let staged = ui
        .ctx()
        .data(|data| data.get_temp::<DragPayload>(stage_id()));
    let mut actions = Vec::new();
    if !selection.selected.is_empty()
        && toolbar_labeled(
            ui,
            ToolbarIcon::Close,
            "Remove",
            &[],
            None,
            "Remove selected rules",
            "Remove selected rules from their groups",
            None,
            true,
        )
        .clicked()
    {
        actions.push(Action::RemoveRules(
            selection.selected.iter().copied().collect(),
        ));
    }
    if let Err(error) = groups.compile(dbc) {
        components::status(ui, StatusKind::Error, &format!("No rows pass: {error}"))
            .on_hover_text("Fix the binding, disable the group or switch on Bypass.");
    }
    if let Some(notice) = &selection.notice {
        components::status(ui, StatusKind::Warning, notice);
    }
    let mut editor = GroupEditor {
        owner,
        selection,
        ordered: &ordered,
        staged: staged.as_ref(),
        dbc,
        actions: &mut actions,
    };
    let mut section = |ui: &mut egui::Ui, kind: FilterKind| {
        ui.push_id(kind.label(), |ui| {
            let (summary, help) = match kind {
                FilterKind::Pass => (
                    "Show matches",
                    "Show frames matching any enabled Pass rule. Empty groups have no effect.",
                ),
                FilterKind::Stop => (
                    "Hide matches",
                    "Hide matching frames even when a Pass rule matches.",
                ),
            };
            ui.horizontal_wrapped(|ui| {
                if toolbar_labeled(
                    ui,
                    ToolbarIcon::Add,
                    kind.label(),
                    &[],
                    None,
                    &format!("Add {} filter", kind.label()),
                    &format!("Add a {} group. {help}", kind.label()),
                    None,
                    true,
                )
                .clicked()
                {
                    editor.actions.push(Action::AddGroup(kind));
                }
                ui.weak(summary).on_hover_text(help);
            });
            for group in groups.groups.iter_mut().filter(|group| group.kind == kind) {
                editor.group(ui, group);
            }
        });
    };
    if ui.available_width() >= 560.0 {
        ui.columns(2, |columns| {
            section(&mut columns[0], FilterKind::Pass);
            section(&mut columns[1], FilterKind::Stop);
        });
    } else {
        section(ui, FilterKind::Pass);
        ui.separator();
        section(ui, FilterKind::Stop);
    }
    for action in actions {
        let result = match action {
            Action::AddGroup(kind) => groups.add_group(kind).map(|_| ()),
            Action::RemoveGroup(key) => {
                groups.remove_group(key);
                Ok(())
            }
            Action::Duplicate(key) => groups.duplicate_group(key),
            Action::RemoveRules(keys) => {
                groups.remove_rules(&keys);
                Ok(())
            }
            Action::Drop(destination, DragPayload::Add(targets)) => {
                groups.add_targets(destination, &targets)
            }
            Action::Drop(
                destination,
                DragPayload::Explorer {
                    targets,
                    generation,
                    revision,
                },
            ) if (generation, revision) == explorer_scope => {
                groups.add_targets(destination, &targets)
            }
            Action::Drop(_, DragPayload::Explorer { .. }) => {
                Err("Selection is stale; select the source objects again")
            }
            Action::Drop(
                destination,
                DragPayload::Move {
                    owner: source,
                    rules,
                },
            ) if source == owner => groups.move_rules(destination, &rules),
            Action::Drop(_, DragPayload::Measurement { .. } | DragPayload::Bindings(_)) => {
                Err("Measurement bindings are not Trace filters")
            }
            Action::Drop(_, DragPayload::Move { .. }) => Err("Move rules within the same Trace"),
        };
        selection.notice = result.err().map(str::to_owned);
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
        groups.add_group(FilterKind::Stop).unwrap();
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
