//! Macros in the project, one file each (REQ-CMD-005, DEV-DEC-171). A key is
//! never shared: it belongs to the settings of the user.

use std::{collections::BTreeMap, path::PathBuf};

use canexus_project::{valid_page_name, LoadedProject};
use serde::{Deserialize, Serialize};
use toml::Table;

use super::{validate, Macro, Step};
use crate::trace_filter_files::new_name;

const SCHEMA_VERSION: u32 = 1;

/// A new content of the file with this name, or `None` to delete it.
pub(crate) type Change = (String, Option<Table>);

/// The name of a file with its macro, or why it cannot be used.
pub(crate) type Entry = (String, Result<Macro, String>);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    id: String,
    name: String,
    steps: Vec<Step>,
}

fn write(id: &str, item: &Macro) -> Result<Table, String> {
    Table::try_from(File {
        schema_version: SCHEMA_VERSION,
        id: id.to_owned(),
        name: item.name.clone(),
        steps: item.steps.clone(),
    })
    .map_err(|error| error.to_string())
}

fn read(id: &str, text: &str) -> Result<Macro, String> {
    let file: File = toml::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| error.message().to_owned())?;
    if file.schema_version != SCHEMA_VERSION || file.id != id {
        return Err("another schema version, or an ID that is not the file name".into());
    }
    let item = Macro {
        name: file.name,
        keys: None,
        steps: file.steps,
    };
    validate(std::slice::from_ref(&item))?;
    Ok(item)
}

/// The macros of the open project, with changes that are not saved yet.
#[derive(Default)]
pub(crate) struct Shared {
    project: Option<PathBuf>,
    /// Content of the files by their name.
    files: BTreeMap<String, String>,
    macros: Vec<Entry>,
    changes: Vec<Change>,
    error: Option<String>,
}

impl Shared {
    /// Follows the files of the open project. Call it every frame.
    pub(crate) fn follow<'a>(
        &mut self,
        project: Option<&LoadedProject>,
        files: impl Iterator<Item = (&'a str, &'a str)>,
    ) {
        let Some(project) = project else {
            *self = Self::default();
            return;
        };
        let place = project.instance.project_file();
        if self.project.as_deref() != Some(place) {
            *self = Self {
                project: Some(place.to_path_buf()),
                ..Self::default()
            };
        }
        let files: BTreeMap<_, _> = files.collect();
        let known = self.files.iter().map(|(id, text)| (&**id, &**text));
        if files.iter().map(|(id, text)| (*id, *text)).eq(known) {
            return;
        }
        self.macros = files
            .iter()
            .map(|(id, text)| ((*id).to_owned(), read(id, text)))
            .collect();
        self.macros.sort_by_cached_key(|(id, item)| {
            item.as_ref().map_or(id, |item| &item.name).to_lowercase()
        });
        self.files = files
            .into_iter()
            .map(|(id, text)| (id.to_owned(), text.to_owned()))
            .collect();
    }

    pub(crate) fn macros(&self) -> &[Entry] {
        &self.macros
    }

    pub(crate) fn get(&self, index: u8) -> Option<&Macro> {
        self.macros.get(usize::from(index))?.1.as_ref().ok()
    }

    /// Why the last change is not in the project.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn file_of(&self, name: &str) -> Option<&str> {
        let same = |item: &Macro| item.name.trim().to_lowercase() == name.trim().to_lowercase();
        let mut macros = self.macros.iter();
        let (id, _) = macros.find(|(_, item)| item.as_ref().is_ok_and(same))?;
        Some(id)
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.file_of(name).is_some()
    }

    /// Puts a copy into the project, in place of the macro with its name.
    pub(crate) fn share(&mut self, item: &Macro) {
        let id = match self.file_of(&item.name) {
            Some(id) => id.to_owned(),
            None => {
                let id = new_name(&item.name, &self.files.keys().cloned().collect());
                if valid_page_name(&id) {
                    id
                } else {
                    format!("macro-{id}")
                }
            }
        };
        match write(&id, item) {
            Ok(table) => self.changes.push((id, Some(table))),
            Err(error) => self.error = Some(error),
        }
    }

    pub(crate) fn delete(&mut self, id: String) {
        self.changes.push((id, None));
    }

    /// Changes of the project to be staged. Report each with
    /// [`Self::accepted`].
    pub(crate) fn take_changes(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.changes)
    }

    pub(crate) fn accepted(&mut self, result: Result<(), String>) {
        self.error = result.err();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str) -> Macro {
        Macro {
            name: name.into(),
            keys: None,
            steps: vec![
                Step::Run("measurement.start".into()),
                Step::WaitMs(3_000),
                Step::Run("recording.start".into()),
            ],
        }
    }

    #[test]
    fn a_shared_macro_is_a_readable_file_without_the_key() {
        let mut mine = item("Kurze Aufzeichnung");
        mine.keys = Some("F7".parse().unwrap());
        let table = write("short", &mine).unwrap();
        let text = toml::to_string(&table).unwrap();
        assert!(!text.contains("F7"), "{text}");
        assert_eq!(read("short", &text).unwrap(), item("Kurze Aufzeichnung"));
        let typed = "schema_version = 1\nid = 'short'\nname = 'Kurze Aufzeichnung'\n\
                     steps = [{ run = 'measurement.start' }, { wait_ms = 3000 }, \
                     { run = 'recording.start' }]";
        assert_eq!(read("short", typed).unwrap(), item("Kurze Aufzeichnung"));
    }

    fn follow(shared: &mut Shared, project: &LoadedProject, files: &BTreeMap<String, String>) {
        let files = files.iter().map(|(id, text)| (id.as_str(), text.as_str()));
        shared.follow(Some(project), files);
    }

    #[test]
    fn sharing_again_replaces_the_macro_and_only_a_deletion_removes_it() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("canexus.toml");
        std::fs::write(&manifest, "schema_version = 1\n[project]\nname = 'Bench'\n").unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let mut files = BTreeMap::new();
        let mut shared = Shared::default();
        let mut accept = |shared: &mut Shared| {
            for (id, table) in shared.take_changes() {
                match table {
                    Some(table) => files.insert(id, toml::to_string(&table).unwrap()),
                    None => files.remove(&id),
                };
            }
            follow(shared, &project, &files);
        };
        accept(&mut shared);
        assert!(shared.macros().is_empty() && !shared.contains("run"));
        shared.share(&item("Run"));
        shared.share(&item("Brake test"));
        accept(&mut shared);
        assert_eq!(shared.get(0), Some(&item("Brake test")));
        assert_eq!(shared.get(1), Some(&item("Run")));
        assert_eq!(shared.get(2), None);

        let mut longer = item("RUN");
        longer.steps.push(Step::WaitMs(5));
        assert!(shared.contains("RUN"));
        shared.share(&longer);
        accept(&mut shared);
        assert_eq!(shared.macros().len(), 2);
        assert_eq!(shared.get(1), Some(&longer));

        let (id, _) = shared.macros()[0].clone();
        assert!(id.starts_with("brake-test-"), "{id}");
        shared.delete(id);
        accept(&mut shared);
        assert_eq!(shared.get(0), Some(&longer));
        shared.follow(None, std::iter::empty());
        assert!(shared.macros().is_empty());
    }

    #[test]
    fn a_file_that_cannot_be_used_says_why() {
        for (text, reason) in [
            (
                "schema_version = 2\nid = 'a'\nname = 'A'\nsteps = [{ wait_ms = 1 }]",
                "schema",
            ),
            (
                "schema_version = 1\nid = 'b'\nname = 'A'\nsteps = [{ wait_ms = 1 }]",
                "ID",
            ),
            (
                "schema_version = 1\nid = 'a'\nname = 'A'\nsteps = []",
                "steps",
            ),
            (
                "schema_version = 1\nid = 'a'\nname = 'A'\nkeys = 'F7'\nsteps = []",
                "keys",
            ),
            (
                "schema_version = 1\nid = 'a'\nname = 'A'\nsteps = [{ shell = 'x' }]",
                "shell",
            ),
        ] {
            let error = read("a", text).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }
}
