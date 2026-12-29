//! Headless portable project loader for `canexus.toml` (DEV-029).
//!
//! Separates the portable [`ProjectDefinition`] from the [`ProjectInstance`]
//! (one opened file location, per ADR-006). Loading is read-only: it never
//! writes into the project directory, never consults the process working
//! directory and needs no Git metadata. Resource paths are resolved lexically
//! against the project file's directory. Project inputs reject linked path
//! components at discovery and again immediately before opening.

mod channel_map;
pub mod channel_ref;
pub mod computed_definition;
mod conflicts;
pub mod contract;
mod dbc_folder;
mod definition;
mod diagnostic;
pub mod discovery;
mod elf_artifact;
mod elf_watch;
mod expression;
mod file_merge;
mod files_watch;
pub mod generator_import;
pub mod generator_sequence;
mod input;
pub mod interactive_generator;
pub mod interactive_generator_binding;
mod local_firmware;
pub mod measurement_lists;
#[cfg(any(test, feature = "merge-test"))]
pub mod merge_test;
pub mod objects;
mod page_storage;
mod parse;
mod personal;
mod personal_files;
mod places;
mod plugin_requirements;
mod project_folders;
mod revision;
pub mod trigger_definition;
mod widget_objects;
pub mod widget_payload;
mod workspace;
mod workspace_commands;
mod workspace_save;
pub mod xcp_context;
pub mod xcp_conversions;
pub mod xcp_dataset;
pub mod xcp_ecu;
pub mod xcp_labels;
pub mod xcp_limits;

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use canexus_core::project_path::{ProjectPathContext, ProjectPathError};

pub use channel_map::{
    ChannelState, DeviceSelector, LocalChannelMap, MapError, ProjectKey, ResolvedChannel,
    MAP_SCHEMA_VERSION, MAX_BACKEND_LEN, MAX_DEVICE_ID_LEN, MAX_MAPPED_PROJECTS,
    MAX_MAP_FILE_BYTES, MAX_PROJECT_KEY_LEN,
};
pub use conflicts::{ConflictChoices, FileConflict, Keep};
pub use definition::{
    insert_reference, ChannelDefinition, ChannelKind, ProjectDbcConfiguration, ProjectDefinition,
    ResourceKind, MAX_CHANNELS, MAX_CHANNEL_NAME_LEN, MAX_NAME_LEN, MAX_RESOURCES_PER_KIND,
    MAX_RESOURCE_LEN, SCHEMA_VERSION,
};
pub use diagnostic::{Diagnostic, DiagnosticCode, Severity};
pub use elf_artifact::{
    ElfArtifact, ElfArtifactError, ElfRevisionMonitor, PreparedElfCatalog, MAX_ELF_BYTES,
};
pub use elf_watch::{ElfWatchError, ElfWatchWorker, MAX_WATCHED_ELFS};
pub use file_merge::{merge_file_versions, FileMerge};
pub use files_watch::{ProjectFileChange, ProjectFileState, ProjectFilesWatch};
pub use input::ProjectInput;
pub use local_firmware::set_local_elf;
use local_firmware::LocalFirmware;
pub use page_storage::new_workspace_id;
pub use parse::{
    parse_definition, valid_channel_name, validate_channel_definitions, DATA_BITRATE_RANGE,
    NOMINAL_BITRATE_RANGE,
};
pub use personal::{PersonalChange, PersonalView, Provider};
pub use personal_files::LOCAL as PERSONAL_FOLDER;
pub use plugin_requirements::{
    PluginRequirement, PluginRequirementError, PluginRequirements, PluginResolution, PluginState,
    PreparePluginError, MAX_PROJECT_PLUGINS,
};
pub use project_folders::{
    create_project_folders, standard_folders, ProjectFolderError, PROJECT_FOLDER_ROOT,
};
pub use revision::{
    FileRevision, ResourceChange, ResourceRevision, ResourceWatch, RevisionedInput,
};

pub use workspace::{
    valid_page_name, DockAxis, DockNode, DockSplit, FloatingGroup, RestoreAnchor, WidgetInstance,
    WorkspaceDefinition, WorkspacePage, MAX_WORKSPACE_PAGES, MAX_WORKSPACE_WIDGETS,
    WORKSPACE_SCHEMA_VERSION,
};

pub use workspace_commands::WorkspaceCommand;
pub use workspace_save::{
    ManifestWatch, ProjectDirtyState, ProjectFileAction, ProjectFileOutcome, ProjectSaveDraft,
    ProjectSaveReport, WorkspaceEdit, WorkspaceSaveError, WorkspaceSaveOutcome,
};

/// Largest accepted project file in bytes (1 MiB).
pub const MAX_PROJECT_FILE_BYTES: u64 = 1_048_576;

/// Hard failure: the project cannot be opened at all.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoadError {
    /// The project file location is not absolute or is ambiguous.
    InvalidLocation(ProjectPathError),
    /// Reading the file failed.
    Io {
        /// Underlying error class.
        kind: io::ErrorKind,
        /// Operating-system message.
        message: String,
    },
    /// The file exceeds [`MAX_PROJECT_FILE_BYTES`].
    TooLarge {
        /// The enforced limit in bytes.
        limit: u64,
    },
    /// The file is not valid UTF-8.
    NotUtf8,
    /// TOML syntax error; line and column are 1-based.
    Parse {
        /// 1-based line.
        line: usize,
        /// 1-based column in characters.
        column: usize,
        /// Parser message.
        message: String,
    },
    /// The file was written by a newer schema; refused, never rewritten.
    NewerSchema {
        /// Version found in the file.
        found: i64,
        /// Newest version this build supports.
        supported: u32,
    },
    /// Structurally invalid document (missing or mistyped required key).
    Schema {
        /// Dotted key path.
        key_path: String,
        /// English explanation.
        message: String,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLocation(error) => write!(f, "invalid project file location: {error:?}"),
            Self::Io { message, .. } => write!(f, "cannot read project file: {message}"),
            Self::TooLarge { limit } => write!(f, "project file exceeds {limit} bytes"),
            Self::NotUtf8 => f.write_str("project file is not valid UTF-8"),
            Self::Parse {
                line,
                column,
                message,
            } => write!(f, "TOML error at line {line}, column {column}: {message}"),
            Self::NewerSchema { found, supported } => write!(
                f,
                "schema_version {found} is newer than the supported {supported}; refusing to open"
            ),
            Self::Schema { key_path, message } => write!(f, "{key_path}: {message}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// Runtime identity of one opened project file location.
#[derive(Clone, Debug)]
pub struct ProjectInstance {
    project_file: PathBuf,
    context: ProjectPathContext,
    elf_cache: std::sync::Arc<elf_artifact::ElfCache>,
}

// Runtime cache contents are not portable configuration or path identity.
impl PartialEq for ProjectInstance {
    fn eq(&self, other: &Self) -> bool {
        self.project_file == other.project_file && self.context == other.context
    }
}

impl Eq for ProjectInstance {}

impl ProjectInstance {
    /// Creates an instance for an absolute project file location. Performs no
    /// filesystem access.
    pub fn new(project_file: &Path) -> Result<Self, LoadError> {
        let context = ProjectPathContext::new(project_file).map_err(LoadError::InvalidLocation)?;
        Ok(Self {
            project_file: project_file.to_path_buf(),
            context,
            elf_cache: std::sync::Arc::default(),
        })
    }

    /// Absolute location of the opened project file.
    #[must_use]
    pub fn project_file(&self) -> &Path {
        &self.project_file
    }

    /// Path context used for all resource resolution of this instance.
    #[must_use]
    pub fn context(&self) -> &ProjectPathContext {
        &self.context
    }

    /// Creates a project-scoped input from a portable resource expression.
    /// No filesystem access occurs until inspection or opening.
    pub fn input(&self, expression: &str) -> Result<ProjectInput, DiagnosticCode> {
        let path = expression::resolve(self.context(), expression).map_err(|error| error.code)?;
        Ok(ProjectInput::new(path))
    }
}

/// Result of inspecting a resolved path on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceStatus {
    /// A regular file exists.
    Present,
    /// Nothing exists at the path.
    Missing,
    /// The path exists but is not a regular file.
    NotAFile,
    /// The path could not be inspected.
    Unreadable,
}

/// A resource whose expression resolved inside the project directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedResource {
    /// Resource kind.
    pub kind: ResourceKind,
    /// Index within the kind, explicit resources first, then discovered files.
    pub index: usize,
    /// Expression as saved in the file.
    pub expression: String,
    /// Absolute, lexically normalized path.
    pub path: PathBuf,
    /// Whether the path is one of this computer ([`set_local_elf`]) instead
    /// of the one that `expression` names.
    pub personal: bool,
    /// Existence check result at load time.
    pub status: ResourceStatus,
    /// Metadata revision observed together with the load-time status.
    pub revision: ResourceRevision,
}

impl ResolvedResource {
    /// Whether the file lies outside the folder of the project, so that a
    /// copy of the project does not contain it (REQ-PROJ-008).
    #[must_use]
    pub fn is_outside(&self, instance: &ProjectInstance) -> bool {
        !self.personal && !self.path.starts_with(instance.context().project_dir())
    }
}

/// A successfully opened project. May still carry diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedProject {
    /// Offline modular objects, isolated to this manifest.
    pub objects: objects::Catalog,
    /// The opened file location and its path context.
    pub instance: ProjectInstance,
    /// The portable configuration as written.
    pub definition: ProjectDefinition,
    /// Resources that resolved; failures appear only in `diagnostics`.
    pub resources: Vec<ResolvedResource>,
    /// Measurement lists that this computer has on or off.
    pub active_lists: measurement_lists::ActiveLists,
    /// All findings, in deterministic order.
    pub diagnostics: Vec<Diagnostic>,
}

impl LoadedProject {
    /// DBC files found in the project folder without a manifest reference.
    pub fn discovered_dbcs(&self) -> impl Iterator<Item = &ResolvedResource> {
        let explicit = self
            .definition
            .resources
            .get(&ResourceKind::Dbc)
            .map_or(0, Vec::len);
        self.resources
            .iter()
            .filter(move |entry| entry.kind == ResourceKind::Dbc && entry.index >= explicit)
    }

    /// Adopt a worker-observed ELF metadata revision without reloading the
    /// project or changing configuration. The caller revokes old bindings
    /// before publishing this observation. Actual file use still verifies
    /// the scoped input on a worker.
    pub fn accept_elf_revision(&mut self, change: &ResourceChange) -> bool {
        if change.kind != ResourceKind::Elf || change.baseline == change.current {
            return false;
        }
        let Some(resource) = self.resources.iter_mut().find(|resource| {
            resource.kind == ResourceKind::Elf
                && resource.index == change.index
                && resource.revision == change.baseline
        }) else {
            return false;
        };
        resource.revision = change.current;
        resource.status = change.current.status();
        let key = format!("resources.elf[{}]", resource.index);
        self.diagnostics.retain(|diagnostic| {
            diagnostic.key_path != key
                || !matches!(
                    diagnostic.code,
                    DiagnosticCode::MissingResource
                        | DiagnosticCode::NotAFile
                        | DiagnosticCode::Unreadable
                )
        });
        if let Some((code, message)) = resource_status_error(resource.status) {
            self.diagnostics.push(Diagnostic::new(
                Severity::Error,
                code,
                key,
                format!("`{}`: {message}", resource.expression),
            ));
        }
        true
    }

    /// True only if saving [`ProjectDefinition::to_toml_string`] over the
    /// loaded file would drop no data: no unknown key, rejected channel or
    /// skipped/invalid entry was dropped while parsing. Missing files or bad
    /// resource paths do not matter: their expressions are kept verbatim.
    ///
    /// This does NOT mean the file stays byte-identical: comments and manual
    /// formatting are rewritten into the canonical layout. Use
    /// [`Self::is_canonical`] to decide whether a no-op save may be skipped
    /// (REQ-PATH-010).
    /// True if `original_text` (the loaded file content) is exactly what the
    /// serializer would write, so saving an unchanged project produces no diff.
    /// Callers should skip writing when the definition is unchanged and this
    /// is false, instead of reformatting a hand-written file (REQ-PATH-010).
    #[must_use]
    pub fn is_canonical(&self, original_text: &str) -> bool {
        self.definition.to_toml_string() == original_text
    }

    #[must_use]
    pub fn can_save_without_dropping_data(&self) -> bool {
        !self.diagnostics.iter().any(|d| {
            matches!(
                d.code,
                DiagnosticCode::UnknownKey
                    | DiagnosticCode::UnsupportedChannelType
                    | DiagnosticCode::InvalidBitrate
                    | DiagnosticCode::InvalidValue
            )
        })
    }

    /// True when no diagnostic has [`Severity::Error`].
    #[must_use]
    pub fn is_clean_of_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .all(|diagnostic| diagnostic.severity != Severity::Error)
    }
}

/// Resolves every resource independently; one failure never blocks the rest
/// (REQ-PATH-012). Read-only.
#[must_use]
pub fn resolve_resources(
    instance: &ProjectInstance,
    definition: &ProjectDefinition,
) -> (Vec<ResolvedResource>, Vec<Diagnostic>) {
    resolve_lists(instance, &definition.resources, &LocalFirmware::default())
}

fn resource_status_error(status: ResourceStatus) -> Option<(DiagnosticCode, &'static str)> {
    match status {
        ResourceStatus::Present => None,
        ResourceStatus::Missing => Some((DiagnosticCode::MissingResource, "file not found")),
        ResourceStatus::NotAFile => Some((DiagnosticCode::NotAFile, "not a regular file")),
        ResourceStatus::Unreadable => Some((DiagnosticCode::Unreadable, "cannot inspect file")),
    }
}

fn resolve_lists(
    instance: &ProjectInstance,
    resources: &std::collections::BTreeMap<ResourceKind, Vec<String>>,
    local: &LocalFirmware,
) -> (Vec<ResolvedResource>, Vec<Diagnostic>) {
    let mut resolved = Vec::new();
    let mut diagnostics = Vec::new();
    for kind in ResourceKind::ALL {
        let Some(list) = resources.get(&kind) else {
            continue;
        };
        for (index, expression) in list.iter().enumerate() {
            let key_path = format!("resources.{}[{index}]", kind.key());
            let path = match expression::resolve(instance.context(), expression) {
                Ok(path) => path,
                Err(error) => {
                    diagnostics.push(Diagnostic::new(
                        Severity::Error,
                        error.code,
                        key_path,
                        format!("`{expression}`: {}", error.message),
                    ));
                    continue;
                }
            };
            let own = (kind == ResourceKind::Elf)
                .then(|| local.path(instance, expression))
                .flatten();
            let (path, personal) = match own {
                Some(Ok(own)) => (own, true),
                Some(Err(problem)) => {
                    diagnostics.push(problem);
                    (path, false)
                }
                None => (path, false),
            };
            let revision = ProjectInput::new(path.clone()).revision();
            let status = revision.status();
            if let Some((code, text)) = resource_status_error(status) {
                diagnostics.push(Diagnostic::new(
                    Severity::Error,
                    code,
                    key_path,
                    if personal {
                        format!("`{expression}`: {text}: {}", path.display())
                    } else {
                        format!("`{expression}`: {text}")
                    },
                ));
            }
            resolved.push(ResolvedResource {
                kind,
                index,
                expression: expression.clone(),
                path,
                personal,
                status,
                revision,
            });
        }
    }
    (resolved, diagnostics)
}

/// Opens the project file at the absolute location `path`.
///
/// Read-only; bounded by [`MAX_PROJECT_FILE_BYTES`]. A relative `path` is
/// rejected instead of being completed from the process working directory.
/// Only regular files are read (no blocking on FIFOs or devices).
pub fn load(path: &Path) -> Result<LoadedProject, LoadError> {
    let text = read_project_text(path)?;
    load_str(path, &text)
}

fn read_project_text(path: &Path) -> Result<String, LoadError> {
    ProjectInstance::new(path)?;
    let io_error = |error: io::Error| LoadError::Io {
        kind: error.kind(),
        message: error.to_string(),
    };
    let metadata = fs::symlink_metadata(path).map_err(io_error)?;
    if input::is_link(&metadata) {
        return Err(LoadError::Io {
            kind: io::ErrorKind::PermissionDenied,
            message: "linked project files are not allowed".to_owned(),
        });
    }
    if !metadata.is_file() {
        return Err(LoadError::Io {
            kind: io::ErrorKind::InvalidInput,
            message: "project file is not a regular file".to_owned(),
        });
    }
    if metadata.len() > MAX_PROJECT_FILE_BYTES {
        return Err(LoadError::TooLarge {
            limit: MAX_PROJECT_FILE_BYTES,
        });
    }
    let file = fs::File::open(path).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.take(MAX_PROJECT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_PROJECT_FILE_BYTES {
        return Err(LoadError::TooLarge {
            limit: MAX_PROJECT_FILE_BYTES,
        });
    }
    String::from_utf8(bytes).map_err(|_| LoadError::NotUtf8)
}

/// Loads project text already obtained by the caller (for example an
/// unsaved editor buffer) as if it were the file at `project_file`.
///
/// Shares all parsing and resolution with [`load`]; the text size is bounded
/// by [`MAX_PROJECT_FILE_BYTES`] as well.
pub fn load_str(project_file: &Path, text: &str) -> Result<LoadedProject, LoadError> {
    open_with_store(project_file, text).map(|(loaded, _)| loaded)
}

fn open_with_store(
    project_file: &Path,
    text: &str,
) -> Result<(LoadedProject, page_storage::PageStore), LoadError> {
    let instance = ProjectInstance::new(project_file)?;
    let (mut definition, mut diagnostics) = bounded_definition(text)?;
    let pages = page_storage::PageStore::scan(
        project_file,
        definition.discovery.roots(discovery::Kind::Pages),
    )?;
    let (workspace, problems) = pages.open()?;
    definition.workspace = workspace;
    diagnostics.extend(problems);
    Ok((
        resolve_definition(instance, definition, diagnostics)?,
        pages,
    ))
}

fn bounded_definition(text: &str) -> Result<(ProjectDefinition, Vec<Diagnostic>), LoadError> {
    if text.len() as u64 > MAX_PROJECT_FILE_BYTES {
        return Err(LoadError::TooLarge {
            limit: MAX_PROJECT_FILE_BYTES,
        });
    }
    parse_definition(text)
}

fn load_str_with_pages(
    project_file: &Path,
    text: &str,
    workspace: Option<WorkspaceDefinition>,
) -> Result<LoadedProject, LoadError> {
    let instance = ProjectInstance::new(project_file)?;
    let (mut definition, diagnostics) = bounded_definition(text)?;
    definition.workspace = workspace;
    resolve_definition(instance, definition, diagnostics)
}

fn resolve_definition(
    instance: ProjectInstance,
    definition: ProjectDefinition,
    mut diagnostics: Vec<Diagnostic>,
) -> Result<LoadedProject, LoadError> {
    let project_file = instance.project_file();
    let (objects, mut lists) = objects::Catalog::read(project_file, &definition)?;
    diagnostics.extend(dbc_folder::extend(
        &instance,
        lists.entry(ResourceKind::Dbc).or_default(),
    ));
    let (local, local_problems) = LocalFirmware::load(project_file);
    diagnostics.extend(local_problems);
    let active_lists = measurement_lists::ActiveLists::load(project_file).unwrap_or_else(|error| {
        diagnostics.push(Diagnostic::new(
            Severity::Warning,
            DiagnosticCode::LocalMeasurements,
            "canexus/local/measurements.toml",
            format!("{error}; the default of the project is used"),
        ));
        measurement_lists::ActiveLists::default()
    });
    let (resources, resource_diagnostics) = resolve_lists(&instance, &lists, &local);
    diagnostics.extend(resource_diagnostics);
    Ok(LoadedProject {
        objects,
        instance,
        definition,
        resources,
        active_lists,
        diagnostics,
    })
}
