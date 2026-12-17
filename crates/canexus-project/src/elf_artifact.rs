//! Project-scoped immutable ELF snapshots for the headless XCP CAN host.
//!
//! File I/O is explicit and belongs on a resource worker, never on a capture
//! or adapter dispatch thread. The host borrows immutable bytes and checks a
//! shared, irreversible revocation token without filesystem access.

use std::{
    io::{self, Read},
    path::Path,
    sync::{Arc, Mutex, Weak},
};

use canexus_core::xcp::{
    can_host::{ArtifactGeneration, ArtifactValidity, GuardedArtifact},
    dwarf::{self, Catalog},
};

use crate::{FileRevision, LoadedProject, ResourceKind, RevisionedInput};
use sha2::{Digest, Sha256};

/// Compatibility sentinel for callers requesting no fixed ELF size ceiling.
/// Address-space and allocation failures still apply.
pub const MAX_ELF_BYTES: usize = usize::MAX;

self_cell::self_cell!(
    /// Immutable DWARF catalog borrowing shared firmware bytes.
    pub struct PreparedElfCatalog {
        owner: Arc<Vec<u8>>,

        #[covariant]
        dependent: Catalog,
    }
);

struct ElfData {
    bytes: Arc<Vec<u8>>,
    catalog: Arc<Mutex<Weak<PreparedElfCatalog>>>,
    generation: ArtifactGeneration,
}

impl std::fmt::Debug for ElfData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ElfData")
            .field("bytes", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// One opened project's on-demand resource cache. Clones of the project
/// share it; independent opens never share it, even at the same path.
#[derive(Debug)]
struct ElfCacheEntry {
    bytes: Weak<Vec<u8>>,
    catalog: Arc<Mutex<Weak<PreparedElfCatalog>>>,
    generation: ArtifactGeneration,
    content_hash: [u8; 32],
}

/// Only the revision fence and weak references survive the last consumer.
#[derive(Debug, Default)]
pub(crate) struct ElfCache {
    entries: Mutex<Vec<(RevisionedInput, ElfCacheEntry)>>,
}

/// Loading or validating an explicitly selected ELF resource failed.
#[derive(Debug)]
pub enum ElfArtifactError {
    /// No resolved ELF resource at the specified configuration index.
    UnknownResource,
    /// The configured resource has no present, scoped revision.
    Unavailable,
    /// Caller supplied a zero byte budget.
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
    /// The project resource cache could not be locked.
    CachePoisoned,
    /// The DWARF catalog could not be prepared.
    Dwarf(dwarf::Error),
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

/// One explicitly selected, immutable project-local ELF snapshot.
///
/// The XCP host validates the ELF/DWARF structure during registration.
/// Snapshot creation does not establish ECU compatibility or grant TX.
/// Separate loads create separate revocation tokens, including for the
/// same project path. Old tokens can never become current again.
#[derive(Debug)]
pub struct ElfArtifact {
    input: RevisionedInput,
    data: Arc<ElfData>,
    validity: ArtifactValidity,
}

impl ElfArtifact {
    /// Reads the ELF at the given configuration index and exact load-time
    /// revision. An explicit caller budget is optional via MAX_ELF_BYTES.
    /// Shared bytes are retained only by active artifact or catalog consumers.
    /// Never reads other resources or follows external resource paths.
    pub fn load(
        project: &LoadedProject,
        index: usize,
        max_bytes: usize,
    ) -> Result<Self, ElfArtifactError> {
        if max_bytes == 0 {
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
        let mut entries = project
            .instance
            .elf_cache
            .entries
            .lock()
            .map_err(|_| ElfArtifactError::CachePoisoned)?;
        let mut file = match input.open() {
            Ok(file) => file,
            Err(error) => {
                for (previous, data) in entries.iter() {
                    if previous == &input {
                        data.generation.invalidate();
                    }
                }
                return Err(error.into());
            }
        };
        entries.retain(|(previous, data)| {
            if previous.path() != input.path()
                || (previous == &input && data.generation.is_current())
            {
                true
            } else {
                data.generation.invalidate();
                false
            }
        });
        let cached = entries.iter().position(|(previous, _)| previous == &input);
        if let Some(entry) = cached.map(|i| &entries[i].1) {
            if let Some(bytes) = entry.bytes.upgrade() {
                let data = Arc::new(ElfData {
                    bytes,
                    catalog: Arc::clone(&entry.catalog),
                    generation: entry.generation.clone(),
                });
                let validity = ArtifactValidity::for_generation(&data.generation);
                return Ok(Self {
                    input,
                    data,
                    validity,
                });
            }
        }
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
        let content_hash: [u8; 32] = Sha256::digest(&bytes).into();
        let bytes = Arc::new(bytes);
        let entry = if let Some(i) = cached {
            let entry = &mut entries[i].1;
            // An active revision monitor may outlive the heavy bytes. Check
            // the content before reusing its generation, even if metadata
            // remained unchanged during an external replacement.
            if entry.content_hash != content_hash {
                entry.generation.invalidate();
                return Err(ElfArtifactError::Changed);
            }
            entry.bytes = Arc::downgrade(&bytes);
            entry
        } else {
            entries
                .try_reserve(1)
                .map_err(|_| ElfArtifactError::Allocation)?;
            entries.push((
                input.clone(),
                ElfCacheEntry {
                    bytes: Arc::downgrade(&bytes),
                    catalog: Arc::new(Mutex::new(Weak::new())),
                    generation: ArtifactGeneration::new(),
                    content_hash,
                },
            ));
            &mut entries.last_mut().expect("entry just inserted").1
        };
        let data = Arc::new(ElfData {
            bytes,
            catalog: Arc::clone(&entry.catalog),
            generation: entry.generation.clone(),
        });
        let validity = ArtifactValidity::for_generation(&data.generation);
        Ok(Self {
            input,
            data,
            validity,
        })
    }

    /// Immutable snapshot bytes for offline indexing and inspection.
    /// These bytes are not a live resource, ECU identity or TX permission.
    /// Verify the snapshot before publishing results or creating a binding.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.data.bytes.as_slice()
    }

    /// Prepare a complete catalog once while that revision has active consumers.
    /// Call on a resource worker; concurrent consumers share the same index.
    /// This does not establish ECU compatibility or grant TX.
    pub fn prepare_catalog(&self) -> Result<Arc<PreparedElfCatalog>, ElfArtifactError> {
        if !self.monitor().check() {
            return Err(ElfArtifactError::Changed);
        }
        let mut cached = self
            .data
            .catalog
            .lock()
            .map_err(|_| ElfArtifactError::CachePoisoned)?;
        if !self.validity.is_current() {
            return Err(ElfArtifactError::Changed);
        }
        if let Some(catalog) = cached.upgrade() {
            return Ok(catalog);
        }
        let catalog = PreparedElfCatalog::try_new(Arc::clone(&self.data.bytes), |bytes| {
            Catalog::parse(bytes.as_slice(), dwarf::Limits::default())
        })
        .map_err(ElfArtifactError::Dwarf)?;
        self.verify_contents()?;
        let catalog = Arc::new(catalog);
        *cached = Arc::downgrade(&catalog);
        Ok(catalog)
    }

    /// The immutable bytes, bound to this snapshot's revocation token.
    /// Pass directly to CanHost::register_guarded.
    #[must_use]
    pub fn guarded(&self) -> GuardedArtifact<'_> {
        GuardedArtifact::new(self.bytes(), self.validity.clone())
    }

    /// Independent worker-side monitor sharing the snapshot's revocation.
    #[must_use]
    pub fn monitor(&self) -> ElfRevisionMonitor {
        ElfRevisionMonitor {
            input: self.input.clone(),
            validity: self.validity.clone(),
            generation: self.data.generation.clone(),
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
        if !self.validity.is_current() {
            return Err(ElfArtifactError::Changed);
        }
        if let Err(error) = self.compare_contents() {
            self.data.generation.invalidate();
            return Err(error);
        }
        if !self.validity.is_current() {
            return Err(ElfArtifactError::Changed);
        }
        Ok(())
    }

    fn compare_contents(&self) -> Result<(), ElfArtifactError> {
        let mut file = self.input.open()?;
        let mut buffer = [0u8; 64 * 1024];
        for expected in self.bytes().chunks(buffer.len()) {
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
        Ok(())
    }
}

/// Cloneable, lightweight worker-side revision monitor for one ELF snapshot.
/// No ELF bytes are copied into the monitor.
#[derive(Clone, Debug)]
pub struct ElfRevisionMonitor {
    input: RevisionedInput,
    validity: ArtifactValidity,
    generation: ArtifactGeneration,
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
            self.invalidate_generation();
        }
        self.is_current()
    }

    /// A trusted resource worker observed a change. Revoke every binding
    /// sharing this generation, not merely this monitor's local scope.
    pub fn invalidate_generation(&self) {
        self.generation.invalidate();
    }

    /// Revokes this binding on close or other ownership change.
    /// Wake the XCP host to withdraw any outstanding requests.
    pub fn invalidate(&self) {
        self.validity.invalidate();
    }
}
