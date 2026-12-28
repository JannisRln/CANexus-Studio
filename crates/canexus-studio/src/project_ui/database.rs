//! Native Database workspace: one project library, channel-local assignments,
//! and instance-local navigation. All persisted edits use Save Project.

use super::*;
use crate::{dbc_library::DbcEntry, signals::SignalWorkspace};
use canexus_core::can::CanId;
use std::collections::HashMap;

/// Transient selection and filters belong to each docked widget instance.
#[derive(Clone, Default)]
pub(crate) struct DatabaseViewState {
    pub(super) channel: Option<String>,
    pub(super) selected: Option<String>,
    query: String,
    filter: DatabaseFilter,
    message_query: String,
    message: Option<CanId>,
    confirm_remove: Option<String>,
    collisions: CollisionCache,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DatabaseFilter {
    #[default]
    All,
    Active,
    Disabled,
    Issues,
}

impl DatabaseFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Disabled => "Disabled",
            Self::Issues => "Issues",
        }
    }
}

#[derive(Clone)]
struct ResourceRow {
    path: String,
    entry: Option<Arc<DbcEntry>>,
    error: Option<String>,
    state: (StatusKind, &'static str),
    enabled: bool,
    active: bool,
    toggle: bool,
    assigned: usize,
    active_count: usize,
    priority: usize,
}

impl ResourceRow {
    fn issue(&self) -> bool {
        matches!(self.state.0, StatusKind::Warning | StatusKind::Error)
    }

    fn matches(&self, query: &str, filter: DatabaseFilter, shadowed: usize) -> bool {
        (query.is_empty() || self.path.to_ascii_lowercase().contains(query))
            && match filter {
                DatabaseFilter::All => true,
                DatabaseFilter::Active => self.active,
                DatabaseFilter::Disabled => !self.enabled,
                DatabaseFilter::Issues => self.issue() || shadowed != 0,
            }
    }
}

/// Cache collision analysis by parsed generation, draft priority and activation.
/// This avoids rescanning every message of every database each UI frame.
#[derive(Clone, Default)]
struct CollisionCache {
    key: Vec<(String, Option<u64>, bool)>,
    shadowed: HashMap<String, HashSet<CanId>>,
}

impl CollisionCache {
    fn update(&mut self, rows: &[ResourceRow], channel: bool) {
        let key = if channel {
            rows.iter()
                .map(|row| {
                    (
                        row.path.clone(),
                        row.entry.as_ref().map(|entry| entry.generation),
                        row.enabled,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        if self.key == key {
            return;
        }
        self.key = key;
        self.shadowed.clear();
        let mut seen = HashSet::new();
        if channel {
            for row in rows.iter().filter(|row| row.enabled) {
                if let Some(entry) = &row.entry {
                    let shadowed = entry
                        .messages
                        .iter()
                        .filter_map(|message| {
                            (!seen.insert(message.can_id)).then_some(message.can_id)
                        })
                        .collect::<HashSet<_>>();
                    if !shadowed.is_empty() {
                        self.shadowed.insert(row.path.clone(), shadowed);
                    }
                }
            }
        }
    }

    fn count(&self, path: &str) -> usize {
        self.shadowed.get(path).map_or(0, HashSet::len)
    }
}

/// Drops are fenced by the project identity and its published revision.
#[derive(Clone, Debug)]
struct DatabaseDrag {
    project: PathBuf,
    generation: u64,
    path: String,
}

fn name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

impl ProjectUi {
    fn database_row(
        &self,
        signals: &SignalWorkspace,
        saved: &ProjectDbcConfiguration,
        channel: Option<&str>,
        path: &str,
        priority: usize,
    ) -> ResourceRow {
        let project = self.open.as_ref().expect("database project open");
        let resource = project
            .resources
            .iter()
            .find(|resource| resource.kind == ResourceKind::Dbc && resource.expression == path);
        let entry = resource
            .and_then(|resource| signals.project_dbc_entry(&resource.path))
            .cloned();
        let error = resource
            .and_then(|resource| signals.project_dbc_error(&resource.path))
            .map(str::to_owned);
        let global = self.dbc_disabled_files.contains(path);
        let enabled = !global
            && channel.is_none_or(|channel| {
                !self
                    .dbc_disabled
                    .contains(&(channel.to_owned(), path.to_owned()))
            });
        let saved_assignment = channel.is_none_or(|channel| {
            saved
                .assignments
                .get(channel)
                .is_some_and(|entries| entries.iter().any(|entry| entry == path))
        });
        let saved_file =
            saved.library.iter().any(|entry| entry == path) || is_discovered_dbc(project, path);
        let active_count = saved
            .assignments
            .iter()
            .filter(|(channel, entries)| {
                entries.iter().any(|entry| entry == path)
                    && resource.is_some_and(|resource| {
                        logical_channel_scope(&project.definition.channels, channel)
                            .and_then(|scope| signals.project_dbc_slot(&resource.path, scope))
                            .is_some_and(|slot| slot.enabled)
                    })
            })
            .count();
        let active = match channel {
            None => active_count > 0,
            Some(channel) => resource.is_some_and(|resource| {
                logical_channel_scope(&project.definition.channels, channel)
                    .and_then(|scope| signals.project_dbc_slot(&resource.path, scope))
                    .is_some_and(|slot| slot.enabled)
            }),
        };
        let assigned = self
            .dbc_draft
            .assignments
            .values()
            .filter(|entries| entries.iter().any(|entry| entry == path))
            .count();
        let state = if !saved_file || !saved_assignment {
            (StatusKind::Info, "Pending save")
        } else if let Some(resource) = resource {
            if resource.status != ResourceStatus::Present {
                (StatusKind::Error, status_label(resource.status))
            } else if error.is_some() {
                (StatusKind::Error, "Import failed")
            } else if self
                .changes
                .contains_key(&(ResourceKind::Dbc, resource.index))
            {
                (StatusKind::Warning, "Changed on disk")
            } else if !enabled {
                (
                    StatusKind::Neutral,
                    if global {
                        "Globally disabled"
                    } else {
                        "Disabled"
                    },
                )
            } else if let Some(entry) = &entry {
                if entry.diagnostics.iter().any(|diagnostic| {
                    diagnostic.severity == canexus_core::dbc::import::DbcSeverity::Error
                }) {
                    (StatusKind::Error, "Import errors")
                } else if !entry.diagnostics.is_empty() || entry.lossy_text {
                    (StatusKind::Warning, "Import diagnostics")
                } else if active {
                    (StatusKind::Success, "Active")
                } else if channel.is_none() {
                    (StatusKind::Neutral, "Available")
                } else if signals.is_loading() {
                    (StatusKind::Info, "Importing")
                } else {
                    (StatusKind::Error, "Not loaded")
                }
            } else if signals.is_loading() {
                (StatusKind::Info, "Importing")
            } else {
                (StatusKind::Error, "Not loaded")
            }
        } else {
            (StatusKind::Error, "Unresolved path")
        };
        ResourceRow {
            path: path.to_owned(),
            entry,
            error,
            state,
            enabled,
            active,
            toggle: saved_file && saved_assignment && (channel.is_none() || !global),
            assigned,
            active_count,
            priority,
        }
    }

    fn database_rows(
        &self,
        view: &DatabaseViewState,
        signals: &SignalWorkspace,
    ) -> Vec<ResourceRow> {
        let saved = self
            .open
            .as_ref()
            .expect("database project open")
            .definition
            .dbcs();
        let entries = match &view.channel {
            Some(channel) => self
                .dbc_draft
                .assignments
                .get(channel)
                .map_or(&[][..], Vec::as_slice),
            None => &self.dbc_draft.library,
        };
        entries
            .iter()
            .enumerate()
            .map(|(index, path)| {
                self.database_row(signals, &saved, view.channel.as_deref(), path, index)
            })
            .collect()
    }

    fn database_channels(&self) -> Vec<String> {
        let mut channels: Vec<_> = self.channel_draft.keys().cloned().collect();
        channels.extend(
            self.dbc_draft
                .assignments
                .keys()
                .filter(|name| !self.channel_draft.contains_key(*name))
                .cloned(),
        );
        channels
    }

    fn valid_database_drag(&self, drag: &DatabaseDrag) -> bool {
        self.open.as_ref().is_some_and(|project| {
            project.instance.project_file() == drag.project.as_path()
                && self.watch_generation == drag.generation
                && self.dbc_draft.library.contains(&drag.path)
        })
    }

    fn drop_database(&mut self, drag: &DatabaseDrag, channel: &str, before: Option<&str>) {
        if !self.valid_database_drag(drag) || !self.channel_draft.contains_key(channel) {
            return;
        }
        self.dbc_draft.assign(channel, &drag.path);
        if let (Some(before), Some(entries)) = (before, self.dbc_draft.assignments.get(channel)) {
            if let (Some(from), Some(to)) = (
                entries.iter().position(|path| path == &drag.path),
                entries.iter().position(|path| path == before),
            ) {
                self.dbc_draft.move_priority(channel, from, to);
            }
        }
    }

    fn choose_database_scope(view: &mut DatabaseViewState, channel: Option<String>) {
        if view.channel != channel {
            view.channel = channel;
            view.selected = None;
            view.message = None;
        }
    }

    fn database_navigation(
        &mut self,
        ui: &mut egui::Ui,
        view: &mut DatabaseViewState,
        channels: &[String],
        editable: bool,
        compact: bool,
    ) {
        if compact {
            let label = view
                .channel
                .clone()
                .unwrap_or_else(|| "Database library".into());
            ds::combo(ui, "database-scope", "Scope", &label, |ui| {
                if ui
                    .selectable_label(view.channel.is_none(), "Database library")
                    .clicked()
                {
                    Self::choose_database_scope(view, None);
                }
                for channel in channels {
                    if ui
                        .selectable_label(view.channel.as_ref() == Some(channel), channel.as_str())
                        .clicked()
                    {
                        Self::choose_database_scope(view, Some(channel.clone()));
                    }
                }
            });
            return;
        }
        section_label(ui, "Resources");
        let library = format!("Database library · {}", self.dbc_draft.library.len());
        if ds::icon_page_tab(ui, view.channel.is_none(), ToolbarIcon::Table, &library)
            .accessible_name("Database library")
            .clicked()
        {
            Self::choose_database_scope(view, None);
        }
        ui.add_space(Spacing::GutterSm.points());
        section_label(ui, "CAN channels");
        for channel in channels {
            let count = self.dbc_draft.assignments.get(channel).map_or(0, Vec::len);
            let label = format!("{channel}  ·  {count}");
            let response = ds::icon_page_tab(
                ui,
                view.channel.as_ref() == Some(channel),
                ToolbarIcon::Network,
                &label,
            )
            .accessible_name(channel.as_str())
            .on_hover_text("Select channel; drop a database here to assign it");
            if response.clicked() {
                Self::choose_database_scope(view, Some(channel.clone()));
            }
            if editable {
                if let Some(drag) = response.dnd_release_payload::<DatabaseDrag>() {
                    self.drop_database(&drag, channel, None);
                }
            }
        }
        if channels.is_empty() {
            ds::empty_state(ui, "No logical channels");
        }
    }

    fn toggle_database(&mut self, channel: Option<&str>, path: &str, enabled: bool) {
        if let Some(channel) = channel {
            let key = (channel.to_owned(), path.to_owned());
            if enabled {
                self.dbc_disabled.remove(&key);
            } else {
                self.dbc_disabled.insert(key);
            }
        } else if enabled {
            self.dbc_disabled_files.remove(path);
        } else {
            self.dbc_disabled_files.insert(path.to_owned());
        }
        self.dbc_activation_dirty = true;
    }

    pub(super) fn database_picker(&mut self, ui: &mut egui::Ui, replace: Option<String>) {
        let Some(project) = &self.open else { return };
        let directory = project.instance.context().project_dir().to_path_buf();
        self.dbc_replace = replace;
        self.dbc_picker.open(
            ui,
            "Choose a project DBC",
            crate::signals::DBC_FILTER,
            "",
            Some(&directory),
        );
    }

    /// Takes the chosen file into the draft; returns its path in the project.
    pub(super) fn apply_database_picker(&mut self, ui: &mut egui::Ui) -> Option<String> {
        let file = self.dbc_picker.ui(ui)?;
        let project = self.open.as_ref()?;
        let directory = project.instance.context().project_dir();
        let replace = self.dbc_replace.take();
        let path = project_relative(directory, &file).and_then(|path| {
            self.take_database(path.clone(), replace.as_deref())?;
            Ok(path)
        });
        self.dbc_message = path.as_ref().err().cloned();
        path.ok()
    }

    /// Adds `path` to the draft, or puts it in the place of `replace`. The
    /// replacement may already be in the project: a renamed file is found in
    /// the project folder by itself.
    pub(super) fn take_database(
        &mut self,
        path: String,
        replace: Option<&str>,
    ) -> Result<(), String> {
        let draft = &mut self.dbc_draft;
        let known = draft.library.contains(&path);
        let Some(old) = replace.filter(|old| *old != path) else {
            if known {
                return Err(format!("{path} is already in the project"));
            }
            canexus_project::insert_reference(&mut draft.library, path);
            return Ok(());
        };
        let index = draft
            .library
            .iter()
            .position(|entry| entry == old)
            .ok_or_else(|| format!("{old} is no longer in the project"))?;
        for entries in draft.assignments.values_mut() {
            if entries.contains(&path) {
                entries.retain(|entry| entry != old);
            }
            for entry in entries.iter_mut().filter(|entry| **entry == old) {
                entry.clone_from(&path);
            }
        }
        if known {
            draft.library.remove(index);
        } else {
            draft.library[index] = path;
        }
        Ok(())
    }

    fn assign_database_menu(&mut self, ui: &mut egui::Ui, channel: &str) {
        let available: Vec<_> = self
            .dbc_draft
            .library
            .iter()
            .filter(|path| {
                !self
                    .dbc_draft
                    .assignments
                    .get(channel)
                    .is_some_and(|entries| entries.contains(path))
            })
            .cloned()
            .collect();
        if available.is_empty() {
            ds::empty_state(ui, "No additional databases");
        }
        for path in available {
            if ui.button(name(&path)).on_hover_text(&path).clicked() {
                self.dbc_draft.assign(channel, &path);
                ui.close();
            }
        }
    }

    fn assignment_menu(&mut self, ui: &mut egui::Ui, path: &str, channels: &[String]) {
        if ds::button(ui, ButtonKind::Quiet, "Assign to all", !channels.is_empty()).clicked() {
            for channel in channels {
                if self.channel_draft.contains_key(channel) {
                    self.dbc_draft.assign(channel, path);
                }
            }
        }
        ui.separator();
        for channel in channels {
            let mut assigned = self
                .dbc_draft
                .assignments
                .get(channel)
                .is_some_and(|entries| entries.iter().any(|entry| entry == path));
            if ui
                .add_enabled(
                    self.channel_draft.contains_key(channel) || assigned,
                    egui::Checkbox::new(&mut assigned, channel.as_str()),
                )
                .changed()
            {
                if assigned {
                    self.dbc_draft.assign(channel, path);
                } else {
                    self.dbc_draft.unassign(channel, path);
                }
            }
        }
    }

    fn database_actions(
        &mut self,
        ui: &mut egui::Ui,
        view: &mut DatabaseViewState,
        path: &str,
        channels: &[String],
    ) {
        if let Some(channel) = view.channel.clone() {
            let position = self
                .dbc_draft
                .assignments
                .get(&channel)
                .and_then(|entries| entries.iter().position(|entry| entry == path));
            let count = self.dbc_draft.assignments.get(&channel).map_or(0, Vec::len);
            if let Some(index) = position {
                if ds::icon_button(
                    ui,
                    ButtonKind::Quiet,
                    ToolbarIcon::ArrowUp,
                    "Move up",
                    index > 0,
                )
                .clicked()
                {
                    self.dbc_draft
                        .move_priority(&channel, index, index.saturating_sub(1));
                    ui.close();
                }
                if ds::icon_button(
                    ui,
                    ButtonKind::Quiet,
                    ToolbarIcon::ArrowDown,
                    "Move down",
                    index + 1 < count,
                )
                .clicked()
                {
                    self.dbc_draft.move_priority(&channel, index, index + 1);
                    ui.close();
                }
                if ds::icon_button(
                    ui,
                    ButtonKind::Quiet,
                    ToolbarIcon::Disconnect,
                    "Unassign",
                    true,
                )
                .clicked()
                {
                    self.dbc_draft.unassign(&channel, path);
                    ui.close();
                }
            }
        }
        ds::icon_menu(ui, ToolbarIcon::Connect, "Assign channels…", |ui| {
            self.assignment_menu(ui, path, channels);
        });
        if ds::icon_button(
            ui,
            ButtonKind::Quiet,
            ToolbarIcon::Edit,
            "Replace DBC…",
            true,
        )
        .clicked()
        {
            self.database_picker(ui, Some(path.to_owned()));
            ui.close();
        }
        let discovered = self
            .open
            .as_ref()
            .is_some_and(|project| is_discovered_dbc(project, path));
        if ds::icon_button(
            ui,
            ButtonKind::Destructive,
            ToolbarIcon::Delete,
            "Remove database…",
            !discovered,
        )
        .on_disabled_hover_text("Found in the project folder; move or delete the file to remove it")
        .clicked()
        {
            view.confirm_remove = Some(path.to_owned());
            ui.close();
        }
    }

    fn database_table(
        &mut self,
        ui: &mut egui::Ui,
        view: &mut DatabaseViewState,
        rows: &[ResourceRow],
        channels: &[String],
        editable: bool,
    ) {
        let channel = view.channel.clone();
        let query = view.query.to_ascii_lowercase();
        let filtered: Vec<_> = rows
            .iter()
            .filter(|row| row.matches(&query, view.filter, view.collisions.count(&row.path)))
            .collect();
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(channel.as_deref().unwrap_or("Database library"))
                    .font(TypographyRole::TitleSm.font())
                    .strong(),
            );
            ui.weak(format!("{} / {} databases", filtered.len(), rows.len()));
            if let Some(channel) = &channel {
                ui.add_enabled_ui(editable && self.channel_draft.contains_key(channel), |ui| {
                    ds::icon_menu(ui, ToolbarIcon::Add, "Assign database…", |ui| {
                        self.assign_database_menu(ui, channel);
                    });
                });
            }
        });
        let project_path = self
            .open
            .as_ref()
            .expect("database project open")
            .instance
            .project_file()
            .to_owned();
        let name_width = (ui.available_width() - 470.0).clamp(150.0, 700.0);
        egui::ScrollArea::horizontal().id_salt("database-columns").auto_shrink([false, true]).show(ui, |ui| {
            ds::table(ui, "database-table", true, |ui| {
                if channel.is_some() {
                    ds::table_header(ui, "Priority");
                }
                ds::table_header(ui, if channel.is_some() { "On" } else { "Global" });
                ui.allocate_ui_with_layout(egui::vec2(name_width, ui.spacing().interact_size.y), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.set_min_width(name_width);
                    ds::table_header(ui, "Database");
                });
                ds::table_header(ui, "Messages");
                ds::table_header(ui, "Signals");
                ds::table_header(ui, if channel.is_some() { "Collisions" } else { "Channels" });
                ds::table_header(ui, "Status");
                ui.end_row();
                for row in &filtered {
                    if channel.is_some() {
                        ui.monospace(format!("{}", row.priority + 1));
                    }
                    let mut enabled = row.enabled;
                    let activation_label = match &channel {
                        Some(channel) => format!("Activate {} on {channel}", name(&row.path)),
                        None => format!("Globally activate {}", name(&row.path)),
                    };
                    if ui.push_id((&row.path, "activation"), |ui| {
                        ui.add_enabled(editable && row.toggle, egui::Checkbox::new(&mut enabled, ""))
                            .accessible_name(activation_label.as_str())
                            .on_hover_text("Temporary runtime activation; not written to the project")
                    }).inner.changed()
                    {
                        self.toggle_database(channel.as_deref(), &row.path, enabled);
                        ui.ctx().request_repaint();
                    }
                    let selected = view.selected.as_ref() == Some(&row.path);
                    let response = ui.push_id((&row.path, "name"), |ui| {
                        ui.set_width(name_width);
                        ui.add(
                            egui::Button::selectable(selected, name(&row.path))
                                .sense(egui::Sense::click_and_drag()),
                        )
                    }).inner.on_hover_text(&row.path);
                    if response.clicked() {
                        view.selected = Some(row.path.clone());
                        view.message = None;
                    }
                    if editable {
                        response.dnd_set_drag_payload(DatabaseDrag {
                            project: project_path.clone(),
                            generation: self.watch_generation,
                            path: row.path.clone(),
                        });
                        if let Some(channel) = &channel {
                            if let Some(drag) = response.dnd_release_payload::<DatabaseDrag>() {
                                self.drop_database(&drag, channel, Some(&row.path));
                            }
                        }
                        ds::context_menu(&response, |ui| {
                            self.database_actions(ui, view, &row.path, channels);
                        });
                    }
                    ui.monospace(row.entry.as_ref().map_or_else(|| "—".into(), |entry| entry.messages.len().to_string()));
                    ui.monospace(row.entry.as_ref().map_or_else(|| "—".into(), |entry| entry.signal_count().to_string()));
                    if channel.is_some() {
                        let count = view.collisions.count(&row.path);
                        if count == 0 {
                            ui.weak("—");
                        } else {
                            ds::status(ui, StatusKind::Warning, &format!("{count} shadowed"))
                                .on_hover_text("Higher priority enabled database defines the same CAN ID in this draft");
                        }
                    } else {
                        ui.monospace(format!("{}/{}", row.active_count, row.assigned))
                            .on_hover_text("Active saved assignments / draft assignments");
                    }
                    ds::status(ui, row.state.0, row.state.1).on_hover_text(row.error.as_deref().unwrap_or(row.state.1));
                    ui.end_row();
                }
            });
        });
        if filtered.is_empty() {
            ds::empty_state(
                ui,
                if rows.is_empty() && channel.is_none() {
                    "No database found. Put .dbc files into the project folder or its dbc folder."
                } else if rows.is_empty() {
                    "No database assigned"
                } else {
                    "No matching databases"
                },
            );
        }
    }

    pub(crate) fn database_inspector(
        &self,
        ui: &mut egui::Ui,
        view: &DatabaseViewState,
        signals: &SignalWorkspace,
    ) {
        let Some(project) = &self.open else { return };
        let Some(path) = view
            .selected
            .as_ref()
            .filter(|path| self.dbc_draft.library.contains(path))
        else {
            ds::empty_state(ui, "Select a database to inspect its properties.");
            return;
        };
        let saved = project.definition.dbcs();
        let row = self.database_row(signals, &saved, view.channel.as_deref(), path, 0);
        let assigned = self
            .dbc_draft
            .assignments
            .iter()
            .filter_map(|(channel, entries)| entries.contains(path).then_some(channel.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let resource = project
            .resources
            .iter()
            .find(|resource| resource.kind == ResourceKind::Dbc && resource.expression == *path);
        let location = match resource {
            Some(resource) if resource.is_outside(&project.instance) => {
                "Outside the project folder, not portable".into()
            }
            Some(_) => "Project folder".into(),
            None => "Unknown until saved".into(),
        };
        section_label(ui, "Database properties");
        ui.label(
            egui::RichText::new(name(path))
                .font(TypographyRole::TitleSm.font())
                .strong(),
        );
        ds::status(ui, row.state.0, row.state.1);
        ds::property_rows(
            ui,
            &[
                ("Path", path.clone()),
                ("Location", location),
                (
                    "Source",
                    if is_discovered_dbc(project, path) {
                        "Found in project folder".into()
                    } else {
                        "Project configuration".into()
                    },
                ),
                (
                    "Assigned channels",
                    if assigned.is_empty() {
                        "None".into()
                    } else {
                        assigned
                    },
                ),
                (
                    "Messages",
                    row.entry.as_ref().map_or_else(
                        || "Unavailable".into(),
                        |entry| entry.messages.len().to_string(),
                    ),
                ),
                (
                    "Signals",
                    row.entry.as_ref().map_or_else(
                        || "Unavailable".into(),
                        |entry| entry.signal_count().to_string(),
                    ),
                ),
                (
                    "Diagnostics",
                    row.entry.as_ref().map_or_else(
                        || "Unavailable".into(),
                        |entry| entry.diagnostics.len().to_string(),
                    ),
                ),
            ],
        );
        if let Some(error) = row.error {
            ds::status(ui, StatusKind::Error, &error);
        }
        if let Some(entry) = row.entry {
            for diagnostic in entry.diagnostics.iter().take(32) {
                ui.label(crate::signals::describe_diagnostic(diagnostic));
            }
            if entry.diagnostics.len() > 32 || entry.diagnostics_truncated {
                ui.weak("Additional import diagnostics omitted.");
            }
        }
    }

    fn database_messages(
        ui: &mut egui::Ui,
        view: &mut DatabaseViewState,
        entry: &DbcEntry,
        path: &str,
    ) {
        section_label(ui, "Messages and signals");
        ds::search_field_with_limit(
            ui,
            "database-message-search",
            "Find message",
            &mut view.message_query,
            "Name or CAN ID",
            128,
        );
        let query = view.message_query.to_ascii_lowercase();
        let messages: Vec<_> = entry
            .messages
            .iter()
            .filter(|message| {
                query.is_empty()
                    || message.message.name.to_ascii_lowercase().contains(&query)
                    || format!("0x{:X}", message.can_id.raw())
                        .to_ascii_lowercase()
                        .contains(&query)
            })
            .collect();
        let widths = [
            88.0,
            (ui.available_width() - 300.0).clamp(120.0, 520.0),
            64.0,
            116.0,
        ];
        let row_height = ds::table_row_content_height(ui);
        egui::ScrollArea::horizontal()
            .id_salt("database-message-columns")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (heading, width) in ["CAN ID", "Message", "Signals", "Interpretation"]
                        .into_iter()
                        .zip(widths)
                    {
                        ui.allocate_ui_with_layout(
                            egui::vec2(width, row_height),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_width(width);
                                ds::table_header(ui, heading);
                            },
                        );
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("database-messages")
                    .max_height(180.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, row_height, messages.len(), |ui, range| {
                        for index in range {
                            let message = messages[index];
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(widths[0], row_height),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_min_width(widths[0]);
                                        ui.monospace(format!(
                                            "0x{:X}{}",
                                            message.can_id.raw(),
                                            if message.can_id.is_extended() {
                                                "x"
                                            } else {
                                                ""
                                            },
                                        ));
                                    },
                                );
                                ui.allocate_ui_with_layout(
                                    egui::vec2(widths[1], row_height),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_width(widths[1]);
                                        if ui
                                            .selectable_label(
                                                view.message == Some(message.can_id),
                                                &message.message.name,
                                            )
                                            .clicked()
                                        {
                                            view.message = Some(message.can_id);
                                        }
                                    },
                                );
                                ui.allocate_ui_with_layout(
                                    egui::vec2(widths[2], row_height),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_min_width(widths[2]);
                                        ui.label(message.message.signals.len().to_string());
                                    },
                                );
                                ui.allocate_ui_with_layout(
                                    egui::vec2(widths[3], row_height),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        if view
                                            .collisions
                                            .shadowed
                                            .get(path)
                                            .is_some_and(|ids| ids.contains(&message.can_id))
                                        {
                                            ds::status(ui, StatusKind::Warning, "Shadowed");
                                        } else {
                                            ui.weak("—");
                                        }
                                    },
                                );
                            });
                        }
                    });
            });
        if messages.is_empty() {
            ds::empty_state(ui, "No matching messages");
        }
        if let Some(message) = view.message.and_then(|id| entry.message(id)) {
            ui.separator();
            ui.strong(&message.message.name);
            ds::table(ui, "database-message-signals", true, |ui| {
                for heading in ["Signal", "Unit", "Bits", "Minimum", "Maximum"] {
                    ds::table_header(ui, heading);
                }
                ui.end_row();
                for signal in &message.message.signals {
                    ui.label(&signal.name);
                    ui.label(&signal.unit);
                    ui.monospace(format!("{}", signal.layout.bit_length()));
                    ui.monospace(format!("{}", signal.minimum));
                    ui.monospace(format!("{}", signal.maximum));
                    ui.end_row();
                }
            });
        }
    }

    pub(super) fn database_view(
        &mut self,
        ui: &mut egui::Ui,
        view: &mut DatabaseViewState,
        signals: &SignalWorkspace,
    ) {
        let channels = self.database_channels();
        if view
            .channel
            .as_ref()
            .is_some_and(|channel| !channels.contains(channel))
        {
            Self::choose_database_scope(view, None);
        }
        let editable = !self.workspace_busy() && !self.navigation_busy();
        let dirty = self.dbc_draft_dirty();
        let reload = editable && !dirty && !self.channel_draft_dirty() && !self.manifest_stale();
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            if ds::icon_button(
                ui,
                ButtonKind::Primary,
                ToolbarIcon::Add,
                "Add DBC…",
                editable,
            )
            .clicked()
            {
                self.database_picker(ui, None);
            }
            if ds::icon_button(ui, ButtonKind::Quiet, ToolbarIcon::Refresh, "Reload DBCs", reload)
                .on_hover_text("Re-read project databases and look for new files in the project folder; save or discard pending database/channel edits first")
                .clicked()
            {
                self.request_database_reload();
            }
            if let Some(path) = view
                .selected
                .clone()
                .filter(|path| self.dbc_draft.library.contains(path))
            {
                ui.add_enabled_ui(editable, |ui| {
                    ds::form_menu(ui, "Assign channels…", |ui| {
                        self.assignment_menu(ui, &path, &channels);
                    });
                    ds::icon_menu(ui, ToolbarIcon::More, "Actions", |ui| {
                        self.database_actions(ui, view, &path, &channels);
                    });
                });
            }
            if ds::button(ui, ButtonKind::Quiet, "Discard edits", editable && dirty).clicked() {
                self.dbc_draft = library_draft(self.open.as_ref().expect("database project open"));
                self.dbc_message = None;
            }
            ui.separator();
            ds::search_field_with_limit(
                ui,
                "database-search",
                "Search databases",
                &mut view.query,
                "Name or path",
                256,
            );
            let selected = view.filter.label();
            ds::combo(ui, "database-filter", "Filter", selected, |ui| {
                for filter in [
                    DatabaseFilter::All,
                    DatabaseFilter::Active,
                    DatabaseFilter::Disabled,
                    DatabaseFilter::Issues,
                ] {
                    ui.selectable_value(&mut view.filter, filter, filter.label());
                }
            });
        });
        let compact = ui.available_width() < 850.0;
        if compact {
            self.database_navigation(ui, view, &channels, editable, true);
        }
        let body_height = (ui.available_height() - 34.0).max(0.0);
        egui::ScrollArea::vertical()
            .id_salt("database-body")
            .max_height(body_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    if !compact {
                        let theme = design_system::theme_for(ui.visuals());
                        egui::Frame::new()
                            .fill(theme.surface_container_low)
                            .inner_margin(egui::Margin::same(Spacing::GutterSm.points() as i8))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(180.0);
                                    ui.set_min_height((body_height - 16.0).max(0.0));
                                    self.database_navigation(ui, view, &channels, editable, false);
                                });
                            });
                    }
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        ui.add_space(Spacing::GutterSm.points());
                        let rows = self.database_rows(view, signals);
                        if view
                            .selected
                            .as_ref()
                            .is_none_or(|path| !rows.iter().any(|row| &row.path == path))
                        {
                            view.selected = rows.first().map(|row| row.path.clone());
                            view.message = None;
                        }
                        let channel_selected = view.channel.is_some();
                        view.collisions.update(&rows, channel_selected);
                        self.database_table(ui, view, &rows, &channels, editable);
                        ui.add_space(Spacing::GutterSm.points());
                        ui.separator();
                        let selected = rows
                            .iter()
                            .find(|row| view.selected.as_ref() == Some(&row.path));
                        let definition = selected
                            .and_then(|row| row.entry.as_ref().map(|entry| (entry, &row.path)));
                        if let Some((entry, path)) = definition {
                            if ui.available_width() >= 860.0 {
                                ui.horizontal_top(|ui| {
                                    ui.vertical(|ui| {
                                        ui.set_width(300.0);
                                        self.database_inspector(ui, view, signals);
                                    });
                                    ui.separator();
                                    ui.vertical(|ui| {
                                        ui.set_width(ui.available_width());
                                        Self::database_messages(ui, view, entry, path);
                                    });
                                });
                            } else {
                                self.database_inspector(ui, view, signals);
                                ui.separator();
                                Self::database_messages(ui, view, entry, path);
                            }
                        } else {
                            self.database_inspector(ui, view, signals);
                        }
                    });
                });
            });
        ds::chrome(ui, ChromeKind::StatusBar, |ui| {
            ui.weak(format!(
                "{} databases · {} assignments",
                self.dbc_draft.library.len(),
                self.dbc_draft
                    .assignments
                    .values()
                    .map(Vec::len)
                    .sum::<usize>()
            ));
            ui.separator();
            if dirty {
                ds::status(ui, StatusKind::Warning, "Unsaved configuration");
            } else {
                ds::status(ui, StatusKind::Neutral, "Configuration saved");
            }
            if self.dbc_reload.is_some() || signals.is_loading() {
                ui.spinner();
                ui.label("Importing databases");
            }
            if let Some(message) = &self.dbc_message {
                ui.label(message);
            }
        });
        if editable {
            if let Some(path) = self.apply_database_picker(ui) {
                view.selected = Some(path);
                view.message = None;
            }
            if let Some(path) = view.confirm_remove.clone() {
                let mut close = false;
                let modal = ds::dialog(
                    ui.ctx(),
                    ui.scope_id().with("remove-database"),
                    "Remove database?",
                    |ui| {
                        ui.label(format!(
                            "Remove {} and all its channel assignments from the project?",
                            name(&path)
                        ));
                        ui.weak("The DBC file on disk is kept. A file in the project folder or its dbc folder stays available. Save Project applies the change.");
                        ui.horizontal(|ui| {
                            if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                                close = true;
                            }
                            if ds::button(ui, ButtonKind::Destructive, "Remove database", true)
                                .clicked()
                            {
                                self.dbc_draft.remove(&path);
                                close = true;
                            }
                        });
                    },
                );
                if close || modal.should_close() {
                    view.confirm_remove = None;
                }
            }
        }
    }

    pub(super) fn request_database_reload(&mut self) {
        if self.workspace_busy()
            || self.navigation_busy()
            || self.dbc_draft_dirty()
            || self.channel_draft_dirty()
            || self.manifest_stale()
        {
            return;
        }
        let Some(project) = &self.open else { return };
        let path = project.instance.project_file().to_owned();
        let (send, receive) = mpsc::sync_channel(1);
        match thread::Builder::new()
            .name("database-reload".into())
            .spawn(move || {
                let _ = send.send(canexus_project::load(&path).map_err(|error| error.to_string()));
            }) {
            Ok(_) => self.dbc_reload = Some(receive),
            Err(error) => self.dbc_message = Some(error.to_string()),
        }
    }

    pub(super) fn poll_database_reload(&mut self) {
        let Some(receiver) = &self.dbc_reload else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Database reload worker stopped".into()),
        };
        self.dbc_reload = None;
        match result {
            Ok(loaded)
                if self.open.as_ref().is_some_and(|current| {
                    current.instance.project_file() == loaded.instance.project_file()
                        && current.definition.dbcs() == loaded.definition.dbcs()
                        && current.definition.channels == loaded.definition.channels
                }) =>
            {
                self.publish_saved_dbcs(loaded);
                self.dbc_message = Some("Database files reloaded".into());
            }
            Ok(_) => {
                self.dbc_message =
                    Some("Project configuration changed; reload the project first".into())
            }
            Err(error) => self.dbc_message = Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbc_library::{import_text, DEMO_DBC};
    use canexus_core::dbc::DbcSourceId;

    #[test]
    fn collision_cache_distinguishes_priority_and_disabled_resources() {
        let entry = Arc::new(
            import_text(DbcSourceId::new(1), "demo".into(), None, DEMO_DBC, false).unwrap(),
        );
        let row = |path: &str| ResourceRow {
            path: path.into(),
            entry: Some(entry.clone()),
            error: None,
            state: (StatusKind::Success, "Active"),
            enabled: true,
            active: true,
            toggle: true,
            assigned: 1,
            active_count: 1,
            priority: 0,
        };
        let mut rows = vec![row("a.dbc"), row("b.dbc")];
        let mut cache = CollisionCache::default();
        cache.update(&rows, true);
        assert_eq!(cache.count("a.dbc"), 0);
        assert_eq!(cache.count("b.dbc"), entry.messages.len());
        rows[0].enabled = false;
        cache.update(&rows, true);
        assert_eq!(cache.count("b.dbc"), 0);
        rows[0].enabled = true;
        rows.swap(0, 1);
        cache.update(&rows, true);
        assert_eq!(cache.count("a.dbc"), entry.messages.len());
        cache.update(&rows, false);
        assert_eq!(cache.count("a.dbc"), 0);
    }
}
