//! Lightweight, project-scoped resource revision observations (DEV-029).
//!
//! These are metadata change indicators, not content hashes or ELF/ECU
//! identity proofs. All filesystem operations belong on a worker thread.

use std::{
    fs::{File, Metadata},
    io,
    path::Path,
    time::SystemTime,
};

use crate::{LoadedProject, ProjectInput, ResourceKind, ResourceStatus};

/// Metadata identity of one observed regular file.
///
/// Modification time and length are portable. Creation time is optional;
/// Unix additionally records device, inode and status-change time to detect
/// common atomic replacements and writes with a restored modification time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileRevision {
    length: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    unix_identity: (u64, u64, i64, i64),
}

impl FileRevision {
    pub(crate) fn from_metadata(metadata: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Ok(Self {
            length: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            unix_identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }

    /// File size in bytes.
    #[must_use]
    pub const fn length(self) -> u64 {
        self.length
    }

    /// Last modification time reported by the filesystem.
    #[must_use]
    pub const fn modified(self) -> SystemTime {
        self.modified
    }
}

/// A resource's observed revision, including unavailable states.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceRevision {
    /// Metadata of a present regular file.
    Present(FileRevision),
    /// The file could not be inspected as a regular project-local input.
    Unavailable(ResourceStatus),
}

impl ResourceRevision {
    /// Status corresponding to this observation.
    #[must_use]
    pub const fn status(self) -> ResourceStatus {
        match self {
            Self::Present(_) => ResourceStatus::Present,
            Self::Unavailable(status) => status,
        }
    }
}

/// A project input bound to the revision observed when the project loaded.
///
/// A consumer must use the returned file handle and verify it after parsing.
/// Metadata equality is not a security guarantee against concurrent writers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevisionedInput {
    input: ProjectInput,
    expected: FileRevision,
}

impl RevisionedInput {
    pub(crate) fn new(input: ProjectInput, expected: FileRevision) -> Self {
        Self { input, expected }
    }

    /// Path for display, not for reopening without the scoped checks.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.input.path()
    }

    /// Expected load-time revision.
    #[must_use]
    pub const fn expected(&self) -> FileRevision {
        self.expected
    }

    /// Checks the current path's metadata against the bound revision.
    /// This performs filesystem I/O; run on a worker, not a capture thread.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.input.revision() == ResourceRevision::Present(self.expected)
    }

    /// Opens the scoped file only if both path and handle match the revision.
    pub fn open(&self) -> io::Result<File> {
        let file = self.input.open()?;
        self.verify(&file)?;
        Ok(file)
    }

    /// Checks the opened file and current path against the expected revision.
    /// Call again after reading/parsing, before publishing a result.
    pub fn verify(&self, file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        if metadata.is_file()
            && FileRevision::from_metadata(&metadata)? == self.expected
            && self.input.revision() == ResourceRevision::Present(self.expected)
        {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "project resource changed since opening; reload the project",
            ))
        }
    }
}

/// One resource whose current observation differs from its load-time revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceChange {
    /// Configuration resource kind.
    pub kind: ResourceKind,
    /// Index within the kind's list.
    pub index: usize,
    /// Revision at project load.
    pub baseline: ResourceRevision,
    /// Latest observation.
    pub current: ResourceRevision,
}

#[derive(Clone, Debug)]
struct WatchedResource {
    kind: ResourceKind,
    index: usize,
    input: ProjectInput,
    baseline: ResourceRevision,
}

/// Read-only monitor of the resources of a single loaded project.
///
/// Construction uses the load-time revisions, not a later filesystem scan.
/// Scan on a worker; no filesystem access occurs in construction or cloning.
/// The schema bounds the number of entries to 256 per kind.
#[derive(Clone, Debug)]
pub struct ResourceWatch {
    entries: Vec<WatchedResource>,
}

impl ResourceWatch {
    /// Creates an independent baseline for this project instance.
    #[must_use]
    pub fn new(project: &LoadedProject) -> Self {
        let entries = project
            .resources
            .iter()
            .filter_map(|resource| {
                let input = project.instance.input(&resource.expression).ok()?;
                Some(WatchedResource {
                    kind: resource.kind,
                    index: resource.index,
                    input,
                    baseline: resource.revision,
                })
            })
            .collect();
        Self { entries }
    }

    /// True if no resources were successfully resolved.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns changes in configuration order; one failed input cannot block
    /// the remaining observations. No file contents or caches are read.
    #[must_use]
    pub fn scan(&self) -> Vec<ResourceChange> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let current = entry.input.revision();
                (current != entry.baseline).then_some(ResourceChange {
                    kind: entry.kind,
                    index: entry.index,
                    baseline: entry.baseline,
                    current,
                })
            })
            .collect()
    }
}
