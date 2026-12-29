//! Favorite and recently used signals of a project (REQ-SIG-004/012). They
//! belong to the user: a file in the state directory of the user keeps them,
//! never the project.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread::JoinHandle,
};

use canexus_project::LoadedProject;
use serde::{Deserialize, Serialize};

use crate::{
    channel_names::ChannelNames,
    plot::SignalBinding,
    project_record::{self, invalid, Kind},
};

const FILE: Kind = Kind {
    name: "signals",
    max_bytes: 1024 * 1024,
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

impl Lists {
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

/// File of a project and the names of its channels.
#[derive(Clone)]
struct Place {
    project: PathBuf,
    channels: ChannelNames,
}

impl Place {
    fn is_of(&self, project: &LoadedProject) -> bool {
        self.project == project.instance.project_file() && self.channels.are_of(project)
    }

    fn load(&self, directory: &Path) -> io::Result<Lists> {
        let found = self
            .channels
            .scope(|| project_record::load::<Lists>(directory, &self.project, &FILE))?
            .unwrap_or_default();
        found
            .valid()
            .then_some(found)
            .ok_or_else(|| invalid("invalid signal in the file"))
    }

    /// Applies the change to what the file has now, so a second window of the
    /// application does not lose its own.
    fn change(&self, directory: &Path, change: &Change) -> io::Result<()> {
        let mut lists = self.load(directory)?;
        lists.apply(change);
        self.channels
            .scope(|| project_record::save(directory, &self.project, &FILE, &lists))
    }
}

enum Job {
    Load(u64, Place),
    Change(u64, Place, Change),
}

/// Answer to a job of a project: its lists, or that nothing went wrong.
type Answer = (u64, Result<Option<Lists>, String>);

/// Reads and writes the files in the order of the changes.
struct Worker {
    jobs: Option<mpsc::Sender<Job>>,
    answers: mpsc::Receiver<Answer>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(directory: PathBuf) -> io::Result<Self> {
        let (jobs, todo) = mpsc::channel();
        let (reply, answers) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("signal-favorites".into())
            .spawn(move || {
                for job in todo {
                    let answer = match job {
                        Job::Load(id, place) => (id, place.load(&directory).map(Some)),
                        Job::Change(id, place, change) => {
                            (id, place.change(&directory, &change).map(|()| None))
                        }
                    };
                    let answer = (answer.0, answer.1.map_err(|error| error.to_string()));
                    if reply.send(answer).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            answers,
            thread: Some(thread),
        })
    }

    fn send(&self, job: Job) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(job);
        }
    }
}

impl Drop for Worker {
    /// Writes what is left before the application ends.
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The lists of the open project.
#[derive(Default)]
pub(crate) struct Favorites {
    worker: Option<Worker>,
    place: Option<Place>,
    /// Counts the opened projects; answers for earlier ones are dropped.
    id: u64,
    /// `None` until the file was read, or if it cannot be.
    lists: Option<Lists>,
    /// The favorites again, for quick lookups by every row of a list.
    known: HashSet<SignalBinding>,
    /// Changes with the favorites.
    revision: u64,
    error: Option<String>,
}

impl Favorites {
    /// Starts to keep the lists in `directory`. Without it there are none.
    pub(crate) fn keep_in(&mut self, directory: PathBuf) {
        match Worker::start(directory) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => self.error = Some(error.to_string()),
        }
        self.place = None;
    }

    /// Follows the open project. Call it every frame.
    pub(crate) fn follow(&mut self, project: Option<&LoadedProject>) {
        let Some(worker) = &self.worker else { return };
        let mut changed = false;
        while let Ok((id, answer)) = worker.answers.try_recv() {
            if id != self.id {
                continue;
            }
            match answer {
                Ok(Some(lists)) => {
                    self.lists = Some(lists);
                    changed = true;
                }
                Ok(None) => {}
                Err(error) => self.error = Some(error),
            }
        }
        let same = match (&self.place, project) {
            (Some(place), Some(project)) => place.is_of(project),
            (None, None) => true,
            _ => false,
        };
        if same {
            if changed {
                self.index();
            }
            return;
        }
        self.id += 1;
        self.lists = None;
        self.error = None;
        self.place = project.map(|project| Place {
            project: project.instance.project_file().to_owned(),
            channels: ChannelNames::of(project),
        });
        if let Some(place) = &self.place {
            worker.send(Job::Load(self.id, place.clone()));
        }
        self.index();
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
        self.lists.is_some()
    }

    /// Why the lists cannot be read or saved.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn favorites(&self) -> &[SignalBinding] {
        self.lists.as_ref().map_or(&[], |lists| &lists.favorites)
    }

    /// Signals used last, without the favorites.
    pub(crate) fn recent(&self) -> impl Iterator<Item = &SignalBinding> {
        let recent = self.lists.iter().flat_map(|lists| &lists.recent);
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
            self.error = Some(format!("At most {MAX_FAVORITES} favorites are possible"));
            return;
        }
        self.change(Change::Favorite(binding.clone(), add));
    }

    /// Notes signals that were added to a display, a formula or a trigger.
    pub(crate) fn used(&mut self, bindings: &[SignalBinding]) {
        let known = self.lists.as_ref().map_or(&[][..], |lists| &lists.recent);
        if !bindings.is_empty() && !known.starts_with(bindings) {
            let bindings = bindings.iter().take(MAX_RECENT).cloned().collect();
            self.change(Change::Used(bindings));
        }
    }

    fn change(&mut self, change: Change) {
        let (Some(worker), Some(place), Some(lists)) = (&self.worker, &self.place, &mut self.lists)
        else {
            return;
        };
        lists.apply(&change);
        self.error = None;
        worker.send(Job::Change(self.id, place.clone(), change));
        self.index();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plot::ComputedBinding;
    use std::{fs, time::Duration};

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
