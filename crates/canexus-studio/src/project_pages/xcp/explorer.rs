//! Native Explorer and explicit resolution workflow. All view state is local.
use super::{
    components, design_system, egui,
    resolution::{Binding, Evidence},
    symbol_index::{Access, Candidate, Page, View},
    Ordering, ProjectUi, Runtime, Selection, StatusKind, Tab, XcpView, MAX_SELECTIONS, PAGE_SIZE,
};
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
    marked: BTreeSet<usize>,
    focus: Option<usize>,
    scroll_target: Option<usize>,
    notice: Option<String>,
    browse_offset: usize,
    pending: Option<f64>,
    collapsed: bool,
    show_all: bool,
}
impl Explorer {
    pub fn reset_results(&mut self) {
        *self = Self::default();
    }
    pub fn accept(&mut self, page: &Page) {
        self.scroll_target = page.request.view.reveal;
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
    fn manager(&mut self, ui: &mut egui::Ui, page: &Page, selected: &[Selection]) -> bool {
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
        ui.horizontal_wrapped(|ui| {
            ui.strong("Firmware impact");
            ui.label(format!("{count} compatible · {} to review", total - count));
            ui.checkbox(&mut self.show_all, "Include compatible");
        });
        if total == 0 {
            ui.small("No bindings for this ECU. Inspect a project with an alias, profile or dataset, or add a measurement.");
        }
        let mut changed = false;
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
                        if ui
                            .selectable_label(
                                self.target.as_ref().is_some_and(|t| t == target),
                                egui::RichText::new(label).monospace(),
                            )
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
                if ui.button("Keep unresolved").clicked() {
                    self.clear_target();
                    changed = true;
                }
            });
            ui.small("Similarity is not semantic proof. Check the type, unit and compilation unit before rebinding.");
        }
        changed
    }
}

fn highlighted(ui: &egui::Ui, row: &Candidate) -> egui::text::LayoutJob {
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
    let mut start = 0;
    for span in &row.hit.spans {
        job.append(&row.name[start..span.start], 0.0, plain.clone());
        job.append(&row.name[span.clone()], 0.0, matched.clone());
        start = span.end;
    }
    job.append(&row.name[start..], 0.0, plain);
    job
}

fn chosen(page: &Page, id: usize) -> Result<Selection, String> {
    let row = &page.index.rows[id];
    let mut s = row.selection.clone().ok_or("Unavailable selector")?;
    s.ecu = page.request.view.ecu.clone();
    if !page.index.owners.ecus.is_empty() && s.ecu.is_none() {
        return Err("Select the logical ECU first".into());
    }
    s.expected = Some(page.index.validate(&s)?);
    Ok(s)
}

impl XcpView {
    fn add_symbols(
        &mut self,
        page: &Page,
        ids: impl IntoIterator<Item = usize>,
    ) -> Result<(), String> {
        let mut next = self.selected.clone();
        for (position, id) in ids.into_iter().enumerate() {
            if position >= MAX_SELECTIONS {
                return Err("Select at most 32 symbols".into());
            }
            let s = chosen(page, id)?;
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
        let row = &page.index.rows[id];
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
        if ui.button("Cancel preview").clicked() {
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
                if !ui.button("Rebind this measurement only").clicked() {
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
                if ui.button("Cancel indexing").clicked() {
                    state.job = None;
                    state.message = Some("Inspection cancelled".into());
                }
            });
        }
        if state.tab == Tab::Setup {
            if ui
                .button(if explorer.collapsed {
                    "› Symbol Explorer"
                } else {
                    "⌄ Symbol Explorer"
                })
                .on_hover_text("Toggle Symbol Explorer without changing the measurement draft")
                .clicked()
            {
                explorer.collapsed = !explorer.collapsed
            }
            if explorer.collapsed {
                return;
            }
        }
        if state.tab == Tab::Resolution && state.page.is_none() {
            ui.label("Inspect the ELF to compare saved references and review replacements.");
            for saved in &self.selected {
                ui.monospace(format!("{} · {} · Unverified", saved.label(), saved.unit));
            }
        }
        if let Some(page) = &state.page {
            if state.tab == Tab::Resolution && explorer.manager(ui, page, &self.selected) {
                state.search.clear();
                go = Some(0)
            }
            if state.tab != Tab::Resolution && explorer.target.is_some() {
                explorer.clear_target();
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
            ui.small(format!(
                "{} indexed · generation {} · build {}",
                index.rows.len(),
                state.elf_generation,
                page.build_id
                    .as_deref()
                    .map_or_else(|| "Unavailable".into(), crate::diagnostics::hex)
            ));
            if let Some(warning) = &index.a2l_warning {
                components::status(ui, StatusKind::Warning, warning);
            }
            if !index.complete {
                components::status(
                    ui,
                    StatusKind::Warning,
                    "Incomplete catalog · traversal or layout limit. Some symbols are unavailable.",
                );
            }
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
                let tree = explorer.view.tree(&state.search);
                let offset = page.request.offset;
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(offset > 0, egui::Button::new("Previous"))
                        .clicked()
                    {
                        go = Some(offset.saturating_sub(PAGE_SIZE));
                    }
                    ui.label(format!(
                        "{}–{} of {}",
                        (offset + 1).min(page.total),
                        offset + page.candidates.len(),
                        page.total
                    ));
                    if ui
                        .add_enabled(offset + PAGE_SIZE < page.total, egui::Button::new("Next"))
                        .clicked()
                    {
                        go = Some(offset + PAGE_SIZE);
                    }
                    if !explorer.marked.is_empty()
                        && ui
                            .button(format!("Add {} to measurement", explorer.marked.len()))
                            .clicked()
                    {
                        match self.add_symbols(page, explorer.marked.iter().copied()) {
                            Ok(()) => {
                                explorer.marked.clear();
                                explorer.notice = Some("Added to measurement draft".into())
                            }
                            Err(e) => explorer.notice = Some(e),
                        }
                    }
                    if state.tab != Tab::Resolution && ui.button("Resolve bindings").clicked() {
                        state.tab = Tab::Resolution;
                    }
                });
                if page.total == 0 && index.complete {
                    ui.label("No matches. Check the search mode and filters.");
                }
                let filtered = !state.search.is_empty()
                    || explorer.view.only_favorites
                    || explorer.view.access != Access::All;
                let mut add = None;
                let mut reveal = None;
                egui::ScrollArea::both()
                    .id_salt(("symbol-results", tree, filtered, offset))
                    .max_height(if state.tab == Tab::Setup {
                        235.0
                    } else {
                        410.0
                    })
                    .show(ui, |ui| {
                        components::table(ui, "symbol-results-grid", true, |ui| {
                            for title in ["", "Symbol / path", "Type · unit", "Capability", ""] {
                                components::table_header(ui, title);
                            }
                            ui.end_row();
                            for c in &page.candidates {
                                let id = c.id;
                                let row = &index.rows[id];
                                let extra =
                                    index.owners.fields(explorer.view.ecu.as_deref(), &c.name);
                                ui.push_id(id, |ui| {
                                    let favorite = explorer.view.favorites.contains(&id);
                                    if ui
                                        .selectable_label(favorite, "Fav")
                                        .accessible_name("Toggle favorite")
                                        .clicked()
                                    {
                                        if favorite {
                                            explorer.view.favorites.remove(&id);
                                        } else {
                                            explorer.view.favorites.insert(id);
                                        }
                                        go = Some(if explorer.view.only_favorites {
                                            0
                                        } else {
                                            offset
                                        });
                                    }
                                });
                                ui.horizontal(|ui| {
                                    if tree {
                                        ui.add_space(row.depth.min(12) as f32 * 12.0);
                                        if row.expandable {
                                            let open = if filtered {
                                                !explorer.view.collapsed.contains(&id)
                                            } else {
                                                explorer.view.expanded.contains(&id)
                                            };
                                            if ui
                                                .small_button(if open { "−" } else { "+" })
                                                .accessible_name("Toggle children")
                                                .clicked()
                                            {
                                                let set = if filtered {
                                                    &mut explorer.view.collapsed
                                                } else {
                                                    &mut explorer.view.expanded
                                                };
                                                if !set.remove(&id) {
                                                    set.insert(id);
                                                }
                                                go = Some(offset);
                                            }
                                        }
                                    }
                                    let response = ui
                                        .selectable_label(
                                            explorer.focus == Some(id),
                                            highlighted(ui, c),
                                        )
                                        .on_hover_text(format!(
                                            "{}\n{} · {}\n{}\n{}",
                                            c.name,
                                            row.selection
                                                .as_ref()
                                                .map_or("Unknown unit", |s| &s.unit),
                                            row.address,
                                            extra.description,
                                            c.hit.evidence
                                        ));
                                    if response.clicked() {
                                        explorer.focus = Some(id);
                                    }
                                    if explorer.scroll_target == Some(id) {
                                        response.scroll_to_me(None);
                                        explorer.scroll_target = None;
                                        explorer.focus = Some(id);
                                    }
                                    response.context_menu(|ui| {
                                        if ui.button("Copy qualified path").clicked() {
                                            ui.ctx().copy_text(c.name.clone());
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(
                                                !row.address.is_empty(),
                                                egui::Button::new("Copy ELF address"),
                                            )
                                            .clicked()
                                        {
                                            ui.ctx().copy_text(row.address.clone());
                                            ui.close();
                                        }
                                        if ui.button("Reveal in Tree").clicked() {
                                            reveal = Some(id);
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(
                                                c.facts.is_ok(),
                                                egui::Button::new("Add to Measurement"),
                                            )
                                            .clicked()
                                        {
                                            add = Some(id);
                                            ui.close();
                                        }
                                    });
                                });
                                ui.label(if extra.unit.is_empty() {
                                    row.ty.clone()
                                } else {
                                    format!("{} · {}", row.ty, extra.unit)
                                });
                                match &c.facts {
                                    Ok(f) => {
                                        ui.label(format!("{} B · {}", f.bytes, f.representation));
                                    }
                                    Err(e) => {
                                        ui.label(if row.expandable {
                                            "Aggregate"
                                        } else {
                                            "Unavailable"
                                        })
                                        .on_hover_text(e);
                                    }
                                }
                                ui.horizontal(|ui| {
                                    if !tree && ui.small_button("Reveal in Tree").clicked() {
                                        reveal = Some(id);
                                    }
                                    if explorer.target.is_some() {
                                        if ui
                                            .add_enabled(
                                                c.facts.is_ok(),
                                                egui::Button::new("Preview change"),
                                            )
                                            .clicked()
                                        {
                                            explorer.preview = Some(id);
                                        }
                                    } else {
                                        let mut selected = explorer.marked.contains(&id);
                                        if ui
                                            .add_enabled(
                                                c.facts.is_ok(),
                                                egui::Checkbox::without_text(&mut selected),
                                            )
                                            .accessible_name(format!("Select {}", c.name))
                                            .changed()
                                        {
                                            if selected {
                                                explorer.marked.insert(id);
                                            } else {
                                                explorer.marked.remove(&id);
                                            }
                                        }
                                        if ui
                                            .add_enabled(c.facts.is_ok(), egui::Button::new("Add"))
                                            .on_hover_text("Add to measurement draft")
                                            .clicked()
                                        {
                                            add = Some(id);
                                        }
                                    }
                                });
                                ui.end_row();
                            }
                        });
                    });
                if let Some(id) = explorer.focus.and_then(|id| index.rows.get(id).map(|_| id)) {
                    let row = &index.rows[id];
                    let extra = index.owners.fields(explorer.view.ecu.as_deref(), &row.name);
                    ui.label(format!(
                        "{} · {} · {} · {}",
                        row.name,
                        row.selection
                            .as_ref()
                            .map_or("Unknown compilation unit", |s| &s.unit),
                        row.address,
                        extra.aliases.join(", ")
                    ));
                    if let Err(e) = &row.facts {
                        ui.label(e);
                    }
                    if !extra.description.is_empty() {
                        ui.small(&extra.description);
                    }
                }
                if let Some(id) = add {
                    explorer.notice = Some(match self.add_symbols(page, [id]) {
                        Ok(()) => "Added to measurement draft".into(),
                        Err(e) => e,
                    });
                }
                if let Some(id) = reveal {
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
