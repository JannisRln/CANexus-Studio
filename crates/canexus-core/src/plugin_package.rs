//! Experimental external package metadata and local, non-executing catalog.
//!
//! Only owner-selected, absolute directories are inspected. No library is
//! loaded, no process is started and no capability or trust is granted.
//! The caller must control directory writes; checks are not a sandbox or
//! race-resistant authorization against a hostile concurrent filesystem writer.

use crate::plugin_host::{
    Capabilities, Kind, Requirement, Version, CONTRACT_VERSION, MAX_ACTIONS, MAX_PAYLOAD_BYTES,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fmt,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub mod dependencies;
pub mod trust;

use dependencies::{Dependency, PlanError, MAX_DEPENDENCIES};

pub const SCHEMA_VERSION: u16 = 2;
pub const MANIFEST_FILE: &str = "plugin.json";
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_ROOTS: usize = 8;
pub const MAX_ENTRIES: usize = 256;
/// Largest number of project folders one plugin can register.
pub const MAX_PROJECT_FOLDERS: usize = 16;
const LOCK: &str = ".canexus-package-lock";
const STAGE_PREFIX: &str = ".canexus-stage-";
static NEXT_STAGE: AtomicU64 = AtomicU64::new(1);

/// Explicit target of a packaged native artifact, not proof of loadability.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum Target {
    #[serde(rename = "linux-x86_64")]
    LinuxX86_64,
    #[serde(rename = "linux-aarch64")]
    LinuxAarch64,
    #[serde(rename = "windows-x86_64")]
    WindowsX86_64,
    #[serde(rename = "windows-aarch64")]
    WindowsAarch64,
}

impl Target {
    #[must_use]
    pub const fn current() -> Option<Self> {
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Self::LinuxX86_64)
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            Some(Self::LinuxAarch64)
        } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            Some(Self::WindowsX86_64)
        } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
            Some(Self::WindowsAarch64)
        } else {
            None
        }
    }

    /// The only permitted artifact filename for this target.
    #[must_use]
    pub const fn filename(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "plugin-linux-x86_64.so",
            Self::LinuxAarch64 => "plugin-linux-aarch64.so",
            Self::WindowsX86_64 => "plugin-windows-x86_64.dll",
            Self::WindowsAarch64 => "plugin-windows-aarch64.dll",
        }
    }
}

/// SHA-256 digest encoded as exactly 64 lowercase hexadecimal characters.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Hash bytes using RustCrypto, not a bespoke cryptographic implementation.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    /// Strict canonical wire encoding; no alternate spellings are accepted.
    pub fn parse(hex: &str) -> Result<Self, Problem> {
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(Problem::InvalidDigest);
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| Problem::InvalidDigest)?;
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        Self::parse(&hex).map_err(|_| serde::de::Error::custom("invalid SHA-256 digest"))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub target: Target,
    pub size: u64,
    pub sha256: Sha256Digest,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub id: String,
    pub title: String,
    pub max_request_bytes: usize,
    pub max_reply_bytes: usize,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Protocol,
    Transport,
    Format,
    Panel,
    Automation,
}

impl From<Role> for Kind {
    fn from(role: Role) -> Self {
        match role {
            Role::Protocol => Self::Protocol,
            Role::Transport => Self::Transport,
            Role::Format => Self::Format,
            Role::Panel => Self::Panel,
            Role::Automation => Self::Automation,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclaredCapabilities {
    discover_capture: bool,
    read_capture_health: bool,
    receive_capture: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema_version: u16,
    id: String,
    version: Version,
    host_contract: u16,
    kind: Role,
    capabilities: DeclaredCapabilities,
    #[serde(default)]
    dependencies: Vec<Dependency>,
    actions: Vec<Action>,
    #[serde(default)]
    project_folders: Vec<String>,
    artifacts: Vec<Artifact>,
}

/// Owned, validated metadata. Not a grant, executable or ABI compatibility proof.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    id: String,
    version: Version,
    host_contract: u16,
    kind: Kind,
    capabilities: Capabilities,
    dependencies: Vec<Dependency>,
    actions: Vec<Action>,
    project_folders: Vec<String>,
    artifacts: Vec<Artifact>,
}

impl Manifest {
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub const fn version(&self) -> Version {
        self.version
    }

    #[must_use]
    pub const fn host_contract(&self) -> u16 {
        self.host_contract
    }

    #[must_use]
    pub const fn kind(&self) -> Kind {
        self.kind
    }

    #[must_use]
    pub const fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    #[must_use]
    pub fn dependencies(&self) -> &[Dependency] {
        &self.dependencies
    }

    #[must_use]
    pub fn actions(&self) -> &[Action] {
        &self.actions
    }

    /// Folder names below `canexus/` that the host creates with a new
    /// project. A registration grants no file access.
    #[must_use]
    pub fn project_folders(&self) -> &[String] {
        &self.project_folders
    }

    #[must_use]
    pub fn artifacts(&self) -> &[Artifact] {
        &self.artifacts
    }
}

/// Structured diagnostics with bounded categories, not untrusted error strings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Problem {
    Io(io::ErrorKind),
    NotAbsolute,
    NotDirectory,
    NotRegularFile,
    Link,
    ManifestTooLarge,
    MalformedManifest,
    UnsupportedSchema(u16),
    InvalidId,
    InvalidAction,
    InvalidDependency,
    InvalidProjectFolder,
    InvalidArtifact,
    InvalidDigest,
    DigestMismatch(Target),
    ManifestChanged,
    UnexpectedEntry,
    WrongDirectoryId,
    SizeMismatch,
    RootLimit,
    EntryLimit,
    DuplicateRoot,
    Locked,
    AlreadyInstalled,
    NotInstalled,
    VersionChanged,
    StageExhausted,
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// Strict portable lower-case ID: dotted, nonempty ASCII segments.
/// Reject Windows device aliases even on Linux.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.split('.').all(|segment| {
            !segment.is_empty()
                && segment.as_bytes()[0].is_ascii_alphanumeric()
                && segment.as_bytes()[segment.len() - 1].is_ascii_alphanumeric()
                && segment.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
                && !matches!(segment, "con" | "prn" | "aux" | "nul")
                && !segment
                    .strip_prefix("com")
                    .or_else(|| segment.strip_prefix("lpt"))
                    .is_some_and(|n| n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9'))
        })
}

/// One portable folder name below `canexus/`: 1-64 lower-case ASCII letters,
/// digits, `-` or `_`, starting with a letter. No path separators or dots.
pub fn valid_project_folder(name: &str) -> bool {
    name.len() <= 64
        && !name.contains('.')
        && name.starts_with(|first: char| first.is_ascii_lowercase())
        && valid_id(name)
}

/// Parses only the experimental schema; rejects unknown and duplicate fields.
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest, Problem> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(Problem::ManifestTooLarge);
    }
    #[derive(Deserialize)]
    struct Schema {
        schema_version: u16,
    }
    let schema: Schema = serde_json::from_slice(bytes).map_err(|_| Problem::MalformedManifest)?;
    if schema.schema_version != SCHEMA_VERSION {
        return Err(Problem::UnsupportedSchema(schema.schema_version));
    }
    let raw: RawManifest = serde_json::from_slice(bytes).map_err(|_| Problem::MalformedManifest)?;
    if raw.schema_version != SCHEMA_VERSION {
        return Err(Problem::UnsupportedSchema(raw.schema_version));
    }
    if !valid_id(&raw.id) {
        return Err(Problem::InvalidId);
    }
    if raw.dependencies.len() > MAX_DEPENDENCIES {
        return Err(Problem::InvalidDependency);
    }
    let mut dependencies = raw.dependencies;
    dependencies.sort_by(|left, right| left.requirement().id.cmp(right.requirement().id));
    let mut dependency_ids = BTreeSet::new();
    for dependency in &dependencies {
        dependency.validate()?;
        if !dependency_ids.insert(dependency.requirement().id) {
            return Err(Problem::InvalidDependency);
        }
    }
    drop(dependency_ids);
    if raw.actions.len() > MAX_ACTIONS {
        return Err(Problem::InvalidAction);
    }
    let mut ids = BTreeSet::new();
    for action in &raw.actions {
        if !valid_id(&action.id)
            || action.title.trim().is_empty()
            || action.title.len() > 256
            || action.title.chars().any(char::is_control)
            || action.max_request_bytes > MAX_PAYLOAD_BYTES
            || action.max_reply_bytes > MAX_PAYLOAD_BYTES
            || !ids.insert(action.id.as_str())
        {
            return Err(Problem::InvalidAction);
        }
    }
    let mut folders = BTreeSet::new();
    if raw.project_folders.len() > MAX_PROJECT_FOLDERS
        || !raw
            .project_folders
            .iter()
            .all(|name| valid_project_folder(name) && folders.insert(name.as_str()))
    {
        return Err(Problem::InvalidProjectFolder);
    }
    let mut targets = BTreeSet::new();
    if raw.artifacts.is_empty()
        || raw.artifacts.len() > 4
        || raw.artifacts.iter().any(|artifact| {
            artifact.size == 0
                || artifact.size > MAX_ARTIFACT_BYTES
                || !targets.insert(artifact.target)
        })
    {
        return Err(Problem::InvalidArtifact);
    }
    Ok(Manifest {
        id: raw.id,
        version: raw.version,
        host_contract: raw.host_contract,
        kind: raw.kind.into(),
        capabilities: Capabilities {
            discover_capture: raw.capabilities.discover_capture,
            read_capture_health: raw.capabilities.read_capture_health,
            receive_capture: raw.capabilities.receive_capture,
        },
        dependencies,
        actions: raw.actions,
        project_folders: raw.project_folders,
        artifacts: raw.artifacts,
    })
}

fn is_link(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT, including junctions.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn checked_metadata(path: &Path) -> Result<Metadata, Problem> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) {
        return Err(Problem::Link);
    }
    // Reject links and Windows junctions in the owner-selected path as well
    // as the leaf. This remains a preflight, not a race-proof open primitive.
    for ancestor in path.ancestors().skip(1).filter(|path| path.is_absolute()) {
        if is_link(&fs::symlink_metadata(ancestor)?) {
            return Err(Problem::Link);
        }
    }
    Ok(metadata)
}

fn directory(path: &Path) -> Result<PathBuf, Problem> {
    if !path.is_absolute() {
        return Err(Problem::NotAbsolute);
    }
    if !checked_metadata(path)?.is_dir() {
        return Err(Problem::NotDirectory);
    }
    Ok(fs::canonicalize(path)?)
}

fn regular(path: &Path) -> Result<Metadata, Problem> {
    let metadata = checked_metadata(path)?;
    if !metadata.is_file() {
        return Err(Problem::NotRegularFile);
    }
    Ok(metadata)
}

fn read_manifest(path: &Path) -> Result<Vec<u8>, Problem> {
    if regular(path)?.len() > MAX_MANIFEST_BYTES as u64 {
        return Err(Problem::ManifestTooLarge);
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Problem::NotRegularFile);
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(Problem::ManifestTooLarge);
    }
    Ok(bytes)
}

/// One inspected package. Paths are inventory data only, never load tokens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Package {
    directory: PathBuf,
    manifest: Manifest,
    manifest_digest: Sha256Digest,
}

impl Package {
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    #[must_use]
    pub const fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Digest of the exact on-disk manifest bytes, including formatting.
    #[must_use]
    pub const fn manifest_digest(&self) -> Sha256Digest {
        self.manifest_digest
    }

    /// Returns only a metadata compatibility result. A future loader must
    /// independently establish trust, identity and actual executable ABI.
    pub fn check(&self, requirement: Requirement<'_>, target: Target) -> Result<(), ResolveError> {
        if !valid_id(requirement.id)
            || requirement.id != self.manifest.id
            || requirement
                .maximum_exclusive
                .is_some_and(|maximum| maximum <= requirement.minimum)
        {
            return Err(ResolveError::InvalidRequirement);
        }
        let installed = self.manifest.version;
        if installed < requirement.minimum
            || requirement
                .maximum_exclusive
                .is_some_and(|maximum| installed >= maximum)
        {
            return Err(ResolveError::VersionMismatch { installed });
        }
        if self.manifest.host_contract != CONTRACT_VERSION {
            return Err(ResolveError::ContractMismatch {
                requested: self.manifest.host_contract,
                supported: CONTRACT_VERSION,
            });
        }
        if !self.manifest.artifacts.iter().any(|a| a.target == target) {
            return Err(ResolveError::UnsupportedTarget);
        }
        Ok(())
    }
}

fn inspect(directory: PathBuf, expected_id: Option<&str>) -> Result<Package, Problem> {
    let bytes = read_manifest(&directory.join(MANIFEST_FILE))?;
    let manifest = parse_manifest(&bytes)?;
    let manifest_digest = Sha256Digest::of(&bytes);
    if expected_id.is_some_and(|id| id != manifest.id) {
        return Err(Problem::WrongDirectoryId);
    }
    // Flat packages only. Unexpected files (including dependency DLLs) are
    // rejected rather than being copied or interpreted as additional content.
    let mut seen = 0;
    for item in fs::read_dir(&directory)? {
        let item = item?;
        seen += 1;
        if seen > 1 + manifest.artifacts.len() {
            return Err(Problem::UnexpectedEntry);
        }
        let name = item.file_name();
        if name != MANIFEST_FILE
            && !manifest
                .artifacts
                .iter()
                .any(|artifact| name == artifact.target.filename())
        {
            return Err(Problem::UnexpectedEntry);
        }
    }
    for artifact in &manifest.artifacts {
        let metadata = regular(&directory.join(artifact.target.filename()))?;
        if metadata.len() != artifact.size {
            return Err(Problem::SizeMismatch);
        }
    }
    Ok(Package {
        directory,
        manifest,
        manifest_digest,
    })
}

/// Inspect an explicitly selected source directory, regardless of folder name.
pub fn inspect_package(path: &Path) -> Result<Package, Problem> {
    inspect(directory(path)?, None)
}

/// One root entry including invalid or missing package metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub id: Option<String>,
    pub result: Result<Package, Problem>,
}

/// Fatal scanning errors discard the whole catalog, never return a partial
/// list that might hide a duplicate or an inaccessible root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanError {
    pub path: PathBuf,
    pub problem: Problem,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolveError {
    InvalidRequirement,
    Missing,
    Duplicate,
    InvalidPackage(Problem),
    VersionMismatch { installed: Version },
    ContractMismatch { requested: u16, supported: u16 },
    UnsupportedTarget,
}

/// Deterministic discovery snapshot. All entries are inactive/untrusted.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Catalog {
    entries: Vec<Entry>,
}

impl Catalog {
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Plan the complete external dependency graph without loading code.
    /// Built-in providers use the same planner with the common catalog.
    pub fn plan(
        &self,
        requirements: &[Requirement<'_>],
        target: Target,
    ) -> Result<Vec<&Package>, PlanError<ResolveError>> {
        dependencies::plan(requirements, |requirement| {
            self.resolve(requirement, target)
        })
    }

    /// Resolve exactly one ID across all roots. Even an invalid duplicate
    /// with the same directory ID blocks resolution; there is no fallback.
    pub fn resolve(
        &self,
        requirement: Requirement<'_>,
        target: Target,
    ) -> Result<&Package, ResolveError> {
        if !valid_id(requirement.id)
            || requirement
                .maximum_exclusive
                .is_some_and(|maximum| maximum <= requirement.minimum)
        {
            return Err(ResolveError::InvalidRequirement);
        }
        let mut matches = self
            .entries
            .iter()
            .filter(|entry| entry.id.as_deref() == Some(requirement.id));
        let entry = matches.next().ok_or(ResolveError::Missing)?;
        if matches.next().is_some() {
            return Err(ResolveError::Duplicate);
        }
        let package = entry
            .result
            .as_ref()
            .map_err(|problem| ResolveError::InvalidPackage(*problem))?;
        package.check(requirement, target)?;
        Ok(package)
    }
}

fn check_unlocked(root: &Path) -> Result<(), Problem> {
    match fs::symlink_metadata(root.join(LOCK)) {
        Ok(_) => Err(Problem::Locked),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Scans only immediate children of explicitly supplied, existing roots.
/// No environment lookup, cwd fallback, recursive traversal or project writes.
pub fn discover(roots: &[PathBuf]) -> Result<Catalog, ScanError> {
    if roots.len() > MAX_ROOTS {
        return Err(ScanError {
            path: PathBuf::new(),
            problem: Problem::RootLimit,
        });
    }
    let mut canonical = BTreeSet::new();
    let mut entries = Vec::new();
    let mut count = 0;
    for root in roots {
        let fail = |problem| ScanError {
            path: root.clone(),
            problem,
        };
        let root = directory(root).map_err(fail)?;
        if !canonical.insert(root.clone()) {
            return Err(fail(Problem::DuplicateRoot));
        }
        check_unlocked(&root).map_err(fail)?;
        for item in fs::read_dir(&root).map_err(|e| fail(e.into()))? {
            let item = item.map_err(|e| fail(e.into()))?;
            count += 1;
            if count > MAX_ENTRIES {
                return Err(fail(Problem::EntryLimit));
            }
            let name = item.file_name();
            // The namespace is reserved for incomplete package operations.
            if name == LOCK {
                return Err(fail(Problem::Locked));
            }
            if name
                .to_str()
                .is_some_and(|name| name.starts_with(STAGE_PREFIX))
            {
                continue;
            }
            let path = item.path();
            let id = name.to_str().filter(|name| valid_id(name));
            let result = match id {
                Some(id) => directory(&path).and_then(|path| inspect(path, Some(id))),
                None => Err(Problem::InvalidId),
            };
            entries.push(Entry {
                path,
                id: id.map(str::to_owned),
                result,
            });
        }
        check_unlocked(&root).map_err(fail)?;
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Catalog { entries })
}

/// Cooperative owner-side writer lock. No automatic stale-lock stealing.
struct RootLock(PathBuf);

impl RootLock {
    fn acquire(root: &Path) -> Result<Self, Problem> {
        Self::acquire_named(root, LOCK)
    }

    fn acquire_named(root: &Path, name: &str) -> Result<Self, Problem> {
        let path = root.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => Ok(Self(path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(Problem::Locked),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for RootLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn unused_stage(root: &Path) -> Result<PathBuf, Problem> {
    for _ in 0..MAX_ENTRIES {
        let id = NEXT_STAGE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Problem::StageExhausted)?;
        let path = root.join(format!("{STAGE_PREFIX}{}-{id}", std::process::id()));
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(path),
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(Problem::StageExhausted)
}

/// Clean up only the five possible package files. Never recursively delete
/// arbitrary contents or follow a directory link.
fn cleanup(path: &Path) -> bool {
    if !checked_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    for name in [
        MANIFEST_FILE,
        Target::LinuxX86_64.filename(),
        Target::LinuxAarch64.filename(),
        Target::WindowsX86_64.filename(),
        Target::WindowsAarch64.filename(),
    ] {
        match fs::remove_file(path.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    fs::remove_dir(path).is_ok()
}

fn ensure_absent(path: &Path) -> Result<(), Problem> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(Problem::AlreadyInstalled),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), Problem> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn open_artifact(path: &Path, artifact: Artifact) -> Result<File, Problem> {
    if regular(path)?.len() != artifact.size {
        return Err(Problem::SizeMismatch);
    }
    let input = File::open(path)?;
    let metadata = input.metadata()?;
    if !metadata.is_file() || metadata.len() != artifact.size {
        return Err(Problem::SizeMismatch);
    }
    Ok(input)
}

/// Stream and validate a single declared artifact, without retaining its bytes.
fn verify_digest(path: &Path, artifact: Artifact) -> Result<(), Problem> {
    let mut input = open_artifact(path, artifact)?.take(artifact.size + 1);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 16 * 1024];
    let mut count = 0;
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        count += read as u64;
        hasher.update(&buffer[..read]);
    }
    if count != artifact.size {
        return Err(Problem::SizeMismatch);
    }
    if Sha256Digest(hasher.finalize().into()) != artifact.sha256 {
        return Err(Problem::DigestMismatch(artifact.target));
    }
    Ok(())
}

/// Reinspect against the exact manifest identity observed in the catalog.
fn refresh(package: &Package) -> Result<Package, Problem> {
    let current = inspect(directory(&package.directory)?, Some(package.manifest.id()))?;
    if current.manifest_digest != package.manifest_digest {
        return Err(Problem::ManifestChanged);
    }
    Ok(current)
}

/// Verify all declared artifact digests against the observed manifest.
/// No trust or permission is granted; the source can change after this call.
pub fn verify_integrity(package: &Package) -> Result<(), Problem> {
    let current = refresh(package)?;
    for artifact in current.manifest.artifacts() {
        verify_digest(
            &current.directory.join(artifact.target.filename()),
            *artifact,
        )?;
    }
    refresh(package)?;
    Ok(())
}

fn copy_artifact(source: &Path, destination: &Path, artifact: Artifact) -> Result<(), Problem> {
    let input = open_artifact(source, artifact)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    // Bound a growing or malformed source even after its metadata check.
    let copied = io::copy(&mut input.take(artifact.size + 1), &mut output)?;
    if copied != artifact.size {
        return Err(Problem::SizeMismatch);
    }
    output.sync_all()?;
    Ok(())
}

/// Installation failure, including a retained staging directory if cleanup
/// was unsuccessful. Such a directory is never a discovered package.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallError {
    pub problem: Problem,
    pub retained_stage: Option<PathBuf>,
}

impl From<Problem> for InstallError {
    fn from(problem: Problem) -> Self {
        Self {
            problem,
            retained_stage: None,
        }
    }
}

/// Copies a local flat package into an explicitly chosen existing root.
/// Does not overwrite, enable or load anything. Publishes by directory rename
/// only after validation. The owner must exclude non-cooperating writers.
pub fn install(root: &Path, source: &Path) -> Result<Package, InstallError> {
    let root = directory(root)?;
    let source = inspect_package(source)?;
    let _lock = RootLock::acquire(&root)?;
    let destination = root.join(source.manifest.id());
    ensure_absent(&destination)?;
    // Never create a package outside a discoverable bounded catalog.
    for (index, item) in fs::read_dir(&root).map_err(Problem::from)?.enumerate() {
        item.map_err(Problem::from)?;
        if index + 1 >= MAX_ENTRIES {
            return Err(Problem::EntryLimit.into());
        }
    }
    let stage = unused_stage(&root)?;
    fs::create_dir(&stage).map_err(Problem::from)?;
    let result = (|| {
        let mut package = populate_stage(&source, &stage)?;
        ensure_absent(&destination)?;
        fs::rename(&stage, &destination)?;
        package.directory = destination;
        Ok(package)
    })();
    result.map_err(|problem| InstallError {
        problem,
        retained_stage: if cleanup(&stage) { None } else { Some(stage) },
    })
}

/// Populate an empty private stage and verify every declared artifact using
/// the same bounded integrity verifier as package inspection.
fn populate_stage(source: &Package, stage: &Path) -> Result<Package, Problem> {
    let bytes = read_manifest(&source.directory.join(MANIFEST_FILE))?;
    if Sha256Digest::of(&bytes) != source.manifest_digest {
        return Err(Problem::ManifestChanged);
    }
    write_new(&stage.join(MANIFEST_FILE), &bytes)?;
    for artifact in source.manifest.artifacts() {
        let name = artifact.target.filename();
        copy_artifact(&source.directory.join(name), &stage.join(name), *artifact)?;
    }
    let package = inspect(stage.to_path_buf(), Some(source.manifest.id()))?;
    verify_integrity(&package)?;
    Ok(package)
}

/// A published replacement. A retained previous directory requires owner
/// inspection; it is not discovered as an installed plugin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Update {
    pub package: Package,
    pub retained_previous: Option<PathBuf>,
}

/// Failed update. If rollback itself failed, the old package is preserved
/// at `retained_previous`; never discard that directory automatically.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateError {
    pub problem: Problem,
    pub retained_stage: Option<PathBuf>,
    pub retained_previous: Option<PathBuf>,
    pub rollback_problem: Option<Problem>,
}

impl From<Problem> for UpdateError {
    fn from(problem: Problem) -> Self {
        Self {
            problem,
            retained_stage: None,
            retained_previous: None,
            rollback_problem: None,
        }
    }
}

/// Update a local package to a strictly newer numeric version, requiring
/// the exact previously observed manifest digest. Verify both releases
/// before retiring the old directory. Trust pins are never changed.
///
/// The owner must stop affected runtimes and exclude non-cooperating writers.
/// The cooperative root lock prevents concurrent package operations; a
/// process crash can leave a stale lock and private stages for owner recovery.
/// This is not a crash-durable filesystem transaction or an ABI check.
pub fn update(
    root: &Path,
    source: &Path,
    expected_manifest: Sha256Digest,
) -> Result<Update, UpdateError> {
    let root = directory(root)?;
    let source = inspect_package(source)?;
    let _lock = RootLock::acquire(&root)?;
    let destination = root.join(source.manifest.id());
    let previous = installed_package(&destination, source.manifest.id())?;
    if previous.manifest_digest != expected_manifest {
        return Err(Problem::ManifestChanged.into());
    }
    if source.manifest.version <= previous.manifest.version {
        return Err(Problem::VersionChanged.into());
    }
    verify_integrity(&previous)?;
    let stage = unused_stage(&root)?;
    let backup = unused_stage(&root)?;
    fs::create_dir(&stage).map_err(Problem::from)?;

    let prepared: Result<Package, Problem> = (|| {
        let package = populate_stage(&source, &stage)?;
        verify_integrity(&previous)?;
        Ok(package)
    })();
    let mut package = prepared.map_err(|problem| UpdateError {
        retained_stage: retain_if_cleanup_fails(&stage),
        ..UpdateError::from(problem)
    })?;
    if let Err(problem) = fs::rename(&destination, &backup) {
        return Err(UpdateError {
            retained_stage: retain_if_cleanup_fails(&stage),
            ..UpdateError::from(Problem::from(problem))
        });
    }

    publish_replacement(&stage, &destination, &backup, |from, to| {
        fs::rename(from, to)
    })?;
    package.directory = destination;
    Ok(Update {
        package,
        retained_previous: retain_if_cleanup_fails(&backup),
    })
}

fn retain_if_cleanup_fails(path: &Path) -> Option<PathBuf> {
    if cleanup(path) {
        None
    } else {
        Some(path.to_path_buf())
    }
}

/// Publish the already verified stage, or restore the old directory on failure.
/// The rename adapter permits deterministic failure-injection tests.
fn publish_replacement(
    stage: &Path,
    destination: &Path,
    backup: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), UpdateError> {
    let publish =
        ensure_absent(destination).and_then(|()| rename(stage, destination).map_err(Problem::from));
    if let Err(problem) = publish {
        let rollback = ensure_absent(destination)
            .and_then(|()| rename(backup, destination).map_err(Problem::from));
        return Err(UpdateError {
            problem,
            retained_stage: retain_if_cleanup_fails(stage),
            retained_previous: rollback.as_ref().err().map(|_| backup.to_path_buf()),
            rollback_problem: rollback.err(),
        });
    }
    Ok(())
}

fn installed_package(path: &Path, id: &str) -> Result<Package, Problem> {
    let path = match directory(path) {
        Err(Problem::Io(io::ErrorKind::NotFound)) => return Err(Problem::NotInstalled),
        result => result?,
    };
    inspect(path, Some(id))
}

/// Removal first retires a validated package from discovery by rename.
/// If cleanup fails, the retired path is returned for owner inspection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Removal {
    pub retained_stage: Option<PathBuf>,
}

/// Remove exactly the expected version, never an arbitrary path. Does not
/// stop any live runtime: package execution is not implemented here.
pub fn uninstall(root: &Path, id: &str, expected: Version) -> Result<Removal, Problem> {
    uninstall_checked(root, id, expected, None)
}

/// Remove only the exact version and manifest identity reviewed by the owner.
/// No native runtime is stopped and no trust pin is revoked by this operation.
pub fn uninstall_exact(
    root: &Path,
    id: &str,
    expected: Version,
    expected_manifest: Sha256Digest,
) -> Result<Removal, Problem> {
    uninstall_checked(root, id, expected, Some(expected_manifest))
}

fn uninstall_checked(
    root: &Path,
    id: &str,
    expected: Version,
    expected_manifest: Option<Sha256Digest>,
) -> Result<Removal, Problem> {
    if !valid_id(id) {
        return Err(Problem::InvalidId);
    }
    let root = directory(root)?;
    let _lock = RootLock::acquire(&root)?;
    let path = root.join(id);
    let package = installed_package(&path, id)?;
    if package.manifest.version != expected {
        return Err(Problem::VersionChanged);
    }
    if expected_manifest.is_some_and(|digest| digest != package.manifest_digest) {
        return Err(Problem::ManifestChanged);
    }
    let stage = unused_stage(&root)?;
    fs::rename(path, &stage)?;
    Ok(Removal {
        retained_stage: retain_if_cleanup_fails(&stage),
    })
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn failed_publication_restores_previous_or_retains_it_on_rollback_failure() {
        let root = std::env::temp_dir().join(format!(
            "canexus-update-rollback-{}-{}",
            std::process::id(),
            NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let stage = root.join("stage");
        let backup = root.join("backup");
        let destination = root.join("installed");
        fs::create_dir(&stage).unwrap();
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join(MANIFEST_FILE), b"previous").unwrap();

        let error = publish_replacement(&stage, &destination, &backup, |from, to| {
            if from == stage {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::rename(from, to)
            }
        })
        .unwrap_err();
        assert_eq!(error.problem, Problem::Io(io::ErrorKind::PermissionDenied));
        assert_eq!(error.rollback_problem, None);
        assert_eq!(error.retained_stage, None);
        assert_eq!(error.retained_previous, None);
        assert_eq!(
            fs::read(destination.join(MANIFEST_FILE)).unwrap(),
            b"previous"
        );

        fs::rename(&destination, &backup).unwrap();
        fs::create_dir(&stage).unwrap();
        let error = publish_replacement(&stage, &destination, &backup, |_, _| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(
            error.rollback_problem,
            Some(Problem::Io(io::ErrorKind::PermissionDenied))
        );
        assert_eq!(error.retained_previous.as_ref(), Some(&backup));
        assert_eq!(fs::read(backup.join(MANIFEST_FILE)).unwrap(), b"previous");
        assert!(!destination.exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
