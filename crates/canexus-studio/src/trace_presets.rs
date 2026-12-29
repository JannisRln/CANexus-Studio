//! Named presets of a Trace view (REQ-TRACE-005/027/057): its columns, its
//! filters and its row colors, each if wanted. They belong to the user: a file
//! in the state directory of the user keeps them for each project.

use std::path::PathBuf;

use canexus_project::LoadedProject;
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{
    parameter_set_menu::{entered, safe_button},
    project_record::{Kept, Kind, Store},
    toolbar_icons::{icon_button, toolbar_icon, ToolbarIcon},
    trace_controls::{ModePreferences, TracePreferences},
    trace_filter_files,
    trace_filter_groups::Group,
    workspace_layout::{self, TraceColumns},
    Panel, Trace,
};

const MAX_PRESETS: usize = 32;
const MAX_NAME_CHARS: usize = 48;
const MENU_WIDTH: f32 = 220.0;

/// What a preset holds of a view.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Parts {
    /// Profile, columns, sorting, time and number format, pinned signals.
    columns: bool,
    /// Column filters and the groups that are switched on.
    filters: bool,
    /// Row colors and the change highlight.
    colors: bool,
}

impl Parts {
    const ALL: Self = Self {
        columns: true,
        filters: true,
        colors: true,
    };

    fn any(self) -> bool {
        self.columns || self.filters || self.colors
    }

    fn label(self) -> String {
        let names = [
            (self.columns, "Columns"),
            (self.filters, "Filters"),
            (self.colors, "Colors"),
        ];
        let names: Vec<_> = names.iter().filter(|(on, _)| *on).map(|n| n.1).collect();
        names.join(" · ")
    }

    /// Copies these parts of a view, without the filter groups.
    fn copy(self, from: &TracePreferences, to: &mut TracePreferences) {
        let modes = [
            (&from.chronological, &mut to.chronological),
            (&from.fixed, &mut to.fixed),
        ];
        for (from, to) in modes {
            let (sorted, filtered) = match (self.columns, self.filters) {
                (true, true) => (from.clone(), from.clone()),
                (true, false) => (from.clone(), to.clone()),
                (false, true) => (to.clone(), from.clone()),
                (false, false) => continue,
            };
            *to = ModePreferences {
                sort: sorted.sort,
                descending: sorted.descending,
                then: sorted.then,
                ..filtered
            };
        }
        if self.columns {
            to.time_mode = from.time_mode;
            to.time_age = from.time_age;
            to.time_utc = from.time_utc;
            to.number_base = from.number_base;
            to.profile = from.profile;
            to.provider.clone_from(&from.provider);
            to.profile_columns.clone_from(&from.profile_columns);
            to.summary = from.summary;
            to.summary_signals.clone_from(&from.summary_signals);
            to.pins.clone_from(&from.pins);
            to.observers.clone_from(&from.observers);
        }
        if self.filters {
            to.time_filter_version = from.time_filter_version;
            to.hide_xcp = from.hide_xcp;
            to.changed_only = from.changed_only;
            to.changed_unknown = from.changed_unknown;
        }
        if self.colors {
            to.message_colors.clone_from(&from.message_colors);
            to.change_highlight_ms = from.change_highlight_ms;
        }
    }
}

/// Filter groups in the form of their files, with absolute database paths.
mod groups {
    use super::*;
    use serde::{de, ser, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        groups: &[Group],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let files = groups
            .iter()
            .map(|group| trace_filter_files::write(group, &|path| Ok(path.to_owned())));
        let files: Result<Vec<_>, _> = files.collect();
        files.map_err(ser::Error::custom)?.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Group>, D::Error> {
        let files = Vec::<serde_json::Value>::deserialize(deserializer)?;
        let groups = files.iter().map(|file| {
            trace_filter_files::read("", file, &|path| Ok(path.to_owned()))
                .map(|group| group.content())
        });
        let groups: Result<_, _> = groups.collect();
        groups.map_err(de::Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Preset {
    name: String,
    parts: Parts,
    /// Columns of the Classic profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    classic: Option<TraceColumns>,
    /// The parts; the rest has its default values.
    view: TracePreferences,
    /// Groups that are switched on.
    #[serde(default, with = "groups", skip_serializing_if = "Vec::is_empty")]
    groups: Vec<Group>,
}

impl Preset {
    fn of(name: &str, parts: Parts, trace: &Trace) -> Self {
        let now = trace.controls.preferences();
        let mut view = TracePreferences::default();
        parts.copy(&now, &mut view);
        let groups = now.groups.groups.iter();
        let groups = groups.filter(|group| group.enabled && !group.is_empty());
        Self {
            name: name.trim().to_owned(),
            parts,
            classic: parts.columns.then(|| trace.columns.clone()),
            view,
            groups: groups
                .filter(|_| parts.filters)
                .map(Group::content)
                .collect(),
        }
    }

    /// Changes the parts of the view. The filter groups of the view stay:
    /// those of the preset are switched on, added if need be, and the others
    /// are switched off.
    fn apply(&self, trace: &mut Trace) -> Result<(), &'static str> {
        let mut view = trace.controls.preferences();
        self.parts.copy(&self.view, &mut view);
        if self.parts.filters {
            view.groups.use_only(&self.groups)?;
        }
        trace.controls.restore_preferences(view);
        if let Some(columns) = &self.classic {
            trace.columns = columns.clone();
        }
        if self.parts.filters {
            trace.filters_open |= crate::has_active_filters(trace);
        }
        Ok(())
    }

    fn is_named(&self, name: &str) -> bool {
        self.name.to_lowercase() == name.trim().to_lowercase()
    }

    fn valid(&self) -> bool {
        !self.name.trim().is_empty()
            && self.name.chars().count() <= MAX_NAME_CHARS
            && self.classic.as_ref().is_none_or(|c| c.validate().is_ok())
            && workspace_layout::validate_preferences(&self.view).is_ok()
    }
}

/// The presets in the order of their names.
#[derive(Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Presets {
    presets: Vec<Preset>,
}

enum Change {
    /// Replaces the preset of the same name.
    Save(Box<Preset>),
    Delete(String),
}

impl Kept for Presets {
    type Change = Change;
    const KIND: Kind = Kind {
        name: "trace-presets",
        max_bytes: 4 * 1024 * 1024,
    };

    fn valid(&self) -> bool {
        self.presets.len() <= MAX_PRESETS && self.presets.iter().all(Preset::valid)
    }

    fn apply(&mut self, change: &Change) {
        match change {
            Change::Save(preset) => {
                self.presets.retain(|known| !known.is_named(&preset.name));
                if self.presets.len() < MAX_PRESETS {
                    self.presets.push((**preset).clone());
                    self.presets
                        .sort_by_cached_key(|preset| preset.name.to_lowercase());
                }
            }
            Change::Delete(name) => self.presets.retain(|known| !known.is_named(name)),
        }
    }
}

struct Dialog {
    panel: Panel,
    name: String,
    parts: Parts,
    focused: bool,
}

/// The presets of the open project and their controls.
#[derive(Default)]
pub(crate) struct TracePresets {
    store: Store<Presets>,
    dialog: Option<Dialog>,
}

impl TracePresets {
    /// Starts to keep the presets in `directory`. Without it there are none.
    pub(crate) fn keep_in(&mut self, directory: PathBuf) {
        self.store.keep_in(directory);
    }

    /// Follows the open project. Call it every frame.
    pub(crate) fn follow(&mut self, project: Option<&LoadedProject>) {
        self.store.follow(project);
        if project.is_none() {
            self.dialog = None;
        }
    }

    fn presets(&self) -> &[Preset] {
        self.store.get().map_or(&[], |kept| &kept.presets)
    }

    /// Entry of the menu of a Trace.
    pub(crate) fn menu(&mut self, ui: &mut egui::Ui, trace: &mut Trace, panel: Panel) {
        let ready = self.store.get().is_some();
        let button = icon_button(ToolbarIcon::Columns, "Presets")
            .right_text(egui::containers::menu::SubMenuButton::arrow_atom(None));
        egui::containers::menu::SubMenuButton::from_button(button).ui(ui, |ui| {
            ui.set_max_width(MENU_WIDTH);
            let mut delete = None;
            for preset in self.presets() {
                ui.push_id(&preset.name, |ui| {
                    ui.horizontal(|ui| {
                        let room = ui.available_width() - 32.0;
                        let name = egui::Button::new(&preset.name).truncate();
                        let apply = ui
                            .scope(|ui| {
                                ui.set_max_width(room);
                                ui.add(name)
                            })
                            .inner
                            .on_hover_text(format!(
                                "{} — applies: {}",
                                preset.name,
                                preset.parts.label()
                            ));
                        if apply.clicked() {
                            let text = match preset.apply(trace) {
                                Ok(()) => format!("Preset '{}' applied", preset.name),
                                Err(error) => format!("Preset not applied: {error}"),
                            };
                            trace.tools.notify(text);
                            ui.close();
                        }
                        // At the far end, away from the way to the names.
                        let end = egui::Layout::right_to_left(egui::Align::Center);
                        ui.with_layout(end, |ui| {
                            let label = format!("Delete preset {}", preset.name);
                            let icon = ToolbarIcon::Delete;
                            if toolbar_icon(ui, icon, &label, &label, None, true).clicked() {
                                delete = Some(preset.name.clone());
                            }
                        });
                    });
                });
            }
            if let Some(name) = delete {
                self.store.change(Change::Delete(name));
            }
            if let Some(error) = self.store.error() {
                ds::status(ui, StatusKind::Error, &format!("Presets: {error}"));
            } else if self.presets().is_empty() {
                ui.weak(if ready {
                    "No presets yet"
                } else {
                    "Presets need an open project"
                });
            }
            ui.separator();
            if ui
                .add_enabled(ready, egui::Button::new("Save as preset…"))
                .on_hover_text(
                    "Keeps the columns, filters and colors of this Trace for other Traces of \
                     this project. Presets stay on this computer.",
                )
                .clicked()
            {
                self.dialog = Some(Dialog {
                    panel,
                    name: String::new(),
                    parts: Parts::ALL,
                    focused: false,
                });
                ui.close();
            }
        });
    }

    /// The open dialog, if this Trace has opened it.
    pub(crate) fn show_dialog(&mut self, ui: &egui::Ui, trace: &mut Trace, panel: Panel) {
        let Some(mut form) = self.dialog.take_if(|dialog| dialog.panel == panel) else {
            return;
        };
        let presets = self.presets();
        let known = presets.iter().any(|preset| preset.is_named(&form.name));
        let full = !known && presets.len() >= MAX_PRESETS;
        let on = trace.controls.preferences().groups.active_count();
        let mut open = true;
        let mut saved = None;
        let id = ui.scope_id().with("trace-preset-dialog");
        let modal = ds::dialog(ui.ctx(), id, "Save as preset", |ui| {
            ui.set_max_width(420.0);
            let field = ds::text_field(
                ui,
                "Name",
                egui::TextEdit::singleline(&mut form.name)
                    .char_limit(MAX_NAME_CHARS)
                    .hint_text("Powertrain"),
                false,
            );
            if !form.focused {
                field.request_focus();
                form.focused = true;
            }
            ui.checkbox(&mut form.parts.columns, "Columns and sorting")
                .on_hover_text(
                    "View profile, columns, sorting, time and number format, pinned signals.",
                );
            ui.checkbox(
                &mut form.parts.filters,
                match on {
                    0 => "Filters".to_owned(),
                    1 => "Filters (1 group on)".to_owned(),
                    count => format!("Filters ({count} groups on)"),
                },
            )
            .on_hover_text("Column filters and the filter groups that are switched on.");
            ui.checkbox(&mut form.parts.colors, "Colors")
                .on_hover_text("Row colors of messages and the highlight of changes.");
            if full {
                ds::status(
                    ui,
                    StatusKind::Error,
                    &format!("At most {MAX_PRESETS} presets are possible. Delete one first."),
                );
            } else if known {
                ds::status(
                    ui,
                    StatusKind::Neutral,
                    "Replaces the preset with this name.",
                );
            }
            let ready = !full && !form.name.trim().is_empty() && form.parts.any();
            let entered = entered(ui, &field);
            ui.horizontal(|ui| {
                if safe_button(ui, "Cancel") {
                    open = false;
                }
                let label = if known {
                    "Replace preset"
                } else {
                    "Save preset"
                };
                let save = ds::button(ui, ButtonKind::Primary, label, ready).clicked();
                if ready && (save || entered) {
                    saved = Some(Preset::of(&form.name, form.parts, trace));
                    open = false;
                }
            });
        });
        if let Some(preset) = saved {
            trace
                .tools
                .notify(format!("Preset '{}' saved", preset.name));
            self.store.change(Change::Save(Box::new(preset)));
        } else if open && !modal.should_close() {
            self.dialog = Some(form);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        trace_controls::Column,
        trace_filter_groups::{DbcBinding, FilterGroups, Rule, Target},
        TraceMode,
    };
    use std::{fs, path::Path, time::Duration};

    /// A database path that is absolute on this system.
    fn database() -> PathBuf {
        std::env::temp_dir().join("motor.dbc")
    }

    fn group(key: u64, name: &str, id: u32) -> Group {
        let mut group = Group::new(key, true);
        group.name = name.into();
        group.pass.push(Rule {
            key: key + 100,
            target: Target {
                id,
                extended: false,
                channel: Some(1),
                dbc: Some(DbcBinding {
                    path: Some(database()),
                    scope: Some(1),
                    message: "Engine".into(),
                    signal: None,
                }),
            },
            condition: String::new(),
        });
        group
    }

    fn with_groups(groups: &[Group]) -> Trace {
        let mut trace = Trace::default();
        let mut all = FilterGroups::starter();
        for group in groups {
            all.paste(group).unwrap();
        }
        trace.controls.set_groups(all);
        trace
    }

    fn on(trace: &Trace) -> Vec<(String, bool)> {
        let groups = &trace.controls.get(TraceMode::Fixed).groups.groups;
        let groups = groups.iter();
        groups.map(|g| (g.name.clone(), g.enabled)).collect()
    }

    fn project(directory: &Path, channels: &[&str]) -> LoadedProject {
        fs::create_dir_all(directory).unwrap();
        let file = directory.join("canexus.toml");
        let mut text = "schema_version = 1\n[project]\nname = \"P\"\n".to_owned();
        for channel in channels {
            text += &format!("[channels.{channel}]\ntype = \"can\"\nbitrate = 500000\n");
        }
        fs::write(&file, text).unwrap();
        canexus_project::load(&file).unwrap()
    }

    fn open(directory: &Path, project: &LoadedProject) -> TracePresets {
        let mut presets = TracePresets::default();
        presets.keep_in(directory.to_owned());
        for _ in 0..500 {
            presets.follow(Some(project));
            if presets.store.get().is_some() || presets.store.error().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(presets.store.error(), None);
        presets
    }

    fn save(presets: &mut TracePresets, name: &str, parts: Parts, trace: &Trace) {
        let preset = Preset::of(name, parts, trace);
        assert!(presets.store.change(Change::Save(Box::new(preset))));
    }

    #[test]
    fn only_the_chosen_parts_change() {
        let mut from = with_groups(&[group(1, "Engine", 0x100)]);
        from.columns.data = false;
        from.controls.display.utc = true;
        from.controls.highlight_ms = Some(crate::trace_controls::HIGHLIGHT_MS[0]);
        let controls = from.controls.get_mut(TraceMode::Chronological);
        controls.id = "123".into();
        controls.sort = Column::Id;
        controls.related = true;

        let parts = |columns, filters, colors| Parts {
            columns,
            filters,
            colors,
        };
        let applied = |parts| {
            let mut to = Trace::default();
            let controls = to.controls.get_mut(TraceMode::Chronological);
            controls.data = "11".into();
            controls.sort = Column::Channel;
            Preset::of("P", parts, &from).apply(&mut to).unwrap();
            to
        };

        let columns = applied(parts(true, false, false));
        let controls = columns.controls.get(TraceMode::Chronological);
        assert!(!columns.columns.data && columns.controls.display.utc);
        assert_eq!(controls.sort, Column::Id);
        assert_eq!((&*controls.id, &*controls.data), ("", "11"));
        assert_eq!(columns.controls.highlight_ms, None);
        assert!(!columns.controls.get(TraceMode::Fixed).groups.active());

        let filters = applied(parts(false, true, false));
        let controls = filters.controls.get(TraceMode::Chronological);
        assert!(filters.columns.data && !filters.controls.display.utc);
        assert_eq!(controls.sort, Column::Channel);
        assert_eq!((&*controls.id, &*controls.data), ("123", ""));
        assert!(controls.related && filters.filters_open);
        assert_eq!(on(&filters), [("Engine".to_owned(), true)]);

        let colors = applied(parts(false, false, true));
        assert!(colors.controls.highlight_ms.is_some() && colors.columns.data);
        assert_eq!(colors.controls.get(TraceMode::Chronological).data, "11");
    }

    #[test]
    fn a_filter_preset_keeps_the_groups_of_the_view() {
        let engine = group(1, "Engine", 0x100);
        let preset = Preset::of(
            "Engine",
            Parts::ALL,
            &with_groups(std::slice::from_ref(&engine)),
        );

        let mut other = with_groups(&[group(5, "Brake", 0x200)]);
        preset.apply(&mut other).unwrap();
        let both = [("Brake".to_owned(), false), ("Engine".to_owned(), true)];
        assert_eq!(on(&other), both);
        preset.apply(&mut other).unwrap();
        assert_eq!(on(&other), both, "the group is not added twice");

        let mut changed = group(1, "Engine", 0x101);
        changed.enabled = false;
        let mut third = with_groups(&[changed]);
        preset.apply(&mut third).unwrap();
        assert_eq!(on(&third).len(), 2, "a group with other rules stays");
    }

    #[test]
    fn presets_are_kept_with_the_names_of_their_channels() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        let home = root.path().join("a");
        let trace = with_groups(&[group(1, "Engine", 0x100)]);
        let mut presets = open(&local, &project(&home, &["body", "motor"]));
        save(&mut presets, "Motor", Parts::ALL, &trace);
        save(&mut presets, "brake", Parts::ALL, &Trace::default());
        save(&mut presets, "gone", Parts::ALL, &Trace::default());
        presets.store.change(Change::Delete("gone".into()));
        drop(presets);

        // Another channel in front changes the numbers.
        let presets = open(&local, &project(&home, &["aux", "body", "motor"]));
        let names: Vec<_> = presets.presets().iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["brake", "Motor"]);
        let rule = &presets.presets()[1].groups[0].pass[0].target;
        assert_eq!(rule.channel, Some(2));
        let binding = rule.dbc.as_ref().unwrap();
        assert_eq!(
            (binding.path.clone(), binding.scope),
            (Some(database()), Some(2))
        );
        assert_eq!(
            fs::read_dir(&home).unwrap().count(),
            1,
            "not in the project"
        );

        let elsewhere = project(&root.path().join("b"), &[]);
        assert!(open(&local, &elsewhere).presets().is_empty());
    }

    #[test]
    fn a_name_is_used_once_and_the_number_is_bounded() {
        let trace = Trace::default();
        let mut kept = Presets::default();
        for index in 0..MAX_PRESETS + 3 {
            let preset = Preset::of(&format!("P{index:02}"), Parts::ALL, &trace);
            kept.apply(&Change::Save(Box::new(preset)));
        }
        assert_eq!(kept.presets.len(), MAX_PRESETS);
        let colors = Parts {
            colors: true,
            ..Parts::default()
        };
        kept.apply(&Change::Save(Box::new(Preset::of(" p00 ", colors, &trace))));
        assert_eq!(kept.presets.len(), MAX_PRESETS);
        assert_eq!(kept.presets[0].name, "p00");
        assert_eq!(kept.presets[0].parts, colors);
        assert!(kept.valid());
    }
}
