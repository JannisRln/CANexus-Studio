//! Window that adds or changes one computed signal (REQ-SIG-013).

use canexus_core::measurement::formula::{valid_input_name, MAX_FORMULA_INPUTS};
use canexus_project::computed_definition::{
    ComputedDefinition, ComputedInput, MAX_NAME_CHARS, MAX_UNIT_CHARS,
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
};
use eframe::egui;

use super::{short_name, Check, ComputedSignals, Resolve};
use crate::{
    channel_names,
    plot::SignalBinding,
    toolbar_icons::{compact_icon, ToolbarIcon},
};

const SCRIPT: &str = "The script runs during a measurement or in a replay with scripts. \
    In a handler, the value gets the time of the event. Only one script at a time can \
    set the signal. It has no value while no script does.";

const FUNCTIONS: &str = "Operators: + - * / % ^, comparisons < <= > >= == != (1 or 0), \
    and, or, not.\n\
    Functions: if(condition, then, else), min(…), max(…), abs, sqrt, exp, ln, log10, \
    sin, cos, tan, asin, acos, atan, atan2(y, x), pow(x, y), floor, ceil, round.\n\
    Constant: pi. Angles are in radians. Numbers have a decimal point.\n\
    A new value appears whenever one of the signals has one. An invalid, stale or \
    missing signal gives no value.";

/// Width of the names in the formula.
const NAME_WIDTH: f32 = 160.0;

/// One signal of the formula.
struct Row {
    /// Its name in the formula.
    name: String,
    /// The name as typed, which may not be usable yet.
    typed: String,
    input: ComputedInput,
}

/// The open editor.
pub(crate) struct Editor {
    /// File of the signal, or none for a new one.
    id: Option<String>,
    name: String,
    unit: String,
    /// A script sets the value; the formula is only kept for changing back.
    script: bool,
    formula: String,
    rows: Vec<Row>,
    /// Character of the formula where a signal is inserted.
    cursor: usize,
    /// The content last checked, with the result.
    checked: Option<(ComputedDefinition, Check)>,
    focus: bool,
    /// A signal was inserted: go on typing behind it.
    continue_typing: bool,
    /// The signals of the project changed since the last check.
    pub(crate) outdated: bool,
}

/// What the window asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) close: bool,
    /// The signals changed and have to be checked again.
    pub(crate) changed: bool,
    /// Open the picker for signals.
    pub(crate) pick: bool,
}

impl Editor {
    pub(crate) fn new() -> Self {
        Self {
            id: None,
            name: String::new(),
            unit: String::new(),
            script: false,
            formula: String::new(),
            rows: Vec::new(),
            cursor: 0,
            checked: None,
            focus: true,
            continue_typing: false,
            outdated: false,
        }
    }

    pub(crate) fn open(definition: &ComputedDefinition) -> Self {
        let rows = definition.inputs.iter().map(|(name, input)| Row {
            name: name.clone(),
            typed: name.clone(),
            input: input.clone(),
        });
        Self {
            id: Some(definition.id.clone()),
            name: definition.name.clone(),
            unit: definition.unit.clone(),
            script: definition.script,
            formula: definition.formula.clone(),
            rows: rows.collect(),
            cursor: definition.formula.chars().count(),
            ..Self::new()
        }
    }

    /// File of the edited signal.
    pub(crate) fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub(crate) fn inputs(&self) -> impl Iterator<Item = &ComputedInput> {
        self.rows.iter().map(|row| &row.input)
    }

    fn definition(&self, id: String) -> ComputedDefinition {
        if self.script {
            return ComputedDefinition {
                unit: self.unit.trim().to_owned(),
                script: true,
                ..ComputedDefinition::new(id, self.name.trim())
            };
        }
        // Signals that are listed but not used are not saved.
        let used = names_in(&self.formula);
        let rows = self.rows.iter();
        let rows = rows.filter(|row| used.contains(&row.name.as_str()));
        ComputedDefinition {
            unit: self.unit.trim().to_owned(),
            formula: self.formula.trim().to_owned(),
            inputs: rows
                .map(|row| (row.name.clone(), row.input.clone()))
                .collect(),
            ..ComputedDefinition::new(id, self.name.trim())
        }
    }

    /// Adds a signal and writes its name into the formula.
    pub(crate) fn add(
        &mut self,
        signals: &ComputedSignals,
        binding: &SignalBinding,
    ) -> Result<(), String> {
        let input = signals.input_of(binding)?;
        let known = self.rows.iter().find(|row| row.input == input);
        let name = match known {
            Some(row) => row.name.clone(),
            None if self.rows.len() >= MAX_FORMULA_INPUTS => {
                return Err(format!(
                    "A formula uses at most {MAX_FORMULA_INPUTS} signals"
                ));
            }
            None => {
                let wanted = match &input {
                    ComputedInput::Computed { id } => signals.name(id).unwrap_or(id).to_owned(),
                    input => short_name(input),
                };
                let name = free_name(&wanted, |name| self.rows.iter().any(|row| row.name == name));
                self.rows.push(Row {
                    typed: name.clone(),
                    name: name.clone(),
                    input,
                });
                name
            }
        };
        self.insert(&name);
        self.continue_typing = true;
        Ok(())
    }

    fn insert(&mut self, text: &str) {
        let chars: Vec<char> = self.formula.chars().collect();
        let (before, after) = chars.split_at(self.cursor.min(chars.len()));
        let apart = |c: Option<&char>| c.is_some_and(|c| !c.is_whitespace() && !"()".contains(*c));
        let mut new: String = before.iter().collect();
        if apart(before.last()) {
            new.push(' ');
        }
        new.push_str(text);
        self.cursor = new.chars().count();
        if apart(after.first()) {
            new.push(' ');
        }
        new.extend(after);
        self.formula = new;
    }

    /// Draws the window.
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        signals: &mut ComputedSignals,
        resolve: Resolve<'_>,
    ) -> Answer {
        let mut answer = Answer::default();
        let mut open = true;
        let title = match self.id {
            Some(_) => "Change computed signal",
            None => "New computed signal",
        };
        egui::Window::new(title)
            .id(egui::Id::unique("computed-signal-editor"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_width(520.0)
            .show(ctx, |ui| {
                design_system::native_scope(ui, |ui| {
                    self.contents(ui, signals, resolve, &mut answer);
                });
            });
        answer.close |= !open;
        answer
    }

    fn contents(
        &mut self,
        ui: &mut egui::Ui,
        signals: &mut ComputedSignals,
        resolve: Resolve<'_>,
        answer: &mut Answer,
    ) {
        ui.horizontal(|ui| {
            let edit = ds::line_edit(&mut self.name)
                .char_limit(MAX_NAME_CHARS)
                .hint_text("for example Engine power")
                .desired_width(240.0);
            let name = ds::text_field(ui, "Name", edit, false);
            if std::mem::take(&mut self.focus) {
                name.request_focus();
            }
            let edit = ds::line_edit(&mut self.unit)
                .char_limit(MAX_UNIT_CHARS)
                .hint_text("none")
                .desired_width(80.0);
            ds::text_field(ui, "Unit", edit, false);
        });
        ui.horizontal(|ui| {
            ui.strong("Value from");
            ds::radio(ui, &mut self.script, false, "Formula");
            ds::radio(ui, &mut self.script, true, "Script");
        });
        if self.script {
            self.script_ui(ui);
        } else {
            self.formula_ui(ui, signals, resolve, answer);
        }

        let definition = self.definition(match &self.id {
            Some(id) => id.clone(),
            None => signals.free_id(&self.name),
        });
        let known = self.checked.as_ref();
        let known = known.filter(|(checked, _)| *checked == definition && !self.outdated);
        let check = match known {
            Some((_, check)) => check.clone(),
            None => {
                let check = signals.check_one(&definition, resolve);
                self.outdated = false;
                self.checked = Some((definition.clone(), check.clone()));
                check
            }
        };
        let empty = definition.formula.is_empty() && !definition.script;
        // Without a name there is nothing to check yet.
        let error = check.error.as_ref();
        let unnamed = definition.script && definition.name.is_empty();
        if let Some(error) = error.filter(|_| !empty && !unnamed) {
            ds::status(ui, StatusKind::Error, error);
        }
        if let Some(warning) = &check.warning {
            ds::status(ui, StatusKind::Warning, warning);
        }
        ui.separator();
        ui.horizontal(|ui| {
            let missing = if definition.name.is_empty() {
                Some("Enter a name")
            } else if empty {
                Some("Enter a formula")
            } else {
                check.wrong.then_some("The formula has an error")
            };
            if ds::button(ui, ButtonKind::Primary, "Apply", missing.is_none())
                .on_disabled_hover_text(missing.unwrap_or_default())
                .on_hover_text("Save the project to keep it")
                .clicked()
            {
                signals.put(definition);
                answer.changed = true;
                answer.close = true;
            }
            if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked()
                || ui.input(|input| input.key_pressed(egui::Key::Escape))
            {
                answer.close = true;
            }
            if let Some(id) = &self.id {
                if ds::button(ui, ButtonKind::Destructive, "Delete", true).clicked() {
                    signals.delete(id);
                    answer.changed = true;
                    answer.close = true;
                }
            }
        });
    }

    /// Shows how a script sets the signal.
    fn script_ui(&self, ui: &mut egui::Ui) {
        let name = match self.name.trim() {
            "" => "Name",
            name => name,
        };
        // A JSON string is also one of Python.
        let name = serde_json::Value::from(name);
        let line = format!("canexus.set_signal({name}, value)");
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(egui::RichText::new(&line).monospace()).selectable(true));
            if ds::button(ui, ButtonKind::Secondary, "Copy", true).clicked() {
                ui.ctx().copy_text(line);
            }
        });
        ui.label(SCRIPT);
    }

    fn formula_ui(
        &mut self,
        ui: &mut egui::Ui,
        signals: &ComputedSignals,
        resolve: Resolve<'_>,
        answer: &mut Answer,
    ) {
        ui.horizontal(|ui| {
            ui.strong("Signals");
            answer.pick = ds::button(ui, ButtonKind::Secondary, "+ Signal", true)
                .on_hover_text("Choose a signal and write it into the formula")
                .clicked();
        });
        self.rows_ui(ui, signals, resolve);
        let label = ui.strong("Formula");
        let field = ui.scope_id().with("formula");
        if std::mem::take(&mut self.continue_typing) {
            use egui::text::{CCursor, CCursorRange};
            let mut state = egui::TextEdit::load_state(ui.ctx(), field).unwrap_or_default();
            let cursor = CCursorRange::one(CCursor::new(self.cursor));
            state.cursor.set_char_range(Some(cursor));
            egui::TextEdit::store_state(ui.ctx(), field, state);
            ui.memory_mut(|memory| memory.request_focus(field));
        }
        let output = egui::TextEdit::multiline(&mut self.formula)
            .id(field)
            .font(egui::TextStyle::Monospace)
            .hint_text("for example torque * speed / 9550")
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .show(ui);
        output.response.response.labelled_by(label.id);
        if let Some(range) = output.cursor_range {
            self.cursor = range.primary.index.0;
        }
        egui::CollapsingHeader::new("Operators and functions")
            .default_open(false)
            .show(ui, |ui| ui.label(FUNCTIONS));
    }

    /// Whether the signal at `index` can have this name.
    fn usable(&self, index: usize, name: &str) -> bool {
        let mut rows = self.rows.iter().enumerate();
        valid_input_name(name) && !rows.any(|(other, row)| other != index && row.name == name)
    }

    fn rows_ui(&mut self, ui: &mut egui::Ui, signals: &ComputedSignals, resolve: Resolve<'_>) {
        if self.rows.is_empty() {
            ds::empty_state(ui, "No signal yet. Add the signals to calculate with.");
            return;
        }
        let used: Vec<String> = names_in(&self.formula)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut remove = None;
        for index in 0..self.rows.len() {
            let wrong = !self.usable(index, &self.rows[index].typed);
            let binding = signals.binding_of(&self.rows[index].input);
            let mut place = match &self.rows[index].input {
                ComputedInput::Computed { id } => {
                    format!("Computed · {}", signals.name(id).unwrap_or(id))
                }
                ComputedInput::Dbc(dbc) => {
                    let channel = match &binding {
                        SignalBinding::Dbc(dbc) => dbc.channel,
                        _ => None,
                    };
                    let channel = channel.map_or("all channels".into(), channel_names::label);
                    format!("{} · {channel} · {}", dbc.signal, dbc.path)
                }
                _ => binding.label(),
            };
            let unit = resolve(&binding).map(|meta| meta.unit).unwrap_or_default();
            if !unit.is_empty() {
                place = format!("[{unit}] {place}");
            }
            let mut typed = self.rows[index].typed.clone();
            ui.horizontal(|ui| {
                let response = ui
                    .scope(|ui| {
                        if wrong {
                            ds::mark_invalid(ui);
                        }
                        let size = egui::vec2(NAME_WIDTH, ui.spacing().interact_size.y);
                        ui.add_sized(size, ds::line_edit(&mut typed))
                    })
                    .inner;
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::TextInput,
                        true,
                        format!("Name in the formula for {place}"),
                    )
                });
                if wrong {
                    response.clone().on_hover_text(
                        "Use letters, digits and _ and no name of a function or other signal",
                    );
                }
                if response.changed() {
                    if self.usable(index, &typed) {
                        let old = std::mem::replace(&mut self.rows[index].name, typed.clone());
                        self.formula = renamed(&self.formula, &old, &typed);
                    }
                    self.rows[index].typed = typed;
                }
                let end = egui::Layout::right_to_left(egui::Align::Center);
                ui.with_layout(end, |ui| {
                    let label = format!("Remove {}", self.rows[index].name);
                    if compact_icon(ui, ToolbarIcon::Delete, &label, &label).clicked() {
                        remove = Some(index);
                    }
                    if !used.contains(&self.rows[index].name) {
                        ui.weak("not used");
                    }
                    let start = egui::Layout::left_to_right(egui::Align::Center);
                    ui.with_layout(start, |ui| {
                        ui.add(egui::Label::new(&place).truncate())
                            .on_hover_text(&place);
                    });
                });
            });
        }
        if let Some(index) = remove {
            self.rows.remove(index);
        }
    }
}

/// Splits a formula into names and the text between them.
fn pieces(formula: &str) -> Vec<(&str, bool)> {
    let part = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    let mut pieces = Vec::new();
    let mut rest = formula;
    while let Some(first) = rest.chars().next() {
        let word = part(first);
        let end = rest.find(|c| part(c) != word).unwrap_or(rest.len());
        let (piece, later) = rest.split_at(end);
        // `1e3` is a number.
        let name = word && !first.is_ascii_digit() && first != '.';
        pieces.push((piece, name));
        rest = later;
    }
    pieces
}

fn names_in(formula: &str) -> Vec<&str> {
    let pieces = pieces(formula).into_iter();
    pieces
        .filter_map(|(piece, name)| name.then_some(piece))
        .collect()
}

fn renamed(formula: &str, from: &str, to: &str) -> String {
    pieces(formula)
        .into_iter()
        .map(|(piece, name)| if name && piece == from { to } else { piece })
        .collect()
}

/// A usable name for a signal called `wanted`.
fn free_name(wanted: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut stem = String::new();
    for c in wanted.chars().take(40) {
        if c.is_alphanumeric() || c == '_' {
            stem.push(c);
        } else if !stem.ends_with('_') {
            stem.push('_');
        }
    }
    let mut stem = stem.trim_end_matches('_').to_owned();
    if !valid_input_name(&stem) {
        stem = format!("s_{stem}");
    }
    let mut name = stem.clone();
    let mut number = 1;
    while taken(&name) {
        number += 1;
        name = format!("{stem}_{number}");
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_renamed_only_as_whole_words() {
        let formula = "a + ab * 1e3 - min(a, a_1)/a";
        assert_eq!(
            renamed(formula, "a", "xy"),
            "xy + ab * 1e3 - min(xy, a_1)/xy"
        );
        assert_eq!(renamed("2e", "e", "x"), "2e");
        assert_eq!(names_in(formula), ["a", "ab", "min", "a", "a_1", "a"]);
    }

    #[test]
    fn a_signal_name_becomes_usable_in_a_formula() {
        let taken = |name: &str| name == "speed" || name == "speed_2";
        for (wanted, name) in [
            ("Torque", "Torque"),
            ("speed", "speed_3"),
            ("engine.rpm[2]", "engine_rpm_2"),
            ("2nd gear", "s_2nd_gear"),
            ("min", "s_min"),
            ("", "s_"),
            ("Öl °C", "Öl_C"),
        ] {
            assert_eq!(free_name(wanted, taken), name);
            assert!(valid_input_name(name));
        }
    }

    #[test]
    fn a_signal_is_written_where_the_cursor_was() {
        let mut editor = Editor::new();
        editor.formula = "(a+b)".into();
        editor.cursor = 3;
        editor.insert("speed");
        assert_eq!(editor.formula, "(a+ speed b)");
        editor.cursor = 1;
        editor.insert("x");
        assert_eq!(editor.formula, "(x a+ speed b)");
        editor.formula.clear();
        editor.insert("x");
        assert_eq!((editor.formula.as_str(), editor.cursor), ("x", 1));
    }
}
