//! Optional folder skeleton created together with a new project.
//!
//! The folders are a convenience only: the root manifest stays the sole
//! mandatory file and a missing folder is never an error when loading.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use canexus_core::plugin_package::valid_project_folder;

use crate::discovery::Kind;

/// Parent of every created folder, relative to the root manifest.
pub const PROJECT_FOLDER_ROOT: &str = "canexus";

/// Standard folders for resources without typed discovery.
const RESOURCE_FOLDERS: [&str; 3] = ["dbc", "scripts", "tests"];

/// Names of all standard folders below [`PROJECT_FOLDER_ROOT`].
pub fn standard_folders() -> impl Iterator<Item = &'static str> {
    Kind::ALL.into_iter().map(Kind::key).chain(RESOURCE_FOLDERS)
}

/// A folder that could not be created; the others are still attempted.
#[derive(Debug)]
pub struct ProjectFolderError {
    /// Folder relative to the project directory, with `/` separators.
    pub folder: String,
    pub error: io::Error,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Creates one directory level. An existing real directory is kept as it is;
/// links, reparse points and files are refused so nothing outside the project
/// is touched.
fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let linked = metadata.file_type().is_symlink();
    if linked {
        Err(invalid("a link exists at this path"))
    } else if !metadata.is_dir() {
        Err(invalid("a file exists at this path"))
    } else {
        Ok(())
    }
}

/// Creates the standard folders and the `additional` names (registered by
/// plugins) below `canexus/`. Names are single portable path segments; the
/// same name may be registered repeatedly. Existing content is never changed.
/// Returns the folders that could not be created.
pub fn create_project_folders<'a>(
    project_directory: &Path,
    additional: impl IntoIterator<Item = &'a str>,
) -> Vec<ProjectFolderError> {
    let root: PathBuf = project_directory.join(PROJECT_FOLDER_ROOT);
    if let Err(error) = ensure_directory(&root) {
        return vec![ProjectFolderError {
            folder: PROJECT_FOLDER_ROOT.into(),
            error,
        }];
    }
    let mut names: BTreeSet<&str> = additional.into_iter().collect();
    for name in standard_folders() {
        names.insert(name);
    }
    names
        .into_iter()
        .filter_map(|name| {
            let result = if valid_project_folder(name) {
                ensure_directory(&root.join(name))
            } else {
                Err(invalid("not a portable folder name"))
            };
            result.err().map(|error| ProjectFolderError {
                folder: format!("{PROJECT_FOLDER_ROOT}/{name}"),
                error,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_standard_and_plugin_folders_and_keeps_existing_content() {
        let dir = tempfile::tempdir().unwrap();
        let dbc = dir.path().join("canexus/dbc");
        fs::create_dir_all(&dbc).unwrap();
        fs::write(dbc.join("bus.dbc"), "existing").unwrap();
        for _ in 0..2 {
            assert!(create_project_folders(dir.path(), ["eds", "eds", "scripts"]).is_empty());
        }
        for name in standard_folders().chain(["eds"]) {
            assert!(valid_project_folder(name), "{name}");
            assert!(dir.path().join("canexus").join(name).is_dir(), "{name}");
        }
        assert_eq!(
            fs::read_dir(dir.path().join("canexus")).unwrap().count(),
            standard_folders().count() + 1
        );
        assert_eq!(fs::read(dbc.join("bus.dbc")).unwrap(), b"existing");
    }

    #[test]
    fn standard_folders_match_the_discovery_defaults() {
        let discovery = crate::discovery::Discovery::default();
        for kind in Kind::ALL {
            let [root] = discovery.roots(kind).try_into().unwrap();
            assert!(standard_folders().any(|name| root == format!("{PROJECT_FOLDER_ROOT}/{name}")));
        }
    }

    #[test]
    fn empty_skeleton_loads_like_a_root_only_project() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        fs::write(&file, "schema_version = 1\n[project]\nname = \"ECU\"\n").unwrap();
        assert!(create_project_folders(dir.path(), []).is_empty());
        let project = crate::load(&file).unwrap();
        assert!(project.definition.workspace.is_none());
        assert!(project.diagnostics.is_empty());
    }

    #[test]
    fn reports_blocked_and_invalid_names_individually() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("canexus")).unwrap();
        fs::write(dir.path().join("canexus/dbc"), "file").unwrap();
        let errors = create_project_folders(dir.path(), ["../escape", "eds"]);
        let folders: Vec<_> = errors.iter().map(|error| error.folder.as_str()).collect();
        assert_eq!(folders, ["canexus/../escape", "canexus/dbc"]);
        assert!(!dir.path().join("escape").exists());
        assert!(dir.path().join("canexus/eds").is_dir());
        assert_eq!(fs::read(dir.path().join("canexus/dbc")).unwrap(), b"file");
    }

    #[cfg(unix)]
    #[test]
    fn never_creates_folders_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("canexus")).unwrap();
        let errors = create_project_folders(dir.path(), ["eds"]);
        assert_eq!(errors.len(), 1);
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
