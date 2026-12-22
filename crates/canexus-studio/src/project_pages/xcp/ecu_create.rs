//! Offline creation of a project-owned XCP ECU. No session or TX is started.

use std::{fmt, path::PathBuf};

use canexus_project::{valid_page_name, xcp_ecu, LoadedProject, MAX_NAME_LEN, MAX_RESOURCE_LEN};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, StatusKind},
};
use eframe::egui;
use toml::{Table, Value};

use crate::{
    file_picker::{self, FileFilter, FilePicker},
    project_ui::ProjectUi,
};

#[derive(Default)]
pub(super) struct ResourceField {
    pub(super) value: String,
    pub(super) picker: FilePicker,
}

impl ResourceField {
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        directory: &std::path::Path,
        label: &str,
        title: &str,
        extension: &'static [&'static str],
    ) -> Result<(), String> {
        ui.horizontal(|ui| {
            components::text_field(
                ui,
                label,
                egui::TextEdit::singleline(&mut self.value)
                    .char_limit(MAX_RESOURCE_LEN)
                    .desired_width(200.0)
                    .hint_text("Optional project-relative path"),
                false,
            );
            if file_picker::browse_button(ui, title) {
                self.picker.open(
                    ui,
                    title,
                    FileFilter {
                        extensions: extension,
                    },
                    &self.value,
                    Some(directory),
                );
            }
        });
        if let Some(path) = self.picker.ui(ui) {
            self.value = file_picker::project_relative(directory, &path)?;
        }
        Ok(())
    }
}

/// Transient form, tied to the project in which it was opened.
pub(super) struct Draft {
    project: PathBuf,
    id: String,
    name: String,
    elf: ResourceField,
    a2l: ResourceField,
    can: bool,
    channel: String,
    master: String,
    slave: String,
    extended: bool,
    timeout_ms: u64,
    error: Option<String>,
}

impl fmt::Debug for Draft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EcuCreationDraft")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Draft {
    pub(super) fn new(project: &LoadedProject) -> Self {
        Self {
            project: project.instance.project_file().to_owned(),
            id: String::new(),
            name: String::new(),
            elf: ResourceField::default(),
            a2l: ResourceField::default(),
            can: !project.definition.channels.is_empty(),
            channel: String::new(),
            master: String::new(),
            slave: String::new(),
            extended: false,
            timeout_ms: 1_000,
            error: None,
        }
    }

    fn table(&self) -> Result<Table, String> {
        if !valid_page_name(&self.id) {
            return Err("Enter a portable lowercase ECU ID (1–64 characters).".into());
        }
        let mut table = Table::new();
        table.insert("schema_version".into(), Value::Integer(1));
        table.insert("id".into(), Value::String(self.id.clone()));
        for (key, value) in [
            ("name", self.name.as_str()),
            ("elf", self.elf.value.as_str()),
            ("a2l", self.a2l.value.as_str()),
        ] {
            if !value.trim().is_empty() {
                table.insert(key.into(), Value::String(value.trim().into()));
            }
        }
        if self.can {
            let parse = |value: &str| {
                let value = value.trim();
                i64::from_str_radix(value.trim_start_matches("0x"), 16)
                    .map(Value::Integer)
                    .map_err(|_| "Enter both CAN IDs in hexadecimal.".to_owned())
            };
            let mut route = Table::new();
            route.insert("kind".into(), Value::String("xcp_can".into()));
            route.insert("channel".into(), Value::String(self.channel.clone()));
            route.insert("master_id".into(), parse(&self.master)?);
            route.insert("slave_id".into(), parse(&self.slave)?);
            route.insert("extended".into(), Value::Boolean(self.extended));
            route.insert("timeout_ms".into(), Value::Integer(self.timeout_ms as i64));
            table.insert("transport".into(), Value::Table(route));
        }
        let text = toml::to_string(&table).map_err(|error| error.to_string())?;
        xcp_ecu::parse_ecu(&self.id, &text)
            .map_err(|error| format!("{}: {:?}", error.field, error.reason))?;
        Ok(table)
    }

    /// Returns true on cancel, project change or successful draft creation.
    pub(super) fn show(&mut self, ui: &egui::Ui, project: &mut ProjectUi) -> bool {
        let Some(opened) = project.open_project() else {
            return true;
        };
        if opened.instance.project_file() != self.project {
            return true;
        }
        let directory = opened.instance.context().project_dir().to_owned();
        let channels: Vec<_> = opened.definition.channels.keys().cloned().collect();
        let response = components::dialog(
            ui.ctx(),
            ui.scope_id().with("add-xcp-ecu"),
            "Add XCP ECU",
            |ui| {
                design_system::native_scope(ui, |ui| {
                ui.set_width(440.0);
                components::text_field(
                    ui,
                    "ECU ID",
                    egui::TextEdit::singleline(&mut self.id)
                        .char_limit(64)
                        .hint_text("motor"),
                    false,
                );
                components::text_field(
                    ui,
                    "Display name",
                    egui::TextEdit::singleline(&mut self.name)
                        .char_limit(MAX_NAME_LEN)
                        .hint_text("Motor ECU"),
                    false,
                );
                ui.separator();
                ui.strong("Firmware");
                if let Err(error) = self.elf.show(
                    ui,
                    &directory,
                    "ELF / DWARF",
                    "Choose firmware ELF",
                    &["elf", "axf", "out"],
                ) {
                    self.error = Some(error);
                }
                if let Err(error) = self.a2l.show(ui, &directory, "A2L", "Choose A2L", &["a2l"]) {
                    self.error = Some(error);
                }
                ui.separator();
                ui.strong("Transport");
                components::checkbox(ui, &mut self.can, "Configure XCP on Classic CAN");
                if self.can {
                    ui.horizontal(|ui| {
                        ui.label("Logical channel");
                        egui::ComboBox::from_id_salt("new-ecu-channel")
                            .selected_text(if self.channel.is_empty() {
                                "Select a saved channel"
                            } else {
                                self.channel.as_str()
                            })
                            .show_ui(ui, |ui| {
                                for channel in &channels {
                                    ui.selectable_value(
                                        &mut self.channel,
                                        channel.clone(),
                                        channel,
                                    );
                                }
                            });
                    });
                    if channels.is_empty() {
                        components::note(ui, "Create and save a measurement channel first.");
                    }
                    components::text_field(
                        ui,
                        "Master CAN ID (hex, request)",
                        egui::TextEdit::singleline(&mut self.master).char_limit(10),
                        false,
                    );
                    components::text_field(
                        ui,
                        "Slave CAN ID (hex, response)",
                        egui::TextEdit::singleline(&mut self.slave).char_limit(10),
                        false,
                    );
                    components::checkbox(ui, &mut self.extended, "Extended CAN IDs (29-bit)");
                    components::numeric_field(
                        ui,
                        "Timeout (ms)",
                        egui::DragValue::new(&mut self.timeout_ms)
                            .range(1..=xcp_ecu::MAX_TIMEOUT_MS),
                    );
                }
                components::note(
                    ui,
                    "Manual connection. Add creates a shared project draft only. Use Save Project to publish it; reload to discover newly referenced firmware. No ECU communication is started.",
                );
                if let Some(error) = &self.error {
                    components::status(ui, StatusKind::Error, error);
                }
                let mut close = false;
                ui.horizontal(|ui| {
                    if components::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                        close = true;
                    }
                    if components::button(
                        ui,
                        ButtonKind::Primary,
                        "Add ECU",
                        !project.workspace_busy(),
                    )
                    .clicked()
                    {
                        match self
                            .table()
                            .and_then(|table| project.stage_new_xcp_ecu(self.id.clone(), table))
                        {
                            Ok(()) => close = true,
                            Err(error) => self.error = Some(error),
                        }
                    }
                });
                close
                }).inner
            },
        );
        response.inner || response.should_close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_and_can_drafts_use_typed_ecu_contract() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(&manifest, "schema_version=1\n[project]\nname='ECU'").unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let mut draft = Draft::new(&project);
        assert!(draft.table().is_err());
        draft.id = "motor".into();
        draft.elf.value = "firmware/motor.elf".into();
        let offline = draft.table().unwrap();
        assert!(!offline.contains_key("transport"));
        assert!(!offline.contains_key("connection"));
        draft.can = true;
        draft.channel = "CAN1".into();
        draft.master = "600".into();
        draft.slave = "600".into();
        assert!(draft.table().is_err());
        draft.slave = "601".into();
        let text = toml::to_string(&draft.table().unwrap()).unwrap();
        let ecu = xcp_ecu::parse_ecu("motor", &text).unwrap();
        assert_eq!(ecu.transport.unwrap().master_id, 0x600);
        assert_eq!(ecu.connection.mode, xcp_ecu::ConnectionMode::Manual);
        draft.slave = "800".into();
        assert!(draft.table().is_err());
        draft.extended = true;
        assert!(draft.table().is_ok());
    }
}
