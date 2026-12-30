//! "Open project" control and status for `canexus.toml` (DEV-029).
//!
//! The project file is parsed by `canexus-project` on a background thread;
//! the UI thread only polls the result. Loading is read-only; explicit workspace
//! saves update only affected project page files on a worker (REQ-PROJ-011).
//! Recent project paths are user-local (REQ-PATH-001/003). Only `dbc` resources are applied in this increment,
//! through [`crate::signals::SignalWorkspace::apply_project_dbcs`]; the other
//! kinds are listed with their status.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet},
    io,
    path::{Component, Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

use canexus_project::{
    discovery::Kind as ObjectKind,
    objects::{Catalog as SymbolCatalog, ObjectEdit, ObjectId},
    valid_channel_name, validate_channel_definitions, ChannelDefinition, ChannelKind,
    ConflictChoices, Diagnostic, DiagnosticCode, FileRevision, LoadedProject, ManifestWatch,
    PersonalView, ProjectDbcConfiguration, ProjectFileChange, ProjectFileOutcome,
    ProjectFilesWatch, ProjectSaveDraft, ProjectSaveReport, ResolvedResource, ResourceChange,
    ResourceKind, ResourceRevision, ResourceStatus, ResourceWatch, RevisionedInput, Severity,
    WorkspaceDefinition, WorkspaceEdit, WorkspaceSaveError, WorkspaceSaveOutcome,
    DATA_BITRATE_RANGE, MAX_CHANNELS, MAX_CHANNEL_NAME_LEN, NOMINAL_BITRATE_RANGE,
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
    Spacing, TypographyRole,
};
use canexus_studio::toolbar_icons::{icon_action, paint_icon, toolbar_icon, ToolbarIcon};
use eframe::egui;

#[cfg(test)]
use canexus_project::load;

mod channels;
mod conflicts;
mod database;
mod disk_changes;
mod problems;
pub(crate) use channels::ChannelSetupContext;
pub(crate) use database::DatabaseViewState;

use crate::channel_map_ui::{initial_vector_assignments, save_initial_assignments, ChannelMapUi};
use crate::dbc_library::ChannelScope;
use crate::hardware_source::{self, ChannelRow, Discovered};
use crate::plugin_ui::FolderRegistrations;
use crate::project_navigation::{self, Navigation};
use crate::project_start::{self, PathInput, RecentEdit, RecentProject, RecentProjects};

/// Longest path accepted from the text field.
const MAX_PATH_BYTES: usize = 4096;
/// Metadata scans run off the UI thread, no more than once per interval.
const RESOURCE_SCAN_INTERVAL: Duration = Duration::from_secs(2);

enum RecentAction {
    Open(String),
    Edit(String, RecentEdit),
}

/// Application-level requests from the project launcher; the host executes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WelcomeAction {
    Settings,
    About,
}

/// Below this logical width the launcher stacks its start and history panes.
const WELCOME_TWO_PANE_WIDTH: f32 = 760.0;
/// Product mark, name, purpose and build version.
fn welcome_brand(ui: &mut egui::Ui) {
    let tokens = design_system::theme_for(ui.visuals());
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
        canexus_studio::app_icon::paint(ui.painter(), ui.visuals(), rect);
        ui.add_space(Spacing::GutterSm.points());
        ui.vertical(|ui| {
            ui.label(
                egui::RichText::new("CANexus Studio")
                    .font(TypographyRole::HeadlineMd.font())
                    .strong(),
            );
            ui.label(
                egui::RichText::new("Automotive bus analysis, measurement & ECU diagnostics")
                    .color(tokens.on_surface_variant),
            );
            ui.label(
                egui::RichText::new(format!("Version {}", crate::build_identity::VERSION))
                    .font(TypographyRole::MonoSm.font())
                    .color(tokens.on_surface_variant),
            );
        });
    });
}

/// Uppercase section caption in the shared label role.
pub(crate) fn section_label(ui: &mut egui::Ui, text: &str) {
    let tokens = design_system::theme_for(ui.visuals());
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .font(TypographyRole::LabelSm.font())
            .strong()
            .color(tokens.on_surface_variant),
    );
    ui.add_space(Spacing::GutterXs.points());
}

/// A project load running on its own thread.
type OpenedProject = (
    LoadedProject,
    WorkspaceEdit,
    Option<Navigation>,
    Option<String>,
    Result<Vec<RecentProject>, String>,
    Option<Discovered>,
    PersonalView,
);

/// Finishes the outstanding writes of the personal view, on a worker.
type PersonalFlush = Box<dyn FnOnce() -> Option<String> + Send>;

/// Rest after the last change of the personal view before it is written.
const PERSONAL_DELAY: Duration = Duration::from_millis(300);

struct PersonalSave {
    view: PersonalView,
    receiver: mpsc::Receiver<Result<(), String>>,
}

/// Folder of the user profile for the personal view of projects whose own
/// folder is read-only.
fn personal_profile(navigation_dir: Option<&Path>) -> Option<PathBuf> {
    Some(navigation_dir?.with_file_name("project-personal"))
}

struct CreateRequest {
    name: String,
    mapping_store: Option<PathBuf>,
    discover: fn() -> Result<Discovered, String>,
    /// Creates the folder skeleton, including these plugin registrations.
    folders: Option<FolderRegistrations>,
}

/// Creates the folder skeleton of a new project. The project itself already
/// exists, so every problem is a note and never fails the creation.
fn create_folders(manifest: &Path, registrations: &FolderRegistrations) -> Option<String> {
    let directory = manifest.parent()?;
    let (names, error) = registrations.collect(directory);
    let mut notes: Vec<_> = error
        .map(|error| format!("Folders of installed plugins not created: {error}."))
        .into_iter()
        .collect();
    notes.extend(
        canexus_project::create_project_folders(directory, names.iter().map(String::as_str))
            .into_iter()
            .map(|failed| format!("Folder {} not created: {}.", failed.folder, failed.error)),
    );
    if let Err(error) = crate::script_ui::stub::install_for_new_project(directory) {
        notes.push(format!(
            "Editor information for scripts not written: {error}."
        ));
    }
    (!notes.is_empty()).then(|| notes.join(" "))
}

struct ProjectJob {
    receiver: mpsc::Receiver<Result<OpenedProject, String>>,
    label: String,
}

impl ProjectJob {
    /// Starts loading `path`. The path is made absolute on the worker thread
    /// (see [`absolute_argument`]) because that touches the filesystem.
    fn start(
        path: &str,
        navigation_dir: Option<PathBuf>,
        recent_store: Option<PathBuf>,
        flush: Option<PersonalFlush>,
    ) -> Result<Self, String> {
        if path.len() > MAX_PATH_BYTES {
            return Err("Project path is too long".to_owned());
        }
        Ok(Self::start_path(
            PathBuf::from(path),
            navigation_dir,
            recent_store,
            None,
            flush,
        ))
    }

    fn start_path(
        typed: PathBuf,
        navigation_dir: Option<PathBuf>,
        recent_store: Option<PathBuf>,
        create: Option<CreateRequest>,
        flush: Option<PersonalFlush>,
    ) -> Self {
        let label = typed.display().to_string();
        let (sender, receiver) = mpsc::sync_channel(1);
        let failed = sender.clone();
        let spawned = thread::Builder::new()
            .name("project-load".into())
            .spawn(move || {
                let mut folder_note = None;
                // The same project may be opened again.
                let flush_note = flush.and_then(|flush| flush());
                let (candidate, assignments, discovery, mapping_store) = match create {
                    Some(request) => {
                        // Discovery is read-only and stays on the project worker.
                        let discovery = (request.discover)().ok();
                        let assignments = discovery
                            .as_ref()
                            .map(|found| initial_vector_assignments(&found.channels))
                            .unwrap_or_default();
                        let names: Vec<_> =
                            assignments.iter().map(|(name, _)| name.clone()).collect();
                        let candidate = if names.is_empty() {
                            project_start::create_manifest(&typed, &request.name)
                        } else {
                            project_start::create_manifest_with_channels(
                                &typed,
                                &request.name,
                                &names,
                            )
                        };
                        if let (Ok(manifest), Some(folders)) = (&candidate, &request.folders) {
                            folder_note = create_folders(manifest, folders);
                        }
                        (candidate, assignments, discovery, request.mapping_store)
                    }
                    None if typed.is_dir() => {
                        (Ok(typed.join("canexus.toml")), Vec::new(), None, None)
                    }
                    None => (Ok(typed), Vec::new(), None, None),
                };
                let result = candidate
                    .and_then(|path| {
                        absolute_argument(&path).map_err(|error| {
                            format!("Cannot resolve `{}`: {error}", path.display())
                        })
                    })
                    .and_then(|file| {
                        let (project, editor) = WorkspaceEdit::open_project(&file)
                            .map_err(|error| error.to_string())?;
                        let (navigation, mut warning) = match navigation_dir.as_deref() {
                            Some(dir) => match project_navigation::load(dir, &file) {
                                Ok(navigation) => (navigation, None),
                                Err(error) => {
                                    (None, Some(format!("Local navigation unavailable: {error}")))
                                }
                            },
                            None => (None, None),
                        };
                        let mapping_note = if assignments.is_empty() {
                            discovery
                                .as_ref()
                                .filter(|found| !found.channels.is_empty())
                                .map(|_| {
                                    "Detected hardware is ambiguous or exceeds the supported channel limit; configure channels manually.".to_owned()
                                })
                        } else {
                            let outcome = match mapping_store.as_deref() {
                                Some(path) => {
                                    match save_initial_assignments(path, &project, &assignments) {
                                        Ok(true) => "Local hardware assignments saved.".to_owned(),
                                        Ok(false) => {
                                            "Existing local assignments retained; review them."
                                                .to_owned()
                                        }
                                        Err(error) => {
                                            format!("Local hardware assignments not saved: {error}")
                                        }
                                    }
                                }
                                None => "No per-user mapping store is available.".to_owned(),
                            };
                            Some(format!(
                                "Created {} logical CAN channels at the editable 500 kbit/s default; verify bus timing before Start. {outcome}",
                                assignments.len()
                            ))
                        };
                        let (personal, problems) = PersonalView::load(
                            &file,
                            personal_profile(navigation_dir.as_deref()).as_deref(),
                        );
                        let personal_note = (!problems.is_empty()).then(|| {
                            format!("The project default is shown: {}.", problems.join("; "))
                        });
                        for note in [mapping_note, folder_note, flush_note, personal_note]
                            .into_iter()
                            .flatten()
                        {
                            warning = Some(match warning {
                                Some(previous) => format!("{previous} {note}"),
                                None => note,
                            });
                        }
                        let recent = project_start::remember(
                            recent_store.as_deref(),
                            &file,
                            &project.definition.name,
                        );
                        Ok((
 project, editor, navigation, warning, recent, discovery, personal,
))
                    });
                let _ = sender.send(result);
            });
        if let Err(error) = spawned {
            let _ = failed.send(Err(format!("Cannot start project load: {error}")));
        }
        Self { receiver, label }
    }

    fn poll(&self) -> Option<Result<OpenedProject, String>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("Project load worker stopped unexpectedly".to_owned()))
            }
        }
    }
}

#[derive(Debug)]
struct ResourceScanResult {
    changes: Vec<ResourceChange>,
    manifest_changed: Result<bool, String>,
    files_changed: Result<Vec<ProjectFileChange>, String>,
}

/// A single in-flight scan tagged with the project and manifest baselines.
struct ResourceScanJob {
    generation: u64,
    manifest: Arc<ManifestWatch>,
    files: Arc<ProjectFilesWatch>,
    receiver: mpsc::Receiver<ResourceScanResult>,
}

impl ResourceScanJob {
    fn start(
        watch: Arc<ResourceWatch>,
        manifest: Arc<ManifestWatch>,
        files: Arc<ProjectFilesWatch>,
        generation: u64,
    ) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let baseline = Arc::clone(&manifest);
        let watched = Arc::clone(&files);
        thread::Builder::new()
            .name("project-resource-scan".into())
            .spawn(move || {
                let changes = watch.scan();
                let manifest_changed = baseline.changed().map_err(|error| error.to_string());
                let files_changed = watched.scan().map_err(|error| error.to_string());
                let _ = sender.send(ResourceScanResult {
                    changes,
                    manifest_changed,
                    files_changed,
                });
            })?;
        Ok(Self {
            generation,
            manifest,
            files,
            receiver,
        })
    }
}

type WorkspaceSaveResult = (
    WorkspaceEdit,
    ProjectSaveDraft,
    Result<ProjectSaveReport, WorkspaceSaveError>,
    Option<(ObjectEdit, Result<(), WorkspaceSaveError>)>,
);
type ChannelDefinitions = BTreeMap<String, ChannelDefinition>;
type WorkspaceMerge = (Option<WorkspaceDefinition>, Option<WorkspaceDefinition>);

/// Bounded shared history of edits to the portable channel draft.
#[derive(Default)]
struct ChannelHistory {
    undo: Vec<ChannelDefinitions>,
    redo: Vec<ChannelDefinitions>,
}

impl ChannelHistory {
    const LIMIT: usize = 32;

    fn record(&mut self, before: ChannelDefinitions, after: &ChannelDefinitions) {
        if &before == after {
            return;
        }
        if self.undo.len() == Self::LIMIT {
            self.undo.remove(0);
        }
        self.undo.push(before);
        self.redo.clear();
    }

    fn undo(&mut self, draft: &mut ChannelDefinitions) {
        if let Some(previous) = self.undo.pop() {
            self.redo.push(std::mem::replace(draft, previous));
        }
    }

    fn redo(&mut self, draft: &mut ChannelDefinitions) {
        if let Some(next) = self.redo.pop() {
            self.undo.push(std::mem::replace(draft, next));
        }
    }
}

/// State of the project control.
pub struct ProjectUi {
    path_text: PathInput,
    creating: bool,
    new_name: String,
    new_directory: PathInput,
    create_folders: bool,
    folder_registrations: FolderRegistrations,
    project_picker: crate::file_picker::FilePicker,
    recent: RecentProjects,
    recent_query: String,
    job: Option<ProjectJob>,
    open: Option<LoadedProject>,
    initial_discovery: Option<Discovered>,
    scripts: RefCell<crate::script_ui::ScriptUi>,
    script_draft: Option<Vec<String>>,
    /// Shared project database library and ordered channel assignment draft.
    dbc_draft: ProjectDbcConfiguration,
    dbc_disabled: HashSet<(String, String)>,
    dbc_disabled_files: HashSet<String>,
    dbc_activation_dirty: bool,
    dbc_picker: crate::file_picker::FilePicker,
    dbc_replace: Option<String>,
    dbc_reload: Option<mpsc::Receiver<Result<LoadedProject, String>>>,
    dbc_message: Option<String>,
    /// DBC inputs to republish once a saved DBC edit has been published.
    saved_dbcs: Option<Vec<ProjectDbcInput>>,
    symbol_draft: Option<(ObjectEdit, SymbolCatalog)>,
    symbol_generation: u64,
    workspace_edit: Option<WorkspaceEdit>,
    workspace_save: Option<mpsc::Receiver<WorkspaceSaveResult>>,
    workspace_message: Option<String>,
    save_status: StatusKind,
    workspace_merge: Option<WorkspaceMerge>,
    retry_workspace: Option<Option<WorkspaceDefinition>>,
    save_files: Vec<ProjectFileOutcome>,
    /// Asks what to keep of values that were also changed on disk.
    conflicts: Option<conflicts::ConflictDialog>,
    /// Decisions of the save that is being repeated.
    conflict_choices: ConflictChoices,
    workspace_merge_pending: bool,
    save_recovery_required: bool,
    save_reload_required: bool,
    navigation_dir: Option<PathBuf>,
    navigation: Option<Navigation>,
    navigation_save: Option<mpsc::Receiver<Result<(), String>>>,
    navigation_pending: Option<(PathBuf, Navigation)>,
    /// What differs from the project default for this person.
    personal: PersonalView,
    /// Last view that was read or written without an error.
    personal_stored: PersonalView,
    personal_save: Option<PersonalSave>,
    /// A changed place of an ELF on this computer, being written and read.
    local_elf: Option<mpsc::Receiver<Result<LoadedProject, String>>>,
    /// Time of the next write.
    personal_due: Option<Instant>,
    channel_draft: ChannelDefinitions,
    channel_history: ChannelHistory,
    new_channel_name: String,
    channel_message: Option<String>,
    close_pending: bool,
    error: Option<String>,
    /// Writes the bundled demo project off the GUI thread.
    demo_job: Option<mpsc::Receiver<Result<PathBuf, String>>>,
    /// Set once the demo project was requested for opening; the host takes it
    /// to select the matching capture source.
    demo_requested: bool,
    channels: ChannelMapUi,
    watch: Option<Arc<ResourceWatch>>,
    manifest_watch: Option<Arc<ManifestWatch>>,
    manifest_changed: Result<bool, String>,
    files_watch: Option<Arc<ProjectFilesWatch>>,
    files_changed: Result<Vec<ProjectFileChange>, String>,
    scan_job: Option<ResourceScanJob>,
    watch_generation: u64,
    symbol_favorites: crate::symbol_favorites::SymbolFavorites,
    xcp_monitors: RefCell<Vec<canexus_project::ElfRevisionMonitor>>,
    auto_reload_elf: Cell<bool>,
    next_scan: Instant,
    changes: BTreeMap<(ResourceKind, usize), ResourceChange>,
    scan_error: Option<String>,
}

/// Files that the ECU files name.
const FIRMWARE: [ResourceKind; 2] = [ResourceKind::Elf, ResourceKind::A2l];

/// The firmware files of one kind that the project and its ECUs name, in the
/// order in which a project is opened.
fn firmware_files(project: &LoadedProject, kind: ResourceKind) -> Vec<String> {
    let listed = project.definition.resources.get(&kind);
    let mut files = listed.cloned().unwrap_or_default();
    let ecus = canexus_project::xcp_ecu::ecu_definitions(&project.objects);
    for ecu in ecus.into_iter().filter_map(Result::ok) {
        let file = match kind {
            ResourceKind::Elf => ecu.elf,
            _ => ecu.a2l,
        };
        if let Some(file) = file.filter(|file| !files.contains(file)) {
            files.push(file);
        }
    }
    files
}

impl ProjectUi {
    /// Creates an empty control using the per-user channel-map store.
    #[must_use]
    pub fn new() -> Self {
        Self::with_store_path(crate::channel_map_ui::default_store_path())
    }

    /// Creates an empty control with an explicit channel-map store path.
    #[must_use]
    pub fn with_store_path(store_path: Option<PathBuf>) -> Self {
        Self {
            path_text: PathInput::default(),
            creating: false,
            new_name: String::new(),
            new_directory: PathInput::default(),
            create_folders: true,
            folder_registrations: FolderRegistrations::default(),
            project_picker: crate::file_picker::FilePicker::default(),
            recent: RecentProjects::new(
                store_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(|dir| dir.join("recent-projects.json")),
            ),
            recent_query: String::new(),
            job: None,
            open: None,
            initial_discovery: None,
            scripts: RefCell::new(crate::script_ui::ScriptUi::with_store(
                store_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(|dir| dir.join("script-preferences")),
            )),
            script_draft: None,
            dbc_draft: ProjectDbcConfiguration::default(),
            dbc_disabled: HashSet::new(),
            dbc_disabled_files: HashSet::new(),
            dbc_activation_dirty: false,
            dbc_picker: crate::file_picker::FilePicker::default(),
            dbc_replace: None,
            dbc_reload: None,
            dbc_message: None,
            saved_dbcs: None,
            symbol_draft: None,
            symbol_generation: 0,
            workspace_edit: None,
            workspace_save: None,
            workspace_message: None,
            save_status: StatusKind::Neutral,
            workspace_merge: None,
            retry_workspace: None,
            save_files: Vec::new(),
            conflicts: None,
            conflict_choices: ConflictChoices::default(),
            workspace_merge_pending: false,
            save_recovery_required: false,
            save_reload_required: false,
            navigation_dir: store_path
                .as_deref()
                .and_then(Path::parent)
                .map(|dir| dir.join("project-navigation")),
            navigation: None,
            navigation_save: None,
            navigation_pending: None,
            personal: PersonalView::default(),
            personal_stored: PersonalView::default(),
            personal_save: None,
            local_elf: None,
            personal_due: None,
            channel_draft: BTreeMap::new(),
            channel_history: ChannelHistory::default(),
            new_channel_name: String::new(),
            channel_message: None,
            close_pending: false,
            error: None,
            demo_job: None,
            demo_requested: false,
            channels: ChannelMapUi::new(store_path),
            watch: None,
            manifest_watch: None,
            manifest_changed: Ok(false),
            files_watch: None,
            files_changed: Ok(Vec::new()),
            scan_job: None,
            watch_generation: 0,
            symbol_favorites: Default::default(),
            xcp_monitors: RefCell::default(),
            auto_reload_elf: Cell::new(true),
            next_scan: Instant::now(),
            changes: BTreeMap::new(),
            scan_error: None,
        }
    }

    /// True while a project, mapping operation or resource scan is in flight
    /// (repaint hint).
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.close_pending
            || self.demo_job.is_some()
            || self.job.is_some()
            || self.workspace_save.is_some()
            || self.dbc_reload.is_some()
            || self.local_elf.is_some()
            || self.navigation_busy()
            || self.scripts.borrow().pending_reference_edit()
            || self.channels.is_busy()
            || self.scan_job.is_some()
            || self.recent.is_loading()
    }

    /// Returns only resolved, saved mappings of the current open project.
    /// Pending loads and failed mapping operations must not allow a start.
    pub(crate) fn hardware_setup(
        &self,
    ) -> Result<Option<(&LoadedProject, &[crate::channel_map_ui::DisplayRow])>, String> {
        if self.close_pending {
            return Err("Project is closing".into());
        }
        if self.job.is_some() {
            return Err("Project is loading".into());
        }
        if let Some(error) = &self.error {
            return Err(format!("Project: {error}"));
        }
        let Some(project) = &self.open else {
            return Ok(None);
        };
        if self.workspace_save.is_some() || self.channel_draft_dirty() {
            return Err("Save or discard measurement channel changes before starting".into());
        }
        if self.channels.is_busy() {
            return Err("Channel mappings are loading or saving".into());
        }
        if let Some(error) = self.channels.error() {
            return Err(error.to_owned());
        }
        Ok(Some((project, self.channels.rows())))
    }

    /// Supplies a completed new-project discovery to the hardware setup host.
    pub(crate) fn take_initial_discovery(&mut self) -> Option<Discovered> {
        self.initial_discovery.take()
    }

    /// Offers a discovery snapshot to the local mapping worker without
    /// modifying the portable project or any unsaved channel definitions.
    pub(crate) fn offer_auto_mapping(&mut self, devices: &[ChannelRow]) {
        if !self.workspace_busy() && !self.channel_draft_dirty() && !self.save_recovery_required {
            self.channels.offer_auto_mapping(devices);
        }
    }

    /// Identity of the currently loaded/saved mapping state.
    pub(crate) fn hardware_setup_revision(&self) -> u64 {
        self.channels.revision()
    }

    /// Currently open project, if any.
    #[must_use]
    pub fn open_project(&self) -> Option<&LoadedProject> {
        self.open.as_ref()
    }

    /// Current logical symbol bindings, including unsaved edits.
    pub(crate) fn symbol_catalog(&self) -> Option<&SymbolCatalog> {
        self.symbol_draft
            .as_ref()
            .map(|(_, view)| view)
            .or_else(|| self.open.as_ref().map(|p| &p.objects))
    }

    /// Whether [`Self::symbol_catalog`] differs from the saved project.
    pub(crate) fn has_symbol_draft(&self) -> bool {
        self.symbol_draft.is_some()
    }

    pub(crate) fn symbol_generation(&self) -> u64 {
        self.symbol_generation
    }

    /// Apply an explicit resolution choice in memory only. Normal Save
    /// Project publishes the owner file after checking the original bytes.
    pub(crate) fn stage_symbol_edit(
        &mut self,
        id: ObjectId,
        table: toml::Table,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("Finish the pending project operation before editing symbols".into());
        }
        if !matches!(
            id.0,
            ObjectKind::Symbols
                | ObjectKind::Measurements
                | ObjectKind::Calibration
                | ObjectKind::Metadata
        ) {
            return Err("Expected a symbol binding owner".into());
        }
        self.stage_object(id, Some(table))?;
        self.symbol_generation = self.symbol_generation.wrapping_add(1);
        Ok(())
    }

    /// Stage changed limits of calibration parameters. They do not affect
    /// symbols, so loaded symbol indexes stay valid.
    pub(crate) fn stage_xcp_metadata(
        &mut self,
        id: ObjectId,
        table: toml::Table,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("Finish the pending project operation before editing limits".into());
        }
        if id.0 != ObjectKind::Metadata {
            return Err("Expected parameter metadata".into());
        }
        self.stage_object(id, Some(table))
    }

    /// Stage a new or changed parameter set, or its deletion with `None`.
    /// Like limits, sets do not affect symbols.
    pub(crate) fn stage_parameter_set(
        &mut self,
        id: ObjectId,
        table: Option<toml::Table>,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err(
                "Finish the pending project operation before editing parameter sets".into(),
            );
        }
        if id.0 != ObjectKind::Calibration {
            return Err("Expected a parameter set".into());
        }
        self.stage_object(id, table)
    }

    /// Stage a new or changed measurement list, or its deletion with `None`.
    /// The ECU definition and symbol index are untouched.
    pub(crate) fn stage_measurement_list(
        &mut self,
        id: ObjectId,
        table: Option<toml::Table>,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("Finish the pending project operation first".into());
        }
        if id.0 != ObjectKind::Measurements {
            return Err("Expected a measurement list".into());
        }
        self.stage_object(id, table)
    }

    /// Triggers by the name of their file, unsaved edits included.
    pub(crate) fn triggers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.objects_of(ObjectKind::Triggers)
    }

    /// Stage a new or changed trigger, or its deletion with `None`.
    pub(crate) fn stage_trigger(
        &mut self,
        id: &str,
        table: Option<toml::Table>,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("finish the pending project operation first".into());
        }
        self.stage_object(ObjectId(ObjectKind::Triggers, id.to_owned()), table)
    }

    /// Computed signals by the name of their file, unsaved edits included.
    pub(crate) fn computed(&self) -> impl Iterator<Item = (&str, &str)> {
        self.objects_of(ObjectKind::Computed)
    }

    /// Stage a new or changed computed signal, or its deletion with `None`.
    pub(crate) fn stage_computed(
        &mut self,
        id: &str,
        table: Option<toml::Table>,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("finish the pending project operation first".into());
        }
        self.stage_object(ObjectId(ObjectKind::Computed, id.to_owned()), table)
    }

    /// Trace presets by the name of their file, unsaved edits included.
    pub(crate) fn trace_presets(&self) -> impl Iterator<Item = (&str, &str)> {
        self.objects_of(ObjectKind::TracePresets)
    }

    /// Stage a new or changed Trace preset, or its deletion with `None`.
    pub(crate) fn stage_trace_preset(
        &mut self,
        id: &str,
        table: Option<toml::Table>,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("finish the pending project operation first".into());
        }
        self.stage_object(ObjectId(ObjectKind::TracePresets, id.to_owned()), table)
    }

    pub(crate) fn diagnostic_profiles(&self) -> impl Iterator<Item = (&str, &str)> {
        self.objects_of(ObjectKind::Diagnostics)
    }

    pub(crate) fn stage_diagnostic_profile(
        &mut self,
        id: &str,
        table: toml::Table,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("finish the pending project operation first".into());
        }
        self.stage_object(
            ObjectId(ObjectKind::Diagnostics, id.to_owned()),
            Some(table),
        )
    }

    /// Macros by the name of their file, unsaved edits included.
    pub(crate) fn macros(&self) -> impl Iterator<Item = (&str, &str)> {
        self.objects_of(ObjectKind::Macros)
    }

    /// Stage a new or changed macro, or its deletion with `None`.
    pub(crate) fn stage_macro(
        &mut self,
        id: &str,
        table: Option<toml::Table>,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("finish the pending project operation first".into());
        }
        self.stage_object(ObjectId(ObjectKind::Macros, id.to_owned()), table)
    }

    fn objects_of(&self, kind: ObjectKind) -> impl Iterator<Item = (&str, &str)> {
        let files = self.symbol_catalog().map(SymbolCatalog::files);
        files
            .into_iter()
            .flatten()
            .filter(move |(id, _)| id.0 == kind)
            .map(|(id, file)| (id.1.as_str(), file.text.as_str()))
    }

    /// Stage one shared object or, with `None`, its deletion. The saved
    /// content discards its draft.
    fn stage_object(&mut self, id: ObjectId, table: Option<toml::Table>) -> Result<(), String> {
        let project = self.open.as_ref().ok_or("No project is open")?;
        let mut edit = self.symbol_draft.as_ref().map_or_else(
            || ObjectEdit::from_open_project(project),
            |(edit, _)| edit.clone(),
        );
        let original = edit
            .baseline()
            .files()
            .get(&id)
            .map(|file| {
                file.text
                    .trim_start_matches('\u{feff}')
                    .parse::<toml::Table>()
            })
            .transpose()
            .map_err(|e| e.to_string())?;
        // A new metadata file without an entry is not worth creating.
        let empty = original.is_none()
            && table
                .as_ref()
                .and_then(|table| table.get("metadata"))
                .and_then(toml::Value::as_table)
                .is_some_and(toml::Table::is_empty);
        if original == table || empty {
            edit.discard(&id);
        } else {
            edit.stage(id, table).map_err(|e| e.to_string())?;
        }
        let view = edit
            .staged_catalog(&project.definition)
            .map_err(|e| e.to_string())?;
        self.symbol_draft = (!edit.drafts().is_empty()).then_some((edit, view));
        Ok(())
    }

    /// ECU definitions as raw tables, including unsaved edits, sorted by ID.
    pub(crate) fn xcp_ecu_tables(&self) -> Vec<(String, Result<toml::Table, String>)> {
        self.symbol_catalog()
            .map(|catalog| {
                catalog
                    .files()
                    .iter()
                    .filter(|(ObjectId(kind, _), _)| *kind == ObjectKind::Ecus)
                    .map(|(ObjectId(_, id), fragment)| {
                        (
                            id.clone(),
                            fragment
                                .text
                                .trim_start_matches('\u{feff}')
                                .parse::<toml::Table>()
                                .map_err(|error| error.to_string()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Logical channels of the open project, unsaved edits included.
    pub(crate) fn channel_count(&self) -> usize {
        self.open.as_ref().map_or(0, |_| self.channel_draft.len())
    }

    /// Number of ECU definitions, without parsing them.
    pub(crate) fn xcp_ecu_count(&self) -> usize {
        self.symbol_catalog().map_or(0, |catalog| {
            catalog
                .files()
                .iter()
                .filter(|(ObjectId(kind, _), _)| *kind == ObjectKind::Ecus)
                .count()
        })
    }

    /// Stage a changed ECU definition in memory; Save Project publishes it.
    /// Staging the saved content again discards the draft.
    pub(crate) fn stage_xcp_ecu_edit(
        &mut self,
        id: String,
        table: toml::Table,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("Finish the pending project operation before editing an ECU".into());
        }
        let project = self.open.as_ref().ok_or("No project is open")?;
        let text = toml::to_string(&table).map_err(|error| error.to_string())?;
        let ecu = canexus_project::xcp_ecu::parse_ecu(&id, &text)
            .map_err(|error| format!("{}: {:?}", error.field, error.reason))?;
        if let Some(route) = &ecu.transport {
            if !project.definition.channels.contains_key(&route.channel) {
                return Err("Select a saved logical project channel".into());
            }
        }
        let key = ObjectId(ObjectKind::Ecus, id);
        let mut edit = self.symbol_draft.as_ref().map_or_else(
            || ObjectEdit::from_open_project(project),
            |(edit, _)| edit.clone(),
        );
        let original = edit
            .baseline()
            .files()
            .get(&key)
            .map(|file| {
                file.text
                    .trim_start_matches('\u{feff}')
                    .parse::<toml::Table>()
            })
            .transpose()
            .map_err(|e| e.to_string())?;
        if original.is_none() && !edit.drafts().contains_key(&key) {
            return Err("This ECU is not in the project".into());
        }
        // Measurement settings do not affect symbols, so changing a rate
        // keeps loaded symbol indexes and the browsing state valid.
        let without_daq = |table: &toml::Table| {
            let mut table = table.clone();
            table.remove("daq");
            table
        };
        let symbols_changed = self
            .xcp_ecu_tables()
            .iter()
            .find(|(id, _)| *id == key.1)
            .and_then(|(_, table)| table.as_ref().ok())
            .is_none_or(|current| without_daq(current) != without_daq(&table));
        if original.as_ref() == Some(&table) {
            edit.discard(&key);
        } else {
            edit.stage(key, Some(table)).map_err(|e| e.to_string())?;
        }
        let view = edit
            .staged_catalog(&project.definition)
            .map_err(|e| e.to_string())?;
        self.symbol_draft = (!edit.drafts().is_empty()).then_some((edit, view));
        if symbols_changed {
            self.symbol_generation = self.symbol_generation.wrapping_add(1);
        }
        Ok(())
    }

    /// Stage a new shared ECU without publishing files or enabling runtime access.
    pub(crate) fn stage_new_xcp_ecu(
        &mut self,
        id: String,
        table: toml::Table,
    ) -> Result<(), String> {
        if self.workspace_busy() || self.save_recovery_required || self.workspace_merge_pending {
            return Err("Finish the pending project operation before adding an ECU".into());
        }
        let project = self.open.as_ref().ok_or("No project is open")?;
        let key = ObjectId(ObjectKind::Ecus, id);
        let mut edit = self.symbol_draft.as_ref().map_or_else(
            || ObjectEdit::from_open_project(project),
            |(edit, _)| edit.clone(),
        );
        if edit.baseline().files().contains_key(&key) || edit.drafts().contains_key(&key) {
            return Err("An ECU with this ID already exists".into());
        }
        let text = toml::to_string(&table).map_err(|error| error.to_string())?;
        let ecu = canexus_project::xcp_ecu::parse_ecu(&key.1, &text)
            .map_err(|error| format!("{}: {:?}", error.field, error.reason))?;
        if let Some(route) = &ecu.transport {
            if !project.definition.channels.contains_key(&route.channel) {
                return Err("Select a saved logical project channel".into());
            }
        }
        edit.stage(key, Some(table))
            .map_err(|error| error.to_string())?;
        let view = edit
            .staged_catalog(&project.definition)
            .map_err(|error| error.to_string())?;
        self.symbol_draft = Some((edit, view));
        self.symbol_generation = self.symbol_generation.wrapping_add(1);
        Ok(())
    }

    /// Synchronizes the project-wide controller even when no widget is visible.
    pub(crate) fn poll_scripts(
        &self,
        live: Option<crate::service_link::LiveService>,
        measurement_active: bool,
        dbcs: &crate::dbc_library::DbcLibrary,
        canopen: &crate::canopen_sources::CanopenSources,
        ctx: &egui::Context,
    ) {
        let mut scripts = self.scripts.borrow_mut();
        if live.is_some() {
            scripts.set_channels(crate::service_link::ScriptChannels {
                // Same order as the desktop channels, see logical_channel_scope.
                logical: self.open_project().map_or_else(Vec::new, |project| {
                    project.definition.channels.keys().cloned().collect()
                }),
                dbcs: dbcs.snapshot(),
                pdos: canopen.loaded(),
                loading: canopen.is_loading(),
            });
        }
        scripts.set_live(live);
        scripts.set_measurement_active(measurement_active);
        scripts.poll(ctx);
    }

    /// Whether scripts run with the replay of a recording.
    pub(crate) fn scripts_during_replay(&self) -> bool {
        self.scripts.borrow().replay_enabled()
    }

    /// Script expressions of the open project (for the trigger editor).
    pub(crate) fn script_expressions(&self) -> Vec<String> {
        self.scripts.borrow().expressions()
    }

    /// Starts a project script for a trigger action under the Script
    /// Manager's own gates.
    pub(crate) fn start_script_for_trigger(
        &self,
        expression: &str,
    ) -> crate::trigger_host::ScriptOutcome {
        self.scripts.borrow_mut().start_for_trigger(expression)
    }

    /// Enables or disables mirroring of script output into the Write Console.
    pub(crate) fn set_script_console_mirror(&self, on: bool) {
        self.scripts.borrow().console().set_mirror(on);
    }

    /// Hands queued script output lines to `emit(severity, source, text)`.
    pub(crate) fn drain_script_console(
        &self,
        emit: &mut dyn FnMut(crate::write_console::Severity, String, String),
    ) {
        self.scripts.borrow().console().drain(emit);
    }

    /// Renders a view of the shared manager; closing it never stops scripts.
    pub(crate) fn show_scripts(&self, ui: &mut egui::Ui) {
        let edit_allowed = !self.workspace_busy();
        self.scripts
            .borrow_mut()
            .show(ui, edit_allowed, self.script_draft.as_deref());
    }

    /// Revoke prepared sessions on reload even when the owner widget is hidden.
    pub(crate) fn track_xcp_elf(&self, monitor: canexus_project::ElfRevisionMonitor) {
        let mut monitors = self.xcp_monitors.borrow_mut();
        monitors.retain(canexus_project::ElfRevisionMonitor::is_current);
        if self.manifest_stale() || monitors.len() >= 64 {
            monitor.invalidate();
        } else {
            monitors.push(monitor);
        }
    }

    /// Identifies the project watch scope even when a reload keeps the same ELF path.
    pub(crate) fn symbol_favorites(&self) -> &crate::symbol_favorites::SymbolFavorites {
        &self.symbol_favorites
    }

    pub(crate) fn symbol_favorites_mut(&mut self) -> &mut crate::symbol_favorites::SymbolFavorites {
        &mut self.symbol_favorites
    }

    /// Follows the open project. Call it every frame.
    pub(crate) fn follow_symbol_favorites(&mut self) {
        self.symbol_favorites.follow(self.open.as_ref());
    }

    pub(crate) fn elf_generation(&self) -> u64 {
        self.watch_generation
    }

    /// Current present metadata revision, separate from the open-project
    /// generation. A worker still verifies contents before using a binding.
    pub(crate) fn elf_revision(&self, index: usize) -> Option<FileRevision> {
        if self.job.is_some()
            || self.close_pending
            || self.scan_error.is_some()
            || self.manifest_stale()
            || self.changes.contains_key(&(ResourceKind::Elf, index))
        {
            return None;
        }
        let resource = self
            .open
            .as_ref()?
            .resources
            .iter()
            .find(|resource| resource.kind == ResourceKind::Elf && resource.index == index)?;
        match resource.revision {
            ResourceRevision::Present(revision) => Some(revision),
            ResourceRevision::Unavailable(_) => None,
        }
    }

    pub(crate) fn elf_snapshot_current(&self, index: usize) -> bool {
        self.elf_revision(index).is_some()
    }

    pub(crate) fn auto_reload_elf(&self) -> bool {
        self.auto_reload_elf.get()
    }

    pub(crate) fn set_auto_reload_elf(&self, enabled: bool) {
        self.auto_reload_elf.set(enabled);
    }

    fn manifest_stale(&self) -> bool {
        !matches!(self.manifest_changed, Ok(false))
    }

    /// Whether files of the open project differ from what is open.
    pub(crate) fn changed_on_disk(&self) -> bool {
        self.manifest_stale()
            || !self.changes.is_empty()
            || !self.files_changed.as_ref().is_ok_and(Vec::is_empty)
    }

    fn set_manifest_baseline(&mut self, editor: &WorkspaceEdit) {
        self.manifest_watch = Some(Arc::new(editor.manifest_watch()));
        self.manifest_changed = Ok(false);
    }

    /// Forgets the question of a save of another project.
    fn clear_conflicts(&mut self) {
        self.conflicts = None;
        self.conflict_choices = ConflictChoices::default();
    }

    /// Takes the pages and objects of the open project as the state to which
    /// the files on disk are compared. Call it after opening and after a save.
    fn set_files_baseline(&mut self) {
        self.files_watch = self
            .open
            .as_ref()
            .zip(self.workspace_edit.as_ref())
            .map(|(project, editor)| Arc::new(ProjectFilesWatch::new(project, editor)));
        self.files_changed = Ok(Vec::new());
    }

    pub(crate) fn workspace_busy(&self) -> bool {
        self.workspace_save.is_some()
            || self.dbc_reload.is_some()
            || self.local_elf.is_some()
            || self.scripts.borrow().pending_reference_edit()
            || self.job.is_some()
            || self.close_pending
    }

    /// Path of the ELF that this computer has at another place than the
    /// project says.
    pub(crate) fn local_elf(&self, expression: &str) -> Option<&Path> {
        self.open
            .as_ref()?
            .resources
            .iter()
            .find(|resource| {
                resource.kind == ResourceKind::Elf
                    && resource.personal
                    && resource.expression == expression
            })
            .map(|resource| resource.path.as_path())
    }

    /// Says where this computer has an ELF of the project; `None` returns to
    /// the path of the project. Changes no project file and no draft.
    pub(crate) fn set_local_elf(
        &mut self,
        expression: String,
        path: Option<PathBuf>,
    ) -> Result<(), String> {
        if self.workspace_busy() {
            return Err("The project is busy. Try again.".into());
        }
        let file = self
            .open
            .as_ref()
            .ok_or("No project is open.")?
            .instance
            .project_file()
            .to_path_buf();
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("project-local-elf".into())
            .spawn(move || {
                let result = canexus_project::set_local_elf(&file, &expression, path.as_deref())
                    .and_then(|()| canexus_project::load(&file))
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            })
            .map_err(|error| error.to_string())?;
        self.local_elf = Some(receiver);
        Ok(())
    }

    /// Reads the firmware files again if the saved ECUs name others than
    /// those that are open.
    fn refresh_firmware(&mut self) {
        let Some(project) = &self.open else {
            return;
        };
        let known = |kind, expression: &String| {
            let mut open = project.resources.iter();
            open.any(|file| file.kind == kind && file.expression == *expression)
        };
        if FIRMWARE
            .iter()
            .all(|&kind| firmware_files(project, kind).iter().all(|e| known(kind, e)))
        {
            return;
        }
        let file = project.instance.project_file().to_path_buf();
        let (sender, receiver) = mpsc::sync_channel(1);
        let started = thread::Builder::new()
            .name("project-firmware".into())
            .spawn(move || {
                let _ = sender.send(canexus_project::load(&file).map_err(|e| e.to_string()));
            });
        if started.is_ok() {
            self.local_elf = Some(receiver);
        }
    }

    /// Takes over the ELF files and new A2L files, and nothing else, of the
    /// project as read again: other files keep their revision, and drafts stay.
    fn poll_local_elf(&mut self) {
        let Some(receiver) = &self.local_elf else {
            return;
        };
        let loaded = match receiver.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => Err("worker stopped".into()),
        };
        self.local_elf = None;
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                self.workspace_message = Some(format!("Firmware files: {error}"));
                return;
            }
        };
        let Some(project) = &mut self.open else {
            return;
        };
        for kind in FIRMWARE {
            // The project files can have changed on disk; which files belong
            // to the project stays as open.
            let find = |resources: &[ResolvedResource], expression: &str| {
                let mut files = resources.iter();
                files
                    .find(|file| file.kind == kind && file.expression == expression)
                    .cloned()
            };
            let files: Vec<_> = firmware_files(project, kind)
                .iter()
                .enumerate()
                .filter_map(|(index, expression)| {
                    let open = find(&project.resources, expression);
                    let read = find(&loaded.resources, expression);
                    let file = match kind {
                        ResourceKind::Elf => read.or(open),
                        _ => open.or(read),
                    };
                    file.map(|file| ResolvedResource { index, ..file })
                })
                .collect();
            project.resources.retain(|file| file.kind != kind);
            project.resources.extend(files);
        }
        project
            .resources
            .sort_by_key(|file| (file.kind, file.index));
        let is_firmware = |diagnostic: &Diagnostic| {
            diagnostic.key_path.starts_with("resources.elf[")
                || diagnostic.key_path.starts_with("resources.a2l[")
                || diagnostic.code == canexus_project::DiagnosticCode::LocalFirmware
        };
        project.diagnostics.retain(|entry| !is_firmware(entry));
        project
            .diagnostics
            .extend(loaded.diagnostics.into_iter().filter(is_firmware));
        for monitor in self.xcp_monitors.get_mut().drain(..) {
            monitor.invalidate();
        }
        self.watch_generation += 1;
        self.watch = Some(Arc::new(ResourceWatch::new(project)));
        self.next_scan = Instant::now() + RESOURCE_SCAN_INTERVAL;
        self.changes
            .retain(|(kind, _), _| *kind != ResourceKind::Elf);
        self.publish_facts();
    }

    fn dbc_draft_dirty(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|project| self.portable_dbcs() != project.definition.dbcs())
    }

    /// The DBC draft as saved in the manifest: files found in the project
    /// folder are written only once they are assigned to a channel.
    fn portable_dbcs(&self) -> ProjectDbcConfiguration {
        let mut dbcs = self.dbc_draft.clone();
        if let Some(project) = &self.open {
            dbcs.library.retain(|path| {
                !is_discovered_dbc(project, path)
                    || dbcs
                        .assignments
                        .values()
                        .any(|entries| entries.contains(path))
            });
        }
        dbcs
    }

    /// DBC inputs to decode with after a saved DBC list or scope edit.
    pub(crate) fn take_saved_dbcs(&mut self) -> Option<Vec<ProjectDbcInput>> {
        self.saved_dbcs.take()
    }

    fn channel_draft_dirty(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|project| self.channel_draft != project.definition.channels)
    }

    /// Whether a portable configuration draft other than the workspace is dirty.
    pub(crate) fn configuration_dirty(&self) -> bool {
        self.save_recovery_required
            || self.symbol_draft.is_some()
            || self.channel_draft_dirty()
            || self.dbc_draft_dirty()
            || self.script_draft.is_some()
            || self.scripts.borrow().pending_reference_edit()
    }

    /// Whether an unsaved change could affect a running measurement. Limits,
    /// parameter sets, triggers, computed signals, Trace presets and macros apply
    /// as soon as they are entered and are only written to their files, so they
    /// can be saved at any time.
    pub(crate) fn save_needs_stop(&self) -> bool {
        let objects = self.symbol_draft.as_ref().is_some_and(|(edit, _)| {
            edit.drafts().keys().any(|id| {
                !matches!(
                    id.0,
                    ObjectKind::Calibration
                        | ObjectKind::Metadata
                        | ObjectKind::Triggers
                        | ObjectKind::Computed
                        | ObjectKind::Diagnostics
                        | ObjectKind::TracePresets
                        | ObjectKind::Macros
                )
            })
        });
        self.save_recovery_required
            || objects
            || self.channel_draft_dirty()
            || self.dbc_draft_dirty()
            || self.script_draft.is_some()
            || self.scripts.borrow().pending_reference_edit()
    }

    /// Stages a script reference edit without writing the project.
    fn stage_script_references(&mut self) {
        if let Some(references) = self.scripts.get_mut().take_reference_edit() {
            let committed = self
                .open
                .as_ref()
                .and_then(|project| project.definition.resources.get(&ResourceKind::Scripts))
                .map_or(&[][..], Vec::as_slice);
            if references == committed {
                self.script_draft = None;
                self.scripts
                    .get_mut()
                    .reference_edit_failed("No unsaved script references".into());
            } else {
                self.script_draft = Some(references);
            }
        }
    }

    /// Discards configuration drafts that have not been published.
    pub(crate) fn discard_configuration_drafts(&mut self) {
        self.stage_script_references();
        if self.workspace_busy() {
            return;
        }
        if self.symbol_draft.take().is_some() {
            self.symbol_generation = self.symbol_generation.wrapping_add(1);
        }
        if let Some(project) = &self.open {
            self.channel_draft.clone_from(&project.definition.channels);
            self.dbc_draft = library_draft(project);
        }
        self.dbc_message = None;
        self.channel_history = ChannelHistory::default();
        self.channel_message = None;
        self.workspace_message = None;
        self.save_status = StatusKind::Neutral;
        self.save_files.clear();
        if self.script_draft.take().is_some() {
            self.scripts
                .get_mut()
                .reference_edit_failed("Unsaved script references discarded".into());
        }
    }

    /// A failed page publication may have advanced the on-disk baseline.
    pub(crate) fn save_recovery_required(&self) -> bool {
        self.save_recovery_required
    }

    /// Discards an interrupted draft by loading the actual disk state on a worker.
    /// The currently displayed project remains intact until the load succeeds.
    pub(crate) fn request_discard_reload(&mut self) -> Result<(), String> {
        self.stage_script_references();
        if self.workspace_busy() || self.channels.is_busy() || self.navigation_busy() {
            return Err("A project operation is already in progress".into());
        }
        let project = self.open.as_ref().ok_or("No project is open")?;
        self.error = None;
        let file = project.instance.project_file().to_path_buf();
        let flush = self.personal_flush();
        self.job = Some(ProjectJob::start_path(
            file,
            self.navigation_dir.clone(),
            self.recent.store.clone(),
            None,
            flush,
        ));
        Ok(())
    }

    /// Validates availability before dispatching the common save command.
    pub(crate) fn save_unavailable(&self) -> Option<String> {
        if self.open.is_none() {
            return Some("No project is open".into());
        }
        if self.workspace_busy() || self.channels.is_busy() {
            return Some("A project or mapping operation is already in progress".into());
        }
        if self.save_reload_required {
            return Some("Reload the saved project before retrying".into());
        }
        if self.workspace_merge_pending {
            return Some("Restore the saved merged layout before saving another draft".into());
        }
        if let Err(error) = self.portable_dbcs().validate(&self.channel_draft) {
            return Some(error);
        }
        if self.channel_draft_dirty() {
            return validate_channel_definitions(&self.channel_draft).err();
        }
        None
    }

    #[cfg(test)]
    fn request_channel_save(&mut self) -> Result<(), String> {
        let model = self
            .open
            .as_ref()
            .and_then(|project| project.definition.workspace.clone());
        self.request_project_save(model)
    }

    #[cfg(test)]
    pub(crate) fn request_workspace_save(
        &mut self,
        model: WorkspaceDefinition,
    ) -> Result<(), String> {
        self.request_project_save(Some(model))
    }

    /// Saves the complete portable draft on one worker, including root-only projects.
    pub(crate) fn request_project_save(
        &mut self,
        model: Option<WorkspaceDefinition>,
    ) -> Result<(), String> {
        self.stage_script_references();
        if let Some(reason) = self.save_unavailable() {
            return Err(reason);
        }
        let choices = self.conflict_choices.clone();
        let symbols = self.symbol_draft.as_ref().map(|(edit, _)| {
            let mut edit = edit.clone();
            edit.resolve(choices.clone());
            edit
        });
        let mut editor = self.workspace_edit.clone().ok_or("No project is open")?;
        editor.resolve(choices);
        let draft = ProjectSaveDraft {
            workspace: self.retry_workspace.clone().unwrap_or(model),
            channels: self
                .channel_draft_dirty()
                .then(|| self.channel_draft.clone()),
            scripts: self.script_draft.clone(),
            dbcs: self.dbc_draft_dirty().then(|| self.portable_dbcs()),
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("project-save".into())
            .spawn(move || {
                // Detect symbol conflicts before publishing even the manifest.
                // The second check at publication handles intervening edits.
                let objects = symbols.as_ref().map(ObjectEdit::preview).transpose();
                let result = match objects {
                    Ok(_) => editor.save_project(&draft),
                    // Ask for the manifest and the pages in the same question.
                    Err(WorkspaceSaveError::Conflicts(mut found)) => {
                        if let Err(WorkspaceSaveError::Conflicts(pages)) = editor.check(&draft) {
                            found.extend(pages);
                        }
                        Err(WorkspaceSaveError::Conflicts(found))
                    }
                    Err(error) => Err(error),
                };
                let published = if result.as_ref().is_ok_and(ProjectSaveReport::is_complete) {
                    symbols.map(|mut edit| {
                        let status = edit.save();
                        (edit, status)
                    })
                } else {
                    None
                };
                let _ = sender.send((editor, draft, result, published));
            })
            .map_err(|error| error.to_string())?;
        self.workspace_save = Some(receiver);
        self.workspace_message = Some("Saving project…".into());
        self.save_status = StatusKind::Info;
        self.save_files.clear();
        Ok(())
    }

    /// Adopts a published DBC list and scope edit and queues re-import.
    fn publish_saved_dbcs(&mut self, loaded: LoadedProject) {
        let Some(project) = &mut self.open else {
            return;
        };
        let is_dbc = |diagnostic: &Diagnostic| {
            diagnostic.key_path == "resources.dbc"
                || diagnostic.key_path.starts_with("resources.dbc[")
                || diagnostic.key_path.ends_with(".dbc")
                || diagnostic.key_path.contains(".dbc[")
        };
        project.definition.resources.remove(&ResourceKind::Dbc);
        if let Some(list) = loaded.definition.resources.get(&ResourceKind::Dbc) {
            project
                .definition
                .resources
                .insert(ResourceKind::Dbc, list.clone());
        }
        project
            .definition
            .dbc_assignments
            .clone_from(&loaded.definition.dbc_assignments);
        project
            .resources
            .retain(|resource| resource.kind != ResourceKind::Dbc);
        project.resources.extend(
            loaded
                .resources
                .into_iter()
                .filter(|resource| resource.kind == ResourceKind::Dbc),
        );
        project
            .resources
            .sort_by_key(|resource| (resource.kind, resource.index));
        project.diagnostics.retain(|diagnostic| !is_dbc(diagnostic));
        project
            .diagnostics
            .extend(loaded.diagnostics.into_iter().filter(is_dbc));
        for monitor in self.xcp_monitors.get_mut().drain(..) {
            monitor.invalidate();
        }
        self.watch_generation += 1;
        self.watch = Some(Arc::new(ResourceWatch::new(project)));
        self.next_scan = Instant::now() + RESOURCE_SCAN_INTERVAL;
        self.changes
            .retain(|(kind, _), _| *kind != ResourceKind::Dbc);
        self.dbc_draft = library_draft(project);
        self.dbc_disabled.retain(|(channel, path)| {
            self.dbc_draft
                .assignments
                .get(channel)
                .is_some_and(|entries| entries.contains(path))
        });
        self.dbc_disabled_files
            .retain(|path| self.dbc_draft.library.contains(path));
        self.saved_dbcs = Some(present_dbcs(project));
        self.dbc_activation_dirty = true;
        self.dbc_message = Some("DBC databases saved in canexus.toml".into());
    }

    fn publish_saved_scripts(&mut self, loaded: LoadedProject) {
        if let Some(project) = &mut self.open {
            // Only the script resource list changed. Preserve
            // other resource revisions so the watcher still
            // reports external edits, and preserve page drafts.
            project.definition.resources.remove(&ResourceKind::Scripts);
            if let Some(references) = loaded.definition.resources.get(&ResourceKind::Scripts) {
                project
                    .definition
                    .resources
                    .insert(ResourceKind::Scripts, references.clone());
            }
            project
                .resources
                .retain(|resource| resource.kind != ResourceKind::Scripts);
            project.resources.extend(
                loaded
                    .resources
                    .into_iter()
                    .filter(|resource| resource.kind == ResourceKind::Scripts),
            );
            project
                .resources
                .sort_by_key(|resource| (resource.kind, resource.index));
            let script_diagnostic = |diagnostic: &Diagnostic| {
                diagnostic.key_path == "resources.scripts"
                    || diagnostic.key_path.starts_with("resources.scripts[")
                    || diagnostic.key_path.starts_with("resources.scripts.")
            };
            project
                .diagnostics
                .retain(|diagnostic| !script_diagnostic(diagnostic));
            project
                .diagnostics
                .extend(loaded.diagnostics.into_iter().filter(script_diagnostic));
            for monitor in self.xcp_monitors.get_mut().drain(..) {
                monitor.invalidate();
            }
            self.watch_generation += 1;
            self.watch = Some(Arc::new(ResourceWatch::new(project)));
            self.next_scan = Instant::now() + RESOURCE_SCAN_INTERVAL;
            self.changes
                .retain(|(kind, _), _| *kind != ResourceKind::Scripts);
            self.scripts
                .get_mut()
                .references_saved(project, "Script references saved in canexus.toml".into());
        }
        self.script_draft = None;
    }

    pub(crate) fn workspace_message(&self) -> Option<&str> {
        self.workspace_message.as_deref()
    }

    /// The semantic status of the project save feedback.
    pub(crate) fn workspace_message_kind(&self) -> StatusKind {
        self.save_status
    }

    /// The latest save's actual file publication attempts.
    pub(crate) fn workspace_file_results(&self) -> &[ProjectFileOutcome] {
        &self.save_files
    }

    pub(crate) fn navigation(&self) -> Option<&Navigation> {
        self.navigation.as_ref()
    }

    pub(crate) fn navigation_busy(&self) -> bool {
        self.navigation_save.is_some() || self.navigation_pending.is_some()
    }

    pub(crate) fn queue_navigation(
        &mut self,
        model: &WorkspaceDefinition,
        windows: &crate::project_pages::WindowPlacement,
    ) {
        let (Some(project), Some(_)) = (&self.open, &self.navigation_dir) else {
            return;
        };
        let navigation = Navigation::from_workspace(model).with_windows(windows);
        if self.navigation.as_ref() == Some(&navigation) {
            return;
        }
        self.navigation = Some(navigation.clone());
        self.navigation_pending = Some((project.instance.project_file().to_path_buf(), navigation));
        self.start_navigation_save();
    }

    fn start_navigation_save(&mut self) {
        if self.navigation_save.is_some() {
            return;
        }
        let (Some(dir), Some((project, navigation))) =
            (self.navigation_dir.clone(), self.navigation_pending.take())
        else {
            return;
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        match thread::Builder::new()
            .name("project-local-navigation".into())
            .spawn(move || {
                let result = project_navigation::save(&dir, &project, &navigation)
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            }) {
            Ok(_) => self.navigation_save = Some(receiver),
            Err(error) => {
                self.workspace_message = Some(format!("Unable to save local navigation: {error}"))
            }
        }
    }

    fn poll_navigation_save(&mut self) {
        if let Some(receiver) = &self.navigation_save {
            match receiver.try_recv() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    self.workspace_message =
                        Some(format!("Unable to save local navigation: {error}"))
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.workspace_message = Some("Local navigation worker stopped".into())
                }
            }
            self.navigation_save = None;
        }
        self.start_navigation_save();
    }

    pub(crate) fn personal(&self) -> &PersonalView {
        &self.personal
    }

    /// Whether changes of the personal view are not on disk yet.
    pub(crate) fn personal_busy(&self) -> bool {
        self.personal_save.is_some() || self.personal_due.is_some()
    }

    /// Keeps the personal view of the open project, without a save command.
    pub(crate) fn queue_personal(&mut self, view: &PersonalView) {
        if self.open.is_some() && self.personal != *view {
            self.personal.clone_from(view);
            self.personal_due = Some(Instant::now() + PERSONAL_DELAY);
        }
    }

    fn start_personal_save(&mut self, write: impl FnOnce() -> Result<(), String> + Send + 'static) {
        let (sender, receiver) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("project-personal-view".into())
            .spawn(move || {
                let _ = sender.send(write());
            });
        match spawned {
            Ok(_) => {
                self.personal_save = Some(PersonalSave {
                    view: self.personal.clone(),
                    receiver,
                });
            }
            Err(error) => {
                self.workspace_message = Some(format!("Unable to save your view: {error}"));
            }
        }
    }

    /// The outstanding write of the personal view as one step.
    fn personal_write(
        &self,
    ) -> Option<impl FnOnce() -> Result<(), String> + Send + 'static + use<>> {
        let project = self.open.as_ref()?.instance.project_file().to_path_buf();
        let profile = personal_profile(self.navigation_dir.as_deref());
        let (view, stored) = (self.personal.clone(), self.personal_stored.clone());
        Some(move || {
            view.save(&project, profile.as_deref(), &stored)
                .map_err(|error| format!("Unable to save your view: {error}"))
        })
    }

    /// Hands running and outstanding writes over to the next worker, so that
    /// opening a project again never reads an older view.
    fn personal_flush(&mut self) -> Option<PersonalFlush> {
        let running = self.personal_save.take();
        let next = self.personal_due.take().and_then(|_| self.personal_write());
        if running.is_none() && next.is_none() {
            return None;
        }
        self.personal_stored.clone_from(&self.personal);
        Some(Box::new(move || {
            let first = running.and_then(|save| save.receiver.recv().ok()?.err());
            next.and_then(|write| write().err()).or(first)
        }))
    }

    fn poll_personal_save(&mut self) {
        if let Some(save) = &self.personal_save {
            match save.receiver.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Ok(Ok(())) => self.personal_stored.clone_from(&save.view),
                // The next change tries again.
                Ok(Err(error)) => self.workspace_message = Some(error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.workspace_message =
                        Some("Unable to save your view: worker stopped".into());
                }
            }
            self.personal_save = None;
        }
        if self.personal_due.is_some_and(|due| due <= Instant::now()) {
            self.personal_due = None;
            if let Some(write) = self.personal_write() {
                self.start_personal_save(write);
            }
        }
    }

    pub(crate) fn workspace_merge_pending(&self) -> bool {
        self.workspace_merge_pending
    }

    pub(crate) fn take_workspace_merge(&mut self) -> Option<WorkspaceMerge> {
        self.workspace_merge.take()
    }

    pub(crate) fn acknowledge_workspace_merge(&mut self) {
        self.workspace_merge_pending = false;
    }

    /// Asks what to keep if the last save found values that were also changed
    /// on disk, and saves again with the decisions.
    pub(crate) fn conflict_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.conflicts.take() else {
            return;
        };
        match dialog.show(ctx) {
            conflicts::Decision::Open => self.conflicts = Some(dialog),
            conflicts::Decision::Cancel => self.conflict_choices = ConflictChoices::default(),
            conflicts::Decision::Save => {
                dialog.decide(&mut self.conflict_choices);
                if let Err(error) = self.request_project_save(dialog.workspace) {
                    self.save_status = StatusKind::Error;
                    self.workspace_message = Some(format!("Unable to save project: {error}"));
                }
            }
        }
    }

    fn poll_workspace_save(&mut self) {
        let Some(receiver) = &self.workspace_save else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.workspace_save = None;
        if !matches!(
            &result,
            Some((_, _, Err(WorkspaceSaveError::Conflicts(_)), _))
        ) {
            self.conflict_choices = ConflictChoices::default();
        }
        self.workspace_message = Some(match result {
            Some((editor, submitted, Ok(report), symbols)) => {
                if let Some(channels) = submitted.channels {
                    if let Some(project) = &mut self.open {
                        project.definition.channels = channels;
                        self.channels.start_load(project);
                    }
                    self.channel_history = ChannelHistory::default();
                    self.channel_message =
                        Some("Measurement channels saved in canexus.toml".into());
                }
                if let Some(loaded) = report.script_project {
                    self.publish_saved_scripts(loaded);
                }
                if let Some(loaded) = report.dbc_project {
                    self.publish_saved_dbcs(loaded);
                }
                self.publish_facts();
                self.save_files = report.files;
                let symbol_error = symbols.and_then(|(edit, result)| {
                    self.save_files.extend_from_slice(edit.outcomes());
                    if let Some(project) = &mut self.open {
                        project.objects.clone_from(edit.baseline());
                    }
                    self.symbol_generation = self.symbol_generation.wrapping_add(1);
                    match result {
                        Ok(()) => {
                            self.symbol_draft = None;
                            None
                        }
                        Err(error) => {
                            // Keep the unpublished drafts and the advanced
                            // baseline so retries never replay successful files.
                            if let Some((pending, _)) = &mut self.symbol_draft {
                                *pending = edit;
                            }
                            Some(error)
                        }
                    }
                });
                let published = self
                    .save_files
                    .iter()
                    .filter(|file| file.result.is_ok())
                    .count();
                let message = match report.pages {
                    Ok(outcome) => {
                        self.save_recovery_required = false;
                        self.save_reload_required = false;
                        self.save_status = StatusKind::Success;
                        self.retry_workspace = None;
                        let saved = editor.workspace().cloned();
                        if let Some(project) = &mut self.open {
                            project.definition.workspace.clone_from(&saved);
                        }
                        let same = match (&submitted.workspace, &saved) {
                            (Some(a), Some(b)) => a.same_portable_layout(b),
                            (None, None) => true,
                            _ => false,
                        };
                        if !same {
                            self.workspace_merge = Some((submitted.workspace, saved));
                            self.workspace_merge_pending = true;
                        }
                        if let Some(error) = symbol_error {
                            self.save_status = StatusKind::Warning;
                            self.save_recovery_required = true;
                            format!("Project save incomplete ({published} file(s) published). Object drafts retained: {error}")
                        } else if published == 0
                            && outcome == WorkspaceSaveOutcome::Unchanged
                            && report.manifest == WorkspaceSaveOutcome::Unchanged
                        {
                            "Project unchanged".into()
                        } else {
                            "Project saved".into()
                        }
                    }
                    Err(error) => {
                        self.save_recovery_required = true;
                        self.save_status = StatusKind::Warning;
                        self.retry_workspace = Some(submitted.workspace);
                        format!(
                            "Project save incomplete ({published} file(s) published, manifest: {:?}): {error}. Retry the same page draft.",
                            report.manifest
                        )
                    }
                };
                self.set_manifest_baseline(&editor);
                self.manifest_changed = Ok(report.manifest_stale);
                self.workspace_edit = Some(editor);
                self.refresh_firmware();
                self.set_files_baseline();
                message
            }
            Some((editor, submitted, Err(WorkspaceSaveError::Conflicts(found)), _)) => {
                self.workspace_edit = Some(editor);
                self.save_status = StatusKind::Warning;
                let message = match found.len() {
                    1 => "Project not saved: 1 value was changed here and on disk".into(),
                    count => {
                        format!("Project not saved: {count} values were changed here and on disk")
                    }
                };
                let dialog = conflicts::ConflictDialog::new(found, submitted.workspace);
                self.conflicts = Some(dialog);
                message
            }
            Some((editor, submitted, Err(error), _)) => {
                if matches!(&error, WorkspaceSaveError::Conflict) {
                    // A stale disk baseline is not itself an unsaved edit.
                    // Keep the reload gate, but only require draft recovery
                    // when the rejected submission actually contains changes
                    // (or a previous incomplete save already needs recovery).
                    self.save_recovery_required |= self.symbol_draft.is_some()
                        || editor
                            .dirty_state(&submitted)
                            .map_or(true, |dirty| dirty.is_dirty());
                    self.save_reload_required = true;
                }
                self.save_status = StatusKind::Error;
                self.workspace_edit = Some(editor);
                format!("Unable to save project: {error}")
            }
            None => {
                self.save_recovery_required = true;
                self.save_reload_required = true;
                self.save_status = StatusKind::Error;
                "Project save worker stopped unexpectedly; reload before retrying".into()
            }
        });
    }

    /// Last open error. A failed open leaves the previous project in place.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Starts opening `path` unless a load is already running.
    pub fn request_open(&mut self, path: &str) {
        let path = path.trim();
        if self.workspace_busy()
            || self.configuration_dirty()
            || self.recent.is_editing()
            || path.is_empty()
        {
            return;
        }
        self.error = None;
        if self.navigation_busy() {
            return;
        }
        let flush = self.personal_flush();
        match ProjectJob::start(
            path,
            self.navigation_dir.clone(),
            self.recent.store.clone(),
            flush,
        ) {
            Ok(job) => self.job = Some(job),
            Err(error) => self.error = Some(error),
        }
    }

    /// True while the form for a new project is shown.
    pub(crate) fn is_creating(&self) -> bool {
        self.creating
    }

    /// Plugin storage consulted for registered folders on project creation.
    pub(crate) fn set_folder_registrations(&mut self, registrations: FolderRegistrations) {
        self.folder_registrations = registrations;
    }

    /// Creates a root manifest, optionally seeded by read-only hardware discovery.
    pub(crate) fn request_create(&mut self, directory: &str, name: &str) {
        self.request_create_with_discovery(directory, name, hardware_source::discover);
    }

    fn request_create_with_discovery(
        &mut self,
        directory: &str,
        name: &str,
        discover: fn() -> Result<Discovered, String>,
    ) {
        let directory = directory.trim();
        if self.workspace_busy()
            || self.configuration_dirty()
            || self.navigation_busy()
            || self.recent.is_editing()
            || directory.is_empty()
        {
            return;
        }
        if directory.len() > MAX_PATH_BYTES {
            self.error = Some("Project folder path is too long".into());
            return;
        }
        self.error = None;
        let flush = self.personal_flush();
        self.job = Some(ProjectJob::start_path(
            PathBuf::from(directory),
            self.navigation_dir.clone(),
            self.recent.store.clone(),
            Some(CreateRequest {
                name: name.to_owned(),
                mapping_store: self.channels.store_path().map(Path::to_path_buf),
                discover,
                folders: self
                    .create_folders
                    .then(|| self.folder_registrations.clone()),
            }),
            flush,
        ));
    }

    /// Switches the visible selection form without touching the current project.
    pub(crate) fn show_new_project(&mut self, creating: bool) {
        self.creating = creating;
        self.project_picker = Default::default();
    }

    /// Explicitly reloads the currently opened project, not the text field.
    /// A failed reload leaves the existing project and revision warnings intact.
    pub fn request_reload(&mut self) {
        if self.workspace_busy()
            || self.configuration_dirty()
            || self.navigation_busy()
            || self.recent.is_editing()
        {
            return;
        }
        if let Some(project) = &self.open {
            self.error = None;
            let file = project.instance.project_file().to_path_buf();
            let flush = self.personal_flush();
            self.job = Some(ProjectJob::start_path(
                file,
                self.navigation_dir.clone(),
                self.recent.store.clone(),
                None,
                flush,
            ));
        }
    }

    /// Schedules an explicit close; submitted store edits are not discarded.
    fn request_close(&mut self) {
        if !self.workspace_busy()
            && !self.channels.is_busy()
            && !self.configuration_dirty()
            && !self.navigation_busy()
        {
            self.close_pending = true;
        }
    }

    /// Polls project loading and metadata scans. Only an explicit open,
    /// reload or close publishes a new set of DBC inputs.
    pub fn poll(&mut self) -> Option<Vec<ProjectDbcInput>> {
        crate::project_pages::release_idle_indices(self.close_pending || self.job.is_some());
        if self.close_pending || self.job.is_some() {
            for monitor in self.xcp_monitors.get_mut().drain(..) {
                monitor.invalidate();
            }
        }
        self.recent.poll();
        self.poll_workspace_save();
        self.poll_database_reload();
        self.stage_script_references();
        self.poll_navigation_save();
        self.poll_personal_save();
        self.poll_local_elf();
        if self.close_pending {
            self.close_pending = false;
            if let Some(flush) = self.personal_flush() {
                self.start_personal_save(move || flush().map_or(Ok(()), Err));
            }
            self.scripts.get_mut().set_project(None);
            self.symbol_draft = None;
            self.symbol_generation = self.symbol_generation.wrapping_add(1);
            self.open = None;
            self.initial_discovery = None;
            self.workspace_edit = None;
            self.script_draft = None;
            self.dbc_picker = Default::default();
            self.dbc_replace = None;
            self.dbc_draft = ProjectDbcConfiguration::default();
            self.dbc_disabled.clear();
            self.dbc_disabled_files.clear();
            self.dbc_activation_dirty = true;
            self.dbc_message = None;
            self.saved_dbcs = None;
            self.retry_workspace = None;
            self.clear_conflicts();
            self.save_files.clear();
            self.workspace_message = None;
            self.workspace_merge = None;
            self.workspace_merge_pending = false;
            self.save_recovery_required = false;
            self.save_reload_required = false;
            self.save_status = StatusKind::Neutral;
            self.navigation = None;
            self.personal = PersonalView::default();
            self.personal_stored = PersonalView::default();
            self.channel_draft.clear();
            self.channel_history = ChannelHistory::default();
            self.new_channel_name.clear();
            self.channel_message = None;
            self.error = None;
            self.path_text.clear();
            self.show_new_project(false);
            self.channels.close_project();
            for monitor in self.xcp_monitors.get_mut().drain(..) {
                monitor.invalidate();
            }
            self.watch_generation += 1;
            self.watch = None;
            self.manifest_watch = None;
            self.manifest_changed = Ok(false);
            self.set_files_baseline();
            self.changes.clear();
            self.scan_error = None;
            crate::tx_service::project_facts().publish(None);
            return Some(Vec::new());
        }
        self.channels.poll();
        let now = Instant::now();
        if let Some(result) = self.job.as_ref().and_then(ProjectJob::poll) {
            self.job = None;
            match result {
                Ok((project, editor, navigation, warning, recent, discovery, personal)) => {
                    self.initial_discovery = discovery;
                    self.recent.opened(
                        recent,
                        project.instance.project_file(),
                        &project.definition.name,
                    );
                    self.path_text.set_path(project.instance.project_file());
                    self.new_name.clear();
                    self.new_directory.clear();
                    self.show_new_project(false);
                    self.set_manifest_baseline(&editor);
                    self.workspace_edit = Some(editor);
                    self.script_draft = None;
                    self.retry_workspace = None;
                    self.clear_conflicts();
                    self.save_files.clear();
                    self.workspace_message = warning;
                    self.navigation = navigation;
                    self.personal = personal.clone();
                    self.personal_stored = personal;
                    self.personal_due = None;
                    self.workspace_merge = None;
                    self.workspace_merge_pending = false;
                    self.save_recovery_required = false;
                    self.save_reload_required = false;
                    self.save_status = StatusKind::Neutral;
                    self.channel_draft = project.definition.channels.clone();
                    self.dbc_picker = Default::default();
                    self.dbc_replace = None;
                    self.dbc_draft = library_draft(&project);
                    self.dbc_disabled.clear();
                    self.dbc_disabled_files.clear();
                    self.dbc_activation_dirty = true;
                    self.dbc_message = None;
                    self.saved_dbcs = None;
                    self.channel_history = ChannelHistory::default();
                    self.new_channel_name.clear();
                    self.channel_message = None;
                    let dbcs = present_dbcs(&project);
                    for monitor in self.xcp_monitors.get_mut().drain(..) {
                        monitor.invalidate();
                    }
                    self.watch_generation += 1;
                    self.watch = Some(Arc::new(ResourceWatch::new(&project)));
                    self.next_scan = now + RESOURCE_SCAN_INTERVAL;
                    self.changes.clear();
                    self.scan_error = None;
                    self.channels.start_load(&project);
                    self.scripts.get_mut().set_project(Some(&project));
                    self.symbol_draft = None;
                    self.symbol_generation = self.symbol_generation.wrapping_add(1);
                    self.open = Some(project);
                    self.set_files_baseline();
                    self.publish_facts();
                    return Some(dbcs);
                }
                Err(error) => self.error = Some(error),
            }
        }
        self.poll_resource_scan(now);
        None
    }

    /// Reports the open project's resources and status to the application
    /// service's project-info provider (read-only facts, never a path write).
    fn publish_facts(&self) {
        if let Some(project) = &self.open {
            let changes: Vec<ResourceChange> = self.changes.values().cloned().collect();
            crate::tx_service::project_facts().publish_project(project, &changes);
        }
    }

    // Adopt only ELF observations. DBC/script changes and all project
    // configuration drafts keep their existing explicit reload semantics.
    // No disk access, cache lock or parser work runs on the GUI thread.
    fn apply_elf_scan(&mut self, changes: &mut Vec<ResourceChange>) {
        if !self.auto_reload_elf.get() || self.manifest_stale() {
            return;
        }
        let Some(project) = &mut self.open else {
            return;
        };
        let monitors = self.xcp_monitors.get_mut();
        let mut updated = false;
        changes.retain(|change| {
            if change.kind != ResourceKind::Elf {
                return true;
            }
            let Some(resource) = project.resources.iter().find(|resource| {
                resource.kind == ResourceKind::Elf
                    && resource.index == change.index
                    && resource.revision == change.baseline
            }) else {
                return true;
            };
            monitors.retain(|monitor| {
                if monitor.path() == resource.path {
                    monitor.invalidate_generation();
                    false
                } else {
                    monitor.is_current()
                }
            });
            if project.accept_elf_revision(change) {
                updated = true;
                false
            } else {
                true
            }
        });
        if updated {
            self.watch = Some(Arc::new(ResourceWatch::new(project)));
        }
    }

    fn poll_resource_scan(&mut self, now: Instant) {
        // Keep the old scan in flight until it finishes even after switching
        // projects: never create an unbounded queue of filesystem workers.
        if let Some(job) = &self.scan_job {
            match job.receiver.try_recv() {
                Ok(mut result) => {
                    if job.generation == self.watch_generation {
                        self.scan_error = None;
                        // A save may advance the root baseline while this job
                        // is in flight, without changing the resource generation.
                        let same_manifest = self.workspace_save.is_none()
                            && self
                                .manifest_watch
                                .as_ref()
                                .is_some_and(|watch| Arc::ptr_eq(watch, &job.manifest));
                        let same_files = self.workspace_save.is_none()
                            && self
                                .files_watch
                                .as_ref()
                                .is_some_and(|watch| Arc::ptr_eq(watch, &job.files));
                        if same_manifest {
                            self.manifest_changed = result.manifest_changed;
                            if self.manifest_stale() {
                                for monitor in self.xcp_monitors.get_mut().drain(..) {
                                    monitor.invalidate();
                                }
                            } else {
                                self.apply_elf_scan(&mut result.changes);
                            }
                        }
                        if same_files {
                            self.files_changed = result.files_changed;
                        }
                        self.changes = result
                            .changes
                            .into_iter()
                            .map(|change| ((change.kind, change.index), change))
                            .collect();
                        self.publish_facts();
                    }
                    self.scan_job = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    if job.generation == self.watch_generation {
                        self.scan_error = Some("Resource scan worker stopped".into());
                    }
                    self.scan_job = None;
                }
                Err(mpsc::TryRecvError::Empty) => return,
            }
            self.next_scan = now + RESOURCE_SCAN_INTERVAL;
        }
        if self.job.is_some() || self.workspace_save.is_some() || now < self.next_scan {
            return;
        }
        let (Some(watch), Some(manifest), Some(files)) =
            (&self.watch, &self.manifest_watch, &self.files_watch)
        else {
            return;
        };
        self.next_scan = now + RESOURCE_SCAN_INTERVAL;
        match ResourceScanJob::start(
            Arc::clone(watch),
            Arc::clone(manifest),
            Arc::clone(files),
            self.watch_generation,
        ) {
            Ok(job) => self.scan_job = Some(job),
            Err(error) => self.scan_error = Some(format!("Cannot start resource scan: {error}")),
        }
    }

    /// Project-first start screen. Opening a project never starts measurement.
    ///
    /// Returns an application-level request (settings, About) for the host.
    pub(crate) fn welcome(&mut self, ui: &mut egui::Ui) -> Option<WelcomeAction> {
        self.poll_demo();
        let mut action = None;
        design_system::native_scope(ui, |ui| {
            let tokens = design_system::theme_for(ui.visuals());
            let full = ui.available_rect_before_wrap();
            ui.painter().rect_filled(full, 0.0, tokens.surface);
            let wide = full.width() >= WELCOME_TWO_PANE_WIDTH;
            let can_change_project = !self.workspace_busy() && !self.navigation_busy();
            if wide {
                let split = (full.width() * 0.34).clamp(360.0, 460.0);
                let start_rect = egui::Rect::from_min_max(
                    full.min,
                    egui::pos2(full.left() + split, full.bottom()),
                );
                let recent_rect =
                    egui::Rect::from_min_max(egui::pos2(full.left() + split, full.top()), full.max);
                ui.painter()
                    .rect_filled(start_rect, 0.0, tokens.surface_container_low);
                ui.painter().vline(
                    start_rect.right(),
                    start_rect.y_range(),
                    egui::Stroke::new(
                        design_system::chrome_metrics().separator,
                        tokens.outline_variant,
                    ),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(start_rect), |ui| {
                    action = self.welcome_start_pane(ui, can_change_project, true);
                });
                ui.scope_builder(egui::UiBuilder::new().max_rect(recent_rect), |ui| {
                    self.welcome_recent_pane(ui, can_change_project);
                });
                ui.allocate_rect(full, egui::Sense::hover());
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("project-welcome")
                    .show(ui, |ui| {
                        action = self.welcome_start_pane(ui, can_change_project, false);
                        if !self.creating {
                            self.welcome_recent_pane(ui, can_change_project);
                        }
                    });
            }
        });
        action
    }

    /// Opens the demo project once its files are written.
    fn poll_demo(&mut self) {
        let Some(job) = &self.demo_job else {
            return;
        };
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The demo project writer stopped".to_owned())
            }
        };
        self.demo_job = None;
        match result {
            Ok(path) => {
                self.request_open(&path.to_string_lossy());
                self.demo_requested = self.error.is_none();
            }
            Err(error) => self.error = Some(error),
        }
    }

    /// True once after the demo project was requested for opening.
    pub(crate) fn take_demo_requested(&mut self) -> bool {
        std::mem::take(&mut self.demo_requested)
    }

    /// Brand, primary start actions, the active form and application links.
    fn welcome_start_pane(
        &mut self,
        ui: &mut egui::Ui,
        can_change_project: bool,
        fill_height: bool,
    ) -> Option<WelcomeAction> {
        let mut action = None;
        let margin = Spacing::GutterXl.points();
        egui::Frame::new()
            .inner_margin(egui::Margin::same(margin as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if fill_height {
                    ui.set_min_height(ui.available_height());
                }
                welcome_brand(ui);
                ui.add_space(Spacing::Section.points());
                section_label(ui, "Start");
                let can_change_project = can_change_project && !self.recent.is_editing();
                let mut open = false;
                let mut create = false;
                ui.add_enabled_ui(can_change_project, |ui| {
                    if icon_action(
                        ui,
                        ToolbarIcon::NewProject,
                        "New project",
                        crate::keymap::label(ui.ctx(), crate::CommandId::NewProject).as_deref(),
                        Some(self.creating),
                        true,
                    )
                    .on_hover_text(
                        "Create canexus.toml; automatically assign unambiguous detected hardware",
                    )
                    .clicked()
                    {
                        self.show_new_project(true);
                    }
                    ui.add_space(Spacing::GutterSm.points());
                    if icon_action(
                        ui,
                        ToolbarIcon::OpenProject,
                        "Open project",
                        crate::keymap::label(ui.ctx(), crate::CommandId::OpenProject).as_deref(),
                        Some(!self.creating),
                        true,
                    )
                    .on_hover_text("Open an existing canexus.toml or project folder")
                    .clicked()
                    {
                        self.show_new_project(false);
                    }
                    ui.add_space(Spacing::GutterSm.points());
                    if icon_action(
                        ui,
                        ToolbarIcon::OpenProject,
                        "Open demo project",
                        None,
                        None,
                        self.demo_job.is_none(),
                    )
                    .on_hover_text(
                        "Simulated vehicle with a DBC, an ELF and an XCP ECU; \
                         measures from the \"Virtual vehicle\" source",
                    )
                    .clicked()
                    {
                        self.error = None;
                        self.demo_job = Some(crate::demo_project::spawn());
                    }
                    ui.add_space(Spacing::GutterLg.points());
                    let tokens = design_system::theme_for(ui.visuals());
                    egui::Frame::new()
                        .fill(tokens.surface_container)
                        .stroke(egui::Stroke::new(
                            design_system::chrome_metrics().separator,
                            tokens.outline_variant,
                        ))
                        .corner_radius(design_system::Radius::Default.corner())
                        .inner_margin(egui::Margin::same(Spacing::GutterMd.points() as i8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            (open, create) = self.project_fields(ui);
                        });
                });
                self.apply_selection(can_change_project && ui.is_enabled(), open, create, None);
                ui.add_space(Spacing::GutterMd.points());
                let _ = self.status(ui, 0, false, None);
                if let Some(warning) = &self.recent.warning {
                    ds::status(ui, StatusKind::Warning, warning);
                }
                let links = |ui: &mut egui::Ui, action: &mut Option<WelcomeAction>| {
                    ui.separator();
                    if icon_action(
                        ui,
                        ToolbarIcon::Settings,
                        "Application Settings…",
                        None,
                        None,
                        true,
                    )
                    .clicked()
                    {
                        *action = Some(WelcomeAction::Settings);
                    }
                    if icon_action(ui, ToolbarIcon::Info, "About", None, None, true)
                        .on_hover_text("Version, build channel and Git commit")
                        .clicked()
                    {
                        *action = Some(WelcomeAction::About);
                    }
                };
                if fill_height {
                    // Keep application links at the bottom edge of the start pane.
                    let reserve = 2.0 * (ui.spacing().interact_size.y + 12.0).max(32.0) + 24.0;
                    ui.add_space((ui.available_height() - reserve).max(Spacing::GutterLg.points()));
                    links(ui, &mut action);
                } else {
                    ui.add_space(Spacing::GutterLg.points());
                    links(ui, &mut action);
                }
            });
        action
    }

    /// Searchable pinned and recent history; opening never starts measurement.
    fn welcome_recent_pane(&mut self, ui: &mut egui::Ui, can_change_project: bool) {
        let margin = Spacing::GutterXl.points();
        let mut recent = None;
        egui::Frame::new()
            .inner_margin(egui::Margin::same(margin as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let can_change_project = can_change_project && !self.recent.is_editing();
                ui.add_enabled_ui(can_change_project, |ui| {
                    recent = self.recent_controls(ui);
                });
            });
        let can_change_project = can_change_project && !self.recent.is_editing();
        self.apply_selection(can_change_project && ui.is_enabled(), false, false, recent);
    }

    fn project_form(&mut self, ui: &mut egui::Ui) -> (bool, bool) {
        ui.horizontal_wrapped(|ui| {
            if ds::toggle_button(ui, self.creating, "New project", true).clicked() {
                self.show_new_project(true);
            }
            if ds::toggle_button(ui, !self.creating, "Open project", true).clicked() {
                self.show_new_project(false);
            }
        });
        ui.add_space(Spacing::GutterMd.points());
        self.project_fields(ui)
    }

    /// The create or open fields for the current mode, without the mode switch.
    fn project_fields(&mut self, ui: &mut egui::Ui) -> (bool, bool) {
        let mut open = false;
        let mut create = false;
        if self.creating {
            ds::text_field(
                ui,
                "Project name",
                egui::TextEdit::singleline(&mut self.new_name)
                    .char_limit(canexus_project::MAX_NAME_LEN)
                    .desired_width(f32::INFINITY)
                    .hint_text("My ECU"),
                false,
            );
            ds::text_field(
                ui,
                "Project folder",
                egui::TextEdit::singleline(&mut self.new_directory.text)
                    .char_limit(MAX_PATH_BYTES)
                    .desired_width(f32::INFINITY)
                    .hint_text("path/to/project"),
                false,
            );
            ds::checkbox(ui, &mut self.create_folders, "Create standard folders").on_hover_text(
                format!(
                    "Creates these folders in {}/: {}. Approved plugins can add their own.",
                    canexus_project::PROJECT_FOLDER_ROOT,
                    canexus_project::standard_folders()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
            ui.horizontal_wrapped(|ui| {
                if ds::button(ui, ButtonKind::Secondary, "Browse folders…", true).clicked() {
                    self.project_picker.folder(
                        ui,
                        "Choose project folder",
                        self.new_directory.value(),
                    );
                }
                create = ds::button(
                    ui,
                    ButtonKind::Primary,
                    "Create project",
                    !self.new_name.trim().is_empty()
                        && !self.new_directory.value().trim().is_empty(),
                )
                .clicked();
            });
        } else {
            let edit = ds::text_field(
                ui,
                "Project file",
                egui::TextEdit::singleline(&mut self.path_text.text)
                    .char_limit(MAX_PATH_BYTES)
                    .desired_width(f32::INFINITY)
                    .hint_text("path/to/canexus.toml or project folder"),
                false,
            );
            let can_open = !self.path_text.value().trim().is_empty();
            if can_open
                && edit.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
            {
                open = true;
            }
            ui.horizontal_wrapped(|ui| {
                if ds::button(ui, ButtonKind::Secondary, "Browse folders…", true).clicked() {
                    self.project_picker
                        .folder(ui, "Choose project folder", self.path_text.value());
                }
                if ds::button(ui, ButtonKind::Secondary, "Browse files…", true).clicked() {
                    self.project_picker.open(
                        ui,
                        "Choose canexus.toml",
                        crate::file_picker::FileFilter {
                            extensions: &["toml"],
                        },
                        self.path_text.value(),
                        None,
                    );
                }
                if ds::button(ui, ButtonKind::Primary, "Open project", can_open).clicked() {
                    open = true;
                }
            });
        }
        if let Some(folder) = self.project_picker.ui(ui) {
            if self.creating {
                self.new_directory.set_path(&folder);
            } else if self.project_picker.selected_file() {
                self.path_text.set_path(&folder);
            } else {
                self.path_text.set_path(&folder.join("canexus.toml"));
            }
        }
        (open, create)
    }

    fn recent_controls(&mut self, ui: &mut egui::Ui) -> Option<RecentAction> {
        let tokens = design_system::theme_for(ui.visuals());
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Recent projects")
                    .font(TypographyRole::TitleSm.font())
                    .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let width = (ui.available_width() - Spacing::GutterMd.points()).clamp(120.0, 320.0);
                ui.add(
                    ds::line_edit(&mut self.recent_query)
                        .id_salt("recent-project-search")
                        .char_limit(128)
                        .desired_width(width)
                        .hint_text("Search by name or path…"),
                )
                .accessible_name("Search recent projects");
            });
        });
        ui.add_space(Spacing::GutterMd.points());
        let query = self.recent_query.trim().to_lowercase();
        if self.recent.is_loading() {
            ui.spinner();
        } else if self.recent.entries.is_empty() {
            ds::empty_state(
                ui,
                "No recent projects yet. Create or open a project to see it here.",
            );
        }
        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt("recent-projects")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let mut matches = 0;
                let mut last_group = None;
                for entry in &self.recent.entries {
                    let shown = project_start::display_path(&entry.path);
                    if !entry.name.to_lowercase().contains(&query)
                        && !shown.to_lowercase().contains(&query)
                    {
                        continue;
                    }
                    matches += 1;
                    if last_group != Some(entry.pinned) {
                        if last_group.is_some() {
                            ui.add_space(Spacing::GutterMd.points());
                        }
                        section_label(ui, if entry.pinned { "Pinned" } else { "All recent" });
                        last_group = Some(entry.pinned);
                    }
                    ui.push_id(&entry.path, |ui| {
                        if let Some(row) =
                            recent_row(ui, &tokens, entry, &shown, !self.recent.is_loading())
                        {
                            action = Some(row);
                        }
                    });
                    ui.add_space(Spacing::Gutter2xs.points());
                }
                if matches == 0 && !self.recent.entries.is_empty() {
                    ds::empty_state(ui, "No matching projects.");
                }
            });
        action
    }

    /// Project selection embedded in the setup panel (open, create, recent, reload, close).
    fn selection_controls(
        &mut self,
        ui: &mut egui::Ui,
        can_change_project: bool,
        dbc_notes: &[String],
    ) {
        let gap = Spacing::GutterMd.points();
        let mut open = false;
        let mut create = false;
        let mut reload = false;
        let mut close = false;
        let mut recent = None;
        let can_change_project = can_change_project && !self.recent.is_editing();
        let editable = !self.workspace_busy() && !self.navigation_busy();
        if let Some(project) = &self.open {
            let problems = problems::problems(project);
            let mut action = None;
            let errors = project
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == Severity::Error)
                .count()
                + dbc_notes.len();
            let warnings = project.diagnostics.len() + dbc_notes.len() - errors;
            let (kind, summary) = match (errors, warnings) {
                (0, 0) => (StatusKind::Success, "No problems".to_owned()),
                (0, count) => (StatusKind::Warning, format!("{count} warning(s)")),
                (count, _) => (StatusKind::Error, format!("{count} error(s)")),
            };
            ds::section(
                ui,
                None,
                ToolbarIcon::OpenProject,
                "Current project",
                Some((kind, &summary)),
                |ui| {
                    let path = project_start::display_path(
                        &project.instance.project_file().display().to_string(),
                    );
                    for (label, value) in [
                        ("Name", project.definition.name.clone()),
                        ("Location", path),
                        ("Channels", project.definition.channels.len().to_string()),
                    ] {
                        ds::form_row(ui, label, |ui, _| {
                            ui.add(egui::Label::new(&value).selectable(true).truncate())
                                .on_hover_text(&value);
                        });
                    }
                    if !problems.is_empty() || !dbc_notes.is_empty() {
                        section_label(ui, "Problems");
                        action = problems::show(ui, &problems, &self.dbc_draft.library, editable);
                        for note in dbc_notes {
                            ds::status(ui, StatusKind::Error, &format!("DBC import: {note}"));
                        }
                        if let Some(message) = &self.dbc_message {
                            ui.label(message);
                        }
                    }
                    ui.add_enabled_ui(can_change_project, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            reload = ds::button(ui, ButtonKind::Secondary, "Reload project", true)
                                .on_hover_text("Read all project files from disk again")
                                .clicked();
                            close = ds::button(ui, ButtonKind::Secondary, "Close project", true)
                                .clicked();
                        });
                    });
                    egui::CollapsingHeader::new("Project details")
                        .id_salt("project-details")
                        .show(ui, |ui| details(ui, project, &self.changes));
                },
            );
            self.correct_problem(ui, action);
            ui.add_space(gap);
        }
        ui.add_enabled_ui(can_change_project, |ui| {
            let title = if self.open.is_some() {
                "Switch project"
            } else {
                "Open or create a project"
            };
            (open, create) = ds::section(ui, None, ToolbarIcon::NewProject, title, None, |ui| {
                self.project_form(ui)
            });
            if !self.creating {
                ui.add_space(gap);
                recent = self.recent_controls(ui);
            }
        });
        if let Some(warning) = &self.recent.warning {
            ds::status(ui, StatusKind::Warning, warning);
        }
        if !can_change_project || !ui.is_enabled() {
            return;
        }
        // History edits keep precedence over close/reload, as before.
        if matches!(recent, Some(RecentAction::Edit(..))) {
            self.apply_selection(true, false, false, recent);
        } else if close {
            self.request_close();
        } else if reload {
            self.request_reload();
        } else {
            self.apply_selection(true, open, create, recent);
        }
    }

    /// Applies one launcher/setup selection request; history edits take precedence.
    fn apply_selection(
        &mut self,
        enabled: bool,
        open: bool,
        create: bool,
        recent: Option<RecentAction>,
    ) {
        if !enabled {
            return;
        }
        if let Some(RecentAction::Edit(path, edit)) = recent {
            self.recent.edit(path, edit);
        } else if create {
            let directory = self.new_directory.value().to_owned();
            let name = self.new_name.clone();
            self.request_create(&directory, &name);
        } else if let Some(RecentAction::Open(path)) = recent {
            self.request_open(&path);
        } else if open {
            let path = self.path_text.value().to_owned();
            self.request_open(&path);
        }
    }

    /// Draws project navigation and details; demo fixtures retain the legacy editor.
    pub fn setup(
        &mut self,
        ui: &mut egui::Ui,
        dbc_notes: &[String],
        workspace_dirty: bool,
        own_notices: bool,
    ) {
        let can_change_project = !workspace_dirty
            && !self.workspace_busy()
            && !self.configuration_dirty()
            && !self.navigation_busy()
            && !self.channels.is_busy();
        // The project-first host shows its own notice with the discard action.
        if own_notices {
            if self.channel_draft_dirty() {
                ds::status(
                    ui,
                    StatusKind::Warning,
                    "Save or discard the measurement channel changes before switching projects.",
                );
            } else if workspace_dirty {
                ds::status(
                    ui,
                    StatusKind::Warning,
                    "Save or discard the project changes before opening, reloading or closing a project.",
                );
            }
        }
        design_system::native_scope(ui, |ui| {
            self.selection_controls(ui, can_change_project, dbc_notes);
        });
        if self.close_pending {
            return;
        }
        if self.open.is_some() {
            ui.add_space(Spacing::GutterMd.points());
            ds::note(
                ui,
                "Channels, bitrates and hardware: open Channels in this dialog.",
            );
        }
    }

    /// Renders a production Database widget with instance-local view state.
    pub(crate) fn database_configuration(
        &mut self,
        ui: &mut egui::Ui,
        view: &mut DatabaseViewState,
        signals: &crate::signals::SignalWorkspace,
    ) -> bool {
        if self.open.is_none() || self.close_pending {
            ds::empty_state(ui, "Open a project to configure databases.");
            return false;
        }
        let previous = (view.channel.clone(), view.selected.clone());
        design_system::native_scope(ui, |ui| {
            self.database_view(ui, view, signals);
        });
        previous != (view.channel.clone(), view.selected.clone())
    }

    /// Runtime-only exclusions, resolved against saved logical channels.
    /// No project file is modified by an activation change.
    pub(crate) fn take_dbc_overrides(&mut self) -> Option<HashSet<(PathBuf, ChannelScope)>> {
        if !std::mem::take(&mut self.dbc_activation_dirty) {
            return None;
        }
        let mut disabled = HashSet::new();
        if let Some(project) = &self.open {
            for (channel, entries) in &project.definition.dbc_assignments {
                let Some(scope) = logical_channel_scope(&project.definition.channels, channel)
                else {
                    continue;
                };
                for path in entries {
                    if self.dbc_disabled_files.contains(path)
                        || self.dbc_disabled.contains(&(channel.clone(), path.clone()))
                    {
                        if let Some(resource) = project.resources.iter().find(|resource| {
                            resource.kind == ResourceKind::Dbc && resource.expression == *path
                        }) {
                            disabled.insert((resource.path.clone(), scope));
                        }
                    }
                }
            }
        }
        Some(disabled)
    }

    /// Keep project identity, background progress and stale-resource warnings
    /// visible independently of the project editor.
    ///
    /// `narrow` leaves the number of databases to the tooltip. `reload_locked`
    /// says why the project cannot be reloaded now. Returns whether to reload it.
    #[must_use]
    pub fn status(
        &self,
        ui: &mut egui::Ui,
        project_dbcs: usize,
        narrow: bool,
        reload_locked: Option<&str>,
    ) -> bool {
        if let Some(job) = &self.job {
            ui.spinner();
            ui.label(format!("Opening {}", job.label));
        } else if let Some(project) = &self.open {
            // Compact status: zero counts are omitted; the hover shows all details.
            let problems = problems::problems(project);
            let mut text = format!("Project: {}", project.definition.name);
            match problems.len() {
                0 => {}
                1 => text.push_str(" · 1 problem"),
                count => text.push_str(&format!(" · {count} problems")),
            }
            if project_dbcs > 0 && !narrow {
                text.push_str(&format!(" · {project_dbcs} DBC"));
            }
            let mut details = format!(
                "{}\n{project_dbcs} DBC loaded",
                project.instance.context().project_dir().display()
            );
            for problem in problems.iter().take(5) {
                details.push('\n');
                details.push_str(&problem.line());
            }
            if !problems.is_empty() {
                details.push_str("\nWhat to do: Setup → Project");
            }
            ui.label(text).on_hover_text(details);
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, format!("Project: {error}"));
        }
        if let Some(error) = &self.scan_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let reload = self.open.as_ref().is_some_and(|project| {
            disk_changes::DiskChanges::new(
                project,
                &self.manifest_changed,
                &self.files_changed,
                &self.changes,
            )
            .show(ui, reload_locked)
        });
        if self.watch.is_some() {
            ui.ctx().request_repaint_after(RESOURCE_SCAN_INTERVAL);
        }
        reload
    }
}

/// Makes a typed project path absolute. Mirrors `absolute_argument` of
/// `canexus-cli` (`project_cli.rs`): a relative path is joined with the
/// process working directory, the parent directory is canonicalized (OS
/// handling of `..` and symlinked directories) and the file name is joined
/// back unchanged, so a symlinked project file itself is not followed. A
/// missing parent directory is an error. Resources never depend on the CWD
/// (REQ-PATH-001); this only completes what the user typed.
fn absolute_argument(path: &Path) -> io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let invalid = |text: &str| io::Error::new(io::ErrorKind::InvalidInput, text);
    let name = match joined.components().next_back() {
        Some(Component::Normal(name)) => name.to_owned(),
        _ => return Err(invalid("path must end with a file name")),
    };
    let parent = joined
        .parent()
        .ok_or_else(|| invalid("path has no parent directory"))?;
    Ok(strip_verbatim(std::fs::canonicalize(parent)?).join(name))
}

/// Removes the Windows `\\?\` verbatim prefix only for simple drive-letter
/// paths (`\\?\C:\...`), where the plain form is equivalent. UNC and other
/// verbatim forms are kept. Mirrors the CLI helper of the same name.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    if let Some(text) = path.to_str() {
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
            {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Portable `/`-separated path of `file` relative to `project_dir`; files
/// outside the folder get leading `..` (DEV-DEC-052). A file reached through
/// a different spelling of the project folder (for example a symlinked temp
/// directory) is related through both canonical paths.
fn project_relative(project_dir: &Path, file: &Path) -> Result<String, String> {
    if file.starts_with(project_dir) {
        return crate::file_picker::project_relative(project_dir, file);
    }
    match (
        std::fs::canonicalize(project_dir),
        file.parent().map(std::fs::canonicalize),
    ) {
        (Ok(dir), Some(Ok(parent))) if parent.starts_with(&dir) => {
            let name = file.file_name().ok_or("Choose a file.")?;
            crate::file_picker::project_relative(&dir, &parent.join(name))
        }
        _ => crate::file_picker::project_relative(project_dir, file),
    }
}

/// A present project DBC and the channels it decodes.
pub(crate) type ProjectDbcInput = (RevisionedInput, Option<ChannelScope>);

/// Desktop channel of a logical project channel: its position among the
/// declared channels, the same index a project capture assigns
/// (`crate::hardware_source::project_channels`).
pub(crate) fn logical_channel_scope(
    channels: &std::collections::BTreeMap<String, canexus_project::ChannelDefinition>,
    name: &str,
) -> Option<ChannelScope> {
    channels
        .keys()
        .position(|channel| channel == name)
        .and_then(|index| u32::try_from(index).ok())
        .map(ChannelScope::Channel)
}

/// Whether the library knows `path` only from the project folder.
fn is_discovered_dbc(project: &LoadedProject, path: &str) -> bool {
    project
        .discovered_dbcs()
        .any(|resource| resource.expression == path)
}

/// Editable DBC library: saved references and files found in the project
/// folder.
fn library_draft(project: &LoadedProject) -> ProjectDbcConfiguration {
    let mut dbcs = project.definition.dbcs();
    for resource in project.discovered_dbcs() {
        canexus_project::insert_reference(&mut dbcs.library, resource.expression.clone());
    }
    dbcs
}

/// Present assigned resources in independent per-channel priority order.
/// Unassigned library entries never decode frames.
fn present_dbcs(project: &LoadedProject) -> Vec<ProjectDbcInput> {
    let definition = &project.definition;
    let mut inputs = Vec::new();
    for (name, entries) in &definition.dbc_assignments {
        let Some(scope) = logical_channel_scope(&definition.channels, name) else {
            continue;
        };
        for expression in entries {
            let Some(resource) = project.resources.iter().find(|resource| {
                resource.kind == ResourceKind::Dbc
                    && resource.status == ResourceStatus::Present
                    && resource.expression == *expression
            }) else {
                continue;
            };
            if let Some(input) = project
                .instance
                .input(expression)
                .ok()
                .and_then(|input| input.at_revision(resource.revision))
            {
                inputs.push((input, Some(scope)));
            }
        }
    }
    // Unassigned databases still have a real library entry and diagnostics,
    // but no decoder slot. Assigned inputs retain their channel-local order.
    for resource in &project.resources {
        if resource.kind != ResourceKind::Dbc
            || resource.status != ResourceStatus::Present
            || definition
                .dbc_assignments
                .values()
                .any(|entries| entries.contains(&resource.expression))
        {
            continue;
        }
        if let Some(input) = project
            .instance
            .input(&resource.expression)
            .ok()
            .and_then(|input| input.at_revision(resource.revision))
        {
            inputs.push((input, None));
        }
    }
    inputs
}

fn status_label(status: ResourceStatus) -> &'static str {
    match status {
        ResourceStatus::Present => "present",
        ResourceStatus::Missing => "missing",
        ResourceStatus::NotAFile => "not a file",
        ResourceStatus::Unreadable => "unreadable",
    }
}

fn resource_line(
    resource: &ResolvedResource,
    instance: &canexus_project::ProjectInstance,
    change: Option<&ResourceChange>,
) -> String {
    let shown = resource
        .path
        .strip_prefix(instance.context().project_dir())
        .unwrap_or(&resource.path);
    let outside = if resource.personal {
        " (only on this computer)"
    } else if resource.is_outside(instance) {
        " (outside the project folder, not portable)"
    } else {
        ""
    };
    let applied = if resource.kind == ResourceKind::Dbc {
        ""
    } else {
        " (listed, not applied yet)"
    };
    let status = change.map_or(resource.status, |change| change.current.status());
    let changed = if change.is_some() {
        " (changed since open)"
    } else {
        ""
    };
    format!(
        "{} {}: {} [{}]{outside}{changed}{applied}",
        resource.kind.key(),
        resource.index,
        shown.display(),
        status_label(status)
    )
}

fn details(
    ui: &mut egui::Ui,
    project: &LoadedProject,
    changes: &BTreeMap<(ResourceKind, usize), ResourceChange>,
) {
    ui.label(format!(
        "Project file: {}",
        project.instance.project_file().display()
    ));
    ui.strong(format!("Resources ({})", project.resources.len()));
    egui::ScrollArea::vertical()
        .id_salt("project-resources")
        .max_height(120.0)
        .show(ui, |ui| {
            for resource in &project.resources {
                ui.label(resource_line(
                    resource,
                    &project.instance,
                    changes.get(&(resource.kind, resource.index)),
                ));
            }
        });
}

/// One history entry: open by name, pin and remove only the history entry.
fn recent_row(
    ui: &mut egui::Ui,
    tokens: &design_system::ThemeTokens,
    entry: &project_start::RecentProject,
    shown: &str,
    editable: bool,
) -> Option<RecentAction> {
    let mut action = None;
    // The whole card opens the project. It is registered before its children
    // (with last frame's rectangle), so Pin and Remove keep priority, and it is
    // not focusable: keyboard users reach the same action through the name.
    let card_id = ui.make_persistent_id(("recent-card", &entry.path));
    let card_rect: Option<egui::Rect> = ui.ctx().data(|data| data.get_temp(card_id));
    let card = card_rect.map(|rect| ui.interact(rect, card_id, egui::Sense::CLICK));
    let hovered = card.as_ref().is_some_and(egui::Response::hovered);
    let (fill, stroke) = if entry.unavailable {
        (tokens.error_container.gamma_multiply(0.35), tokens.error)
    } else if hovered {
        (tokens.surface_container, tokens.outline)
    } else {
        (tokens.surface_container_low, tokens.outline_variant)
    };
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(
            design_system::chrome_metrics().separator,
            stroke,
        ))
        .corner_radius(design_system::Radius::Default.corner())
        .inner_margin(egui::Margin::symmetric(
            Spacing::GutterMd.points() as i8,
            Spacing::GutterSm.points() as i8,
        ))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(20.0, 32.0), egui::Sense::hover());
                let icon = if entry.unavailable {
                    ToolbarIcon::Warning
                } else {
                    ToolbarIcon::OpenProject
                };
                let color = if entry.unavailable {
                    tokens.error
                } else {
                    tokens.on_surface_variant
                };
                paint_icon(
                    ui.painter(),
                    icon,
                    rect.center(),
                    1.0,
                    egui::Stroke::new(1.5, color),
                );
                ui.add_space(Spacing::GutterXs.points());
                // Trailing actions first so the text column keeps the remaining width.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if toolbar_icon(
                        ui,
                        ToolbarIcon::Close,
                        "Remove from recent",
                        "Remove only the history entry; project files are unchanged",
                        None,
                        editable,
                    )
                    .clicked()
                    {
                        action = Some(RecentAction::Edit(entry.path.clone(), RecentEdit::Remove));
                    }
                    let (pin_name, pin_tip) = if entry.pinned {
                        ("Unpin", "Unpin from the top of the list")
                    } else {
                        ("Pin", "Keep frequently used projects at the top")
                    };
                    if toolbar_icon(
                        ui,
                        ToolbarIcon::Pin,
                        pin_name,
                        pin_tip,
                        // A plain button: the name states the action and the
                        // section heading states the pinned state.
                        None,
                        editable,
                    )
                    .clicked()
                    {
                        action = Some(RecentAction::Edit(
                            entry.path.clone(),
                            RecentEdit::Pin(!entry.pinned),
                        ));
                    }
                    if entry.unavailable {
                        ds::status(ui, StatusKind::Error, "Unavailable (retry to open)");
                    }
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        let name =
                            egui::RichText::new(&entry.name)
                                .strong()
                                .color(if entry.unavailable {
                                    tokens.error
                                } else {
                                    tokens.on_surface
                                });
                        if ui
                            .add(egui::Button::new(name).frame(false).truncate())
                            .on_hover_text(format!("Open {shown}"))
                            .clicked()
                        {
                            action = Some(RecentAction::Open(entry.path.clone()));
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(shown)
                                    .font(TypographyRole::MonoSm.font())
                                    .color(tokens.on_surface_variant),
                            )
                            .truncate(),
                        )
                        .on_hover_text(shown);
                    });
                });
            });
        });
    ui.ctx()
        .data_mut(|data| data.insert_temp(card_id, frame.response.rect));
    if let Some(card) = card {
        if card.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if card.clicked() && action.is_none() {
            action = Some(RecentAction::Open(entry.path.clone()));
        }
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dbc_library::DEMO_DBC, signals::SignalWorkspace};
    use std::fs;

    fn write_project(dir: &Path, toml: &str, dbcs: &[&str]) -> PathBuf {
        for name in dbcs {
            fs::write(dir.join(name), DEMO_DBC).unwrap();
        }
        let file = dir.join("canexus.toml");
        fs::write(&file, toml).unwrap();
        file
    }

    fn toml(name: &str, dbcs: &[&str]) -> String {
        let list: Vec<String> = dbcs
            .iter()
            .map(|d| format!("\"${{workspaceFolder}}/{d}\""))
            .collect();
        format!(
            "schema_version = 1\n[project]\nname = \"{name}\"\n[resources]\ndbc = [{}]\n",
            list.join(", ")
        )
    }

    fn assigned_toml(name: &str, dbcs: &[&str]) -> String {
        assign_test_dbcs(toml(name, dbcs), dbcs)
    }

    fn assign_test_dbcs(mut text: String, dbcs: &[&str]) -> String {
        let entries: Vec<_> = dbcs
            .iter()
            .map(|name| format!("'${{workspaceFolder}}/{name}'"))
            .collect();
        text.push_str(&format!(
            "[channels.CAN1]\ntype = 'can'\nbitrate = 500000\ndbc = [{}]\n",
            entries.join(", ")
        ));
        text
    }

    /// Opens `file` and drives the polling loop like the UI would.
    fn open(ui: &mut ProjectUi, signals: &mut SignalWorkspace, file: &Path) {
        ui.request_open(&file.display().to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() || signals.is_loading() {
            if let Some(dbcs) = ui.poll() {
                signals.apply_project_dbcs(dbcs);
            }
            signals.poll();
            assert!(Instant::now() < deadline, "project load timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn launcher_render_is_read_only_in_both_themes_and_densities() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("canexus.toml");
        let original = "schema_version = 1\n[project]\nname = 'ECU'\n";
        fs::write(&file, original).unwrap();
        let mut project = ProjectUi::with_store_path(None);
        project.recent.entries.push(RecentProject {
            name: "ECU".into(),
            path: file.to_str().unwrap().into(),
            pinned: true,
            unavailable: false,
        });
        let context = egui::Context::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            for density in [
                design_system::Density::Compact,
                design_system::Density::Comfortable,
            ] {
                design_system::configure_density(&context, density);
                for width in [320.0, 740.0, 1280.0] {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 420.0),
                        )),
                        ..Default::default()
                    };
                    let mut output =
                        context.run_ui(input, |ui| assert!(project.welcome(ui).is_none()));
                    output.textures_delta.clear();
                    assert!(project.open_project().is_none());
                    assert!(project.job.is_none());
                    assert_eq!(project.recent.entries.len(), 1);
                    assert!(project.recent.entries[0].pinned);
                    assert_eq!(fs::read_to_string(&file).unwrap(), original);
                }
            }
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn workspace_save_worker_updates_only_the_open_project_and_detects_conflicts() {
        use canexus_project::{WorkspaceDefinition, WorkspacePage};

        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("canexus.toml");
        let other = directory.path().join("other.toml");
        let original = "schema_version = 1\n[project]\nname = 'ECU' # keep this\n";
        fs::write(&file, original).unwrap();
        fs::write(&other, original).unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        let model = WorkspaceDefinition::new(
            "analysis".into(),
            vec![WorkspacePage {
                id: "analysis".into(),
                name: "Analysis".into(),
                floating: false,
                root: None,
                widgets: Vec::new(),
                nodes: Vec::new(),
                floating_groups: Vec::new(),
                minimized: Vec::new(),
                anchors: Vec::new(),
            }],
        )
        .unwrap();
        ui.request_workspace_save(model.clone()).unwrap();
        ui.request_open(other.to_str().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.workspace_busy() {
            assert!(ui.poll().is_none());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        let current = ui.open_project().unwrap();
        // Windows temp paths may use an 8.3 alias for the same directory.
        assert_eq!(
            fs::canonicalize(current.instance.project_file()).unwrap(),
            fs::canonicalize(&file).unwrap()
        );
        assert_eq!(current.definition.workspace.as_ref(), Some(&model));
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        assert!(directory
            .path()
            .join("canexus/pages/analysis/page.toml")
            .is_file());
        assert_eq!(fs::read_to_string(&other).unwrap(), original);

        let external = format!("{}# external edit\n", fs::read_to_string(&file).unwrap());
        fs::write(&file, &external).unwrap();
        ui.request_workspace_save(model.clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.workspace_busy() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.workspace_message(), Some("Project unchanged"));
        assert_eq!(fs::read_to_string(&file).unwrap(), external);

        let semantic = external.replace("name = 'ECU'", "name = 'External ECU'");
        assert_ne!(semantic, external);
        fs::write(&file, &semantic).unwrap();
        ui.request_workspace_save(model).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.workspace_busy() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        // Nothing of the manifest was changed here: it stays as it is on disk.
        assert_eq!(ui.workspace_message(), Some("Project unchanged"));
        assert!(ui.manifest_stale());
        assert_eq!(fs::read_to_string(&file).unwrap(), semantic);
    }

    #[test]
    fn missing_elf_and_an_external_root_change_do_not_prevent_reload_or_close() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("canexus.toml");
        let manifest = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\nelf = ['build/firmware.elf']\n";
        fs::write(&file, manifest).unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        assert!(!ui.configuration_dirty());
        assert!(ui.save_unavailable().is_none());

        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.workspace_busy() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.workspace_message(), Some("Project unchanged"));
        assert!(!ui.configuration_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), manifest);

        let corrected = manifest.replace("build/firmware.elf", "build/new.elf");
        fs::write(&file, &corrected).unwrap();
        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.workspace_busy() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.workspace_message(), Some("Project unchanged"));
        assert!(ui.manifest_stale());
        assert!(ui.save_unavailable().is_none());
        assert!(!ui.configuration_dirty());
        assert!(!ui.save_recovery_required());

        ui.request_reload();
        assert!(ui.is_loading());
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() || signals.is_loading() {
            if let Some(dbcs) = ui.poll() {
                signals.apply_project_dbcs(dbcs);
            }
            signals.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!ui.configuration_dirty());
        assert!(ui.save_unavailable().is_none());
        assert!(ui.open_project().unwrap().resources.iter().any(|resource| {
            resource.kind == ResourceKind::Elf && resource.expression == "build/new.elf"
        }));
        ui.request_close();
        ui.poll();
        assert!(ui.open_project().is_none());
        assert_eq!(fs::read_to_string(&file).unwrap(), corrected);
    }

    #[test]
    fn close_clears_project_and_invalidates_setup_revision() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Close\"\n").unwrap();
        let mut ui = ProjectUi::with_store_path(Some(dir.path().join("map.toml")));
        ui.request_open(file.to_str().unwrap());
        for _ in 0..2000 {
            ui.poll();
            if !ui.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(ui.hardware_setup().unwrap().is_some());
        let revision = ui.hardware_setup_revision();
        ui.request_close();
        assert!(ui.hardware_setup().is_err());
        assert!(ui.poll().is_some_and(|inputs| inputs.is_empty()));
        assert!(ui.hardware_setup().unwrap().is_none());
        assert_ne!(ui.hardware_setup_revision(), revision);
        assert!(ui.open_project().is_none());
        assert!(!dir.path().join("map.toml").exists());
    }

    #[test]
    fn channel_history_is_bounded_and_invalidates_redo_on_new_edit() {
        let mut history = ChannelHistory::default();
        let mut draft = ChannelDefinitions::new();
        let original = draft.clone();
        draft.insert(
            "Drive".into(),
            ChannelDefinition {
                kind: ChannelKind::Can,
                bitrate: 250_000,
                data_bitrate: None,
            },
        );
        let edited = draft.clone();
        history.record(original.clone(), &draft);
        history.record(edited.clone(), &draft);
        assert_eq!(history.undo.len(), 1);
        history.undo(&mut draft);
        assert_eq!(draft, original);
        history.redo(&mut draft);
        assert_eq!(draft, edited);
        history.undo(&mut draft);
        draft.insert("Other".into(), edited["Drive"]);
        history.record(original, &draft);
        assert!(history.redo.is_empty());
        for rate in 0..64 {
            let before = draft.clone();
            draft.get_mut("Other").unwrap().bitrate = 100_000 + rate;
            history.record(before, &draft);
        }
        assert_eq!(history.undo.len(), ChannelHistory::LIMIT);
    }

    #[test]
    fn measurement_configuration_adds_valid_fd_and_rejects_duplicate_or_invalid_names() {
        let mut project = ProjectUi::with_store_path(None);
        project.new_channel_name = " Drive ".into();
        assert_eq!(
            project.add_channel(ChannelKind::CanFd).as_deref(),
            Some("Drive")
        );
        assert!(project.new_channel_name.is_empty());
        let fd = &project.channel_draft["Drive"];
        assert_eq!(fd.kind, ChannelKind::CanFd);
        assert_eq!((fd.bitrate, fd.data_bitrate), (500_000, Some(2_000_000)));
        for name in ["Drive", "invalid name"] {
            project.new_channel_name = name.into();
            assert!(project.add_channel(ChannelKind::Can).is_none());
        }
        assert_eq!(project.channel_draft.len(), 1);
        assert_eq!(project.channel_draft["Drive"].kind, ChannelKind::CanFd);
        assert!(validate_channel_definitions(&project.channel_draft).is_ok());
    }

    fn render_channels(project: &mut ProjectUi, ui: &mut egui::Ui, locked: bool) {
        project.measurement_configuration(
            ui,
            ChannelSetupContext {
                hardware: &mut hardware_source::HardwareUi::new(),
                locked,
                uses_hardware: true,
            },
        );
    }

    #[test]
    fn measurement_configuration_views_share_the_draft_without_implicit_writes() {
        let dir = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let mut project = ProjectUi::with_store_path(Some(local.path().join("map.toml")));
        let mut signals = SignalWorkspace::new();
        open(&mut project, &mut signals, &file);
        let before = fs::read_to_string(&file).unwrap();
        project.channel_draft.insert(
            "Drive".into(),
            ChannelDefinition {
                kind: ChannelKind::Can,
                bitrate: 250_000,
                data_bitrate: None,
            },
        );
        let draft = project.channel_draft.clone();
        let context = egui::Context::default();
        for locked in [false, true, false] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 900.0),
                )),
                ..Default::default()
            };
            let mut output = context.run_ui(input, |ui| {
                for view in ["first-view", "second-view"] {
                    ui.push_id(view, |ui| render_channels(&mut project, ui, locked));
                }
            });
            output.textures_delta.clear();
            assert_eq!(project.channel_draft, draft);
            assert!(project.channel_draft_dirty());
            assert!(project.workspace_save.is_none());
            assert!(project.hardware_setup().is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), before);
        }
    }

    #[test]
    fn measurement_configuration_renders_empty_and_populated_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let mut project = ProjectUi::with_store_path(Some(local.path().join("map.toml")));
        let mut signals = SignalWorkspace::new();
        open(&mut project, &mut signals, &file);
        let context = egui::Context::default();
        // Table, then cards of a narrow dock.
        let render = |project: &mut ProjectUi, width: f32| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 700.0),
                )),
                ..Default::default()
            };
            let mut output = context.run_ui(input, |ui| {
                render_channels(project, ui, false);
            });
            output.textures_delta.clear();
            assert!(!output.shapes.is_empty());
        };
        assert!(project.channel_draft.is_empty());
        render(&mut project, 900.0);
        assert!(project.channel_draft.is_empty());
        assert!(!project.channel_draft_dirty());
        for name in ["Drive", "Body"] {
            project.channel_draft.insert(
                name.into(),
                ChannelDefinition {
                    kind: ChannelKind::CanFd,
                    bitrate: 500_000,
                    data_bitrate: Some(2_000_000),
                },
            );
        }
        let draft = project.channel_draft.clone();
        for width in [900.0, 900.0, 360.0, 360.0] {
            render(&mut project, width);
        }
        assert_eq!(project.channel_draft, draft);
        assert!(project.channel_draft_dirty());
    }

    const TWO_CHANNELS: &str = "[channels.CAN1]\ntype = 'can'\nbitrate = 500000\n[channels.CAN2]\ntype = 'can'\nbitrate = 500000\n";

    #[test]
    fn dbc_actions_keep_channel_priorities_independent() {
        let mut draft = ProjectDbcConfiguration {
            library: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        for channel in ["CAN1", "CAN2"] {
            draft.assign(channel, "a");
            draft.assign(channel, "b");
        }
        draft.move_priority("CAN2", 1, 0);
        assert_eq!(draft.assignments["CAN1"], ["a", "b"]);
        assert_eq!(draft.assignments["CAN2"], ["b", "a"]);
        draft.unassign("CAN1", "a");
        assert_eq!(draft.library, ["a", "b"]);
        draft.remove("b");
        assert_eq!(draft.library, ["a"]);
        assert!(!draft.assignments.contains_key("CAN1"));
        assert_eq!(draft.assignments["CAN2"], ["a"]);
    }

    #[test]
    fn added_dbcs_are_relative_to_the_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("dbc")).unwrap();
        let inside = dir.path().join("dbc").join("body.dbc");
        fs::write(&inside, "").unwrap();
        assert_eq!(
            project_relative(dir.path(), &inside).as_deref(),
            Ok("dbc/body.dbc")
        );
        let sibling = dir.path().parent().unwrap().join("shared").join("x.dbc");
        assert_eq!(
            project_relative(dir.path(), &sibling).as_deref(),
            Ok("../shared/x.dbc")
        );
        assert!(project_relative(dir.path(), dir.path()).is_err());
    }

    #[test]
    fn dbc_priority_and_channel_edits_save_and_republish_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{}{TWO_CHANNELS}", toml("ecu", &["a.dbc", "b.dbc"]));
        let file = write_project(dir.path(), &text, &["a.dbc", "b.dbc"]);
        let mut ui = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        let a = "${workspaceFolder}/a.dbc";
        let b = "${workspaceFolder}/b.dbc";
        assert!(ui.dbc_draft.assignments.is_empty());
        assert!(present_dbcs(ui.open_project().unwrap())
            .iter()
            .all(|(_, scope)| scope.is_none()));
        assert_eq!(signals.project_dbc_count(), 2);
        assert!(signals.dbc_library().slots().is_empty());
        ui.dbc_draft.assign("CAN9", a);
        assert!(ui.save_unavailable().unwrap().contains("not declared"));
        ui.dbc_draft.unassign("CAN9", a);
        ui.dbc_draft.assign("CAN1", a);
        ui.dbc_draft.assign("CAN1", b);
        ui.dbc_draft.assign("CAN2", b);
        ui.dbc_draft.assign("CAN2", a);
        assert!(ui.configuration_dirty());
        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            assert!(ui.poll().is_none());
            assert!(Instant::now() < deadline, "save timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!ui.configuration_dirty());
        let inputs = ui.take_saved_dbcs().unwrap();
        let scopes: Vec<_> = inputs.iter().map(|(_, scope)| *scope).collect();
        assert_eq!(
            scopes,
            [
                Some(ChannelScope::Channel(0)),
                Some(ChannelScope::Channel(0)),
                Some(ChannelScope::Channel(1)),
                Some(ChannelScope::Channel(1))
            ]
        );
        signals.apply_project_dbcs(inputs);
        while signals.is_loading() {
            signals.poll();
            assert!(Instant::now() < deadline, "import timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(signals.project_dbc_count(), 2);
        let slots = signals.dbc_library().slots();
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.entry.label.as_str())
                .collect::<Vec<_>>(),
            ["a.dbc", "b.dbc", "b.dbc", "a.dbc"]
        );
        assert!(Arc::ptr_eq(
            &slots[0].entry.messages,
            &slots[3].entry.messages
        ));
        let baseline = fs::read(&file).unwrap();
        ui.dbc_disabled.insert(("CAN1".into(), a.into()));
        ui.dbc_activation_dirty = true;
        signals.set_project_dbc_overrides(ui.take_dbc_overrides().unwrap());
        assert!(!signals.dbc_library().slots()[0].enabled);
        assert!(signals.dbc_library().slots()[3].enabled);
        ui.dbc_disabled_files.insert(b.into());
        ui.dbc_activation_dirty = true;
        signals.set_project_dbc_overrides(ui.take_dbc_overrides().unwrap());
        assert!(!signals.dbc_library().slots()[1].enabled);
        assert!(!signals.dbc_library().slots()[2].enabled);
        assert!(!ui.configuration_dirty());
        assert_eq!(fs::read(&file).unwrap(), baseline);
        assert_eq!(load(&file).unwrap().definition.dbcs(), ui.dbc_draft);
    }

    #[test]
    fn dbcs_in_the_project_folder_load_without_a_manifest_entry() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{}{TWO_CHANNELS}", toml("ecu", &[]));
        fs::create_dir(dir.path().join("dbc")).unwrap();
        let file = write_project(dir.path(), &text, &["a.dbc", "dbc/b.dbc"]);
        let before = fs::read(&file).unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        assert_eq!(ui.dbc_draft.library, ["a.dbc", "dbc/b.dbc"]);
        assert_eq!(signals.project_dbc_count(), 2);
        assert!(!ui.configuration_dirty());

        // Undoing an assignment leaves nothing to save.
        ui.dbc_draft.assign("CAN1", "dbc/b.dbc");
        assert!(ui.configuration_dirty());
        ui.dbc_draft.unassign("CAN1", "dbc/b.dbc");
        assert!(!ui.configuration_dirty());
        assert_eq!(fs::read(&file).unwrap(), before);

        // Only the assigned file is written; the other stays available.
        ui.dbc_draft.assign("CAN1", "dbc/b.dbc");
        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            ui.poll();
            assert!(Instant::now() < deadline, "save timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!ui.configuration_dirty());
        assert_eq!(
            load(&file).unwrap().definition.dbcs().library,
            ["dbc/b.dbc"]
        );
        assert_eq!(ui.dbc_draft.library, ["a.dbc", "dbc/b.dbc"]);

        // "Reload DBCs" picks up a file added while the project is open.
        fs::write(dir.path().join("dbc/c.dbc"), DEMO_DBC).unwrap();
        ui.request_database_reload();
        while ui.is_loading() {
            ui.poll();
            assert!(Instant::now() < deadline, "reload timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.dbc_draft.library, ["a.dbc", "dbc/b.dbc", "dbc/c.dbc"]);
        assert_eq!(ui.take_saved_dbcs().unwrap().len(), 3);
        assert!(!ui.configuration_dirty());
    }

    #[test]
    fn database_widget_lists_project_dbcs_with_their_channels() {
        fn collect_text(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect_text(s, out)),
                _ => {}
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "{}{TWO_CHANNELS}dbc = ['${{workspaceFolder}}/b.dbc']\n",
            toml("ecu", &["a.dbc", "b.dbc"])
        );
        let file = write_project(dir.path(), &text, &["a.dbc", "b.dbc"]);
        let mut project = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        open(&mut project, &mut signals, &file);
        let mut view = DatabaseViewState::default();
        let context = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 1600.0),
            )),
            ..Default::default()
        };
        let mut texts = Vec::new();
        for _ in 0..3 {
            let mut output = context.run_ui(input.clone(), |ui| {
                project.database_configuration(ui, &mut view, &signals);
            });
            output.textures_delta.clear();
            texts.clear();
            for shape in &output.shapes {
                collect_text(&shape.shape, &mut texts);
            }
        }
        let text = texts.join("\n");
        for expected in [
            "CAN CHANNELS",
            "CAN1",
            "CAN2",
            "Database library",
            "a.dbc",
            "b.dbc",
            "Add DBC…",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
        assert!(!project.configuration_dirty());
    }

    #[test]
    fn symbol_resolution_stages_discards_and_saves_only_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let manifest = fs::read(&file).unwrap();
        let ecus = dir.path().join("canexus/ecus");
        let aliases = dir.path().join("canexus/symbols");
        fs::create_dir_all(&ecus).unwrap();
        fs::create_dir_all(&aliases).unwrap();
        fs::write(ecus.join("engine.toml"), "schema_version=1\nid='engine'").unwrap();
        let owner = aliases.join("speed.toml");
        let original =
            "schema_version=1\nid='speed'\necu='engine'\n[aliases]\nrpm = 'before' # keep\n";
        fs::write(&owner, original).unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        open(&mut ui, &mut SignalWorkspace::new(), &file);
        let id = ObjectId(ObjectKind::Symbols, "speed".into());
        let draft = || {
            original
                .replace("before", "after")
                .parse::<toml::Table>()
                .unwrap()
        };
        let generation = ui.symbol_generation();
        ui.stage_symbol_edit(id.clone(), draft()).unwrap();
        assert_ne!(generation, ui.symbol_generation());
        assert!(ui.configuration_dirty());
        assert!(ui.symbol_catalog().unwrap().files()[&id]
            .text
            .contains("after"));
        assert_eq!(fs::read_to_string(&owner).unwrap(), original);
        ui.discard_configuration_drafts();
        assert!(!ui.configuration_dirty());
        assert_eq!(ui.symbol_catalog().unwrap().files()[&id].text, original);
        let save = |ui: &mut ProjectUi| {
            ui.request_project_save(None).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while ui.is_loading() {
                ui.poll();
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
        };
        // A disk edit before staging must not become the user's baseline.
        let external = original.replace("before", "other");
        fs::write(&owner, &external).unwrap();
        ui.stage_symbol_edit(id.clone(), draft()).unwrap();
        save(&mut ui);
        assert!(ui.configuration_dirty());
        assert_eq!(fs::read_to_string(&owner).unwrap(), external);
        assert!(ui.symbol_catalog().unwrap().files()[&id]
            .text
            .contains("after"));
        fs::write(&owner, original).unwrap();
        save(&mut ui);
        assert_eq!(ui.workspace_message(), Some("Project saved"));
        assert_eq!(ui.save_files.len(), 1);
        assert_eq!(ui.save_files[0].relative_path, "canexus/symbols/speed.toml");
        assert!(!ui.configuration_dirty());
        let saved = fs::read_to_string(&owner).unwrap();
        assert!(saved.contains("after") && saved.contains("# keep"));
        assert_eq!(ui.open_project().unwrap().objects.files()[&id].text, saved);
        assert_eq!(fs::read(file).unwrap(), manifest);
    }

    #[test]
    fn parameter_sets_are_saved_changed_and_deleted_without_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let ecus = dir.path().join("canexus/ecus");
        fs::create_dir_all(&ecus).unwrap();
        fs::write(ecus.join("engine.toml"), "schema_version=1\nid='engine'").unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        open(&mut ui, &mut SignalWorkspace::new(), &file);
        let id = ObjectId(ObjectKind::Calibration, "winter".into());
        let target = dir.path().join("canexus/calibration/winter.toml");
        let set = |value: u16| {
            format!("schema_version=1\nid='winter'\nname='Winter'\necu='engine'\n[values]\nspeed={value}\n[contracts.speed]\nexpected_type='uint16'\nrepresentation='raw'\n")
                .parse::<toml::Table>()
                .unwrap()
        };
        let save = |ui: &mut ProjectUi| {
            assert!(ui.configuration_dirty());
            assert!(!ui.save_needs_stop());
            ui.request_project_save(None).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while ui.is_loading() {
                ui.poll();
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(ui.workspace_message(), Some("Project saved"));
            assert!(!ui.configuration_dirty());
        };
        let symbols = ui.symbol_generation();
        assert!(ui
            .stage_parameter_set(ObjectId(ObjectKind::Ecus, "engine".into()), None)
            .is_err());
        // Deleting a set that was never saved leaves nothing to save.
        ui.stage_parameter_set(id.clone(), Some(set(1))).unwrap();
        ui.stage_parameter_set(id.clone(), None).unwrap();
        assert!(!ui.configuration_dirty());
        ui.stage_parameter_set(id.clone(), Some(set(1))).unwrap();
        assert!(!target.exists(), "only Save Project writes");
        assert_eq!(ui.symbol_generation(), symbols, "symbols are unaffected");
        save(&mut ui);
        ui.stage_parameter_set(id.clone(), Some(set(2))).unwrap();
        save(&mut ui);
        assert!(fs::read_to_string(&target).unwrap().contains("speed = 2"));
        ui.stage_parameter_set(id.clone(), None).unwrap();
        assert!(target.exists());
        save(&mut ui);
        assert!(!target.exists());

        ui.stage_new_xcp_ecu(
            "gearbox".into(),
            "schema_version=1\nid='gearbox'".parse().unwrap(),
        )
        .unwrap();
        assert!(ui.save_needs_stop(), "an ECU affects the measurement");
    }

    #[test]
    fn diagnostic_profile_requires_explicit_save_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let mut ui = ProjectUi::with_store_path(None);
        open(&mut ui, &mut SignalWorkspace::new(), &file);
        let table: toml::Table =
            include_str!("../assets/demo-project/canexus/diagnostics/demo_ecu.toml")
                .replace("can1_powertrain", "CAN1")
                .parse()
                .unwrap();
        let target = dir.path().join("canexus/diagnostics/demo_ecu.toml");
        ui.stage_diagnostic_profile("demo_ecu", table.clone())
            .unwrap();
        assert!(!target.exists());
        assert!(ui.configuration_dirty());
        assert!(!ui.save_needs_stop());
        ui.discard_configuration_drafts();
        assert_eq!(ui.diagnostic_profiles().count(), 0);
        ui.stage_diagnostic_profile("demo_ecu", table.clone())
            .unwrap();
        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            fs::read_to_string(target)
                .unwrap()
                .parse::<toml::Table>()
                .unwrap(),
            table
        );
        let mut reopened = ProjectUi::with_store_path(None);
        open(&mut reopened, &mut SignalWorkspace::new(), &file);
        assert_eq!(reopened.diagnostic_profiles().next().unwrap().0, "demo_ecu");
        assert!(!reopened.configuration_dirty());
    }

    #[test]
    fn new_xcp_ecu_uses_shared_save_and_never_overwrites_an_existing_id() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let manifest = fs::read(&file).unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        open(&mut ui, &mut SignalWorkspace::new(), &file);
        let id = ObjectId(ObjectKind::Ecus, "engine".into());
        let target = dir.path().join("canexus/ecus/engine.toml");
        let draft = || {
            "schema_version=1\nid='engine'\nname='Engine ECU'"
                .parse::<toml::Table>()
                .unwrap()
        };
        ui.stage_new_xcp_ecu(id.1.clone(), draft()).unwrap();
        assert!(ui.configuration_dirty());
        assert!(!target.exists());
        assert!(ui.symbol_catalog().unwrap().files().contains_key(&id));
        assert!(ui.stage_new_xcp_ecu(id.1.clone(), draft()).is_err());
        ui.discard_configuration_drafts();
        assert!(!ui.configuration_dirty());
        assert!(!target.exists());
        ui.stage_new_xcp_ecu(id.1.clone(), draft()).unwrap();
        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.workspace_message(), Some("Project saved"));
        assert!(!ui.configuration_dirty());
        assert!(target.exists());
        assert_eq!(fs::read(&file).unwrap(), manifest);
        assert!(ui.open_project().unwrap().objects.files().contains_key(&id));
        assert!(load(&file).unwrap().objects.files().contains_key(&id));
        assert!(ui.stage_new_xcp_ecu(id.1.clone(), draft()).is_err());

        // Firmware files that the saved ECU names are there at once.
        fs::write(dir.path().join("engine.elf"), "elf").unwrap();
        let mut edited = draft();
        edited.insert("elf".into(), "engine.elf".into());
        edited.insert("a2l".into(), "engine.a2l".into());
        ui.stage_xcp_ecu_edit(id.1, edited).unwrap();
        ui.request_project_save(None).unwrap();
        while ui.is_loading() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.workspace_message(), Some("Project saved"));
        let open = ui.open_project().unwrap();
        // Windows can name the folder of the test in another way.
        let read = load(open.instance.project_file()).unwrap();
        assert_eq!(open.resources, read.resources);
        assert_eq!(open.resources.len(), 2);
        assert_eq!(open.diagnostics, read.diagnostics, "the A2L is missing");
    }

    #[test]
    fn one_worker_saves_root_only_channels_and_script_references() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        fs::write(dir.path().join("test.py"), "raise RuntimeError()").unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        let before = fs::read_to_string(&file).unwrap();
        ui.channel_draft.insert(
            "Drive".into(),
            ChannelDefinition {
                kind: ChannelKind::Can,
                bitrate: 250_000,
                data_bitrate: None,
            },
        );
        ui.script_draft = Some(vec!["test.py".into()]);
        assert!(ui.configuration_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
        ui.request_close();
        assert!(!ui.close_pending);
        ui.request_project_save(None).unwrap();
        assert!(ui.request_project_save(None).is_err());
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            assert!(ui.poll().is_none());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        let saved = ui.open_project().unwrap();
        assert!(saved.definition.workspace.is_none());
        assert_eq!(saved.definition.channels["Drive"].bitrate, 250_000);
        assert_eq!(
            saved.definition.resources[&ResourceKind::Scripts],
            vec!["test.py"]
        );
        assert!(!ui.configuration_dirty());
        assert_eq!(ui.workspace_message(), Some("Project saved"));
        assert!(!dir.path().join("canexus").exists());
    }

    #[test]
    fn invalid_script_draft_preserves_all_unsaved_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let mut ui = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        let before = fs::read_to_string(&file).unwrap();
        ui.channel_draft.insert(
            "Drive".into(),
            ChannelDefinition {
                kind: ChannelKind::Can,
                bitrate: 250_000,
                data_bitrate: None,
            },
        );
        ui.script_draft = Some(vec!["missing.py".into()]);
        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            assert!(ui.poll().is_none());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
        assert!(ui.channel_draft_dirty());
        assert_eq!(ui.script_draft.as_deref().unwrap(), &["missing.py"]);
        assert!(ui
            .workspace_message()
            .unwrap()
            .contains("Unable to save project"));
        ui.discard_configuration_drafts();
        assert!(!ui.configuration_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn invalid_channel_draft_is_rejected_before_starting_save_worker() {
        let dir = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let mut ui = ProjectUi::with_store_path(Some(local.path().join("map.toml")));
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        let before = fs::read_to_string(&file).unwrap();
        ui.channel_draft.insert(
            "Drive".into(),
            ChannelDefinition {
                kind: ChannelKind::CanFd,
                bitrate: 500_000,
                data_bitrate: Some(250_000),
            },
        );
        assert!(ui.request_channel_save().is_err());
        assert!(ui.workspace_save.is_none());
        assert!(ui.channel_draft_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn channel_draft_blocks_physical_setup_and_save_refreshes_mappings() {
        let dir = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &toml("ecu", &[]), &[]);
        let mut ui = ProjectUi::with_store_path(Some(local.path().join("map.toml")));
        let mut signals = SignalWorkspace::new();
        open(&mut ui, &mut signals, &file);
        let before = fs::read_to_string(&file).unwrap();
        ui.channel_draft.insert(
            "Drive".into(),
            ChannelDefinition {
                kind: ChannelKind::Can,
                bitrate: 250_000,
                data_bitrate: None,
            },
        );
        assert!(ui.hardware_setup().is_err());
        ui.request_close();
        assert!(!ui.close_pending);
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
        ui.request_channel_save().unwrap();
        assert!(ui.hardware_setup().is_err());
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            assert!(ui.poll().is_none());
            assert!(Instant::now() < deadline, "channel save timed out");
            thread::sleep(Duration::from_millis(2));
        }
        let (project, mappings) = ui.hardware_setup().unwrap().unwrap();
        assert_eq!(project.definition.channels["Drive"].bitrate, 250_000);
        assert_eq!(mappings[0].name, "Drive");
        assert_eq!(
            mappings[0].label,
            crate::channel_map_ui::StateLabel::Unmapped
        );
        assert!(!ui.channel_draft_dirty());
        assert_eq!(load(&file).unwrap().definition.channels, ui.channel_draft);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn hardware_setup_uses_only_saved_current_project_mappings() {
        use canexus_project::{DeviceSelector, LocalChannelMap, ProjectKey};

        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let store = local.path().join("channel-map.toml");
        let text = concat!(
            "schema_version = 1\n[project]\nname = \"ecu\"\n",
            "[channels.Bus]\ntype = \"can\"\nbitrate = 500000\n"
        );
        let fa = write_project(a.path(), text, &[]);
        let fb = write_project(b.path(), text, &[]);
        let mut map = LocalChannelMap::load(&store).unwrap();
        let key = ProjectKey::from_project_file(&fa).unwrap();
        map.set_mapping(
            &key,
            None,
            "Bus",
            DeviceSelector::new("vector", "4711", Some("controller:0")).unwrap(),
        )
        .unwrap();
        map.save(&store).unwrap();

        let mut ui = ProjectUi::with_store_path(Some(store.clone()));
        let mut signals = SignalWorkspace::new();
        assert!(ui.hardware_setup().unwrap().is_none());
        ui.request_open(&fa.display().to_string());
        assert!(ui.hardware_setup().is_err());
        open(&mut ui, &mut signals, &fa);
        let (_, mappings) = ui.hardware_setup().unwrap().unwrap();
        assert_eq!(mappings[0].label, crate::channel_map_ui::StateLabel::Mapped);

        ui.request_open(&fb.display().to_string());
        assert!(ui.hardware_setup().is_err());
        open(&mut ui, &mut signals, &fb);
        let (_, mappings) = ui.hardware_setup().unwrap().unwrap();
        assert_eq!(
            mappings[0].label,
            crate::channel_map_ui::StateLabel::Unmapped
        );

        fs::write(&store, "not valid toml").unwrap();
        open(&mut ui, &mut signals, &fa);
        assert!(ui.hardware_setup().is_err());
        assert_eq!(fs::read_to_string(&store).unwrap(), "not valid toml");
        assert_eq!(fs::read_dir(a.path()).unwrap().count(), 1);
        assert_eq!(fs::read_dir(b.path()).unwrap().count(), 1);
    }

    #[test]
    fn missing_dbc_is_diagnosed_and_the_other_loads() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(
            dir.path(),
            &assigned_toml("ecu", &["a.dbc", "gone.dbc"]),
            &["a.dbc"],
        );
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        let project = ui.open_project().expect("project open");
        assert_eq!(project.definition.name, "ecu");
        assert_eq!(project.diagnostics.len(), 1);
        assert_eq!(signals.project_dbc_count(), 1);
        assert_eq!(signals.dbc_library().slots().len(), 1);
        assert!(ui.error().is_none());
        // Nothing but the files we created exists in the project directory.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// REQ-PROJ-007: each problem names the file and what to do about it.
    #[test]
    fn problems_name_the_full_path_and_a_remedy() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        fs::write(
            &file,
            "schema_version = 1\n[project]\nname = \"ecu\"\nowner = \"me\"\n[resources]\n\
             dbc = [\"net/gone.dbc\"]\nscripts = [\"test\"]\nelf = [\"build/a.elf\"]\n",
        )
        .unwrap();
        fs::create_dir(dir.path().join("test")).unwrap();
        let project = load(&file).unwrap();
        let problems = problems::problems(&project);
        let find = |title: &str| problems.iter().find(|p| p.title == title).unwrap();

        let dbc = find("DBC file not found");
        assert_eq!(dbc.path, Some(dir.path().join("net").join("gone.dbc")));
        assert_eq!(
            dbc.advice,
            "Put the file there and reload the project, or choose another one."
        );
        assert_eq!(dbc.dbc.as_deref(), Some("net/gone.dbc"));
        assert!(dbc.line().contains("gone.dbc"));

        let script = find("Script is a folder or a device");
        assert_eq!(script.path, Some(dir.path().join("test")));
        assert!(script.advice.contains("Script Manager"));
        let elf = find("ELF file not found");
        assert_eq!(
            elf.advice,
            "Build the firmware and reload the project, or change its path in canexus.toml."
        );
        assert!(script.dbc.is_none() && elf.dbc.is_none());

        assert_eq!(problems.len(), 4, "{problems:?}");
        let other = problems.iter().find(|p| p.path.is_none()).unwrap();
        assert!(other.title.contains("owner"), "{}", other.title);
        assert_eq!(other.severity, Severity::Warning);
    }

    /// A missing DBC file is replaced or removed where it is reported.
    #[test]
    fn a_missing_dbc_is_corrected_in_the_problem_list() {
        let run = |ui: &mut ProjectUi, action: Option<problems::ProblemAction>| {
            let context = egui::Context::default();
            let mut texts = Vec::new();
            let mut output = context.run_ui(egui::RawInput::default(), |view| {
                ui.setup(view, &[], false, false);
                ui.correct_problem(view, action.clone());
            });
            output.textures_delta.clear();
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    texts.push(text.galley.text().to_owned());
                }
            }
            texts
        };
        let has = |texts: &[String], text: &str| texts.iter().any(|shown| shown.contains(text));
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &assigned_toml("ecu", &["gone.dbc"]), &[]);
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        let shown = run(&mut ui, None);
        assert!(has(&shown, "DBC file not found"), "{shown:?}");
        assert!(has(&shown, "gone.dbc") && has(&shown, "Choose file"));
        assert!(!ui.configuration_dirty());

        let remove = problems::ProblemAction::Remove("${workspaceFolder}/gone.dbc".into());
        run(&mut ui, Some(remove));
        assert!(ui.configuration_dirty(), "waits for Save Project");
        let shown = run(&mut ui, None);
        assert!(has(&shown, "Corrected. Save the project"), "{shown:?}");
        assert!(!has(&shown, "Choose file"));
        assert!(fs::read_to_string(&file).unwrap().contains("gone.dbc"));
        ui.discard_configuration_drafts();
        assert!(has(&run(&mut ui, None), "Choose file"));
    }

    /// A renamed file is found in the project folder by itself and still takes
    /// the place of the missing one, with its channel and priority.
    #[test]
    fn a_renamed_dbc_takes_the_place_of_the_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(
            dir.path(),
            &assigned_toml("ecu", &["gone.dbc", "a.dbc"]),
            &["a.dbc", "new.dbc"],
        );
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        let (gone, kept) = ("${workspaceFolder}/gone.dbc", "${workspaceFolder}/a.dbc");
        assert!(ui.dbc_draft.library.contains(&"new.dbc".to_owned()));
        assert!(ui.take_database("new.dbc".into(), None).is_err(), "known");
        ui.take_database("new.dbc".into(), Some(gone)).unwrap();
        assert_eq!(ui.dbc_draft.assignments["CAN1"], ["new.dbc", kept]);
        assert!(!ui.dbc_draft.library.contains(&gone.to_owned()));
        assert!(ui.take_database("b.dbc".into(), Some(gone)).is_err());

        // A replacement the channel already has is not listed twice.
        ui.take_database(kept.into(), Some("new.dbc")).unwrap();
        assert_eq!(ui.dbc_draft.assignments["CAN1"], [kept]);
        assert_eq!(ui.dbc_draft.library, [kept]);
    }

    /// REQ-PROJ-008: a file outside the project folder is marked.
    #[test]
    fn files_outside_the_project_folder_are_marked_as_not_portable() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("ecu")).unwrap();
        fs::write(dir.path().join("shared.dbc"), "").unwrap();
        let file = write_project(
            &dir.path().join("ecu"),
            &assigned_toml("ecu", &["own.dbc", "../shared.dbc"]),
            &["own.dbc"],
        );
        let project = load(&file).unwrap();
        let lines: Vec<_> = project
            .resources
            .iter()
            .map(|resource| resource_line(resource, &project.instance, None))
            .collect();
        assert_eq!(lines[0], "dbc 0: own.dbc [present]");
        assert!(
            lines[1].ends_with("shared.dbc [present] (outside the project folder, not portable)"),
            "{lines:?}"
        );
        assert!(project.diagnostics.is_empty(), "allowed (DEV-DEC-052)");
    }

    #[test]
    fn reopening_replaces_project_dbcs_and_keeps_manual_ones() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let fa = write_project(
            a.path(),
            &assigned_toml("a", &["x.dbc", "y.dbc"]),
            &["x.dbc", "y.dbc"],
        );
        let fb = write_project(b.path(), &assigned_toml("b", &["z.dbc"]), &["z.dbc"]);
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        signals.load_demo_blocking(); // manual DBC
        open(&mut ui, &mut signals, &fa);
        assert_eq!(signals.dbc_library().slots().len(), 3);
        open(&mut ui, &mut signals, &fb);
        let labels: Vec<_> = signals
            .dbc_library()
            .slots()
            .iter()
            .map(|slot| slot.entry.label.clone())
            .collect();
        assert_eq!(labels, ["demo", "z.dbc"]);
        assert_eq!(signals.project_dbc_count(), 1);
        assert_eq!(ui.open_project().unwrap().definition.name, "b");
    }

    #[test]
    fn malformed_project_reports_an_error_and_changes_nothing() {
        let (a, bad) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let fa = write_project(a.path(), &assigned_toml("a", &["x.dbc"]), &["x.dbc"]);
        let fbad = write_project(bad.path(), "this is [not toml", &[]);
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &fa);
        open(&mut ui, &mut signals, &fbad);
        assert!(ui.error().is_some());
        assert_eq!(ui.open_project().unwrap().definition.name, "a");
        assert_eq!(signals.project_dbc_count(), 1);
        // A missing file fails the same way.
        open(&mut ui, &mut signals, &bad.path().join("nope.toml"));
        assert!(ui.error().is_some());
        assert_eq!(signals.dbc_library().slots().len(), 1);
    }

    #[test]
    fn overlong_path_is_rejected_without_a_thread() {
        let mut ui = ProjectUi::with_store_path(None);
        ui.request_open(&"a".repeat(MAX_PATH_BYTES + 1));
        assert!(!ui.is_loading());
        assert!(ui.error().is_some());
    }

    #[test]
    fn dotdot_in_the_typed_path_resolves_to_the_real_project_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        write_project(dir.path(), &assigned_toml("ecu", &["a.dbc"]), &["a.dbc"]);
        let typed = dir.path().join("sub").join("..").join("canexus.toml");
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &typed);
        let project = ui.open_project().expect("project open");
        let shown = project.instance.context().project_dir().to_path_buf();
        assert!(!shown.components().any(|c| c == Component::ParentDir));
        // Same normalization as the code under test (no `\\?\` on Windows).
        assert_eq!(shown, strip_verbatim(fs::canonicalize(dir.path()).unwrap()));
        assert_eq!(signals.project_dbc_count(), 1);
        // A nonexistent parent is a load error.
        open(
            &mut ui,
            &mut signals,
            &dir.path().join("nope").join("canexus.toml"),
        );
        assert!(ui.error().is_some());
    }

    #[test]
    fn corrupt_dbc_is_noted_and_the_other_dbc_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(
            dir.path(),
            &assigned_toml("ecu", &["bad.dbc", "ok.dbc"]),
            &["ok.dbc"],
        );
        // A sparse file over the importer's size limit fails to import.
        let big = fs::File::create(dir.path().join("bad.dbc")).unwrap();
        big.set_len(64 * 1024 * 1024).unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        assert_eq!(signals.project_dbc_count(), 1);
        assert_eq!(
            signals.project_notes().len(),
            1,
            "{:?}",
            signals.project_notes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn linked_dbc_replaced_after_project_load_is_not_imported() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let file = write_project(
            dir.path(),
            &assigned_toml("ecu", &["bad.dbc", "ok.dbc"]),
            &["bad.dbc", "ok.dbc"],
        );
        fs::write(other.path().join("foreign.dbc"), DEMO_DBC).unwrap();
        let project = load(&file).unwrap();
        let inputs = present_dbcs(&project);
        assert_eq!(inputs.len(), 2);
        fs::remove_file(dir.path().join("bad.dbc")).unwrap();
        std::os::unix::fs::symlink(other.path().join("foreign.dbc"), dir.path().join("bad.dbc"))
            .unwrap();

        let mut signals = SignalWorkspace::new();
        signals.apply_project_dbcs(inputs);
        let deadline = Instant::now() + Duration::from_secs(10);
        while signals.is_loading() {
            signals.poll();
            assert!(Instant::now() < deadline, "import timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(signals.project_dbc_count(), 1);
        assert_eq!(signals.dbc_library().slots()[0].entry.label, "ok.dbc");
        assert_eq!(signals.project_notes().len(), 1);
        // The link itself is allowed (DEV-DEC-052); the changed revision is not.
        assert!(signals.project_notes()[0].contains("changed since opening"));
    }

    #[test]
    fn resource_scan_detects_changes_without_implicitly_reloading_dbcs() {
        let dir = tempfile::tempdir().unwrap();
        let config = assign_test_dbcs(
            format!(
                "{}elf = [\"firmware.elf\"]\n",
                toml("ecu", &["network.dbc"])
            ),
            &["network.dbc"],
        );
        let file = write_project(dir.path(), &config, &["network.dbc"]);
        fs::write(dir.path().join("firmware.elf"), b"original").unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        ui.set_auto_reload_elf(false);
        assert!(ui.changes.is_empty());
        assert!(ui.elf_snapshot_current(0));
        assert_eq!(signals.project_dbc_count(), 1);
        let original_id = signals.dbc_library().slots()[0].entry.id;

        // A length change avoids relying on timestamp granularity.
        fs::write(dir.path().join("network.dbc"), format!("{DEMO_DBC}\n")).unwrap();
        fs::remove_file(dir.path().join("firmware.elf")).unwrap();
        let now = Instant::now();
        ui.next_scan = now;
        ui.poll_resource_scan(now);
        assert!(ui.scan_job.is_some());
        let deadline = now + Duration::from_secs(10);
        while ui.scan_job.is_some() {
            assert!(ui.poll().is_none(), "scan must not reimport resources");
            assert!(Instant::now() < deadline, "resource scan timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.changes.len(), 2);
        assert!(!ui.elf_snapshot_current(0));
        assert_eq!(
            ui.changes[&(ResourceKind::Elf, 0)].current.status(),
            ResourceStatus::Missing
        );
        assert_eq!(signals.dbc_library().slots()[0].entry.id, original_id);
        assert_eq!(signals.project_dbc_count(), 1);

        // A reload refers to the current project even if the input field
        // was edited; new resources become the baseline.
        ui.path_text.text = "not-the-open-project.toml".into();
        ui.request_reload();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() || signals.is_loading() {
            if let Some(dbcs) = ui.poll() {
                signals.apply_project_dbcs(dbcs);
            }
            signals.poll();
            assert!(Instant::now() < deadline, "reload timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(ui.changes.is_empty());
        assert_eq!(ui.open_project().unwrap().definition.name, "ecu");
        assert_eq!(signals.project_dbc_count(), 1);
        assert_ne!(signals.dbc_library().slots()[0].entry.id, original_id);
        assert!(ui
            .open_project()
            .unwrap()
            .resources
            .iter()
            .any(|r| r.kind == ResourceKind::Elf && r.status == ResourceStatus::Missing));
    }

    #[test]
    fn automatic_elf_refresh_revokes_only_changed_generation_and_keeps_dbc_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let config = assign_test_dbcs(
            format!(
                "{}elf = [\"firmware.elf\", \"other.elf\"]\n",
                toml("ecu", &["network.dbc"])
            ),
            &["network.dbc"],
        );
        let file = write_project(dir.path(), &config, &["network.dbc"]);
        fs::write(dir.path().join("firmware.elf"), b"original").unwrap();
        fs::write(dir.path().join("other.elf"), b"other").unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        let original = ui.elf_revision(0).unwrap();
        let other_revision = ui.elf_revision(1).unwrap();
        let loaded = ui.open_project().unwrap();
        let a = canexus_project::ElfArtifact::load(loaded, 0, 1024).unwrap();
        let b = canexus_project::ElfArtifact::load(loaded, 1, 1024).unwrap();
        let peer = canexus_project::ElfArtifact::load(loaded, 0, 1024).unwrap();
        ui.track_xcp_elf(a.monitor());
        ui.track_xcp_elf(b.monitor());
        let generation = ui.elf_generation();
        fs::write(dir.path().join("firmware.elf"), b"new firmware").unwrap();
        fs::write(dir.path().join("network.dbc"), format!("{DEMO_DBC}\n")).unwrap();
        let mut changes = ui.watch.as_ref().unwrap().scan();
        ui.apply_elf_scan(&mut changes);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ResourceKind::Dbc);
        assert_ne!(ui.elf_revision(0), Some(original));
        assert_eq!(ui.elf_revision(1), Some(other_revision));
        assert_eq!(ui.elf_generation(), generation);
        assert!(!a.monitor().is_current());
        assert!(!peer.monitor().is_current());
        assert!(b.monitor().is_current());
        assert!(!ui.configuration_dirty());
        let fresh =
            canexus_project::ElfArtifact::load(ui.open_project().unwrap(), 0, 1024).unwrap();
        assert_eq!(fresh.bytes(), b"new firmware");
        assert!(fresh.monitor().is_current());
    }

    #[test]
    fn root_only_manifest_scan_observes_external_edit_delete_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        let original = "schema_version = 1\n[project]\nname = 'ECU'\n";
        fs::write(&file, original).unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);

        let scan = |ui: &mut ProjectUi| {
            let now = Instant::now();
            ui.next_scan = now;
            ui.poll_resource_scan(now);
            assert!(ui.scan_job.is_some());
            let deadline = now + Duration::from_secs(10);
            while ui.scan_job.is_some() {
                ui.poll_resource_scan(Instant::now());
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
            assert!(!ui.configuration_dirty());
        };

        fs::write(&file, original.replace("ECU", "Edited")).unwrap();
        scan(&mut ui);
        assert!(matches!(ui.manifest_changed, Ok(true)));
        assert_eq!(ui.open_project().unwrap().definition.name, "ECU");
        assert!(!ui.elf_snapshot_current(0));

        fs::remove_file(&file).unwrap();
        scan(&mut ui);
        assert!(ui.manifest_changed.is_err());

        fs::write(&file, original).unwrap();
        scan(&mut ui);
        assert!(!ui.manifest_stale());
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
    }

    #[test]
    fn files_changed_outside_are_named_and_a_reload_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        fs::write(&file, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        let scan = |ui: &mut ProjectUi| {
            ui.next_scan = Instant::now();
            ui.poll_resource_scan(Instant::now());
            let deadline = Instant::now() + Duration::from_secs(10);
            while ui.scan_job.is_some() {
                ui.poll_resource_scan(Instant::now());
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
        };
        // Whether the notice is there, and whether a click on its button counts.
        let bar = |ui: &ProjectUi, locked: Option<&str>| {
            let context = egui::Context::default();
            let mut button = None;
            let (mut shown, mut reload) = (false, false);
            for pressed in [None, None, Some(true), Some(false)] {
                let mut input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(700.0, 60.0),
                    )),
                    ..Default::default()
                };
                if let (Some(pos), Some(pressed)) = (button, pressed) {
                    input.events = vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ];
                }
                let mut output = context.run_ui(input, |view| {
                    view.horizontal(|view| reload |= ui.status(view, 0, false, locked));
                });
                output.textures_delta.clear();
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        let rect = text.galley.rect.translate(text.pos.to_vec2());
                        match text.galley.text() {
                            "Reload project" => button = Some(rect.center()),
                            "1 project file changed on disk" => shown = true,
                            _ => {}
                        }
                    }
                }
            }
            (shown, reload)
        };
        scan(&mut ui);
        assert!(!ui.changed_on_disk());
        assert_eq!(bar(&ui, None), (false, false));

        let page = dir.path().join("canexus/pages/shared");
        fs::create_dir_all(&page).unwrap();
        fs::write(
            page.join("page.toml"),
            "schema_version = 1\nname = \"Shared\"\n",
        )
        .unwrap();
        scan(&mut ui);
        assert!(ui.changed_on_disk());
        assert!(!ui.configuration_dirty());
        assert!(!ui.manifest_stale(), "pages do not touch the XCP artifacts");
        assert_eq!(bar(&ui, Some("Stop first")), (true, false));
        assert_eq!(bar(&ui, None), (true, true));

        ui.request_reload();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!ui.changed_on_disk());
        let workspace = ui.open_project().unwrap().definition.workspace.clone();
        assert_eq!(workspace.unwrap().pages()[0].name, "Shared");
    }

    #[test]
    fn externally_changed_elf_reference_revokes_tracked_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        let manifest =
            "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\nelf = ['firmware.elf']\n";
        fs::write(&file, manifest).unwrap();
        fs::write(dir.path().join("firmware.elf"), b"revision fixture").unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        let artifact = canexus_project::ElfArtifact::load(
            ui.open_project().unwrap(),
            0,
            canexus_project::MAX_ELF_BYTES,
        )
        .unwrap();
        let monitor = artifact.monitor();
        ui.track_xcp_elf(monitor.clone());
        assert!(monitor.is_current());

        fs::write(&file, manifest.replace("firmware.elf", "new.elf")).unwrap();
        let now = Instant::now();
        ui.next_scan = now;
        ui.poll_resource_scan(now);
        let deadline = now + Duration::from_secs(10);
        while ui.scan_job.is_some() {
            ui.poll_resource_scan(Instant::now());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(ui.changes.is_empty(), "old ELF bytes have not changed");
        assert!(ui.manifest_stale());
        assert!(!monitor.is_current());
        assert!(!ui.elf_snapshot_current(0));
        assert!(!ui.configuration_dirty());

        // A rebuild observed while the root is stale must not implicitly
        // adopt a revision for an ELF that the manifest no longer names.
        let baseline = ui.open_project().unwrap().resources[0].revision;
        fs::write(dir.path().join("firmware.elf"), b"new firmware bytes").unwrap();
        ui.next_scan = Instant::now();
        ui.poll_resource_scan(Instant::now());
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.scan_job.is_some() {
            ui.poll_resource_scan(Instant::now());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(ui.manifest_stale());
        assert!(ui.changes.contains_key(&(ResourceKind::Elf, 0)));
        assert_eq!(ui.open_project().unwrap().resources[0].revision, baseline);
        assert!(ui.elf_revision(0).is_none());
        assert!(!ui.configuration_dirty());
    }

    #[test]
    fn a_chosen_elf_of_this_computer_applies_at_once_and_keeps_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("ecu/canexus.toml");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let manifest =
            "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\nelf = ['firmware.elf']\n";
        fs::write(&file, manifest).unwrap();
        fs::write(file.with_file_name("firmware.elf"), b"of the project").unwrap();
        let own = root.join("own.elf");
        fs::write(&own, b"of this computer").unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        ui.channel_draft.insert(
            "can1".into(),
            ChannelDefinition {
                kind: ChannelKind::Can,
                bitrate: 250_000,
                data_bitrate: None,
            },
        );
        assert!(ui.configuration_dirty());
        let read = |ui: &ProjectUi| {
            let opened = ui.open_project().unwrap();
            canexus_project::ElfArtifact::load(opened, 0, 1 << 10).unwrap()
        };
        let artifact = read(&ui);
        let monitor = artifact.monitor();
        ui.track_xcp_elf(monitor.clone());
        for (path, bytes) in [
            (Some(own.clone()), &b"of this computer"[..]),
            (None, b"of the project"),
        ] {
            let generation = ui.elf_generation();
            ui.set_local_elf("firmware.elf".into(), path.clone())
                .unwrap();
            assert!(ui.workspace_busy(), "nothing is saved in between");
            assert!(ui.set_local_elf("firmware.elf".into(), None).is_err());
            let deadline = Instant::now() + Duration::from_secs(10);
            while ui.local_elf.is_some() {
                ui.poll();
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(ui.workspace_message, None);
            assert_eq!(ui.local_elf("firmware.elf"), path.as_deref());
            assert_eq!(read(&ui).bytes(), bytes);
            assert!(ui.elf_revision(0).is_some());
            assert_ne!(ui.elf_generation(), generation, "plans are made again");
            assert!(!monitor.is_current());
            assert!(ui.configuration_dirty(), "drafts stay");
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), manifest);
    }

    #[test]
    fn manifest_scan_from_before_save_cannot_replace_new_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        let original = "schema_version = 1\n[project]\nname = 'ECU'\n";
        fs::write(&file, original).unwrap();
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &file);
        let old_manifest = Arc::clone(ui.manifest_watch.as_ref().unwrap());
        let old_files = Arc::clone(ui.files_watch.as_ref().unwrap());

        let edited = format!("{original}# external comment\n");
        fs::write(&file, &edited).unwrap();
        ui.request_project_save(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.workspace_busy() {
            ui.poll();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ui.workspace_message(), Some("Project unchanged"));
        assert!(!ui.manifest_stale());

        let (sender, receiver) = mpsc::sync_channel(1);
        sender
            .send(ResourceScanResult {
                changes: Vec::new(),
                manifest_changed: Ok(true),
                files_changed: Err("old".into()),
            })
            .unwrap();
        ui.scan_job = Some(ResourceScanJob {
            generation: ui.watch_generation,
            manifest: old_manifest,
            files: old_files,
            receiver,
        });
        ui.poll_resource_scan(Instant::now());
        assert!(!ui.manifest_stale());
        assert!(!ui.changed_on_disk());
        assert!(!ui.configuration_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    }

    #[test]
    fn scan_result_from_previous_project_is_discarded() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let fa = write_project(a.path(), &assigned_toml("a", &["a.dbc"]), &["a.dbc"]);
        let fb = write_project(b.path(), &assigned_toml("b", &["b.dbc"]), &["b.dbc"]);
        let (mut ui, mut signals) = (ProjectUi::with_store_path(None), SignalWorkspace::new());
        open(&mut ui, &mut signals, &fa);
        fs::remove_file(a.path().join("a.dbc")).unwrap();
        let old_generation = ui.watch_generation;
        let old_watch = Arc::clone(ui.watch.as_ref().unwrap());
        let old_manifest = Arc::clone(ui.manifest_watch.as_ref().unwrap());
        let old_files = Arc::clone(ui.files_watch.as_ref().unwrap());
        open(&mut ui, &mut signals, &fb);
        let (sender, receiver) = mpsc::sync_channel(1);
        sender
            .send(ResourceScanResult {
                changes: old_watch.scan(),
                manifest_changed: Ok(true),
                files_changed: Err("old".into()),
            })
            .unwrap();
        ui.scan_job = Some(ResourceScanJob {
            generation: old_generation,
            manifest: old_manifest,
            files: old_files,
            receiver,
        });
        ui.poll_resource_scan(Instant::now());
        assert!(ui.changes.is_empty());
        assert!(!ui.changed_on_disk());
        assert_eq!(ui.open_project().unwrap().definition.name, "b");
        assert_eq!(signals.dbc_library().slots()[0].entry.label, "b.dbc");
    }

    #[test]
    fn modified_dbc_between_discovery_and_import_is_not_published() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(
            dir.path(),
            &assigned_toml("ecu", &["changed.dbc", "ok.dbc"]),
            &["changed.dbc", "ok.dbc"],
        );
        let project = load(&file).unwrap();
        let inputs = present_dbcs(&project);
        fs::write(dir.path().join("changed.dbc"), format!("{DEMO_DBC}\n")).unwrap();
        let mut signals = SignalWorkspace::new();
        signals.apply_project_dbcs(inputs);
        let deadline = Instant::now() + Duration::from_secs(10);
        while signals.is_loading() {
            signals.poll();
            assert!(Instant::now() < deadline, "import timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(signals.project_dbc_count(), 1);
        assert_eq!(signals.dbc_library().slots()[0].entry.label, "ok.dbc");
        assert_eq!(signals.project_notes().len(), 1);
        assert!(signals.project_notes()[0].contains("changed since opening"));
    }

    #[test]
    fn new_project_gets_standard_and_plugin_folders() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("fresh");
        std::fs::create_dir_all(directory.join("canexus")).unwrap();
        std::fs::write(directory.join("canexus/tests"), "blocked").unwrap();
        let store = root.path().join("local").join("channel-map.toml");
        let mut ui = ProjectUi::with_store_path(Some(store));
        ui.request_create_with_discovery(directory.to_str().unwrap(), "Fresh ECU", || {
            Err("No fixture hardware".into())
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.poll().is_none() {
            assert!(Instant::now() < deadline, "project creation timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(ui.open_project().unwrap().definition.workspace.is_none());
        // "eds" is registered by the built-in CANopen plugin.
        for file in ["__init__.pyi", "scripts/canexus.pyi"] {
            assert!(directory.join("canexus").join(file).is_file(), "{file}");
        }
        for name in ["pages", "ecus", "dbc", "scripts", "eds"] {
            assert!(directory.join("canexus").join(name).is_dir(), "{name}");
        }
        let note = ui.workspace_message.as_deref().unwrap();
        assert!(note.contains("canexus/tests"), "{note}");
    }

    #[test]
    fn project_without_standard_folders_creates_only_root_manifest() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("fresh");
        let store = root.path().join("local").join("channel-map.toml");
        let mut ui = ProjectUi::with_store_path(Some(store));
        ui.create_folders = false;
        ui.request_create_with_discovery(directory.to_str().unwrap(), "Fresh ECU", || {
            Err("No fixture hardware".into())
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.poll().is_none() {
            assert!(Instant::now() < deadline, "project creation timed out");
            thread::sleep(Duration::from_millis(2));
        }
        let project = ui.open_project().unwrap();
        assert_eq!(project.definition.name, "Fresh ECU");
        assert!(project.definition.workspace.is_none());
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        assert_eq!(ui.recent.entries[0].name, "Fresh ECU");
    }

    #[test]
    fn new_project_with_detected_hardware_creates_portable_channels_and_local_assignments() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("fresh");
        let store = root.path().join("local").join("channel-map.toml");
        let mut ui = ProjectUi::with_store_path(Some(store.clone()));
        ui.request_create_with_discovery(directory.to_str().unwrap(), "Fresh ECU", || {
            Ok(Discovered {
                driver: hardware_source::DriverSource::VectorDriver,
                channels: vec![
                    ChannelRow {
                        device: canexus_hardware::Device {
                            device_id: 4711,
                            channel: 4,
                            controller: 2,
                            capabilities: 1,
                        },
                    },
                    ChannelRow {
                        device: canexus_hardware::Device {
                            device_id: 4711,
                            channel: 7,
                            controller: 0,
                            capabilities: 0,
                        },
                    },
                ],
            })
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.poll().is_none() {
            assert!(Instant::now() < deadline, "project creation timed out");
            thread::sleep(Duration::from_millis(2));
        }
        let found = ui.take_initial_discovery().unwrap();
        assert_eq!(found.channels.len(), 2);
        while ui.channels.is_busy() {
            ui.poll();
            assert!(Instant::now() < deadline, "mapping load timed out");
            thread::sleep(Duration::from_millis(2));
        }
        let (project, mappings) = ui.hardware_setup().unwrap().unwrap();
        assert!(project.definition.workspace.is_none());
        assert_eq!(project.definition.channels.len(), 2);
        for name in ["CAN1", "CAN2"] {
            let channel = &project.definition.channels[name];
            assert_eq!(channel.kind, ChannelKind::Can);
            assert_eq!(channel.bitrate, 500_000);
            assert_eq!(channel.data_bitrate, None);
        }
        let expected = ["controller:0", "controller:2"];
        for (row, controller) in mappings.iter().zip(expected) {
            assert_eq!(row.label, crate::channel_map_ui::StateLabel::Mapped);
            let selector = row.selector.as_ref().unwrap();
            assert_eq!(selector.device(), "4711");
            assert_eq!(selector.channel(), Some(controller));
        }
        assert!(
            hardware_source::project_channels(project, mappings, &found.channels)
                .unwrap()
                .iter()
                .all(|request| !request.transmit())
        );
        let manifest = std::fs::read_to_string(directory.join("canexus.toml")).unwrap();
        assert!(!manifest.contains("4711"));
        assert!(!manifest.contains("controller:"));
        // Only the manifest and the folder skeleton.
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);
        assert!(store.is_file());
    }

    #[test]
    fn project_dbc_channel_scopes_resolve_to_capture_channels() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "{}{TWO_CHANNELS}dbc = ['${{workspaceFolder}}/b.dbc']\n",
            toml("scoped", &["a.dbc", "b.dbc"])
        );
        let file = write_project(dir.path(), &text, &["a.dbc", "b.dbc"]);
        let project = load(&file).unwrap();
        let scopes: Vec<_> = present_dbcs(&project)
            .into_iter()
            .map(|(_, scope)| scope)
            .collect();
        assert_eq!(scopes, [Some(ChannelScope::Channel(1)), None]);
    }

    #[test]
    fn stale_in_flight_project_job_is_discarded_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_project(dir.path(), &assigned_toml("a", &["x.dbc"]), &["x.dbc"]);
        let project = load(&file).unwrap();
        let mut signals = SignalWorkspace::new();
        signals.apply_project_dbcs(present_dbcs(&project));
        signals.poll(); // starts the import of the old project
        assert!(signals.is_loading());
        signals.apply_project_dbcs(Vec::new()); // reopen with no DBCs
        let deadline = Instant::now() + Duration::from_secs(10);
        while signals.is_loading() {
            signals.poll();
            assert!(Instant::now() < deadline, "import timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(signals.dbc_library().slots().len(), 0);
        assert_eq!(signals.project_dbc_count(), 0);
    }
}
