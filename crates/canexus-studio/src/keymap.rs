//! Keyboard shortcuts of the registered commands (REQ-CMD-001/003).
//!
//! Every command has at most one key. The user changes it in the application
//! settings; the file keeps only the differences from the defaults. A key that
//! a view handles itself cannot be given to a command, so a key never has two
//! meanings.
//!
//! Each native window has its own key input, but only the main window runs
//! commands. Every window therefore notes the pressed command, and the main
//! window takes it and runs it through the shared checks.

pub(crate) mod editor;

use std::{
    collections::BTreeMap,
    fmt,
    str::FromStr,
    sync::{Arc, LazyLock},
};

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{macros::Macro, CommandId, COMMANDS};

/// A function key, or Ctrl with a letter; both also with Shift.
///
/// Ctrl+Alt is left out because it is `AltGr`, which types characters on many
/// keyboards. Digits and signs are left out because their place and their
/// Shift level depend on the keyboard layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Keys {
    key: egui::Key,
    ctrl: bool,
    shift: bool,
}

/// F1 to F35.
fn is_function(key: egui::Key) -> bool {
    key.name()
        .strip_prefix('F')
        .is_some_and(|number| number.parse::<u8>().is_ok())
}

fn is_letter(key: egui::Key) -> bool {
    matches!(key.name().as_bytes(), [b'A'..=b'Z'])
}

impl Keys {
    pub(crate) const fn new(key: egui::Key, ctrl: bool, shift: bool) -> Self {
        Self { key, ctrl, shift }
    }

    /// The combination of a key event, if a command can have it.
    pub(crate) fn of(key: egui::Key, modifiers: egui::Modifiers) -> Option<Self> {
        let ctrl = modifiers.ctrl || modifiers.command;
        let usable = is_function(key) || (ctrl && is_letter(key));
        (usable && !modifiers.alt).then(|| Self::new(key, ctrl, modifiers.shift))
    }

    /// The view function that always has this key.
    pub(crate) fn fixed_use(self) -> Option<&'static str> {
        use egui::Key;
        Some(match (self.key, self.ctrl, self.shift) {
            (Key::A, true, false) => "select all",
            (Key::C | Key::X | Key::V, true, false) => "copy, cut and paste",
            (Key::Z | Key::Y, true, false) | (Key::Z, true, true) => "undo and redo",
            (Key::K, true, false) => "the command palette",
            (Key::B, true, false) => "a bookmark in the Trace",
            (Key::F, true, false) | (Key::F3, false, _) => "find in the Trace",
            (Key::E, true, true) => "folding the Symbol Explorer",
            (Key::F2, false, false) => "editing a table cell",
            (Key::F10, false, true) => "the filter of a column",
            (Key::Q, true, _) => "closing the application",
            // Taken by the UI library before the application sees it.
            (Key::F6, _, _) => "moving between the areas of a window",
            _ => return None,
        })
    }
}

impl fmt::Display for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ctrl = if self.ctrl { "Ctrl+" } else { "" };
        let shift = if self.shift { "Shift+" } else { "" };
        write!(f, "{ctrl}{shift}{}", self.key.name())
    }
}

impl FromStr for Keys {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (rest, ctrl) = match text.strip_prefix("Ctrl+") {
            Some(rest) => (rest, true),
            None => (text, false),
        };
        let (name, shift) = match rest.strip_prefix("Shift+") {
            Some(name) => (name, true),
            None => (rest, false),
        };
        egui::Key::from_name(name)
            .map(|key| Self::new(key, ctrl, shift))
            // Only the spelling that is written, without aliases.
            .filter(|keys| is_function(keys.key) || (ctrl && is_letter(keys.key)))
            .filter(|keys| keys.to_string() == text)
            .ok_or_else(|| format!("Unknown key combination {text:?}"))
    }
}

impl TryFrom<String> for Keys {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Keys> for String {
    fn from(keys: Keys) -> Self {
        keys.to_string()
    }
}

/// What the user changed about commands.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Custom {
    /// Changed keys by the stable name of the command; `None` takes the key
    /// away. Unknown names of another build are kept and unused.
    keys: BTreeMap<String, Option<Keys>>,
    /// Macros, which hold their own keys.
    pub(crate) macros: Vec<Macro>,
}

fn default_keys(id: CommandId) -> Option<Keys> {
    use egui::Key;
    Some(match id {
        CommandId::StartCapture => Keys::new(Key::F9, false, false),
        CommandId::StopCapture => Keys::new(Key::F9, false, true),
        CommandId::SaveLayout => Keys::new(Key::S, true, false),
        CommandId::NewProject => Keys::new(Key::N, true, false),
        CommandId::OpenProject => Keys::new(Key::O, true, false),
        _ => return None,
    })
}

/// Why a command did not get a key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refused {
    /// A view always has the key, for this.
    Fixed(&'static str),
    /// Another command has it.
    Taken(CommandId),
}

impl Custom {
    fn put(&mut self, id: CommandId, keys: Option<Keys>) {
        if let CommandId::Macro(index) = id {
            if let Some(item) = self.macros.get_mut(usize::from(index)) {
                item.keys = keys;
            }
        } else if keys == default_keys(id) {
            self.keys.remove(id.name());
        } else {
            self.keys.insert(id.name().to_owned(), keys);
        }
    }

    /// Whether the command does not have its default key.
    pub(crate) fn changed(&self, id: CommandId) -> bool {
        match id {
            CommandId::Macro(index) => self
                .macros
                .get(usize::from(index))
                .is_some_and(|item| item.keys.is_some()),
            _ => self.keys.contains_key(id.name()),
        }
    }

    /// Gives `keys` to a command, unless they already have a use.
    pub(crate) fn assign(&mut self, id: CommandId, keys: Keys) -> Result<(), Refused> {
        if let Some(purpose) = keys.fixed_use() {
            return Err(Refused::Fixed(purpose));
        }
        match Keymap::new(self.clone()).command(keys) {
            Some(other) if other != id => Err(Refused::Taken(other)),
            _ => {
                self.put(id, Some(keys));
                Ok(())
            }
        }
    }

    /// Gives `keys` to a command and takes them from the one that has them.
    pub(crate) fn take_over(&mut self, id: CommandId, keys: Keys) {
        if let Err(Refused::Taken(other)) = self.assign(id, keys) {
            self.put(other, None);
            let _ = self.assign(id, keys);
        }
    }

    pub(crate) fn clear(&mut self, id: CommandId) {
        self.put(id, None);
    }

    /// Default keys of the command, if it has any.
    pub(crate) fn restore(&mut self, id: CommandId) -> Result<(), (Keys, Refused)> {
        match default_keys(id) {
            Some(keys) => self.assign(id, keys).map_err(|refused| (keys, refused)),
            None => {
                self.clear(id);
                Ok(())
            }
        }
    }
}

/// The keys in effect.
pub(crate) struct Keymap {
    custom: Custom,
    bindings: Vec<(Keys, CommandId)>,
}

impl Keymap {
    /// Changed keys come before default ones, then the order of the commands
    /// decides. A file with a key used twice thus always has the same result.
    pub(crate) fn new(custom: Custom) -> Self {
        let mut bindings: Vec<(Keys, CommandId)> = Vec::new();
        let changed = COMMANDS.iter().filter_map(|command| {
            let keys = (*custom.keys.get(command.name)?)?;
            Some((keys, command.id))
        });
        let defaults = COMMANDS
            .iter()
            .filter(|command| !custom.keys.contains_key(command.name))
            .filter_map(|command| Some((default_keys(command.id)?, command.id)));
        let macros = (0..)
            .zip(&custom.macros)
            .filter_map(|(index, item)| Some((item.keys?, CommandId::Macro(index))));
        for (keys, id) in changed.chain(macros).chain(defaults) {
            if keys.fixed_use().is_none() && bindings.iter().all(|(used, _)| *used != keys) {
                bindings.push((keys, id));
            }
        }
        Self { custom, bindings }
    }

    pub(crate) fn macros(&self) -> &[Macro] {
        &self.custom.macros
    }

    pub(crate) fn command(&self, keys: Keys) -> Option<CommandId> {
        let mut bindings = self.bindings.iter();
        bindings.find(|(used, _)| *used == keys).map(|(_, id)| *id)
    }

    pub(crate) fn keys(&self, id: CommandId) -> Option<Keys> {
        let mut bindings = self.bindings.iter();
        bindings
            .find(|(_, used)| *used == id)
            .map(|(keys, _)| *keys)
    }
}

fn keymap_slot() -> egui::Id {
    egui::Id::unique("command-keymap")
}

fn pressed_slot() -> egui::Id {
    egui::Id::unique("command-key-pressed")
}

/// Keys in effect in all windows of `ctx`; the defaults until [`install`].
pub(crate) fn current(ctx: &egui::Context) -> Arc<Keymap> {
    static DEFAULTS: LazyLock<Arc<Keymap>> =
        LazyLock::new(|| Arc::new(Keymap::new(Custom::default())));
    ctx.data(|data| data.get_temp(keymap_slot()))
        .unwrap_or_else(|| DEFAULTS.clone())
}

/// Puts the keys of the user into effect.
pub(crate) fn install(ctx: &egui::Context, custom: &Custom) {
    if current(ctx).custom != *custom {
        let keymap = Arc::new(Keymap::new(custom.clone()));
        ctx.data_mut(|data| data.insert_temp(keymap_slot(), keymap));
    }
}

/// Key of a command for menus, tooltips and the palette.
pub(crate) fn label(ctx: &egui::Context, id: CommandId) -> Option<String> {
    current(ctx).keys(id).map(|keys| keys.to_string())
}

/// Commands that end something. They also run behind a dialog.
pub(crate) fn stops(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::StopCapture
            | CommandId::StopAllTransmit
            | CommandId::StopRecording
            | CommandId::StopMacro
    )
}

/// Removes the keys of commands from `input` and returns the command of a new
/// press.
///
/// Repeats of a held key are ignored: after Shift+F9, releasing Shift first
/// would otherwise start a new measurement and replace the stopped one. While
/// the user types, a text field keeps its Ctrl combinations, except those that
/// save or stop.
fn pressed(input: &mut egui::InputState, keymap: &Keymap, typing: bool) -> Option<CommandId> {
    let mut command = None;
    input.events.retain(|event| {
        let egui::Event::Key {
            key,
            pressed,
            repeat,
            modifiers,
            ..
        } = event
        else {
            return true;
        };
        let bound = Keys::of(*key, *modifiers)
            .and_then(|keys| Some((keys, keymap.command(keys)?)))
            .filter(|(keys, id)| {
                !typing || is_function(keys.key) || stops(*id) || *id == CommandId::SaveLayout
            });
        let Some((_, id)) = bound else {
            return true;
        };
        // Stop wins if several arrive in one frame.
        if *pressed && !*repeat && (command.is_none() || stops(id)) {
            command = Some(id);
        }
        false
    });
    command
}

/// Notes the command keys of the window that `ctx` currently draws.
pub(crate) fn note(ctx: &egui::Context) {
    let keymap = current(ctx);
    let typing = ctx.text_edit_focused();
    if let Some(command) = ctx.input_mut(|input| pressed(input, &keymap, typing)) {
        ctx.data_mut(|data| data.insert_temp(pressed_slot(), Some(command)));
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
}

/// Command requested in any window since the last call.
pub(crate) fn take(ctx: &egui::Context) -> Option<CommandId> {
    ctx.data_mut(|data| data.remove_temp::<Option<CommandId>>(pressed_slot()))
        .flatten()
}

#[cfg(test)]
pub(crate) fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Key, Modifiers};

    const START: CommandId = CommandId::StartCapture;
    const STOP: CommandId = CommandId::StopCapture;
    const RECORD: CommandId = CommandId::StartRecording;

    fn keys(text: &str) -> Keys {
        text.parse().unwrap()
    }

    /// Presses `events` in a window of `ctx`.
    fn press(ctx: &egui::Context, events: Vec<egui::Event>) -> Option<CommandId> {
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut command = None;
        let mut output = ctx.run_ui(input, |ui| {
            note(ui.ctx());
            command = take(ui.ctx());
        });
        output.textures_delta.clear();
        command
    }

    #[test]
    fn commands_have_unique_stable_names_and_free_default_keys() {
        let mut names: Vec<_> = COMMANDS.iter().map(|command| command.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), COMMANDS.len());
        assert!(names.iter().all(|name| !name.is_empty()
            && name.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || b"._".contains(&byte))));
        let keymap = Keymap::new(Custom::default());
        for command in COMMANDS {
            assert_eq!(keymap.keys(command.id), default_keys(command.id));
        }
        assert_eq!(keymap.keys(START), Some(keys("F9")));
    }

    #[test]
    fn combinations_are_written_and_read_in_one_spelling() {
        for text in ["F9", "Shift+F12", "Ctrl+S", "Ctrl+Shift+P", "Ctrl+F5"] {
            assert_eq!(keys(text).to_string(), text);
        }
        for text in [
            "",
            "S",
            "Shift+S",
            "Ctrl+1",
            "Shift+Ctrl+S",
            "ctrl+S",
            "Ctrl+Enter",
            "Alt+F4",
        ] {
            assert!(text.parse::<Keys>().is_err(), "{text}");
        }
        assert_eq!(Keys::of(Key::Q, Modifiers::CTRL | Modifiers::ALT), None);
        assert_eq!(Keys::of(Key::Q, Modifiers::SHIFT), None);
        assert_eq!(Keys::of(Key::Q, Modifiers::COMMAND), Some(keys("Ctrl+Q")));
    }

    #[test]
    fn a_used_key_is_refused_until_it_is_taken_over() {
        let mut custom = Custom::default();
        let refused = custom.assign(RECORD, keys("Ctrl+F"));
        assert_eq!(refused, Err(Refused::Fixed("find in the Trace")));
        // The UI library acts on these before the application sees them.
        for text in ["F6", "Shift+F6", "Ctrl+Q", "Ctrl+Shift+Q"] {
            let refused = custom.assign(RECORD, keys(text));
            assert!(matches!(refused, Err(Refused::Fixed(_))), "{text}");
        }
        let refused = custom.assign(RECORD, keys("F9"));
        assert_eq!(refused, Err(Refused::Taken(START)));
        assert_eq!(custom, Custom::default());

        custom.take_over(RECORD, keys("F9"));
        let keymap = Keymap::new(custom.clone());
        assert_eq!(keymap.command(keys("F9")), Some(RECORD));
        assert_eq!(keymap.keys(START), None);
        // The default of the other command is in use now.
        let refused = custom.restore(START);
        assert_eq!(refused, Err((keys("F9"), Refused::Taken(RECORD))));
        custom.restore(RECORD).unwrap();
        custom.restore(START).unwrap();
        assert_eq!(custom, Custom::default());
    }

    #[test]
    fn a_macro_has_a_key_like_a_command() {
        let item = |name: &str| Macro {
            name: name.into(),
            keys: None,
            steps: Vec::new(),
        };
        let mut custom = Custom {
            macros: vec![item("One"), item("Two")],
            ..Custom::default()
        };
        let two = CommandId::Macro(1);
        let refused = custom.assign(two, keys("F9"));
        assert_eq!(refused, Err(Refused::Taken(START)));
        custom.assign(two, keys("F7")).unwrap();
        assert!(custom.changed(two) && !custom.changed(CommandId::Macro(0)));
        let refused = custom.assign(START, keys("F7"));
        assert_eq!(refused, Err(Refused::Taken(two)));
        // Without the first macro, the key stays with its own.
        custom.macros.remove(0);
        let keymap = Keymap::new(custom.clone());
        assert_eq!(keymap.command(keys("F7")), Some(CommandId::Macro(0)));
        custom.restore(CommandId::Macro(0)).unwrap();
        assert_eq!(custom.macros[0].keys, None);
    }

    #[test]
    fn a_file_with_a_doubled_or_fixed_key_has_a_defined_result() {
        let custom: Custom = serde_json::from_str(
            r#"{"keys": {"recording.start": "F9", "transmit.stop_all": "F9", "trace.age": "Ctrl+F",
                "measurement.stop": null, "of.another.build": "F8"}}"#,
        )
        .unwrap();
        let keymap = Keymap::new(custom.clone());
        // The first command of the list has the key, a changed one before
        // the default.
        assert_eq!(keymap.command(keys("F9")), Some(CommandId::StopAllTransmit));
        assert_eq!(keymap.keys(START), None);
        assert_eq!(keymap.keys(RECORD), None);
        assert_eq!(keymap.keys(STOP), None);
        assert_eq!(keymap.command(keys("Ctrl+F")), None);
        assert_eq!(keymap.command(keys("F8")), None);
        // What this build does not know stays in the file.
        let text = serde_json::to_string(&custom).unwrap();
        assert!(text.contains("of.another.build"));
        assert!(serde_json::from_str::<Custom>(r#"{"keys": {"recording.start": "F99"}}"#).is_err());
    }

    #[test]
    fn a_press_runs_the_command_of_exactly_this_combination() {
        let ctx = egui::Context::default();
        let mut custom = Custom::default();
        custom.assign(RECORD, keys("Ctrl+Shift+K")).unwrap();
        install(&ctx, &custom);
        let both = Modifiers::COMMAND | Modifiers::SHIFT;
        assert_eq!(press(&ctx, vec![key_event(Key::K, both)]), Some(RECORD));
        // Ctrl+K stays for the palette.
        assert_eq!(
            press(&ctx, vec![key_event(Key::K, Modifiers::COMMAND)]),
            None
        );
        assert_eq!(label(&ctx, RECORD).as_deref(), Some("Ctrl+Shift+K"));
        install(&ctx, &Custom::default());
        assert_eq!(press(&ctx, vec![key_event(Key::K, both)]), None);
        assert_eq!(label(&ctx, RECORD), None);
    }

    #[test]
    fn stop_wins_and_a_held_key_does_not_repeat() {
        let start = || key_event(Key::F9, Modifiers::NONE);
        let stop = || key_event(Key::F8, Modifiers::NONE);
        let mut custom = Custom::default();
        custom.assign(STOP, keys("F8")).unwrap();
        for events in [vec![start(), stop()], vec![stop(), start()]] {
            let ctx = egui::Context::default();
            install(&ctx, &custom);
            assert_eq!(press(&ctx, events), Some(STOP));
        }
        let ctx = egui::Context::default();
        assert_eq!(press(&ctx, vec![start()]), Some(START));
        // egui marks the second press of a key that was not released.
        assert_eq!(press(&ctx, vec![start()]), None);
        // Shift released first: the held F9 does not start again.
        let ctx = egui::Context::default();
        let stop = vec![key_event(Key::F9, Modifiers::SHIFT)];
        assert_eq!(press(&ctx, stop), Some(STOP));
        assert_eq!(press(&ctx, vec![start()]), None);
        let alt = key_event(Key::F9, Modifiers::ALT);
        assert_eq!(press(&egui::Context::default(), vec![alt]), None);
    }

    #[test]
    fn a_text_field_keeps_its_keys_but_not_those_that_save_or_stop() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        let mut run = |events| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut command = None;
            let mut output = ctx.run_ui(input, |ui| {
                note(ui.ctx());
                command = take(ui.ctx());
                ui.text_edit_singleline(&mut text).request_focus();
            });
            output.textures_delta.clear();
            command
        };
        let ctrl = Modifiers::COMMAND;
        assert_eq!(run(Vec::new()), None);
        assert_eq!(run(vec![key_event(Key::N, ctrl)]), None);
        let save = run(vec![key_event(Key::S, ctrl)]);
        assert_eq!(save, Some(CommandId::SaveLayout));
        assert_eq!(run(vec![key_event(Key::F9, Modifiers::NONE)]), Some(START));
    }
}
