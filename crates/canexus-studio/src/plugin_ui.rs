//! Project-aware native plugin manager. No native calls or file reads on
//! the GUI thread. Native descriptors can contribute host-rendered widgets
//! to the existing Craft project workspace after explicit activation.

use canexus_core::{
    can::CanFrame,
    event::Observed,
    plugin_host::{
        catalog::{Catalog, Provider},
        panel::{Control, Reply, Status, MAX_VIEWS},
        trace_view, Requirement,
    },
    plugin_package::{
        self,
        trust::{Pin, Store},
        Sha256Digest, Target,
    },
    protocol_plugin::{self, builtin::Xcp, j1939::J1939, ProtocolPlugin},
};
use canexus_plugin_native::panel_session::{
    self, Operation, Prepared, ServiceBinding, Session, Snapshot,
};
use canexus_project::{LoadedProject, PluginRequirements, Severity, WorkspaceDefinition};
use canexus_studio::design_system::components::{self as ds, ButtonKind, ChromeKind, StatusKind};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, RwLock},
    thread,
    time::{Duration, Instant},
};

use crate::{
    external_observers::{Externals, Feeder},
    service_link::{LiveService, ServiceLink},
    trace_values::SharedValues,
};

mod maintenance;

const MAX_PATH: usize = 4096;

const BUILTINS: [protocol_plugin::Manifest; 5] = [
    canexus_plugin_canopen::plugin::Canopen::MANIFEST,
    canexus_plugin_isotp::plugin::Isotp::MANIFEST,
    canexus_plugin_uds::Uds::MANIFEST,
    J1939::MANIFEST,
    Xcp::MANIFEST,
];

pub(crate) const NATIVE_WIDGET_KIND: &str = "plugin.native";

/// Portable provider reference only. Loading a page never approves or
/// executes code, and no package path or worker token is persisted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeWidget {
    pub(crate) plugin: String,
    pub(crate) panel: String,
    pub(crate) state_version: u16,
}

impl NativeWidget {
    pub(crate) fn valid(&self) -> bool {
        plugin_package::valid_id(&self.plugin)
            && plugin_package::valid_id(&self.panel)
            && self.state_version != 0
    }
}

pub(crate) struct NativeWidgetType {
    pub(crate) title: String,
    pub(crate) binding: NativeWidget,
}

// IDs are stable across page moves and float/redock. Hashing also maps
// legacy mixed-case portable widget IDs into the native ID grammar.
fn dock_view_id(widget: &str) -> String {
    format!("dock-{}", Sha256Digest::of(widget.as_bytes()))
}

#[derive(Clone)]
struct Project {
    file: PathBuf,
    requirements: PluginRequirements,
    invalid: bool,
}
impl From<&LoadedProject> for Project {
    fn from(project: &LoadedProject) -> Self {
        Self {
            file: project.instance.project_file().to_owned(),
            requirements: project.definition.plugins.clone(),
            invalid: project.diagnostics.iter().any(|d| {
                d.severity == Severity::Error
                    && (d.key_path == "plugins" || d.key_path.starts_with("plugins."))
            }),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Config {
    root: String,
    trust: String,
    stage: String,
}
struct Paths {
    root: PathBuf,
    trust: PathBuf,
    stage: PathBuf,
    project: PathBuf,
}

fn external(path: &str, project: &Path, directory: bool) -> Result<PathBuf, String> {
    let raw = Path::new(path);
    if path.len() > MAX_PATH || !raw.is_absolute() {
        return Err("Local paths must be absolute and at most 4096 bytes".into());
    }
    let meta = std::fs::symlink_metadata(raw).map_err(|error| error.to_string())?;
    if meta.file_type().is_symlink()
        || (directory && !meta.is_dir())
        || (!directory && !meta.is_file())
    {
        return Err("Local paths must name real directories or regular files".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err("Reparse points are not allowed".into());
        }
    }
    let canonical = std::fs::canonicalize(raw).map_err(|error| error.to_string())?;
    if canonical.starts_with(project) || (directory && project.starts_with(&canonical)) {
        return Err("Plugin storage must be outside and separate from the ECU checkout".into());
    }
    Ok(canonical)
}

fn paths(project: &Project, config: &Config) -> Result<Paths, String> {
    let file = std::fs::canonicalize(&project.file).map_err(|error| error.to_string())?;
    let directory = file.parent().ok_or("Project has no parent")?;
    let root = external(&config.root, directory, true)?;
    let trust = external(&config.trust, directory, false)?;
    let stage = external(&config.stage, directory, true)?;
    if root.starts_with(&stage) || stage.starts_with(&root) || trust.starts_with(&root) {
        return Err("Use separate package, trust and stage locations".into());
    }
    Ok(Paths {
        root,
        trust,
        stage,
        project: file,
    })
}

/// Local plugin storage read when a new project is created. Holds paths only;
/// all file access happens on the caller's worker thread.
#[derive(Clone, Default)]
pub(crate) struct FolderRegistrations(Option<Config>);

impl FolderRegistrations {
    /// Folder names registered by built-in plugins and by installed packages
    /// the user has approved for this platform. Unapproved packages are
    /// ignored; no plugin code runs. The second value explains why approved
    /// packages could not be read.
    pub(crate) fn collect(&self, project_directory: &Path) -> (BTreeSet<String>, Option<String>) {
        let mut folders: BTreeSet<String> = BUILTINS
            .iter()
            .flat_map(|manifest| manifest.project_folders)
            .map(|name| (*name).to_owned())
            .collect();
        let error = match self.installed(project_directory) {
            Ok(installed) => {
                folders.extend(installed);
                None
            }
            Err(error) => Some(error),
        };
        (folders, error)
    }

    fn installed(&self, project_directory: &Path) -> Result<Vec<String>, String> {
        let Some(config) = &self.0 else {
            return Ok(Vec::new());
        };
        // Without a package root or a trust store nothing can be approved.
        for path in [&config.root, &config.trust] {
            if path.is_empty() || matches!(Path::new(path).try_exists(), Ok(false)) {
                return Ok(Vec::new());
            }
        }
        let Some(target) = Target::current() else {
            return Ok(Vec::new());
        };
        let directory =
            std::fs::canonicalize(project_directory).map_err(|error| error.to_string())?;
        let root = external(&config.root, &directory, true)?;
        let trust = external(&config.trust, &directory, false)?;
        let trust = Store::load(&trust).map_err(|error| format!("Local trust: {error:?}"))?;
        let packages = plugin_package::discover(&[root])
            .map_err(|error| format!("{:?}: {:?}", error.path, error.problem))?;
        Ok(packages
            .entries()
            .iter()
            .filter_map(|entry| entry.result.as_ref().ok())
            .filter(|package| {
                Pin::candidate(package, target).is_ok_and(|pin| trust.is_approved(&pin))
            })
            .flat_map(|package| package.manifest().project_folders().iter().cloned())
            .collect())
    }
}

fn workspace_file(paths: &Paths, id: &str) -> PathBuf {
    let path = paths.project.as_os_str().as_encoded_bytes();
    let mut identity = Vec::with_capacity(path.len() + id.len() + 8);
    identity.extend_from_slice(&(path.len() as u64).to_le_bytes());
    identity.extend_from_slice(path);
    identity.extend_from_slice(id.as_bytes());
    paths
        .stage
        .join(format!("views-{}.json", Sha256Digest::of(&identity)))
}

#[derive(Clone)]
struct Row {
    id: String,
    status: String,
    pin: Option<Pin>,
    activatable: bool,
    manifest: Option<plugin_package::Manifest>,
    approved: bool,
    dependency_diagnostics: Vec<String>,
}

impl Row {
    fn matches(&self, query: &str) -> bool {
        self.id.to_ascii_lowercase().contains(query)
            || self.status.to_ascii_lowercase().contains(query)
    }
}

/// Read-only projection of an existing package-catalog entry, not a registry.
struct InventoryRow {
    id: String,
    path: PathBuf,
    status: String,
    manifest: Option<plugin_package::Manifest>,
    digest: Option<Sha256Digest>,
    approved: Option<bool>,
    declared: bool,
}

impl InventoryRow {
    fn from_entry(
        entry: &plugin_package::Entry,
        catalog: &Catalog<'_>,
        target: Target,
        trust: &Store,
        requirements: &PluginRequirements,
    ) -> Self {
        let id = entry.id.clone().unwrap_or_else(|| "Unknown package".into());
        let declared = requirements.get(&id).is_some();
        let mut row = Self {
            id,
            path: entry.path.clone(),
            status: String::new(),
            manifest: None,
            digest: None,
            approved: None,
            declared,
        };
        match &entry.result {
            Ok(package) => {
                let manifest = package.manifest();
                let requirement = Requirement {
                    id: manifest.id(),
                    minimum: manifest.version(),
                    maximum_exclusive: None,
                };
                row.status = match catalog.resolve(requirement, target) {
                    Ok(Provider::Native(_)) => "Compatible metadata".into(),
                    Ok(Provider::Builtin(_)) => "Conflicting built-in provider".into(),
                    Err(error) => format!("{error:?}"),
                };
                row.approved = Pin::candidate(package, target)
                    .ok()
                    .map(|pin| trust.is_approved(&pin));
                row.digest = Some(package.manifest_digest());
                row.manifest = Some(manifest.clone());
            }
            Err(problem) => row.status = format!("Invalid package: {problem:?}"),
        }
        row
    }

    fn matches(&self, query: &str) -> bool {
        self.id.to_ascii_lowercase().contains(query)
            || self.status.to_ascii_lowercase().contains(query)
    }
}

struct ScanResult {
    rows: Vec<Row>,
    inventory: Vec<InventoryRow>,
}

fn scan(project: &Project, config: &Config) -> Result<ScanResult, String> {
    let paths = paths(project, config)?;
    let target = Target::current().ok_or("Unsupported native target")?;
    let packages = plugin_package::discover(&[paths.root])
        .map_err(|error| format!("{:?}: {:?}", error.path, error.problem))?;
    let trust = Store::load(&paths.trust).map_err(|error| format!("Local trust: {error:?}"))?;
    let catalog = Catalog::new(&BUILTINS, &packages);
    let inventory = packages
        .entries()
        .iter()
        .map(|entry| {
            InventoryRow::from_entry(entry, &catalog, target, &trust, &project.requirements)
        })
        .collect();
    let rows = project
        .requirements
        .iter()
        .map(|requirement| {
            let id = requirement.id().to_owned();
            let unavailable = |status: String| Row {
                id: id.clone(),
                status,
                pin: None,
                activatable: false,
                manifest: None,
                approved: false,
                dependency_diagnostics: Vec::new(),
            };
            let package = match catalog.resolve(requirement.requirement(), target) {
                Ok(Provider::Native(package)) => package,
                Ok(Provider::Builtin(manifest)) => {
                    let [a, b, c] = manifest.version;
                    return unavailable(format!(
                        "{a}.{b}.{c} · Built-in protocol; configured through its protocol tools"
                    ));
                }
                Err(error) => return unavailable(format!("{error:?}")),
            };
            let pin = match Pin::candidate(package, target) {
                Ok(pin) => pin,
                Err(error) => return unavailable(format!("{error:?}")),
            };
            let approved = trust.is_approved(&pin);
            let manifest = package.manifest();
            let dependency_diagnostics = manifest
                .dependencies()
                .iter()
                .map(|dependency| {
                    let requirement = dependency.requirement();
                    let status = match catalog.resolve(requirement, target) {
                        Ok(_) => "Compatible metadata".to_owned(),
                        Err(error) => format!("{error:?}"),
                    };
                    format!("{}: {status}", requirement.id)
                })
                .collect();
            // The single-image preparation path cannot activate dependencies.
            let eligible = panel_session::supported(manifest.kind(), manifest.capabilities())
                && manifest.dependencies().is_empty();
            let reads_frames = manifest.capabilities().receive_capture;
            let [a, b, c] = pin.version();
            Row {
                id,
                status: format!(
                    "{a}.{b}.{c} · {} · {}",
                    if approved {
                        "Approved metadata"
                    } else {
                        "Unapproved"
                    },
                    if eligible && reads_frames {
                        "Panel, Trace View or observer, reads Trace frames"
                    } else if eligible {
                        "Command-only panel"
                    } else {
                        "Runtime integration not available"
                    }
                ),
                pin: Some(pin),
                activatable: approved && eligible && !project.invalid,
                manifest: Some(manifest.clone()),
                approved,
                dependency_diagnostics,
            }
        })
        .collect();
    Ok(ScanResult { rows, inventory })
}

fn prepare(project: Project, config: Config, pin: Pin) -> Result<Prepared, panel_session::Error> {
    let fail = panel_session::Error::Preparation;
    let paths = paths(&project, &config).map_err(fail)?;
    let target = Target::current().ok_or_else(|| fail("Unsupported target".into()))?;
    let catalog = plugin_package::discover(std::slice::from_ref(&paths.root))
        .map_err(|error| fail(format!("Catalog: {:?}", error.problem)))?;
    let trust = Store::load(&paths.trust).map_err(|error| fail(format!("Trust: {error:?}")))?;
    let requirement = project
        .requirements
        .get(pin.id())
        .ok_or_else(|| fail("Plugin is not declared".into()))?;
    if !matches!(
        Catalog::new(&BUILTINS, &catalog).resolve(requirement.requirement(), target),
        Ok(Provider::Native(_))
    ) {
        return Err(fail(
            "Plugin provider is ambiguous or unavailable; scan again".into(),
        ));
    }
    let image = project
        .requirements
        .prepare(pin.id(), &catalog, target, &trust)
        .map_err(|error| fail(format!("Preparation: {error:?}")))?;
    if image.pin() != &pin {
        return Err(fail("Package identity changed; scan again".into()));
    }
    Ok(Prepared {
        workspace_file: Some(workspace_file(&paths, pin.id())),
        image: Arc::new(image),
        trust: Arc::new(RwLock::new(trust)),
        stage_root: paths.stage,
        trust_path: Some(paths.trust),
    })
}

struct ScanJob {
    generation: u64,
    config: Config,
    receiver: mpsc::Receiver<Result<ScanResult, String>>,
}

/// Render validated controls from owned host data. No runtime or service
/// access is available to this renderer; it returns only a command intent.
fn render_controls<'a>(
    ui: &mut egui::Ui,
    panel: &canexus_core::plugin_host::panel::Panel,
    reply: impl Fn(&str) -> Option<&'a str>,
) -> Option<String> {
    let mut intent = None;
    for control in &panel.controls {
        ui.push_id(control.id(), |ui| match control {
            Control::Text { text, .. } => {
                ui.label(text);
            }
            Control::Button { label, .. } | Control::Readout { label, .. } => {
                let readout_label;
                let label = if matches!(control, Control::Readout { .. }) {
                    readout_label = format!("Refresh {label}");
                    &readout_label
                } else {
                    label
                };
                if ds::button(ui, ButtonKind::Secondary, label, true).clicked() {
                    intent = Some(control.id().to_owned());
                }
                if let Some(value) = reply(control.id()) {
                    ui.label(value);
                }
            }
        });
    }
    intent
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewChangeKind {
    Remove,
    Reset,
}

struct ViewChange {
    id: String,
    panel: String,
    version: u16,
    kind: ViewChangeKind,
}

impl ViewChange {
    fn new(view: &panel_session::View, kind: ViewChangeKind) -> Self {
        Self {
            id: view.saved.id().to_owned(),
            panel: view.saved.panel_id().to_owned(),
            version: view.saved.state_version(),
            kind,
        }
    }

    fn matches(&self, view: &panel_session::View) -> bool {
        self.id == view.saved.id()
            && self.panel == view.saved.panel_id()
            && self.version == view.saved.state_version()
            && (self.kind == ViewChangeKind::Remove
                || matches!(
                    view.status,
                    Status::Placeholder(Some(
                        canexus_core::plugin_host::panel::Error::IncompatibleState { .. }
                    ))
                ))
    }

    fn operation(self, view: &panel_session::View) -> Option<Operation> {
        if !self.matches(view) {
            return None;
        }
        Some(match self.kind {
            ViewChangeKind::Remove => Operation::Remove { view: self.id },
            ViewChangeKind::Reset => Operation::Reset { view: self.id },
        })
    }
}

/// Shortest time between two row requests to one provider. Its worker also
/// serves panel commands and rechecks the local trust file every time.
const ROWS_INTERVAL: Duration = Duration::from_millis(50);

/// Displayed frames of one Trace whose plugin columns are outstanding.
pub(crate) struct RowRequest {
    pub(crate) plugin: String,
    pub(crate) view: String,
    pub(crate) rows: Vec<Observed<CanFrame>>,
}

/// One independently scheduled provider. A busy native callback cannot
/// consume another provider's command slot or overwrite its view replies.
struct ActivePanel {
    session: Option<Session>,
    bound_capture: Option<LiveService>,
    snapshot: Option<Snapshot>,
    message: Option<String>,
    last_reply: Option<(String, String, String)>,
    pending_reply: Option<(String, String)>,
    pending_dock_view: Option<String>,
    dock_replies: BTreeMap<String, BTreeMap<String, String>>,
    dock_errors: BTreeMap<String, String>,
    view_change: Option<ViewChange>,
    /// Row request in flight. It is not a user operation: controls stay
    /// enabled and one user operation may wait for it in `queued`.
    computing: Option<(String, Vec<Observed<CanFrame>>)>,
    queued: Option<(Operation, Option<(String, String)>)>,
    rows_at: Option<Instant>,
    rows_view: Option<String>,
    /// Passes the frames of the stream to the plugin's Trace observer. Like a
    /// row request, this is no user operation.
    feeder: Feeder,
}

impl ActivePanel {
    fn new(session: Session, live: Option<LiveService>) -> Self {
        Self {
            session: Some(session),
            bound_capture: live,
            snapshot: None,
            message: None,
            last_reply: None,
            pending_reply: None,
            pending_dock_view: None,
            dock_replies: BTreeMap::new(),
            dock_errors: BTreeMap::new(),
            view_change: None,
            computing: None,
            queued: None,
            rows_at: None,
            rows_view: None,
            feeder: Feeder::default(),
        }
    }

    /// Whether a user operation is outstanding.
    fn busy(&self) -> bool {
        self.queued.is_some()
            || (!self.in_background() && self.session.as_ref().is_some_and(Session::busy))
    }

    fn observer_problem(&self) -> Option<String> {
        let observer = &self.snapshot.as_ref()?.trace_observer;
        let error = observer.as_ref().err()?;
        Some(format!("Trace observer not available: {error:?}"))
    }

    /// Whether the session works on something the user did not ask for.
    fn in_background(&self) -> bool {
        self.computing.is_some() || self.feeder.waiting()
    }

    /// Passes the next frames to the plugin's observer. Returns whether its
    /// answer is outstanding.
    fn observe(&mut self, log: &Externals) -> bool {
        let Some(session) = self.session.as_mut().filter(|session| !session.busy()) else {
            return self.feeder.waiting();
        };
        let Some(descriptor) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.trace_observer.as_ref().ok()?.as_ref())
        else {
            return false;
        };
        if let Some(operation) = self.feeder.request(log, descriptor.info()) {
            if session.submit(operation).is_err() {
                self.feeder.cancel();
            }
        }
        self.feeder.waiting()
    }

    /// Ask for the values of the frames the Traces show, one view at a time
    /// in turn. Returns whether values remain outstanding.
    fn request_rows(&mut self, wanted: &[&RowRequest]) -> bool {
        if wanted.is_empty() {
            return self.computing.is_some();
        }
        let now = Instant::now();
        let ready = self
            .rows_at
            .is_none_or(|last| now.duration_since(last) >= ROWS_INTERVAL);
        let Some(session) = self.session.as_mut().filter(|session| !session.busy()) else {
            return true;
        };
        if !ready {
            return true;
        }
        let views: BTreeSet<_> = wanted.iter().map(|request| request.view.as_str()).collect();
        let last = self.rows_view.as_deref().unwrap_or_default();
        let view = views
            .iter()
            .find(|view| **view > last)
            .or_else(|| views.first())
            .map(|view| (*view).to_owned())
            .unwrap_or_default();
        // Traces sharing a view alternate, so none starves behind a live one.
        let sharing: Vec<_> = wanted
            .iter()
            .filter(|request| request.view == view)
            .collect();
        let longest = sharing.iter().map(|request| request.rows.len()).max();
        let mut rows: Vec<Observed<CanFrame>> = Vec::new();
        for index in 0..longest.unwrap_or(0) {
            for row in sharing.iter().filter_map(|request| request.rows.get(index)) {
                if rows.len() < trace_view::MAX_ROWS && !rows.contains(row) {
                    rows.push(*row);
                }
            }
        }
        let operation = Operation::TraceRows {
            view: view.clone(),
            rows: rows.clone(),
        };
        if session.submit(operation).is_ok() {
            self.rows_at = Some(now);
            self.rows_view = Some(view.clone());
            self.computing = Some((view, rows));
        }
        true
    }

    fn poll(&mut self, id: &str, capture: Option<&ServiceLink>, values: &SharedValues) -> bool {
        if let Some(bound) = &self.bound_capture {
            let current = capture.and_then(ServiceLink::live);
            if !current.is_some_and(|live| live.same_session(bound) && live.is_alive()) {
                self.message = Some("Capture ended; activate the plugin again".into());
                return false;
            }
        }
        if let Some(update) = self.session.as_mut().and_then(Session::poll) {
            if let Some((view, rows)) = self.computing.take().filter(|_| !update.closed) {
                let mut values = values.borrow_mut();
                match (update.result, update.trace_rows) {
                    (Ok(_), Some(cells)) => values.insert(id, &view, rows, cells),
                    (Err(error), _) => values.fail(id, &view, rows, &format!("{error:?}")),
                    (Ok(_), None) => values.fail(id, &view, rows, "No values"),
                }
                if let Some((operation, reply)) = self.queued.take() {
                    self.submit(operation, reply);
                }
                return true;
            }
            if self.feeder.waiting() && !update.closed {
                self.feeder.finish(match update.result {
                    Ok(_) => update.observed.ok_or_else(|| "No answer".to_owned()),
                    Err(error) => Err(format!("{error:?}")),
                });
                if let Some((operation, reply)) = self.queued.take() {
                    self.submit(operation, reply);
                }
                return true;
            }
            // The command may have changed how the plugin computes values.
            values.borrow_mut().invalidate(id);
            if let Some(snapshot) = update.snapshot {
                // A reply belongs to a renderer incarnation, not just its
                // persistent view ID. Hide/rebind/removal must discard it.
                let previous = self.snapshot.as_ref();
                self.dock_replies.retain(|id, _| {
                    let before = previous.and_then(|old| {
                        old.views.iter().find(|view| view.saved.id() == id.as_str())
                    });
                    let after = snapshot
                        .views
                        .iter()
                        .find(|view| view.saved.id() == id.as_str());
                    matches!(
                        (before.map(|view| view.status), after.map(|view| view.status)),
                        (Some(Status::Bound(a)), Some(Status::Bound(b))) if a == b
                    )
                });
                self.snapshot = Some(snapshot);
            }
            let origin = self.pending_dock_view.take();
            if let Some(id) = &origin {
                self.dock_errors.remove(id);
            }
            match update.result {
                Ok(Some(reply)) => {
                    let text = match reply {
                        Reply::Readout(text) => text,
                        Reply::Command(bytes) => format!("{bytes:02X?}"),
                    };
                    if let Some((view, control)) = self.pending_reply.take() {
                        if view.starts_with("dock-") {
                            self.dock_replies
                                .entry(view)
                                .or_default()
                                .insert(control, text);
                        } else {
                            self.last_reply = Some((view, control, text));
                        }
                    }
                    self.message = None;
                }
                Ok(None) => self.message = self.observer_problem(),
                Err(error) => {
                    let message = format!("{error:?}");
                    if let Some(id) = origin.filter(|_| !update.closed) {
                        self.dock_errors.insert(id, message);
                    } else {
                        self.message = Some(message);
                    }
                }
            }
            self.pending_reply = None;
            if update.closed {
                return false;
            }
        }
        true
    }

    fn submit(&mut self, operation: Operation, reply: Option<(String, String)>) {
        self.view_change = None;
        let origin = match &operation {
            Operation::Create { view, .. }
            | Operation::Show { view }
            | Operation::Remove { view }
            | Operation::Reset { view } => Some(view.as_str()),
            _ => reply.as_ref().map(|(view, _)| view.as_str()),
        }
        .filter(|view| view.starts_with("dock-"))
        .map(str::to_owned);
        if self.in_background() && self.queued.is_none() {
            self.queued = Some((operation, reply));
            return;
        }
        if let Some(session) = self.session.as_mut() {
            match session.submit(operation) {
                Ok(()) => {
                    if reply.is_none() {
                        self.last_reply = None;
                    }
                    self.pending_reply = reply;
                    self.pending_dock_view = origin;
                    self.message = None;
                }
                Err(error) => {
                    let message = format!("{error:?}");
                    if let Some(id) = origin {
                        self.dock_errors.insert(id, message);
                    } else {
                        self.message = Some(message);
                    }
                }
            }
        }
    }

    /// Offer only verified live schema descriptors, not manifest guesses.
    pub(crate) fn widget_types(&self) -> Vec<NativeWidgetType> {
        self.snapshot.as_ref().map_or_else(Vec::new, |snapshot| {
            snapshot
                .panels
                .iter()
                .map(|panel| NativeWidgetType {
                    title: panel.title.clone(),
                    binding: NativeWidget {
                        plugin: snapshot.plugin_id.clone(),
                        panel: panel.id.clone(),
                        state_version: panel.state_version,
                    },
                })
                .collect()
        })
    }

    /// Drop removed dock presentations only, across all pages, never the
    /// plugin runtime or views owned by the independent manager.
    pub(crate) fn prune_docked(&mut self, model: &WorkspaceDefinition) {
        if self.session.is_none() || self.busy() {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if self.dock_errors.is_empty()
            && !snapshot
                .views
                .iter()
                .any(|view| view.saved.id().starts_with("dock-"))
        {
            return;
        }
        let desired: BTreeSet<_> = model
            .pages()
            .iter()
            .flat_map(|page| &page.widgets)
            .filter(|widget| {
                widget.kind == NATIVE_WIDGET_KIND
                    && serde_json::from_str::<NativeWidget>(&widget.configuration)
                        .is_ok_and(|binding| binding.plugin == snapshot.plugin_id)
            })
            .map(|widget| dock_view_id(&widget.id))
            .collect();
        self.dock_errors.retain(|id, _| desired.contains(id));
        let orphan = snapshot.views.iter().find(|view| {
            view.saved.id().starts_with("dock-") && !desired.contains(view.saved.id())
        });
        if let Some(view) = orphan {
            let id = view.saved.id().to_owned();
            self.dock_replies.remove(&id);
            self.submit(Operation::Remove { view: id }, None);
        }
    }

    /// Render a single stable Craft widget using only the worker snapshot.
    /// Moving or floating a widget never recreates its native runtime.
    pub(crate) fn render_docked(
        &mut self,
        ui: &mut egui::Ui,
        widget: &str,
        binding: &NativeWidget,
    ) {
        let Some(snapshot) = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.plugin_id == binding.plugin)
        else {
            ds::status(ui, StatusKind::Info, "Waiting for provider schema");
            ui.label(format!("Provider: {}", binding.plugin));
            ui.label("The saved widget remains in the project.");
            if self.busy() {
                ui.spinner();
            } else if let Some(message) = &self.message {
                ds::status(ui, StatusKind::Error, message);
            }
            return;
        };
        if !snapshot
            .panels
            .iter()
            .any(|panel| panel.id == binding.panel && panel.state_version == binding.state_version)
        {
            ds::status(
                ui,
                StatusKind::Error,
                "The installed plugin does not provide this compatible widget schema.",
            );
            return;
        }
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            ui.label(format!("Provider: {}", binding.plugin));
            ui.label(format!("Schema {}", binding.state_version));
        });
        let id = dock_view_id(widget);
        let busy = self.busy();
        let mut operation = None;
        let mut reply = None;
        if busy {
            ui.spinner();
        }
        if let Some(message) = &self.message {
            ds::status(ui, StatusKind::Error, message);
        }
        if let Some(message) = self.dock_errors.get(&id) {
            ds::status(ui, StatusKind::Error, message);
        }
        ui.add_enabled_ui(!busy, |ui| {
            let Some(view) = snapshot.views.iter().find(|view| view.saved.id() == id) else {
                if ds::button(
                    ui,
                    ButtonKind::Primary,
                    "Open plugin widget",
                    snapshot.views.len() < MAX_VIEWS,
                )
                .clicked()
                {
                    operation = Some(Operation::Create {
                        view: id.clone(),
                        panel: binding.panel.clone(),
                    });
                }
                return;
            };
            if view.saved.panel_id() != binding.panel
                || view.saved.state_version() != binding.state_version
            {
                ds::status(
                    ui,
                    StatusKind::Error,
                    "Saved local plugin state is incompatible; no command is enabled.",
                );
                return;
            }
            match view.status {
                Status::Hidden => {
                    if ds::button(ui, ButtonKind::Secondary, "Reopen plugin widget", true).clicked()
                    {
                        operation = Some(Operation::Show { view: id.clone() });
                    }
                }
                Status::Placeholder(problem) => {
                    ds::status(
                        ui,
                        StatusKind::Warning,
                        &format!("Unavailable: {problem:?}"),
                    );
                }
                Status::Bound(token) => {
                    if let Some(panel) = &view.panel {
                        if let Some(control) = render_controls(ui, panel, |control| {
                            self.dock_replies
                                .get(&id)
                                .and_then(|values| values.get(control))
                                .map(String::as_str)
                        }) {
                            operation = Some(Operation::Invoke {
                                token,
                                control: control.clone(),
                            });
                            reply = Some((id.clone(), control));
                        }
                    }
                    if ds::button(ui, ButtonKind::Secondary, "Save local plugin state", true)
                        .clicked()
                    {
                        operation = Some(Operation::Save);
                        reply = None;
                    }
                }
            }
        });
        if let Some(operation) = operation {
            self.submit(operation, reply);
        }
    }

    fn render_manager(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        if self.session.is_some() {
            ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
                if ds::button(
                    ui,
                    ButtonKind::Secondary,
                    "Save plugin views",
                    !busy && self.snapshot.is_some(),
                )
                .clicked()
                {
                    self.submit(Operation::Save, None);
                }
                if ds::button(ui, ButtonKind::Secondary, "Deactivate", !self.busy()).clicked() {
                    self.submit(Operation::Shutdown, None);
                }
                if self.busy() {
                    ui.spinner();
                    ds::status(ui, StatusKind::Info, "Plugin worker busy");
                }
            });
        }
        if let Some(message) = &self.message {
            ds::status(ui, StatusKind::Error, message);
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let busy = self.busy();
        if busy
            || self
                .view_change
                .as_ref()
                .is_some_and(|change| !snapshot.views.iter().any(|view| change.matches(view)))
        {
            self.view_change = None;
        }
        let mut action = None;
        let mut reply = None;
        ui.add_enabled_ui(!busy, |ui| {
            ui.heading(&snapshot.plugin_id);
            ds::toolbar_group(ui, |ui| {
                for panel in &snapshot.panels {
                    if ds::button(
                        ui,
                        ButtonKind::Secondary,
                        &format!("New {}", panel.title),
                        snapshot.views.len() < MAX_VIEWS,
                    )
                    .clicked()
                    {
                        if let Some(view) = (1..=MAX_VIEWS)
                            .map(|id| format!("view-{id}"))
                            .find(|id| !snapshot.views.iter().any(|v| v.saved.id() == id))
                        {
                            action = Some(Operation::Create {
                                view,
                                panel: panel.id.clone(),
                            });
                        }
                    }
                }
            });
            for view in snapshot.views.iter().filter(|view| !view.saved.id().starts_with("dock-")) {
                let id = view.saved.id().to_owned();
                ui.push_id(&id, |ui| {
                    ui.group(|ui| {
                        ui.strong(format!(
                            "{} · {}",
                            view.panel.as_ref().map_or(view.saved.panel_id(), |p| p.title.as_str()),
                            id
                        ));
                        match view.status {
                            Status::Hidden => {
                                ds::status(ui, StatusKind::Neutral, "Hidden");
                                if ds::button(ui, ButtonKind::Secondary, "Reopen view", true).clicked() {
                                    action = Some(Operation::Show { view: id.clone() });
                                }
                            }
                            Status::Placeholder(problem) => {
                                ds::status(ui, StatusKind::Warning, &format!("Unavailable: {problem:?}"));
                                if matches!(problem, Some(canexus_core::plugin_host::panel::Error::IncompatibleState { .. }))
                                    && ds::button(ui, ButtonKind::Destructive, "Reset incompatible view state", true).clicked()
                                {
                                    self.view_change = Some(ViewChange::new(view, ViewChangeKind::Reset));
                                }
                            }
                            Status::Bound(token) => {
                                if ds::button(ui, ButtonKind::Quiet, "Close view", true).clicked() {
                                    action = Some(Operation::Hide { token });
                                }
                                if let Some(panel) = &view.panel {
                                    if let Some(control) = render_controls(ui, panel, |control| {
                                        self.last_reply.as_ref().and_then(|(view_id, control_id, value)| {
                                            (view_id == &id && control_id == control).then_some(value.as_str())
                                        })
                                    }) {
                                        action = Some(Operation::Invoke { token, control: control.clone() });
                                        reply = Some((id.clone(), control));
                                    }
                                }
                            }
                        }
                        if ds::button(ui, ButtonKind::Destructive, "Remove view", true).clicked() {
                            self.view_change = Some(ViewChange::new(view, ViewChangeKind::Remove));
                        }
                        if let Some(change) = self.view_change.as_ref().filter(|change| change.matches(view)) {
                            let description = match change.kind {
                                ViewChangeKind::Remove => "Remove this view and its local saved state?",
                                ViewChangeKind::Reset => "Discard incompatible local view state?",
                            };
                            ds::status(ui, StatusKind::Warning, description);
                            ui.horizontal_wrapped(|ui| {
                                if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                                    self.view_change = None;
                                }
                                if ds::button(ui, ButtonKind::Destructive, "Confirm", true).clicked() {
                                    action = self.view_change.take().and_then(|change| change.operation(view));
                                    reply = None;
                                }
                            });
                        }
                    });
                });
            }
        });
        if let Some(operation) = action {
            self.submit(operation, reply);
        }
    }
}

pub(crate) struct PluginUi {
    open: bool,
    project: Option<Project>,
    generation: u64,
    config: Config,
    rows: Vec<Row>,
    inventory: Vec<InventoryRow>,
    query: String,
    selected: Option<String>,
    scanned: bool,
    consent: bool,
    trace_values: SharedValues,
    job: Option<ScanJob>,
    location_pickers: [crate::file_picker::FilePicker; 3],
    maintenance: maintenance::Maintenance,
    active: BTreeMap<String, ActivePanel>,
    capture: Option<ServiceLink>,
    message: Option<String>,
    provider_messages: BTreeMap<String, String>,
}

impl PluginUi {
    pub(crate) fn new() -> Self {
        let config = crate::workspace_layout::state_dir()
            .map(|dir| Config {
                root: dir.join("plugins").display().to_string(),
                trust: dir.join("plugin-trust.json").display().to_string(),
                stage: dir.join("plugin-stage").display().to_string(),
            })
            .unwrap_or_default();
        Self {
            open: false,
            project: None,
            generation: 0,
            config,
            rows: Vec::new(),
            inventory: Vec::new(),
            query: String::new(),
            selected: None,
            scanned: false,
            consent: false,
            trace_values: SharedValues::default(),
            job: None,
            location_pickers: Default::default(),
            maintenance: maintenance::Maintenance::default(),
            active: BTreeMap::new(),
            capture: None,
            message: None,
            provider_messages: BTreeMap::new(),
        }
    }

    pub(crate) fn set_project(&mut self, project: Option<&LoadedProject>) {
        self.retire_session();
        self.maintenance.cancel_confirmation();
        // A running capture belongs to the project that started it, not to
        // a newly loaded project. Only a new capture can supply a new binding.
        self.capture = None;
        self.generation = self
            .generation
            .checked_add(1)
            .expect("project generation exhausted");
        self.project = project.map(Project::from);
        self.rows.clear();
        self.inventory.clear();
        self.selected = None;
        self.scanned = false;
        self.consent = false;
        self.message = None;
    }
    fn retire_session(&mut self) {
        self.active.clear();
        self.trace_values.borrow_mut().close_all();
        self.provider_messages.clear();
        self.consent = false;
    }

    /// Called by the application on capture start and final stop.
    /// No plugin is implicitly reactivated across a capture boundary.
    pub(crate) fn set_capture(&mut self, capture: Option<ServiceLink>) {
        self.retire_session();
        self.maintenance.cancel_confirmation();
        self.capture = capture;
    }

    pub(crate) fn open(&mut self) {
        self.open = true;
    }

    /// Snapshot of the configured plugin storage for project creation.
    pub(crate) fn folder_registrations(&self) -> FolderRegistrations {
        FolderRegistrations(Some(self.config.clone()))
    }

    pub(crate) fn confirmation_open(&self) -> bool {
        self.maintenance.confirmation_open()
    }

    fn start_scan(&mut self) {
        let Some(project) = self.project.clone() else {
            return;
        };
        if self.job.is_some() || !self.active.is_empty() || self.maintenance.busy() {
            return;
        }
        let config = self.config.clone();
        let worker_config = config.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        match thread::Builder::new()
            .name("canexus-plugin-catalog".into())
            .spawn(move || {
                let _ = sender.send(scan(&project, &worker_config));
            }) {
            Ok(_) => {
                self.job = Some(ScanJob {
                    generation: self.generation,
                    config,
                    receiver,
                });
                self.rows.clear();
                self.inventory.clear();
                self.selected = None;
                self.scanned = false;
                self.consent = false;
                self.message = None;
            }
            Err(error) => self.message = Some(error.to_string()),
        }
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context) {
        self.maintenance.poll(ctx);
        if let Some(job) = &self.job {
            let result = match job.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("Catalog worker stopped".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                let current = job.generation == self.generation && job.config == self.config;
                self.job = None;
                if current {
                    match result {
                        Ok(result) => {
                            self.rows = result.rows;
                            self.inventory = result.inventory;
                            self.scanned = true;
                        }
                        Err(error) => self.message = Some(error),
                    }
                }
            }
        }
        let capture = self.capture.as_ref();
        let messages = &mut self.provider_messages;
        let values = &self.trace_values;
        self.active.retain(|id, panel| {
            let alive = panel.poll(id, capture, values);
            if !alive {
                values.borrow_mut().close(id);
                if let Some(message) = panel.message.take() {
                    messages.insert(id.clone(), message);
                }
            }
            alive
        });
        if self.job.is_some() || self.active.values().any(ActivePanel::busy) {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
    }

    fn activate(&mut self, pin: Pin) {
        if !self.consent
            || self.active.contains_key(pin.id())
            || !self.scanned
            || self.maintenance.busy()
        {
            return;
        }
        let Some(project) = self.project.clone() else {
            return;
        };
        if project.invalid
            || !self
                .rows
                .iter()
                .any(|row| row.activatable && row.pin.as_ref() == Some(&pin))
        {
            return;
        }
        let live = if let Some(capture) = &self.capture {
            let Some(live) = capture.live().filter(LiveService::is_alive) else {
                self.message = Some("Capture service not ready; retry activation".into());
                return;
            };
            Some(live)
        } else {
            None
        };
        let binding = live.clone().map(|access| ServiceBinding {
            project: access.project,
            access: Box::new(access),
        });
        let config = self.config.clone();
        let id = pin.id().to_owned();
        // SAFETY: explicit local-owner consent is tied to the exact approved
        // pin; preparation rechecks identity and external protected staging.
        // Native code and its dependencies are trusted, not sandboxed.
        match unsafe { Session::start_bound(move || prepare(project, config, pin), None, binding) }
        {
            Ok(session) => {
                self.active
                    .insert(id.clone(), ActivePanel::new(session, live));
                self.trace_values.borrow_mut().open(&id);
                self.provider_messages.remove(&id);
                self.message = None;
            }
            Err(error) => {
                self.provider_messages.insert(id, format!("{error:?}"));
            }
        }
        self.consent = false;
    }

    /// Only verified descriptors from independently activated providers.
    pub(crate) fn widget_types(&self) -> Vec<NativeWidgetType> {
        self.active
            .values()
            .flat_map(ActivePanel::widget_types)
            .collect()
    }

    /// Validated Trace View descriptors of explicitly activated providers
    /// (REQ-TRACE-067). An invalid descriptor contributes nothing.
    pub(crate) fn trace_catalogs(&self) -> Vec<&trace_view::Catalog> {
        self.active
            .values()
            .filter_map(|panel| panel.snapshot.as_ref()?.trace_views.as_ref().ok()?.as_ref())
            .collect()
    }

    /// Computed plugin column values for drawing.
    pub(crate) fn trace_values(&self) -> SharedValues {
        SharedValues::clone(&self.trace_values)
    }

    /// Ask the providers for outstanding values of displayed frames. Returns
    /// whether the caller should look again soon.
    pub(crate) fn request_rows(&mut self, wanted: &[RowRequest]) -> bool {
        let mut outstanding = false;
        for (id, panel) in &mut self.active {
            let own: Vec<_> = wanted
                .iter()
                .filter(|request| &request.plugin == id)
                .collect();
            outstanding |= panel.request_rows(&own);
        }
        outstanding
    }

    /// Lets the active plugins with a Trace observer read the frames of `log`.
    /// Returns whether the caller should look again soon.
    pub(crate) fn observe(&mut self, log: &Externals) -> bool {
        let mut outstanding = false;
        for panel in self.active.values_mut() {
            outstanding |= panel.observe(log);
        }
        outstanding
    }

    /// Explicit user request for a checked Trace View context action. The
    /// reply is reported through [`Self::trace_action_reply`].
    pub(crate) fn invoke_trace_action(&mut self, plugin: &str, view: &str, action: &str) -> bool {
        let Some(panel) = self.active.get_mut(plugin).filter(|panel| !panel.busy()) else {
            return false;
        };
        panel.last_reply = None;
        panel.submit(
            Operation::TraceAction {
                view: view.to_owned(),
                action: action.to_owned(),
            },
            Some((format!("trace:{view}"), action.to_owned())),
        );
        true
    }

    /// Latest reply of a Trace View action, or the provider's last error.
    pub(crate) fn trace_action_reply(&self, plugin: &str, view: &str) -> Option<String> {
        let panel = self.active.get(plugin).filter(|panel| !panel.busy())?;
        if let Some((origin, action, text)) = &panel.last_reply {
            if origin.strip_prefix("trace:") == Some(view) {
                return Some(format!("{action}: {text}"));
            }
        }
        panel.message.clone()
    }

    pub(crate) fn prune_docked(&mut self, model: &WorkspaceDefinition) {
        for panel in self.active.values_mut() {
            panel.prune_docked(model);
        }
    }

    pub(crate) fn render_docked(
        &mut self,
        ui: &mut egui::Ui,
        widget: &str,
        binding: &NativeWidget,
    ) {
        if let Some(panel) = self.active.get_mut(&binding.plugin) {
            ui.push_id(widget, |ui| panel.render_docked(ui, widget, binding));
        } else {
            ds::status(ui, StatusKind::Warning, "Provider not active");
            ui.label(format!("Provider: {}", binding.plugin));
            ui.label(format!(
                "Panel: {} · Schema {}",
                binding.panel, binding.state_version
            ));
            ui.label("The saved widget remains in the project.");
            if let Some(message) = self.provider_messages.get(&binding.plugin) {
                ds::status(ui, StatusKind::Error, message);
            }
            if ds::button(ui, ButtonKind::Secondary, "Open Plugin Manager", true).clicked() {
                self.selected = Some(binding.plugin.clone());
                self.consent = false;
                self.open();
            }
        }
    }

    pub(crate) fn window(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let mut open = self.open;
        egui::Window::new("Plugin Manager")
            .open(&mut open)
            .default_width(780.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.render(ui));
            });
        self.open = open;
        if !open {
            self.maintenance.cancel_confirmation();
            for panel in self.active.values_mut() {
                panel.view_change = None;
            }
        }
        let allowed = self.maintenance_allowed();
        if let Some(action) = self.maintenance.confirm(ctx, allowed) {
            if let Some(project) = self.project.clone() {
                if self.maintenance.start(project, self.config.clone(), action) {
                    self.rows.clear();
                    self.inventory.clear();
                    self.selected = None;
                    self.scanned = false;
                    self.consent = false;
                }
            }
        }
        if self.job.is_some() || self.active.values().any(ActivePanel::busy) {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
    }

    fn maintenance_allowed(&self) -> bool {
        self.project.is_some()
            && self.scanned
            && self.job.is_none()
            && self.capture.is_none()
            && self.active.is_empty()
            && !self.maintenance.busy()
    }

    fn render_inventory(&mut self, ui: &mut egui::Ui, query: &str) {
        let allowed = self.maintenance_allowed();
        self.maintenance.controls(ui, &self.config, allowed);
        ui.collapsing("Installed external packages", |ui| {
            ui.label("Source: selected local package root. No online catalog is configured.");
            if !self.scanned {
                ds::empty_state(ui, "Scan to inspect the local package inventory.");
                return;
            }
            if self.inventory.is_empty() {
                ds::empty_state(ui, "No local package entries discovered.");
            }
            let mut entries = self.inventory.iter().filter(|entry| entry.matches(query)).peekable();
            if !self.inventory.is_empty() && entries.peek().is_none() {
                ds::empty_state(ui, "No installed packages match the search.");
            }
            for entry in entries {
                ui.push_id(&entry.path, |ui| {
                    let title = entry.manifest.as_ref().map_or_else(
                        || entry.id.clone(),
                        |manifest| {
                            let [a, b, c] = manifest.version();
                            format!("{} · {a}.{b}.{c}", entry.id)
                        },
                    );
                    ui.collapsing(title, |ui| {
                        ui.label(entry.path.display().to_string());
                        ui.label(&entry.status);
                        ui.label(if entry.declared {
                            "Declared by the current project"
                        } else {
                            "Not declared by the current project"
                        });
                        if let Some(manifest) = &entry.manifest {
                            ui.label(format!(
                                "Role: {:?} · Host contract: {}",
                                manifest.kind(),
                                manifest.host_contract()
                            ));
                            ui.label(format!("Capabilities: {:?}", manifest.capabilities()));
                            for dependency in manifest.dependencies() {
                                ui.label(format!("Dependency: {:?}", dependency.requirement()));
                            }
                            if !manifest.project_folders().is_empty() {
                                ui.label(format!(
                                    "Folders in new projects: {}",
                                    manifest.project_folders().join(", ")
                                ));
                            }
                        }
                        if let Some(digest) = entry.digest {
                            ui.label(format!("Manifest SHA-256: {digest}"));
                        }
                        if let (Some(manifest), Some(digest)) = (&entry.manifest, entry.digest) {
                            self.maintenance.package_actions(ui, manifest, digest, allowed);
                        }
                        match entry.approved {
                            Some(true) => {
                                ds::status(ui, StatusKind::Success, "Exact metadata pin approved");
                            }
                            Some(false) => {
                                ds::status(ui, StatusKind::Warning, "Not approved");
                            }
                            None => {
                                ds::status(ui, StatusKind::Neutral, "Approval not resolved");
                            }
                        }
                    });
                });
            }
            ui.small("Metadata is not a native ABI or integrity proof. Package changes do not approve or activate code.");
        });
    }

    fn render(&mut self, ui: &mut egui::Ui) {
        ui.heading("Built-in protocol plugins");
        ds::table(ui, "builtin-protocols", true, |ui| {
            ds::table_header(ui, "Provider");
            ds::table_header(ui, "Version");
            ds::table_header(ui, "Origin");
            ui.end_row();
            for manifest in BUILTINS {
                let [a, b, c] = manifest.version;
                ui.label(manifest.id);
                ui.label(format!("{a}.{b}.{c}"));
                ds::status(ui, StatusKind::Neutral, "Built-in");
                ui.end_row();
            }
        });
        ui.separator();
        let Some(project) = &self.project else {
            ds::empty_state(
                ui,
                "Open a CANexus project before resolving plugin dependencies.",
            );
            return;
        };
        ui.label(format!("Project: {}", project.file.display()));
        if project.invalid {
            ds::status(
                ui,
                StatusKind::Error,
                "Invalid plugin declarations; activation blocked.",
            );
        }
        if project.requirements.is_empty() {
            ds::empty_state(ui, "No plugin dependencies declared in canexus.toml.");
        }
        let active = !self.active.is_empty() || self.maintenance.busy();
        let before = self.config.clone();
        ui.collapsing("Local plugin locations", |ui| {
            ui.add_enabled_ui(!active && self.job.is_none(), |ui| {
                for (picker, (label, text, dialog)) in self.location_pickers.iter_mut().zip([
                    (
                        "Installed package root",
                        &mut self.config.root,
                        craft_dialogs::FileDialog::folder as fn() -> craft_dialogs::FileDialog,
                    ),
                    (
                        "Local approval file",
                        &mut self.config.trust,
                        craft_dialogs::FileDialog::open,
                    ),
                    (
                        "Private local stage/state directory",
                        &mut self.config.stage,
                        craft_dialogs::FileDialog::folder,
                    ),
                ]) {
                    let invalid = text.len() > MAX_PATH || !Path::new(text).is_absolute();
                    ds::text_field(
                        ui,
                        label,
                        egui::TextEdit::singleline(text)
                            .char_limit(MAX_PATH)
                            .desired_width(520.0),
                        invalid,
                    );
                    picker.browse(ui, text, label, dialog);
                }
            });
        });
        if before != self.config {
            self.maintenance.cancel_confirmation();
            self.scanned = false;
            self.rows.clear();
            self.inventory.clear();
            self.selected = None;
            self.consent = false;
        }
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            if ds::button(
                ui,
                ButtonKind::Primary,
                "Scan plugin requirements",
                !active && self.job.is_none(),
            )
            .clicked()
            {
                self.start_scan();
            }
            if self.job.is_some() {
                ui.spinner();
                ds::status(ui, StatusKind::Info, "Scanning");
            } else if self.scanned {
                ui.label(format!(
                    "{} declarations · {} local entries",
                    self.rows.len(),
                    self.inventory.len()
                ));
            }
        });
        if let Some(message) = &self.message {
            ds::status(ui, StatusKind::Error, message);
        }
        ui.label("Native plugins execute inside CANexus. Only load independently trusted code and dependencies. No transmit permission or capture subscription is available here. A plugin that declares receive_capture can read the frames shown in Traces that use its view and, as a Trace observer, all frames of the measurement or replay.");
        ds::search_field(
            ui,
            "plugin-search",
            "Find plugin",
            &mut self.query,
            "Provider ID or metadata status",
        );
        let query = self.query.trim().to_ascii_lowercase();
        self.render_inventory(ui, &query);
        ui.heading("Project requirements");
        let mut selected = self.selected.clone();
        let mut matches = self
            .rows
            .iter()
            .filter(|row| row.matches(&query))
            .peekable();
        let no_matches = !query.is_empty() && matches.peek().is_none();
        ds::table(ui, "project-plugin-list", true, |ui| {
            ds::table_header(ui, "Provider ID");
            ds::table_header(ui, "Metadata");
            ds::table_header(ui, "Runtime");
            ui.end_row();
            for row in matches {
                if ui
                    .selectable_label(selected.as_ref() == Some(&row.id), &row.id)
                    .clicked()
                {
                    selected = Some(row.id.clone());
                }
                ui.label(&row.status);
                if let Some(panel) = self.active.get(&row.id) {
                    if panel.busy() {
                        ds::status(ui, StatusKind::Info, "Busy");
                    } else if panel.snapshot.is_some() {
                        ds::status(ui, StatusKind::Success, "Active");
                    } else {
                        ds::status(ui, StatusKind::Info, "Starting");
                    }
                } else if self.provider_messages.contains_key(&row.id) {
                    ds::status(ui, StatusKind::Error, "Failed / retired");
                } else {
                    ds::status(ui, StatusKind::Neutral, "Inactive");
                }
                ui.end_row();
            }
        });
        if no_matches {
            ds::empty_state(ui, "No project requirements match the search.");
        }
        if selected != self.selected {
            self.selected = selected;
            self.consent = false;
        }
        let mut activation = None;
        if let Some(row) = self
            .rows
            .iter()
            .find(|row| self.selected.as_ref() == Some(&row.id) && row.matches(&query))
        {
            ui.separator();
            ui.heading(&row.id);
            ui.label(&row.status);
            if let Some(message) = self.provider_messages.get(&row.id) {
                ds::status(ui, StatusKind::Error, message);
            }
            if let Some(manifest) = &row.manifest {
                ds::property_grid(ui, "plugin-metadata", |ui| {
                    ui.label("Kind");
                    ui.label(format!("{:?}", manifest.kind()));
                    ui.end_row();
                    ui.label("Host contract");
                    ui.label(manifest.host_contract().to_string());
                    ui.end_row();
                    ui.label("Native ABI");
                    ui.label("Checked at explicit activation, not by metadata scan");
                    ui.end_row();
                    ui.label("Requested capabilities");
                    ui.label(format!("{:?}", manifest.capabilities()));
                    ui.end_row();
                    ui.label("Local metadata approval");
                    if row.approved {
                        ds::status(ui, StatusKind::Success, "Exact pin approved at scan");
                    } else {
                        ds::status(ui, StatusKind::Warning, "Not approved");
                    }
                    ui.end_row();
                });
                if let Some(pin) = &row.pin {
                    ui.label(format!("Manifest SHA-256: {}", pin.manifest_sha256()));
                    ui.strong("Dependencies");
                    if row.dependency_diagnostics.is_empty() {
                        ui.label("None declared");
                    } else {
                        for diagnostic in &row.dependency_diagnostics {
                            ui.label(diagnostic);
                        }
                        ds::status(
                            ui,
                            StatusKind::Warning,
                            "Dependency activation is not supported by this panel runtime.",
                        );
                    }
                    let eligible = row.activatable && !self.active.contains_key(&row.id);
                    ui.add_enabled_ui(eligible, |ui| {
                        ds::checkbox(
                            ui,
                            &mut self.consent,
                            "I trust this exact native binary, its dependencies and ABI, and control the protected local stage directory.",
                        );
                    });
                    if ds::button(
                        ui,
                        ButtonKind::Primary,
                        "Activate",
                        eligible && self.consent,
                    )
                    .clicked()
                    {
                        activation = Some(pin.clone());
                    }
                }
            }
        } else {
            self.consent = false;
            if self.scanned {
                ds::empty_state(
                    ui,
                    "Select a matching declared plugin to inspect its metadata.",
                );
            }
        }
        if let Some(pin) = activation {
            self.activate(pin);
        }
        for (id, panel) in &mut self.active {
            ui.push_id(id, |ui| {
                ui.heading(id);
                panel.render_manager(ui);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_view_confirmation_requires_the_current_schema_and_view() {
        use canexus_core::plugin_host::panel::{Error, Placement, SavedPanel};

        let mut view = panel_session::View {
            saved: SavedPanel::new("view-1", "example.echo", "panel", 1, Placement::Docked)
                .unwrap(),
            status: Status::Placeholder(Some(Error::IncompatibleState {
                saved: 1,
                current: 2,
            })),
            panel: None,
        };
        let reset = ViewChange::new(&view, ViewChangeKind::Reset);
        assert!(reset.matches(&view));
        view.status = Status::Hidden;
        assert!(reset.operation(&view).is_none());
        let remove = ViewChange::new(&view, ViewChangeKind::Remove);
        view.saved =
            SavedPanel::new("view-1", "example.echo", "panel", 2, Placement::Docked).unwrap();
        assert!(remove.operation(&view).is_none());
        let remove = ViewChange::new(&view, ViewChangeKind::Remove);
        assert!(matches!(
            remove.operation(&view),
            Some(Operation::Remove { view }) if view == "view-1"
        ));
    }

    #[test]
    fn plugin_filter_matches_identity_and_diagnostics_without_activation() {
        let row = Row {
            id: "example.echo".into(),
            status: "Native(Missing)".into(),
            pin: None,
            activatable: false,
            manifest: None,
            approved: false,
            dependency_diagnostics: Vec::new(),
        };
        assert!(row.matches("echo"));
        assert!(row.matches("missing"));
        assert!(row.matches(""));
        assert!(!row.matches("approved"));
        assert!(!row.activatable);
    }

    #[test]
    fn inventory_reports_invalid_undeclared_package_without_loading() {
        let base = tempfile::tempdir().unwrap();
        let checkout = base.path().join("ecu");
        let root = base.path().join("plugins");
        let stage = base.path().join("stage");
        for directory in [&checkout, &root, &stage] {
            std::fs::create_dir(directory).unwrap();
        }
        let file = checkout.join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        let trust = base.path().join("trust.json");
        std::fs::write(&trust, Store::default().encode().unwrap()).unwrap();
        let bad = root.join("example.invalid");
        std::fs::create_dir(&bad).unwrap();
        std::fs::write(bad.join(plugin_package::MANIFEST_FILE), b"invalid json").unwrap();
        let project = Project::from(&canexus_project::load(&file).unwrap());
        let config = Config {
            root: root.display().to_string(),
            trust: trust.display().to_string(),
            stage: stage.display().to_string(),
        };
        let result = scan(&project, &config).unwrap();
        assert!(result.rows.is_empty());
        assert_eq!(result.inventory.len(), 1);
        let entry = &result.inventory[0];
        assert!(!entry.declared);
        assert!(entry.manifest.is_none());
        assert_eq!(entry.approved, None);
        assert!(entry.status.contains("Invalid package"));
    }

    #[test]
    fn passive_manager_and_missing_widget_render_do_not_activate_providers() {
        use canexus_studio::design_system::{self, Density};

        let ctx = egui::Context::default();
        design_system::configure_theme(&ctx);
        let mut manager = PluginUi::new();
        manager.project = Some(Project {
            file: PathBuf::from("canexus.toml"),
            requirements: PluginRequirements::default(),
            invalid: false,
        });
        let binding = NativeWidget {
            plugin: "example.missing".into(),
            panel: "panel".into(),
            state_version: 1,
        };
        for theme in [
            egui::ThemePreference::System,
            egui::ThemePreference::Light,
            egui::ThemePreference::Dark,
        ] {
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                design_system::configure_density(&ctx, density);
                for scale in [1.0, 1.5, 2.0] {
                    ctx.set_pixels_per_point(scale);
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        manager.render(ui);
                        manager.render_docked(ui, "missing-widget", &binding);
                    });
                    output.textures_delta.clear();
                    assert!(manager.job.is_none());
                    assert!(manager.active.is_empty());
                    assert!(!manager.consent);
                }
            }
        }
    }

    #[test]
    fn new_projects_get_folders_of_builtin_and_approved_plugins_only() {
        let base = tempfile::tempdir().unwrap();
        let checkout = base.path().join("ecu");
        let root = base.path().join("plugins");
        std::fs::create_dir(&checkout).unwrap();
        let trust = base.path().join("trust.json");
        let registrations = FolderRegistrations(Some(Config {
            root: root.display().to_string(),
            trust: trust.display().to_string(),
            stage: String::new(),
        }));
        let builtin = BTreeSet::from(["eds".to_owned()]);
        // No plugin storage yet is the normal first start, not an error.
        assert_eq!(registrations.collect(&checkout), (builtin.clone(), None));

        let target = Target::current().unwrap();
        let mut store = Store::default();
        for (id, folder, approve) in [
            ("example.approved", "flash", true),
            ("example.other", "unapproved", false),
        ] {
            let package = root.join(id);
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join(target.filename()), b"never loaded").unwrap();
            let manifest = serde_json::json!({
                "schema_version": plugin_package::SCHEMA_VERSION,
                "id": id,
                "version": [1, 0, 0],
                "host_contract": canexus_core::plugin_host::CONTRACT_VERSION,
                "kind": "panel",
                "capabilities": {
                    "discover_capture": false,
                    "read_capture_health": false,
                    "receive_capture": false
                },
                "actions": [],
                "project_folders": [folder],
                "artifacts": [{
                    "target": target,
                    "size": 12,
                    "sha256": Sha256Digest::of(b"never loaded").to_string()
                }]
            });
            std::fs::write(
                package.join(plugin_package::MANIFEST_FILE),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            if approve {
                let package = plugin_package::inspect_package(&package).unwrap();
                store
                    .approve(Pin::candidate(&package, target).unwrap())
                    .unwrap();
            }
        }
        std::fs::write(&trust, store.encode().unwrap()).unwrap();
        let expected = BTreeSet::from(["eds".to_owned(), "flash".to_owned()]);
        assert_eq!(registrations.collect(&checkout), (expected, None));

        std::fs::write(&trust, b"damaged").unwrap();
        let (folders, error) = registrations.collect(&checkout);
        assert_eq!(folders, builtin);
        assert!(error.is_some());
    }

    #[test]
    fn owner_storage_is_checkout_independent_and_not_project_controlled() {
        let base = tempfile::tempdir().unwrap();
        let checkout = base.path().join("ecu");
        let root = base.path().join("plugins");
        let stage = base.path().join("stage");
        for directory in [&checkout, &root, &stage] {
            std::fs::create_dir(directory).unwrap();
        }
        let file = checkout.join("canexus.toml");
        std::fs::write(
            &file,
            "schema_version = 1\n[project]\nname = 'ECU'\n[plugins.panel]\nminimum=[1,0,0]\n",
        )
        .unwrap();
        let trust = base.path().join("trust.json");
        std::fs::write(&trust, Store::default().encode().unwrap()).unwrap();
        let project = Project::from(&canexus_project::load(&file).unwrap());
        let config = Config {
            root: root.display().to_string(),
            trust: trust.display().to_string(),
            stage: stage.display().to_string(),
        };
        let resolved = paths(&project, &config).unwrap();
        let rows = scan(&project, &config).unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].activatable);
        assert!(rows[0].status.contains("Missing"));
        assert_ne!(
            workspace_file(&resolved, "panel"),
            workspace_file(&resolved, "other")
        );
        let mut bad = config.clone();
        bad.stage = checkout.display().to_string();
        assert!(paths(&project, &bad).is_err());
        bad = config;
        bad.root = base.path().display().to_string();
        assert!(paths(&project, &bad).is_err());
        assert_eq!(std::fs::read_dir(checkout).unwrap().count(), 1);
    }

    #[test]
    fn desktop_manager_activates_independent_native_panel_and_fences_project_switch() {
        use canexus_core::plugin_host::CONTRACT_VERSION;
        use std::{fs, process::Command, time::Instant};

        fn wait(manager: &mut PluginUi, ctx: &egui::Context) {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                manager.poll(ctx);
                if manager.job.is_none() && !manager.active.values().any(ActivePanel::busy) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "plugin controller did not respond"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }

        let base = tempfile::tempdir().unwrap();
        let checkout = base.path().join("ecu");
        let root = base.path().join("plugins");
        let stage = base.path().join("stage");
        fs::create_dir(&checkout).unwrap();
        fs::create_dir(&root).unwrap();
        fs::create_dir(&stage).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let file = checkout.join("canexus.toml");
        fs::write(
            &file,
            "schema_version = 1\n[project]\nname = 'ECU'\n[plugins.\"example.echo\"]\nminimum=[1,0,0]\nmaximum_exclusive=[2,0,0]\n[plugins.\"example.other\"]\nminimum=[1,0,0]\nmaximum_exclusive=[2,0,0]\n",
        )
        .unwrap();
        let loaded = canexus_project::load(&file).unwrap();
        let target = Target::current().unwrap();
        let target_name = match target {
            Target::LinuxX86_64 => "linux-x86_64",
            Target::LinuxAarch64 => "linux-aarch64",
            Target::WindowsX86_64 => "windows-x86_64",
            Target::WindowsAarch64 => "windows-aarch64",
        };
        let package = root.join("example.echo");
        fs::create_dir(&package).unwrap();
        let build = base.path().join("build");
        fs::create_dir(&build).unwrap();
        let library = build.join(target.filename());
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/canexus-plugin-native/tests/fixtures/panel.rs");
        let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--crate-type=cdylib", "--edition=2021", "-C", "panic=abort"])
            .arg(&source)
            .arg("-o")
            .arg(&library)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::copy(&library, package.join(target.filename())).unwrap();
        let bytes = fs::read(&library).unwrap();
        let manifest = serde_json::json!({
            "schema_version": 2,
            "id": "example.echo",
            "version": [1, 0, 0],
            "host_contract": CONTRACT_VERSION,
            "kind": "panel",
            "capabilities": {
                "discover_capture": false,
                "read_capture_health": false,
                "receive_capture": false
            },
            "actions": [
                {"id": "panel.describe", "title": "Panel description", "max_request_bytes": 0, "max_reply_bytes": 4096},
                {"id": "trace_view.describe", "title": "Trace views", "max_request_bytes": 0, "max_reply_bytes": 4096},
                {"id": "add", "title": "Add", "max_request_bytes": 1, "max_reply_bytes": 1},
                {"id": "read", "title": "Read", "max_request_bytes": 0, "max_reply_bytes": 16}
            ],
            "artifacts": [{
                "target": target_name,
                "size": bytes.len(),
                "sha256": Sha256Digest::of(&bytes).to_string()
            }]
        });
        fs::write(
            package.join(plugin_package::MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let pin =
            Pin::candidate(&plugin_package::inspect_package(&package).unwrap(), target).unwrap();
        let other_package = root.join("example.other");
        fs::create_dir(&other_package).unwrap();
        let other_source = build.join("other.rs");
        fs::write(
            &other_source,
            fs::read_to_string(&source)
                .unwrap()
                .replace("example.echo", "example.other"),
        )
        .unwrap();
        let other_build = build.join("other");
        fs::create_dir(&other_build).unwrap();
        let other_library = other_build.join(target.filename());
        let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--crate-type=cdylib", "--edition=2021", "-C", "panic=abort"])
            .arg(&other_source)
            .arg("-o")
            .arg(&other_library)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::copy(&other_library, other_package.join(target.filename())).unwrap();
        let other_bytes = fs::read(&other_library).unwrap();
        let mut other_manifest = manifest.clone();
        other_manifest["id"] = serde_json::json!("example.other");
        other_manifest["artifacts"][0]["size"] = serde_json::json!(other_bytes.len());
        other_manifest["artifacts"][0]["sha256"] =
            serde_json::json!(Sha256Digest::of(&other_bytes).to_string());
        fs::write(
            other_package.join(plugin_package::MANIFEST_FILE),
            serde_json::to_vec(&other_manifest).unwrap(),
        )
        .unwrap();
        let other_pin = Pin::candidate(
            &plugin_package::inspect_package(&other_package).unwrap(),
            target,
        )
        .unwrap();
        let mut store = Store::default();
        store.approve(pin.clone()).unwrap();
        store.approve(other_pin.clone()).unwrap();
        let trust = base.path().join("trust.json");
        fs::write(&trust, store.encode().unwrap()).unwrap();
        let ctx = egui::Context::default();
        let mut manager = PluginUi::new();
        manager.set_project(Some(&loaded));
        manager.config = Config {
            root: root.display().to_string(),
            trust: trust.display().to_string(),
            stage: stage.display().to_string(),
        };
        manager.start_scan();
        wait(&mut manager, &ctx);
        assert_eq!(manager.rows.len(), 2);
        assert!(manager.rows.iter().all(|row| row.activatable));
        manager.activate(pin.clone());
        assert!(
            manager.active.is_empty(),
            "activation needs explicit consent"
        );
        manager.consent = true;
        manager.activate(pin.clone());
        wait(&mut manager, &ctx);
        assert!(
            manager.active.contains_key("example.echo"),
            "{:?}",
            manager.message
        );
        manager.active.get_mut("example.echo").unwrap().submit(
            Operation::Create {
                view: "view-1".into(),
                panel: "counter".into(),
            },
            None,
        );
        wait(&mut manager, &ctx);
        let Status::Bound(token) = manager.active["example.echo"]
            .snapshot
            .as_ref()
            .unwrap()
            .views[0]
            .status
        else {
            panic!("panel was not bound");
        };
        manager.active.get_mut("example.echo").unwrap().submit(
            Operation::Invoke {
                token,
                control: "increment".into(),
            },
            Some(("view-1".into(), "increment".into())),
        );
        wait(&mut manager, &ctx);
        assert_eq!(
            manager.active["example.echo"]
                .last_reply
                .as_ref()
                .unwrap()
                .2,
            "[03]"
        );
        // The same provider describes a host-rendered Trace View; its checked
        // context action runs through the same worker (REQ-TRACE-067).
        let traces = manager.trace_catalogs();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].views()[0].title, "Counter overview");
        assert!(manager.invoke_trace_action("example.echo", "counter-trace", "counter"));
        assert_eq!(
            manager.trace_action_reply("example.echo", "counter-trace"),
            None
        );
        wait(&mut manager, &ctx);
        assert_eq!(
            manager
                .trace_action_reply("example.echo", "counter-trace")
                .as_deref(),
            Some("counter: 3")
        );
        assert!(!manager.invoke_trace_action("example.absent", "counter-trace", "counter"));

        // Independently built native schema contributes an actual Craft
        // widget type; the worker state is shared, view identities are not.
        let types = manager.widget_types();
        assert_eq!(types.len(), 1);
        assert_eq!(types[0].title, "Native counter");
        let binding = types[0].binding.clone();
        manager.consent = true;
        manager.activate(other_pin);
        wait(&mut manager, &ctx);
        assert_eq!(manager.active.len(), 2);
        assert_eq!(manager.widget_types().len(), 2);
        // Both workers can accept a command before either is polled.
        for provider in ["example.echo", "example.other"] {
            manager.active.get_mut(provider).unwrap().submit(
                Operation::Create {
                    view: "parallel".into(),
                    panel: "counter".into(),
                },
                None,
            );
        }
        assert!(manager.active.values().all(ActivePanel::busy));
        wait(&mut manager, &ctx);
        let token_for_parallel = |manager: &PluginUi, provider: &str| {
            let view = manager.active[provider]
                .snapshot
                .as_ref()
                .unwrap()
                .views
                .iter()
                .find(|view| view.saved.id() == "parallel")
                .unwrap();
            let Status::Bound(token) = view.status else {
                panic!("parallel view was not bound");
            };
            token
        };
        let echo_token = token_for_parallel(&manager, "example.echo");
        let other_token = token_for_parallel(&manager, "example.other");
        assert_ne!(echo_token, other_token);
        // A token from another provider must never execute a command.
        manager.active.get_mut("example.other").unwrap().submit(
            Operation::Invoke {
                token: echo_token,
                control: "increment".into(),
            },
            Some(("parallel".into(), "increment".into())),
        );
        wait(&mut manager, &ctx);
        assert!(manager.active["example.other"].message.is_some());
        manager.active.get_mut("example.other").unwrap().submit(
            Operation::Invoke {
                token: other_token,
                control: "value".into(),
            },
            Some(("parallel".into(), "value".into())),
        );
        wait(&mut manager, &ctx);
        assert_eq!(
            manager.active["example.other"]
                .last_reply
                .as_ref()
                .unwrap()
                .2,
            "0"
        );
        assert!(manager.active["example.echo"].last_reply.is_none());
        for provider in ["example.echo", "example.other"] {
            manager.active.get_mut(provider).unwrap().submit(
                Operation::Remove {
                    view: "parallel".into(),
                },
                None,
            );
        }
        wait(&mut manager, &ctx);
        let first = dock_view_id("widget-a");
        let second = dock_view_id("widget-b");
        for id in [&first, &second] {
            manager.active.get_mut("example.echo").unwrap().submit(
                Operation::Create {
                    view: id.clone(),
                    panel: binding.panel.clone(),
                },
                None,
            );
            wait(&mut manager, &ctx);
        }
        let token_for = |manager: &PluginUi, id: &str| {
            let view = manager.active["example.echo"]
                .snapshot
                .as_ref()
                .unwrap()
                .views
                .iter()
                .find(|view| view.saved.id() == id)
                .unwrap();
            let Status::Bound(token) = view.status else {
                panic!("dock widget was not bound");
            };
            token
        };
        let first_token = token_for(&manager, &first);
        let second_token = token_for(&manager, &second);
        assert_ne!(first_token, second_token);
        manager.active.get_mut("example.echo").unwrap().submit(
            Operation::Invoke {
                token: first_token,
                control: "value".into(),
            },
            Some((first.clone(), "value".into())),
        );
        wait(&mut manager, &ctx);
        assert_eq!(
            manager.active["example.echo"].dock_replies[&first]["value"],
            "3"
        );
        assert!(!manager.active["example.echo"]
            .dock_replies
            .contains_key(&second));
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            manager.render_docked(ui, "widget-a", &binding);
            manager.render_docked(ui, "widget-b", &binding);
        });
        // Headless renderer test: no GPU consumes the font atlas upload.
        output.textures_delta.clear();
        assert_eq!(token_for(&manager, &first), first_token);
        assert_eq!(token_for(&manager, &second), second_token);

        // A widget removal only releases that view; the other view and
        // shared plugin command runtime remain usable.
        let model = WorkspaceDefinition::new(
            "page".into(),
            vec![canexus_project::WorkspacePage {
                id: "page".into(),
                name: "Page".into(),
                floating: false,
                root: Some("root".into()),
                widgets: vec![canexus_project::WidgetInstance {
                    id: "widget-b".into(),
                    kind: NATIVE_WIDGET_KIND.into(),
                    title: "Native counter".into(),
                    configuration_version: 1,
                    configuration: serde_json::to_string(&binding).unwrap(),
                }],
                nodes: vec![canexus_project::DockNode::Tabs {
                    id: "root".into(),
                    widgets: vec!["widget-b".into()],
                    active: 0,
                }],
                floating_groups: Vec::new(),
                minimized: Vec::new(),
                anchors: Vec::new(),
            }],
        )
        .unwrap();
        manager.prune_docked(&model);
        wait(&mut manager, &ctx);
        assert!(!manager.active["example.echo"]
            .dock_replies
            .contains_key(&first));
        assert_eq!(
            manager.active["example.echo"]
                .snapshot
                .as_ref()
                .unwrap()
                .views
                .len(),
            2
        );
        assert_eq!(token_for(&manager, &second), second_token);
        manager
            .active
            .get_mut("example.echo")
            .unwrap()
            .submit(Operation::Save, None);
        wait(&mut manager, &ctx);
        let path = workspace_file(
            &paths(&Project::from(&loaded), &manager.config).unwrap(),
            "example.echo",
        );
        assert!(path.is_file());
        manager
            .active
            .get_mut("example.echo")
            .unwrap()
            .submit(Operation::Shutdown, None);
        wait(&mut manager, &ctx);
        assert!(!manager.active.contains_key("example.echo"));
        assert!(manager.active.contains_key("example.other"));
        assert_eq!(manager.widget_types().len(), 1);
        assert!(manager.message.is_none());
        // Restore the saved local view through a fresh runtime. The portable
        // binding remains unchanged, but the retired token must not revive.
        manager.consent = true;
        manager.activate(pin);
        wait(&mut manager, &ctx);
        assert_eq!(manager.widget_types().len(), 2);
        let restored = token_for(&manager, &second);
        assert_ne!(restored, second_token);
        manager.active.get_mut("example.echo").unwrap().submit(
            Operation::Invoke {
                token: second_token,
                control: "value".into(),
            },
            Some((second.clone(), "value".into())),
        );
        wait(&mut manager, &ctx);
        assert!(manager.active["example.echo"].message.is_none());
        assert!(manager.active["example.echo"]
            .dock_errors
            .contains_key(&second));
        assert!(manager.active["example.other"].dock_errors.is_empty());
        manager.active.get_mut("example.echo").unwrap().submit(
            Operation::Invoke {
                token: restored,
                control: "value".into(),
            },
            Some((second.clone(), "value".into())),
        );
        wait(&mut manager, &ctx);
        assert_eq!(
            manager.active["example.echo"].dock_replies[&second]["value"],
            "0"
        );
        assert!(!manager.active["example.echo"]
            .dock_errors
            .contains_key(&second));
        manager
            .active
            .get_mut("example.echo")
            .unwrap()
            .submit(Operation::Shutdown, None);
        wait(&mut manager, &ctx);
        manager
            .active
            .get_mut("example.other")
            .unwrap()
            .submit(Operation::Shutdown, None);
        wait(&mut manager, &ctx);
        assert!(manager.active.is_empty());
        manager.start_scan();
        // Switch while a scan is in flight. Its old result cannot repopulate
        // the newly opened project's plugin catalog.
        manager.set_project(None);
        wait(&mut manager, &ctx);
        assert!(manager.rows.is_empty() && manager.active.is_empty());
        assert!(manager.inventory.is_empty());
        assert!(manager.widget_types().is_empty());
        assert!(!manager.scanned);
        assert_eq!(fs::read_dir(checkout).unwrap().count(), 1);
    }

    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        plugin_host::CONTRACT_VERSION,
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn until(manager: &mut PluginUi, ctx: &egui::Context, done: impl Fn(&PluginUi) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            manager.poll(ctx);
            if done(manager) {
                return;
            }
            assert!(Instant::now() < deadline, "no response");
            thread::sleep(Duration::from_millis(2));
        }
    }
    fn frame(id: u16, sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                2,
                &[3, 4],
            )
            .unwrap(),
        }
    }

    /// Compiles the native fixture, installs and activates it.
    fn activated(
        fixture: &str,
        actions: serde_json::Value,
    ) -> (tempfile::TempDir, PluginUi, egui::Context) {
        use std::{fs, process::Command};

        let base = tempfile::tempdir().unwrap();
        let [checkout, package, stage, build] =
            ["ecu", "plugins/example.echo", "stage", "build"].map(|name| base.path().join(name));
        for directory in [&checkout, &package, &stage, &build] {
            fs::create_dir_all(directory).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let file = checkout.join("canexus.toml");
        fs::write(
            &file,
            "schema_version = 1\n[project]\nname = 'ECU'\n[plugins.\"example.echo\"]\nminimum=[1,0,0]\n",
        )
        .unwrap();
        let target = Target::current().unwrap();
        let library = build.join(target.filename());
        let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--crate-type=cdylib", "--edition=2021", "-C", "panic=abort"])
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../canexus-plugin-native/tests/fixtures")
                    .join(fixture),
            )
            .arg("-o")
            .arg(&library)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = fs::read(&library).unwrap();
        fs::write(package.join(target.filename()), &bytes).unwrap();
        let manifest = serde_json::json!({
            "schema_version": 2,
            "id": "example.echo",
            "version": [1, 0, 0],
            "host_contract": CONTRACT_VERSION,
            "kind": "panel",
            "capabilities": {
                "discover_capture": false,
                "read_capture_health": false,
                "receive_capture": true
            },
            "actions": actions,
            "artifacts": [{
                "target": match target {
                    Target::LinuxX86_64 => "linux-x86_64",
                    Target::LinuxAarch64 => "linux-aarch64",
                    Target::WindowsX86_64 => "windows-x86_64",
                    Target::WindowsAarch64 => "windows-aarch64",
                },
                "size": bytes.len(),
                "sha256": Sha256Digest::of(&bytes).to_string()
            }]
        });
        fs::write(
            package.join(plugin_package::MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let pin =
            Pin::candidate(&plugin_package::inspect_package(&package).unwrap(), target).unwrap();
        let mut store = Store::default();
        store.approve(pin.clone()).unwrap();
        let trust = base.path().join("trust.json");
        fs::write(&trust, store.encode().unwrap()).unwrap();

        let ctx = egui::Context::default();
        let mut manager = PluginUi::new();
        manager.set_project(Some(&canexus_project::load(&file).unwrap()));
        manager.config = Config {
            root: base.path().join("plugins").display().to_string(),
            trust: trust.display().to_string(),
            stage: stage.display().to_string(),
        };
        manager.start_scan();
        until(&mut manager, &ctx, |manager| manager.job.is_none());
        assert!(manager.rows[0].activatable, "{}", manager.rows[0].status);
        manager.consent = true;
        manager.activate(pin);
        until(&mut manager, &ctx, |manager| {
            !manager.active["example.echo"].busy()
        });
        (base, manager, ctx)
    }

    #[test]
    fn plugin_columns_need_no_extra_consent_and_never_block_user_commands() {
        let (_base, mut manager, ctx) = activated(
            "trace_rows.rs",
            serde_json::json!([
                {"id": "trace_view.describe", "title": "Trace views", "max_request_bytes": 0, "max_reply_bytes": 4096},
                {"id": "trace_view.rows", "title": "Trace values", "max_request_bytes": 8192, "max_reply_bytes": 65536},
                {"id": "about", "title": "About", "max_request_bytes": 0, "max_reply_bytes": 16}
            ]),
        );
        let request = |sequences: &[u64]| {
            vec![RowRequest {
                plugin: "example.echo".into(),
                view: "values".into(),
                rows: sequences
                    .iter()
                    .map(|&sequence| frame(0x100, sequence))
                    .collect(),
            }]
        };
        let view = manager.trace_catalogs()[0].views()[0].clone();
        let values = manager.trace_values();
        assert!(values
            .borrow()
            .cells("example.echo", &view)
            .wanted(&frame(0x100, 1)));
        assert!(values.borrow().problem("example.echo").is_none());
        assert!(manager.request_rows(&request(&[1, 2])));
        // Computing is no user operation; a click meanwhile is kept.
        assert!(!manager.active["example.echo"].busy());
        assert!(manager.invoke_trace_action("example.echo", "values", "about"));
        assert!(manager.active["example.echo"].busy());
        until(&mut manager, &ctx, |manager| {
            !manager.active["example.echo"].busy()
        });
        assert_eq!(
            manager
                .trace_action_reply("example.echo", "values")
                .as_deref(),
            Some("about: Computed")
        );
        // The command discarded the values; ask again.
        let shown = |manager: &PluginUi| {
            let values = manager.trace_values();
            let values = values.borrow();
            let cells = values.cells("example.echo", &view);
            (
                cells.text(0, &frame(0x100, 1)),
                cells.text(1, &frame(0x100, 1)),
            )
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while shown(&manager).0 != "7" {
            manager.request_rows(&request(&[1]));
            manager.poll(&ctx);
            assert!(Instant::now() < deadline, "{:?}", shown(&manager));
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(shown(&manager), ("7".to_owned(), "1.50".to_owned()));
        assert!(manager.active["example.echo"].last_reply.is_some());
        manager
            .active
            .get_mut("example.echo")
            .unwrap()
            .submit(Operation::Shutdown, None);
        until(&mut manager, &ctx, |manager| manager.active.is_empty());
        assert!(!manager
            .trace_values()
            .borrow()
            .cells("example.echo", &view)
            .wanted(&frame(0x100, 9)));
    }

    #[test]
    fn a_plugin_observer_reads_the_stream_and_never_blocks_user_commands() {
        use crate::{
            j1939_transport::TransferCollector, trace_format::ViewContext, trace_style::RowKind,
        };
        use canexus_core::observer::{Role, Status};

        let (_base, mut manager, ctx) = activated(
            "trace_observer.rs",
            serde_json::json!([
                {"id": "trace_observer.describe", "title": "Trace observer", "max_request_bytes": 0, "max_reply_bytes": 4096},
                {"id": "trace_observer.observe", "title": "Trace frames", "max_request_bytes": 8192, "max_reply_bytes": 65536},
                {"id": "about", "title": "About", "max_request_bytes": 0, "max_reply_bytes": 16}
            ]),
        );
        assert!(manager.trace_catalogs().is_empty());
        let mut stream = TransferCollector::default();
        let transfers = stream.log().clone();
        let settle = |manager: &mut PluginUi| {
            let deadline = Instant::now() + Duration::from_secs(15);
            while manager.observe(&transfers.external) {
                assert!(!manager.active["example.echo"].busy());
                manager.poll(&ctx);
                assert!(Instant::now() < deadline, "no answer");
                thread::sleep(Duration::from_millis(1));
            }
        };
        let kind = |event: &Observed<CanFrame>| {
            ViewContext {
                transfers: Some(&transfers),
                ..ViewContext::default()
            }
            .row_kind(event)
        };
        let echo = |status| RowKind::Observed(Role::Response, status);

        // The question and its answer are further apart than one native call.
        let mut events = vec![frame(0x100, 0)];
        events.extend((1..200).map(|at| frame(0x200, at)));
        events.extend([frame(0x101, 200), frame(0x101, 201)]);
        stream.observe(&events);
        settle(&mut manager);
        assert_eq!(kind(&events[0]), echo(Status::Neutral));
        assert_eq!(kind(&events[1]), RowKind::Raw);
        assert_eq!(kind(&events[200]), echo(Status::Good));
        assert_eq!(kind(&events[201]), echo(Status::Bad));

        // A gap between question and answer, then a click during the work.
        let [question, answer] = [frame(0x100, 300), frame(0x101, 310)];
        stream.observe(&[question]);
        stream.note_gap();
        stream.observe(&[answer]);
        assert!(manager.observe(&transfers.external));
        manager.active.get_mut("example.echo").unwrap().submit(
            Operation::Create {
                view: "missing".into(),
                panel: "missing".into(),
            },
            None,
        );
        assert!(manager.active["example.echo"].busy());
        until(&mut manager, &ctx, |manager| {
            !manager.active["example.echo"].busy()
        });
        assert!(manager.active["example.echo"].message.is_some());
        settle(&mut manager);
        assert_eq!(kind(&question), echo(Status::Neutral));
        assert_eq!(kind(&answer), echo(Status::Bad));

        // Repeated errors stop the observer, not the plugin.
        for at in 400..410 {
            stream.observe(&[frame(0x666, at)]);
            settle(&mut manager);
        }
        let note = |manager: &PluginUi| {
            assert_eq!(manager.active.len(), 1);
            let external = transfers.external.iter().next().unwrap();
            external.note().unwrap()
        };
        assert!(note(&manager).contains("Stopped after repeated errors"));
        assert!(note(&manager).contains("3 frames"));
        manager.active.clear();
        assert_eq!(kind(&events[200]), echo(Status::Good), "answers stay");
    }
}
