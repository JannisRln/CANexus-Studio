//! Explicit project creation and local recent projects.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use serde::{Deserialize, Serialize};

const MAX_RECENT: usize = 12;
const MAX_RECENT_BYTES: u64 = 128 * 1024;
const MAX_PATH_BYTES: usize = 4096;

/// Formats conventional Windows extended paths for display only.
/// Other verbatim namespaces remain visible rather than being misrepresented.
pub(crate) fn display_path(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    if let Some(drive) = path.strip_prefix(r"\\?\") {
        let bytes = drive.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return drive.to_owned();
        }
    }
    path.to_owned()
}

/// An editable display string with the original selected path kept for I/O.
#[derive(Default)]
pub(crate) struct PathInput {
    pub(crate) text: String,
    original: Option<(String, String)>,
}

impl PathInput {
    pub(crate) fn set_path(&mut self, path: &Path) {
        let original = path.display().to_string();
        self.text = display_path(&original);
        self.original = (self.text != original).then(|| (self.text.clone(), original));
    }

    pub(crate) fn value(&self) -> &str {
        match &self.original {
            Some((shown, original)) if *shown == self.text => original,
            _ => &self.text,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.text.clear();
        self.original = None;
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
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

/// Creates only the root manifest. Never overwrites an existing file.
pub(crate) fn create_manifest(directory: &Path, name: &str) -> Result<PathBuf, String> {
    create_manifest_with_channels(directory, name, &[])
}

/// Creates the root manifest with optional initial logical CAN channels.
/// Hardware identity is deliberately not included in portable project files.
pub(crate) fn create_manifest_with_channels(
    directory: &Path,
    name: &str,
    channels: &[String],
) -> Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > canexus_project::MAX_NAME_LEN
        || name.chars().any(char::is_control)
    {
        return Err("Enter a non-empty project name without control characters.".into());
    }
    if directory.as_os_str().is_empty() {
        return Err("Choose a project folder.".into());
    }
    let mut project = toml::Table::new();
    project.insert("name".into(), toml::Value::String(name.into()));
    let mut document = toml::Table::new();
    document.insert(
        "schema_version".into(),
        toml::Value::Integer(i64::from(canexus_project::SCHEMA_VERSION)),
    );
    document.insert("project".into(), toml::Value::Table(project));
    if !channels.is_empty() {
        let mut definitions = toml::Table::new();
        for channel in channels {
            let mut definition = toml::Table::new();
            definition.insert("type".into(), toml::Value::String("can".into()));
            // The same editable default as adding a classic CAN channel.
            // Discovery cannot determine the connected bus's actual bitrate.
            definition.insert("bitrate".into(), toml::Value::Integer(500_000));
            definitions.insert(channel.clone(), toml::Value::Table(definition));
        }
        document.insert("channels".into(), toml::Value::Table(definitions));
    }
    let bytes = toml::to_string(&document).map_err(|error| error.to_string())?;
    let (_, diagnostics) =
        canexus_project::parse_definition(&bytes).map_err(|error| error.to_string())?;
    if let Some(diagnostic) = diagnostics.first() {
        return Err(diagnostic.to_string());
    }
    let create = || -> io::Result<PathBuf> {
        fs::create_dir_all(directory)?;
        let directory = fs::canonicalize(directory)?;
        let manifest = directory.join("canexus.toml");
        match fs::symlink_metadata(&manifest) {
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let pages = directory.join("canexus").join("pages");
        match fs::symlink_metadata(&pages) {
            Ok(metadata) => {
                if linked(&metadata) || !metadata.is_dir() || fs::read_dir(&pages)?.next().is_some()
                {
                    return Err(invalid(
                        "Existing page data found; choose a different folder",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        temp.write_all(bytes.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&manifest)
            .map_err(|error| error.error)?;
        Ok(manifest)
    };
    create().map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            "A canexus.toml already exists in this folder. Open the existing project instead."
                .into()
        } else {
            format!("Cannot create project in {}: {error}", directory.display())
        }
    })
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(crate) struct RecentProject {
    pub(crate) name: String,
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) pinned: bool,
    #[serde(skip)]
    pub(crate) unavailable: bool,
}

#[derive(Deserialize, Serialize)]
struct RecentFile {
    schema_version: u32,
    projects: Vec<RecentProject>,
}

fn read_recent(path: &Path) -> io::Result<Vec<RecentProject>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if linked(&metadata) || !metadata.is_file() || metadata.len() > MAX_RECENT_BYTES {
        return Err(invalid("Invalid recent project file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_RECENT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECENT_BYTES {
        return Err(invalid("Recent project file exceeds its size limit"));
    }
    let record: RecentFile = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.schema_version != 1
        || record.projects.len() > MAX_RECENT
        || record.projects.iter().any(|entry| {
            entry.path.len() > MAX_PATH_BYTES
                || !Path::new(&entry.path).is_absolute()
                || entry.name.len() > canexus_project::MAX_NAME_LEN
        })
    {
        return Err(invalid("Unsupported recent project data"));
    }
    let mut entries = record.projects;
    for entry in &mut entries {
        entry.unavailable = !Path::new(&entry.path).is_file();
    }
    entries.sort_by_key(|entry| !entry.pinned);
    Ok(entries)
}

fn promote(entries: &mut Vec<RecentProject>, mut entry: RecentProject) {
    entry.pinned = entries
        .iter()
        .any(|old| old.path == entry.path && old.pinned);
    entries.retain(|old| old.path != entry.path);
    entries.insert(0, entry);
    entries.sort_by_key(|entry| !entry.pinned);
    entries.truncate(MAX_RECENT);
}

#[derive(Clone, Copy)]
pub(crate) enum RecentEdit {
    Pin(bool),
    Remove,
}

fn edit_recent(entries: &mut Vec<RecentProject>, path: &str, edit: RecentEdit) {
    match edit {
        RecentEdit::Pin(pinned) => {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.path == path) {
                entry.pinned = pinned;
            }
        }
        RecentEdit::Remove => entries.retain(|entry| entry.path != path),
    }
    entries.sort_by_key(|entry| !entry.pinned);
}

fn write_recent(store: &Path, entries: &[RecentProject]) -> io::Result<()> {
    let dir = store
        .parent()
        .ok_or_else(|| invalid("Missing recent store directory"))?;
    let bytes = serde_json::to_vec(&RecentFile {
        schema_version: 1,
        projects: entries.to_vec(),
    })
    .map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_RECENT_BYTES {
        return Err(invalid("Recent project state exceeds its size limit"));
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(store).map_err(|error| error.error)?;
    Ok(())
}

fn edit_recent_store(store: &Path, path: &str, edit: RecentEdit) -> io::Result<Vec<RecentProject>> {
    let mut entries = read_recent(store)?;
    let dir = store
        .parent()
        .ok_or_else(|| invalid("Missing recent store directory"))?;
    let metadata = fs::symlink_metadata(dir)?;
    if linked(&metadata) || !metadata.is_dir() {
        return Err(invalid("Invalid local state directory"));
    }
    let local_dir = fs::canonicalize(dir)?;
    for entry in &entries {
        if let Some(root) = Path::new(&entry.path).parent() {
            if local_dir.starts_with(root)
                || fs::canonicalize(root).is_ok_and(|root| local_dir.starts_with(root))
            {
                return Err(invalid("Recent project state must be outside the project"));
            }
        }
    }
    let before = entries.clone();
    edit_recent(&mut entries, path, edit);
    if before != entries {
        write_recent(store, &entries)?;
    }
    Ok(entries)
}

fn recent_entry(file: &Path, name: &str) -> Result<RecentProject, String> {
    let path = file.to_str().ok_or("Project path is not UTF-8")?;
    if path.len() > MAX_PATH_BYTES || !file.is_absolute() {
        return Err("Project path cannot be stored in recent projects".into());
    }
    Ok(RecentProject {
        name: name.into(),
        path: path.into(),
        pinned: false,
        unavailable: false,
    })
}

/// Stores the successful open in user-local state, never in the ECU checkout.
pub(crate) fn remember(
    store: Option<&Path>,
    file: &Path,
    name: &str,
) -> Result<Vec<RecentProject>, String> {
    let entry = recent_entry(file, name)?;
    let Some(store) = store else {
        return Ok(vec![entry]);
    };
    let save = || -> io::Result<Vec<RecentProject>> {
        let dir = store
            .parent()
            .ok_or_else(|| invalid("Missing recent store directory"))?;
        let project_root = fs::canonicalize(
            file.parent()
                .ok_or_else(|| invalid("Missing project directory"))?,
        )?;
        let mut existing = dir;
        while !existing.exists() {
            existing = existing
                .parent()
                .ok_or_else(|| invalid("Invalid local state path"))?;
        }
        let metadata = fs::symlink_metadata(existing)?;
        if linked(&metadata)
            || !metadata.is_dir()
            || fs::canonicalize(existing)?.starts_with(&project_root)
        {
            return Err(invalid("Recent project state must be outside the project"));
        }
        let mut entries = read_recent(store)?;
        promote(&mut entries, entry);
        fs::create_dir_all(dir)?;
        if fs::canonicalize(dir)?.starts_with(&project_root) {
            return Err(invalid("Recent project state must be outside the project"));
        }
        write_recent(store, &entries)?;
        Ok(entries)
    };
    save().map_err(|error| format!("Recent projects unavailable: {error}"))
}

pub(crate) struct RecentProjects {
    pub(crate) store: Option<PathBuf>,
    pub(crate) entries: Vec<RecentProject>,
    pub(crate) warning: Option<String>,
    job: Option<mpsc::Receiver<io::Result<Vec<RecentProject>>>>,
    editing: bool,
}

impl RecentProjects {
    pub(crate) fn new(store: Option<PathBuf>) -> Self {
        let mut recent = Self {
            store,
            entries: Vec::new(),
            warning: None,
            job: None,
            editing: false,
        };
        if let Some(path) = recent.store.clone() {
            let (sender, receiver) = mpsc::sync_channel(1);
            match thread::Builder::new()
                .name("recent-projects-load".into())
                .spawn(move || {
                    let _ = sender.send(read_recent(&path));
                }) {
                Ok(_) => recent.job = Some(receiver),
                Err(error) => recent.warning = Some(error.to_string()),
            }
        }
        recent
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.job.is_some()
    }

    pub(crate) fn is_editing(&self) -> bool {
        self.editing
    }

    /// Updates user-local history on a worker; never edits a project file.
    pub(crate) fn edit(&mut self, path: String, edit: RecentEdit) {
        if self.job.is_some() {
            return;
        }
        let Some(store) = self.store.clone() else {
            edit_recent(&mut self.entries, &path, edit);
            return;
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        match thread::Builder::new()
            .name("recent-projects-edit".into())
            .spawn(move || {
                let _ = sender.send(edit_recent_store(&store, &path, edit));
            }) {
            Ok(_) => {
                self.job = Some(receiver);
                self.editing = true;
            }
            Err(error) => self.warning = Some(error.to_string()),
        }
    }

    pub(crate) fn poll(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        match job.try_recv() {
            Ok(Ok(entries)) => {
                self.entries = entries;
                self.warning = None;
            }
            Ok(Err(error)) => self.warning = Some(error.to_string()),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.warning = Some("Recent projects worker stopped".into());
            }
        }
        self.job = None;
        self.editing = false;
    }

    pub(crate) fn opened(
        &mut self,
        result: Result<Vec<RecentProject>, String>,
        file: &Path,
        name: &str,
    ) {
        // The successful open contains a newer snapshot than the startup read.
        self.job = None;
        self.editing = false;
        match result {
            Ok(entries) if self.store.is_some() => {
                self.entries = entries;
                self.warning = None;
            }
            result => {
                if let Err(error) = result {
                    self.warning = Some(error);
                }
                if let Ok(entry) = recent_entry(file, name) {
                    promote(&mut self.entries, entry);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_project_is_root_only_and_never_overwrites_existing_manifest() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("ecu");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("firmware.c"), "existing").unwrap();
        let manifest = create_manifest(&directory, "My \"ECU\"").unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        assert_eq!(project.definition.name, "My \"ECU\"");
        assert!(project.definition.workspace.is_none());
        assert!(project.definition.channels.is_empty());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        let before = fs::read(&manifest).unwrap();
        assert!(create_manifest(&directory, "Replacement").is_err());
        assert_eq!(fs::read(&manifest).unwrap(), before);
        assert_eq!(
            fs::read_to_string(directory.join("firmware.c")).unwrap(),
            "existing"
        );
        assert!(create_manifest(&root.path().join("invalid"), " ").is_err());
        assert!(!root.path().join("invalid").exists());
        let orphan = root.path().join("orphan");
        let pages = orphan.join("canexus/pages");
        fs::create_dir_all(&pages).unwrap();
        fs::write(pages.join("old.toml"), "existing").unwrap();
        assert!(create_manifest(&orphan, "Orphan").is_err());
        assert!(!orphan.join("canexus.toml").exists());
    }

    #[test]
    fn recent_projects_are_local_deduplicated_and_bounded() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("ecu");
        let manifest = create_manifest(&directory, "ECU").unwrap();
        let store = root.path().join("state").join("recent.json");
        for index in 0..15 {
            let file = root
                .path()
                .join(format!("ecu-{index}"))
                .join("canexus.toml");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            remember(Some(&store), &file, "Other").unwrap();
        }
        remember(Some(&store), &manifest, "ECU").unwrap();
        remember(Some(&store), &manifest, "Renamed").unwrap();
        let entries = read_recent(&store).unwrap();
        assert_eq!(entries.len(), MAX_RECENT);
        assert_eq!(entries[0].name, "Renamed");
        assert_eq!(entries[0].path, manifest.to_str().unwrap());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        assert!(remember(Some(&directory.join("recent.json")), &manifest, "ECU").is_err());
        fs::write(&store, "bad").unwrap();
        assert!(remember(Some(&store), &manifest, "ECU").is_err());
        assert_eq!(fs::read_to_string(&store).unwrap(), "bad");
    }

    #[test]
    fn pinned_history_survives_reopen_and_removal_does_not_delete_projects() {
        let root = tempfile::tempdir().unwrap();
        let first = create_manifest(&root.path().join("first"), "First").unwrap();
        let second = create_manifest(&root.path().join("second"), "Second").unwrap();
        let store = root.path().join("state/recent.json");
        remember(Some(&store), &first, "First").unwrap();
        remember(Some(&store), &second, "Second").unwrap();
        let first_path = first.to_str().unwrap();
        let entries = edit_recent_store(&store, first_path, RecentEdit::Pin(true)).unwrap();
        assert_eq!(entries[0].path, first_path);
        assert!(entries[0].pinned);
        remember(Some(&store), &second, "Second").unwrap();
        let entries = remember(Some(&store), &first, "Renamed").unwrap();
        assert!(entries[0].pinned);
        assert_eq!(entries[0].name, "Renamed");
        let before = fs::read(&first).unwrap();
        let entries = edit_recent_store(&store, first_path, RecentEdit::Remove).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(fs::read(&first).unwrap(), before);
        fs::remove_file(&second).unwrap();
        assert!(read_recent(&store).unwrap()[0].unavailable);
    }

    #[test]
    fn pinned_history_retains_entries_under_capacity_pressure() {
        let root = tempfile::tempdir().unwrap();
        let pinned = root.path().join("pinned.toml");
        let mut entries = vec![recent_entry(&pinned, "Pinned").unwrap()];
        edit_recent(
            &mut entries,
            pinned.to_str().unwrap(),
            RecentEdit::Pin(true),
        );
        for index in 0..MAX_RECENT + 2 {
            let path = root.path().join(format!("{index}.toml"));
            promote(&mut entries, recent_entry(&path, "Recent").unwrap());
        }
        assert_eq!(entries.len(), MAX_RECENT);
        assert!(entries[0].pinned);
        assert_eq!(entries[0].path, pinned.to_str().unwrap());
        edit_recent(
            &mut entries,
            pinned.to_str().unwrap(),
            RecentEdit::Pin(false),
        );
        assert!(entries.iter().all(|entry| !entry.pinned));
    }

    #[test]
    fn display_paths_preserve_original_identity_until_edited() {
        let drive = r"\\?\C:\Users\Example\Documents";
        let unc = r"\\?\UNC\server\share\project";
        let other = r"\\?\Volume{abc}\project";
        assert_eq!(display_path(drive), r"C:\Users\Example\Documents");
        assert_eq!(display_path(unc), r"\\server\share\project");
        assert_eq!(display_path(other), other);
        assert_eq!(
            display_path("/home/example/project"),
            "/home/example/project"
        );

        let mut input = PathInput::default();
        input.set_path(Path::new(drive));
        assert_eq!(input.text, r"C:\Users\Example\Documents");
        assert_eq!(input.value(), drive);
        input.text.push_str(r"\other");
        assert_eq!(input.value(), r"C:\Users\Example\Documents\other");
        input.clear();
        assert!(input.value().is_empty());
        input.set_path(Path::new(unc));
        assert_eq!(input.value(), unc);
    }
}
