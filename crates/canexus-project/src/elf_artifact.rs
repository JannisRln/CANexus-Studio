//! Project-scoped immutable ELF snapshots for the headless XCP CAN host.
//!
//! File I/O is explicit and belongs on a resource worker, never on a capture
//! or adapter dispatch thread. The host borrows immutable bytes and checks a
//! shared, irreversible revocation token without filesystem access.

use std::{
    io::{self, Read},
    path::Path,
};

use canexus_core::xcp::can_host::{ArtifactValidity, GuardedArtifact};

use crate::{FileRevision, LoadedProject, ResourceKind, RevisionedInput};

/// Absolute per-artifact allocation limit (256 MiB).
pub const MAX_ELF_BYTES: usize = 256 * 1024 * 1024;

/// Loading or validating an explicitly selected ELF resource failed.
#[derive(Debug)]
pub enum ElfArtifactError {
    /// No resolved ELF resource at the specified configuration index.
    UnknownResource,
    /// The configured resource has no present, scoped revision.
    Unavailable,
    /// Caller supplied zero or more than the absolute supported byte limit.
    InvalidLimit,
    /// File size exceeds the selected byte budget.
    TooLarge {
        /// Observed size in bytes.
        actual: u64,
        /// Configured limit in bytes.
        limit: usize,
    },
    /// Allocation could not be reserved.
    Allocation,
    /// File access or revision verification failed.
    Io(io::Error),
    /// The artifact was revoked or its contents no longer match.
    Changed,
}

impl From<io::Error> for ElfArtifactError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// One explicitly selected, bounded project-local ELF snapshot.
///
/// The XCP host validates the ELF/DWARF structure during registration.
/// Snapshot creation does not establish ECU compatibility or grant TX.
/// Separate loads create separate revocation tokens, including for the
/// same project path. Old tokens can never become current again.
#[derive(Debug)]
pub struct ElfArtifact {
    input: RevisionedInput,
    bytes: Vec<u8>,
    validity: ArtifactValidity,
}

impl ElfArtifact {
    /// Reads the ELF at the given configuration index and exact load-time
    /// revision. The caller supplies its byte budget (at most MAX_ELF_BYTES).
    /// Never reads other resources or follows external resource paths.
    pub fn load(
        project: &LoadedProject,
        index: usize,
        max_bytes: usize,
    ) -> Result<Self, ElfArtifactError> {
        if max_bytes == 0 || max_bytes > MAX_ELF_BYTES {
            return Err(ElfArtifactError::InvalidLimit);
        }
        let resource = project
            .resources
            .iter()
            .find(|resource| resource.kind == ResourceKind::Elf && resource.index == index)
            .ok_or(ElfArtifactError::UnknownResource)?;
        let input = project
            .instance
            .input(&resource.expression)
            .map_err(|_| ElfArtifactError::Unavailable)?
            .at_revision(resource.revision)
            .ok_or(ElfArtifactError::Unavailable)?;
        let actual = input.expected().length();
        if actual > max_bytes as u64 {
            return Err(ElfArtifactError::TooLarge {
                actual,
                limit: max_bytes,
            });
        }
        let mut file = input.open()?;
        let size = usize::try_from(actual).map_err(|_| ElfArtifactError::TooLarge {
            actual,
            limit: max_bytes,
        })?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| ElfArtifactError::Allocation)?;
        bytes.resize(size, 0);
        file.read_exact(&mut bytes)?;
        if file.read(&mut [0u8; 1])? != 0 {
            return Err(ElfArtifactError::Changed);
        }
        input.verify(&file)?;
        Ok(Self {
            input,
            bytes,
            validity: ArtifactValidity::new(),
        })
    }

    /// Immutable snapshot bytes for offline indexing and inspection.
    /// These bytes are not a live resource, ECU identity or TX permission.
    /// Verify the snapshot before publishing results or creating a binding.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The immutable bytes, bound to this snapshot's revocation token.
    /// Pass directly to CanHost::register_guarded.
    #[must_use]
    pub fn guarded(&self) -> GuardedArtifact<'_> {
        GuardedArtifact::new(&self.bytes, self.validity.clone())
    }

    /// Independent worker-side monitor sharing the snapshot's revocation.
    #[must_use]
    pub fn monitor(&self) -> ElfRevisionMonitor {
        ElfRevisionMonitor {
            input: self.input.clone(),
            validity: self.validity.clone(),
        }
    }

    /// Load-time revision used by the selected snapshot.
    #[must_use]
    pub const fn revision(&self) -> FileRevision {
        self.input.expected()
    }

    /// Performs an explicit byte-for-byte verification against the immutable
    /// snapshot with bounded scratch memory. This can detect differences
    /// that metadata-only polling missed. Use on a worker before binding or
    /// explicit sensitive operations; it is not an atomic filesystem lock.
    /// Any failure permanently revokes the snapshot.
    pub fn verify_contents(&self) -> Result<(), ElfArtifactError> {
        let result = self.compare_contents();
        if result.is_err() {
            self.validity.invalidate();
        }
        result
    }

    fn compare_contents(&self) -> Result<(), ElfArtifactError> {
        if !self.validity.is_current() {
            return Err(ElfArtifactError::Changed);
        }
        let mut file = self.input.open()?;
        let mut buffer = [0u8; 64 * 1024];
        for expected in self.bytes.chunks(buffer.len()) {
            let actual = &mut buffer[..expected.len()];
            file.read_exact(actual)?;
            if actual != expected {
                return Err(ElfArtifactError::Changed);
            }
        }
        if file.read(&mut [0u8; 1])? != 0 {
            return Err(ElfArtifactError::Changed);
        }
        self.input.verify(&file)?;
        if !self.validity.is_current() {
            return Err(ElfArtifactError::Changed);
        }
        Ok(())
    }
}

/// Cloneable, lightweight worker-side revision monitor for one ELF snapshot.
/// No ELF bytes are copied into the monitor.
#[derive(Clone, Debug)]
pub struct ElfRevisionMonitor {
    input: RevisionedInput,
    validity: ArtifactValidity,
}

impl ElfRevisionMonitor {
    /// Display path of the project-local artifact.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.input.path()
    }

    /// Current revocation state without filesystem access.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.validity.is_current()
    }

    /// Checks the current file metadata on a resource worker. Any change,
    /// removal or access failure permanently revokes the snapshot.
    /// The caller must promptly wake the XCP host if false is returned.
    #[must_use]
    pub fn check(&self) -> bool {
        if !self.is_current() {
            return false;
        }
        if !self.input.is_current() {
            self.invalidate();
        }
        self.is_current()
    }

    /// Revokes on project close, reload or other binding ownership change.
    /// Wake the XCP host to withdraw any outstanding requests.
    pub fn invalidate(&self) {
        self.validity.invalidate();
    }
}
