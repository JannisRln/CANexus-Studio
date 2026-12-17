//! Immutable ELF artifact snapshots and catalog construction.

use crate::index::{BuildOptions, SignalIndex, SourceIdentity};
use crate::{EngineError, Result};
use canexus_firmware_debug::dwarf::{Catalog, Limits};
use canexus_firmware_debug::elf::elf_build_id;
use canexus_firmware_debug::symbols;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

/// Parsed DWARF catalog borrowed from an [`ElfArtifact`].
pub type DwarfCatalog<'a> = Catalog<'a>;

/// Immutable byte snapshot of one ELF file with its content identity.
#[derive(Clone, Debug)]
pub struct ElfArtifact {
    bytes: Arc<[u8]>,
    source: SourceIdentity,
}

/// Computes the identity of exact ELF bytes.
#[must_use]
pub fn source_identity(bytes: &[u8]) -> SourceIdentity {
    SourceIdentity {
        content_hash: Sha256::digest(bytes).into(),
        length: bytes.len() as u64,
        build_id: elf_build_id(bytes).ok().flatten().map(<[u8]>::to_vec),
    }
}

impl ElfArtifact {
    /// Reads a file of at most `max_bytes` into an immutable snapshot.
    pub fn open(path: &Path, max_bytes: u64) -> Result<Self> {
        let length = std::fs::metadata(path)
            .map_err(|e| EngineError::Io(e.to_string()))?
            .len();
        if length > max_bytes {
            return Err(EngineError::LimitExceeded("ELF file size"));
        }
        let bytes = std::fs::read(path).map_err(|e| EngineError::Io(e.to_string()))?;
        Ok(Self::from_bytes(bytes))
    }

    /// Wraps bytes already read by the caller.
    #[must_use]
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Self {
        let bytes = bytes.into();
        let source = source_identity(&bytes);
        Self { bytes, source }
    }

    /// The snapshot bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Content identity of the snapshot.
    #[must_use]
    pub const fn source(&self) -> &SourceIdentity {
        &self.source
    }

    /// Parses the DWARF catalog with caller limits.
    pub fn catalog(&self, limits: Limits) -> Result<DwarfCatalog<'_>> {
        Catalog::parse(&self.bytes, limits).map_err(|e| EngineError::Dwarf(format!("{e:?}")))
    }

    /// Number of named ELF symbols (static or dynamic table).
    pub fn symbol_count(&self) -> Result<usize> {
        symbols::Catalog::parse(&self.bytes, symbols::Limits::default())
            .map(|catalog| catalog.symbols().len())
            .map_err(|e| EngineError::Dwarf(format!("{e:?}")))
    }

    /// Parses DWARF and builds the index, recording phase timings.
    pub fn build_index(&self, options: &BuildOptions<'_>) -> Result<SignalIndex> {
        let started = Instant::now();
        let catalog = self.catalog(Limits::default())?;
        let parse = started.elapsed();
        if options
            .cancel
            .as_ref()
            .is_some_and(crate::CancellationToken::is_cancelled)
        {
            return Err(EngineError::Cancelled);
        }
        let mut index = SignalIndex::build(&catalog, self.source.clone(), options)?;
        index.timings.parse = parse;
        Ok(index)
    }
}
