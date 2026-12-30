//! Machine-local shell preferences. No project configuration or runtime state.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
};

use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
    Density,
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{keymap, macros};

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Group {
    Project,
    Measurement,
    Recording,
}

impl Group {
    pub(crate) const ALL: [Self; 3] = [Self::Project, Self::Measurement, Self::Recording];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Measurement => "Measurement",
            Self::Recording => "Recording",
        }
    }

    pub(crate) fn index(self) -> usize {
        match self {
            Self::Project => 0,
            Self::Measurement => 1,
            Self::Recording => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupPreference {
    pub(crate) group: Group,
    pub(crate) visible: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preferences {
    version: u32,
    pub(crate) groups: [GroupPreference; 3],
    comfortable: bool,
    theme: ThemeChoice,
    /// Size of text and controls in percent.
    #[serde(default = "native_text")]
    text_percent: u16,
    /// Changed keys and macros.
    #[serde(default)]
    commands: keymap::Custom,
}

fn native_text() -> u16 {
    100
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: VERSION,
            groups: Group::ALL.map(|group| GroupPreference {
                group,
                visible: true,
            }),
            comfortable: false,
            theme: ThemeChoice::System,
            text_percent: native_text(),
            commands: keymap::Custom::default(),
        }
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Preferences {
    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION {
            return Err(invalid("Unsupported shell preferences version"));
        }
        if Group::ALL.iter().any(|group| {
            self.groups
                .iter()
                .filter(|item| item.group == *group)
                .count()
                != 1
        }) {
            return Err(invalid("Invalid or duplicate toolbar group"));
        }
        if !design_system::TEXT_SCALES.contains(&self.text_percent) {
            return Err(invalid("Unsupported text size"));
        }
        macros::validate(&self.commands.macros).map_err(|error| invalid(&error))?;
        Ok(())
    }

    /// Keep actions reachable in the overflow menu, even when hidden or too wide.
    pub(crate) fn partition(&self, available: f32, widths: [f32; 3]) -> (Vec<Group>, Vec<Group>) {
        let mut visible = Vec::with_capacity(3);
        let mut overflow = Vec::with_capacity(3);
        let mut remaining = available.max(0.0);
        for item in self.groups {
            let width = widths[item.group.index()];
            if item.visible && width <= remaining {
                visible.push(item.group);
                remaining -= width;
            } else {
                overflow.push(item.group);
            }
        }
        (visible, overflow)
    }

    fn load(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("Shell preferences must be a regular file"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("Shell preferences file is too large"));
        }
        let preferences: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        preferences.validate()?;
        Ok(Some(preferences))
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        self.validate()?;
        let directory = path
            .parent()
            .ok_or_else(|| invalid("Missing state directory"))?;
        let resolved = crate::spill_ui::resolve_existing_prefix(directory);
        if !directory.is_absolute()
            || crate::spill_ui::enclosing_project(directory).is_some()
            || crate::spill_ui::enclosing_project(&resolved).is_some()
        {
            return Err(invalid("Shell preferences must be outside ECU projects"));
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Category {
    #[default]
    Appearance,
    Toolbars,
    Keyboard,
    Macros,
    Plugins,
}

impl Category {
    const ALL: [Self; 5] = [
        Self::Appearance,
        Self::Toolbars,
        Self::Keyboard,
        Self::Macros,
        Self::Plugins,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance & density",
            Self::Toolbars => "Toolbars",
            Self::Keyboard => "Keyboard",
            Self::Macros => "Macros",
            Self::Plugins => "Plugin Manager",
        }
    }

    fn matches(self, query: &str) -> bool {
        let terms = match self {
            Self::Appearance => {
                "appearance density theme light dark system compact comfortable text font size zoom"
            }
            Self::Toolbars => "toolbar groups visibility order project measurement recording",
            Self::Keyboard => "keyboard shortcuts keys hotkeys commands bindings",
            Self::Macros => "macros commands sequence steps automation",
            Self::Plugins => "plugin manager extensions local packages trust",
        };
        terms.contains(query) || self.label().to_ascii_lowercase().contains(query)
    }
}

/// A draft never mutates appearance, toolbar order or persistence until Apply.
struct SettingsDraft {
    baseline: Preferences,
    value: Preferences,
    category: Category,
    query: String,
    shortcuts: keymap::editor::Editor,
    macros: macros::editor::Editor,
}

impl SettingsDraft {
    fn new(value: Preferences) -> Self {
        Self {
            baseline: value.clone(),
            value,
            category: Category::default(),
            query: String::new(),
            shortcuts: keymap::editor::Editor::default(),
            macros: macros::editor::Editor::default(),
        }
    }

    fn reset(&mut self) {
        self.value = Preferences::default();
        self.shortcuts.rest();
    }

    fn dirty(&self) -> bool {
        self.baseline != self.value
    }
}

#[derive(Clone, Copy)]
enum SettingsAction {
    None,
    Apply,
    Cancel,
    OpenPlugins,
    Reload,
}

fn render_settings(
    ui: &mut egui::Ui,
    draft: &mut SettingsDraft,
    current: &Preferences,
    error: Option<&str>,
    saving: bool,
    plugins_available: bool,
) -> SettingsAction {
    ui.set_max_width(620.0);
    ui.label("Changes are local to this user. Project files are not modified.");
    ds::search_field(
        ui,
        "application-settings-search",
        "Find settings",
        &mut draft.query,
        "Theme, density, toolbar, keys, plugins",
    );
    let query = draft.query.trim().to_ascii_lowercase();
    let categories: Vec<_> = Category::ALL
        .into_iter()
        .filter(|category| category.matches(&query))
        .collect();
    if let Some(first) = categories.first() {
        if !categories.contains(&draft.category) {
            draft.category = *first;
        }
    }
    ui.horizontal_wrapped(|ui| {
        for category in &categories {
            if ds::page_tab(ui, draft.category == *category, category.label()).clicked() {
                draft.category = *category;
            }
        }
    });
    if draft.category != Category::Keyboard {
        draft.shortcuts.rest();
    }
    ui.separator();
    let mut action = SettingsAction::None;
    if categories.is_empty() {
        ds::empty_state(ui, "No supported settings match the search.");
    } else {
        egui::ScrollArea::vertical()
            .id_salt("application-settings-content")
            .max_height(360.0)
            .show(ui, |ui| match draft.category {
                Category::Appearance => {
                    ui.heading("Appearance & density");
                    ui.label("Color theme");
                    ui.horizontal_wrapped(|ui| {
                        for (choice, label) in [
                            (ThemeChoice::System, "System"),
                            (ThemeChoice::Light, "Light"),
                            (ThemeChoice::Dark, "Dark"),
                        ] {
                            ds::radio(ui, &mut draft.value.theme, choice, label);
                        }
                    });
                    ui.label("Interface density");
                    ui.horizontal_wrapped(|ui| {
                        ds::radio(ui, &mut draft.value.comfortable, false, "Compact");
                        ds::radio(ui, &mut draft.value.comfortable, true, "Comfortable");
                    });
                    ui.label("Text and control size");
                    ui.horizontal_wrapped(|ui| {
                        for scale in design_system::TEXT_SCALES {
                            let label = format!("{scale} %");
                            ds::radio(ui, &mut draft.value.text_percent, scale, &label);
                        }
                    });
                    ui.small("Also with Ctrl and +, - or 0.");
                }
                Category::Toolbars => {
                    ui.heading("Toolbar groups");
                    ui.label("Hidden groups remain available in the overflow menu.");
                    let mut move_group = None;
                    for (index, item) in draft.value.groups.iter_mut().enumerate() {
                        ui.push_id(item.group.index(), |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ds::checkbox(ui, &mut item.visible, item.group.label());
                                if ds::button(ui, ButtonKind::Quiet, "Earlier", index > 0).clicked() {
                                    move_group = Some((index, index - 1));
                                }
                                if ds::button(ui, ButtonKind::Quiet, "Later", index < 2).clicked() {
                                    move_group = Some((index, index + 1));
                                }
                            });
                        });
                    }
                    if let Some((from, to)) = move_group {
                        draft.value.groups.swap(from, to);
                    }
                }
                Category::Keyboard => {
                    draft.shortcuts.show(ui, &mut draft.value.commands);
                }
                Category::Macros => draft.macros.show(ui, &mut draft.value.commands.macros),
                Category::Plugins => {
                    ui.heading("Plugin Manager");
                    ui.label("Use the existing manager for local packages, trust status and native providers.");
                    if ds::button(
                        ui,
                        ButtonKind::Secondary,
                        "Open Plugin Manager",
                        plugins_available && !draft.dirty(),
                    )
                    .clicked()
                    {
                        action = SettingsAction::OpenPlugins;
                    }
                    if !plugins_available {
                        ds::empty_state(ui, "Open a project before managing its plugin requirements.");
                    } else if draft.dirty() {
                        ui.small("Apply or cancel preference changes before opening the manager.");
                    }
                }
            });
    }
    let conflict = draft.baseline != *current;
    if conflict {
        ds::status(
            ui,
            StatusKind::Warning,
            "Preferences changed outside this dialog. Reload before applying.",
        );
        if ds::button(
            ui,
            ButtonKind::Secondary,
            "Reload current preferences",
            true,
        )
        .clicked()
        {
            action = SettingsAction::Reload;
        }
    }
    if let Some(error) = error {
        ds::status(ui, StatusKind::Error, error);
    } else if saving {
        ds::status(ui, StatusKind::Info, "Saving local preferences");
    }
    let problem = draft.value.validate().err();
    let valid = problem.is_none();
    if let Some(problem) = problem {
        ds::status(ui, StatusKind::Error, &problem.to_string());
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ds::button(ui, ButtonKind::Quiet, "Reset defaults", true).clicked() {
            draft.reset();
        }
        if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
            action = SettingsAction::Cancel;
        }
        if ds::button(
            ui,
            ButtonKind::Primary,
            "Apply",
            valid && !conflict && (draft.dirty() || (error.is_some() && !saving)),
        )
        .clicked()
        {
            action = SettingsAction::Apply;
        }
    });
    action
}

/// At most one background write; changes made meanwhile are coalesced.
pub(crate) struct ShellPreferences {
    pub(crate) value: Preferences,
    attempted: Option<Preferences>,
    path: Option<PathBuf>,
    pending: Option<Receiver<Result<(), String>>>,
    error: Option<String>,
    settings: Option<SettingsDraft>,
}

impl ShellPreferences {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        let result = path.as_deref().map(Preferences::load).transpose();
        let (value, error) = match result {
            Ok(value) => (value.flatten().unwrap_or_default(), None),
            Err(error) => (Preferences::default(), Some(error.to_string())),
        };
        Self {
            attempted: Some(value.clone()),
            value,
            path,
            pending: None,
            error,
            settings: None,
        }
    }

    pub(crate) fn open_settings(&mut self) {
        if self.settings.is_none() {
            self.settings = Some(SettingsDraft::new(self.value.clone()));
        }
    }

    pub(crate) fn settings_open(&self) -> bool {
        self.settings.is_some()
    }

    /// Whether the settings read the next key themselves.
    pub(crate) fn reads_key(&self) -> bool {
        let settings = self.settings.as_ref();
        settings.is_some_and(|draft| draft.shortcuts.waiting())
    }

    pub(crate) fn commands(&self) -> &keymap::Custom {
        &self.value.commands
    }

    #[cfg(test)]
    pub(crate) fn commands_mut(&mut self) -> &mut keymap::Custom {
        &mut self.value.commands
    }

    pub(crate) fn open_macros(&mut self) {
        self.open_settings();
        if let Some(draft) = &mut self.settings {
            draft.category = Category::Macros;
        }
    }

    /// Opens the settings with a copy of a macro, to be applied there.
    pub(crate) fn copy_macro(&mut self, item: &macros::Macro) {
        self.open_macros();
        if let Some(draft) = &mut self.settings {
            draft
                .macros
                .add_copy(&mut draft.value.commands.macros, item);
        }
    }

    /// Apply only a valid draft based on the current committed preferences.
    fn apply_settings(&mut self, ctx: &egui::Context) {
        let Some(draft) = self.settings.as_mut() else {
            return;
        };
        if draft.baseline != self.value || draft.value.validate().is_err() {
            return;
        }
        let density_changed = self.value.comfortable != draft.value.comfortable;
        self.value = draft.value.clone();
        draft.baseline = self.value.clone();
        if self.error.is_some() {
            self.attempted = None;
        }
        self.apply_appearance(ctx);
        if density_changed && !self.value.comfortable {
            design_system::configure_density(ctx, Density::Compact);
        }
        ctx.request_repaint();
    }

    /// Render once per root frame. Return an explicit request for the existing
    /// Plugin Manager command; no plugin operation is performed here.
    pub(crate) fn settings_window(&mut self, ctx: &egui::Context, plugins_available: bool) -> bool {
        let Some(draft) = self.settings.as_mut() else {
            return false;
        };
        let response = ds::dialog(
            ctx,
            egui::Id::unique("application-settings"),
            "Application Settings",
            |ui| {
                design_system::native_scope(ui, |ui| {
                    render_settings(
                        ui,
                        draft,
                        &self.value,
                        self.error.as_deref(),
                        self.pending.is_some(),
                        plugins_available,
                    )
                })
                .inner
            },
        );
        match response.inner {
            SettingsAction::Apply => self.apply_settings(ctx),
            SettingsAction::Reload => self.settings = Some(SettingsDraft::new(self.value.clone())),
            SettingsAction::OpenPlugins => {
                self.settings = None;
                return true;
            }
            SettingsAction::Cancel => self.settings = None,
            SettingsAction::None if response.should_close() => self.settings = None,
            SettingsAction::None => {}
        }
        false
    }

    pub(crate) fn apply_appearance(&self, ctx: &egui::Context) {
        ctx.set_theme(match self.value.theme {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        });
        design_system::set_text_scale(ctx, self.value.text_percent);
        // The default legacy host geometry remains qualified. The shared scope
        // already defaults to Compact; apply Comfortable only by explicit choice.
        if self.value.comfortable {
            design_system::configure_density(ctx, Density::Comfortable);
        }
    }

    pub(crate) fn remember_appearance(&mut self, ctx: &egui::Context) {
        self.value.theme = match ctx.options(|options| options.theme_preference) {
            egui::ThemePreference::System => ThemeChoice::System,
            egui::ThemePreference::Light => ThemeChoice::Light,
            egui::ThemePreference::Dark => ThemeChoice::Dark,
        };
        self.value.comfortable = design_system::current_density(ctx) == Density::Comfortable;
        self.value.text_percent = design_system::text_scale_percent(ctx);
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Never perform disk writes on the UI thread or retry failed writes every frame.
    pub(crate) fn tick(&mut self, ctx: &egui::Context) {
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(result) => self.error = result.err(),
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("Shell preference worker stopped".into());
                }
                Err(TryRecvError::Empty) => return,
            }
            self.pending = None;
        }
        if self.attempted.as_ref() == Some(&self.value) {
            return;
        }
        self.attempted = Some(self.value.clone());
        let Some(path) = self.path.clone() else {
            self.error = Some("No user-local shell preference directory".into());
            return;
        };
        let value = self.value.clone();
        let context = ctx.clone();
        let (send, receive) = mpsc::channel();
        match std::thread::Builder::new()
            .name("shell-preferences".into())
            .spawn(move || {
                let result = value.save(&path).map_err(|error| error.to_string());
                let _ = send.send(result);
                context.request_repaint();
            }) {
            Ok(_) => self.pending = Some(receive),
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_and_overflow_groups_preserve_order_and_reachability() {
        let mut preferences = Preferences::default();
        preferences.groups.swap(0, 2);
        preferences.groups[1].visible = false;
        let (visible, overflow) = preferences.partition(30.0, [20.0, 20.0, 30.0]);
        assert_eq!(visible, [Group::Recording]);
        assert_eq!(overflow, [Group::Measurement, Group::Project]);
        let (visible, overflow) = preferences.partition(0.0, [20.0, 20.0, 30.0]);
        assert!(visible.is_empty());
        assert_eq!(
            overflow,
            [Group::Recording, Group::Measurement, Group::Project]
        );
    }

    #[test]
    fn preferences_round_trip_and_reject_duplicate_groups() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shell.json");
        let mut preferences = Preferences::default();
        assert_eq!(Preferences::load(&path).unwrap(), None);
        preferences.groups.swap(0, 2);
        preferences.groups[1].visible = false;
        preferences.comfortable = true;
        preferences.theme = ThemeChoice::Dark;
        preferences.save(&path).unwrap();
        assert_eq!(Preferences::load(&path).unwrap(), Some(preferences.clone()));
        preferences.groups[1] = preferences.groups[0];
        assert!(preferences.save(&path).is_err());
    }

    #[test]
    fn settings_draft_cancel_reset_and_apply_are_transactional() {
        let ctx = egui::Context::default();
        design_system::configure_theme(&ctx);
        let mut preferences = ShellPreferences::new(None);
        let baseline = preferences.value.clone();
        preferences.open_settings();
        let draft = preferences.settings.as_mut().unwrap();
        draft.value.theme = ThemeChoice::Dark;
        draft.value.comfortable = true;
        draft.value.groups[0].visible = false;
        assert!(draft.dirty());
        assert_eq!(preferences.value, baseline);
        preferences.settings = None;
        assert_eq!(preferences.value, baseline);

        preferences.open_settings();
        let draft = preferences.settings.as_mut().unwrap();
        draft.value.theme = ThemeChoice::Dark;
        draft.value.comfortable = true;
        preferences.apply_settings(&ctx);
        assert_eq!(preferences.value.theme, ThemeChoice::Dark);
        assert_eq!(design_system::current_density(&ctx), Density::Comfortable);
        preferences.settings.as_mut().unwrap().reset();
        assert_ne!(preferences.value, baseline);
        preferences.apply_settings(&ctx);
        assert_eq!(preferences.value, baseline);
        assert_eq!(design_system::current_density(&ctx), Density::Compact);
    }

    #[test]
    fn changed_keys_are_kept_with_the_other_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shell.json");
        // A file without keys has the defaults.
        Preferences::default().save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let mut json: serde_json::Value = serde_json::from_str(&text).unwrap();
        json.as_object_mut().unwrap().remove("commands").unwrap();
        fs::write(&path, json.to_string()).unwrap();
        let mut value = Preferences::load(&path).unwrap().unwrap();
        assert_eq!(value, Preferences::default());

        let id = crate::CommandId::StartRecording;
        value
            .commands
            .assign(id, "Ctrl+R".parse().unwrap())
            .unwrap();
        value.save(&path).unwrap();
        let loaded = ShellPreferences::new(Some(path));
        let ctx = egui::Context::default();
        keymap::install(&ctx, loaded.commands());
        assert_eq!(keymap::label(&ctx, id).as_deref(), Some("Ctrl+R"));
    }

    #[test]
    fn text_size_is_kept_and_must_be_an_offered_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shell.json");
        let ctx = egui::Context::default();
        let mut preferences = ShellPreferences::new(None);
        design_system::set_text_scale(&ctx, 150);
        preferences.remember_appearance(&ctx);
        preferences.value.save(&path).unwrap();
        let loaded = ShellPreferences::new(Some(path.clone()));
        let other = egui::Context::default();
        loaded.apply_appearance(&other);
        assert_eq!(design_system::text_scale(&other), 1.5);

        let value = Preferences {
            text_percent: 1000,
            ..Preferences::default()
        };
        assert!(value.save(&path).is_err());
    }

    #[test]
    fn text_size_keys_go_through_the_offered_sizes() {
        let ctx = egui::Context::default();
        let press = |key| {
            let mut input = egui::RawInput::default();
            input.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            });
            let mut output = ctx.run_ui(input, |ui| {
                design_system::text_scale_keys(ui.ctx());
            });
            output.textures_delta.clear();
            design_system::text_scale_percent(&ctx)
        };
        assert_eq!(press(egui::Key::Plus), 110);
        assert_eq!(press(egui::Key::Equals), 125);
        assert_eq!(press(egui::Key::Minus), 110);
        assert_eq!(press(egui::Key::Num0), 100);
        assert_eq!(press(egui::Key::Minus), 90);
        assert_eq!(press(egui::Key::Minus), 90);
    }

    #[test]
    fn settings_conflict_does_not_overwrite_committed_values() {
        let ctx = egui::Context::default();
        let mut preferences = ShellPreferences::new(None);
        preferences.open_settings();
        preferences.value.groups[0].visible = false;
        let current = preferences.value.clone();
        preferences.settings.as_mut().unwrap().value.theme = ThemeChoice::Light;
        preferences.apply_settings(&ctx);
        assert_eq!(preferences.value, current);
    }

    #[test]
    fn settings_cannot_be_written_into_a_project() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("canexus.toml"), "").unwrap();
        let path = directory.path().join("shell.json");
        assert!(Preferences::default().save(&path).is_err());
        assert!(!path.exists());
    }
}
