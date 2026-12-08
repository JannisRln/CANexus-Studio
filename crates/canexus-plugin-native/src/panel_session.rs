//! Non-blocking application adapter for a single explicitly activated,
//! command-only native panel plugin. No toolkit or capture-thread dependency.

use crate::runtime::{Definition, SharedTrust};
use canexus_core::{
    app_service::AppService,
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{
        panel::{
            self, Catalog, Panel, Placement, Reply, SavedPanel, Status, ViewToken, Workspace,
            MAX_STATE_BYTES, MAX_WORKSPACE_BYTES,
        },
        Capabilities, Error as HostError, Host, Kind, Limits, Requirement, CONTRACT_VERSION,
        MAX_CLIENT_LIFETIME,
    },
    plugin_package::{
        self,
        trust::{ArtifactImage, Store},
    },
    session::{provider::CaptureProviders, FlushClock, SessionConfig},
    SourceId,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    thread,
    time::Duration,
};

/// At most eight controller threads, including blocked startup or teardown.
pub const MAX_PANEL_SESSIONS: usize = 8;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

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
    UnsupportedPlugin,
    Host(HostError),
    Panel(panel::Error),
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

/// Prepared by the application owner on the controller, not the GUI thread.
/// The optional store path is refreshed before every explicit control action.
pub struct Prepared {
    pub image: Arc<ArtifactImage>,
    pub trust: SharedTrust,
    pub stage_root: PathBuf,
    pub trust_path: Option<PathBuf>,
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
    Shutdown,
}

impl Operation {
    fn validate(&self) -> bool {
        let id = plugin_package::valid_id;
        match self {
            Self::Create { view, panel } => id(view) && id(panel),
            Self::Invoke { control, .. } => id(control),
            Self::Show { view } | Self::Remove { view } | Self::Reset { view } => id(view),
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
}

#[derive(Debug)]
pub struct Update {
    pub result: Result<Option<Reply>, Error>,
    pub snapshot: Option<Snapshot>,
    pub closed: bool,
}

/// A GUI or automation owner may submit at most one operation at a time.
/// Dropping the controller disconnects it immediately, without joining a
/// possibly hung native callback on the GUI thread. The worker slot is not
/// released until teardown finishes. This is not a process sandbox.
pub struct Session {
    tx: Option<SyncSender<Operation>>,
    rx: Receiver<Update>,
    pending: bool,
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
        if saved
            .as_ref()
            .is_some_and(|bytes| bytes.len() > MAX_WORKSPACE_BYTES)
        {
            return Err(Error::InvalidRequest);
        }
        let slot = Slot::acquire()?;
        let (tx, requests) = mpsc::sync_channel(1);
        let (updates, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("canexus-panel-owner".into())
            .spawn(move || {
                let _slot = slot;
                // SAFETY: caller provides the independent native trust contract.
                let result = unsafe { run(prepare, saved, requests, &updates) };
                if let Err(error) = result {
                    let _ = updates.send(Update {
                        result: Err(error),
                        snapshot: None,
                        closed: true,
                    });
                }
            })
            .map_err(|_| Error::Worker)?;
        Ok(Self {
            tx: Some(tx),
            rx,
            pending: true,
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
                    closed: true,
                })
            }
            Err(TryRecvError::Disconnected) => None,
        }
    }
}

fn snapshot(catalog: &Catalog, workspace: &Workspace) -> Result<Snapshot, Error> {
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
    })
}

fn bind_visible(
    host: &Host<'_>,
    service: &AppService,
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
    service: &mut AppService,
    catalog: &Catalog,
    workspace: &mut Workspace,
) -> Result<Option<Reply>, Error> {
    match operation {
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
        Operation::Shutdown => return Err(Error::InvalidRequest),
    }
    Ok(None)
}

/// # Safety
/// Same trust contract as Session::start.
unsafe fn run<F>(
    prepare: F,
    saved: Option<Vec<u8>>,
    requests: Receiver<Operation>,
    updates: &SyncSender<Update>,
) -> Result<(), Error>
where
    F: FnOnce() -> Result<Prepared, Error>,
{
    let Prepared {
        image,
        trust,
        stage_root,
        trust_path,
    } = prepare()?;
    if image.manifest().kind() != Kind::Panel
        || image.manifest().capabilities() != Capabilities::default()
    {
        return Err(Error::UnsupportedPlugin);
    }
    let definition = Definition::new(&image);
    // This deliberately separate service grants no capture or hardware
    // permission. The production capture owner has not yet been integrated.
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
    let mut host = Host::new(project, Limits::default())?;
    // SAFETY: independently trusted image, dependency and private-root contract.
    unsafe { definition.register(&mut host, Arc::clone(&trust), stage_root) }?;
    let id = image.manifest().id();
    let version = image.manifest().version();
    let mut workspace = if let Some(bytes) = saved {
        let workspace = Workspace::decode(project, &bytes)?;
        if workspace.saved().any(|saved| saved.plugin_id() != id) {
            return Err(Error::InvalidRequest);
        }
        workspace
    } else {
        Workspace::new(project)
    };
    host.set_enabled(id, true)?;
    let instance = host.open(
        &mut service,
        Requirement {
            id,
            minimum: version,
            maximum_exclusive: None,
        },
        CONTRACT_VERSION,
        MAX_CLIENT_LIFETIME,
    )?;
    // Always perform explicit shutdown, including invalid schema or receiver loss.
    let outcome: Result<bool, Error> = (|| {
        let catalog = Catalog::query(&mut host, &mut service, instance)?;
        bind_visible(&host, &service, &catalog, &mut workspace);
        if updates
            .send(Update {
                result: Ok(None),
                snapshot: Some(snapshot(&catalog, &workspace)?),
                closed: false,
            })
            .is_err()
        {
            return Ok(false);
        }
        while let Ok(operation) = requests.recv() {
            if matches!(operation, Operation::Shutdown) {
                return Ok(true);
            }
            if matches!(operation, Operation::Invoke { .. }) {
                if let Some(path) = &trust_path {
                    // Read failure clears existing approval, never falls back.
                    let next = Store::load(path);
                    let mut current = trust.write().map_err(|_| Error::Worker)?;
                    *current = next.unwrap_or_default();
                }
            }
            workspace.prune(&host, &service);
            let result = apply(operation, &mut host, &mut service, &catalog, &mut workspace);
            if updates
                .send(Update {
                    result,
                    snapshot: Some(snapshot(&catalog, &workspace)?),
                    closed: false,
                })
                .is_err()
            {
                return Ok(false);
            }
        }
        Ok(false)
    })();
    let report = host.close_all(&mut service);
    service.close_project(project);
    if report.failed != 0 {
        return Err(Error::ShutdownFailed);
    }
    if outcome? {
        let _ = updates.send(Update {
            result: Ok(None),
            snapshot: None,
            closed: true,
        });
    }
    Ok(())
}
