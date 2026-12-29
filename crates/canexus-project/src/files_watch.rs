//! Observes the page and object files of an open project (REQ-GIT-006).
//!
//! The files of the resources (DBC, ELF, scripts) have [`crate::ResourceWatch`]
//! and the root manifest has [`crate::ManifestWatch`]. This watch covers the
//! files that discovery finds: pages, widgets, their objects, the shared
//! objects of the project, and DBC files that are new in its folders.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::discovery::{Discovery, Kind};
use crate::objects::Catalog;
use crate::page_storage::{directory, PageStore};
use crate::{
    dbc_folder, FileRevision, LoadError, LoadedProject, ProjectInstance, ResourceKind,
    WorkspaceEdit,
};

/// Most directory entries that one look at the folders inspects.
const MAX_ENTRIES: usize = 16_384;
/// A page folder holds `<widget>/<collection>/<object>.toml`.
const PAGE_DEPTH: usize = 3;

/// How a file differs from the state that is open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectFileState {
    /// The file is not part of the open project.
    Added,
    /// The file has another content.
    Changed,
    /// The file does not exist any more.
    Removed,
}

/// One file of the project that was changed outside of this session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectFileChange {
    /// Path relative to the project folder, with `/`.
    pub path: String,
    /// What happened to the file.
    pub state: ProjectFileState,
}

/// Every file path below the discovered folders with its metadata.
type Listing = BTreeMap<PathBuf, FileRevision>;

/// Read-only comparison of the discovered files with the open project.
///
/// The comparison uses the file contents, so that a file written by this
/// session, or one that a tool wrote back unchanged, is no change. Contents are
/// read again only after the metadata of a file changed.
///
/// Construction does no I/O. Call [`Self::scan`] on a worker.
#[derive(Debug)]
pub struct ProjectFilesWatch {
    project: PathBuf,
    discovery: Discovery,
    dbcs: Vec<String>,
    files: BTreeMap<String, String>,
    seen: Mutex<Option<(Listing, Vec<ProjectFileChange>)>>,
}

impl ProjectFilesWatch {
    /// Takes the open project and the pages of its edit session as baseline.
    #[must_use]
    pub fn new(project: &LoadedProject, editor: &WorkspaceEdit) -> Self {
        Self {
            project: project.instance.project_file().to_path_buf(),
            discovery: project.definition.discovery.clone(),
            dbcs: project
                .resources
                .iter()
                .filter(|resource| resource.kind == ResourceKind::Dbc)
                .map(|resource| resource.expression.clone())
                .collect(),
            files: texts(editor.pages(), &project.objects),
            seen: Mutex::new(None),
        }
    }

    /// The files that differ from the open project, by path.
    ///
    /// An error names a file or folder that cannot be read, for example one
    /// with conflict markers of a merge. This performs filesystem I/O.
    pub fn scan(&self) -> Result<Vec<ProjectFileChange>, LoadError> {
        let listing = self.listing()?;
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changes = match &*seen {
            Some((known, changes)) if *known == listing => changes.clone(),
            _ => {
                let changes = self.compare()?;
                *seen = Some((listing, changes.clone()));
                changes
            }
        };
        drop(seen);
        changes.extend(self.new_dbcs()?);
        Ok(changes)
    }

    fn compare(&self) -> Result<Vec<ProjectFileChange>, LoadError> {
        let pages = PageStore::scan(&self.project, self.discovery.roots(Kind::Pages))?;
        let objects = Catalog::scan(&self.project, &self.discovery)?;
        let disk = texts(&pages, &objects);
        let mut changes: Vec<_> = disk
            .iter()
            .filter_map(|(path, text)| {
                let state = match self.files.get(path) {
                    None => ProjectFileState::Added,
                    Some(open) if open != text => ProjectFileState::Changed,
                    Some(_) => return None,
                };
                Some(ProjectFileChange {
                    path: path.clone(),
                    state,
                })
            })
            .chain(
                self.files
                    .keys()
                    .filter(|path| !disk.contains_key(*path))
                    .map(|path| ProjectFileChange {
                        path: path.clone(),
                        state: ProjectFileState::Removed,
                    }),
            )
            .collect();
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(changes)
    }

    fn new_dbcs(&self) -> Result<Vec<ProjectFileChange>, LoadError> {
        let instance = ProjectInstance::new(&self.project)?;
        let mut found = self.dbcs.clone();
        // A folder that cannot be read is a problem of the project, not a change.
        dbc_folder::extend(&instance, &mut found);
        Ok(found
            .drain(self.dbcs.len()..)
            .map(|path| ProjectFileChange {
                path,
                state: ProjectFileState::Added,
            })
            .collect())
    }

    fn listing(&self) -> Result<Listing, LoadError> {
        let mut listing = Listing::new();
        let mut room = MAX_ENTRIES;
        for kind in Kind::ALL {
            let depth = if kind == Kind::Pages { PAGE_DEPTH } else { 0 };
            for root in self.discovery.roots(kind) {
                if let Some(dir) = directory(&self.project, &root, false)? {
                    list(&dir, depth, &mut room, &mut listing)?;
                }
            }
        }
        Ok(listing)
    }
}

/// The TOML files in `dir` and in up to `depth` levels of folders below it.
/// Links are listed but not followed.
fn list(
    dir: &Path,
    depth: usize,
    room: &mut usize,
    listing: &mut Listing,
) -> Result<(), LoadError> {
    let failed = |path: &Path, error: std::io::Error| LoadError::Io {
        kind: error.kind(),
        message: format!("{}: {error}", path.display()),
    };
    for entry in fs::read_dir(dir).map_err(|error| failed(dir, error))? {
        *room = room.checked_sub(1).ok_or_else(|| LoadError::Schema {
            key_path: dir.display().to_string(),
            message: format!("more than {MAX_ENTRIES} entries in the project folders"),
        })?;
        let path = entry.map_err(|error| failed(dir, error))?.path();
        // Removed between both calls: the next look sees the final state.
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && !crate::input::is_link(&metadata) {
            if depth > 0 {
                list(&path, depth - 1, room, listing)?;
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension == "toml")
        {
            let revision =
                FileRevision::from_metadata(&metadata).map_err(|error| failed(&path, error))?;
            listing.insert(path, revision);
        }
    }
    Ok(())
}

fn texts(pages: &PageStore, objects: &Catalog) -> BTreeMap<String, String> {
    pages
        .texts()
        .map(|(path, text)| (path, text.to_owned()))
        .chain(
            objects
                .files()
                .iter()
                .map(|(id, file)| (format!("{}/{}.toml", file.root, id.1), file.text.clone())),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WorkspaceDefinition, WorkspacePage};

    const ECU: &str = "schema_version = 1\nid = \"left\"\n";
    const PAGE: &str = "schema_version = 1\nname = \"From git\"\n";

    fn project(dir: &Path) -> PathBuf {
        let path = dir.join("canexus.toml");
        fs::write(&path, "schema_version = 1\n[project]\nname = 'Test'\n").unwrap();
        fs::create_dir_all(dir.join("canexus/ecus")).unwrap();
        fs::write(dir.join("canexus/ecus/left.toml"), ECU).unwrap();
        path
    }

    fn open(path: &Path) -> (LoadedProject, WorkspaceEdit, ProjectFilesWatch) {
        let (project, editor) = WorkspaceEdit::open_project(path).unwrap();
        let watch = ProjectFilesWatch::new(&project, &editor);
        assert_eq!(watch.scan().unwrap(), []);
        (project, editor, watch)
    }

    fn found(watch: &ProjectFilesWatch) -> Vec<(String, ProjectFileState)> {
        watch
            .scan()
            .unwrap()
            .into_iter()
            .map(|change| (change.path, change.state))
            .collect()
    }

    fn page(name: &str) -> WorkspaceDefinition {
        WorkspaceDefinition::new(
            "main".into(),
            vec![WorkspacePage {
                id: "main".into(),
                name: name.into(),
                floating: false,
                root: None,
                widgets: Vec::new(),
                nodes: Vec::new(),
                floating_groups: Vec::new(),
                minimized: Vec::new(),
                anchors: Vec::new(),
            }],
        )
        .unwrap()
    }

    #[test]
    fn changes_from_outside_are_listed_until_they_are_undone() {
        let dir = tempfile::tempdir().unwrap();
        let (_, _, watch) = open(&project(dir.path()));
        let at = |path: &str| dir.path().join(path);

        fs::create_dir_all(at("canexus/pages/new")).unwrap();
        fs::write(at("canexus/pages/new/page.toml"), PAGE).unwrap();
        fs::write(at("canexus/ecus/left.toml"), format!("{ECU}# colleague\n")).unwrap();
        fs::create_dir_all(at("canexus/dbc")).unwrap();
        fs::write(at("canexus/dbc/new.dbc"), "VERSION \"\"\n").unwrap();
        assert_eq!(
            found(&watch),
            [
                ("canexus/ecus/left.toml".into(), ProjectFileState::Changed),
                (
                    "canexus/pages/new/page.toml".into(),
                    ProjectFileState::Added
                ),
                ("canexus/dbc/new.dbc".into(), ProjectFileState::Added),
            ]
        );

        fs::remove_file(at("canexus/ecus/left.toml")).unwrap();
        fs::remove_dir_all(at("canexus/pages/new")).unwrap();
        fs::remove_file(at("canexus/dbc/new.dbc")).unwrap();
        assert_eq!(
            found(&watch),
            [("canexus/ecus/left.toml".into(), ProjectFileState::Removed)]
        );

        // The same content again is no change, whatever its time says.
        fs::write(at("canexus/ecus/left.toml"), ECU).unwrap();
        assert_eq!(found(&watch), []);
    }

    #[test]
    fn a_save_of_this_session_is_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let (project, mut editor, old) = open(&path);
        editor.save(Some(&page("Mine"))).unwrap();
        assert_eq!(old.scan().unwrap().len(), 1, "the baseline is still old");
        let new = ProjectFilesWatch::new(&project, &editor);
        assert_eq!(new.scan().unwrap(), []);
        // Both ways of opening a project take the same files.
        open(&path);
    }

    #[test]
    fn an_unreadable_file_is_an_error_until_it_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let (_, _, watch) = open(&project(dir.path()));
        let file = dir.path().join("canexus/ecus/left.toml");
        fs::write(&file, [0xff, 0xfe]).unwrap();
        let error = watch.scan().unwrap_err().to_string();
        assert!(error.contains("left.toml"), "{error}");
        assert!(watch.scan().is_err(), "an error is not kept as the result");
        fs::write(&file, ECU).unwrap();
        assert_eq!(watch.scan().unwrap(), []);
    }

    #[test]
    fn files_that_no_page_uses_are_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        fs::create_dir_all(dir.path().join("canexus/pages")).unwrap();
        fs::write(dir.path().join("canexus/pages/stray.toml"), PAGE).unwrap();
        let (_, _, watch) = open(&path);
        fs::write(dir.path().join("canexus/pages/other.toml"), PAGE).unwrap();
        fs::write(dir.path().join("canexus/ecus/README.md"), "text").unwrap();
        assert_eq!(watch.scan().unwrap(), []);
    }

    #[test]
    fn the_number_of_inspected_entries_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.toml", "b.toml", "c.txt"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let mut listing = Listing::new();
        assert!(list(dir.path(), 0, &mut 2, &mut listing).is_err());
        listing.clear();
        list(dir.path(), 0, &mut 3, &mut listing).unwrap();
        assert_eq!(listing.len(), 2);
    }
}
