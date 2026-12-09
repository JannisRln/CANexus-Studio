//! Internal pre-measurement preparation contract. The caller owns configuration
//! and dependency revisions; neither preparation nor activation installs packages.

use crate::script_ipc::ScriptAccess;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

/// Bound source hashing and compilation work independently of capture.
pub const MAX_PREPARED_SOURCE_BYTES: usize = 1024 * 1024;

/// Host-owned revisions, never inferred from a project script.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreparationRevision {
    pub configuration: u64,
    pub environment: u64,
}

/// Preparation uses a project-only binding, without live or active grants.
pub struct PrepareLaunch {
    pub access: ScriptAccess,
    pub revision: PreparationRevision,
    pub timeout: Duration,
    pub warmup: bool,
}

/// Runtime identity reported by the selected interpreter, not a qualification claim.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeIdentity {
    pub implementation: String,
    pub version: String,
    pub cache_tag: String,
    pub platform: String,
}

impl RuntimeIdentity {
    pub(crate) fn valid(&self) -> bool {
        self.implementation == "cpython"
            && [&self.version, &self.cache_tag, &self.platform]
                .iter()
                .all(|value| !value.is_empty() && value.len() <= 128)
    }
}

/// Preparation state is separate from the OS child process state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreparationPhase {
    Preparing,
    Ready,
    Active,
    Failed,
    Stopped,
}

/// Bounded snapshot for host/UI status and diagnostics.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PreparationStatus {
    pub phase: PreparationPhase,
    pub runtime: Option<RuntimeIdentity>,
    pub source_sha256: String,
    pub preparation_ms: Option<u64>,
    pub diagnostic: String,
}

pub(crate) fn source_digest(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_PREPARED_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PREPARED_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "script exceeds 1 MiB",
        ));
    }
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}
