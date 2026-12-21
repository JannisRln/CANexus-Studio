//! Filesystem inspection and opening of project inputs.
//!
//! Inputs are resolved relative to the project file and may lie outside the
//! project directory; symbolic links and reparse points are followed
//! (DEV-DEC-052). Only regular files are opened, so FIFOs and devices never
//! block a reader.

use std::{
    fs::{self, File, Metadata},
    io,
    path::{Path, PathBuf},
};

use crate::{FileRevision, ResourceRevision, ResourceStatus, RevisionedInput};

/// A lexically resolved input of one project.
///
/// Construction is restricted to the project's path resolver. This is not a
/// general filesystem capability or a sandbox for untrusted scripts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectInput {
    path: PathBuf,
}

impl ProjectInput {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The original absolute, lexically normalized path for display.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Inspects the file, following links. No file contents are opened or read.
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
        match fs::metadata(&self.path) {
            Ok(metadata) if metadata.is_file() => Ok(metadata),
            Ok(_) => Err(ResourceStatus::NotAFile),
            Err(error) => Err(error_status(&error)),
        }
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
    };
    Err(io::Error::new(kind, message))
}
