//! Filesystem inspection and opening of project-local inputs.
//!
//! The selected project directory is the trust root. Links below it are
//! rejected, even when their target is inside the directory. These checks
//! protect ordinary project use, not against concurrent adversarial
//! filesystem mutation: a future sandbox must use handle-relative OS APIs.

use std::{
    fs::{self, File, Metadata},
    io,
    path::{Component, Path, PathBuf},
};

use crate::{FileRevision, ResourceRevision, ResourceStatus, RevisionedInput};

/// A lexically resolved input scoped to one project directory.
///
/// Construction is restricted to the project's path resolver. This is not a
/// general filesystem capability or a sandbox for untrusted scripts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectInput {
    root: PathBuf,
    path: PathBuf,
}

impl ProjectInput {
    pub(crate) fn new(root: &Path, path: PathBuf) -> Self {
        Self {
            root: root.to_path_buf(),
            path,
        }
    }

    /// The original absolute, lexically normalized path for display.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Inspects the root and every component below it without following links.
    /// No file contents are opened or read.
    #[must_use]
    pub fn status(&self) -> ResourceStatus {
        match self.inspect() {
            Ok(_) => ResourceStatus::Present,
            Err(status) => status,
        }
    }

    /// Observes a lightweight metadata revision without reading file contents.
    #[must_use]
    pub fn revision(&self) -> ResourceRevision {
        match self.inspect() {
            Ok(metadata) => match FileRevision::from_metadata(&metadata) {
                Ok(revision) => ResourceRevision::Present(revision),
                Err(_) => ResourceRevision::Unavailable(ResourceStatus::Unreadable),
            },
            Err(status) => ResourceRevision::Unavailable(status),
        }
    }

    /// Binds a present revision to this project-scoped input.
    #[must_use]
    pub fn at_revision(self, revision: ResourceRevision) -> Option<RevisionedInput> {
        match revision {
            ResourceRevision::Present(revision) => Some(RevisionedInput::new(self, revision)),
            ResourceRevision::Unavailable(_) => None,
        }
    }

    fn inspect(&self) -> Result<Metadata, ResourceStatus> {
        let Ok(relative) = self.path.strip_prefix(&self.root) else {
            return Err(ResourceStatus::Unreadable);
        };
        let mut parts = relative.components().peekable();
        if parts.peek().is_none() {
            return Err(ResourceStatus::NotAFile);
        }

        let mut current = self.root.clone();
        let root_metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) => return Err(error_status(&error)),
        };
        if is_link(&root_metadata) {
            return Err(ResourceStatus::LinkedPath);
        }
        if !root_metadata.is_dir() {
            return Err(ResourceStatus::NotAFile);
        }
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(ResourceStatus::Unreadable);
            };
            current.push(name);
            let metadata = match fs::symlink_metadata(&current) {
                Ok(metadata) => metadata,
                Err(error) => return Err(error_status(&error)),
            };
            if is_link(&metadata) {
                return Err(ResourceStatus::LinkedPath);
            }
            if parts.peek().is_none() {
                return if metadata.is_file() {
                    Ok(metadata)
                } else {
                    Err(ResourceStatus::NotAFile)
                };
            }
            if !metadata.is_dir() {
                return Err(ResourceStatus::NotAFile);
            }
        }
        Err(ResourceStatus::NotAFile)
    }

    /// Opens a read-only regular file, rechecking the path immediately before
    /// and after opening. Callers must read from this handle, not reopen the
    /// displayed path. The portable check is not atomic against hostile
    /// concurrent path replacement.
    pub fn open(&self) -> io::Result<File> {
        require_present(self.status())?;
        let file = File::open(&self.path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "project input is not a regular file",
            ));
        }
        require_present(self.status())?;
        Ok(file)
    }
}

/// Windows junctions and other reparse points are rejected as well as symlinks.
#[cfg(windows)]
pub(crate) fn is_link(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Detects symbolic links on platforms without Windows reparse points.
#[cfg(not(windows))]
pub(crate) fn is_link(metadata: &Metadata) -> bool {
    metadata.file_type().is_symlink()
}

fn error_status(error: &io::Error) -> ResourceStatus {
    if error.kind() == io::ErrorKind::NotFound {
        ResourceStatus::Missing
    } else {
        ResourceStatus::Unreadable
    }
}

fn require_present(status: ResourceStatus) -> io::Result<()> {
    let (kind, message) = match status {
        ResourceStatus::Present => return Ok(()),
        ResourceStatus::Missing => (io::ErrorKind::NotFound, "project input is missing"),
        ResourceStatus::NotAFile => (
            io::ErrorKind::InvalidInput,
            "project input is not a regular file",
        ),
        ResourceStatus::Unreadable => (
            io::ErrorKind::PermissionDenied,
            "cannot inspect project input",
        ),
        ResourceStatus::LinkedPath => (
            io::ErrorKind::PermissionDenied,
            "symbolic links and reparse points are not allowed in project inputs",
        ),
    };
    Err(io::Error::new(kind, message))
}
