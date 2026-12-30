//! Macro list of the application settings.

use canexus_studio::design_system::components::{self as ds, ButtonKind};
use eframe::egui;

use super::{Macro, Step, MAX_MACROS, MAX_NAME_CHARS, MAX_STEPS, MAX_WAIT_MS};
use crate::{
    command_palette::{self, Action, Entry},
    project_ui::section_label,
    CommandId,
};

/// Presentation state; the macros belong to the draft of the settings.
#[derive(Default)]
pub(crate) struct Editor {
    selected: usize,
}

/// Change of the order or number of steps, applied after they were drawn.
enum Change {
    Swap(usize, usize),
    Remove(usize),
}

fn command(entry: &Entry) -> Option<CommandId> {
    match entry.action {
        Action::Command(id) if super::usable(id) => Some(id),
        _ => None,
    }
}

fn free_name(macros: &[Macro]) -> String {
    (1..)
        .map(|number| format!("Macro {number}"))
        .find(|name| macros.iter().all(|item| item.name != *name))
        .unwrap_or_default()
}

fn command_choice(ui: &mut egui::Ui, name: &mut String, entries: &[Entry], number: usize) {
    let known = |entry: &&Entry| command(entry).is_some_and(|id| id.name() == name.as_str());
    let shown = entries
        .iter()
        .find(known)
        .map_or_else(|| format!("Unknown: {name}"), |entry| entry.label.clone());
    let response = egui::ComboBox::from_id_salt("command")
        .width(280.0)
        .selected_text(shown)
        .show_ui(ui, |ui| {
            let mut section = None;
            for entry in entries {
                let Some(id) = command(entry) else { continue };
                if section != Some(entry.category) {
                    section = Some(entry.category);
                    section_label(ui, entry.category.label());
                }
                if ui
                    .selectable_label(id.name() == name.as_str(), &entry.label)
                    .clicked()
                {
                    id.name().clone_into(name);
                }
            }
        });
    response
        .response
        .accessible_name(format!("Command of step {number}"));
}

fn steps(ui: &mut egui::Ui, steps: &mut Vec<Step>, entries: &[Entry]) {
    let count = steps.len();
    let mut change = None;
    for (index, step) in steps.iter_mut().enumerate() {
        let number = index + 1;
        ui.push_id(index, |ui| {
            ui.horizontal(|ui| {
                ui.label(format!("{number}."));
                match step {
                    Step::Run(name) => command_choice(ui, name, entries, number),
                    Step::WaitMs(ms) => {
                        let mut seconds = f64::from(*ms) / 1000.0;
                        let field = egui::DragValue::new(&mut seconds)
                            .range(0.0..=f64::from(MAX_WAIT_MS) / 1000.0)
                            .speed(0.1)
                            .max_decimals(1)
                            .suffix(" s");
                        if ds::numeric_field(ui, "Wait", field).changed() {
                            *ms = (seconds * 1000.0).round() as u32;
                        }
                    }
                }
                let mut button = |ui: &mut egui::Ui, label: &str, enabled, result| {
                    let response = ds::button(ui, ButtonKind::Quiet, label, enabled);
                    let name = format!("{label} step {number}");
                    if response.accessible_name(name).clicked() {
                        change = Some(result);
                    }
                };
                let up = Change::Swap(index, index.saturating_sub(1));
                button(ui, "Earlier", index > 0, up);
                let down = Change::Swap(index, index + 1);
                button(ui, "Later", index + 1 < count, down);
                button(ui, "Remove", true, Change::Remove(index));
            });
        });
    }
    match change {
        Some(Change::Swap(from, to)) => steps.swap(from, to),
        Some(Change::Remove(index)) => {
            steps.remove(index);
        }
        None => {}
    }
}

impl Editor {
    /// Adds a copy of a macro, under a free name and without a key, and shows
    /// it.
    pub(crate) fn add_copy(&mut self, macros: &mut Vec<Macro>, item: &Macro) {
        let taken = |name: &str| {
            let same = |other: &Macro| other.name.trim().to_lowercase() == name.to_lowercase();
            macros.iter().any(same)
        };
        let base = item.name.trim();
        let numbered = (2..).map(|number| {
            let end = format!(" {number}");
            let room = MAX_NAME_CHARS - end.chars().count();
            base.chars().take(room).collect::<String>() + &end
        });
        let name = std::iter::once(base.to_owned())
            .chain(numbered)
            .find(|name| !taken(name))
            .unwrap_or_default();
        self.selected = macros.len();
        macros.push(Macro {
            name,
            keys: None,
            steps: item.steps.clone(),
        });
    }

    /// The editor; changes only `macros`.
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, macros: &mut Vec<Macro>) {
        ui.heading("Macros");
        ui.label("A macro runs commands one after the other, with the same checks as the menu.");
        self.selected = self.selected.min(macros.len().saturating_sub(1));
        ui.horizontal_wrapped(|ui| {
            if let Some(current) = macros.get(self.selected) {
                ds::combo(ui, "macro-choice", "Macro", &current.name, |ui| {
                    for (index, item) in macros.iter().enumerate() {
                        ui.selectable_value(&mut self.selected, index, &item.name);
                    }
                });
            }
            let room = macros.len() < MAX_MACROS;
            if ds::button(ui, ButtonKind::Secondary, "New macro", room).clicked() {
                let name = free_name(macros);
                self.selected = macros.len();
                let first = CommandId::StartCapture.name().to_owned();
                macros.push(Macro {
                    name,
                    keys: None,
                    steps: vec![Step::Run(first)],
                });
            }
            let some = !macros.is_empty();
            if some && ds::button(ui, ButtonKind::Quiet, "Delete macro", true).clicked() {
                macros.remove(self.selected);
                self.selected = self.selected.saturating_sub(1);
            }
        });
        let Some(item) = macros.get_mut(self.selected) else {
            ds::empty_state(ui, "No macros yet.");
            return;
        };
        let invalid = item.name.trim().is_empty();
        ui.horizontal(|ui| {
            let field = ds::line_edit(&mut item.name)
                .char_limit(MAX_NAME_CHARS)
                .hint_text("Name in menus");
            ds::text_field(ui, "Name", field, invalid);
        });
        section_label(ui, "Steps");
        let mut entries = command_palette::command_entries(true, |_| None);
        entries.sort_by_key(|entry| entry.category);
        steps(ui, &mut item.steps, &entries);
        ui.horizontal_wrapped(|ui| {
            let room = item.steps.len() < MAX_STEPS;
            if ds::button(ui, ButtonKind::Secondary, "Add command", room).clicked() {
                let next = CommandId::StartRecording.name().to_owned();
                item.steps.push(Step::Run(next));
            }
            if ds::button(ui, ButtonKind::Secondary, "Add wait", room).clicked() {
                item.steps.push(Step::WaitMs(1_000));
            }
        });
        ui.small(
            "A step waits up to 30 s until its command is possible. A key can be set under Keyboard.",
        );
    }
}
