//! egui adapter for named Trace filters. Drag payloads carry typed targets or
//! stable rule IDs; filter state is modified only after a successful drop.

use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicU64, Ordering},
};

use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
use eframe::egui;

use crate::{
    dbc_library::DbcSlot,
    trace_filter_groups::{FilterGroups, FilterKind, Target, MAX_NAME, MAX_RULES},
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
    Move {
        owner: egui::Id,
        rules: Vec<u64>,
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
        DragPayload::Move { .. } => 0,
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

pub(crate) struct FilterUiState {
    instance: u64,
    selection: RuleSelection,
}

impl Default for FilterUiState {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            instance: NEXT.fetch_add(1, Ordering::Relaxed),
            selection: RuleSelection::default(),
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
    let starter = groups.is_starter();
    let title = if starter {
        "Pass / Stop filters (0) · Pass filter disabled".to_owned()
    } else {
        format!("Pass / Stop filters ({})", groups.active_count())
    };
    egui::CollapsingHeader::new(title)
        .id_salt(owner)
        .default_open(!groups.groups.is_empty() && !starter)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if components::button(ui, ButtonKind::Secondary, "+ Pass filter", true).clicked() {
                    actions.push(Action::AddGroup(FilterKind::Pass));
                }
                if components::button(ui, ButtonKind::Secondary, "+ Stop filter", true).clicked() {
                    actions.push(Action::AddGroup(FilterKind::Stop));
                }
                components::checkbox(ui, &mut groups.bypass, "Bypass all Pass / Stop filters");
                if components::button(ui, ButtonKind::Secondary, "Remove selected", !selection.selected.is_empty()).clicked() {
                    actions.push(Action::RemoveRules(selection.selected.iter().copied().collect()));
                }
            });
            ui.weak("View only · OR across enabled Pass groups; Stop wins. Ctrl/Shift selects multiple rules.");
            if let Err(error) = groups.compile(dbc) {
                components::status(ui, StatusKind::Error, &format!("Filter unresolved: {error}. Disable the group or correct its binding; no rows pass."));
            }
            if let Some(notice) = &selection.notice {
                components::status(ui, StatusKind::Warning, notice);
            }
            egui::ScrollArea::vertical()
                .id_salt(owner.with("scroll"))
                .max_height(250.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for kind in [FilterKind::Pass, FilterKind::Stop] {
                        ui.strong(format!("{} filters", kind.label()));
                        for group in groups.groups.iter_mut().filter(|group| group.kind == kind) {
                            ui.push_id(group.key, |ui| {
                                let key = group.key;
                                ui.group(|ui| {
                                    if let Some(error) = FilterGroups::group_error(group, dbc) {
                                        components::status(ui, StatusKind::Warning, &error);
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        components::checkbox(ui, &mut group.enabled, "Enabled");
                                        let mut name = group.name.clone();
                                        let name_response = ui.add(
                                            egui::TextEdit::singleline(&mut name)
                                                .char_limit(MAX_NAME)
                                                .desired_width(140.0),
                                        ).accessible_name("Filter group name");
                                        if name_response.changed() && !name.trim().is_empty() {
                                            group.name = name;
                                        }
                                        ui.label(format!("{} rules", group.rules.len()));
                                        components::menu(ui, "Actions", |ui| {
                                            if ui.button("Duplicate (disabled)").clicked() {
                                                actions.push(Action::Duplicate(key));
                                                ui.close();
                                            }
                                            if ui.button("Delete group").clicked() {
                                                actions.push(Action::RemoveGroup(key));
                                                ui.close();
                                            }
                                            if ui.add_enabled(staged.is_some(), egui::Button::new("Add selected source objects")).clicked() {
                                                if let Some(payload) = &staged {
                                                    actions.push(Action::Drop(key, payload.clone()));
                                                }
                                                ui.close();
                                            }
                                            if ui.add_enabled(!selection.selected.is_empty(), egui::Button::new("Move selected rules here")).clicked() {
                                                actions.push(Action::Drop(key, DragPayload::Move {
                                                    owner,
                                                    rules: selection.selected.iter().copied().collect(),
                                                }));
                                                ui.close();
                                            }
                                        });
                                    });
                                    let (_, payload) = components::drop_zone::<DragPayload, _>(ui, |ui| {
                                        ui.label("Drop signals, messages or selected rules here");
                                    });
                                    if let Some(payload) = payload {
                                        actions.push(Action::Drop(key, (*payload).clone()));
                                    }
                                    egui::CollapsingHeader::new("Rules")
                                        .id_salt("rules")
                                        .default_open(true)
                                        .show(ui, |ui| {
                                            for rule in &mut group.rules {
                                                ui.push_id(rule.key, |ui| {
                                                    ui.horizontal_wrapped(|ui| {
                                                        let response = ui.add(
                                                            egui::Button::selectable(
                                                                selection.selected.contains(&rule.key),
                                                                rule.target.label(),
                                                            ).sense(egui::Sense::click_and_drag()),
                                                        );
                                                        if response.clicked() {
                                                            selection.click(rule.key, &ordered, ui.input(|input| input.modifiers));
                                                        }
                                                        if response.drag_started() {
                                                            let rules = if selection.selected.contains(&rule.key) {
                                                                selection.selected.iter().copied().collect()
                                                            } else {
                                                                vec![rule.key]
                                                            };
                                                            response.dnd_set_drag_payload(DragPayload::Move { owner, rules });
                                                        }
                                                        if ui.small_button("Remove").clicked() {
                                                            actions.push(Action::RemoveRules(vec![rule.key]));
                                                        }
                                                    });
                                                    if rule.target.is_signal() {
                                                        ui.add(
                                                            egui::TextEdit::singleline(&mut rule.condition)
                                                                .char_limit(crate::trace_signal_filter::SIGNAL_FILTER_MAX - 2)
                                                                .hint_text("Presence; or > 100, 10..20, = \"Drive\""),
                                                        ).accessible_name("Signal value condition");
                                                    }
                                                });
                                            }
                                        });
                                });
                            });
                        }
                    }
                });
        });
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
            Action::Drop(_, DragPayload::Move { .. }) => Err("Move rules within the same Trace"),
        };
        selection.notice = result.err().map(str::to_owned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
