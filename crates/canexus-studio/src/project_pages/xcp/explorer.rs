//! Native Explorer and explicit resolution workflow. All view state is local.
use super::{
    components, design_system, egui,
    resolution::{Binding, Evidence},
    symbol_index::{Access, Candidate, Page, View},
    Ordering, ProjectUi, Runtime, Selection, StatusKind, Tab, XcpView, MAX_SELECTIONS, PAGE_SIZE,
};
use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Widget(usize, Selection),
    Shared(Binding),
}
impl Target {
    fn path(&self) -> String {
        match self {
            Self::Widget(_, s) => s.label(),
            Self::Shared(b) => b.path.clone(),
        }
    }
    fn evidence(&self) -> Evidence {
        match self {
            Self::Widget(_, s) => Evidence {
                path: s.label(),
                unit: Some(s.unit.clone()),
                expected: s.expected.clone(),
                ..Default::default()
            },
            Self::Shared(b) => b.evidence.clone(),
        }
    }
    fn owner(&self) -> String {
        match self {
            Self::Widget(i, _) => format!("Current widget · measurement {}", i + 1),
            Self::Shared(b) => format!(
                "{} · {}",
                if b.alias {
                    "Shared alias"
                } else {
                    "Single binding"
                },
                b.file
            ),
        }
    }
}

#[derive(Default, Debug)]
pub(super) struct Explorer {
    pub view: View,
    target: Option<Target>,
    preview: Option<usize>,
    pub(super) marked: BTreeSet<usize>,
    focus: Option<usize>,
    array_focus: Option<usize>,
    array_indices: Vec<String>,
    scroll_target: Option<usize>,
    notice: Option<String>,
    browse_offset: usize,
    pending: Option<f64>,
    show_all: bool,
    /// Text of the add action: plot destination or measurement draft.
    add_label: String,
}

/// Collapse state of the Symbol Explorer inside the XCP widget
/// (REQ-XCP-UX-003, widget-local part). It is runtime state only: it never
/// changes the project file, subscriptions, ECU state or the measurement
/// draft, and it survives an artifact change so search, filters, selection
/// and tree expansion are only hidden while collapsed, never reset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Rail {
    collapsed: bool,
    pinned: bool,
}

impl Default for Rail {
    fn default() -> Self {
        Self {
            collapsed: false,
            pinned: true,
        }
    }
}

/// Keyboard toggle while the pointer is over the XCP widget.
pub(super) const RAIL_SHORTCUT: egui::KeyboardShortcut = egui::KeyboardShortcut::new(
    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
    egui::Key::E,
);

impl Rail {
    pub fn collapsed(self) -> bool {
        self.collapsed
    }

    #[cfg(test)]
    pub fn pinned(self) -> bool {
        self.pinned
    }

    /// Expand or collapse; expanding restores the hidden explorer as is.
    pub fn toggle(&mut self) {
        self.collapsed = !self.collapsed;
    }

    /// Pinning keeps the explorer open; unpinning enables auto-hide.
    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
        if pinned {
            self.collapsed = false;
        }
    }

    /// A click inside the widget but outside the explorer auto-hides an
    /// unpinned, expanded explorer. Returns whether it collapsed.
    pub fn click_outside(&mut self) -> bool {
        if self.pinned || self.collapsed {
            return false;
        }
        self.collapsed = true;
        true
    }

    /// Labeled narrow rail with expand and pin controls; the caller stops
    /// drawing the explorer body while collapsed.
    pub fn controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let shortcut = ui.ctx().format_shortcut(&RAIL_SHORTCUT);
            let (label, hint) = if self.collapsed {
                ("› Symbol Explorer", "Expand the Symbol Explorer")
            } else {
                ("⌄ Symbol Explorer", "Collapse the Symbol Explorer")
            };
            if ui
                .button(label)
                .on_hover_text(format!(
                    "{hint} ({shortcut}); search, filters and selection are kept and the measurement draft is unchanged"
                ))
                .clicked()
            {
                self.toggle();
            }
            let mut pinned = self.pinned;
            let text = if pinned { "Pinned" } else { "Auto-hide" };
            if ui
                .toggle_value(&mut pinned, text)
                .on_hover_text(
                    "Pinned keeps the explorer open; Auto-hide collapses it after a click elsewhere in this widget",
                )
                .changed()
            {
                self.set_pinned(pinned);
            }
        });
    }
}
impl Explorer {
    pub fn reset_results(&mut self) {
        *self = Self::default();
    }
    /// Discard generation-local row identities, keeping query and display options.
    pub fn release_rows(&mut self) {
        self.view.expanded.clear();
        self.view.collapsed.clear();
        self.view.favorites.clear();
        self.view.only_favorites = false;
        self.view.reveal = None;
        self.clear_target();
        self.marked.clear();
        self.focus = None;
        self.array_focus = None;
        self.array_indices.clear();
        self.scroll_target = None;
        self.browse_offset = 0;
        self.pending = None;
    }

    pub fn accept(&mut self, page: &Page) {
        self.scroll_target = page.request.view.reveal;
        if !page.candidates.iter().any(|c| Some(c.id) == self.focus)
            && !self
                .focus
                .is_some_and(|id| page.filtered_tree.binary_search(&id).is_ok())
        {
            self.focus = page.candidates.first().map(|c| c.id);
        }
        self.view.ecu.clone_from(&page.request.view.ecu);
        if page.request.filter.is_empty() && self.view.suggest.is_none() {
            self.browse_offset = page.request.offset
        }
        self.preview = None;
    }
    fn clear_target(&mut self) {
        self.target = None;
        self.view.suggest = None;
        self.preview = None;
    }
    /// Background reference check, shown inside the Symbol Explorer: compares
    /// saved bindings with the inspected ELF and drives the replacement search.
    /// Returns `true` when the search must restart for a new repair target.
    fn reference_check(&mut self, ui: &mut egui::Ui, page: &Page, selected: &[Selection]) -> bool {
        let index = &page.index;
        let mut count = 0;
        let mut issues = Vec::new();
        for (i, s) in selected.iter().enumerate() {
            let status = index.validate(s);
            count += usize::from(status.is_ok());
            if status.is_err() || self.show_all {
                issues.push((Target::Widget(i, s.clone()), status.err()))
            }
        }
        let mut total = selected.len();
        let impact = self.view.ecu.as_ref().and_then(|ecu| index.impact.get(ecu));
        if let Some(impact) = impact {
            total += impact.all.len();
            count += impact.all.len() - impact.unresolved.len();
        }
        let shared = impact
            .map(|i| {
                if self.show_all {
                    i.all.as_slice()
                } else {
                    i.unresolved.as_slice()
                }
            })
            .unwrap_or_default();
        if total == 0 {
            // Nothing saved refers to this ELF yet: the check stays silent.
            return false;
        }
        let review = total - count;
        let mut changed = false;
        if review == 0 && !self.show_all && self.target.is_none() {
            // Nothing to repair: one quiet line, details on demand.
            ui.horizontal_wrapped(|ui| {
                components::status(
                    ui,
                    StatusKind::Success,
                    &format!("Reference check · all {total} compatible with this ELF"),
                )
                .on_hover_text("Saved measurements, aliases, profiles and datasets are checked against the inspected ELF automatically.");
                ui.checkbox(&mut self.show_all, "List all");
            });
            return false;
        }
        let title = if review == 0 {
            format!("Reference check · all {total} compatible with this ELF")
        } else {
            format!("Reference check · {review} of {total} to repair")
        };
        pane(ui, &title, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.small("Saved measurements, aliases, profiles and datasets are checked against the inspected ELF automatically.");
                ui.checkbox(&mut self.show_all, "Include compatible");
            });
            if review > 0 && self.target.is_none() {
                ui.small("Select a reference to search for possible replacements.");
            }
            egui::ScrollArea::vertical()
                .id_salt("symbol-uses")
                .max_height(130.0)
                .show_rows(
                    ui,
                    ui.spacing().interact_size.y,
                    issues.len() + shared.len(),
                    |ui, range| {
                        for i in range {
                            let item;
                            let (target, problem) = if let Some(local) = issues.get(i) {
                                local
                            } else {
                                let (id, problem) = &shared[i - issues.len()];
                                item = (
                                    Target::Shared(index.owners.bindings[*id].clone()),
                                    problem.clone(),
                                );
                                &item
                            };
                            let path = target.path();
                            let label = format!(
                                "{} · {} · {}",
                                path,
                                problem.as_deref().unwrap_or("Compatible"),
                                target.owner()
                            );
                            let selected = self.target.as_ref().is_some_and(|t| t == target);
                            if ui
                                .add(
                                    egui::Button::selectable(
                                        selected,
                                        egui::RichText::new(&label).monospace(),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&label)
                                .clicked()
                            {
                                self.target = Some(target.clone());
                                self.view.suggest = Some(target.evidence());
                                self.view.tree = Some(false);
                                self.view.reveal = None;
                                self.preview = None;
                                self.notice = None;
                                changed = true;
                            }
                        }
                    },
                );
            if let Some(target) = &self.target {
                ui.strong(format!("Affected uses · {}", target.owner()));
                if let Target::Shared(b) = target {
                    if b.alias {
                        ui.label(format!("{} · alias {} → {}", b.ecu, b.key, b.path));
                    }
                    if !b.uses.is_empty() {
                        ui.label(format!("{} dependent uses", b.uses.len()));
                        egui::ScrollArea::vertical()
                            .id_salt("symbol-dependents")
                            .max_height(90.0)
                            .show_rows(
                                ui,
                                ui.text_style_height(&egui::TextStyle::Small),
                                b.uses.len(),
                                |ui, range| {
                                    for i in range {
                                        ui.small(format!("Revalidate · {}", b.uses[i].file));
                                    }
                                },
                            );
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Possible replacements");
                    if ui
                        .add(icon_button(ToolbarIcon::Pin, "Keep unresolved"))
                        .clicked()
                    {
                        self.clear_target();
                        changed = true;
                    }
                });
                ui.small("Similarity is not semantic proof. Check the type, unit and compilation unit before rebinding.");
            }
        });
        changed
    }
}

fn highlighted(ui: &egui::Ui, row: &Candidate, leaf: &str, tree: bool) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let palette = design_system::theme_for(ui.visuals());
    let plain = egui::TextFormat {
        font_id: egui::TextStyle::Monospace.resolve(ui.style()),
        color: ui.visuals().text_color(),
        ..Default::default()
    };
    let matched = egui::TextFormat {
        background: palette.primary_container,
        color: palette.on_primary_container,
        underline: egui::Stroke::new(1.0, palette.primary),
        ..plain.clone()
    };
    // Display the leaf first without changing the byte coordinates of matches.
    let append = |job: &mut egui::text::LayoutJob, from: usize, to: usize| {
        let mut start = from;
        for span in &row.hit.spans {
            let left = span.start.max(from);
            let right = span.end.min(to);
            if left >= right {
                continue;
            }
            job.append(&row.name[start..left], 0., plain.clone());
            job.append(&row.name[left..right], 0., matched.clone());
            start = right;
        }
        job.append(&row.name[start..to], 0., plain.clone());
    };
    if let Some(prefix) = row
        .name
        .strip_suffix(leaf)
        .filter(|s| s.ends_with('.') || s.ends_with("::"))
    {
        append(&mut job, prefix.len(), row.name.len());
        if !tree {
            job.append(" · ", 0., plain.clone());
            append(&mut job, 0, prefix.trim_end_matches(['.', ':']).len());
        }
    } else {
        append(&mut job, 0, row.name.len());
    }
    job
}

fn chosen(page: &Page, id: usize) -> Result<Selection, String> {
    let row = &page.rows[id];
    row.facts.as_ref().map_err(Clone::clone)?;
    let mut s = row.selection.clone().ok_or("Unavailable selector")?;
    s.ecu = page.request.view.ecu.clone();
    if !page.index.owners.ecus.is_empty() && s.ecu.is_none() {
        return Err("Select the logical ECU first".into());
    }
    s.expected = Some(page.index.validate(&s)?);
    Ok(s)
}

impl XcpView {
    /// The measurement list: symbols added for DAQ, shared with DAQ
    /// Configuration and the plots on this page. Shown as its own section so
    /// added symbols stay visible next to the search results.
    fn measurement_list(&mut self, ui: &mut egui::Ui) {
        let mut remove = None;
        let title = format!(
            "Measurement list ({}/{MAX_SELECTIONS})",
            self.selected.len()
        );
        pane(ui, &title, |ui| {
            if self.selected.is_empty() {
                ui.label("No signals yet. Tick search results and choose Add to measurement.");
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("xcp-measurement-list")
                .max_height(180.)
                .show(ui, |ui| {
                    egui::Grid::new("xcp-measurement-list-grid")
                        .num_columns(4)
                        .spacing([18., 4.])
                        .striped(true)
                        .show(ui, |ui| {
                            for heading in ["Measurement", "ECU", "Source file", ""] {
                                components::table_header(ui, heading);
                            }
                            ui.end_row();
                            for (index, selection) in self.selected.iter().enumerate() {
                                let file = selection
                                    .unit
                                    .rsplit(['/', '\\'])
                                    .next()
                                    .unwrap_or(&selection.unit);
                                ui.label(selection.label());
                                ui.label(selection.ecu.as_deref().unwrap_or("Unassigned"));
                                ui.label(file).on_hover_text(&selection.unit);
                                ui.push_id(index, |ui| {
                                    if ui
                                        .small_button("Remove")
                                        .on_hover_text("Remove from the measurement list")
                                        .clicked()
                                    {
                                        remove = Some(index);
                                    }
                                });
                                ui.end_row();
                            }
                        });
                });
            ui.small("Next: connect and start DAQ in the XCP Session Manager.");
        });
        if let Some(index) = remove {
            self.selected.remove(index);
        }
    }

    /// Plot bindings of result rows: the row's ECU, or the context ECU.
    fn plot_bindings(
        &self,
        page: &Page,
        ids: &[usize],
        project: &ProjectUi,
    ) -> Result<Vec<crate::plot::SignalBinding>, String> {
        let opened = project.open_project().ok_or("No project is open.")?;
        let artifact = self.artifact.as_deref().ok_or("Choose the ECU first.")?;
        let target = self
            .effective_context()
            .target_for_new_binding()
            .map(str::to_owned);
        ids.iter()
            .take(MAX_SELECTIONS)
            .map(|&id| {
                let mut selection = chosen(page, id)?;
                if selection.ecu.is_none() {
                    selection.ecu.clone_from(&target);
                }
                super::plot_binding(opened, artifact, &selection)
            })
            .collect()
    }

    /// Queues result rows for the chosen plot or value display.
    fn add_to_plot(
        &self,
        page: &Page,
        ids: &[usize],
        destination: Option<crate::Panel>,
        project: &ProjectUi,
    ) -> Result<String, String> {
        let (panel, title) = super::GRAPHICS
            .with_borrow(|targets| {
                targets
                    .iter()
                    .find(|(panel, ..)| Some(*panel) == destination)
                    .or(targets.first())
                    .map(|(panel, title, _)| (*panel, title.clone()))
            })
            .ok_or("Add a plot or value display to a page first.")?;
        let bindings = self.plot_bindings(page, ids, project)?;
        let count = bindings.len();
        super::GRAPHICS_ADD.with_borrow_mut(|queue| queue.push((panel, bindings)));
        Ok(format!("Added {count} to {title}"))
    }

    fn add_symbols(
        &mut self,
        page: &Page,
        ids: impl IntoIterator<Item = usize>,
    ) -> Result<(), String> {
        let mut next = self.selected.clone();
        // New bindings take the unambiguous context ECU once; later context
        // changes never rewrite them (REQ-XCP-UX-002).
        let target = self
            .effective_context()
            .target_for_new_binding()
            .map(str::to_owned);
        for (position, id) in ids.into_iter().enumerate() {
            if position >= MAX_SELECTIONS {
                return Err("Select at most 32 symbols".into());
            }
            let mut s = chosen(page, id)?;
            if s.ecu.is_none() {
                s.ecu.clone_from(&target);
            }
            if !next
                .iter()
                .any(|old| old.key() == s.key() && old.ecu == s.ecu)
            {
                next.push(s)
            }
        }
        let old = std::mem::replace(&mut self.selected, next);
        if !self.valid() {
            self.selected = old;
            return Err(format!(
                "Selection exceeds the widget configuration or {MAX_SELECTIONS}-measurement limit"
            ));
        }
        Ok(())
    }

    fn preview_change(
        &mut self,
        ui: &mut egui::Ui,
        project: &mut ProjectUi,
        page: &Page,
        explorer: &mut Explorer,
    ) -> Result<bool, String> {
        let (Some(target), Some(id)) = (&explorer.target, explorer.preview) else {
            return Ok(false);
        };
        let row = &page.rows[id];
        ui.group(|ui| {
            ui.strong("File diff preview");
            ui.label(target.owner());
            if let Target::Shared(b) = target {
                ui.label(format!("ECU · {}   Key · {}", b.ecu, b.key));
            }
            if let Some(selection) = &row.selection {
                ui.label(format!(
                    "{} · {} · {}",
                    selection.unit,
                    row.ty,
                    page.index
                        .owners
                        .fields(explorer.view.ecu.as_deref(), &row.name)
                        .unit
                ));
            }
            ui.monospace(format!("− {}\n+ {}", target.path(), row.name));
            ui.small("Staged changes are published only by Save Project.");
        });
        if ui
            .add(icon_button(ToolbarIcon::Close, "Cancel preview"))
            .clicked()
        {
            explorer.preview = None;
            return Ok(false);
        }
        let selection = chosen(page, id)?;
        match target {
            Target::Widget(i, before) => {
                if self.selected.get(*i) != Some(before) {
                    return Err("Binding changed. Inspect again.".into());
                }
                if before.ecu.is_some() && before.ecu != selection.ecu {
                    return Err("Cannot change ECU while resolving a binding".into());
                }
                before.compatible(row.facts.as_ref().map_err(Clone::clone)?)?;
                if !ui
                    .add(icon_button(
                        ToolbarIcon::Connect,
                        "Rebind this measurement only",
                    ))
                    .clicked()
                {
                    return Ok(false);
                }
                self.selected[*i] = selection;
                if !self.valid() {
                    self.selected[*i] = before.clone();
                    return Err("Duplicate binding or configuration limit".into());
                }
            }
            Target::Shared(b) => {
                if Some(&b.ecu) != selection.ecu.as_ref() {
                    return Err("Different ECU".into());
                }
                b.compatible(&page.index, row)?;
                if !ui
                    .button(if b.alias {
                        "Stage shared alias update"
                    } else {
                        "Stage this binding only"
                    })
                    .clicked()
                {
                    return Ok(false);
                }
                let table = b.proposed(project, &page.index, row)?;
                project.stage_symbol_edit(b.owner.clone(), table)?;
            }
        }
        explorer.clear_target();
        Ok(true)
    }

    pub(super) fn browser(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut Runtime,
        project: &mut ProjectUi,
        current: bool,
    ) {
        let now = ui.input(|i| i.time);
        let mut go = None;
        if current
            && ui.is_enabled()
            && state.page.is_none()
            && state.job.is_none()
            && state.message.is_none()
            && state.explorer.pending.is_none()
        {
            go = Some(0);
        }
        let explorer = &mut state.explorer;
        if let Some(message) = &state.message {
            components::status(ui, StatusKind::Warning, message);
        }
        if let Some(scanned) = state
            .job
            .as_ref()
            .map(|j| j.progress.scanned.load(Ordering::Relaxed))
        {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(if state.page.is_some() {
                    "Searching symbols".to_owned()
                } else {
                    format!("Inspecting ELF · {} entries", scanned)
                });
                if ui
                    .add(icon_button(ToolbarIcon::Close, "Cancel indexing"))
                    .clicked()
                {
                    state.job = None;
                    state.message = Some("Inspection cancelled".into());
                }
            });
        }
        if state.tab == Tab::Setup {
            state.rail.controls(ui);
            if state.rail.collapsed() {
                return;
            }
        }
        if let Some(page) = &state.page {
            if state.tab == Tab::Symbols && explorer.reference_check(ui, page, &self.selected) {
                state.search.clear();
                go = Some(0)
            }
            if state.tab != Tab::Symbols && explorer.target.is_some() {
                explorer.clear_target();
                go = Some(0)
            }
        }
        let was_empty = state.search.is_empty();
        let colors = design_system::theme_for(ui.visuals());
        let changed = egui::Frame::new()
            .fill(colors.surface_container_high)
            .inner_margin(6)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(18.), egui::Sense::hover());
                    crate::toolbar_icons::paint_icon(
                        ui.painter(),
                        crate::toolbar_icons::ToolbarIcon::Search,
                        rect.center(),
                        1.,
                        egui::Stroke::new(1.5, colors.on_surface),
                    );
                    design_system::symbol_search::bar(
                        ui,
                        &mut state.search,
                        &mut explorer.view.options,
                    )
                })
                .inner
            })
            .inner;
        if changed {
            if was_empty != state.search.is_empty() {
                explorer.view.tree = None;
                explorer.view.collapsed.clear()
            }
            explorer.view.reveal = None;
            explorer.preview = None;
            explorer.marked.clear();
            state.job = None;
            go = None;
            explorer.pending = Some(now + 0.045);
        }
        if let Some(at) = explorer.pending {
            if now >= at {
                go = Some(if state.search.is_empty() {
                    explorer.browse_offset
                } else {
                    0
                });
            } else {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs_f64(at - now));
            }
        }
        ui.horizontal_wrapped(|ui| {
            if components::button(
                ui,
                components::ButtonKind::Primary,
                "Inspect ELF",
                current && state.job.is_none(),
            )
            .clicked()
            {
                go = Some(0)
            }
            let tree = explorer.view.tree(&state.search);
            for (on, label) in [(false, "List"), (true, "Tree")] {
                if ui.selectable_label(tree == on, label).clicked() {
                    explorer.view.tree = Some(on);
                    explorer.view.reveal = None;
                    go = Some(0)
                }
            }
            if ui
                .checkbox(&mut explorer.view.only_favorites, "Favorites")
                .changed()
            {
                go = Some(0)
            }
            egui::ComboBox::from_id_salt("symbol-access")
                .selected_text(format!("Access · {:?}", explorer.view.access))
                .show_ui(ui, |ui| {
                    for (value, label) in [
                        (Access::All, "All"),
                        (Access::Static, "Static location"),
                        (Access::Scalar, "DAQ scalar candidate"),
                        (Access::Mutable, "Non-const scalar candidate"),
                    ] {
                        if ui
                            .selectable_value(&mut explorer.view.access, value, label)
                            .changed()
                        {
                            go = Some(0)
                        }
                    }
                })
                .response
                .on_hover_text("Offline layout evidence only. No ECU access or write permission.");
            if let Some(page) = &state.page {
                for ecu in &page.index.owners.ecus {
                    if ui
                        .selectable_label(
                            explorer.view.ecu.as_ref() == Some(ecu),
                            format!("ECU · {ecu}"),
                        )
                        .clicked()
                    {
                        explorer.view.ecu = Some(ecu.clone());
                        explorer.clear_target();
                        explorer.marked.clear();
                        go = Some(0);
                    }
                }
            }
        });
        if let Some(message) = &explorer.notice {
            ui.label(message);
        }
        if let Some(page) = &state.page {
            let applied = go.is_none()
                && state.job.is_none()
                && explorer.pending.is_none()
                && page.request.filter == state.search
                && page.request.view == explorer.view;
            let index = &page.index;
            // Index facts and identity notes are on demand; only problems
            // that change what the search can prove stay visible.
            let identity = index.build_identity_error.map(|error| match &page.epk {
                Some(epk) => (
                    StatusKind::Info,
                    format!(
                        "No usable GNU build ID ({error:?}) · ECU identity via EPK {} @ 0x{:08X} ({} bytes).",
                        epk.name,
                        epk.address,
                        epk.bytes.len()
                    ),
                ),
                None => (
                    StatusKind::Warning,
                    format!(
                        "No usable GNU build ID ({error:?}) · configure an EPK address or confirm an unverified measurement."
                    ),
                ),
            });
            if let Some((StatusKind::Warning, text)) = &identity {
                components::status(ui, StatusKind::Warning, text);
            }
            if let Some(warning) = &index.a2l_warning {
                components::status(ui, StatusKind::Warning, warning);
            }
            ui.horizontal_wrapped(|ui| {
                if !index.complete {
                    components::status(ui, StatusKind::Warning, "Incomplete hierarchy")
                        .on_hover_text("Unsupported layouts are omitted. Exact selected symbols are checked independently.");
                }
                egui::CollapsingHeader::new(
                    egui::RichText::new(format!(
                        "ELF details · {} entries",
                        index.scanned
                    ))
                    .small(),
                )
                .id_salt("xcp-elf-details")
                .default_open(false)
                .show(ui, |ui| {
                    ui.small(format!(
                        "{} templates · {} logical entries · {} · generation {} · build {}",
                        index.templates,
                        index.scanned,
                        if index.disk_cached {
                            "SSD cache"
                        } else {
                            "Built index"
                        },
                        state.elf_generation,
                        page.build_id
                            .as_deref()
                            .map_or_else(|| "Unavailable".into(), crate::diagnostics::hex)
                    ));
                    if let Some((kind, text)) = &identity {
                        components::status(ui, *kind, text);
                    }
                });
            });
            if applied && explorer.preview.is_some() {
                match self.preview_change(ui, project, page, explorer) {
                    Ok(true) => {
                        state.page = None;
                        explorer.reset_results();
                        explorer.notice =
                            Some("Draft updated. Use Save Project to publish.".into());
                        go = Some(0);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        components::status(ui, StatusKind::Warning, &e);
                    }
                }
            } else if applied {
                let offset = page.request.offset;
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(offset > 0, icon_button(ToolbarIcon::Older, "Previous"))
                        .clicked()
                    {
                        go = Some(offset.saturating_sub(PAGE_SIZE));
                    }
                    ui.label(format!(
                        "{}–{} of {}",
                        (offset + 1).min(page.total),
                        offset + page.candidates.len(),
                        page.total
                    ))
                    .on_hover_text("Arrays use [*] definitions. Choose array indices to select a concrete element.");
                    if ui
                        .add_enabled(
                            offset + PAGE_SIZE < page.total,
                            icon_button(ToolbarIcon::Newer, "Next"),
                        )
                        .clicked()
                    {
                        go = Some(offset + PAGE_SIZE);
                    }
                    let plots = state.tab == Tab::Symbols;
                    if !explorer.marked.is_empty()
                        && ui
                            .button(if plots {
                                format!("Add {} to plot", explorer.marked.len())
                            } else {
                                format!("Add {} to measurement", explorer.marked.len())
                            })
                            .clicked()
                    {
                        let ids: Vec<_> = explorer.marked.iter().copied().collect();
                        let result = if plots {
                            self.add_to_plot(page, &ids, state.destination, project)
                        } else {
                            self.add_symbols(page, ids)
                                .map(|()| "Added to the measurement list".into())
                        };
                        match result {
                            Ok(notice) => {
                                explorer.marked.clear();
                                explorer.notice = Some(notice);
                            }
                            Err(e) => explorer.notice = Some(e),
                        }
                    }
                });
                if state.tab == Tab::Symbols {
                    explorer.add_label =
                        destination_controls(ui, &mut state.destination).unwrap_or_default();
                } else {
                    explorer.add_label = "Add to Measurement".into();
                }
                if page.total == 0 {
                    ui.label(if index.complete {
                        "No matches. Check the search mode and filters."
                    } else {
                        "No matches in the discoverable hierarchy. Check the qualified path and array indices."
                    });
                }
                if state.tab == Tab::Setup {
                    self.measurement_list(ui);
                }
                let mut actions = Actions::default();
                explorer.panels(ui, page, state.tab, &mut actions);
                if actions.refresh {
                    go = Some(offset);
                }
                if let Some(id) = actions.add {
                    let result = if state.tab == Tab::Symbols {
                        self.add_to_plot(page, &[id], state.destination, project)
                    } else {
                        self.add_symbols(page, [id])
                            .map(|()| "Added to the measurement list".into())
                    };
                    explorer.notice = Some(result.unwrap_or_else(|e| e));
                }
                if let Some(id) = actions.drag {
                    match self.plot_bindings(page, &[id], project) {
                        Ok(bindings) => egui::DragAndDrop::set_payload(
                            ui.ctx(),
                            crate::trace_filter_ui::DragPayload::Bindings(bindings),
                        ),
                        Err(e) => explorer.notice = Some(e),
                    }
                }
                if let Some(path) = actions.choose {
                    state.search = path;
                    explorer.view.options.mode = canexus_signal_engine::SearchMode::Literal;
                    explorer.view.tree = Some(false);
                    explorer.view.only_favorites = false;
                    explorer.marked.clear();
                    explorer.focus = None;
                    go = Some(0);
                }
                if let Some(id) = actions.reveal {
                    state.search.clear();
                    explorer.view.tree = Some(true);
                    explorer.view.only_favorites = false;
                    explorer.view.access = Access::All;
                    explorer.view.expanded.extend(index.ancestors(id));
                    explorer.view.reveal = Some(id);
                    explorer.focus = None;
                    go = Some(0)
                } else if go.is_some() {
                    explorer.view.reveal = None;
                }
            }
        }
        if let Some(offset) = go {
            explorer.pending = None;
            state.job = None;
            self.start(state, project, ui.ctx(), offset);
        }
    }
}

#[derive(Default)]
struct Actions {
    add: Option<usize>,
    /// A result row started a drag (to a plot or value display).
    drag: Option<usize>,
    reveal: Option<usize>,
    choose: Option<String>,
    refresh: bool,
}

/// Destination of added signals; returns the add action's text, or None
/// when the project has no plot or value display.
fn destination_controls(
    ui: &mut egui::Ui,
    destination: &mut Option<crate::Panel>,
) -> Option<String> {
    super::GRAPHICS.with_borrow(|targets| {
        if targets.is_empty() {
            ui.weak("Add a plot or value display to a page to show signals.");
            return None;
        }
        if !targets.iter().any(|(panel, ..)| Some(*panel) == *destination) {
            *destination = targets.first().map(|(panel, ..)| *panel);
        }
        let current = targets
            .iter()
            .find(|(panel, ..)| Some(*panel) == *destination)
            .map(|(_, title, _)| title.clone())
            .unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            ui.label("Add to").on_hover_text(
                "Signals added here or dragged onto a plot are measured automatically while the measurement runs.",
            );
            egui::ComboBox::from_id_salt("xcp-plot-destination")
                .selected_text(&current)
                .show_ui(ui, |ui| {
                    for (panel, title, numeric) in targets {
                        let kind = if *numeric { "values" } else { "plot" };
                        ui.selectable_value(destination, Some(*panel), format!("{title} · {kind}"));
                    }
                });
        });
        Some(format!("Add to {current}"))
    })
}

fn pane(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    let t = design_system::theme_for(ui.visuals());
    egui::Frame::new()
        .stroke(egui::Stroke::new(1., t.outline_variant))
        .fill(t.surface_container_low)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Frame::new()
                .inner_margin(7)
                .fill(t.surface_container_high)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.strong(title);
                });
            egui::Frame::new().inner_margin(7).show(ui, body);
        });
}

impl Explorer {
    fn panels(&mut self, ui: &mut egui::Ui, page: &Page, tab: Tab, actions: &mut Actions) {
        let tree = self.view.tree(&page.request.filter);
        let side_tree = !tree && !page.filtered_tree.is_empty() && ui.available_width() >= 940.;
        let height = if tab == Tab::Setup { 235. } else { 420. };
        let list = |this: &mut Self, ui: &mut egui::Ui, actions: &mut Actions| {
            let title = if tree {
                "Symbol tree"
            } else if this.target.is_some() {
                "Possible replacements"
            } else {
                "Search results"
            };
            pane(ui, title, |ui| {
                ui.horizontal(|ui| {
                    ui.allocate_ui(egui::vec2(ui.available_width() * 0.66, 18.), |ui| {
                        ui.set_min_width(ui.available_width());
                        components::table_header(ui, "Symbol / path");
                    });
                    components::table_header(ui, "Type · unit");
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt(("symbol-results", tree, page.request.offset))
                    .max_height(height)
                    .show(ui, |ui| {
                        for c in &page.candidates {
                            ui.push_id(c.id, |ui| this.result_row(ui, page, c, tree, actions));
                        }
                    });
            });
        };
        if ui.available_width() < 620. {
            list(self, ui, actions);
            self.inspector(ui, page, actions);
            return;
        }
        let count = if side_tree { 3 } else { 2 };
        ui.columns(count, |columns| {
            list(self, &mut columns[0], actions);
            if side_tree {
                pane(&mut columns[1], "Filtered tree", |ui| {
                    ui.small(format!(
                        "{} nodes on this page including parents",
                        page.filtered_tree.len()
                    ));
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("symbol-outline")
                        .max_height(height)
                        .show_rows(
                            ui,
                            ui.spacing().interact_size.y,
                            page.filtered_tree.len(),
                            |ui, range| {
                                for &id in &page.filtered_tree[range] {
                                    let row = &page.rows[id];
                                    ui.horizontal(|ui| {
                                        self.expander(ui, page, id, actions);
                                        let label =
                                            if row.depth == 0 { &row.name } else { &row.leaf };
                                        if ui
                                            .add(
                                                egui::Button::selectable(
                                                    self.focus == Some(id),
                                                    egui::RichText::new(label).monospace(),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(&row.name)
                                            .clicked()
                                        {
                                            self.focus = Some(id);
                                        }
                                    });
                                }
                            },
                        );
                });
            }
            self.inspector(&mut columns[count - 1], page, actions);
        });
    }

    fn expander(&mut self, ui: &mut egui::Ui, page: &Page, id: usize, actions: &mut Actions) {
        let row = &page.rows[id];
        ui.add_space((row.depth as f32 * 15.).min(ui.available_width() * 0.4));
        if !row.expandable {
            ui.add_space(19.);
            return;
        }
        let filtered = !page.request.filter.is_empty()
            || self.view.only_favorites
            || self.view.access != Access::All;
        let open = if filtered {
            !self.view.collapsed.contains(&id)
        } else {
            self.view.expanded.contains(&id)
        };
        if ui
            .small_button(if open { "−" } else { "+" })
            .accessible_name(format!("Toggle {}", row.name))
            .clicked()
        {
            let set = if filtered {
                &mut self.view.collapsed
            } else {
                &mut self.view.expanded
            };
            if !set.remove(&id) {
                set.insert(id);
            }
            actions.refresh = true;
        }
    }

    fn result_row(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        c: &Candidate,
        tree: bool,
        actions: &mut Actions,
    ) {
        let id = c.id;
        let row = &page.rows[id];
        let extra = page.index.owners.fields(self.view.ecu.as_deref(), &c.name);
        ui.horizontal(|ui| {
            let width = ui.available_width() * 0.66;
            ui.allocate_ui_with_layout(
                egui::vec2(width, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(width);
                    if tree {
                        self.expander(ui, page, id, actions);
                    }
                    if self.target.is_none() && c.facts.is_ok() {
                        let mut marked = self.marked.contains(&id);
                        if ui
                            .checkbox(&mut marked, "")
                            .accessible_name(format!("Select {}", c.name))
                            .changed()
                        {
                            if marked {
                                self.marked.insert(id);
                            } else {
                                self.marked.remove(&id);
                            }
                        }
                    }
                    let response = ui
                        .add(
                            egui::Button::selectable(
                                self.focus == Some(id),
                                highlighted(ui, c, &row.leaf, tree && row.depth > 0),
                            )
                            .truncate()
                            .sense(egui::Sense::click_and_drag()),
                        )
                        .on_hover_text(format!(
                            "{}\n{} · {}\n{}",
                            row.name, row.ty, row.address, c.hit.evidence
                        ));
                    if response.clicked() {
                        self.focus = Some(id);
                    }
                    if response.drag_started() && c.facts.is_ok() {
                        actions.drag = Some(id);
                    }
                    if self.scroll_target == Some(id) {
                        response.scroll_to_me(None);
                        self.scroll_target = None;
                        self.focus = Some(id);
                    }
                    response.context_menu(|ui| {
                        if ui
                            .add(icon_button(ToolbarIcon::Copy, "Copy qualified path"))
                            .clicked()
                        {
                            ui.ctx().copy_text(c.name.clone());
                            ui.close();
                        }
                        if ui
                            .add_enabled(
                                !row.address.is_empty(),
                                icon_button(ToolbarIcon::Copy, "Copy ELF address"),
                            )
                            .clicked()
                        {
                            ui.ctx().copy_text(row.address.clone());
                            ui.close();
                        }
                        if ui
                            .add(icon_button(ToolbarIcon::Tree, "Reveal in Tree"))
                            .clicked()
                        {
                            actions.reveal = Some(id);
                            ui.close();
                        }
                        if ui
                            .add_enabled(
                                c.facts.is_ok(),
                                icon_button(ToolbarIcon::Add, &self.add_label),
                            )
                            .clicked()
                        {
                            actions.add = Some(id);
                            ui.close();
                        }
                    });
                },
            );
            let ty = if extra.unit.is_empty() {
                row.ty.clone()
            } else {
                format!("{} · {}", row.ty, extra.unit)
            };
            ui.add(egui::Label::new(ty).truncate())
                .on_hover_text(match &c.facts {
                    Ok(f) => format!("{} B · {}", f.bytes, f.representation),
                    Err(e) => e.clone(),
                });
        });
        ui.separator();
    }

    fn inspector(&mut self, ui: &mut egui::Ui, page: &Page, actions: &mut Actions) {
        let Some(id) = self.focus else {
            pane(ui, "Selection / availability", |ui| {
                ui.label("Select a symbol to inspect its type and available actions.");
            });
            return;
        };
        let row = &page.rows[id];
        let extra = page
            .index
            .owners
            .fields(self.view.ecu.as_deref(), &row.name);
        pane(ui, "Symbol actions", |ui| {
            let resolving = self.target.is_some();
            if row.concrete_path.is_some() {
                let dimensions = page.index.array_dimensions(id);
                if self.array_focus != Some(id) || self.array_indices.len() != dimensions.len() {
                    self.array_focus = Some(id);
                    self.array_indices = vec![String::new(); dimensions.len()];
                }
                for (dimension, (input, &length)) in
                    self.array_indices.iter_mut().zip(&dimensions).enumerate()
                {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("Index {} (0–{})", dimension + 1, length - 1));
                        ui.add(
                            egui::TextEdit::singleline(input)
                                .desired_width(90.0)
                                .char_limit(20),
                        );
                    });
                }
                let indices: Option<Vec<u64>> = self
                    .array_indices
                    .iter()
                    .zip(&dimensions)
                    .map(|(input, &length)| {
                        input.parse::<u64>().ok().filter(|&value| value < length)
                    })
                    .collect();
                let path = indices
                    .filter(|_| !dimensions.is_empty())
                    .and_then(|indices| page.index.instantiate_path(id, &indices));
                if ui
                    .add_enabled(path.is_some(), egui::Button::new("Resolve array element"))
                    .clicked()
                {
                    actions.choose = path;
                }
                ui.small(
                    "A wildcard definition is not a measurement. Resolve explicit indices first.",
                );
            }
            if components::button(
                ui,
                components::ButtonKind::Primary,
                if resolving {
                    "Preview change"
                } else {
                    &self.add_label
                },
                row.facts.is_ok(),
            )
            .clicked()
            {
                if resolving {
                    self.preview = Some(id);
                } else {
                    actions.add = Some(id);
                }
            }
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add(icon_button(ToolbarIcon::Tree, "Reveal in Tree"))
                    .clicked()
                {
                    actions.reveal = Some(id);
                }
                let favorite = self.view.favorites.contains(&id);
                if ui
                    .add_enabled_ui(row.concrete_path.is_none(), |ui| {
                        ui.selectable_label(
                            favorite,
                            if favorite {
                                "Remove favorite"
                            } else {
                                "Add favorite"
                            },
                        )
                    })
                    .inner
                    .clicked()
                {
                    if favorite {
                        self.view.favorites.remove(&id);
                    } else {
                        self.view.favorites.insert(id);
                    }
                    actions.refresh = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add(icon_button(ToolbarIcon::Copy, "Copy path"))
                    .clicked()
                {
                    ui.ctx().copy_text(row.name.clone());
                }
                if ui
                    .add_enabled(
                        !row.address.is_empty(),
                        icon_button(ToolbarIcon::Copy, "Copy address"),
                    )
                    .clicked()
                {
                    ui.ctx().copy_text(row.address.clone());
                }
            });
        });
        ui.add_space(5.);
        pane(ui, "Selection / availability", |ui| {
            ui.spacing_mut().item_spacing.y = 2.;
            ui.monospace(&row.name);
            ui.separator();
            let fact = |ui: &mut egui::Ui, key: &str, value: &str| {
                if !value.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.add_sized(
                            [85., 18.],
                            egui::Label::new(egui::RichText::new(key).weak())
                                .halign(egui::Align::Min),
                        );
                        ui.label(value);
                    });
                }
            };
            fact(ui, "ECU", self.view.ecu.as_deref().unwrap_or("Unassigned"));
            fact(ui, "Type", &row.ty);
            fact(ui, "Unit", &extra.unit);
            if let Some(s) = &row.selection {
                fact(ui, "Source", &s.unit);
            }
            fact(ui, "ELF address", &row.address);
            fact(ui, "Aliases", &extra.aliases.join(", "));
            match &row.facts {
                Ok(f) => {
                    fact(
                        ui,
                        "Layout",
                        &format!("{} B · {}", f.bytes, f.representation),
                    );
                    fact(
                        ui,
                        "Access",
                        if f.read_only {
                            "Read-only scalar"
                        } else {
                            "Static scalar"
                        },
                    );
                }
                Err(e) => {
                    ui.small(e);
                }
            }
            if !extra.description.is_empty() {
                ui.separator();
                ui.label(&extra.description);
            }
        });
    }
}

#[cfg(test)]
mod rail_tests {
    use super::Rail;

    #[test]
    fn pinned_rail_ignores_outside_clicks_and_toggles_explicitly() {
        let mut rail = Rail::default();
        assert!(rail.pinned() && !rail.collapsed());
        assert!(!rail.click_outside());
        rail.toggle();
        assert!(rail.collapsed());
        rail.toggle();
        assert!(!rail.collapsed());
    }

    #[test]
    fn unpinned_rail_auto_hides_once_and_pinning_reopens() {
        let mut rail = Rail::default();
        rail.set_pinned(false);
        assert!(!rail.collapsed(), "unpinning alone does not hide");
        assert!(rail.click_outside());
        assert!(rail.collapsed());
        assert!(!rail.click_outside(), "already collapsed");
        rail.set_pinned(true);
        assert!(!rail.collapsed(), "pin restores the explorer");
    }
}
