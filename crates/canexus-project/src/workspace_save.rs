//! Explicit, optimistic workspace-only manifest updates (REQ-PROJ-011).

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use toml_edit::DocumentMut;

use crate::{
    load_str, parse_definition, read_project_text, LoadError, LoadedProject, WorkspaceDefinition,
    MAX_PROJECT_FILE_BYTES,
};

/// Whether the save changed the file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceSaveOutcome {
    Unchanged,
    Updated,
}

/// A failed explicit save. The previous manifest is not deliberately replaced.
#[derive(Debug)]
pub enum WorkspaceSaveError {
    Load(LoadError),
    Conflict,
    Edit(String),
    Io(io::Error),
}

impl fmt::Display for WorkspaceSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(error) => write!(f, "{error}"),
            Self::Conflict => f.write_str("project changed on disk; reload before saving"),
            Self::Edit(message) => write!(f, "cannot edit project workspace: {message}"),
            Self::Io(error) => write!(f, "cannot save project workspace: {error}"),
        }
    }
}

impl std::error::Error for WorkspaceSaveError {}

impl From<LoadError> for WorkspaceSaveError {
    fn from(error: LoadError) -> Self {
        Self::Load(error)
    }
}

impl From<io::Error> for WorkspaceSaveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// An explicit edit session retaining the exact opened manifest bytes.
///
/// Opening does not write. Saves replace only the workspace section using a
/// format-preserving TOML editor and a synced same-directory temporary file.
/// The optimistic byte check detects ordinary external edits, not an
/// adversarial replacement racing the final rename. Concurrent writers must
/// coordinate externally; this is not a filesystem sandbox or cross-process lock.
///
/// Call on a worker, not a GUI thread.
#[derive(Clone, Debug)]
pub struct WorkspaceEdit {
    path: PathBuf,
    original: String,
    workspace: Option<WorkspaceDefinition>,
}

impl WorkspaceEdit {
    /// Opens and validates a bounded existing manifest at an absolute path.
    pub fn open(path: &Path) -> Result<Self, LoadError> {
        let original = read_project_text(path)?;
        let (definition, _) = parse_definition(&original)?;
        Ok(Self {
            path: path.to_path_buf(),
            original,
            workspace: definition.workspace,
        })
    }

    /// Opens the project and its edit session from the same exact manifest bytes.
    /// Resource resolution and manifest parsing both occur on the caller's worker.
    pub fn open_project(path: &Path) -> Result<(LoadedProject, Self), LoadError> {
        let original = read_project_text(path)?;
        let project = load_str(path, &original)?;
        let editor = Self {
            path: path.to_path_buf(),
            original,
            workspace: project.definition.workspace.clone(),
        };
        Ok((project, editor))
    }

    /// The currently loaded workspace, if present.
    #[must_use]
    pub fn workspace(&self) -> Option<&WorkspaceDefinition> {
        self.workspace.as_ref()
    }

    /// Saves only the layout; `None` removes the workspace section.
    pub fn save(
        &mut self,
        workspace: Option<&WorkspaceDefinition>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        if workspace == self.workspace.as_ref() {
            return Ok(WorkspaceSaveOutcome::Unchanged);
        }

        let edited = edit_document(&self.original, workspace)?;
        if edited.len() as u64 > MAX_PROJECT_FILE_BYTES {
            return Err(LoadError::TooLarge {
                limit: MAX_PROJECT_FILE_BYTES,
            }
            .into());
        }

        // Independently verify the generated manifest before touching disk.
        let (definition, _) = parse_definition(&edited)?;
        if definition.workspace.as_ref() != workspace {
            return Err(WorkspaceSaveError::Edit(
                "workspace round-trip failed".into(),
            ));
        }
        if without_workspace(&self.original)? != without_workspace(&edited)? {
            return Err(WorkspaceSaveError::Edit(
                "unrelated project data would change".into(),
            ));
        }

        let parent = self
            .path
            .parent()
            .ok_or_else(|| WorkspaceSaveError::Edit("missing parent directory".into()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(edited.as_bytes())?;
        let metadata = fs::symlink_metadata(&self.path)?;
        if crate::input::is_link(&metadata) || !metadata.is_file() {
            return Err(WorkspaceSaveError::Conflict);
        }
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
        temporary.as_file().sync_all()?;

        // Minimize the race window after preparation.
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        temporary.persist(&self.path).map_err(|error| error.error)?;
        #[cfg(unix)]
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }

        self.original = edited;
        self.workspace = workspace.cloned();
        Ok(WorkspaceSaveOutcome::Updated)
    }
}

fn without_workspace(text: &str) -> Result<toml::Table, WorkspaceSaveError> {
    let mut table: toml::Table = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .parse()
        .map_err(|error: toml::de::Error| WorkspaceSaveError::Edit(error.to_string()))?;
    table.remove("workspace");
    Ok(table)
}

fn edit_document(
    original: &str,
    workspace: Option<&WorkspaceDefinition>,
) -> Result<String, WorkspaceSaveError> {
    let bom = original.starts_with('\u{feff}');
    let mut document: DocumentMut = original
        .strip_prefix('\u{feff}')
        .unwrap_or(original)
        .parse()
        .map_err(|error: toml_edit::TomlError| WorkspaceSaveError::Edit(error.to_string()))?;
    document.as_table_mut().remove("workspace");
    if let Some(workspace) = workspace {
        let mut text = String::new();
        workspace.write_toml(&mut text);
        let mut replacement: DocumentMut = text
            .parse()
            .map_err(|error: toml_edit::TomlError| WorkspaceSaveError::Edit(error.to_string()))?;
        let item = replacement
            .as_table_mut()
            .remove("workspace")
            .ok_or_else(|| WorkspaceSaveError::Edit("missing generated workspace".into()))?;
        document.as_table_mut().insert("workspace", item);
    }
    let edited = document.to_string();
    Ok(if bom {
        format!("\u{feff}{edited}")
    } else {
        edited
    })
}
