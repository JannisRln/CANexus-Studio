//! Shortcut list of the application settings.

use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use super::{Custom, Keymap, Keys, Refused};
use crate::{
    command_palette::{self, Action, Entry},
    CommandId,
};

/// Presentation state; the keys belong to the draft of the settings.
#[derive(Default)]
pub(crate) struct Editor {
    query: String,
    /// The next combination goes to this command.
    waiting: Option<CommandId>,
    problem: Option<Problem>,
}

/// Why the last combination was not accepted.
enum Problem {
    /// No command can have it.
    Unusable,
    Refused(CommandId, Keys, Refused),
}

/// One press while a command waits for its key.
enum Press {
    Keys(Keys),
    Unusable,
    Clear,
    Cancel,
}

/// Ctrl, Shift, Alt and Super arrive as keys before the one they modify.
fn is_modifier(key: egui::Key) -> bool {
    use egui::Key;
    matches!(
        key,
        Key::ControlLeft
            | Key::ControlRight
            | Key::ShiftLeft
            | Key::ShiftRight
            | Key::AltLeft
            | Key::AltRight
            | Key::SuperLeft
            | Key::SuperRight
    )
}

/// Takes all keys from `input` and returns the first press.
fn take_press(input: &mut egui::InputState) -> Option<Press> {
    let mut press = None;
    input.events.retain(|event| {
        // The windowing layer turns these three into events of their own.
        let clipboard = |key| Some(Press::Keys(Keys::new(key, true, false)));
        let found = match event {
            egui::Event::Copy => clipboard(egui::Key::C),
            egui::Event::Cut => clipboard(egui::Key::X),
            egui::Event::Paste(_) => clipboard(egui::Key::V),
            egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } if !is_modifier(*key) => Some(match (Keys::of(*key, *modifiers), key) {
                (Some(keys), _) => Press::Keys(keys),
                (None, egui::Key::Escape) => Press::Cancel,
                (None, egui::Key::Delete | egui::Key::Backspace) => Press::Clear,
                (None, _) => Press::Unusable,
            }),
            egui::Event::Key { .. } | egui::Event::Text(_) => None,
            _ => return true,
        };
        if press.is_none() {
            press = found;
        }
        false
    });
    press
}

fn name(entries: &[Entry], id: CommandId) -> &str {
    entries
        .iter()
        .find(|entry| entry.action == Action::Command(id))
        .map_or("another command", |entry| &entry.label)
}

impl Editor {
    /// Whether the next key is meant for the editor, not for a command.
    pub(crate) fn waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Leaves the input mode, for a view that no longer shows the list.
    pub(crate) fn rest(&mut self) {
        self.waiting = None;
        self.problem = None;
    }

    fn accept(&mut self, id: CommandId, keys: Keys, result: Result<(), Refused>) {
        self.waiting = None;
        self.problem = result
            .err()
            .map(|refused| Problem::Refused(id, keys, refused));
    }

    fn read_key(&mut self, ui: &egui::Ui, custom: &mut Custom) {
        let Some(id) = self.waiting else { return };
        match ui.input_mut(take_press) {
            Some(Press::Keys(keys)) => {
                let result = custom.assign(id, keys);
                self.accept(id, keys, result);
            }
            Some(Press::Unusable) => self.problem = Some(Problem::Unusable),
            Some(Press::Clear) => {
                custom.clear(id);
                self.rest();
            }
            Some(Press::Cancel) => self.rest(),
            None => {}
        }
    }

    /// Below the row of its command, where the user looks.
    fn show_problem(
        &mut self,
        ui: &mut egui::Ui,
        row: CommandId,
        entries: &[Entry],
        custom: &mut Custom,
    ) {
        let warn = |ui: &mut egui::Ui, text: &str| {
            ds::status(ui, StatusKind::Warning, text);
        };
        match &self.problem {
            Some(Problem::Unusable) if self.waiting == Some(row) => {
                let text = "Use a function key, or Ctrl with a letter. Both also with Shift.";
                warn(ui, text);
            }
            Some(Problem::Refused(id, keys, Refused::Fixed(purpose))) if *id == row => {
                warn(ui, &format!("{keys} is reserved ({purpose})."));
            }
            Some(Problem::Refused(id, keys, Refused::Taken(other))) if *id == row => {
                let keys = *keys;
                let text = format!("{keys} is the key of {}.", name(entries, *other));
                ui.horizontal_wrapped(|ui| {
                    warn(ui, &text);
                    if ds::button(ui, ButtonKind::Secondary, "Use it here", true).clicked() {
                        custom.take_over(row, keys);
                        self.problem = None;
                    }
                });
            }
            _ => {}
        }
    }

    /// The list; changes only `custom`.
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, custom: &mut Custom) {
        self.read_key(ui, custom);
        ui.heading("Keyboard shortcuts");
        ui.label("Click a key to change it. Delete removes it, Esc keeps it.");
        ds::search_field(
            ui,
            "shortcut-search",
            "Find command",
            &mut self.query,
            "Command or key",
        );
        let mut entries = command_palette::command_entries(true, |_| None);
        entries.extend(command_palette::macro_entries(&custom.macros, |_| None));
        let keymap = Keymap::new(custom.clone());
        let query = self.query.trim().to_lowercase();
        let shown = |entry: &Entry| {
            let Action::Command(id) = entry.action else {
                return None;
            };
            let keys = keymap.keys(id).map(|keys| keys.to_string());
            let found = entry.label.to_lowercase().contains(&query)
                || entry.keywords.to_lowercase().contains(&query)
                || keys.as_deref().unwrap_or("").to_lowercase() == query;
            found.then_some((id, keys))
        };
        let mut rows: Vec<_> = entries
            .iter()
            .filter_map(|entry| Some((entry, shown(entry)?)))
            .collect();
        rows.sort_by_key(|(entry, _)| entry.category);
        if rows.is_empty() {
            ds::empty_state(ui, "No matching command.");
        }
        let mut section = None;
        for (entry, (id, keys)) in rows {
            if section != Some(entry.category) {
                section = Some(entry.category);
                crate::project_ui::section_label(ui, entry.category.label());
            }
            // The name of a macro can change, its place cannot be used twice.
            ui.push_id((id.name(), &entry.label), |ui| {
                self.row(ui, &entry.label, id, keys.as_deref(), custom);
                self.show_problem(ui, id, &entries, custom);
            });
        }
    }

    fn row(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        id: CommandId,
        keys: Option<&str>,
        custom: &mut Custom,
    ) {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // The space is always there, so the keys line up.
                let default = ui.add_enabled_ui(custom.changed(id), |ui| {
                    ds::button(ui, ButtonKind::Quiet, "Default", true)
                });
                let default = default
                    .inner
                    .on_hover_text("Use the key of the application");
                if default
                    .accessible_name(format!("Default key of {label}"))
                    .clicked()
                {
                    match custom.restore(id) {
                        Ok(()) => self.rest(),
                        Err((keys, refused)) => self.accept(id, keys, Err(refused)),
                    }
                }
                let waiting = self.waiting == Some(id);
                let text = if waiting {
                    "Press keys\u{2026}"
                } else {
                    keys.unwrap_or("None")
                };
                let kind = if waiting {
                    ButtonKind::Primary
                } else {
                    ButtonKind::Secondary
                };
                let button = ds::button(ui, kind, text, true);
                let described = format!("Key of {label}: {text}");
                if button.accessible_name(described).clicked() {
                    self.problem = None;
                    self.waiting = (!waiting).then_some(id);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(label).truncate());
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::key_event;
    use egui::{Key, Modifiers};

    const RECORD: CommandId = CommandId::StartRecording;

    fn press(editor: &mut Editor, custom: &mut Custom, events: Vec<egui::Event>) {
        // A new context has no held key from the previous press.
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| editor.show(ui, custom));
        output.textures_delta.clear();
    }

    #[test]
    fn a_press_gives_the_waiting_command_its_key() {
        let (mut editor, mut custom) = (Editor::default(), Custom::default());
        editor.waiting = Some(RECORD);
        // A letter alone types; the editor keeps waiting and says what works.
        let letter = vec![key_event(Key::R, Modifiers::NONE)];
        press(&mut editor, &mut custom, letter);
        assert!(editor.waiting() && matches!(editor.problem, Some(Problem::Unusable)));

        // The modifier itself is a key event, often in the same frame.
        let ctrl = key_event(Key::ControlLeft, Modifiers::COMMAND);
        let good = vec![ctrl, key_event(Key::R, Modifiers::COMMAND)];
        press(&mut editor, &mut custom, good);
        assert!(!editor.waiting() && editor.problem.is_none());
        let keys = |custom: &Custom| Keymap::new(custom.clone()).keys(RECORD);
        assert_eq!(keys(&custom).unwrap().to_string(), "Ctrl+R");
        // Without a waiting command nothing changes.
        let other = vec![key_event(Key::F7, Modifiers::NONE)];
        press(&mut editor, &mut custom, other);
        assert_eq!(keys(&custom).unwrap().to_string(), "Ctrl+R");

        editor.waiting = Some(RECORD);
        press(&mut editor, &mut custom, vec![egui::Event::Copy]);
        assert!(matches!(
            editor.problem,
            Some(Problem::Refused(RECORD, _, Refused::Fixed(_)))
        ));
        editor.waiting = Some(RECORD);
        let escape = vec![key_event(Key::Escape, Modifiers::NONE)];
        press(&mut editor, &mut custom, escape);
        assert_eq!(keys(&custom).unwrap().to_string(), "Ctrl+R");
        editor.waiting = Some(RECORD);
        let delete = vec![key_event(Key::Delete, Modifiers::NONE)];
        press(&mut editor, &mut custom, delete);
        assert_eq!(keys(&custom), None);
        assert_eq!(custom, Custom::default());
    }
}
