//! Owner-approved content pins and immutable artifact images.
//!
//! The store is machine-local policy supplied by a trusted owner, not a
//! project dependency or publisher signature. Nothing here loads a library,
//! creates a service client, or grants runtime capabilities.

use super::{
    open_artifact, refresh, valid_id, Manifest, Package, Problem, ResolveError, Sha256Digest,
    Target,
};
use crate::plugin_host::{Requirement, Version};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fs::File, io::Read, path::Path};

pub const STORE_SCHEMA_VERSION: u16 = 1;
pub const MAX_APPROVALS: usize = 256;
pub const MAX_STORE_BYTES: usize = 128 * 1024;

/// Exact metadata identity for one plugin version and target. Approve only
/// after comparing against trusted out-of-band evidence or explicit review.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    id: String,
    version: Version,
    target: Target,
    manifest_sha256: Sha256Digest,
}

impl Pin {
    pub fn new(
        id: &str,
        version: Version,
        target: Target,
        manifest_sha256: Sha256Digest,
    ) -> Result<Self, TrustError> {
        if !valid_id(id) {
            return Err(TrustError::InvalidPin);
        }
        Ok(Self {
            id: id.to_owned(),
            version,
            target,
            manifest_sha256,
        })
    }

    /// Suggest a pin for owner review. Merely reading an untrusted package
    /// does not approve it or prove that its artifacts have these hashes.
    pub fn candidate(package: &Package, target: Target) -> Result<Self, TrustError> {
        let manifest = package.manifest();
        if !manifest.artifacts().iter().any(|a| a.target == target) {
            return Err(TrustError::Resolve(ResolveError::UnsupportedTarget));
        }
        Self::new(
            manifest.id(),
            manifest.version(),
            target,
            package.manifest_digest(),
        )
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub const fn version(&self) -> Version {
        self.version
    }

    #[must_use]
    pub const fn target(&self) -> Target {
        self.target
    }

    #[must_use]
    pub const fn manifest_sha256(&self) -> Sha256Digest {
        self.manifest_sha256
    }

    fn same_release(&self, other: &Self) -> bool {
        self.id == other.id && self.version == other.version && self.target == other.target
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrustError {
    InvalidPin,
    Limit,
    ConflictingApproval,
    DuplicateApproval,
    MalformedStore,
    UnsupportedStore(u16),
    Unapproved,
    Resolve(ResolveError),
    Package(Problem),
}

impl From<Problem> for TrustError {
    fn from(problem: Problem) -> Self {
        Self::Package(problem)
    }
}

/// Separate, deny-by-default approval set. No wildcard, publisher-wide
/// approval, trust inheritance or automatic approval at installation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Store {
    pins: BTreeSet<Pin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStore {
    schema_version: u16,
    approvals: Vec<Pin>,
}

#[derive(Serialize)]
struct SavedStore<'a> {
    schema_version: u16,
    approvals: &'a BTreeSet<Pin>,
}

impl Store {
    pub fn approvals(&self) -> impl Iterator<Item = &Pin> {
        self.pins.iter()
    }

    /// Owner-only. Repeated approval of an identical pin is idempotent.
    /// A conflicting fingerprint requires explicit revocation first.
    pub fn approve(&mut self, pin: Pin) -> Result<(), TrustError> {
        if !valid_id(pin.id()) {
            return Err(TrustError::InvalidPin);
        }
        if self.pins.contains(&pin) {
            return Ok(());
        }
        if self.pins.iter().any(|other| other.same_release(&pin)) {
            return Err(TrustError::ConflictingApproval);
        }
        if self.pins.len() == MAX_APPROVALS {
            return Err(TrustError::Limit);
        }
        self.pins.insert(pin);
        Ok(())
    }

    /// Owner-only. Revocation affects all subsequent preparation attempts.
    pub fn revoke(&mut self, pin: &Pin) -> bool {
        self.pins.remove(pin)
    }

    #[must_use]
    pub fn is_approved(&self, pin: &Pin) -> bool {
        self.pins.contains(pin)
    }

    /// Read an explicitly selected owner-protected local snapshot. The caller
    /// must keep the file and its ancestors protected from other writers.
    /// No default path, project-relative lookup, creation or approval.
    pub fn load(path: &Path) -> Result<Self, TrustError> {
        if !path.is_absolute() {
            return Err(Problem::NotAbsolute.into());
        }
        let metadata = super::regular(path)?;
        if metadata.len() > MAX_STORE_BYTES as u64 {
            return Err(TrustError::Limit);
        }
        let mut bytes = Vec::new();
        let file = File::open(path).map_err(Problem::from)?;
        if !file.metadata().map_err(Problem::from)?.is_file() {
            return Err(Problem::NotRegularFile.into());
        }
        file.take(MAX_STORE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(Problem::from)?;
        Self::decode(&bytes)
    }

    /// Restore a complete snapshot from owner-protected local storage only.
    /// Never import from a project file, package directory or download.
    /// A malformed snapshot cannot partially populate the store.
    pub fn decode(bytes: &[u8]) -> Result<Self, TrustError> {
        if bytes.len() > MAX_STORE_BYTES {
            return Err(TrustError::Limit);
        }
        let raw: RawStore =
            serde_json::from_slice(bytes).map_err(|_| TrustError::MalformedStore)?;
        if raw.schema_version != STORE_SCHEMA_VERSION {
            return Err(TrustError::UnsupportedStore(raw.schema_version));
        }
        if raw.approvals.len() > MAX_APPROVALS {
            return Err(TrustError::Limit);
        }
        let mut store = Self::default();
        for pin in raw.approvals {
            if store.is_approved(&pin) {
                return Err(TrustError::DuplicateApproval);
            }
            store.approve(pin)?;
        }
        Ok(store)
    }

    /// Deterministic machine-local snapshot; the caller owns protected storage.
    pub fn encode(&self) -> Result<Vec<u8>, TrustError> {
        let bytes = serde_json::to_vec(&SavedStore {
            schema_version: STORE_SCHEMA_VERSION,
            approvals: &self.pins,
        })
        .map_err(|_| TrustError::MalformedStore)?;
        if bytes.len() > MAX_STORE_BYTES {
            return Err(TrustError::Limit);
        }
        Ok(bytes)
    }

    /// Revalidate exact metadata and selected bytes against an existing pin.
    /// Returns owned immutable bytes, not a filesystem path to reopen.
    /// This is a preparation proof only, not a load or execution token.
    pub fn prepare(
        &self,
        package: &Package,
        requirement: Requirement<'_>,
        target: Target,
    ) -> Result<ArtifactImage, TrustError> {
        package
            .check(requirement, target)
            .map_err(TrustError::Resolve)?;
        let pin = Pin::candidate(package, target)?;
        if !self.is_approved(&pin) {
            return Err(TrustError::Unapproved);
        }
        let current = refresh(package)?;
        let artifact = current
            .manifest()
            .artifacts()
            .iter()
            .find(|a| a.target == target)
            .copied()
            .ok_or(TrustError::Resolve(ResolveError::UnsupportedTarget))?;
        let path = current.directory().join(target.filename());
        let mut input = open_artifact(&path, artifact)?.take(artifact.size + 1);
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes).map_err(Problem::from)?;
        if bytes.len() as u64 != artifact.size {
            return Err(Problem::SizeMismatch.into());
        }
        if Sha256Digest::of(&bytes) != artifact.sha256 {
            return Err(Problem::DigestMismatch(target).into());
        }
        refresh(package)?;
        Ok(ArtifactImage {
            pin,
            manifest: current.manifest().clone(),
            bytes: bytes.into_boxed_slice(),
        })
    }
}

/// Immutable verified artifact contents. Holds at most one artifact
/// (64 MiB). A future loader must retain this identity, independently check
/// the current approval and ABI, and never substitute bytes by reopening a
/// pathname. Revocation does not retroactively erase an existing image.
pub struct ArtifactImage {
    pin: Pin,
    manifest: Manifest,
    bytes: Box<[u8]>,
}

impl ArtifactImage {
    #[must_use]
    pub const fn pin(&self) -> &Pin {
        &self.pin
    }

    /// Exact validated manifest that binds the selected bytes.
    #[must_use]
    pub const fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
