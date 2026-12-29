//! Menu and dialogs for parameter sets, shared by the Calibration Table and
//! the XCP Array: choose a set to compare with the ECU, save the ECU values as
//! a set, update, edit, duplicate or delete one, compare two sets with each other
//! and copy values between them.
//!
//! The widgets decide what the current ECU values are and what is done with
//! the values of the chosen set. Changes go to
//! [`crate::project_pages::parameter_sets`].

mod edit;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use canexus_project::xcp_dataset::{ParameterSet, MAX_NAME_BYTES};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
    TypographyRole,
};
use eframe::egui;

use crate::{
    project_pages::{
        page_file_name,
        parameter_sets::{self, Line, Relation, Request, Values},
    },
    toolbar_icons::{icon_button, ToolbarIcon},
};

/// Longest set name shown on the toolbar button.
const SHOWN_NAME_CHARS: usize = 24;

const NEEDS_VALUES: &str = "Start the measurement first: a set is made of current ECU values";

#[derive(Clone)]
struct Form {
    name: String,
    ecu: String,
    focused: bool,
}

/// Lines for exactly these two states of the sets.
type Compared = ([Arc<ParameterSet>; 2], Arc<[Line]>);

/// Two sets beside each other.
#[derive(Clone, Default)]
struct Comparison {
    ids: [String; 2],
    everything: bool,
    /// Parameters and cells to copy.
    marked: BTreeSet<String>,
    result: Option<Compared>,
}

#[derive(Clone)]
enum Dialog {
    Save(Form),
    Update(String),
    Edit(edit::Editor),
    Duplicate(String, Form),
    Delete(String),
    Compare(Comparison),
}

/// What one widget compares with; not saved.
#[derive(Clone, Default)]
struct Memory {
    chosen: Option<String>,
    dialog: Option<Dialog>,
}

/// Current ECU values of a widget by ECU, and how many of its parameters have
/// none that can be saved.
#[derive(Default)]
pub(crate) struct Current {
    pub(crate) values: BTreeMap<String, Values>,
    pub(crate) left_out: BTreeMap<String, usize>,
    /// A further sentence for the dialogs, after a space.
    pub(crate) note: String,
}

/// The parameter set part of one widget while it is drawn.
pub(crate) struct Chooser {
    id: egui::Id,
    memory: Memory,
    all: Vec<Arc<ParameterSet>>,
    current: Current,
}

impl Chooser {
    /// `ecu` limits the sets to those of one ECU.
    pub(crate) fn new(ui: &egui::Ui, current: Current, ecu: Option<&str>) -> Self {
        let id = ui.scope_id().with("parameter-sets");
        let mut all = parameter_sets::all();
        all.retain(|set| ecu.is_none_or(|ecu| set.ecu == ecu));
        Self {
            id,
            memory: ui
                .data(|data| data.get_temp::<Memory>(id))
                .unwrap_or_default(),
            all,
            current,
        }
    }

    pub(crate) fn id(&self) -> egui::Id {
        self.id
    }

    pub(crate) fn chosen(&self) -> Option<Arc<ParameterSet>> {
        let id = self.memory.chosen.as_ref()?;
        self.all.iter().find(|set| set.id == *id).cloned()
    }

    /// The menu in the toolbar of the widget.
    pub(crate) fn menu(&mut self, ui: &mut egui::Ui) {
        let chosen = self.chosen();
        let label = chosen.as_ref().map_or_else(
            || "Parameter sets".to_owned(),
            |set| format!("Set: {}", shortened(&set.name)),
        );
        let menu = ds::menu(ui, &label, |ui| {
            self.choices(ui, chosen.as_deref());
            ui.separator();
            let first = self.current.values.keys().next();
            if ui
                .add_enabled(
                    first.is_some(),
                    icon_button(ToolbarIcon::Save, "Save ECU values as set…"),
                )
                .on_disabled_hover_text(NEEDS_VALUES)
                .clicked()
            {
                self.memory.dialog = first.map(|ecu| {
                    Dialog::Save(Form {
                        name: String::new(),
                        ecu: ecu.clone(),
                        focused: false,
                    })
                });
                ui.close();
            }
            if let Some(set) = &chosen {
                if ui
                    .add_enabled(
                        self.current.values.contains_key(&set.ecu),
                        icon_button(
                            ToolbarIcon::Refresh,
                            format!("Update “{}”…", shortened(&set.name)),
                        ),
                    )
                    .on_hover_text("Put the current ECU values of this widget into the set")
                    .on_disabled_hover_text(NEEDS_VALUES)
                    .clicked()
                {
                    self.memory.dialog = Some(Dialog::Update(set.id.clone()));
                    ui.close();
                }
                if ui
                    .add(icon_button(
                        ToolbarIcon::Edit,
                        format!("Edit “{}”…", shortened(&set.name)),
                    ))
                    .on_hover_text("Change or remove single values. This needs no ECU")
                    .clicked()
                {
                    self.memory.dialog = Some(Dialog::Edit(edit::Editor::new(&set.id)));
                    ui.close();
                }
                if ui
                    .add(icon_button(
                        ToolbarIcon::Copy,
                        format!("Duplicate “{}”…", shortened(&set.name)),
                    ))
                    .on_hover_text("A second set with the same values. This needs no ECU")
                    .clicked()
                {
                    let form = Form {
                        name: format!("{} copy", set.name),
                        ecu: set.ecu.clone(),
                        focused: false,
                    };
                    self.memory.dialog = Some(Dialog::Duplicate(set.id.clone(), form));
                    ui.close();
                }
                if ui
                    .add(icon_button(
                        ToolbarIcon::Delete,
                        format!("Delete “{}”…", shortened(&set.name)),
                    ))
                    .clicked()
                {
                    self.memory.dialog = Some(Dialog::Delete(set.id.clone()));
                    ui.close();
                }
            }
            let pair = self.pair(chosen.as_deref());
            if ui
                .add_enabled(
                    pair.is_some(),
                    icon_button(ToolbarIcon::Table, "Compare or merge two sets…"),
                )
                .on_disabled_hover_text("This needs two parameter sets of the same ECU")
                .clicked()
            {
                self.memory.dialog = pair.map(|ids| {
                    Dialog::Compare(Comparison {
                        ids,
                        ..Comparison::default()
                    })
                });
                ui.close();
            }
        });
        menu.response.on_hover_text(match &chosen {
            Some(set) => format!("{} is compared with the ECU", set.name),
            None => "Save the ECU values of this widget, or compare them with saved ones".into(),
        });
    }

    fn choices(&mut self, ui: &mut egui::Ui, chosen: Option<&ParameterSet>) {
        if self.all.is_empty() {
            ui.weak("No parameter sets yet");
            return;
        }
        if ui
            .selectable_label(chosen.is_none(), "No comparison")
            .clicked()
        {
            self.memory.chosen = None;
            ui.close();
        }
        let several_ecus = self.all.iter().any(|set| set.ecu != self.all[0].ecu);
        egui::ScrollArea::vertical()
            .max_height(280.0)
            .show(ui, |ui| {
                for set in &self.all {
                    let name = if several_ecus {
                        format!("{} · {}", set.name, set.ecu)
                    } else {
                        set.name.clone()
                    };
                    let selected = chosen.is_some_and(|chosen| chosen.id == set.id);
                    let hover = format!("{} of {}\nCompare with the ECU", content(set), set.ecu);
                    if ui
                        .selectable_label(selected, name)
                        .on_hover_text(hover)
                        .clicked()
                    {
                        self.memory.chosen = Some(set.id.clone());
                        ui.close();
                    }
                }
            });
    }

    /// The chosen set and another one of its ECU, or any two that fit.
    fn pair(&self, chosen: Option<&ParameterSet>) -> Option<[String; 2]> {
        let partner = |set: &ParameterSet| {
            let other = self
                .all
                .iter()
                .find(|other| other.ecu == set.ecu && other.id != set.id)?;
            Some([set.id.clone(), other.id.clone()])
        };
        chosen
            .and_then(partner)
            .or_else(|| self.all.iter().find_map(|set| partner(set)))
    }

    /// Draws an open dialog and keeps the choices of the widget.
    pub(crate) fn finish(mut self, ui: &egui::Ui) {
        if let Some(dialog) = self.memory.dialog.take() {
            self.memory.dialog = self.dialog(ui, dialog);
        }
        ui.data_mut(|data| data.insert_temp(self.id, self.memory));
    }

    fn left_out(&self, ecu: &str) -> String {
        let left_out = self.current.left_out.get(ecu).copied().unwrap_or(0);
        left_out_text(left_out) + &self.current.note
    }

    /// Returns the dialog while it stays open.
    fn dialog(&mut self, ui: &egui::Ui, dialog: Dialog) -> Option<Dialog> {
        let id = self.id.with("dialog");
        match dialog {
            Dialog::Save(form) => self.save_dialog(ui, id, form),
            Dialog::Edit(editor) => editor.show(ui, id, &self.all).map(Dialog::Edit),
            Dialog::Duplicate(set, form) => self.duplicate_dialog(ui, id, set, form),
            Dialog::Compare(comparison) => {
                compare_dialog(ui, id, &self.all, comparison).map(Dialog::Compare)
            }
            Dialog::Update(set) => {
                let known = self.all.iter().find(|known| known.id == set)?.clone();
                let values = self.current.values.get(&known.ecu).cloned();
                let text = match &values {
                    Some(values) => {
                        let kept = match values.kept(&known) {
                            0 => String::new(),
                            1 => " One other entry stays as it is.".to_owned(),
                            kept => format!(" {kept} other entries stay as they are."),
                        };
                        format!(
                            "The set takes the current ECU values of {}.{kept}{}",
                            values.describe(),
                            self.left_out(&known.ecu)
                        )
                    }
                    None => "There is no current ECU value any more.".to_owned(),
                };
                let title = format!("Update “{}”?", known.name);
                let answer = confirm(
                    ui.ctx(),
                    id,
                    &title,
                    &text,
                    "Update set",
                    false,
                    values.is_some(),
                );
                match (answer, values) {
                    (None, _) => return Some(Dialog::Update(set)),
                    (Some(true), Some(values)) => parameter_sets::request(Request::Update {
                        id: set,
                        ecu: known.ecu.clone(),
                        values,
                    }),
                    _ => {}
                }
                None
            }
            Dialog::Delete(set) => {
                let known = self.all.iter().find(|known| known.id == set)?.clone();
                let title = format!("Delete “{}”?", known.name);
                let text = format!(
                    "The set ({}) is removed from the project. The ECU keeps its values.",
                    content(&known)
                );
                match confirm(ui.ctx(), id, &title, &text, "Delete set", true, true) {
                    None => return Some(Dialog::Delete(set)),
                    Some(true) => {
                        self.memory.chosen = None;
                        parameter_sets::request(Request::Delete { id: set });
                    }
                    Some(false) => {}
                }
                None
            }
        }
    }

    fn save_dialog(&mut self, ui: &egui::Ui, id: egui::Id, mut form: Form) -> Option<Dialog> {
        let mut open = true;
        let modal = ds::dialog(ui.ctx(), id, "Save ECU values as parameter set", |ui| {
            ui.set_max_width(420.0);
            let field = form.name_field(ui);
            if self.current.values.len() > 1 {
                ds::combo(ui, "ecu", "ECU", &form.ecu.clone(), |ui| {
                    for ecu in self.current.values.keys() {
                        ui.selectable_value(&mut form.ecu, ecu.clone(), ecu);
                    }
                });
            }
            let (file, problem) = form.file();
            let values = self.current.values.get(&form.ecu);
            match values {
                Some(values) => ui.weak(format!(
                    "Saves the current ECU values of {}.{}\nSave Project writes the set to the project folder.",
                    values.describe(),
                    self.left_out(&form.ecu)
                )),
                None => ui.weak("There is no current ECU value. Start the measurement first."),
            };
            if let Some(problem) = problem {
                ds::status(ui, StatusKind::Error, problem);
            }
            let ready = problem.is_none() && !form.name.trim().is_empty() && values.is_some();
            let entered = entered(ui, &field);
            ui.horizontal(|ui| {
                if safe_button(ui, "Cancel") {
                    open = false;
                }
                let save = ds::button(ui, ButtonKind::Primary, "Save set", ready).clicked();
                if let Some(values) = values.filter(|_| ready && (save || entered)) {
                    parameter_sets::request(Request::Create {
                        id: file.clone(),
                        name: form.name.trim().to_owned(),
                        ecu: form.ecu.clone(),
                        values: values.clone(),
                    });
                    self.memory.chosen = Some(file);
                    open = false;
                }
            });
        });
        (open && !modal.should_close()).then_some(Dialog::Save(form))
    }

    fn duplicate_dialog(
        &mut self,
        ui: &egui::Ui,
        id: egui::Id,
        set: String,
        mut form: Form,
    ) -> Option<Dialog> {
        let mut open = true;
        let modal = ds::dialog(ui.ctx(), id, "Duplicate parameter set", |ui| {
            ui.set_max_width(420.0);
            let field = form.name_field(ui);
            let (file, problem) = form.file();
            ui.weak("Save Project writes the new set to the project folder.");
            if let Some(problem) = problem {
                ds::status(ui, StatusKind::Error, problem);
            }
            let ready = problem.is_none() && !form.name.trim().is_empty();
            let entered = entered(ui, &field);
            ui.horizontal(|ui| {
                if safe_button(ui, "Cancel") {
                    open = false;
                }
                let create = ds::button(ui, ButtonKind::Primary, "Duplicate", ready).clicked();
                if ready && (create || entered) {
                    parameter_sets::request(Request::Duplicate {
                        id: set.clone(),
                        new_id: file.clone(),
                        name: form.name.trim().to_owned(),
                    });
                    self.memory.chosen = Some(file);
                    open = false;
                }
            });
        });
        (open && !modal.should_close()).then_some(Dialog::Duplicate(set, form))
    }
}

impl Form {
    fn name_field(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let field = ds::text_field(
            ui,
            "Name",
            egui::TextEdit::singleline(&mut self.name)
                .char_limit(MAX_NAME_BYTES / 2)
                .hint_text("Winter test"),
            false,
        );
        if !self.focused {
            field.request_focus();
            self.focused = true;
        }
        field
    }

    /// The file for the name, and why it cannot be used.
    fn file(&self) -> (String, Option<&'static str>) {
        let file = page_file_name(&self.name);
        let problem = if self.name.trim().is_empty() {
            None
        } else if !canexus_project::valid_page_name(&file) {
            Some("The name needs at least one letter from A to Z")
        } else if parameter_sets::all().iter().any(|set| set.id == file) {
            Some("A parameter set with this name already exists")
        } else {
            None
        };
        (file, problem)
    }
}

pub(crate) fn entered(ui: &egui::Ui, field: &egui::Response) -> bool {
    field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
}

/// Lists the differences of two sets and copies marked values from one to the
/// other. It needs no ECU.
fn compare_dialog(
    ui: &egui::Ui,
    id: egui::Id,
    all: &[Arc<ParameterSet>],
    mut comparison: Comparison,
) -> Option<Comparison> {
    let mut open = true;
    let modal = ds::dialog(ui.ctx(), id, "Compare parameter sets", |ui| {
        design_system::native_scope(ui, |ui| {
            let width = (ui.ctx().content_rect().width() - 80.0).clamp(320.0, 680.0);
            ui.set_width(width);
            ui.horizontal_wrapped(|ui| {
                for (index, label) in ["First", "Second"].into_iter().enumerate() {
                    let known = find(all, &comparison.ids[index]);
                    let name = known.map_or("(deleted)", |set| set.name.as_str());
                    let ecu = known.map(|set| set.ecu.clone());
                    ds::combo(ui, ("set", index), label, &shortened(name), |ui| {
                        for set in all {
                            // Another ECU has other parameters.
                            if index == 1 && ecu.as_ref().is_some_and(|ecu| *ecu != set.ecu) {
                                continue;
                            }
                            ui.selectable_value(
                                &mut comparison.ids[index],
                                set.id.clone(),
                                &set.name,
                            );
                        }
                    });
                }
                ds::checkbox(ui, &mut comparison.everything, "Show equal values");
            });
            let sets = [0, 1].map(|index| find(all, &comparison.ids[index]).cloned());
            if let [Some(first), Some(second)] = sets {
                if first.ecu != second.ecu {
                    // The first set changed to another ECU; choose a partner.
                    if let Some(other) = all.iter().find(|set| set.ecu == first.ecu) {
                        comparison.ids[1].clone_from(&other.id);
                        ui.ctx().request_repaint();
                    }
                } else {
                    let names = [&first, &second].map(|set| shortened(&set.name));
                    let lines = comparison.lines(first, second);
                    let everything = comparison.everything;
                    differences(ui, &names, &lines, everything, &mut comparison.marked);
                    comparison.copy_buttons(ui, &names, &lines);
                }
            } else {
                ds::empty_state(ui, "A set was deleted. Choose another one.");
            }
            if safe_button(ui, "Close") {
                open = false;
            }
        });
    });
    (open && !modal.should_close()).then_some(comparison)
}

fn find<'a>(all: &'a [Arc<ParameterSet>], id: &str) -> Option<&'a Arc<ParameterSet>> {
    all.iter().find(|set| set.id == id)
}

impl Comparison {
    /// Compares again only when a set changed.
    fn lines(&mut self, first: Arc<ParameterSet>, second: Arc<ParameterSet>) -> Arc<[Line]> {
        if let Some(([a, b], lines)) = &self.result {
            if Arc::ptr_eq(a, &first) && Arc::ptr_eq(b, &second) {
                return Arc::clone(lines);
            }
        }
        let lines: Arc<[Line]> = parameter_sets::compare(&first, &second).into();
        self.result = Some(([first, second], Arc::clone(&lines)));
        self.marked.clear();
        lines
    }

    fn copy_buttons(&self, ui: &mut egui::Ui, names: &[String; 2], lines: &[Line]) {
        if let Some(problem) = parameter_sets::problem() {
            ds::status(ui, StatusKind::Error, &problem);
        }
        ui.horizontal_wrapped(|ui| {
            for from in [0, 1] {
                let paths: BTreeSet<String> = lines
                    .iter()
                    .filter(|line| line.copyable(from) && self.marked.contains(&line.path))
                    .map(|line| line.path.clone())
                    .collect();
                let [source, target] = [&names[from], &names[1 - from]];
                let label = match paths.len() {
                    0 => format!("Copy to “{target}”"),
                    count => format!("Copy {count} to “{target}”"),
                };
                let hover = if paths.is_empty() {
                    format!("Mark values of “{source}” first")
                } else {
                    format!("“{target}” takes the marked values of “{source}”")
                };
                let ready = !paths.is_empty();
                if ds::button(ui, ButtonKind::Secondary, &label, ready)
                    .on_hover_text(&hover)
                    .on_disabled_hover_text(&hover)
                    .clicked()
                {
                    let [from, to] = [from, 1 - from].map(|index| self.ids[index].clone());
                    parameter_sets::request(Request::Copy { from, to, paths });
                }
            }
        });
        ui.weak("Save Project applies the change to the project folder. The ECU keeps its values.");
    }
}

/// Check box without a visible text; `name` is for screen readers.
fn mark(ui: &mut egui::Ui, mut on: bool, name: &str) -> bool {
    let response = ds::checkbox(ui, &mut on, "");
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, name));
    on
}

fn differences(
    ui: &mut egui::Ui,
    names: &[String; 2],
    lines: &[Line],
    everything: bool,
    marked: &mut BTreeSet<String>,
) {
    let count = |relation| lines.iter().filter(|l| l.relation == relation).count();
    let differ = count(Relation::Differs);
    let only = names.each_ref().map(|name| format!("only in {name}"));
    ui.horizontal_wrapped(|ui| {
        let (kind, text) = match differ {
            0 => (StatusKind::Neutral, "No different values".to_owned()),
            1 => (StatusKind::Info, "1 value differs".to_owned()),
            _ => (StatusKind::Info, format!("{differ} values differ")),
        };
        ds::status(ui, kind, &text);
        for (relation, text) in [
            (Relation::Same, "equal"),
            (Relation::OnlyFirst, only[0].as_str()),
            (Relation::OnlySecond, only[1].as_str()),
        ] {
            let count = count(relation);
            if count > 0 {
                ui.weak(format!("{count} {text}"));
            }
        }
    });
    let shown: Vec<&Line> = lines
        .iter()
        .filter(|line| everything || line.relation != Relation::Same)
        .collect();
    let gap = 12.0;
    let tick = ui.spacing().icon_width;
    let value = ((ui.available_width() - 2.0 * gap) * 0.24).floor();
    let name = ui.available_width()
        - 2.0 * (value + gap)
        - (tick + gap)
        - ui.spacing().scroll.bar_width
        - gap;
    let height = ds::table_row_content_height(ui);
    let cell = |ui: &mut egui::Ui, width: f32, right: bool, text: egui::RichText, hover: &str| {
        let layout = if right {
            egui::Layout::right_to_left(egui::Align::Center)
        } else {
            egui::Layout::left_to_right(egui::Align::Center)
        };
        ui.allocate_ui_with_layout(egui::vec2(width, height), layout, |ui| {
            ui.set_min_size(egui::vec2(width, height));
            let label = ui.add(egui::Label::new(text).truncate());
            if !hover.is_empty() {
                label.on_hover_text(hover);
            }
        });
    };
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let small = |text: &str| {
            egui::RichText::new(text)
                .font(TypographyRole::LabelSm.font())
                .weak()
        };
        let copyable = |line: &Line| line.copyable(0) || line.copyable(1);
        // Room for a check box, also where a line has none.
        let place = |ui: &mut egui::Ui, content: &mut dyn FnMut(&mut egui::Ui)| {
            let size = egui::vec2(tick, height);
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(size, layout, |ui| {
                ui.set_min_size(size);
                content(ui);
            });
        };
        ui.horizontal(|ui| {
            place(ui, &mut |ui| {
                let mut possible = shown.iter().filter(|line| copyable(line)).peekable();
                if possible.peek().is_none() {
                    return;
                }
                let all = possible.all(|line| marked.contains(&line.path));
                if mark(ui, all, "Mark all differences") != all {
                    marked.clear();
                    if !all {
                        let paths = lines.iter().filter(|line| copyable(line));
                        marked.extend(paths.map(|line| line.path.clone()));
                    }
                }
            });
            cell(ui, name, false, small("Parameter"), "");
            cell(ui, value, true, small(&names[0]), "");
            cell(ui, value, true, small(&names[1]), "");
        });
        ui.separator();
        // A fixed height keeps the controls in place when the list changes.
        let room = (ui.ctx().content_rect().height() * 0.45).max(120.0);
        ui.allocate_ui(egui::vec2(ui.available_width(), room), |ui| {
            ui.set_min_height(room);
            if shown.is_empty() {
                ds::empty_state(ui, "The two sets are equal.");
                return;
            }
            let area = egui::ScrollArea::vertical().auto_shrink([false, false]);
            area.show_rows(ui, height, shown.len(), |ui, range| {
                for line in &shown[range] {
                    ui.horizontal(|ui| {
                        place(ui, &mut |ui| {
                            if !copyable(line) {
                                return;
                            }
                            let on = marked.contains(&line.path);
                            match (on, mark(ui, on, &format!("Mark {}", line.path))) {
                                (false, true) => {
                                    marked.insert(line.path.clone());
                                }
                                (true, false) => {
                                    marked.remove(&line.path);
                                }
                                _ => {}
                            }
                        });
                        cell(ui, name, false, egui::RichText::new(&line.path), &line.path);
                        let color = match line.relation {
                            Relation::Differs => StatusKind::Info.foreground(ui.visuals()),
                            _ => ui.visuals().text_color(),
                        };
                        for (index, text) in line.values.iter().enumerate() {
                            // Not by color alone.
                            let sign = if index == 1 && line.relation == Relation::Differs {
                                "≠ "
                            } else {
                                ""
                            };
                            let text = if text.is_empty() {
                                egui::RichText::new("–").weak()
                            } else {
                                egui::RichText::new(format!("{sign}{text}")).color(color)
                            };
                            let text = text.font(TypographyRole::MonoMd.font());
                            cell(ui, value, true, text, &line.values[index]);
                        }
                    });
                }
            });
        });
    });
}

/// `3 parameters, 1 array`.
fn content(set: &ParameterSet) -> String {
    let counted = |count: usize, noun: &str| match count {
        0 => None,
        1 => Some(format!("1 {noun}")),
        _ => Some(format!("{count} {noun}s")),
    };
    let parts: Vec<_> = [
        counted(set.values.len(), "parameter"),
        counted(set.arrays.len(), "array"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        "empty".to_owned()
    } else {
        parts.join(", ")
    }
}

/// Closes a dialog without a change. It has the keyboard focus if nothing else
/// has: without any focus, Escape does not reach the dialog.
pub(crate) fn safe_button(ui: &mut egui::Ui, label: &str) -> bool {
    let button = ds::button(ui, ButtonKind::Secondary, label, true);
    if ui.memory(|memory| memory.focused().is_none()) {
        button.request_focus();
    }
    button.clicked()
}

/// Asks before a change; `None` while the dialog stays open.
pub(crate) fn confirm(
    ctx: &egui::Context,
    id: egui::Id,
    title: &str,
    text: &str,
    action: &str,
    destructive: bool,
    possible: bool,
) -> Option<bool> {
    let mut answer = None;
    let modal = ds::dialog(ctx, id, title, |ui| {
        ui.set_max_width(420.0);
        ui.label(text);
        ui.weak("Save Project applies the change to the project folder.");
        ui.horizontal(|ui| {
            if safe_button(ui, "Cancel") {
                answer = Some(false);
            }
            let kind = if destructive {
                ButtonKind::Destructive
            } else {
                ButtonKind::Primary
            };
            if ds::button(ui, kind, action, possible).clicked() {
                answer = Some(true);
            }
        });
    });
    answer.or_else(|| modal.should_close().then_some(false))
}

fn left_out_text(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => " 1 is left out: read-only, ambiguous or without a current value.".to_owned(),
        _ => format!(" {count} are left out: read-only, ambiguous or without a current value."),
    }
}

fn shortened(name: &str) -> String {
    if name.chars().count() <= SHOWN_NAME_CHARS {
        return name.to_owned();
    }
    let start: String = name.chars().take(SHOWN_NAME_CHARS - 1).collect();
    format!("{}…", start.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_names_are_shortened() {
        assert_eq!(shortened("Winter"), "Winter");
        assert_eq!(shortened(&"ä".repeat(40)).chars().count(), 24);
    }
}
