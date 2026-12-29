//! Small files with the settings of this user for one project, such as the
//! scripts that are switched off or the favorite signals. They are kept in the
//! state directory of the user, never in the project.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    thread::JoinHandle,
};

use canexus_project::{LoadedProject, ProjectKey};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::channel_names::ChannelNames;

/// One kind of file.
pub(crate) struct Kind {
    /// Part of the file name.
    pub(crate) name: &'static str,
    pub(crate) max_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<T> {
    schema_version: u32,
    project: String,
    preferences: T,
}

pub(crate) fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn location(dir: &Path, project: &Path, kind: &Kind) -> io::Result<(PathBuf, String)> {
    if !dir.is_absolute() || !project.is_absolute() {
        return Err(invalid("local preference paths must be absolute"));
    }
    let root = fs::canonicalize(
        project
            .parent()
            .ok_or_else(|| invalid("missing project root"))?,
    )?;
    let mut existing = dir;
    loop {
        match fs::symlink_metadata(existing) {
            Ok(metadata) => {
                if linked(&metadata) || !metadata.is_dir() {
                    return Err(invalid("invalid local preference directory"));
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                existing = existing
                    .parent()
                    .ok_or_else(|| invalid("invalid local directory"))?;
            }
            Err(error) => return Err(error),
        }
    }
    if fs::canonicalize(existing)?.starts_with(&root) {
        return Err(invalid("local preferences must be outside the ECU project"));
    }
    let key = ProjectKey::from_project_file(project)
        .map_err(|error| invalid(&format!("project identity: {error:?}")))?;
    let mut hash = 0xcbf29ce484222325u64;
    for byte in key.as_str().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok((
        dir.join(format!("{hash:016x}.{}.json", kind.name)),
        key.as_str().into(),
    ))
}

pub(crate) fn load<T: DeserializeOwned>(
    dir: &Path,
    project: &Path,
    kind: &Kind,
) -> io::Result<Option<T>> {
    let (path, key) = location(dir, project, kind)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if linked(&metadata) || !metadata.is_file() || metadata.len() > kind.max_bytes {
        return Err(invalid("invalid local preference file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)?
        .take(kind.max_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > kind.max_bytes {
        return Err(invalid("local preferences exceed byte limit"));
    }
    let record: Record<T> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.schema_version != 1 || record.project != key {
        return Err(invalid("foreign or incompatible local preferences"));
    }
    Ok(Some(record.preferences))
}

/// Replaces the file unless its content is `value` already.
pub(crate) fn save<T>(dir: &Path, project: &Path, kind: &Kind, value: &T) -> io::Result<()>
where
    T: Serialize + DeserializeOwned + PartialEq,
{
    let (path, key) = location(dir, project, kind)?;
    let previous = load(dir, project, kind)?;
    if previous.as_ref() == Some(value) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&Record {
        schema_version: 1,
        project: key,
        preferences: value,
    })
    .map_err(io::Error::other)?;
    if bytes.len() as u64 > kind.max_bytes {
        return Err(invalid("local preferences exceed byte limit"));
    }
    fs::create_dir_all(dir)?;
    location(dir, project, kind)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    // Refuse to overwrite a file changed since the first read.
    if load(dir, project, kind)? != previous {
        return Err(invalid("local preferences changed; reopen the project"));
    }
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

/// Settings that a [`Store`] keeps.
pub(crate) trait Kept:
    Default + DeserializeOwned + PartialEq + Send + Serialize + 'static
{
    type Change: Send + 'static;
    const KIND: Kind;

    /// Whether the content of a file can be used.
    fn valid(&self) -> bool;

    fn apply(&mut self, change: &Self::Change);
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

    fn load<T: Kept>(&self, directory: &Path) -> io::Result<T> {
        let found = self
            .channels
            .scope(|| load::<T>(directory, &self.project, &T::KIND))?
            .unwrap_or_default();
        found
            .valid()
            .then_some(found)
            .ok_or_else(|| invalid(&format!("invalid entry in the {} file", T::KIND.name)))
    }

    /// Applies the change to what the file has now, so a second window of the
    /// application does not lose its own.
    fn change<T: Kept>(&self, directory: &Path, change: &T::Change) -> io::Result<()> {
        let mut kept: T = self.load(directory)?;
        kept.apply(change);
        self.channels
            .scope(|| save(directory, &self.project, &T::KIND, &kept))
    }
}

enum Job<C> {
    Load(u64, Place),
    Change(u64, Place, C),
}

/// Answer to a job of a project: its settings, or that nothing went wrong.
type Answer<T> = (u64, Result<Option<T>, String>);

/// Reads and writes the files in the order of the changes.
struct Worker<T: Kept> {
    jobs: Option<mpsc::Sender<Job<T::Change>>>,
    answers: mpsc::Receiver<Answer<T>>,
    thread: Option<JoinHandle<()>>,
}

impl<T: Kept> Worker<T> {
    fn start(directory: PathBuf) -> io::Result<Self> {
        let (jobs, todo) = mpsc::channel();
        let (reply, answers) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(format!("keep-{}", T::KIND.name))
            .spawn(move || {
                for job in todo {
                    let (id, answer) = match job {
                        Job::Load(id, place) => (id, place.load(&directory).map(Some)),
                        Job::Change(id, place, change) => {
                            let done = place.change::<T>(&directory, &change);
                            (id, done.map(|()| None))
                        }
                    };
                    let answer = answer.map_err(|error| error.to_string());
                    if reply.send((id, answer)).is_err() {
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

    fn send(&self, job: Job<T::Change>) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(job);
        }
    }
}

impl<T: Kept> Drop for Worker<T> {
    /// Writes what is left before the application ends.
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The settings of the open project. A thread reads and writes the file.
pub(crate) struct Store<T: Kept> {
    worker: Option<Worker<T>>,
    place: Option<Place>,
    /// Counts the opened projects; answers for earlier ones are dropped.
    id: u64,
    /// `None` until the file was read, or if it cannot be.
    kept: Option<T>,
    error: Option<String>,
}

impl<T: Kept> Default for Store<T> {
    fn default() -> Self {
        Self {
            worker: None,
            place: None,
            id: 0,
            kept: None,
            error: None,
        }
    }
}

impl<T: Kept> Store<T> {
    /// Starts to keep the settings in `directory`. Without it there are none.
    pub(crate) fn keep_in(&mut self, directory: PathBuf) {
        match Worker::start(directory) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => self.error = Some(error.to_string()),
        }
        self.place = None;
    }

    /// Follows the open project. Call it every frame. Returns whether there
    /// are other settings now.
    pub(crate) fn follow(&mut self, project: Option<&LoadedProject>) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        let mut changed = false;
        while let Ok((id, answer)) = worker.answers.try_recv() {
            if id != self.id {
                continue;
            }
            match answer {
                Ok(Some(kept)) => {
                    self.kept = Some(kept);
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
            return changed;
        }
        self.id += 1;
        self.kept = None;
        self.error = None;
        self.place = project.map(|project| Place {
            project: project.instance.project_file().to_owned(),
            channels: ChannelNames::of(project),
        });
        if let Some(place) = &self.place {
            worker.send(Job::Load(self.id, place.clone()));
        }
        true
    }

    /// The settings, once they were read.
    pub(crate) fn get(&self) -> Option<&T> {
        self.kept.as_ref()
    }

    /// Why the settings cannot be read or saved.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Applies and saves a change. Returns whether that was possible.
    pub(crate) fn change(&mut self, change: T::Change) -> bool {
        let (Some(worker), Some(place), Some(kept)) = (&self.worker, &self.place, &mut self.kept)
        else {
            return false;
        };
        kept.apply(&change);
        self.error = None;
        worker.send(Job::Change(self.id, place.clone(), change));
        true
    }
}
