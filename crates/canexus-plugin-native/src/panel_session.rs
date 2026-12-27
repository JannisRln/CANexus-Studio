//! Non-blocking application adapter for a single explicitly activated native
//! panel plugin without capture subscriptions. No toolkit or capture-thread dependency.

use crate::runtime::{self, Definition, IdleReservation, SharedTrust};
use canexus_core::{
    app_service::{AppService, ProjectHandle},
    can::CanFrame,
    event::Observed,
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{
        panel::{
            self, Catalog, Panel, Placement, Reply, SavedPanel, Status, ViewToken, Workspace,
            MAX_STATE_BYTES, MAX_WORKSPACE_BYTES,
        },
        trace_observer::{self, Observation},
        trace_view, Capabilities, Error as HostError, Host, Kind, Limits, Requirement,
        ServiceAccess, CONTRACT_VERSION, MAX_CLIENT_LIFETIME,
    },
    plugin_package::{
        self,
        trust::{ArtifactImage, Store},
    },
    session::{provider::CaptureProviders, FlushClock, SessionConfig},
    SourceId,
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    thread,
    time::Duration,
};

/// At most eight controller threads, including blocked startup or teardown.
pub const MAX_PANEL_SESSIONS: usize = 8;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Run owner-local maintenance only when panel controllers and native bridge
/// workers are idle, excluding new starts for the entire closure. A timed-out
/// callback retains its native worker slot until actual unload. This fence
/// covers these in-process hosts, not other processes or direct ABI callers.
/// The owner must exclude those separately and run disk work off the UI thread.
pub fn with_quiescent_sessions<T>(operation: impl FnOnce() -> T) -> Result<T, Error> {
    let _panels = IdleReservation::acquire(&ACTIVE, MAX_PANEL_SESSIONS).ok_or(Error::Busy)?;
    let _workers = runtime::reserve_idle_workers().ok_or(Error::Busy)?;
    Ok(operation())
}

struct Slot;
impl Slot {
    fn acquire() -> Result<Self, Error> {
        ACTIVE
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_PANEL_SESSIONS).then_some(count + 1)
            })
            .map_err(|_| Error::Limit)?;
        Ok(Self)
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Busy,
    Closed,
    Limit,
    Worker,
    InvalidRequest,
    Preparation(String),
    Storage(String),
    UnsupportedPlugin,
    Host(HostError),
    Panel(panel::Error),
    TraceView(trace_view::Error),
    TraceObserver(trace_observer::Error),
    ShutdownFailed,
}
impl From<HostError> for Error {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}
impl From<panel::Error> for Error {
    fn from(error: panel::Error) -> Self {
        Self::Panel(error)
    }
}
impl From<trace_view::Error> for Error {
    fn from(error: trace_view::Error) -> Self {
        Self::TraceView(error)
    }
}
impl From<trace_observer::Error> for Error {
    fn from(error: trace_observer::Error) -> Self {
        Self::TraceObserver(error)
    }
}

/// Frames of one [`Operation::Observe`]. The worker splits them into calls of
/// at most [`trace_observer::MAX_FRAMES`].
pub const MAX_OBSERVED_FRAMES: usize = 1024;

/// Prepared by the application owner on the controller, not the GUI thread.
/// The optional store path is refreshed before every explicit control action.
pub struct Prepared {
    pub image: Arc<ArtifactImage>,
    pub trust: SharedTrust,
    pub stage_root: PathBuf,
    pub trust_path: Option<PathBuf>,
    /// Explicit owner-local file, outside the ECU project.
    pub workspace_file: Option<PathBuf>,
}

#[derive(Debug)]
pub enum Operation {
    Create {
        view: String,
        panel: String,
    },
    Invoke {
        token: ViewToken,
        control: String,
    },
    State {
        token: ViewToken,
        bytes: Vec<u8>,
    },
    Recreate {
        token: ViewToken,
        placement: Placement,
    },
    Hide {
        token: ViewToken,
    },
    Show {
        view: String,
    },
    Remove {
        view: String,
    },
    Reset {
        view: String,
    },
    /// Explicit user request for a checked Trace View row context action.
    TraceAction {
        view: String,
        action: String,
    },
    /// Compute the plugin columns of a Trace View for displayed frames.
    TraceRows {
        view: String,
        rows: Vec<Observed<CanFrame>>,
    },
    /// Ask the plugin's Trace observer what the next frames of the stream mean.
    Observe {
        /// The first frame does not follow the last one of the previous request.
        restart: bool,
        frames: Vec<Observed<CanFrame>>,
    },
    Save,
    Shutdown,
}

impl Operation {
    fn validate(&self) -> bool {
        let id = plugin_package::valid_id;
        match self {
            Self::Create { view, panel } => id(view) && id(panel),
            Self::Invoke { control, .. } => id(control),
            Self::Show { view } | Self::Remove { view } | Self::Reset { view } => id(view),
            Self::TraceAction { view, action } => id(view) && id(action),
            Self::TraceRows { view, rows } => {
                id(view) && !rows.is_empty() && rows.len() <= trace_view::MAX_ROWS
            }
            Self::Observe { frames, .. } => {
                !frames.is_empty() && frames.len() <= MAX_OBSERVED_FRAMES
            }
            Self::State { bytes, .. } => bytes.len() <= MAX_STATE_BYTES,
            _ => true,
        }
    }
}

/// Owned presentation data; the UI receives no service or runtime handles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct View {
    pub saved: SavedPanel,
    pub status: Status,
    pub panel: Option<Panel>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub plugin_id: String,
    pub panels: Vec<Panel>,
    pub views: Vec<View>,
    pub saved: Vec<u8>,
    /// Optional host-rendered Trace Views (REQ-TRACE-067). `Ok(None)` when
    /// the plugin describes none; an invalid descriptor contributes nothing
    /// and does not affect its panels.
    pub trace_views: Result<Option<trace_view::Catalog>, trace_view::Error>,
    /// Optional Trace observer (REQ-TRACE-074), under the same rules.
    pub trace_observer: Result<Option<trace_observer::Descriptor>, trace_observer::Error>,
}

#[derive(Debug)]
pub struct Update {
    pub result: Result<Option<Reply>, Error>,
    /// Unchanged state is omitted, as in replies to `TraceRows` and `Observe`.
    pub snapshot: Option<Snapshot>,
    /// Cells per requested frame, only for a successful `TraceRows`.
    pub trace_rows: Option<Vec<Vec<trace_view::Value>>>,
    /// One entry per frame, only for a successful `Observe`.
    pub observed: Option<Vec<Option<Observation>>>,
    pub closed: bool,
}

/// Owner-supplied access to an existing project service. The access object
/// must not hold its service lock across native callbacks.
pub struct ServiceBinding {
    pub project: ProjectHandle,
    pub access: Box<dyn ServiceAccess + Send>,
}

/// A GUI or automation owner may submit at most one operation at a time.
/// Dropping the controller disconnects it immediately, without joining a
/// possibly hung native callback on the GUI thread. The worker slot is not
/// released until teardown finishes. This is not a process sandbox.
pub struct Session {
    tx: Option<SyncSender<Operation>>,
    rx: Receiver<Update>,
    pending: bool,
    cancelled: Arc<AtomicBool>,
}

impl Session {
    /// Start preparation, loading and schema query off the caller thread.
    ///
    /// # Safety
    /// The owner must independently trust the selected library, dependencies
    /// and ABI, and protect the local staging root and its ancestors for
    /// the entire lifetime as required by Module::load. The closure must
    /// never derive native execution authority from an ECU project.
    pub unsafe fn start<F>(prepare: F, saved: Option<Vec<u8>>) -> Result<Self, Error>
    where
        F: FnOnce() -> Result<Prepared, Error> + Send + 'static,
    {
        // SAFETY: the same trust contract is forwarded unchanged.
        unsafe { Self::start_bound(prepare, saved, None) }
    }

    /// Start a command-only panel on an existing owner service, or use an
    /// isolated no-grant service when there is no live capture.
    ///
    /// # Safety
    /// Same independent native trust and protected staging contract as start.
    pub unsafe fn start_bound<F>(
        prepare: F,
        saved: Option<Vec<u8>>,
        binding: Option<ServiceBinding>,
    ) -> Result<Self, Error>
    where
        F: FnOnce() -> Result<Prepared, Error> + Send + 'static,
    {
        if saved
            .as_ref()
            .is_some_and(|bytes| bytes.len() > MAX_WORKSPACE_BYTES)
        {
            return Err(Error::InvalidRequest);
        }
        let slot = Slot::acquire()?;
        let (tx, requests) = mpsc::sync_channel(1);
        let (updates, rx) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        thread::Builder::new()
            .name("canexus-panel-owner".into())
            .spawn(move || {
                let _slot = slot;
                // SAFETY: caller provides the independent native trust contract.
                let result = unsafe {
                    run(
                        prepare,
                        saved,
                        binding,
                        requests,
                        &updates,
                        &worker_cancelled,
                    )
                };
                if let Err(error) = result {
                    let _ = updates.send(Update {
                        result: Err(error),
                        snapshot: None,
                        trace_rows: None,
                        observed: None,
                        closed: true,
                    });
                }
            })
            .map_err(|_| Error::Worker)?;
        Ok(Self {
            tx: Some(tx),
            rx,
            pending: true,
            cancelled,
        })
    }

    #[must_use]
    pub const fn busy(&self) -> bool {
        self.pending
    }

    pub fn submit(&mut self, operation: Operation) -> Result<(), Error> {
        if !operation.validate() {
            return Err(Error::InvalidRequest);
        }
        if self.pending {
            return Err(Error::Busy);
        }
        let tx = self.tx.as_ref().ok_or(Error::Closed)?;
        tx.try_send(operation).map_err(|error| match error {
            TrySendError::Full(_) => Error::Busy,
            TrySendError::Disconnected(_) => Error::Closed,
        })?;
        self.pending = true;
        Ok(())
    }

    /// Nonblocking. A final message fences future submissions.
    pub fn poll(&mut self) -> Option<Update> {
        match self.rx.try_recv() {
            Ok(update) => {
                self.pending = false;
                if update.closed {
                    self.tx.take();
                }
                Some(update)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) if self.tx.is_some() => {
                self.tx.take();
                self.pending = false;
                Some(Update {
                    result: Err(Error::Worker),
                    snapshot: None,
                    trace_rows: None,
                    observed: None,
                    closed: true,
                })
            }
            Err(TryRecvError::Disconnected) => None,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.tx.take();
    }
}

/// Panel plugins without service access. `receive_capture` is accepted only
/// for Trace View rows and the Trace observer, which it grants without a
/// further question: this session never opens a capture subscription.
#[must_use]
pub fn supported(kind: Kind, capabilities: Capabilities) -> bool {
    kind == Kind::Panel
        && Capabilities {
            receive_capture: false,
            ..capabilities
        } == Capabilities::default()
}

/// What the plugin contributes to the Trace, or why that is invalid.
struct TraceParts {
    views: Result<Option<trace_view::Catalog>, trace_view::Error>,
    observer: Result<Option<trace_observer::Descriptor>, trace_observer::Error>,
}

fn snapshot(
    catalog: &Catalog,
    traces: &TraceParts,
    workspace: &Workspace,
) -> Result<Snapshot, Error> {
    let views = workspace
        .saved()
        .map(|saved| {
            let presentation = workspace.presentation(saved.id())?;
            Ok(View {
                saved: saved.clone(),
                status: presentation.status,
                panel: presentation.panel.cloned(),
            })
        })
        .collect::<Result<Vec<_>, panel::Error>>()?;
    Ok(Snapshot {
        plugin_id: catalog.plugin_id().to_owned(),
        panels: catalog.panels().to_vec(),
        views,
        saved: workspace.encode()?,
        trace_views: traces.views.clone(),
        trace_observer: traces.observer.clone(),
    })
}

/// Passes consecutive frames to the observer. The first error ends it: the
/// plugin has then missed frames, so the caller must restart the stream.
fn observe(
    observer: &trace_observer::Descriptor,
    host: &mut Host<'_>,
    service: &mut dyn ServiceAccess,
    (mut restart, frames): (bool, &[Observed<CanFrame>]),
    cancelled: &AtomicBool,
) -> Result<Vec<Option<Observation>>, Error> {
    let mut observed = Vec::with_capacity(frames.len());
    for chunk in frames.chunks(trace_observer::MAX_FRAMES) {
        if cancelled.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        observed.extend(observer.observe(host, service, restart, chunk)?);
        restart = false;
    }
    Ok(observed)
}

fn bind_visible(
    host: &Host<'_>,
    service: &dyn ServiceAccess,
    catalog: &Catalog,
    workspace: &mut Workspace,
) {
    let ids = workspace
        .saved()
        .filter(|saved| saved.visible())
        .map(|saved| saved.id().to_owned())
        .collect::<Vec<_>>();
    for id in ids {
        // Missing or incompatible state remains a recoverable placeholder.
        let _ = workspace.bind(host, service, &id, catalog);
    }
}

fn apply(
    operation: Operation,
    host: &mut Host<'_>,
    service: &mut dyn ServiceAccess,
    (catalog, traces): (&Catalog, Option<&trace_view::Catalog>),
    workspace: &mut Workspace,
) -> Result<Option<Reply>, Error> {
    match operation {
        Operation::TraceAction { view, action } => {
            let traces = traces.ok_or(trace_view::Error::UnknownView)?;
            return Ok(Some(Reply::Readout(
                traces.invoke(host, service, &view, &action)?,
            )));
        }
        Operation::Create { view, panel } => {
            let schema = catalog
                .panels()
                .iter()
                .find(|schema| schema.id == panel)
                .ok_or(panel::Error::UnknownPanel)?;
            workspace.insert(SavedPanel::new(
                &view,
                catalog.plugin_id(),
                &panel,
                schema.state_version,
                Placement::Docked,
            )?)?;
            workspace.bind(host, service, &view, catalog)?;
        }
        Operation::Invoke { token, control } => {
            return Ok(Some(workspace.invoke(host, service, token, &control)?))
        }
        Operation::State { token, bytes } => workspace.set_state(token, &bytes)?,
        Operation::Recreate { token, placement } => {
            workspace.recreate(token, placement)?;
        }
        Operation::Hide { token } => workspace.hide(token)?,
        Operation::Show { view } => {
            workspace.show(&view)?;
            workspace.bind(host, service, &view, catalog)?;
        }
        Operation::Remove { view } => {
            workspace.remove(&view)?;
        }
        Operation::Reset { view } => {
            let presentation = workspace.presentation(&view)?;
            let schema = catalog
                .panels()
                .iter()
                .find(|schema| schema.id == presentation.saved.panel_id())
                .ok_or(panel::Error::UnknownPanel)?;
            workspace.reset_unbound_state(&view, schema.state_version)?;
            workspace.show(&view)?;
            workspace.bind(host, service, &view, catalog)?;
        }
        Operation::TraceRows { .. }
        | Operation::Observe { .. }
        | Operation::Save
        | Operation::Shutdown => return Err(Error::InvalidRequest),
    }
    Ok(None)
}

/// # Safety
/// Same trust contract as Session::start.
unsafe fn run<F>(
    prepare: F,
    saved: Option<Vec<u8>>,
    binding: Option<ServiceBinding>,
    requests: Receiver<Operation>,
    updates: &SyncSender<Update>,
    cancelled: &AtomicBool,
) -> Result<(), Error>
where
    F: FnOnce() -> Result<Prepared, Error>,
{
    let Prepared {
        image,
        trust,
        stage_root,
        trust_path,
        workspace_file,
    } = prepare()?;
    if cancelled.load(Ordering::Acquire) {
        return Ok(());
    }
    if !supported(image.manifest().kind(), image.manifest().capabilities()) {
        return Err(Error::UnsupportedPlugin);
    }
    refresh_trust(&trust, trust_path.as_deref())?;
    let definition = Definition::new(&image);
    let ServiceBinding {
        project,
        access: mut service,
    } = match binding {
        Some(binding) => binding,
        None => {
            // Offline command-only panels still work without a capture.
            let mut service = AppService::new(
                CaptureProviders::new(false),
                SessionConfig {
                    ingest: IngestConfig::new(1, 4, 4).map_err(|_| Error::Worker)?,
                    flush_after: Duration::from_millis(10),
                    stop_grace: Duration::ZERO,
                    clock: FlushClock::Manual,
                },
                BatchBudget::new(128 * 1024),
            );
            let project = service
                .open_project(&[SourceId::new(1)])
                .map_err(|_| Error::Worker)?;
            ServiceBinding {
                project,
                access: Box::new(service),
            }
        }
    };
    let mut host = Host::new(project, Limits::default())?;
    // SAFETY: independently trusted image, dependency and private-root contract.
    unsafe { definition.register(&mut host, Arc::clone(&trust), stage_root) }?;
    let id = image.manifest().id();
    let version = image.manifest().version();
    let saved = match (saved, workspace_file.as_deref()) {
        (None, Some(path)) => read_workspace(path)?,
        (saved, _) => saved,
    };
    let mut workspace = if let Some(bytes) = saved {
        let workspace = Workspace::decode(project, &bytes)?;
        if workspace.saved().any(|saved| saved.plugin_id() != id) {
            return Err(Error::InvalidRequest);
        }
        workspace
    } else {
        Workspace::new(project)
    };
    if cancelled.load(Ordering::Acquire) {
        return Ok(());
    }
    host.set_enabled(id, true)?;
    let requirement = Requirement {
        id,
        minimum: version,
        maximum_exclusive: None,
    };
    let instance = if let Some(session) = service.bound_measurement() {
        host.open_measurement(
            service.as_mut(),
            session,
            requirement,
            CONTRACT_VERSION,
            MAX_CLIENT_LIFETIME,
        )?
    } else {
        host.open(
            service.as_mut(),
            requirement,
            CONTRACT_VERSION,
            MAX_CLIENT_LIFETIME,
        )?
    };
    // Always perform explicit shutdown, including invalid schema or receiver loss.
    let outcome: Result<bool, Error> = (|| {
        if cancelled.load(Ordering::Acquire) {
            return Ok(false);
        }
        let catalog = Catalog::query(&mut host, service.as_mut(), instance)?;
        let traces = TraceParts {
            views: trace_view::Catalog::query(&mut host, service.as_mut(), instance),
            observer: trace_observer::Descriptor::query(&mut host, service.as_mut(), instance),
        };
        let views = traces.views.as_ref().ok().and_then(Option::as_ref);
        bind_visible(&host, service.as_ref(), &catalog, &mut workspace);
        if updates
            .send(Update {
                result: Ok(None),
                snapshot: Some(snapshot(&catalog, &traces, &workspace)?),
                trace_rows: None,
                observed: None,
                closed: false,
            })
            .is_err()
        {
            return Ok(false);
        }
        while let Ok(operation) = requests.recv() {
            if cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            if matches!(operation, Operation::Shutdown) {
                return Ok(true);
            }
            refresh_trust(&trust, trust_path.as_deref())?;
            if cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            if let Operation::TraceRows { view, rows } = &operation {
                let computed = match views {
                    None => Err(trace_view::Error::UnknownView.into()),
                    Some(traces) => traces
                        .rows(&mut host, service.as_mut(), view, rows)
                        .map_err(Error::from),
                };
                let (result, trace_rows) = match computed {
                    Ok(rows) => (Ok(None), Some(rows)),
                    Err(error) => (Err(error), None),
                };
                if updates
                    .send(Update {
                        result,
                        snapshot: None,
                        trace_rows,
                        observed: None,
                        closed: false,
                    })
                    .is_err()
                {
                    return Ok(false);
                }
                continue;
            }
            if let Operation::Observe { restart, frames } = &operation {
                let observer = traces.observer.as_ref().ok().and_then(Option::as_ref);
                let answer = match observer {
                    None => Err(Error::InvalidRequest),
                    Some(observer) => observe(
                        observer,
                        &mut host,
                        service.as_mut(),
                        (*restart, frames),
                        cancelled,
                    ),
                };
                let (result, observed) = match answer {
                    Ok(observed) => (Ok(None), Some(observed)),
                    Err(error) => (Err(error), None),
                };
                if updates
                    .send(Update {
                        result,
                        snapshot: None,
                        trace_rows: None,
                        observed,
                        closed: false,
                    })
                    .is_err()
                {
                    return Ok(false);
                }
                continue;
            }
            workspace.prune(&host, service.as_ref());
            let result = if matches!(operation, Operation::Save) {
                workspace_file
                    .as_deref()
                    .ok_or(Error::InvalidRequest)
                    .and_then(|path| {
                        save_workspace(path, &workspace.encode()?)?;
                        Ok(None)
                    })
            } else {
                apply(
                    operation,
                    &mut host,
                    service.as_mut(),
                    (&catalog, views),
                    &mut workspace,
                )
            };
            if updates
                .send(Update {
                    result,
                    snapshot: Some(snapshot(&catalog, &traces, &workspace)?),
                    trace_rows: None,
                    observed: None,
                    closed: false,
                })
                .is_err()
            {
                return Ok(false);
            }
        }
        Ok(false)
    })();
    // Disconnect only the panel's own client. Never close a borrowed project
    // or stop its capture as part of panel teardown.
    let report = host.close_all(service.as_mut());
    if report.failed != 0 {
        return Err(Error::ShutdownFailed);
    }
    if outcome? {
        let _ = updates.send(Update {
            result: Ok(None),
            snapshot: None,
            trace_rows: None,
            observed: None,
            closed: true,
        });
    }
    Ok(())
}

fn refresh_trust(trust: &SharedTrust, path: Option<&Path>) -> Result<(), Error> {
    if let Some(path) = path {
        // Read failure clears existing approval, never falls back.
        let next = Store::load(path);
        let mut current = trust.write().map_err(|_| Error::Worker)?;
        *current = next.unwrap_or_default();
    }
    Ok(())
}

fn storage(error: std::io::Error) -> Error {
    Error::Storage(error.to_string())
}

fn regular(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    metadata.is_file() && !metadata.file_type().is_symlink()
}

fn read_workspace(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    if !path.is_absolute() {
        return Err(Error::InvalidRequest);
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(storage(error)),
    };
    if !regular(&metadata) || metadata.len() > MAX_WORKSPACE_BYTES as u64 {
        return Err(Error::Storage("invalid local workspace file".into()));
    }
    let mut bytes = Vec::new();
    let file = File::open(path).map_err(storage)?;
    if !regular(&file.metadata().map_err(storage)?) {
        return Err(Error::Storage("workspace is not a regular file".into()));
    }
    file.take(MAX_WORKSPACE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(storage)?;
    if bytes.len() > MAX_WORKSPACE_BYTES {
        return Err(Error::Storage("workspace exceeds size limit".into()));
    }
    Ok(Some(bytes))
}

fn save_workspace(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    if !path.is_absolute() || bytes.len() > MAX_WORKSPACE_BYTES {
        return Err(Error::InvalidRequest);
    }
    // Reject links and special files. Owner-protected ancestors are a
    // precondition of native activation, not supplied by a project.
    let _ = read_workspace(path)?;
    let directory = path.parent().ok_or(Error::InvalidRequest)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory).map_err(storage)?;
    temporary.write_all(bytes).map_err(storage)?;
    temporary.as_file().sync_all().map_err(storage)?;
    temporary
        .persist(path)
        .map_err(|error| storage(error.error))?;
    Ok(())
}
