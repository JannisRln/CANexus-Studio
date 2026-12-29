//! Favorite variables of the Symbol Explorer. They belong to the user: a file
//! in the state directory of the user keeps them for each project, by name, so
//! that they stay with a new build of the firmware.

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use canexus_project::LoadedProject;
use serde::{Deserialize, Serialize};

use crate::project_record::{Kept, Kind, Store};

const MAX_FAVORITES: usize = 1000;
const MAX_NAME_BYTES: usize = 4096;

/// Names of the variables as the Symbol Explorer shows them.
pub(crate) type Names = Arc<BTreeSet<String>>;

#[derive(Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    variables: BTreeSet<String>,
}

struct Change {
    name: String,
    add: bool,
}

impl Kept for Saved {
    type Change = Change;
    const KIND: Kind = Kind {
        name: "symbols",
        max_bytes: 8 * 1024 * 1024,
    };

    fn valid(&self) -> bool {
        self.variables.len() <= MAX_FAVORITES
            && self.variables.iter().all(|n| n.len() <= MAX_NAME_BYTES)
    }

    fn apply(&mut self, change: &Change) {
        let variables = &mut self.variables;
        if !change.add {
            variables.remove(&change.name);
        } else if variables.len() < MAX_FAVORITES && change.name.len() <= MAX_NAME_BYTES {
            variables.insert(change.name.clone());
        }
    }
}

/// The favorites of the open project, shared by all its widgets.
#[derive(Default)]
pub(crate) struct SymbolFavorites {
    saved: Store<Saved>,
    /// The same names for the widgets and their searches.
    names: Option<Names>,
}

impl SymbolFavorites {
    /// Starts to keep the favorites in `directory`. Without it there are none.
    pub(crate) fn keep_in(&mut self, directory: PathBuf) {
        self.saved.keep_in(directory);
    }

    /// Follows the open project. Call it every frame.
    pub(crate) fn follow(&mut self, project: Option<&LoadedProject>) {
        if self.saved.follow(project) {
            self.share();
        }
    }

    fn share(&mut self) {
        let saved = self.saved.get();
        self.names = saved.map(|saved| Arc::new(saved.variables.clone()));
    }

    /// `None` while they cannot be changed.
    pub(crate) fn names(&self) -> Option<&Names> {
        self.names.as_ref()
    }

    /// Why they cannot be read or saved.
    pub(crate) fn error(&self) -> Option<&str> {
        self.saved.error()
    }

    /// Adds the variable, or takes it out.
    pub(crate) fn toggle(&mut self, name: String) {
        let add = !self.names().is_some_and(|names| names.contains(&name));
        if self.saved.change(Change { name, add }) {
            self.share();
        }
    }

    /// Whether another one is possible.
    pub(crate) fn full(&self) -> bool {
        self.names().is_some_and(|n| n.len() >= MAX_FAVORITES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};

    fn open(directory: PathBuf, project: &LoadedProject) -> SymbolFavorites {
        let mut favorites = SymbolFavorites::default();
        favorites.keep_in(directory);
        for _ in 0..500 {
            favorites.follow(Some(project));
            if favorites.names().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(favorites.error(), None);
        favorites
    }

    #[test]
    fn favorites_are_kept_by_name() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        let file = root.path().join("a/canexus.toml");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "schema_version = 1\n[project]\nname = \"P\"\n").unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut favorites = open(local.clone(), &project);
        for name in ["wheels[*].speed", "gone", "gone"] {
            favorites.toggle(name.into());
        }
        drop(favorites);
        let favorites = open(local, &project);
        let names: Vec<_> = favorites.names().unwrap().iter().collect();
        assert_eq!(names, ["wheels[*].speed"]);
    }

    #[test]
    fn the_number_is_bounded() {
        let mut saved = Saved::default();
        for index in 0..MAX_FAVORITES + 5 {
            saved.apply(&Change {
                name: format!("v{index}"),
                add: true,
            });
        }
        assert_eq!(saved.variables.len(), MAX_FAVORITES);
        assert!(saved.valid());
    }
}
