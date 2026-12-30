//! Native Explorer and explicit resolution workflow. All view state is local.
use super::{
    components, design_system, egui, measurement_lists,
    resolution::{Binding, Evidence},
    signal_list::{self, Measured},
    symbol_index::{is_behind, Access, Candidate, Page, Row, Values, View, MAX_ENTRIES},
    Ordering, ProjectUi, Runtime, ScalarFacts, Selection, StatusKind, Tab, XcpView, MAX_SELECTIONS,
    WORKERS_BUSY,
};
use canexus_core::xcp::metadata::Opaque;
use canexus_signal_engine::TypeCategory;
use std::time::{Duration, Instant};

use crate::{
    signals::DisplayKind,
    symbol_favorites::Names,
    toolbar_icons::{icon_button, paint_icon, ToolbarIcon, BUTTON_ICON_SIZE},
};

mod scroll;
pub(super) use scroll::Go;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Widget(usize, Box<Selection>),
    Shared(Box<Binding>),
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
                unit: s.unit.clone(),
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
    /// The favorite variables; `None` while they cannot be changed.
    favorites: Option<Names>,
    target: Option<Target>,
    preview: Option<usize>,
    /// Row whose details are shown.
    focus: Option<usize>,
    /// The user chose that row; otherwise it is the first result.
    picked: bool,
    /// Chosen elements of the focused array, one entry per dimension.
    elements: Vec<String>,
    /// Row the elements belong to, and whether it is a wildcard definition.
    elements_of: Option<(usize, bool)>,
    /// Compiler of the focused row.
    compiler: Option<String>,
    /// Compilation unit of the details, as the firmware names it.
    source: Option<String>,
    /// Values below the focused row for the current elements.
    values: Option<Result<Values, String>>,
    /// Place of the list among all entries.
    position: scroll::Position,
    notice: Option<String>,
    /// Time of the next request, delayed while typing.
    pending: Option<(f64, Go)>,
    show_all: bool,
    /// Shows the measured signals instead of the variable browser.
    pub(super) measured: bool,
    /// Compatible references of the last check, shown in the footer.
    compatible: Option<usize>,
    /// Top of the scrolled content and the visible height, so the list
    /// uses the widget's full height.
    pub(super) viewport: (f32, f32),
    /// Height of the details below a narrow list, as last drawn.
    details_height: f32,
    /// Search for the type to read a pointer as.
    types: TypeSearch,
}

/// Types offered for one pointer.
#[derive(Default, Debug)]
struct TypeSearch {
    text: String,
    /// Pointer row and search text the results belong to.
    of: Option<(usize, String)>,
    found: Vec<canexus_core::xcp::metadata::TargetType>,
}

/// Most types offered at once.
const MAX_TYPES: usize = 50;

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
    /// The delayed request once its time has come.
    fn due(&self, ctx: &egui::Context, now: f64) -> Option<Go> {
        let (at, go) = self.pending?;
        if now >= at {
            return Some(go);
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(at - now));
        None
    }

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
            self.focus = self.focus.filter(|&id| !page.index.is_description(id));
        }
        // Rows behind pointers belong to the index that made them.
        self.view.expanded.retain(|&id| !is_behind(id));
        self.view.casts.retain(|&id, _| !is_behind(id));
        self.focus = self.focus.filter(|&id| !is_behind(id));
        self.position.release_behind(page);
        self.clear_target();
        self.forget_values();
        self.pending = None;
    }
    /// Keeps typed array elements while the same row stays focused.
    fn forget_stale_values(&mut self, page: &Page) {
        let of = self
            .focus
            .map(|id| (id, page.rows[id].concrete_path.is_some()));
        if of != self.elements_of {
            self.forget_values();
        }
        self.values = None;
    }
    fn is_favorite(&self, name: &str) -> bool {
        self.favorites.as_ref().is_some_and(|n| n.contains(name))
    }
    /// The user chooses a row.
    fn pick(&mut self, id: usize) {
        self.focus = Some(id);
        self.picked = true;
    }
    fn forget_values(&mut self) {
        self.elements.clear();
        self.elements_of = None;
        self.compiler = None;
        self.source = None;
        self.values = None;
    }
    /// Values the focused row adds to a display. Choosing another row starts
    /// with all array elements.
    fn focused_values(&mut self, page: &Page) -> Result<&Values, &String> {
        const NONE: &str = "Select a variable first.";
        if let Some(id) = self.focus {
            let of = (id, page.rows[id].concrete_path.is_some());
            if self.elements_of != Some(of) {
                self.elements_of = Some(of);
                self.elements = page
                    .index
                    .selectable_dimensions(id, of.1)
                    .into_iter()
                    .map(|length| match length {
                        0 | 1 => "0".to_owned(),
                        _ => format!("0-{}", length - 1),
                    })
                    .collect();
                let selection = page.rows[id].selection.as_ref();
                self.compiler = selection.and_then(|s| page.index.compiler_of(s));
                self.source = selection.and_then(|s| page.index.source_of(s));
                self.values = None;
            }
            if self.values.is_none() {
                self.values = Some(page.index.values(id, of.1, &self.elements, MAX_SELECTIONS));
            }
        } else {
            self.values = Some(Err(NONE.into()));
        }
        self.values.get_or_insert_with(|| Err(NONE.into())).as_ref()
    }
    /// Discard generation-local row identities, keeping query and display options.
    pub fn release_rows(&mut self) {
        self.view.expanded.clear();
        self.view.collapsed.clear();
        self.view.casts.clear();
        self.clear_target();
        self.focus = None;
        self.picked = false;
        self.forget_values();
        self.position = scroll::Position::default();
        self.pending = None;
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
                issues.push((Target::Widget(i, Box::new(s.clone())), status.err()))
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
                                    Target::Shared(Box::new(index.owners.bindings[*id].clone())),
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

/// Text of a result row with its matches marked. A tree shows the last part
/// of a name below its parent, a list the whole name. The start of a name that
/// is wider than `width` is left out, because the last part tells more.
fn highlighted(
    ui: &egui::Ui,
    row: &Candidate,
    leaf: &str,
    tree: bool,
    width: f32,
) -> egui::text::LayoutJob {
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
    let leaf = row
        .name
        .strip_suffix(leaf)
        .filter(|s| s.ends_with('.') || s.ends_with("::") || s.ends_with("->"))
        .map_or(0, str::len);
    let mut start = if tree {
        leaf
    } else {
        let glyph = ui.fonts_mut(|fonts| fonts.glyph_width(&plain.font_id, 'x'));
        hidden_start(&row.name, leaf, (width / glyph) as usize)
    };
    if start > 0 && !tree {
        job.append("…", 0., plain.clone());
    }
    for span in &row.hit.spans {
        let left = span.start.max(start);
        if left >= span.end {
            continue;
        }
        job.append(&row.name[start..left], 0., plain.clone());
        job.append(&row.name[left..span.end], 0., matched.clone());
        start = span.end;
    }
    job.append(&row.name[start..], 0., plain);
    job
}

/// Bytes left out at the start of `name` to show it with `room` characters.
/// The last part, which starts at `leaf`, is never cut there.
fn hidden_start(name: &str, leaf: usize, room: usize) -> usize {
    let length = name.chars().count();
    if length <= room {
        return 0;
    }
    // One character is the ellipsis.
    let hidden = length - room.saturating_sub(1).min(length);
    name.char_indices()
        .nth(hidden)
        .map_or(leaf, |(at, _)| at.min(leaf))
}

fn chosen(page: &Page, id: usize) -> Result<Selection, String> {
    let row = page.index.row(id).ok_or("Unknown variable")?;
    row.facts?;
    let mut s = row.selection.ok_or("Unavailable selector")?;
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
            .map(|&id| {
                let mut selection = chosen(page, id)?;
                if selection.ecu.is_none() {
                    selection.ecu.clone_from(&target);
                }
                super::plot_binding(opened, artifact, &selection)
            })
            .collect()
    }

    /// Bindings of everything the focused row stands for: a variable, array
    /// elements or a whole struct.
    fn focused_bindings(
        &self,
        page: &Page,
        explorer: &mut Explorer,
        project: &ProjectUi,
    ) -> Result<Vec<crate::plot::SignalBinding>, String> {
        let values = explorer.focused_values(page).map_err(Clone::clone)?;
        self.plot_bindings(page, &values.rows, project)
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
                    page.index.source_of(selection).unwrap_or_default(),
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
                if self.selected.get(*i) != Some(before.as_ref()) {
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
                    self.selected[*i] = before.as_ref().clone();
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
            go = Some(Go::Stay);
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
                go = Some(Go::Top);
            }
        }
        explorer.favorites = project.symbol_favorites().names().cloned();
        if let (Some(only), Some(names)) = (&mut explorer.view.only, &explorer.favorites) {
            // Also a favorite changed in another widget.
            if only != names {
                only.clone_from(names);
                go = go.or(Some(Go::Stay));
            }
        }
        let measuring = Measuring::new(project, ecu.as_deref());
        let mut reload = false;
        ui.horizontal_wrapped(|ui| {
            if ecu.is_some() {
                for (on, label) in [
                    (false, "Browse".to_owned()),
                    (true, format!("Measured ({})", measuring.active())),
                ] {
                    if components::page_tab(ui, explorer.measured == on, &label)
                        .on_hover_text(if on {
                            "Measurement lists and measured signals of this ECU, with their rates"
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
            go = Some(Go::Stay);
        }
        if let Some(message) = &explorer.notice {
            let mut close = false;
            ui.horizontal(|ui| {
                close = ui
                    .add(egui::Button::new("×").frame_when_inactive(false))
                    .accessible_name("Dismiss message")
                    .clicked();
                // Wrapped: a long line would widen the widget past its panel.
                ui.add(egui::Label::new(message).wrap());
            });
            if close {
                explorer.notice = None;
            }
        }
        if explorer.measured {
            if let Some(ecu) = &ecu {
                if let Some(problem) = signal_list::show(ui, project, ecu, state.page.as_ref()) {
                    explorer.notice = Some(problem);
                }
            }
            if let Some(go) = go.or(explorer.due(ui.ctx(), now)) {
                self.load(state, project, ui.ctx(), now, go);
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
                go = Some(Go::Stay);
            }
        }
        // A search over loaded symbols is shown below the list, where it moves
        // nothing.
        if let Some(scanned) = state
            .job
            .as_ref()
            .filter(|_| state.page.is_none())
            .map(|j| j.progress.scanned.load(Ordering::Relaxed))
        {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(format!("Reading firmware symbols · {scanned} entries"));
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
                go = Some(Go::Top)
            }
        }
        let changed =
            design_system::symbol_search::bar(ui, &mut state.search, &mut explorer.view.options);
        if changed {
            explorer.preview = None;
            state.job = None;
            explorer.notice = None;
            go = None;
            explorer.pending = Some((now + 0.045, Go::Keep));
        }
        go = go.or(explorer.due(ui.ctx(), now));
        ui.horizontal_wrapped(|ui| {
            let tree = explorer.view.tree(&state.search);
            for (on, label) in [(true, "Tree"), (false, "List")] {
                if ui.selectable_label(tree == on, label).clicked() && tree != on {
                    go = Some(explorer.switch(state.page.as_ref(), &state.search, on));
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
                        Access::Pointer,
                    ] {
                        if ui
                            .selectable_value(&mut explorer.view.access, value, access_label(value))
                            .changed()
                        {
                            go = Some(Go::Keep)
                        }
                    }
                })
                .response
                .on_hover_text("Which variables are listed, from the firmware's debug information. No ECU access or write permission.");
            let mut only = explorer.view.only.is_some();
            let error = project.symbol_favorites().error();
            if ui
                .add_enabled(
                    only || explorer.favorites.is_some(),
                    egui::Checkbox::new(&mut only, "Favorites"),
                )
                .on_hover_text("List only the favorite variables. They stay on this computer.")
                .on_disabled_hover_text(error.unwrap_or("Favorites need an open project"))
                .changed()
            {
                explorer.view.only = explorer.favorites.clone().filter(|_| only);
                go = Some(Go::Keep)
            }
            if ui
                .checkbox(&mut explorer.view.locals, "Function locals")
                .on_hover_text("Also list function variables on the stack or in registers. They have no fixed address and cannot be measured. Static function variables are always listed.")
                .changed()
            {
                go = Some(Go::Keep)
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
                        go = Some(Go::Top);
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
            // The previous results stay until the next ones are there. They
            // must belong to the same ECU and repair, though.
            let shown = applied
                || (state.message.is_none()
                    && page.request.view.ecu == explorer.view.ecu
                    && page.request.view.suggest == explorer.view.suggest);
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
                        go = Some(Go::Stay);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        components::status(ui, StatusKind::Warning, &e);
                    }
                }
            } else if shown {
                drag_note(ui);
                let mut actions = Actions::default();
                let running = state.job.as_ref().map(|job| job.since);
                explorer.panels(ui, page, &measuring, running, &mut actions);
                if actions.refresh || (actions.load && applied) {
                    go = go.or(Some(Go::Stay));
                }
                if let Some(name) = actions.favorite.take() {
                    let favorites = project.symbol_favorites_mut();
                    if favorites.full() && !explorer.is_favorite(&name) {
                        explorer.notice = Some("No more favorites are possible.".into());
                    } else {
                        favorites.toggle(name);
                    }
                }
                if actions.locals {
                    explorer.view.locals = true;
                    go = Some(Go::Top);
                }
                if actions.cancel {
                    state.job = None;
                    state.message = Some("Reading symbols was cancelled.".into());
                }
                if let Some((id, panel)) = actions.add {
                    explorer.pick(id);
                    match self.focused_bindings(page, explorer, project) {
                        // The rate in the list shows the result.
                        Ok(bindings) => {
                            super::GRAPHICS_ADD
                                .with_borrow_mut(|queue| queue.push((panel, bindings)));
                            explorer.notice = None;
                            ui.ctx().request_repaint();
                        }
                        Err(e) => explorer.notice = Some(e),
                    }
                }
                if let Some((id, list)) = actions.list {
                    explorer.pick(id);
                    let variables = explorer
                        .focused_values(page)
                        .map_err(Clone::clone)
                        .and_then(|values| {
                            let rows = values.rows.iter();
                            rows.map(|&id| Ok(chosen(page, id)?.key())).collect()
                        });
                    explorer.notice = None;
                    match (variables, list, &ecu) {
                        (Ok(variables), Some(id), _) => {
                            measurement_lists::request(measurement_lists::Request::Add {
                                id,
                                variables,
                            })
                        }
                        (Ok(variables), None, Some(ecu)) => {
                            measurement_lists::new_list(ecu, variables);
                        }
                        (Err(problem), ..) => explorer.notice = Some(problem),
                        (Ok(_), None, None) => {}
                    }
                    ui.ctx().request_repaint();
                }
                if let Some((path, event)) = actions.rate {
                    if let Some(ecu) = &ecu {
                        explorer.notice =
                            signal_list::stage_rate(project, ecu, &[path], event).err();
                    }
                }
                if let Some(id) = actions.drag {
                    explorer.pick(id);
                    match self.focused_bindings(page, explorer, project) {
                        Ok(bindings) => {
                            explorer.notice = None;
                            egui::DragAndDrop::set_payload(
                                ui.ctx(),
                                crate::trace_filter_ui::DragPayload::Bindings(bindings),
                            );
                        }
                        Err(e) => explorer.notice = Some(e),
                    }
                }
                if let Some(path) = actions.choose {
                    state.search = path;
                    explorer.view.options.mode = canexus_signal_engine::SearchMode::Literal;
                    explorer.view.tree = Some(false);
                    explorer.view.only = None;
                    explorer.focus = None;
                    go = Some(Go::Top);
                }
                if let Some(id) = actions.reveal {
                    // The tree finds the pointer; opened ones stay open.
                    let id = index.indexed(id);
                    state.search.clear();
                    explorer.view.tree = Some(true);
                    explorer.view.only = None;
                    explorer.view.access = Access::All;
                    explorer.view.locals |= index.is_local(id);
                    explorer.view.expanded.extend(index.ancestors(id));
                    explorer.pick(id);
                    go = Some(Go::Row(id, None));
                }
            }
        }
        if let Some(go) = go {
            self.load(state, project, ui.ctx(), now, go);
        }
    }

    /// Asks for the rows at `go`, again and again while all workers are busy
    /// with cancelled searches or the firmware of other views.
    fn load(
        &self,
        state: &mut Runtime,
        project: &ProjectUi,
        ctx: &egui::Context,
        now: f64,
        go: Go,
    ) {
        state.explorer.pending = None;
        state.job = None;
        self.start(state, project, ctx, go);
        if state.message.as_deref() == Some(WORKERS_BUSY) {
            state.message = None;
            state.explorer.pending = Some((now + 0.03, go));
            ctx.request_repaint();
        }
    }
}

#[derive(Default)]
struct Actions {
    /// Show a row's values in a plot or value display.
    add: Option<(usize, crate::Panel)>,
    /// Changed rate of a measured signal (`None`: the ECU's default).
    rate: Option<(String, Option<u16>)>,
    /// A result row started a drag (to a plot or value display).
    drag: Option<usize>,
    reveal: Option<usize>,
    /// Variable to add to the favorites, or to take out.
    favorite: Option<String>,
    choose: Option<String>,
    /// Row to add to a measurement list, a new one if there is no ID.
    list: Option<(usize, Option<String>)>,
    refresh: bool,
    /// The list needs entries that are not loaded.
    load: bool,
    /// List function locals too.
    locals: bool,
    /// Stop the running search.
    cancel: bool,
}

/// What is measured on the ECU, for the rows of the browser.
struct Measuring {
    ecu: Option<String>,
    signals: Vec<std::rc::Rc<Measured>>,
    /// Rates including unsaved changes.
    daq: canexus_project::xcp_ecu::DaqSettings,
}

impl Measuring {
    fn new(project: &ProjectUi, ecu: Option<&str>) -> Self {
        Self {
            ecu: ecu.map(str::to_owned),
            signals: ecu.map(signal_list::of_ecu).unwrap_or_default(),
            daq: ecu
                .and_then(|ecu| signal_list::staged(project, ecu))
                .map(|definition| definition.daq)
                .unwrap_or_default(),
        }
    }

    fn active(&self) -> usize {
        self.signals.iter().filter(|signal| signal.active).count()
    }

    /// The signal of a variable, if a widget or an active list has it.
    fn signal(&self, selection: &Selection) -> Option<&Measured> {
        if self.signals.is_empty() {
            return None;
        }
        let key = selection.key();
        self.signals
            .iter()
            .find(|signal| *signal.key.symbol() == key)
            .map(|signal| &**signal)
    }
}

fn access_label(access: Access) -> &'static str {
    match access {
        Access::All => "All symbols",
        Access::Static => "Static location",
        Access::Scalar => "Measurable",
        Access::Mutable => "Measurable, not const",
        Access::Aggregate => "Arrays and structures",
        Access::Pointer => "Pointers",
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
    for line in &index.toolchain {
        ui.small(line);
    }
    for (conflict, text) in &index.findings {
        if *conflict {
            components::status(ui, StatusKind::Warning, text);
        } else {
            ui.small(text);
        }
    }
}

/// Where a variable is, as far as the firmware says.
fn address(row: &Row) -> &str {
    if row.level > 0 {
        "read from the ECU through the pointer"
    } else {
        &row.address
    }
}

/// How to measure a variable, or what the page lacks for it.
fn drag_note(ui: &mut egui::Ui) {
    if super::GRAPHICS.with_borrow(Vec::is_empty) {
        components::status(
            ui,
            StatusKind::Info,
            "Add a plot or value display to this page, or add variables to a measurement list with Add to.",
        );
    } else {
        ui.add(
            egui::Label::new(
                egui::RichText::new("Drag a variable, array or struct to a plot or value display.")
                    .small()
                    .weak(),
            )
            .truncate(),
        );
    }
}

/// Keyboard alternative to dragging: the plots, value displays and
/// measurement lists to add a row to.
fn add_menu(ui: &mut egui::Ui, ecu: Option<&str>, id: usize, enabled: bool, actions: &mut Actions) {
    super::GRAPHICS.with_borrow(|targets| {
        ui.add_enabled_ui(enabled && (!targets.is_empty() || ecu.is_some()), |ui| {
            components::icon_menu(ui, ToolbarIcon::Add, "Add to", |ui| {
                for (panel, title, kind) in targets {
                    let kind = match kind {
                        DisplayKind::Graphics => "plot",
                        DisplayKind::Numeric => "values",
                        DisplayKind::Calibration => "calibration",
                        DisplayKind::Xy => "XY plot",
                    };
                    if ui.button(format!("{title} · {kind}")).clicked() {
                        actions.add = Some((id, *panel));
                        ui.close();
                    }
                }
                if let Some(ecu) = ecu {
                    if !targets.is_empty() {
                        ui.separator();
                    }
                    if let Some(list) = measurement_lists::choose(ui, ecu, |_| false) {
                        actions.list = Some((id, list));
                    }
                }
            });
        });
    });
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

/// Widths of the name, address, type, size and rate columns. A narrow list
/// drops columns (0) for readable names, first the address, then the size and
/// the type; the hover text and the details still show them.
fn columns(width: f32, gap: f32) -> [f32; 5] {
    const ADDRESS: f32 = 84.0;
    const SIZE: f32 = 56.0;
    let rate = signal_list::RATE_WIDTH;
    let mut names = width - rate - gap;
    if names < 300.0 {
        return [names.max(80.0), 0.0, 0.0, 0.0, rate];
    }
    let mut column = |width: f32, from: f32| {
        if names < from {
            return 0.0;
        }
        names -= width + gap;
        width
    };
    let address = column(ADDRESS, 500.0);
    let size = column(SIZE, 420.0);
    let ty = (names * 0.32).clamp(60.0, 170.0);
    [names - ty - gap, address, ty, size, rate]
}

/// Symbol of a variable and its name.
fn symbol(row: &Row) -> (ToolbarIcon, &'static str) {
    if row.facts.as_ref().is_ok_and(|facts| facts.bits.is_some()) {
        return (ToolbarIcon::Bitfield, "Bitfield");
    }
    match row.category {
        None => (ToolbarIcon::Info, "A2L description"),
        Some(TypeCategory::Structure) => (ToolbarIcon::Structure, "Structure"),
        Some(TypeCategory::Union) => (ToolbarIcon::Union, "Union"),
        Some(TypeCategory::Array) => (ToolbarIcon::Array, "Array"),
        Some(TypeCategory::Pointer) => (ToolbarIcon::Pointer, "Pointer"),
        Some(TypeCategory::Enumeration) => (ToolbarIcon::Enumeration, "Enumeration"),
        Some(TypeCategory::Integer) => (ToolbarIcon::Integer, "Integer"),
        Some(TypeCategory::Float) => (ToolbarIcon::Float, "Floating point"),
        Some(TypeCategory::Boolean) => (ToolbarIcon::Boolean, "Boolean"),
        Some(TypeCategory::Unknown) => (ToolbarIcon::Target, "Other type"),
    }
}

/// The symbol in front of a name. What contains other variables has the
/// accent colour; the chosen row has the colour of its text.
fn symbol_atom(ui: &egui::Ui, row: &Row, chosen: bool) -> egui::Atom<'static> {
    let (icon, _) = symbol(row);
    let palette = design_system::theme_for(ui.visuals());
    let color = match row.category {
        _ if chosen => None,
        Some(TypeCategory::Structure | TypeCategory::Union | TypeCategory::Array) => {
            Some(palette.primary)
        }
        Some(TypeCategory::Pointer) => Some(palette.tertiary),
        _ => Some(palette.on_surface_variant),
    };
    egui::Atom::paint(egui::Vec2::splat(BUTTON_ICON_SIZE), move |ui, args| {
        paint_icon(
            ui.painter(),
            icon,
            args.rect.center(),
            BUTTON_ICON_SIZE / 16.0,
            egui::Stroke::new(1.25, color.unwrap_or(args.fallback_text_color)),
        );
    })
}

/// Size of a variable, for example `104 B` or `3 bit`.
fn size_label(row: &Row) -> String {
    match (&row.facts, row.bytes) {
        (
            Ok(ScalarFacts {
                bits: Some((_, width)),
                ..
            }),
            _,
        ) => format!("{width} bit"),
        (_, Some(bytes)) => format!("{bytes} B"),
        _ => String::new(),
    }
}

impl Explorer {
    fn panels(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        measuring: &Measuring,
        running: Option<Instant>,
        actions: &mut Actions,
    ) {
        let tree = page.request.view.tree(&page.request.filter);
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
                    let labels = ["Variable", "Address", "Type · unit", "Size", "Rate"];
                    let widths = columns(ui.available_width(), ui.spacing().item_spacing.x);
                    for (width, label) in widths.into_iter().zip(labels) {
                        if width == 0.0 {
                            continue;
                        }
                        signal_list::cell(ui, width, row, |ui| {
                            components::table_header(ui, label);
                        });
                    }
                });
                this.results(ui, page, tree, height, measuring, actions);
            });
            this.footer(ui, page, running, actions);
        };
        if narrow {
            list(self, ui, actions);
            // Array elements and repairs need the details to continue.
            let _ = self.focused_values(page);
            let needed =
                self.target.is_some() || (self.focus.is_some() && !self.elements.is_empty());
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
        ui.columns(2, |columns| {
            list(self, &mut columns[0], actions);
            self.inspector(&mut columns[1], page, measuring, actions);
        });
    }

    /// Number of entries, a running search and the reference check.
    fn footer(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        running: Option<Instant>,
        actions: &mut Actions,
    ) {
        /// Shorter searches are not shown.
        const PATIENCE: Duration = Duration::from_millis(300);
        ui.horizontal_wrapped(|ui| {
            ui.label(if page.total == 1 {
                "1 entry".to_owned()
            } else {
                format!("{} entries", page.total)
            });
            if page.total > MAX_ENTRIES {
                ui.small(format!(
                    "The list ends after {MAX_ENTRIES}. Refine the search to see the rest."
                ));
            }
            if let Some(since) = running {
                if let Some(rest) = PATIENCE.checked_sub(since.elapsed()) {
                    ui.ctx().request_repaint_after(rest);
                } else {
                    ui.spinner();
                    ui.label("Searching symbols");
                    actions.cancel = ui
                        .add(icon_button(ToolbarIcon::Close, "Cancel search"))
                        .clicked();
                }
            }
            if page.cut {
                ui.small("Not every opened pointer fits here. Close some to see the rest.");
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

    fn expander(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        id: usize,
        depth: usize,
        actions: &mut Actions,
    ) {
        let row = &page.rows[id];
        ui.add_space((depth as f32 * 15.).min(ui.available_width() * 0.4));
        if !row.expandable {
            // As wide as the toggle and the gap after it.
            ui.add_space(19. + ui.spacing().item_spacing.x);
            return;
        }
        let filtered = !row.opens_by_hand()
            && (!page.request.filter.is_empty()
                || self.view.only.is_some()
                || self.view.access != Access::All);
        let open = if filtered {
            !self.view.collapsed.contains(&id)
        } else {
            self.view.expanded.contains(&id)
        };
        let size = egui::vec2(19., ui.spacing().interact_size.y);
        let (_, toggle) = ui.allocate_exact_size(size, egui::Sense::click());
        crate::trace_signals::paint_disclosure(ui, &toggle, open);
        toggle.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Toggle {}", row.name))
        });
        if toggle.on_hover_text("Expand or collapse").clicked() {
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
        let description = page.index.is_description(id);
        ui.horizontal(|ui| {
            let height = ui.spacing().interact_size.y;
            let [names, addresses, types, sizes, rates] =
                columns(ui.available_width(), ui.spacing().item_spacing.x);
            signal_list::cell(ui, names, height, |ui| {
                if tree {
                    self.expander(ui, page, id, row.depth, actions);
                } else if row.opens_by_hand() {
                    self.expander(ui, page, id, 0, actions);
                }
                let room = ui.available_width()
                    - 2.0 * ui.spacing().button_padding.x
                    - BUTTON_ICON_SIZE
                    - ui.spacing().icon_spacing;
                let chosen = self.focus == Some(id);
                let child = tree && (row.depth > 0 || row.level > 0);
                let response = ui
                    .add(
                        egui::Button::selectable(
                            chosen,
                            (
                                symbol_atom(ui, row, chosen),
                                highlighted(ui, c, &row.leaf, child, room),
                            ),
                        )
                        .truncate()
                        .sense(egui::Sense::click_and_drag()),
                    )
                    .on_hover_text(format!(
                        "{}\n{} · {} · {}\n{}{}",
                        row.name,
                        symbol(row).1,
                        row.ty,
                        address(row),
                        c.hit.evidence,
                        signal.map_or_else(String::new, |signal| format!(
                            "\n{} {}",
                            if signal.active {
                                "Measured for"
                            } else {
                                "Not measured; shown in"
                            },
                            signal.places_label()
                        ))
                    ));
                if !child {
                    // The visible name can be shortened.
                    response.clone().accessible_name(&row.name);
                }
                if response.clicked() || response.secondary_clicked() {
                    self.pick(id);
                }
                if response.gained_focus() {
                    response.scroll_to_me(None);
                }
                if response.drag_started() && self.target.is_none() && !description {
                    actions.drag = Some(id);
                }
                response.context_menu(|ui| {
                    if self.target.is_none() && !description {
                        add_menu(ui, measuring.ecu.as_deref(), id, true, actions);
                    }
                    self.row_menu(ui, page, id, actions);
                });
            });
            if addresses > 0.0 {
                signal_list::cell(ui, addresses, height, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&row.address).monospace().weak())
                            .truncate(),
                    );
                });
            }
            if types > 0.0 {
                signal_list::cell(ui, types, height, |ui| {
                    let ty = if extra.unit.is_empty() {
                        row.ty.clone()
                    } else {
                        format!("{} · {}", row.ty, extra.unit)
                    };
                    ui.add(egui::Label::new(egui::RichText::new(ty).weak()).truncate())
                        .on_hover_text(match &c.facts {
                            Ok(f) => f.layout_label(),
                            Err(e) => e.clone(),
                        });
                });
            }
            if sizes > 0.0 {
                signal_list::cell(ui, sizes, height, |ui| {
                    let size = egui::RichText::new(size_label(row)).weak();
                    ui.add(egui::Label::new(size).truncate());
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

    /// Actions of a row that are not needed for measuring.
    fn row_menu(&mut self, ui: &mut egui::Ui, page: &Page, id: usize, actions: &mut Actions) {
        let row = &page.rows[id];
        if ui
            .add(icon_button(ToolbarIcon::Tree, "Reveal in Tree"))
            .clicked()
        {
            actions.reveal = Some(id);
            ui.close();
        }
        let favorite = self.is_favorite(&row.name);
        let label = if favorite {
            "Remove favorite"
        } else {
            "Add favorite"
        };
        if ui
            .add_enabled(
                self.favorites.is_some() && row.concrete_path.is_none() && !is_behind(id),
                icon_button(ToolbarIcon::Pin, label),
            )
            .clicked()
        {
            actions.favorite = Some(row.name.clone());
            ui.close();
        }
        if ui
            .add(icon_button(ToolbarIcon::Copy, "Copy path"))
            .clicked()
        {
            ui.ctx().copy_text(row.name.clone());
            ui.close();
        }
        if ui
            .add_enabled(
                !row.address.is_empty(),
                icon_button(ToolbarIcon::Copy, "Copy address"),
            )
            .clicked()
        {
            ui.ctx().copy_text(row.address.clone());
            ui.close();
        }
    }

    /// Array elements of the focused row, what it adds, and the actions.
    fn value_controls(&mut self, ui: &mut egui::Ui, page: &Page, id: usize, actions: &mut Actions) {
        let generic = page.rows[id].concrete_path.is_some();
        if !self.elements.is_empty() {
            let dimensions = page.index.selectable_dimensions(id, generic);
            let several = dimensions.len() > 1;
            for (at, (text, length)) in self.elements.iter_mut().zip(dimensions).enumerate() {
                ui.horizontal(|ui| {
                    let label = ui.label(if several {
                        format!("Elements, index {}", at + 1)
                    } else {
                        "Elements".into()
                    });
                    let field = ui
                        .add(
                            egui::TextEdit::singleline(text)
                                .id_salt(("array-elements", at))
                                .desired_width(110.0)
                                .char_limit(200),
                        )
                        .labelled_by(label.id)
                        .on_hover_text(
                            "Ranges and single elements, for example 0-3, 7. Empty means all.",
                        );
                    if field.changed() {
                        self.values = None;
                    }
                    ui.weak(format!("of {length}"));
                });
            }
            let _ = self.focused_values(page);
        }
        let resolving = self.target.is_some();
        match &self.values {
            Some(Ok(values)) => {
                if values.paths.len() > 1 || values.skipped > 0 {
                    let mut text = format!("{} values", values.paths.len());
                    if values.skipped > 0 {
                        text += &format!(" · {} not measurable, left out", values.skipped);
                    }
                    ui.small(text)
                        .on_hover_text("Pointers inside a structure and unsupported members are left out. Open a pointer to add what it leads to.");
                }
            }
            Some(Err(problem)) if !resolving => {
                components::status(ui, StatusKind::Info, problem);
            }
            _ => {}
        }
        let count = match &self.values {
            Some(Ok(values)) => values.rows.len(),
            _ => 0,
        };
        ui.horizontal_wrapped(|ui| {
            if resolving {
                // Only one existing variable can replace a reference.
                let element = (generic && count == 1)
                    .then(|| self.values.as_ref()?.as_ref().ok()?.paths.first().cloned())
                    .flatten();
                let (label, ready) = if generic {
                    ("Use this element", element.is_some())
                } else {
                    ("Preview change", page.rows[id].facts.is_ok())
                };
                if components::button(ui, components::ButtonKind::Primary, label, ready).clicked() {
                    if generic {
                        actions.choose = element;
                    } else {
                        self.preview = Some(id);
                    }
                }
            } else {
                if count > 1 {
                    let handle = ui
                        .add(
                            icon_button(ToolbarIcon::Grip, format!("Drag {count} values"))
                                .sense(egui::Sense::click_and_drag()),
                        )
                        .on_hover_text("Drag to a plot or value display");
                    if handle.drag_started() {
                        actions.drag = Some(id);
                    }
                }
                add_menu(ui, self.view.ecu.as_deref(), id, count > 0, actions);
            }
            components::icon_menu(ui, ToolbarIcon::More, "More", |ui| {
                self.row_menu(ui, page, id, actions);
            });
        });
        if let Some(Ok(values)) = &self.values {
            if generic || values.paths.len() > 1 {
                egui::ScrollArea::vertical()
                    .id_salt("focused-values")
                    .max_height(110.0)
                    .show(ui, |ui| {
                        for path in &values.paths {
                            ui.add(
                                egui::Label::new(egui::RichText::new(path).monospace().small())
                                    .truncate(),
                            );
                        }
                    });
            }
        }
    }

    /// What a pointer leads to, and the choice of another type for it.
    fn points_to(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        id: usize,
        declared: Result<(), Opaque>,
        actions: &mut Actions,
    ) {
        if declared == Err(Opaque::Function) {
            ui.small(Opaque::Function.to_string());
            return;
        }
        let cast = self.view.casts.get(&id).cloned();
        let mut choice = cast.clone();
        ui.horizontal(|ui| {
            let label = ui.label("Points to");
            let current = cast.as_deref().unwrap_or(match declared {
                Ok(()) => "Declared type",
                Err(_) => "Unknown type",
            });
            egui::ComboBox::from_id_salt("pointer-type")
                .selected_text(current)
                .width(180.0)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    let search = ui.add(
                        components::line_edit(&mut self.types.text).hint_text("Search structures"),
                    );
                    search.accessible_name("Search structures");
                    let of = (id, self.types.text.clone());
                    if self.types.of.as_ref() != Some(&of) {
                        self.types.found =
                            page.index
                                .target_types(id, &self.types.text, MAX_TYPES + 1);
                        self.types.of = Some(of);
                    }
                    if ui
                        .selectable_label(choice.is_none(), "Declared type")
                        .clicked()
                    {
                        choice = None;
                        ui.close();
                    }
                    for ty in self.types.found.iter().take(MAX_TYPES) {
                        let mut text = format!("{} · {} B", ty.name, ty.byte_size);
                        if ty.derived {
                            text += " · begins with the declared type";
                        }
                        if ui
                            .selectable_label(choice.as_ref() == Some(&ty.name), text)
                            .clicked()
                        {
                            choice = Some(ty.name.clone());
                            ui.close();
                        }
                    }
                    if self.types.found.len() > MAX_TYPES {
                        ui.weak("More types match. Refine the search.");
                    }
                })
                .response
                .labelled_by(label.id)
                .on_hover_text(
                    "Choose the actual type if the pointer refers to a derived or untyped object. The ECU cannot confirm this choice.",
                );
        });
        if choice != cast {
            match choice {
                Some(name) => {
                    self.view.casts.insert(id, name);
                }
                None => {
                    self.view.casts.remove(&id);
                }
            }
            self.view.expanded.insert(id);
            actions.refresh = true;
        } else if let (Err(opaque), None) = (declared, &cast) {
            ui.small(opaque.to_string());
        }
    }

    fn inspector(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        measuring: &Measuring,
        actions: &mut Actions,
    ) {
        let Some(id) = self.focus else {
            pane(ui, "Selected variable", |ui| {
                ui.label("Select a variable to see its details.");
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
        let _ = self.focused_values(page);
        pane(ui, "Selected variable", |ui| {
            ui.monospace(&row.name);
            self.value_controls(ui, page, id, actions);
            if let Some(pointer) = &row.pointer {
                self.points_to(ui, page, id, *pointer, actions);
            }
            ui.separator();
            ui.spacing_mut().item_spacing.y = 2.;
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
            fact(ui, "Kind", symbol(row).1);
            fact(ui, "Type", &row.ty);
            if row.facts.is_err() {
                fact(ui, "Size", &size_label(row));
            }
            fact(ui, "Unit", &extra.unit);
            fact(ui, "Source", self.source.as_deref().unwrap_or_default());
            fact(ui, "Compiler", self.compiler.as_deref().unwrap_or_default());
            if row.level > 0 {
                fact(ui, "Address", address(row));
            } else {
                fact(ui, "ELF address", &row.address);
            }
            fact(ui, "Aliases", &extra.aliases.join(", "));
            match &row.facts {
                Ok(f) => {
                    fact(ui, "Layout", &f.layout_label());
                    fact(
                        ui,
                        "Access",
                        if row.level > 0 && !f.read_only {
                            "Behind a pointer, checked while measuring"
                        } else if row.pointer.is_some() {
                            "Read-only pointer"
                        } else if f.bits.is_some() {
                            "Bitfield, read-only"
                        } else if f.read_only {
                            "Read-only scalar"
                        } else {
                            "Static scalar"
                        },
                    );
                }
                // Arrays and structs are described by their values above.
                Err(e) if !row.expandable && row.concrete_path.is_none() => {
                    ui.small(e);
                }
                Err(_) => {}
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

#[cfg(test)]
mod name_tests {
    use super::{columns, hidden_start};

    #[test]
    fn a_narrow_list_drops_columns_for_readable_names() {
        let shown = |width| columns(width, 8.0).map(|width| width > 0.0);
        assert_eq!(shown(300.0), [true, false, false, false, true]);
        assert_eq!(shown(420.0), [true, false, true, false, true]);
        assert_eq!(shown(520.0), [true, false, true, true, true]);
        assert_eq!(shown(700.0), [true; 5]);
        for width in 300..1200 {
            let widths = columns(width as f32, 8.0);
            let gaps = widths.iter().filter(|width| **width > 0.0).count() - 1;
            let total: f32 = widths.iter().sum::<f32>() + gaps as f32 * 8.0;
            assert!((total - width as f32).abs() < 0.01, "{width}: {widths:?}");
            assert!(widths[0] >= 160.0, "{width}: {widths:?}");
        }
    }

    #[test]
    fn a_long_name_loses_its_start_but_not_its_last_part() {
        let name = "engine.controller.speed";
        let shown = |room| &name[hidden_start(name, 18, room)..];
        assert_eq!(shown(23), name);
        assert_eq!(shown(22), "gine.controller.speed");
        assert_eq!(shown(10), "ler.speed");
        assert_eq!(shown(3), "speed");
        assert_eq!(shown(0), "speed");
        assert_eq!(hidden_start("größe.höhe", 8, 6), "größe".len());
    }
}
