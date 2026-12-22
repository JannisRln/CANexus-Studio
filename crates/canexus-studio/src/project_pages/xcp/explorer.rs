//! Native Explorer and explicit resolution workflow. All view state is local.
use super::{
    components, design_system, egui,
    resolution::{Binding, Evidence},
    signal_list::{self, Measured},
    symbol_index::{Access, Candidate, Page, View},
    Ordering, ProjectUi, Runtime, Selection, StatusKind, Tab, XcpView, MAX_SELECTIONS, PAGE_SIZE,
};
use crate::toolbar_icons::{icon_button, ToolbarIcon};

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
    focus: Option<usize>,
    array_focus: Option<usize>,
    array_indices: Vec<String>,
    scroll_target: Option<usize>,
    notice: Option<String>,
    browse_offset: usize,
    pending: Option<f64>,
    show_all: bool,
    /// Text of the add action, naming the destination widget.
    add_label: String,
    /// Shows the measured signals instead of the variable browser.
    pub(super) measured: bool,
    /// Compatible references of the last check, shown in the footer.
    compatible: Option<usize>,
    /// Top of the scrolled content and the visible height, so the list
    /// uses the widget's full height.
    pub(super) viewport: (f32, f32),
    /// Height of the details below a narrow list, as last drawn.
    details_height: f32,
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
        *self = Self {
            measured: self.measured,
            viewport: self.viewport,
            ..Self::default()
        };
    }
    /// The same firmware is read again because project definitions changed
    /// (for example after Save Project): row numbers stay valid, so expanded
    /// and selected rows are kept.
    pub fn refresh(&mut self, page: Option<&Page>) {
        if let Some(page) = page {
            // Description-only entries follow the definitions.
            self.view
                .favorites
                .retain(|&id| !page.index.is_description(id));
            self.focus = self.focus.filter(|&id| !page.index.is_description(id));
        }
        self.clear_target();
        self.view.reveal = None;
        self.scroll_target = None;
        self.pending = None;
    }
    /// Discard generation-local row identities, keeping query and display options.
    pub fn release_rows(&mut self) {
        self.view.expanded.clear();
        self.view.collapsed.clear();
        self.view.favorites.clear();
        self.view.only_favorites = false;
        self.view.reveal = None;
        self.clear_target();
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
        self.compatible = None;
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
            // Nothing to repair: one quiet footer line, details on demand.
            self.compatible = Some(total);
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
    ) -> Result<(), String> {
        let panel = super::GRAPHICS
            .with_borrow(|targets| {
                targets
                    .iter()
                    .map(|(panel, ..)| *panel)
                    .find(|panel| Some(*panel) == destination)
            })
            .ok_or("Add a plot or value display to this page first.")?;
        let bindings = self.plot_bindings(page, ids, project)?;
        super::GRAPHICS_ADD.with_borrow_mut(|queue| queue.push((panel, bindings)));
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
        let ecu = self
            .effective_context()
            .target_for_new_binding()
            .map(str::to_owned);
        let explorer = &mut state.explorer;
        if ecu.is_some() && explorer.view.ecu != ecu {
            // The ECU chosen above also owns the results: two ECUs can share
            // one firmware file.
            let known = state.page.as_ref().is_none_or(|page| {
                ecu.as_ref()
                    .is_some_and(|e| page.index.owners.ecus.contains(e))
            });
            if known {
                explorer.view.ecu.clone_from(&ecu);
                explorer.clear_target();
                go = Some(0);
            }
        }
        let mut measuring = Measuring::new(project, ecu.as_deref(), None);
        let mut reload = false;
        ui.horizontal_wrapped(|ui| {
            if ecu.is_some() {
                for (on, label) in [
                    (false, "Browse".to_owned()),
                    (true, format!("Measured ({})", measuring.signals.len())),
                ] {
                    if components::page_tab(ui, explorer.measured == on, &label)
                        .on_hover_text(if on {
                            "Signals of this ECU in plots and value displays, with their rates"
                        } else {
                            "Find variables of the firmware and choose what to measure"
                        })
                        .clicked()
                    {
                        explorer.measured = on;
                    }
                }
            } else {
                explorer.measured = false;
            }
            components::icon_menu(ui, ToolbarIcon::More, "Options", |ui| {
                if ui
                    .add_enabled(
                        current && state.job.is_none(),
                        icon_button(ToolbarIcon::Refresh, "Reload symbols"),
                    )
                    .clicked()
                {
                    reload = true;
                    ui.close();
                }
                if let Some(ecu) = &ecu {
                    signal_list::setup_button(ui, ecu);
                }
                ui.checkbox(&mut explorer.show_all, "List all saved references")
                    .on_hover_text("Saved measurements, aliases, profiles and datasets are checked against the firmware automatically; problems are always listed.");
                if let Some(page) = &state.page {
                    ui.separator();
                    elf_details(ui, page, state.elf_generation);
                }
            });
        });
        if reload {
            go = Some(0);
        }
        if let Some(message) = &explorer.notice {
            let mut close = false;
            ui.horizontal(|ui| {
                close = ui
                    .add(egui::Button::new("×").frame_when_inactive(false))
                    .accessible_name("Dismiss message")
                    .clicked();
                ui.label(message);
            });
            if close {
                explorer.notice = None;
            }
        }
        if explorer.measured {
            if let Some(ecu) = &ecu {
                if let Some(problem) = signal_list::show(ui, project, ecu) {
                    explorer.notice = Some(problem);
                }
            }
            if let Some(offset) = go {
                explorer.pending = None;
                state.job = None;
                self.start(state, project, ui.ctx(), offset);
            }
            return;
        }
        if let Some(message) = &state.message {
            components::status(ui, StatusKind::Warning, message);
            if current
                && state.job.is_none()
                && components::button(ui, components::ButtonKind::Primary, "Load symbols", true)
                    .clicked()
            {
                go = Some(0);
            }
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
                    format!("Reading firmware symbols · {scanned} entries")
                });
                if ui
                    .add(icon_button(ToolbarIcon::Close, "Cancel indexing"))
                    .clicked()
                {
                    state.job = None;
                    state.message = Some("Reading symbols was cancelled.".into());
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
            if explorer.reference_check(ui, page, &self.selected) {
                state.search.clear();
                go = Some(0)
            }
        }
        let was_empty = state.search.is_empty();
        let changed =
            design_system::symbol_search::bar(ui, &mut state.search, &mut explorer.view.options);
        if changed {
            if was_empty != state.search.is_empty() {
                explorer.view.tree = None;
                explorer.view.collapsed.clear()
            }
            explorer.view.reveal = None;
            explorer.preview = None;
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
            let tree = explorer.view.tree(&state.search);
            for (on, label) in [(true, "Tree"), (false, "List")] {
                if ui.selectable_label(tree == on, label).clicked() && tree != on {
                    explorer.view.tree = Some(on);
                    explorer.view.reveal = None;
                    go = Some(0)
                }
            }
            egui::ComboBox::from_id_salt("symbol-access")
                .selected_text(access_label(explorer.view.access))
                .show_ui(ui, |ui| {
                    for value in [
                        Access::All,
                        Access::Static,
                        Access::Scalar,
                        Access::Mutable,
                    ] {
                        if ui
                            .selectable_value(&mut explorer.view.access, value, access_label(value))
                            .changed()
                        {
                            go = Some(0)
                        }
                    }
                })
                .response
                .on_hover_text("Which variables are listed, from the firmware's debug information. No ECU access or write permission.");
            if ui
                .checkbox(&mut explorer.view.only_favorites, "Favorites")
                .changed()
            {
                go = Some(0)
            }
            if ui
                .checkbox(&mut explorer.view.locals, "Function locals")
                .on_hover_text("Also list function variables on the stack or in registers. They have no fixed address and cannot be measured. Static function variables are always listed.")
                .changed()
            {
                explorer.view.reveal = None;
                go = Some(0)
            }
            if let Some(page) = state.page.as_ref().filter(|_| ecu.is_none()) {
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
                        go = Some(0);
                    }
                }
            }
        });
        if let Some(page) = &state.page {
            let applied = go.is_none()
                && state.job.is_none()
                && explorer.pending.is_none()
                && page.request.filter == state.search
                && page.request.view == explorer.view;
            let index = &page.index;
            // Only problems that change what the search can prove stay
            // visible; index facts are in the options menu.
            if let Some((StatusKind::Warning, text)) = identity_note(page) {
                components::status(ui, StatusKind::Warning, &text);
            }
            if let Some(warning) = &index.a2l_warning {
                components::status(ui, StatusKind::Warning, warning);
            }
            if !index.complete {
                components::status(ui, StatusKind::Warning, "Incomplete hierarchy")
                    .on_hover_text("Unsupported layouts are omitted. Exact selected symbols are checked independently.");
            }
            if applied && explorer.preview.is_some() {
                match self.preview_change(ui, project, page, explorer) {
                    Ok(true) => {
                        state.page = None;
                        explorer.refresh(None);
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
                explorer.add_label = destination_controls(ui, &mut state.destination)
                    .unwrap_or("Show in plot".into());
                measuring.destination = state.destination;
                if page.hidden_locals > 0 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(if page.hidden_locals == 1 {
                            "1 match is a hidden function local.".to_owned()
                        } else {
                            format!("{} matches are hidden function locals.", page.hidden_locals)
                        });
                        if ui.button("Show function locals").clicked() {
                            explorer.view.locals = true;
                            go = Some(0);
                        }
                    });
                } else if page.total == 0 {
                    ui.label(if index.complete {
                        "No matches. Check the search mode and filters."
                    } else {
                        "No matches in the discoverable hierarchy. Check the qualified path and array indices."
                    });
                }
                let mut actions = Actions::default();
                explorer.panels(ui, page, &measuring, &mut actions);
                if actions.refresh {
                    go = Some(offset);
                }
                if let Some(to) = actions.page {
                    go = Some(to);
                }
                if let Some(id) = actions.add {
                    match self.add_to_plot(page, &[id], state.destination, project) {
                        // The tick and the rate show the result.
                        Ok(()) => {
                            explorer.notice = None;
                            ui.ctx().request_repaint();
                        }
                        Err(e) => explorer.notice = Some(e),
                    }
                }
                if let Some(key) = actions.remove {
                    if let Some(panel) = state.destination {
                        signal_list::remove(panel, &key);
                        ui.ctx().request_repaint();
                    }
                }
                if let Some((path, event)) = actions.rate {
                    if let Some(ecu) = &ecu {
                        explorer.notice =
                            signal_list::stage_rate(project, ecu, &[path], event).err();
                    }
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
                    explorer.focus = None;
                    go = Some(0);
                }
                if let Some(id) = actions.reveal {
                    state.search.clear();
                    explorer.view.tree = Some(true);
                    explorer.view.only_favorites = false;
                    explorer.view.access = Access::All;
                    explorer.view.locals |= index.is_local(id);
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
    /// Show a variable in the destination widget.
    add: Option<usize>,
    /// Take a signal out of the destination widget.
    remove: Option<canexus_core::measurement::xcp::XcpSignalKey>,
    /// Changed rate of a measured signal (`None`: the ECU's default).
    rate: Option<(String, Option<u16>)>,
    /// A result row started a drag (to a plot or value display).
    drag: Option<usize>,
    reveal: Option<usize>,
    choose: Option<String>,
    refresh: bool,
    /// Offset of another result page.
    page: Option<usize>,
}

/// What is measured on the ECU, for the rows of the browser.
struct Measuring {
    ecu: Option<String>,
    signals: Vec<Measured>,
    /// Rates including unsaved changes.
    daq: canexus_project::xcp_ecu::DaqSettings,
    destination: Option<crate::Panel>,
}

impl Measuring {
    fn new(project: &ProjectUi, ecu: Option<&str>, destination: Option<crate::Panel>) -> Self {
        Self {
            ecu: ecu.map(str::to_owned),
            signals: ecu.map(signal_list::of_ecu).unwrap_or_default(),
            daq: ecu
                .and_then(|ecu| signal_list::staged(project, ecu))
                .map(|definition| definition.daq)
                .unwrap_or_default(),
            destination,
        }
    }

    /// The measured signal of a variable, if any widget shows it.
    fn signal(&self, selection: &Selection) -> Option<&Measured> {
        if self.signals.is_empty() {
            return None;
        }
        let key = selection.key();
        self.signals
            .iter()
            .find(|signal| *signal.key.symbol() == key)
    }
}

fn access_label(access: Access) -> &'static str {
    match access {
        Access::All => "All symbols",
        Access::Static => "Static location",
        Access::Scalar => "Measurable",
        Access::Mutable => "Measurable, not const",
    }
}

/// How the ECU can be identified with this firmware.
fn identity_note(page: &Page) -> Option<(StatusKind, String)> {
    let error = page.index.build_identity_error?;
    Some(match &page.epk {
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
    })
}

/// Facts about the firmware index, on demand in the options menu.
fn elf_details(ui: &mut egui::Ui, page: &Page, generation: u64) {
    let index = &page.index;
    ui.small(format!(
        "{} entries · {} templates · {}",
        index.scanned,
        index.templates,
        if index.disk_cached {
            "from the local cache"
        } else {
            "read from the ELF"
        },
    ));
    ui.small(format!(
        "Generation {generation} · build ID {}",
        page.build_id
            .as_deref()
            .map_or_else(|| "unavailable".into(), crate::diagnostics::hex)
    ));
    if let Some((StatusKind::Info, text)) = identity_note(page) {
        ui.small(text);
    }
}

/// Destination of ticked signals; returns the add action's text, or None
/// when the project has no plot or value display.
fn destination_controls(
    ui: &mut egui::Ui,
    destination: &mut Option<crate::Panel>,
) -> Option<String> {
    super::GRAPHICS.with_borrow(|targets| {
        if targets.is_empty() {
            *destination = None;
            components::status(
                ui,
                StatusKind::Info,
                "Add a plot or value display to this page to measure variables.",
            );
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
            ui.label("Show ticked in").on_hover_text(
                "Ticked variables appear in this widget and are measured while the measurement runs. You can also drag a variable onto any plot or value display.",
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
        Some(format!("Show in {current}"))
    })
}

/// A framed block; an empty title draws no header.
fn pane(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    let t = design_system::theme_for(ui.visuals());
    egui::Frame::new()
        .stroke(egui::Stroke::new(1., t.outline_variant))
        .fill(t.surface_container_low)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if !title.is_empty() {
                egui::Frame::new()
                    .inner_margin(7)
                    .fill(t.surface_container_high)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.strong(title);
                    });
            }
            egui::Frame::new().inner_margin(7).show(ui, body);
        });
}

/// Widths of the name, type and rate columns. A narrow list drops the type
/// (0) for readable names; the hover text and the details still show it.
fn columns(ui: &egui::Ui) -> [f32; 3] {
    let gap = ui.spacing().item_spacing.x;
    let names = ui.available_width() - signal_list::RATE_WIDTH - gap;
    if names < 300.0 {
        return [names.max(80.0), 0.0, signal_list::RATE_WIDTH];
    }
    let ty = (names * 0.32).clamp(60.0, 170.0);
    [names - ty - gap, ty, signal_list::RATE_WIDTH]
}

impl Explorer {
    fn panels(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        measuring: &Measuring,
        actions: &mut Actions,
    ) {
        let tree = self.view.tree(&page.request.filter);
        let side_tree = !tree && !page.filtered_tree.is_empty() && ui.available_width() >= 940.;
        let narrow = ui.available_width() < 620.;
        // The list takes the height the widget has left.
        let (top, visible) = self.viewport;
        let details = if narrow {
            self.details_height.min(visible * 0.5)
        } else {
            0.0
        };
        let used = ui.cursor().top() - top;
        let height = (visible - used - details - 86.0).max(180.0);
        let list = |this: &mut Self, ui: &mut egui::Ui, actions: &mut Actions| {
            let title = if this.target.is_some() {
                "Possible replacements"
            } else {
                ""
            };
            pane(ui, title, |ui| {
                let row = ui.spacing().interact_size.y;
                ui.horizontal(|ui| {
                    let labels = ["Variable", "Type · unit", "Rate"];
                    for (width, label) in columns(ui).into_iter().zip(labels) {
                        if width == 0.0 {
                            continue;
                        }
                        signal_list::cell(ui, width, row, |ui| {
                            components::table_header(ui, label);
                        });
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt(("symbol-results", tree, page.request.offset))
                    .max_height(height)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        for (line, c) in page.candidates.iter().enumerate() {
                            if line % 2 == 0 {
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_size(
                                        ui.cursor().min,
                                        egui::vec2(ui.available_width(), row),
                                    ),
                                    0.0,
                                    ui.visuals().faint_bg_color,
                                );
                            }
                            ui.push_id(c.id, |ui| {
                                this.result_row(ui, page, c, tree, measuring, actions);
                            });
                        }
                    });
            });
            this.footer(ui, page, actions);
        };
        if narrow {
            list(self, ui, actions);
            // Array elements and repairs need the details to continue.
            let needed = self.target.is_some()
                || self
                    .focus
                    .is_some_and(|id| page.rows[id].concrete_path.is_some());
            let drawn = egui::CollapsingHeader::new("Details of the selected variable")
                .id_salt("symbol-details")
                .open(needed.then_some(true))
                .show(ui, |ui| self.inspector(ui, page, measuring, actions));
            let height = drawn.header_response.rect.height()
                + drawn.body_response.map_or(0.0, |body| body.rect.height());
            if (height - self.details_height).abs() > 1.0 {
                self.details_height = height;
                ui.ctx().request_repaint();
            }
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
            self.inspector(&mut columns[count - 1], page, measuring, actions);
        });
    }

    /// Result pages, only if there are several, and the reference check.
    fn footer(&mut self, ui: &mut egui::Ui, page: &Page, actions: &mut Actions) {
        let offset = page.request.offset;
        ui.horizontal_wrapped(|ui| {
            if page.total > PAGE_SIZE {
                if ui
                    .add_enabled(offset > 0, icon_button(ToolbarIcon::Older, "Previous"))
                    .clicked()
                {
                    actions.page = Some(offset.saturating_sub(PAGE_SIZE));
                }
                ui.label(format!(
                    "{}–{} of {}",
                    (offset + 1).min(page.total),
                    offset + page.candidates.len(),
                    page.total
                ));
                if ui
                    .add_enabled(
                        offset + PAGE_SIZE < page.total,
                        icon_button(ToolbarIcon::Newer, "Next"),
                    )
                    .clicked()
                {
                    actions.page = Some(offset + PAGE_SIZE);
                }
            }
            if let Some(total) = self.compatible {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "Reference check · all {total} compatible with this ELF"
                        ))
                        .small()
                        .weak(),
                    )
                    .truncate(),
                )
                .on_hover_text("Saved measurements, aliases, profiles and datasets are checked against the firmware automatically.");
            }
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
        measuring: &Measuring,
        actions: &mut Actions,
    ) {
        let id = c.id;
        let row = &page.rows[id];
        let extra = page.index.owners.fields(self.view.ecu.as_deref(), &c.name);
        let signal = c.selection.as_ref().and_then(|s| measuring.signal(s));
        let here = signal.is_some_and(|signal| signal.shown_in(measuring.destination));
        let measurable = self.target.is_none() && c.facts.is_ok();
        ui.horizontal(|ui| {
            let height = ui.spacing().interact_size.y;
            let [names, types, rates] = columns(ui);
            signal_list::cell(ui, names, height, |ui| {
                if tree {
                    self.expander(ui, page, id, actions);
                }
                if measurable {
                    let mut ticked = here;
                    let tick = ui
                        .add_enabled(
                            measuring.destination.is_some(),
                            egui::Checkbox::without_text(&mut ticked),
                        )
                        .accessible_name(format!("Measure {}", c.name))
                        .on_disabled_hover_text("Add a plot or value display to this page first.");
                    let tick = match signal {
                        Some(signal) => {
                            tick.on_hover_text(format!("Shown in {}", signal.places_label()))
                        }
                        None => tick.on_hover_text(&self.add_label),
                    };
                    if tick.changed() {
                        if ticked {
                            actions.add = Some(id);
                        } else {
                            actions.remove = signal.map(|signal| signal.key.clone());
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
                if response.double_clicked()
                    && measurable
                    && !here
                    && measuring.destination.is_some()
                {
                    actions.add = Some(id);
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
                        .add_enabled(
                            measurable && !here && measuring.destination.is_some(),
                            icon_button(ToolbarIcon::Add, &self.add_label),
                        )
                        .clicked()
                    {
                        actions.add = Some(id);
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
                });
            });
            if types > 0.0 {
                signal_list::cell(ui, types, height, |ui| {
                    let ty = if extra.unit.is_empty() {
                        row.ty.clone()
                    } else {
                        format!("{} · {}", row.ty, extra.unit)
                    };
                    ui.add(egui::Label::new(egui::RichText::new(ty).weak()).truncate())
                        .on_hover_text(match &c.facts {
                            Ok(f) => format!("{} B · {}", f.bytes, f.representation),
                            Err(e) => e.clone(),
                        });
                });
            }
            signal_list::cell(ui, rates, height, |ui| {
                if let (Some(signal), Some(ecu)) = (signal, &measuring.ecu) {
                    let path = signal.key.name();
                    if let Some(event) = signal_list::rate_menu(ui, ecu, path, &measuring.daq) {
                        actions.rate = Some((path.to_owned(), event));
                    }
                }
            });
        });
    }

    fn inspector(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        measuring: &Measuring,
        actions: &mut Actions,
    ) {
        let Some(id) = self.focus else {
            pane(ui, "Selection / availability", |ui| {
                ui.label("Select a symbol to inspect its type and available actions.");
            });
            return;
        };
        let row = &page.rows[id];
        let signal = row
            .selection
            .as_ref()
            .and_then(|selection| measuring.signal(selection));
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
                row.facts.is_ok()
                    && (resolving
                        || (measuring.destination.is_some()
                            && !signal.is_some_and(|s| s.shown_in(measuring.destination)))),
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
            if let Some(signal) = signal {
                let rate = measuring
                    .daq
                    .event_of(signal.key.name())
                    .map_or_else(|| "no rate set".into(), |e| measuring.daq.event_name(e));
                fact(ui, "Measured", &rate);
                fact(ui, "Shown in", &signal.places_label());
            }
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
