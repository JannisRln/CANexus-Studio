//! Presets in the project, one file each (REQ-TRACE-028, DEV-DEC-164). A file
//! names channels, has database paths relative to the project and leaves out
//! what has its default value.

use std::{collections::BTreeMap, path::Path};

use canexus_project::{valid_page_name, LoadedProject};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use toml::Table;

use super::{Parts, Preset};
use crate::{project_pages::Home, trace_filter_files};

const SCHEMA_VERSION: u32 = 1;

/// A new content of the file with this name, or `None` to delete it.
pub(crate) type Change = (String, Option<Table>);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    id: String,
    name: String,
    parts: Parts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    classic: Option<Table>,
    #[serde(default, skip_serializing_if = "Table::is_empty")]
    view: Table,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<serde_json::Value>,
}

/// The settings of `value` that differ from those of an empty table.
fn differences<T: DeserializeOwned + Serialize>(value: &T) -> Result<Table, String> {
    fn table<T: Serialize>(value: &T) -> Result<Table, String> {
        Table::try_from(value).map_err(|error| error.to_string())
    }
    let usual: T = read_table(Table::new())?;
    let usual = table(&usual)?;
    let mut changed = table(value)?;
    changed.retain(|key, value| usual.get(key) != Some(value));
    // Both displays of a view; everything else is one value.
    for (key, value) in &mut changed {
        if let (Some(value), Some(usual)) = (value.as_table_mut(), usual.get(key)) {
            value.retain(|key, value| usual.get(key) != Some(value));
        }
    }
    Ok(changed)
}

fn read_table<T: DeserializeOwned>(table: Table) -> Result<T, String> {
    table
        .try_into()
        .map_err(|error: toml::de::Error| error.message().to_owned())
}

fn write(id: &str, preset: &Preset, home: &Home) -> Result<Table, String> {
    let stored = |path: &Path| {
        home.stored(path)
            .map_err(|_| "a filter uses a DBC outside this project".to_owned())
    };
    let groups = preset.groups.iter();
    let file = File {
        schema_version: SCHEMA_VERSION,
        id: id.to_owned(),
        name: preset.name.clone(),
        parts: preset.parts,
        classic: preset.classic.as_ref().map(differences).transpose()?,
        view: differences(&preset.view)?,
        groups: groups
            .map(|group| trace_filter_files::write(group, &stored))
            .collect::<Result<_, _>>()?,
    };
    Table::try_from(file).map_err(|error| error.to_string())
}

fn read(id: &str, text: &str, home: &Home) -> Result<Preset, String> {
    let file: File = toml::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| error.message().to_owned())?;
    if file.schema_version != SCHEMA_VERSION || file.id != id {
        return Err("another schema version, or an ID that is not the file name".into());
    }
    let opened = |path: &Path| home.opened(path);
    let groups = file.groups.iter();
    let preset = Preset {
        name: file.name,
        parts: file.parts,
        classic: file.classic.map(read_table).transpose()?,
        view: read_table(file.view)?,
        groups: groups
            .map(|group| trace_filter_files::read("", group, &opened).map(|group| group.content()))
            .collect::<Result<_, _>>()?,
    };
    preset
        .valid()
        .then_some(preset)
        .ok_or_else(|| "a value is out of range".into())
}

/// The presets of the open project, with changes that are not saved yet.
#[derive(Default)]
pub(super) struct Shared {
    home: Option<Home>,
    /// Content of the files by their name.
    files: BTreeMap<String, String>,
    presets: Vec<(String, Result<Preset, String>)>,
    changes: Vec<Change>,
    pub(super) error: Option<String>,
}

impl Shared {
    /// Follows the files of the open project. Call it every frame.
    pub(super) fn follow<'a>(
        &mut self,
        project: Option<&LoadedProject>,
        files: impl Iterator<Item = (&'a str, &'a str)>,
    ) {
        let Some(project) = project else {
            *self = Self::default();
            return;
        };
        let known = self.home.as_ref().is_some_and(|home| home.is_of(project));
        let files: BTreeMap<_, _> = files.collect();
        let same =
            |(new, old): ((&&str, &&str), (&String, &String))| new.0 == old.0 && new.1 == old.1;
        if known && files.len() == self.files.len() && files.iter().zip(&self.files).all(same) {
            return;
        }
        let home = Home::of(project);
        self.presets = home.channels.scope(|| {
            let files = files.iter();
            files
                .map(|(id, text)| ((*id).to_owned(), read(id, text, &home)))
                .collect()
        });
        let name = |(id, preset): &(String, Result<Preset, String>)| {
            preset
                .as_ref()
                .map_or(id, |preset| &preset.name)
                .to_lowercase()
        };
        self.presets.sort_by_cached_key(name);
        self.files = files
            .into_iter()
            .map(|(id, text)| (id.to_owned(), text.to_owned()))
            .collect();
        if !known {
            self.changes.clear();
            self.error = None;
        }
        self.home = Some(home);
    }

    /// Files with their preset, or why it cannot be used.
    pub(super) fn presets(&self) -> &[(String, Result<Preset, String>)] {
        &self.presets
    }

    fn file_of(&self, name: &str) -> Option<&str> {
        let mut presets = self.presets.iter();
        let named = |preset: &Result<Preset, String>| {
            preset.as_ref().is_ok_and(|preset| preset.is_named(name))
        };
        let (id, _) = presets.find(|(_, preset)| named(preset))?;
        Some(id)
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.file_of(name).is_some()
    }

    /// Puts a preset into the project, in place of the one with its name.
    pub(super) fn share(&mut self, preset: &Preset) -> Result<(), String> {
        let home = self.home.as_ref().ok_or("no project is open")?;
        let id = match self.file_of(&preset.name) {
            Some(id) => id.to_owned(),
            None => {
                let taken = self.files.keys().cloned().collect();
                let id = trace_filter_files::new_name(&preset.name, &taken);
                if valid_page_name(&id) {
                    id
                } else {
                    format!("preset-{id}")
                }
            }
        };
        let table = home.channels.scope(|| write(&id, preset, home))?;
        self.changes.push((id, Some(table)));
        Ok(())
    }

    pub(super) fn delete(&mut self, id: String) {
        self.changes.push((id, None));
    }

    pub(super) fn take_changes(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.changes)
    }
}
