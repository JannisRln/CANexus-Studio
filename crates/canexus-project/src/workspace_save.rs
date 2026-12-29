//! Explicit project page and logical-channel updates (DEV-029).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use toml_edit::{value, Item, Table, TableLike};

use crate::page_storage::{edited_text, insert_sorted, parse_edit, writer_lock, PageStore};

use crate::conflicts::Resolver;
use crate::{
    load_str_with_pages, parse_definition, read_project_text, validate_channel_definitions,
    ChannelDefinition, ConflictChoices, FileConflict, LoadError, LoadedProject,
    ProjectDbcConfiguration, WorkspaceDefinition, MAX_PROJECT_FILE_BYTES,
};

/// Most conflicts that the text of an error names.
const MAX_LISTED: usize = 4;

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
    /// Values changed differently here and on disk. Nothing was written. Save
    /// again with a decision for each one.
    Conflicts(Vec<FileConflict>),
    Edit(String),
    Io(io::Error),
}

impl fmt::Display for WorkspaceSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(error) => write!(f, "{error}"),
            Self::Conflict => f.write_str("project changed on disk; reload before saving"),
            Self::Conflicts(conflicts) => {
                f.write_str("changed here and on disk: ")?;
                for (index, conflict) in conflicts.iter().take(MAX_LISTED).enumerate() {
                    write!(f, "{}{conflict}", if index == 0 { "" } else { ", " })?;
                }
                if conflicts.len() > MAX_LISTED {
                    write!(f, " and {} more", conflicts.len() - MAX_LISTED)?;
                }
                Ok(())
            }
            Self::Edit(message) => write!(f, "cannot edit project configuration: {message}"),
            Self::Io(error) => write!(f, "cannot save project configuration: {error}"),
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

/// Portable configuration submitted to the single project save operation.
///
/// Omitted manifest sections are retained. The workspace is a full snapshot:
/// `None` means a project without pages, not an omitted participant.
#[derive(Clone, Debug)]
pub struct ProjectSaveDraft {
    /// Complete portable workspace, including pending page renames.
    pub workspace: Option<WorkspaceDefinition>,
    /// Changed logical channel configuration, if submitted.
    pub channels: Option<BTreeMap<String, ChannelDefinition>>,
    /// Changed project-local Python source references, if submitted.
    pub scripts: Option<Vec<String>>,
    /// Changed shared DBC library and ordered channel assignments, if submitted.
    pub dbcs: Option<ProjectDbcConfiguration>,
}

/// Dirty objects relative to the retained save baseline.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectDirtyState {
    /// Added, removed or modified page identities, excluding local selection.
    pub pages: Vec<String>,
    /// Whether the ordered list of page identities changed.
    pub page_order: bool,
    /// Added, removed or modified logical channel identities.
    pub channels: Vec<String>,
    /// Whether the ordered Python reference list changed.
    pub scripts: bool,
    /// Whether the DBC priority list or a DBC channel scope changed.
    pub dbcs: bool,
}

impl ProjectDirtyState {
    /// Whether any submitted portable project object differs from its baseline.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        !self.pages.is_empty()
            || self.page_order
            || !self.channels.is_empty()
            || self.scripts
            || self.dbcs
    }
}

/// Operation completed for one portable project file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectFileAction {
    /// A new file was published without replacing an existing file.
    Created,
    /// An existing file was replaced.
    Updated,
    /// An existing file was removed.
    Removed,
}

/// Actual publication attempt for a portable project file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectFileOutcome {
    /// Project-relative display path; no checkout-specific absolute path.
    pub relative_path: String,
    /// Completed operation or the failure message for this attempt.
    pub result: Result<ProjectFileAction, String>,
}

/// Publication results for the manifest and the independently stored pages.
///
/// A page failure does not roll back an already published manifest. Retain
/// the editor and original submitted page draft for retry, including when a
/// page failure reports that no files were published.
#[derive(Debug)]
pub struct ProjectSaveReport {
    /// Outcome of the combined channel and script manifest edit.
    pub manifest: WorkspaceSaveOutcome,
    /// Whether the manifest on disk has values that this session does not know,
    /// because they were changed outside of it. A reload adopts them.
    pub manifest_stale: bool,
    /// Actual changed-file publication attempts, in publication order.
    /// No-op files and externally refreshed files are not included.
    pub files: Vec<ProjectFileOutcome>,
    /// Prepared resource metadata for submitted script references, if any.
    /// Available even if subsequent page publication fails.
    pub script_project: Option<LoadedProject>,
    /// Prepared resource metadata after a changed DBC list or scope, if any.
    pub dbc_project: Option<LoadedProject>,
    /// Outcome of the page publication, including conflicts or partial writes.
    pub pages: Result<WorkspaceSaveOutcome, WorkspaceSaveError>,
}

/// Everything a save publishes, checked before the first write.
struct PreparedSave {
    /// Manifest on disk.
    current: String,
    /// Manifest as this session knows it.
    edited: String,
    /// Manifest to write.
    target: String,
    manifest_stale: bool,
    script_project: Option<LoadedProject>,
    dbc_project: Option<LoadedProject>,
}

impl ProjectSaveReport {
    /// Whether every participant completed successfully.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.pages.is_ok()
    }
}

/// Read-only snapshot of the exact root manifest retained by an edit session.
///
/// Compare on a worker using the existing bounded manifest reader. Observing
/// a change neither updates the editor baseline nor publishes project files.
#[derive(Clone, Debug)]
pub struct ManifestWatch {
    path: PathBuf,
    baseline: String,
}

impl ManifestWatch {
    /// Reports any byte change, including comments and formatting.
    ///
    /// An unavailable, linked, oversized or non-UTF-8 manifest is an error,
    /// not an unchanged observation. This performs filesystem I/O.
    pub fn changed(&self) -> Result<bool, LoadError> {
        Ok(read_project_text(&self.path)? != self.baseline)
    }
}

/// An explicit edit session retaining the exact opened manifest bytes.
///
/// Opening does not write. Saves replace only the selected section using a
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
    pages: PageStore,
}

impl WorkspaceEdit {
    /// Opens and validates a bounded existing manifest at an absolute path.
    pub fn open(path: &Path) -> Result<Self, LoadError> {
        let original = read_project_text(path)?;
        let pages = PageStore::from_manifest(path, &original)?;
        Ok(Self {
            path: path.to_path_buf(),
            original,
            workspace: pages.model()?,
            pages,
        })
    }

    /// Opens the project and its edit session from the same exact manifest bytes.
    /// Resource resolution and manifest parsing both occur on the caller's worker.
    pub fn open_project(path: &Path) -> Result<(LoadedProject, Self), LoadError> {
        let original = read_project_text(path)?;
        let (project, pages) = crate::open_with_store(path, &original)?;
        let editor = Self {
            path: path.to_path_buf(),
            original,
            workspace: project.definition.workspace.clone(),
            pages,
        };
        Ok((project, editor))
    }

    /// Captures the retained manifest baseline without filesystem access.
    #[must_use]
    pub fn manifest_watch(&self) -> ManifestWatch {
        ManifestWatch {
            path: self.path.clone(),
            baseline: self.original.clone(),
        }
    }

    /// Sets the decisions for conflicts that a save or [`Self::check`] listed.
    /// They are used up by the next successful save.
    pub fn resolve(&mut self, choices: ConflictChoices) {
        self.pages.resolve(choices);
    }

    /// Checks a draft against the files on disk like a save, without writing.
    pub fn check(&self, draft: &ProjectSaveDraft) -> Result<(), WorkspaceSaveError> {
        let _lock = writer_lock(&self.path)?;
        self.prepare(draft).map(|_| ())
    }

    /// The page files this session has read or written last.
    pub(crate) fn pages(&self) -> &PageStore {
        &self.pages
    }

    /// The currently loaded workspace, if present.
    #[must_use]
    pub fn workspace(&self) -> Option<&WorkspaceDefinition> {
        self.workspace.as_ref()
    }

    /// Returns the retained portable baseline for a new draft.
    ///
    /// Does not read the filesystem or include hardware mappings, runtime
    /// authorization, monitor positions or other user-local preferences.
    pub fn saved_draft(&self) -> Result<ProjectSaveDraft, LoadError> {
        let (definition, _) = parse_definition(&self.original)?;
        let dbcs = definition.dbcs();
        Ok(ProjectSaveDraft {
            workspace: self.workspace.clone(),
            channels: Some(definition.channels),
            scripts: Some(
                definition
                    .resources
                    .get(&crate::ResourceKind::Scripts)
                    .cloned()
                    .unwrap_or_default(),
            ),
            dbcs: Some(dbcs),
        })
    }

    /// Discards the in-memory edit baseline and reloads the current disk state.
    ///
    /// Does not undo previously published files. If loading fails, this editor
    /// remains intact, including any pending page save. The caller must not
    /// discard its own draft until this operation succeeds.
    pub fn discard_draft(&mut self) -> Result<LoadedProject, LoadError> {
        let (loaded, editor) = Self::open_project(&self.path)?;
        *self = editor;
        Ok(loaded)
    }

    /// Compares submitted objects with their retained baselines without I/O.
    pub fn dirty_state(&self, draft: &ProjectSaveDraft) -> Result<ProjectDirtyState, LoadError> {
        use std::collections::BTreeSet;

        let baseline = self.saved_draft()?;
        let normalized_pages = |workspace: Option<&WorkspaceDefinition>| {
            workspace
                .into_iter()
                .flat_map(WorkspaceDefinition::pages)
                .map(|page| (page.id.clone(), crate::workspace::portable(page)))
                .collect::<BTreeMap<_, _>>()
        };
        let page_order = |workspace: Option<&WorkspaceDefinition>| {
            workspace
                .into_iter()
                .flat_map(WorkspaceDefinition::pages)
                .map(|page| page.id.clone())
                .collect::<Vec<_>>()
        };
        let old_pages = normalized_pages(baseline.workspace.as_ref());
        let new_pages = normalized_pages(draft.workspace.as_ref());
        let pages = old_pages
            .keys()
            .chain(new_pages.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|id| old_pages.get(*id) != new_pages.get(*id))
            .cloned()
            .collect();
        let channels = match (&baseline.channels, &draft.channels) {
            (Some(old), Some(new)) => old
                .keys()
                .chain(new.keys())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter(|id| old.get(*id) != new.get(*id))
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        Ok(ProjectDirtyState {
            pages,
            page_order: page_order(baseline.workspace.as_ref())
                != page_order(draft.workspace.as_ref()),
            channels,
            scripts: draft
                .scripts
                .as_ref()
                .is_some_and(|scripts| baseline.scripts.as_ref() != Some(scripts)),
            dbcs: draft
                .dbcs
                .as_ref()
                .is_some_and(|dbcs| baseline.dbcs.as_ref() != Some(dbcs)),
        })
    }

    /// Validates and saves the submitted portable configuration on one worker.
    ///
    /// All submitted sections and the page graph are preflighted before any
    /// publication. The shared writer lock excludes cooperating project saves.
    /// The manifest is published at most once, followed by the page files.
    /// Filesystem operations are not a multi-file atomic transaction. An outer
    /// error means no participant was published; a page error in the report
    /// may follow successful manifest or page publication. Retain this editor
    /// on every result, never replace it with a stale clone. External writers
    /// that ignore the lock can still race publication. External changes to
    /// root formatting alone are retained if the full TOML model is unchanged.
    ///
    /// Values of the manifest that were changed on disk stay there and are not
    /// taken into this session; [`ProjectSaveReport::manifest_stale`] says so.
    /// The same value changed on both sides is one of the
    /// [`WorkspaceSaveError::Conflicts`]. Other page or object folders still
    /// require an explicit reload.
    pub fn save_project(
        &mut self,
        draft: &ProjectSaveDraft,
    ) -> Result<ProjectSaveReport, WorkspaceSaveError> {
        self.save_project_with(draft, Self::save_workspace_locked)
    }

    fn save_project_with(
        &mut self,
        draft: &ProjectSaveDraft,
        save_pages: impl FnOnce(
            &mut Self,
            Option<&WorkspaceDefinition>,
            &mut Vec<ProjectFileOutcome>,
        ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError>,
    ) -> Result<ProjectSaveReport, WorkspaceSaveError> {
        let _lock = writer_lock(&self.path)?;
        let PreparedSave {
            current,
            edited,
            target,
            manifest_stale,
            script_project,
            dbc_project,
        } = self.prepare(draft)?;
        let mut files = Vec::new();
        // The baseline is what this session knows. Values that only the file
        // has stay a difference to it, so that the next save merges again and
        // the manifest watch goes on reporting them.
        let manifest = if target == current {
            if read_project_text(&self.path)? != current {
                return Err(WorkspaceSaveError::Conflict);
            }
            self.original = edited;
            WorkspaceSaveOutcome::Unchanged
        } else {
            Self::publish_manifest(&self.path, &current, &target)?;
            self.original = edited;
            files.push(ProjectFileOutcome {
                relative_path: self.manifest_name(),
                result: Ok(ProjectFileAction::Updated),
            });
            WorkspaceSaveOutcome::Updated
        };
        let pages = save_pages(self, draft.workspace.as_ref(), &mut files);
        Ok(ProjectSaveReport {
            manifest,
            manifest_stale,
            files,
            script_project,
            dbc_project,
            pages,
        })
    }

    /// Builds and checks everything a save would publish, without writing.
    fn prepare(&self, draft: &ProjectSaveDraft) -> Result<PreparedSave, WorkspaceSaveError> {
        let current = read_project_text(&self.path)?;
        let manifest_stale = current != self.original
            && !matches!(
                (manifest_table(&self.original), manifest_table(&current)),
                (Ok(before), Ok(after)) if before == after
            );
        let dirty = self.dirty_state(draft)?;
        // Patch the actual disk text, retaining independent formatting edits.
        // If somebody else changed values, patch the opened text and merge.
        // Do not advance the editor baseline until preflight has succeeded.
        let mut edited = if manifest_stale {
            self.original.clone()
        } else {
            current.clone()
        };
        if let Some(channels) = draft
            .channels
            .as_ref()
            .filter(|_| !dirty.channels.is_empty())
        {
            edited = Self::prepare_channels(&edited, channels)?;
        }
        // DBC scopes name logical channels, so validate them against the
        // channel configuration this save publishes.
        if let Some(dbcs) = draft.dbcs.as_ref().filter(|_| dirty.dbcs) {
            edited = self.prepare_dbcs(&edited, dbcs)?;
        }
        let script_project = if let Some(scripts) = &draft.scripts {
            if dirty.scripts {
                let (next, loaded) = self.prepare_scripts(&edited, scripts)?;
                edited = next;
                Some(loaded)
            } else {
                Some(load_str_with_pages(
                    &self.path,
                    &edited,
                    self.workspace.clone(),
                )?)
            }
        } else {
            None
        };
        let dbc_project = if dirty.dbcs || !dirty.channels.is_empty() {
            Some(load_str_with_pages(
                &self.path,
                &edited,
                self.workspace.clone(),
            )?)
        } else {
            None
        };
        let target = if manifest_stale {
            self.merge_manifest(&edited, &current)
        } else {
            Ok(edited.clone())
        };
        let pages = self
            .pages
            .preflight_locked(&self.path, draft.workspace.as_ref());
        let target = match (target, pages) {
            (Ok(target), Ok(())) => target,
            // One question for everything that is open.
            (Err(WorkspaceSaveError::Conflicts(mut found)), pages) => {
                if let Err(WorkspaceSaveError::Conflicts(more)) = pages {
                    found.extend(more);
                }
                return Err(WorkspaceSaveError::Conflicts(found));
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        Ok(PreparedSave {
            current,
            edited,
            target,
            manifest_stale,
            script_project,
            dbc_project,
        })
    }

    /// Applies the own changes to a manifest that somebody else changed.
    fn merge_manifest(&self, edited: &str, current: &str) -> Result<String, WorkspaceSaveError> {
        // Other folders mean other pages and objects than the opened ones.
        if parse_definition(current)?.0.discovery != parse_definition(&self.original)?.0.discovery {
            return Err(WorkspaceSaveError::Conflict);
        }
        if edited == self.original {
            return Ok(current.to_owned());
        }
        let mut resolver = Resolver::new(self.pages.choices());
        resolver.path = self.manifest_name();
        let desired = manifest_table(edited)?;
        let merged = crate::objects::merge(&self.original, &desired, current, &mut resolver)?;
        resolver.finish()?;
        load_str_with_pages(&self.path, &merged, self.workspace.clone())?;
        Ok(merged)
    }

    fn manifest_name(&self) -> String {
        self.path.file_name().map_or_else(
            || "canexus.toml".into(),
            |name| name.to_string_lossy().into_owned(),
        )
    }

    /// Saves independently discovered pages; never rewrites the manifest.
    pub fn save(
        &mut self,
        workspace: Option<&WorkspaceDefinition>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        let _lock = writer_lock(&self.path)?;
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        self.save_workspace_locked(workspace, &mut Vec::new())
    }

    fn save_workspace_locked(
        &mut self,
        workspace: Option<&WorkspaceDefinition>,
        files: &mut Vec<ProjectFileOutcome>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        let outcome = self.pages.save_locked(&self.path, workspace, files)?;
        self.workspace = self.pages.model()?;
        if let (Some(saved), Some(draft)) = (&mut self.workspace, workspace) {
            let (mut active, mut pages) = saved.clone().into_parts();
            if pages.iter().any(|page| page.id == draft.active_page()) {
                active = draft.active_page().to_owned();
            }
            // Current tab selection is local to this edit session.
            for page in &mut pages {
                let Some(previous) = draft.pages().iter().find(|old| old.id == page.id) else {
                    continue;
                };
                for node in &mut page.nodes {
                    let crate::DockNode::Tabs {
                        widgets, active, ..
                    } = node
                    else {
                        continue;
                    };
                    let selected = previous.nodes.iter().find_map(|node| match node {
                        crate::DockNode::Tabs {
                            widgets: old,
                            active,
                            ..
                        } if old == widgets => Some(*active),
                        _ => None,
                    });
                    *active = selected.unwrap_or(0);
                }
            }
            *saved = WorkspaceDefinition::new(active, pages)?;
        }
        Ok(outcome)
    }

    /// Saves portable logical channels without modifying the workspace,
    /// resources, local hardware mappings or authorization.
    ///
    /// Unknown or malformed existing channel fields are refused rather than
    /// overwritten. The caller must reload after an external edit.
    pub fn save_channels(
        &mut self,
        channels: &BTreeMap<String, ChannelDefinition>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        let _lock = writer_lock(&self.path)?;
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        let edited = Self::prepare_channels(&self.original, channels)?;
        if edited == self.original {
            return Ok(WorkspaceSaveOutcome::Unchanged);
        }
        self.persist_edit(edited)?;
        Ok(WorkspaceSaveOutcome::Updated)
    }

    fn prepare_channels(
        original: &str,
        channels: &BTreeMap<String, ChannelDefinition>,
    ) -> Result<String, WorkspaceSaveError> {
        let (current, diagnostics) = parse_definition(original)?;
        if let Some(diagnostic) = diagnostics.iter().find(|diagnostic| {
            diagnostic.key_path == "channels" || diagnostic.key_path.starts_with("channels.")
        }) {
            return Err(WorkspaceSaveError::Edit(format!(
                "repair the existing channel configuration first: {diagnostic}"
            )));
        }
        if &current.channels == channels {
            return Ok(original.to_owned());
        }

        validate_channel_definitions(channels).map_err(WorkspaceSaveError::Edit)?;
        let edited = edit_channels(original, &current.channels, channels)?;
        if edited.len() as u64 > MAX_PROJECT_FILE_BYTES {
            return Err(LoadError::TooLarge {
                limit: MAX_PROJECT_FILE_BYTES,
            }
            .into());
        }
        let (definition, diagnostics) = parse_definition(&edited)?;
        if let Some(diagnostic) = diagnostics.iter().find(|diagnostic| {
            diagnostic.key_path == "channels" || diagnostic.key_path.starts_with("channels.")
        }) {
            return Err(WorkspaceSaveError::Edit(diagnostic.to_string()));
        }
        if &definition.channels != channels
            || without_section(original, "channels")? != without_section(&edited, "channels")?
        {
            return Err(WorkspaceSaveError::Edit(
                "channel round-trip failed or unrelated project data would change".into(),
            ));
        }
        Ok(edited)
    }

    /// Replaces only the portable Python source reference list. Retained
    /// array entries keep their TOML decoration; no source files are created,
    /// executed or deleted. The loaded resource metadata is refreshed on
    /// this worker before publication to the caller.
    pub fn save_scripts(
        &mut self,
        scripts: &[String],
    ) -> Result<(WorkspaceSaveOutcome, LoadedProject), WorkspaceSaveError> {
        let _lock = writer_lock(&self.path)?;
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        let (edited, loaded) = self.prepare_scripts(&self.original, scripts)?;
        if edited == self.original {
            return Ok((WorkspaceSaveOutcome::Unchanged, loaded));
        }
        self.persist_edit(edited)?;
        Ok((WorkspaceSaveOutcome::Updated, loaded))
    }

    fn prepare_scripts(
        &self,
        original: &str,
        scripts: &[String],
    ) -> Result<(String, LoadedProject), WorkspaceSaveError> {
        use crate::{ProjectInstance, ResourceKind, MAX_RESOURCES_PER_KIND, MAX_RESOURCE_LEN};

        let (current, diagnostics) = parse_definition(original)?;
        let is_script = |diagnostic: &crate::Diagnostic| {
            diagnostic.key_path == "resources"
                || diagnostic.key_path == "resources.scripts"
                || diagnostic.key_path.starts_with("resources.scripts[")
                || diagnostic.key_path.starts_with("resources.scripts.")
        };
        if let Some(diagnostic) = diagnostics.iter().find(|diagnostic| is_script(diagnostic)) {
            return Err(WorkspaceSaveError::Edit(format!(
                "repair the existing script reference list first: {diagnostic}"
            )));
        }
        let previous = current
            .resources
            .get(&ResourceKind::Scripts)
            .map_or(&[][..], Vec::as_slice);
        if previous == scripts {
            let loaded = load_str_with_pages(&self.path, original, self.workspace.clone())?;
            return Ok((original.to_owned(), loaded));
        }
        if scripts.len() > MAX_RESOURCES_PER_KIND {
            return Err(WorkspaceSaveError::Edit(
                "too many script references".into(),
            ));
        }
        let instance = ProjectInstance::new(&self.path)?;
        for (index, script) in scripts.iter().enumerate() {
            // Retaining a reference does not permit adding it a second time.
            if scripts[..index].contains(script) {
                return Err(WorkspaceSaveError::Edit(
                    "invalid or duplicate script reference".into(),
                ));
            }
            if previous.contains(script) {
                continue;
            }
            if script.is_empty() || script.len() > MAX_RESOURCE_LEN {
                return Err(WorkspaceSaveError::Edit(
                    "invalid or duplicate script reference".into(),
                ));
            }
            let input = instance
                .input(script)
                .map_err(|error| WorkspaceSaveError::Edit(format!("script path: {error:?}")))?;
            if input.path().extension().and_then(|value| value.to_str()) != Some("py") {
                return Err(WorkspaceSaveError::Edit(
                    "expected a project-local .py file".into(),
                ));
            }
            input.open()?;
        }
        let edited = edit_scripts(original, scripts)?;
        if edited.len() as u64 > MAX_PROJECT_FILE_BYTES {
            return Err(LoadError::TooLarge {
                limit: MAX_PROJECT_FILE_BYTES,
            }
            .into());
        }
        let loaded = load_str_with_pages(&self.path, &edited, self.workspace.clone())?;
        if loaded
            .definition
            .resources
            .get(&ResourceKind::Scripts)
            .map_or(&[][..], Vec::as_slice)
            != scripts
            || without_scripts(original)? != without_scripts(&edited)?
        {
            return Err(WorkspaceSaveError::Edit(
                "script round-trip failed or unrelated project data would change".into(),
            ));
        }
        Ok((edited, loaded))
    }

    /// Replaces the library and ordered channel assignments without changing
    /// unrelated project data or modifying any DBC file.
    fn prepare_dbcs(
        &self,
        original: &str,
        dbcs: &ProjectDbcConfiguration,
    ) -> Result<String, WorkspaceSaveError> {
        use crate::{ProjectInstance, ResourceKind};

        let (current, diagnostics) = parse_definition(original)?;
        if let Some(diagnostic) = diagnostics.iter().find(|diagnostic| {
            diagnostic.key_path == "resources"
                || diagnostic.key_path == "resources.dbc"
                || diagnostic.key_path.starts_with("resources.dbc[")
                || diagnostic.key_path.ends_with(".dbc")
                || diagnostic.key_path.contains(".dbc[")
        }) {
            return Err(WorkspaceSaveError::Edit(format!(
                "repair the existing DBC reference list first: {diagnostic}"
            )));
        }
        dbcs.validate(&current.channels)
            .map_err(WorkspaceSaveError::Edit)?;
        let previous = current
            .resources
            .get(&ResourceKind::Dbc)
            .map_or(&[][..], Vec::as_slice);
        let instance = ProjectInstance::new(&self.path)?;
        for path in &dbcs.library {
            if previous.contains(path) {
                continue;
            }
            let input = instance
                .input(path)
                .map_err(|error| WorkspaceSaveError::Edit(format!("DBC path: {error:?}")))?;
            if !input
                .path()
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("dbc"))
            {
                return Err(WorkspaceSaveError::Edit(
                    "expected a project-local .dbc file".into(),
                ));
            }
            input.open()?;
        }
        let edited = edit_resource_list(original, "dbc", &dbcs.library)?;
        let edited = edit_dbc_assignments(&edited, &dbcs.assignments)?;
        if edited.len() as u64 > MAX_PROJECT_FILE_BYTES {
            return Err(LoadError::TooLarge {
                limit: MAX_PROJECT_FILE_BYTES,
            }
            .into());
        }
        let (definition, _) = parse_definition(&edited)?;
        if definition.dbcs() != *dbcs || without_dbcs(original)? != without_dbcs(&edited)? {
            return Err(WorkspaceSaveError::Edit(
                "DBC round-trip failed or unrelated project data would change".into(),
            ));
        }
        Ok(edited)
    }

    fn persist_edit(&mut self, edited: String) -> Result<(), WorkspaceSaveError> {
        Self::publish_manifest(&self.path, &self.original, &edited)?;
        self.original = edited;
        Ok(())
    }

    fn publish_manifest(
        path: &Path,
        expected: &str,
        edited: &str,
    ) -> Result<(), WorkspaceSaveError> {
        let parent = path
            .parent()
            .ok_or_else(|| WorkspaceSaveError::Edit("missing parent directory".into()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(edited.as_bytes())?;
        let metadata = fs::symlink_metadata(path)?;
        if crate::input::is_link(&metadata) || !metadata.is_file() {
            return Err(WorkspaceSaveError::Conflict);
        }
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
        temporary.as_file().sync_all()?;

        // Minimize the race window after preparation.
        if read_project_text(path)? != expected {
            return Err(WorkspaceSaveError::Conflict);
        }
        temporary.persist(path).map_err(|error| error.error)?;
        #[cfg(unix)]
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }

        Ok(())
    }
}

fn manifest_table(text: &str) -> Result<toml::Table, WorkspaceSaveError> {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .parse()
        .map_err(|error: toml::de::Error| WorkspaceSaveError::Edit(error.to_string()))
}

fn without_scripts(text: &str) -> Result<toml::Table, WorkspaceSaveError> {
    let mut table = manifest_table(text)?;
    if let Some(resources) = table
        .get_mut("resources")
        .and_then(toml::Value::as_table_mut)
    {
        resources.remove("scripts");
        if resources.is_empty() {
            table.remove("resources");
        }
    }
    Ok(table)
}

fn edit_scripts(original: &str, scripts: &[String]) -> Result<String, WorkspaceSaveError> {
    edit_resource_list(original, "scripts", scripts)
}

/// Removes the DBC list and its channel scopes for unrelated-data checks.
fn without_dbcs(text: &str) -> Result<toml::Table, WorkspaceSaveError> {
    let mut table = manifest_table(text)?;
    if let Some(channels) = table
        .get_mut("channels")
        .and_then(toml::Value::as_table_mut)
    {
        for (_, fields) in channels.iter_mut() {
            if let Some(fields) = fields.as_table_mut() {
                fields.remove("dbc");
            }
        }
    }
    if let Some(resources) = table
        .get_mut("resources")
        .and_then(toml::Value::as_table_mut)
    {
        resources.remove("dbc");
        if resources.is_empty() {
            table.remove("resources");
        }
    }
    Ok(table)
}

/// Updates only each changed channel's ordered DBC list.
fn edit_dbc_assignments(
    original: &str,
    assignments: &BTreeMap<String, Vec<String>>,
) -> Result<String, WorkspaceSaveError> {
    let mut document = parse_edit(original)?;
    if let Some(section) = document
        .as_table_mut()
        .get_mut("channels")
        .and_then(Item::as_table_like_mut)
    {
        let names: Vec<_> = section.iter().map(|(name, _)| name.to_owned()).collect();
        for name in names {
            let fields = section
                .get_mut(&name)
                .and_then(Item::as_table_like_mut)
                .ok_or_else(|| WorkspaceSaveError::Edit(format!("missing channel {name}")))?;
            let Some(entries) = assignments.get(&name) else {
                fields.remove("dbc");
                continue;
            };
            if let Some(array) = fields.get_mut("dbc").and_then(Item::as_array_mut) {
                edit_list(array, entries);
            } else {
                let mut array = toml_edit::Array::new();
                edit_list(&mut array, entries);
                set_channel_field(fields, "dbc", value(array));
            }
        }
    }
    Ok(edited_text(original, &document))
}

/// Changes a list of strings, keeping the comments of retained entries. A
/// changed list has one entry per line, so that version control shows and
/// merges entries separately; an unchanged one keeps its form.
fn edit_list(array: &mut toml_edit::Array, entries: &[String]) {
    let entry = |array: &toml_edit::Array, index| {
        array.get(index).and_then(|v| v.as_str()).map(str::to_owned)
    };
    if array.len() == entries.len()
        && (0..)
            .zip(entries)
            .all(|(index, wanted)| entry(array, index).as_ref() == Some(wanted))
    {
        return;
    }
    for (index, wanted) in entries.iter().enumerate() {
        if entry(array, index).as_ref() == Some(wanted) {
            continue;
        }
        if let Some(position) = ((index + 1)..array.len())
            .find(|position| entry(array, *position).as_ref() == Some(wanted))
        {
            for _ in index..position {
                array.remove(index);
            }
        } else {
            // A comment behind the last entry stays there.
            let comment = (index == array.len())
                .then(|| array.trailing().as_str().map(str::trim_end))
                .flatten()
                .filter(|text| text.contains('#'))
                .map(|text| format!("{text}\n    "));
            array.insert(index, wanted.as_str());
            if let (Some(comment), Some(added)) = (comment, array.get_mut(index)) {
                added.decor_mut().set_prefix(comment);
                array.set_trailing("");
            }
        }
    }
    while array.len() > entries.len() {
        array.remove(entries.len());
    }
    // Text with a line break is layout or a comment of the user.
    let own = |text: Option<&toml_edit::RawString>| {
        text.and_then(toml_edit::RawString::as_str)
            .is_some_and(|text| text.contains('\n'))
    };
    for value in array.iter_mut() {
        if !own(value.decor().prefix()) {
            value.decor_mut().set_prefix("\n    ");
        }
        if !own(value.decor().suffix()) {
            value.decor_mut().set_suffix("");
        }
    }
    if !own(Some(array.trailing())) {
        array.set_trailing("\n");
    }
    array.set_trailing_comma(true);
}

/// Replaces one `[resources]` string list, keeping retained entries' decoration.
fn edit_resource_list(
    original: &str,
    key: &str,
    scripts: &[String],
) -> Result<String, WorkspaceSaveError> {
    let mut document = parse_edit(original)?;
    if !document.as_table().contains_key("resources") {
        document
            .as_table_mut()
            .insert("resources", Item::Table(Table::new()));
    }
    let section = document["resources"]
        .as_table_like_mut()
        .ok_or_else(|| WorkspaceSaveError::Edit("resources must be a table".into()))?;
    if scripts.is_empty() {
        section.remove(key);
    } else {
        if section.get(key).is_none() {
            section.insert(key, value(toml_edit::Array::new()));
        }
        let array = section
            .get_mut(key)
            .and_then(Item::as_array_mut)
            .ok_or_else(|| WorkspaceSaveError::Edit(format!("{key} must be an array")))?;
        edit_list(array, scripts);
    }
    Ok(edited_text(original, &document))
}

fn without_section(text: &str, section: &str) -> Result<toml::Table, WorkspaceSaveError> {
    let mut table = manifest_table(text)?;
    table.remove(section);
    Ok(table)
}

/// Update individual fields instead of regenerating the entire channel section.
/// Retained tables, keys, comments and unchanged numeric/string spelling keep
/// their original decoration. New channels are inserted by name.
fn edit_channels(
    original: &str,
    current: &BTreeMap<String, ChannelDefinition>,
    desired: &BTreeMap<String, ChannelDefinition>,
) -> Result<String, WorkspaceSaveError> {
    let mut document = parse_edit(original)?;
    if desired.is_empty() {
        document.as_table_mut().remove("channels");
    } else {
        if !document.as_table().contains_key("channels") {
            let mut table = Table::new();
            table.set_implicit(true);
            document
                .as_table_mut()
                .insert("channels", Item::Table(table));
        }
        let section = document["channels"]
            .as_table_like_mut()
            .ok_or_else(|| WorkspaceSaveError::Edit("channels must be a table".into()))?;
        for name in current.keys().filter(|name| !desired.contains_key(*name)) {
            section.remove(name);
        }
        let mut added = Vec::new();
        for (name, channel) in desired {
            if let Some(previous) = current.get(name) {
                if previous == channel {
                    continue;
                }
                let fields = section
                    .get_mut(name)
                    .and_then(Item::as_table_like_mut)
                    .ok_or_else(|| WorkspaceSaveError::Edit(format!("missing channel {name}")))?;
                if previous.kind != channel.kind {
                    set_channel_field(fields, "type", value(channel.kind.key()));
                }
                if previous.bitrate != channel.bitrate {
                    set_channel_field(fields, "bitrate", value(i64::from(channel.bitrate)));
                }
                if previous.data_bitrate != channel.data_bitrate {
                    if let Some(rate) = channel.data_bitrate {
                        set_channel_field(fields, "data_bitrate", value(i64::from(rate)));
                    } else {
                        fields.remove("data_bitrate");
                    }
                }
            } else {
                let mut fields = Table::new();
                fields.set_dotted(section.is_dotted());
                fields.insert("type", value(channel.kind.key()));
                fields.insert("bitrate", value(i64::from(channel.bitrate)));
                if let Some(rate) = channel.data_bitrate {
                    fields.insert("data_bitrate", value(i64::from(rate)));
                }
                added.push((name, Item::Table(fields)));
            }
        }
        for (name, item) in added {
            if let Some(section) = document["channels"].as_table_mut() {
                insert_sorted(section, name, item);
            } else if let Some(section) = document["channels"].as_table_like_mut() {
                section.insert(name, item);
            }
        }
    }
    Ok(edited_text(original, &document))
}

fn set_channel_field(fields: &mut dyn TableLike, key: &str, mut replacement: Item) {
    if let Some(existing) = fields.get_mut(key) {
        if let (Some(old), Some(new)) = (existing.as_value(), replacement.as_value_mut()) {
            *new.decor_mut() = old.decor().clone();
        }
        *existing = replacement;
    } else {
        fields.insert(key, replacement);
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;
    use crate::ChannelKind;

    const ORIGINAL: &str = concat!(
        "schema_version = 1\n",
        "# keep this comment\n[project]\nname = \"ecu\"\n",
        "[channels.Bus]\ntype = \"can\"\nbitrate = 500000\n",
        "[resources]\ndbc = [\"network.dbc\"]\n",
        "[future]\nunknown = 42\n",
    );

    fn channel() -> ChannelDefinition {
        ChannelDefinition {
            kind: ChannelKind::CanFd,
            bitrate: 500_000,
            data_bitrate: Some(2_000_000),
        }
    }

    #[test]
    fn channels_save_is_scoped_and_repeatable() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let path = a.path().join("canexus.toml");
        let other = b.path().join("canexus.toml");
        fs::write(&path, ORIGINAL).unwrap();
        fs::write(&other, ORIGINAL).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let channels = BTreeMap::from([("Drive".to_owned(), channel())]);
        assert_eq!(
            edit.save_channels(&channels).unwrap(),
            WorkspaceSaveOutcome::Updated
        );
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# keep this comment"));
        assert_eq!(
            without_section(ORIGINAL, "channels").unwrap(),
            without_section(&updated, "channels").unwrap()
        );
        assert_eq!(parse_definition(&updated).unwrap().0.channels, channels);
        assert_eq!(
            edit.save_channels(&channels).unwrap(),
            WorkspaceSaveOutcome::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), updated);
        assert_eq!(fs::read_to_string(&other).unwrap(), ORIGINAL);
        assert_eq!(fs::read_dir(a.path()).unwrap().count(), 1);
        assert_eq!(
            edit.save_channels(&BTreeMap::new()).unwrap(),
            WorkspaceSaveOutcome::Updated
        );
        assert!(parse_definition(&fs::read_to_string(&path).unwrap())
            .unwrap()
            .0
            .channels
            .is_empty());
    }

    #[test]
    fn changing_one_rate_preserves_retained_channel_comments_and_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        let original = concat!(
            "\u{feff}schema_version = 1\n",
            "[project]\nname = 'ecu'\n",
            "# Z channel is intentionally first\n[channels.Z]\n",
            "type = 'can' # keep kind spelling\n",
            "bitrate  =  500_000 # nominal rate\n",
            "# untouched channel\n[channels.A]\n",
            "type = 'canfd'\nbitrate = 0x7a120\ndata_bitrate = 2_000_000\n",
        );
        fs::write(&path, original).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let mut channels = parse_definition(original).unwrap().0.channels;
        channels.get_mut("Z").unwrap().bitrate = 250_000;
        assert_eq!(
            edit.save_channels(&channels).unwrap(),
            WorkspaceSaveOutcome::Updated
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original.replace("500_000 # nominal rate", "250000 # nominal rate")
        );
    }

    #[test]
    fn inline_and_dotted_channels_support_add_update_and_remove() {
        for original in [
            concat!(
                "schema_version = 1\n",
                "channels = { A = { type = 'can', bitrate = 500000 } }\n",
                "[project]\nname = 'ecu'\n",
            ),
            concat!(
                "schema_version = 1\n",
                "channels.A.type = 'can'\nchannels.A.bitrate = 500000\n",
                "[project]\nname = 'ecu'\n",
            ),
            concat!(
                "schema_version = 1\n",
                "[project]\nname = 'ecu'\n",
                "[channels]\nA = { type = 'can', bitrate = 500000 }\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("canexus.toml");
            fs::write(&path, original).unwrap();
            let mut edit = WorkspaceEdit::open(&path).unwrap();
            let mut channels = parse_definition(original).unwrap().0.channels;
            channels.insert("A".into(), channel());
            channels.insert("B".into(), channel());
            assert_eq!(
                edit.save_channels(&channels).unwrap(),
                WorkspaceSaveOutcome::Updated
            );
            let updated = fs::read_to_string(&path).unwrap();
            assert_eq!(parse_definition(&updated).unwrap().0.channels, channels);
            assert_eq!(
                without_section(original, "channels").unwrap(),
                without_section(&updated, "channels").unwrap()
            );
            channels.remove("A");
            channels.get_mut("B").unwrap().kind = ChannelKind::Can;
            channels.get_mut("B").unwrap().data_bitrate = None;
            edit.save_channels(&channels).unwrap();
            assert_eq!(
                parse_definition(&fs::read_to_string(&path).unwrap())
                    .unwrap()
                    .0
                    .channels,
                channels
            );
        }
    }

    #[test]
    fn oversized_typed_draft_is_rejected_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        fs::write(&path, ORIGINAL).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let channels = (0..=crate::MAX_CHANNELS)
            .map(|index| (format!("Bus{index}"), channel()))
            .collect();
        assert!(edit.save_channels(&channels).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);
    }

    #[test]
    fn invalid_or_unknown_channels_and_external_edits_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        fs::write(&path, ORIGINAL).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let invalid = BTreeMap::from([("invalid name".to_owned(), channel())]);
        assert!(edit.save_channels(&invalid).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);

        let invalid_rate = BTreeMap::from([(
            "Bus".to_owned(),
            ChannelDefinition {
                bitrate: 0,
                ..channel()
            },
        )]);
        assert!(edit.save_channels(&invalid_rate).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);

        let unknown = ORIGINAL.replace("bitrate = 500000", "bitrate = 500000\nfuture = true");
        fs::write(&path, &unknown).unwrap();
        assert!(matches!(
            edit.save_channels(&BTreeMap::new()),
            Err(WorkspaceSaveError::Conflict)
        ));
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        assert!(edit.save_channels(&BTreeMap::new()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), unknown);
    }
}

#[cfg(test)]
mod script_reference_tests {
    use super::*;

    #[test]
    fn script_reference_edits_preserve_unrelated_project_data_and_never_execute_code() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        let text = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\ndbc = ['bus.dbc'] # keep this\nscripts = ['a.py'] # keep comment\n[channels.powertrain]\ntype = 'can'\nbitrate = 500000\n";
        fs::write(&path, text).unwrap();
        for script in ["a.py", "b.py"] {
            fs::write(
                dir.path().join(script),
                "raise RuntimeError('must never execute')",
            )
            .unwrap();
        }
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let (outcome, loaded) = editor
            .save_scripts(&["a.py".into(), "b.py".into()])
            .unwrap();
        assert_eq!(outcome, WorkspaceSaveOutcome::Updated);
        assert_eq!(
            loaded.definition.resources[&crate::ResourceKind::Scripts],
            ["a.py", "b.py"]
        );
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("dbc = ['bus.dbc'] # keep this"));
        assert!(edited.contains("name = 'ECU'"));
        assert!(edited.contains("bitrate = 500000"));
        assert_eq!(
            without_scripts(text).unwrap(),
            without_scripts(&edited).unwrap()
        );
        assert_eq!(
            editor
                .save_scripts(&["a.py".into(), "b.py".into()])
                .unwrap()
                .0,
            WorkspaceSaveOutcome::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(editor.save_scripts(&["../escape.py".into()]).is_err());
        assert!(editor.save_scripts(&["missing.py".into()]).is_err());
        editor.save_scripts(&["b.py".into()]).unwrap();
        assert!(dir.path().join("a.py").is_file());
        let externally_edited = fs::read_to_string(&path).unwrap() + "\n# external edit\n";
        fs::write(&path, &externally_edited).unwrap();
        assert!(matches!(
            editor.save_scripts(&[]),
            Err(WorkspaceSaveError::Conflict)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), externally_edited);
    }
}

#[cfg(test)]
mod project_save_tests {
    use super::*;
    use crate::Keep;
    use crate::{ChannelKind, WorkspacePage};

    const ROOT: &str = concat!(
        "schema_version = 1\n",
        "# keep the project comment\n[project]\nname = 'ecu'\n",
        "[future]\nunknown = 42\n",
    );

    fn page(name: &str) -> WorkspaceDefinition {
        WorkspaceDefinition::new(
            "analysis".into(),
            vec![WorkspacePage {
                id: "analysis".into(),
                name: name.into(),
                floating: false,
                root: None,
                widgets: Vec::new(),
                nodes: Vec::new(),
                floating_groups: Vec::new(),
                minimized: Vec::new(),
                anchors: Vec::new(),
            }],
        )
        .unwrap()
    }

    fn channels(bitrate: u32) -> BTreeMap<String, ChannelDefinition> {
        BTreeMap::from([(
            "Drive".into(),
            ChannelDefinition {
                kind: ChannelKind::Can,
                bitrate,
                data_bitrate: None,
            },
        )])
    }

    #[test]
    fn manifest_watch_preserves_exact_baseline_across_external_edits_and_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let watch = editor.manifest_watch();
        let draft = editor.saved_draft().unwrap();
        assert!(!watch.changed().unwrap());

        let edited = ROOT.replace("name = 'ecu'", "name = 'ECU'");
        fs::write(&path, &edited).unwrap();
        assert!(watch.changed().unwrap());
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        fs::remove_file(&path).unwrap();
        assert!(watch.changed().is_err());
        fs::write(&path, &edited).unwrap();
        assert!(watch.changed().unwrap());

        editor.discard_draft().unwrap();
        assert!(!editor.manifest_watch().changed().unwrap());
        assert!(watch.changed().unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    }

    #[test]
    fn root_only_save_is_noop_without_creating_directories() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let draft = editor.saved_draft().unwrap();
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        let report = editor.save_project(&draft).unwrap();
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Unchanged);
        assert!(report.files.is_empty());
        assert_eq!(report.pages.unwrap(), WorkspaceSaveOutcome::Unchanged);
        assert_eq!(fs::read_to_string(&path).unwrap(), ROOT);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn missing_elf_is_not_a_dirty_draft_or_workspace_save_blocker() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        let manifest = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\n# retain the path\nelf = ['build/firmware.elf']\n";
        fs::write(&path, manifest).unwrap();
        let (loaded, mut editor) = WorkspaceEdit::open_project(&path).unwrap();
        assert!(!loaded.is_clean_of_errors());
        assert!(loaded.can_save_without_dropping_data());
        assert!(loaded.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == crate::DiagnosticCode::MissingResource
                && diagnostic.key_path == "resources.elf[0]"
        }));
        let mut draft = editor.saved_draft().unwrap();
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete());
        assert!(report.files.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), manifest);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        draft.workspace = Some(page("Analysis"));
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete());
        assert_eq!(report.files.len(), 1);
        assert_eq!(
            report.files[0].relative_path,
            "canexus/pages/analysis/page.toml"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), manifest);
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());

        // External correction is not a local edit. It stays in the file, and
        // this session goes on without it until an explicit reload.
        let corrected = manifest.replace("build/firmware.elf", "build/new.elf");
        fs::write(&path, &corrected).unwrap();
        draft.workspace = Some(page("Local draft"));
        let page_path = directory.path().join("canexus/pages/analysis/page.toml");
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete() && report.manifest_stale);
        assert!(fs::read_to_string(&page_path)
            .unwrap()
            .contains("Local draft"));
        assert_eq!(fs::read_to_string(&path).unwrap(), corrected);
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        assert!(editor.manifest_watch().changed().unwrap());

        let reloaded = editor.discard_draft().unwrap();
        let resource = reloaded
            .resources
            .iter()
            .find(|resource| resource.kind == crate::ResourceKind::Elf)
            .unwrap();
        assert_eq!(resource.expression, "build/new.elf");
        let saved = editor.saved_draft().unwrap();
        assert!(!editor.dirty_state(&saved).unwrap().is_dirty());
        assert!(editor.save_project(&saved).unwrap().files.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), corrected);
    }

    #[test]
    fn elf_filesystem_changes_do_not_modify_the_portable_draft() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        let manifest =
            "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\nelf = ['firmware.elf']\n";
        fs::write(&path, manifest).unwrap();
        let (loaded, mut editor) = WorkspaceEdit::open_project(&path).unwrap();
        let missing = crate::ResourceWatch::new(&loaded);
        let draft = editor.saved_draft().unwrap();
        let artifact = directory.path().join("firmware.elf");
        fs::write(&artifact, b"filesystem fixture").unwrap();
        let changes = missing.scan();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].current.status(), crate::ResourceStatus::Present);

        let present = crate::ResourceWatch::new(&crate::load(&path).unwrap());
        fs::write(&artifact, b"replacement of different length").unwrap();
        assert_eq!(present.scan().len(), 1);
        let renamed = directory.path().join("renamed.elf");
        fs::rename(&artifact, &renamed).unwrap();
        assert_eq!(
            present.scan()[0].current.status(),
            crate::ResourceStatus::Missing
        );
        fs::rename(&renamed, &artifact).unwrap();
        fs::remove_file(&artifact).unwrap();
        assert_eq!(
            present.scan()[0].current.status(),
            crate::ResourceStatus::Missing
        );
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        assert!(editor.save_project(&draft).unwrap().files.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), manifest);
    }

    #[test]
    fn combined_save_preserves_unknown_data_and_updates_baselines() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        fs::write(directory.path().join("test.py"), "raise RuntimeError()").unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let draft = ProjectSaveDraft {
            workspace: Some(page("Analysis")),
            channels: Some(channels(500_000)),
            scripts: Some(vec!["test.py".into()]),
            dbcs: None,
        };
        let dirty = editor.dirty_state(&draft).unwrap();
        assert_eq!(dirty.pages, vec!["analysis"]);
        assert!(dirty.page_order);
        assert_eq!(dirty.channels, vec!["Drive"]);
        assert!(dirty.scripts);

        let report = editor.save_project(&draft).unwrap();
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Updated);
        assert_eq!(report.files.len(), 2);
        assert_eq!(report.files[0].relative_path, "canexus.toml");
        assert_eq!(report.files[0].result, Ok(ProjectFileAction::Updated));
        assert_eq!(
            report.files[1].relative_path,
            "canexus/pages/analysis/page.toml"
        );
        assert_eq!(report.files[1].result, Ok(ProjectFileAction::Created));
        assert_eq!(report.pages.unwrap(), WorkspaceSaveOutcome::Updated);
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# keep the project comment"));
        assert!(updated.contains("name = 'ecu'"));
        assert!(updated.contains("[future]\nunknown = 42"));
        let page_path = directory.path().join("canexus/pages/analysis/page.toml");
        let page_bytes = fs::read(&page_path).unwrap();
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());

        let report = editor.save_project(&draft).unwrap();
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Unchanged);
        assert_eq!(report.pages.unwrap(), WorkspaceSaveOutcome::Unchanged);
        assert_eq!(fs::read_to_string(&path).unwrap(), updated);
        assert_eq!(fs::read(&page_path).unwrap(), page_bytes);
        let reloaded = WorkspaceEdit::open(&path).unwrap();
        assert!(!reloaded.dirty_state(&draft).unwrap().is_dirty());
    }

    #[test]
    fn manifest_publication_survives_page_failure_and_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let draft = ProjectSaveDraft {
            workspace: Some(page("Analysis")),
            channels: Some(channels(500_000)),
            scripts: None,
            dbcs: None,
        };
        let report = editor
            .save_project_with(&draft, |_, _, _| {
                Err(io::Error::other("injected page failure").into())
            })
            .unwrap();
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Updated);
        assert_eq!(report.files.len(), 1);
        assert!(report.pages.is_err());
        let published = fs::read_to_string(&path).unwrap();
        assert_eq!(
            parse_definition(&published).unwrap().0.channels,
            channels(500_000)
        );
        let dirty = editor.dirty_state(&draft).unwrap();
        assert!(dirty.channels.is_empty());
        assert_eq!(dirty.pages, vec!["analysis"]);
        let report = editor.save_project(&draft).unwrap();
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Unchanged);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].result, Ok(ProjectFileAction::Created));
        assert!(report.is_complete());
        assert_eq!(fs::read_to_string(&path).unwrap(), published);
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
    }

    #[test]
    fn deleting_final_page_preserves_the_root_manifest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        editor.save(Some(&page("Analysis"))).unwrap();
        let draft = ProjectSaveDraft {
            workspace: None,
            channels: None,
            scripts: None,
            dbcs: None,
        };
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete());
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Unchanged);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].result, Ok(ProjectFileAction::Removed));
        assert_eq!(fs::read_to_string(&path).unwrap(), ROOT);
        assert!(WorkspaceEdit::open(&path).unwrap().workspace().is_none());
    }

    #[test]
    fn invalid_manifest_participant_prevents_page_publication() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let mut draft = ProjectSaveDraft {
            workspace: Some(page("Analysis")),
            channels: Some(channels(0)),
            scripts: None,
            dbcs: None,
        };
        assert!(editor.save_project(&draft).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ROOT);
        assert!(!directory.path().join("canexus").exists());
        assert!(editor.dirty_state(&draft).unwrap().is_dirty());

        draft.channels = Some(channels(500_000));
        draft.scripts = Some(vec!["missing.py".into()]);
        assert!(editor.save_project(&draft).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ROOT);
        assert!(!directory.path().join("canexus").exists());
    }

    #[test]
    fn conflicting_page_prevents_manifest_publication() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut initial = WorkspaceEdit::open(&path).unwrap();
        initial.save(Some(&page("Initial"))).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let mut external = WorkspaceEdit::open(&path).unwrap();
        external.save(Some(&page("External"))).unwrap();
        let draft = ProjectSaveDraft {
            workspace: Some(page("Local")),
            channels: Some(channels(500_000)),
            scripts: None,
            dbcs: None,
        };
        assert!(editor.save_project(&draft).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ROOT);
        assert!(editor.dirty_state(&draft).unwrap().is_dirty());
        let loaded = editor.discard_draft().unwrap();
        assert_eq!(
            loaded.definition.workspace.unwrap().pages()[0].name,
            "External"
        );
    }

    #[test]
    fn external_manifest_edit_does_not_replace_dirty_draft() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let draft = ProjectSaveDraft {
            workspace: Some(page("Local")),
            channels: Some(channels(500_000)),
            scripts: None,
            dbcs: None,
        };
        // Other folders would mean other pages.
        let external = format!("{ROOT}[discovery]\npages = ['views']\n");
        fs::write(&path, &external).unwrap();
        assert!(matches!(
            editor.save_project(&draft),
            Err(WorkspaceSaveError::Conflict)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        assert!(editor.dirty_state(&draft).unwrap().is_dirty());
        assert!(!directory.path().join("canexus").exists());

        // Independent values are kept beside the own ones.
        let external = ROOT.replace("42", "43");
        assert_ne!(external, ROOT);
        fs::write(&path, &external).unwrap();
        let watch = editor.manifest_watch();
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete() && report.manifest_stale);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("43") && saved.contains("500000"), "{saved}");
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        // What only the file has is still reported, and the next save keeps it.
        assert!(watch.changed().unwrap());
        assert!(editor.manifest_watch().changed().unwrap());
        let report = editor.save_project(&draft).unwrap();
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Unchanged);
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    }

    #[test]
    fn the_same_channel_setting_changed_twice_is_a_choice() {
        for keep in [Keep::Mine, Keep::Disk] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("canexus.toml");
            fs::write(&path, ROOT).unwrap();
            let mut editor = WorkspaceEdit::open(&path).unwrap();
            let start = ProjectSaveDraft {
                workspace: Some(page("Start")),
                channels: Some(channels(500_000)),
                scripts: None,
                dbcs: None,
            };
            editor.save_project(&start).unwrap();
            let page_path = directory.path().join("canexus/pages/analysis/page.toml");
            for (path, old, new) in [
                (&path, "500000", "125000"),
                (&page_path, "Start", "External"),
            ] {
                let text = fs::read_to_string(path).unwrap();
                assert!(text.contains(old));
                fs::write(path, text.replace(old, new)).unwrap();
            }
            let draft = ProjectSaveDraft {
                workspace: Some(page("Mine")),
                channels: Some(channels(250_000)),
                ..start
            };
            let Err(WorkspaceSaveError::Conflicts(found)) = editor.save_project(&draft) else {
                panic!("no conflict");
            };
            let fields: Vec<_> = found.iter().map(ToString::to_string).collect();
            assert_eq!(
                fields,
                [
                    "canexus.toml: channels.Drive.bitrate",
                    "canexus/pages/analysis/page.toml: name"
                ]
            );
            let mut choices = ConflictChoices::default();
            for conflict in found {
                choices.choose(conflict, keep);
            }
            editor.resolve(choices);
            let report = editor.save_project(&draft).unwrap();
            assert!(report.is_complete());
            assert_eq!(
                editor.manifest_watch().changed().unwrap(),
                keep == Keep::Disk
            );
            let loaded = crate::load(&path).unwrap().definition;
            let mine = keep == Keep::Mine;
            assert_eq!(
                loaded.channels["Drive"].bitrate,
                if mine { 250_000 } else { 125_000 }
            );
            let name = if mine { "Mine" } else { "External" };
            assert_eq!(loaded.workspace.unwrap().pages()[0].name, name);
        }
    }

    #[test]
    fn a_dbc_for_a_channel_that_was_deleted_on_disk_is_a_choice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        let text = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\ndbc = ['a.dbc']\n[channels.CAN1]\ntype = 'can'\nbitrate = 500000\n[channels.CAN2]\ntype = 'can'\nbitrate = 250000\n";
        fs::write(&path, text).unwrap();
        fs::write(dir.path().join("a.dbc"), "").unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let mut draft = editor.saved_draft().unwrap();
        draft.dbcs.as_mut().unwrap().assign("CAN2", "a.dbc");

        let without_channel = &text[..text.find("[channels.CAN2]").unwrap()];
        fs::write(&path, without_channel).unwrap();
        let Err(WorkspaceSaveError::Conflicts(found)) = editor.save_project(&draft) else {
            panic!("no conflict");
        };
        assert_eq!(found[0].to_string(), "canexus.toml: channels.CAN2");
        assert_eq!((found.len(), &found[0].disk), (1, &None));
        assert_eq!(fs::read_to_string(&path).unwrap(), without_channel);
        assert!(editor.dirty_state(&draft).unwrap().dbcs);
    }

    #[test]
    fn dbc_assignments_save_independent_channel_priorities() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        let text = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\ndbc = ['a.dbc', 'b.dbc'] # keep\nscripts = ['t.py']\n[channels.CAN1]\ntype = 'can'\nbitrate = 500000\n[channels.CAN2]\ntype = 'can'\nbitrate = 250000\n";
        fs::write(&path, text).unwrap();
        for file in ["a.dbc", "b.dbc", "c.DBC", "t.py"] {
            fs::write(dir.path().join(file), "").unwrap();
        }
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let mut draft = editor.saved_draft().unwrap();
        let mut wanted = draft.dbcs.clone().unwrap();
        wanted.library.push("c.DBC".into());
        wanted.assign("CAN1", "a.dbc");
        wanted.assign("CAN1", "b.dbc");
        wanted.assign("CAN2", "b.dbc");
        wanted.assign("CAN2", "a.dbc");
        draft.dbcs = Some(wanted.clone());
        assert!(editor.dirty_state(&draft).unwrap().dbcs);
        assert_eq!(
            editor.save_project(&draft).unwrap().manifest,
            WorkspaceSaveOutcome::Updated
        );
        let edited = fs::read_to_string(&path).unwrap();
        let (definition, diagnostics) = parse_definition(&edited).unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(definition.dbcs(), wanted);
        assert!(edited.contains("scripts = ['t.py']"));
        assert_eq!(without_dbcs(text).unwrap(), without_dbcs(&edited).unwrap());
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        assert_eq!(
            editor.save_project(&draft).unwrap().manifest,
            WorkspaceSaveOutcome::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);

        wanted.remove("a.dbc");
        draft.dbcs = Some(wanted.clone());
        editor.save_project(&draft).unwrap();
        assert_eq!(
            parse_definition(&fs::read_to_string(&path).unwrap())
                .unwrap()
                .0
                .dbcs(),
            wanted
        );
        assert!(dir.path().join("a.dbc").is_file());
    }

    #[test]
    fn invalid_dbc_drafts_are_refused_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        let text = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\ndbc = ['a.dbc']\n[channels.CAN1]\ntype = 'can'\nbitrate = 500000\n";
        fs::write(&path, text).unwrap();
        fs::write(dir.path().join("a.dbc"), "").unwrap();
        fs::write(dir.path().join("notes.txt"), "").unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let base = editor.saved_draft().unwrap();
        let original = base.dbcs.clone().unwrap();
        let mut wrong_channel = original.clone();
        wrong_channel.assign("CAN9", "a.dbc");
        let mut duplicate = original.clone();
        duplicate.library.push("a.dbc".into());
        let mut unknown = original.clone();
        unknown
            .assignments
            .insert("CAN1".into(), vec!["unknown.dbc".into()]);
        let mut cases = vec![wrong_channel, duplicate, unknown];
        for path in ["missing.dbc", "notes.txt", "../escape.dbc"] {
            let mut invalid = original.clone();
            invalid.library.push(path.into());
            cases.push(invalid);
        }
        for dbcs in cases {
            let mut draft = base.clone();
            draft.dbcs = Some(dbcs.clone());
            assert!(editor.save_project(&draft).is_err(), "{dbcs:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        let mut draft = base;
        let mut channels = draft.channels.clone().unwrap();
        channels.insert("CAN2".into(), channels["CAN1"]);
        draft.channels = Some(channels);
        let mut wanted = original;
        wanted.assign("CAN2", "a.dbc");
        draft.dbcs = Some(wanted.clone());
        editor.save_project(&draft).unwrap();
        assert_eq!(
            parse_definition(&fs::read_to_string(&path).unwrap())
                .unwrap()
                .0
                .dbcs(),
            wanted
        );
    }

    #[test]
    fn retained_script_reference_cannot_be_duplicated_in_combined_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        let root = format!("{ROOT}\n[resources]\nscripts = ['missing.py']\n");
        fs::write(&path, &root).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let mut draft = editor.saved_draft().unwrap();
        draft.workspace = Some(page("Local"));
        draft.channels = Some(channels(500_000));
        draft.scripts = Some(vec!["missing.py".into(), "missing.py".into()]);

        assert!(matches!(
            editor.save_project(&draft),
            Err(WorkspaceSaveError::Edit(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), root);
        assert!(!directory.path().join("canexus").exists());
        assert!(editor.dirty_state(&draft).unwrap().is_dirty());

        // A retained missing resource is recoverable, not silently deleted.
        draft.scripts = Some(vec!["missing.py".into()]);
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete());
        let reopened = WorkspaceEdit::open(&path).unwrap();
        assert!(!reopened.dirty_state(&draft).unwrap().is_dirty());
    }

    #[test]
    fn failed_reload_preserves_baseline_and_recovery_draft() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let mut draft = editor.saved_draft().unwrap();
        draft.workspace = Some(page("Local"));
        draft.channels = Some(channels(500_000));
        let dirty = editor.dirty_state(&draft).unwrap();

        fs::write(&path, "schema_version = [").unwrap();
        assert!(editor.discard_draft().is_err());
        assert_eq!(editor.dirty_state(&draft).unwrap(), dirty);
        assert!(editor.workspace().is_none());
        assert!(editor.save_project(&draft).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "schema_version = [");
        assert!(!directory.path().join("canexus").exists());

        fs::write(&path, ROOT).unwrap();
        editor.discard_draft().unwrap();
        assert_eq!(editor.dirty_state(&draft).unwrap(), dirty);
        assert!(editor.save_project(&draft).unwrap().is_complete());
        let mut reopened = WorkspaceEdit::open(&path).unwrap();
        assert!(!reopened.dirty_state(&draft).unwrap().is_dirty());
        assert!(reopened.save_project(&draft).unwrap().files.is_empty());
    }

    fn git(directory: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(args)
            .output()
            .expect("Git is required for the worktree acceptance fixture");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn unified_save_isolated_across_real_git_worktrees() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        fs::create_dir(&first).unwrap();
        let first_path = first.join("canexus.toml");
        let second_path = second.join("canexus.toml");
        let root = format!("{ROOT}\n[resources]\ndbc = ['network.dbc']\n");
        fs::write(&first_path, &root).unwrap();
        fs::write(first.join("network.dbc"), "first DBC").unwrap();
        git(&first, &["init", "-q", "-b", "fixture"]);
        git(&first, &["config", "core.autocrlf", "false"]);
        git(&first, &["config", "user.name", "CANexus Test"]);
        git(&first, &["config", "user.email", "fixture@example.invalid"]);
        git(&first, &["config", "commit.gpgsign", "false"]);
        git(&first, &["add", "canexus.toml", "network.dbc"]);
        git(&first, &["commit", "--no-verify", "-qm", "fixture"]);
        git(
            &first,
            &["worktree", "add", "-qb", "other", second.to_str().unwrap()],
        );
        fs::write(second.join("network.dbc"), "second DBC").unwrap();
        git(&second, &["add", "network.dbc"]);
        git(
            &second,
            &["commit", "--no-verify", "-qm", "second resource"],
        );
        let (project_a, mut a) = WorkspaceEdit::open_project(&first_path).unwrap();
        let (project_b, mut b) = WorkspaceEdit::open_project(&second_path).unwrap();
        for (project, expected) in [(project_a, "first DBC"), (project_b, "second DBC")] {
            use std::io::Read;

            let input = project.instance.input("network.dbc").unwrap();
            let mut actual = String::new();
            input.open().unwrap().read_to_string(&mut actual).unwrap();
            assert_eq!(actual, expected);
        }
        let mut draft_a = a.saved_draft().unwrap();
        let mut draft_b = b.saved_draft().unwrap();
        draft_a.workspace = Some(page("First"));
        draft_b.workspace = Some(page("Second"));
        draft_a.channels = Some(channels(500_000));
        draft_b.channels = Some(channels(250_000));

        assert!(a.save_project(&draft_a).unwrap().is_complete());
        assert_eq!(fs::read_to_string(&second_path).unwrap(), root);
        assert!(git(&second, &["status", "--porcelain"]).is_empty());
        assert!(!second.join("canexus").exists());
        let first_root = fs::read(&first_path).unwrap();
        let first_page = fs::read(first.join("canexus/pages/analysis/page.toml")).unwrap();

        assert!(b.save_project(&draft_b).unwrap().is_complete());
        assert_eq!(fs::read(&first_path).unwrap(), first_root);
        assert_eq!(
            fs::read(first.join("canexus/pages/analysis/page.toml")).unwrap(),
            first_page
        );
        for (root, path, draft) in [
            (&first, &first_path, &draft_a),
            (&second, &second_path, &draft_b),
        ] {
            git(
                root,
                &["add", "canexus.toml", "canexus/pages/analysis/page.toml"],
            );
            git(root, &["commit", "--no-verify", "-qm", "save"]);
            let mut reopened = WorkspaceEdit::open(path).unwrap();
            assert!(!reopened.dirty_state(draft).unwrap().is_dirty());
            assert!(git(root, &["status", "--porcelain"]).is_empty());
            assert!(reopened.save_project(draft).unwrap().files.is_empty());
            assert!(git(root, &["status", "--porcelain"]).is_empty());
        }
    }

    #[test]
    fn unrelated_manifest_save_preserves_unavailable_widget_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let widget = crate::WidgetInstance {
            id: "external-widget".into(),
            kind: "vendor.unavailable".into(),
            title: "Unavailable provider".into(),
            configuration_version: 99,
            configuration: "future = 'opaque'\n".into(),
        };
        let mut analysis = page("Analysis").pages()[0].clone();
        analysis.root = Some("tabs".into());
        analysis.widgets.push(widget.clone());
        analysis.nodes.push(crate::DockNode::Tabs {
            id: "tabs".into(),
            widgets: vec![widget.id.clone()],
            active: 0,
        });
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let mut draft = editor.saved_draft().unwrap();
        draft.workspace =
            Some(WorkspaceDefinition::new("analysis".into(), vec![analysis]).unwrap());
        assert!(editor.save_project(&draft).unwrap().is_complete());
        let page_path = directory
            .path()
            .join("canexus/pages/analysis/vendor-unavailable-external.toml");
        let bytes = fs::read(&page_path).unwrap();

        let mut reopened = WorkspaceEdit::open(&path).unwrap();
        let mut draft = reopened.saved_draft().unwrap();
        assert_eq!(
            draft.workspace.as_ref().unwrap().pages()[0].widgets,
            vec![widget.clone()]
        );
        draft.channels = Some(channels(500_000));
        let report = reopened.save_project(&draft).unwrap();
        assert!(report.is_complete());
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].relative_path, "canexus.toml");
        assert_eq!(fs::read(&page_path).unwrap(), bytes);

        let mut reopened = WorkspaceEdit::open(&path).unwrap();
        assert_eq!(
            reopened.workspace().unwrap().pages()[0].widgets,
            vec![widget]
        );
        assert!(reopened.save_project(&draft).unwrap().files.is_empty());
        assert_eq!(fs::read(&page_path).unwrap(), bytes);
    }

    #[test]
    fn combined_save_rebases_external_root_formatting_without_losing_comments() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let external = ROOT.replace("# keep the project comment", "# edited externally");
        fs::write(&path, &external).unwrap();
        let baseline = editor.saved_draft().unwrap();

        let report = editor.save_project(&baseline).unwrap();
        assert!(report.is_complete());
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Unchanged);
        assert!(report.files.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        assert_eq!(editor.original, external);
        assert!(!directory.path().join("canexus").exists());

        let formatted = external.replace("unknown = 42", "unknown = 0x2a # external");
        fs::write(&path, &formatted).unwrap();
        let mut draft = baseline;
        draft.workspace = Some(page("Analysis"));
        draft.channels = Some(channels(500_000));
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete());
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Updated);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# edited externally"));
        assert!(saved.contains("unknown = 0x2a # external"));
        assert!(!editor.dirty_state(&draft).unwrap().is_dirty());
        assert!(editor.save_project(&draft).unwrap().files.is_empty());
    }

    #[test]
    fn formatting_rebase_does_not_advance_baseline_on_failed_preflight() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let external = format!("# external comment\n{ROOT}");
        fs::write(&path, &external).unwrap();
        let mut draft = editor.saved_draft().unwrap();
        draft.workspace = Some(page("Analysis"));
        draft.channels = Some(channels(0));

        assert!(editor.save_project(&draft).is_err());
        assert_eq!(editor.original, ROOT);
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        assert!(!directory.path().join("canexus").exists());
        assert!(editor.dirty_state(&draft).unwrap().is_dirty());

        draft.channels = Some(channels(500_000));
        assert!(editor.save_project(&draft).unwrap().is_complete());
        assert!(fs::read_to_string(&path)
            .unwrap()
            .starts_with("# external comment\n"));
    }

    #[test]
    fn reopen_after_manifest_only_publication_can_complete_explicit_draft() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        fs::write(&path, ROOT).unwrap();
        let mut editor = WorkspaceEdit::open(&path).unwrap();
        let draft = ProjectSaveDraft {
            workspace: Some(page("Analysis")),
            channels: Some(channels(500_000)),
            scripts: None,
            dbcs: None,
        };
        let report = editor
            .save_project_with(&draft, |_, _, _| {
                Err(io::Error::other("injected interruption before pages").into())
            })
            .unwrap();
        assert!(!report.is_complete());
        drop(editor);

        let published = fs::read(&path).unwrap();
        let (loaded, mut reopened) = WorkspaceEdit::open_project(&path).unwrap();
        assert_eq!(loaded.definition.channels, channels(500_000));
        assert!(loaded.definition.workspace.is_none());
        let dirty = reopened.dirty_state(&draft).unwrap();
        assert!(dirty.channels.is_empty());
        assert_eq!(dirty.pages, vec!["analysis"]);
        let report = reopened.save_project(&draft).unwrap();
        assert!(report.is_complete());
        assert_eq!(report.manifest, WorkspaceSaveOutcome::Unchanged);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].result, Ok(ProjectFileAction::Created));
        assert_eq!(fs::read(&path).unwrap(), published);
        assert!(reopened.save_project(&draft).unwrap().files.is_empty());
    }
}
