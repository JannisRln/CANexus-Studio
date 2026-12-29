//! Favorite and recently used signals of a project (REQ-SIG-004/012). They
//! belong to the user: a file in the state directory of the user keeps them,
//! never the project.

use std::{collections::HashSet, path::PathBuf};

use canexus_project::LoadedProject;
use serde::{Deserialize, Serialize};

use crate::{
    plot::SignalBinding,
    project_record::{Kept, Kind, Store},
};

const MAX_FAVORITES: usize = 500;
const MAX_RECENT: usize = 20;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Lists {
    /// In the order in which they were added.
    favorites: Vec<SignalBinding>,
    /// Last used first.
    recent: Vec<SignalBinding>,
}

impl Kept for Lists {
    type Change = Change;
    const KIND: Kind = Kind {
        name: "signals",
        max_bytes: 1024 * 1024,
    };

    fn valid(&self) -> bool {
        self.favorites.len() <= MAX_FAVORITES
            && self.recent.len() <= MAX_RECENT
            && self
                .favorites
                .iter()
                .chain(&self.recent)
                .all(SignalBinding::valid)
    }

    fn apply(&mut self, change: &Change) {
        match change {
            Change::Favorite(binding, true) => {
                if self.favorites.len() < MAX_FAVORITES && !self.favorites.contains(binding) {
                    self.favorites.push(binding.clone());
                }
            }
            Change::Favorite(binding, false) => self.favorites.retain(|known| known != binding),
            Change::Used(bindings) => {
                self.recent.retain(|known| !bindings.contains(known));
                self.recent.splice(0..0, bindings.iter().cloned());
                self.recent.truncate(MAX_RECENT);
            }
        }
    }
}

#[derive(Clone, Debug)]
enum Change {
    Favorite(SignalBinding, bool),
    Used(Vec<SignalBinding>),
}

/// The lists of the open project.
#[derive(Default)]
pub(crate) struct Favorites {
    lists: Store<Lists>,
    /// The favorites again, for quick lookups by every row of a list.
    known: HashSet<SignalBinding>,
    /// Changes with the favorites.
    revision: u64,
    /// Why the last change was not possible.
    refused: Option<String>,
}

impl Favorites {
    /// Starts to keep the lists in `directory`. Without it there are none.
    pub(crate) fn keep_in(&mut self, directory: PathBuf) {
        self.lists.keep_in(directory);
    }

    /// Follows the open project. Call it every frame.
    pub(crate) fn follow(&mut self, project: Option<&LoadedProject>) {
        if self.lists.follow(project) {
            self.refused = None;
            self.index();
        }
    }

    fn index(&mut self) {
        self.known = self.favorites().iter().cloned().collect();
        self.revision += 1;
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether signals can be added now.
    pub(crate) fn ready(&self) -> bool {
        self.lists.get().is_some()
    }

    /// Why the lists cannot be read or saved.
    pub(crate) fn error(&self) -> Option<&str> {
        self.refused.as_deref().or_else(|| self.lists.error())
    }

    pub(crate) fn favorites(&self) -> &[SignalBinding] {
        self.lists.get().map_or(&[], |lists| &lists.favorites)
    }

    /// Signals used last, without the favorites.
    pub(crate) fn recent(&self) -> impl Iterator<Item = &SignalBinding> {
        let recent = self.lists.get().into_iter().flat_map(|lists| &lists.recent);
        recent.filter(|binding| !self.contains(binding))
    }

    pub(crate) fn contains(&self, binding: &SignalBinding) -> bool {
        self.known.contains(binding)
    }

    /// Whether the signal is a favorite, `None` while nothing can be added.
    pub(crate) fn state(&self, binding: &SignalBinding) -> Option<bool> {
        self.ready().then(|| self.contains(binding))
    }

    /// Adds the signal to the favorites, or takes it out.
    pub(crate) fn toggle(&mut self, binding: &SignalBinding) {
        let add = !self.contains(binding);
        if add && self.favorites().len() >= MAX_FAVORITES {
            self.refused = Some(format!("At most {MAX_FAVORITES} favorites are possible"));
            return;
        }
        self.change(Change::Favorite(binding.clone(), add));
    }

    /// Notes signals that were added to a display, a formula or a trigger.
    pub(crate) fn used(&mut self, bindings: &[SignalBinding]) {
        let known = self.lists.get().map_or(&[][..], |lists| &lists.recent);
        if !bindings.is_empty() && !known.starts_with(bindings) {
            let bindings = bindings.iter().take(MAX_RECENT).cloned().collect();
            self.change(Change::Used(bindings));
        }
    }

    fn change(&mut self, change: Change) {
        if self.lists.change(change) {
            self.refused = None;
            self.index();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plot::ComputedBinding;
    use std::{fs, path::Path, time::Duration};

    fn signal(name: &str) -> SignalBinding {
        SignalBinding::Computed(ComputedBinding {
            computed: name.into(),
        })
    }

    fn project(directory: &Path) -> LoadedProject {
        fs::create_dir_all(directory).unwrap();
        let file = directory.join("canexus.toml");
        fs::write(&file, "schema_version = 1\n[project]\nname = \"P\"\n").unwrap();
        canexus_project::load(&file).unwrap()
    }

    fn open(directory: &Path, project: &LoadedProject) -> Favorites {
        let mut favorites = Favorites::default();
        favorites.keep_in(directory.to_owned());
        for _ in 0..500 {
            favorites.follow(Some(project));
            if favorites.ready() || favorites.error().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        favorites
    }

    #[test]
    fn each_project_keeps_its_favorites_outside_of_its_folder() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        let (a, b) = (
            project(&root.path().join("a")),
            project(&root.path().join("b")),
        );
        let mut first = open(&local, &a);
        first.toggle(&signal("speed"));
        first.toggle(&signal("power"));
        first.toggle(&signal("speed"));
        first.used(&[signal("power"), signal("torque")]);
        drop(first);

        let mut again = open(&local, &a);
        assert_eq!(again.favorites(), [signal("power")]);
        let recent: Vec<_> = again.recent().cloned().collect();
        assert_eq!(recent, [signal("torque")], "without the favorites");
        assert!(open(&local, &b).favorites().is_empty());
        assert_eq!(fs::read_dir(root.path().join("a")).unwrap().count(), 1);

        again.follow(None);
        assert!(!again.ready(), "a closed project has no favorites");
        again.toggle(&signal("speed"));
        assert!(again.favorites().is_empty());
    }

    #[test]
    fn two_windows_keep_the_favorites_of_each_other() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        let project = project(&root.path().join("a"));
        let (mut a, mut b) = (open(&local, &project), open(&local, &project));
        a.toggle(&signal("one"));
        drop(a);
        b.toggle(&signal("two"));
        drop(b);
        let both = open(&local, &project);
        assert_eq!(both.favorites(), [signal("one"), signal("two")]);
    }

    #[test]
    fn an_unreadable_file_is_reported_and_kept() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        let project = project(&root.path().join("a"));
        let mut favorites = open(&local, &project);
        favorites.toggle(&signal("one"));
        drop(favorites);
        let file = fs::read_dir(&local).unwrap().next().unwrap().unwrap();
        fs::write(file.path(), "{}").unwrap();
        let mut favorites = open(&local, &project);
        assert!(favorites.error().is_some());
        favorites.toggle(&signal("two"));
        drop(favorites);
        assert_eq!(fs::read_to_string(file.path()).unwrap(), "{}");
    }

    #[test]
    fn recent_signals_are_bounded_with_the_last_one_first() {
        let mut lists = Lists::default();
        for index in 0..30 {
            lists.apply(&Change::Used(vec![signal(&format!("s{index}"))]));
        }
        lists.apply(&Change::Used(vec![signal("s15")]));
        assert_eq!(lists.recent.len(), MAX_RECENT);
        assert_eq!(lists.recent[..2], [signal("s15"), signal("s29")]);
    }
}
