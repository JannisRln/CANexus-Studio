//! Shared access to the capture worker's application service (DEV-017).
//!
//! The capture worker owns one [`AppService`] per capture. Two kinds of entry
//! points reach it without owning it:
//!
//! - [`LiveService`] is a non-blocking handle for UI-thread entry points that
//!   need a short synchronous decision (the CANopen SDO gate). It never waits:
//!   a busy service is an explicit failure the caller reports.
//! - [`ServiceLink`] is the request queue and published [`ServiceSnapshot`]
//!   behind the hidden "Access & Audit" panel. The UI only enqueues bounded
//!   requests and reads an immutable snapshot; every call that can take time
//!   (trace queries over the retained history) runs on the capture worker.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, MutexGuard, PoisonError, Weak,
    },
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, AuditAction, AuditEntry, AuditRing, ClientHandle, ClientSummary, Command,
        ErrorKind, Origin, Permission, ProjectHandle, Reply, Scope, SessionHandle, TraceQuery,
        TraceSelector, TxEndpoint, MAX_TRACE_PAGE, SERVICE_VERSION,
    },
    can::CanFrame,
    dbc::{import::DbcMessage, DbcCatalog, DbcChannel, DbcSource},
    event::ChannelId,
    measurement::frame_source::FrameSources,
    plugin_host::ServiceAccess,
    script_ipc::{
        ScriptAccess, ScriptCanChannel, ScriptStatus, ScriptTransmit, MAX_SCRIPT_CAN_CHANNELS,
    },
    trace_history::TraceHistory,
    trace_query::RetainedView,
};

use crate::dbc_library::DbcSet;
use crate::script_tx::ScriptTxQueue;
use crate::tx_service::{describe, TraceView};

/// Most requests the UI may have queued for the worker.
pub const REQUEST_QUEUE: usize = 16;
/// Most requests the worker handles in one pass.
const REQUESTS_PER_PASS: usize = 4;
/// Snapshot period while the panel is shown.
const PUBLISH_EVERY: Duration = Duration::from_millis(250);
/// Audit rows kept per ring in a snapshot.
pub const AUDIT_ROWS: usize = 32;
/// Approval rows kept in a snapshot.
pub const APPROVAL_ROWS: usize = 64;
/// Client rows kept in a snapshot.
pub const CLIENT_ROWS: usize = 32;
/// Largest trace page the panel asks for (the service bound is higher).
pub const PANEL_PAGE: u32 = 32;
/// Longest audit line text.
const LINE_BYTES: usize = 200;
/// Lease of the worker's read-only query client.
const QUERY_LEASE: Duration = Duration::from_secs(3600);
/// A lease that ends within this margin is renewed.
const QUERY_MARGIN: Duration = Duration::from_secs(60);
/// Attempts of a non-blocking lock before the caller is told "busy".
const LOCK_ATTEMPTS: u32 = 8;
/// Longest wait of one explicit user action for a busy service.
const ACTION_WAIT: Duration = Duration::from_millis(20);

/// The capture worker's service, shared with entry points that only borrow it
/// for short non-blocking calls.
pub struct SharedService(Arc<SharedState>);

pub(crate) struct SharedState {
    service: Arc<Mutex<AppService>>,
    // Only the virtual explorer's existing client handles enter here. Each
    // service acquisition drains them before admitting another client, so
    // pending cleanup is bounded by the service's live-client limit.
    disconnects: Mutex<Vec<ClientHandle>>,
}

impl SharedState {
    fn drain_disconnects(&self, service: &mut AppService) {
        let pending = {
            let mut queue = self
                .disconnects
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *queue)
        };
        for client in pending {
            service.disconnect(client);
        }
    }
}

#[cfg(test)]
impl SharedState {
    pub(crate) fn app(&self) -> &Mutex<AppService> {
        &self.service
    }
}

impl SharedService {
    /// Wraps the worker's service.
    #[must_use]
    pub fn new(service: AppService) -> Self {
        Self(Arc::new(SharedState {
            service: Arc::new(Mutex::new(service)),
            disconnects: Mutex::new(Vec::new()),
        }))
    }

    /// Locks for the worker. Poisoning is ignored: the service keeps its own
    /// invariants and the worker must still be able to stop everything.
    pub fn lock(&self) -> MutexGuard<'_, AppService> {
        let mut service = self
            .0
            .service
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.0.drain_disconnects(&mut service);
        service
    }

    /// A weak handle for UI-side entry points.
    fn downgrade(&self) -> Weak<SharedState> {
        Arc::downgrade(&self.0)
    }
}

/// A live capture session of the worker's service, as published to entry
/// points that share it. It dies with the capture: the weak handle no longer
/// upgrades and every call then fails as a stale handle.
#[derive(Clone)]
pub struct LiveService {
    pub(crate) service: Weak<SharedState>,
    /// The project instance of the capture.
    pub project: ProjectHandle,
    /// The capture session (generation) of the worker.
    pub session: SessionHandle,
    /// The virtual transmit endpoint of the session, `None` for a hardware
    /// capture (the virtual explorer never arms a real bus).
    pub virtual_endpoint: Option<TxEndpoint>,
    pub scripts: Option<Arc<ScriptPort>>,
    /// The frames come from a replayed recording, not from a bus.
    pub replay: bool,
}

/// What the capture worker offers to scripts.
pub struct ScriptPort {
    /// Desktop channels with their transmit endpoint, if they can send.
    pub channels: Vec<(u32, Option<TxEndpoint>)>,
    /// The queue behind `canexus.send`.
    pub transmit: Arc<ScriptTxQueue>,
    /// Channel and recording state, kept by the capture worker.
    pub status: Arc<ScriptStatus>,
    /// Batches each channel of a script may have waiting.
    pub queue_batches: usize,
}

/// Project facts that give measurement channels their names and DBCs.
#[derive(Clone, Default)]
pub(crate) struct ScriptChannels {
    /// Logical project channels; the index is the desktop channel.
    pub logical: Vec<String>,
    /// Loaded DBCs in priority order.
    pub dbcs: Arc<DbcSet>,
    /// PDO layouts of the assigned device descriptions.
    pub pdos: FrameSources,
    /// The device descriptions are still being read.
    pub loading: bool,
}

impl ScriptChannels {
    /// Unique names of `channels`: the project's logical name, otherwise
    /// `CAN1`, `CAN2`, … as in the rest of the application.
    fn names(&self, channels: &[u32]) -> Vec<String> {
        let mut names: Vec<String> = Vec::with_capacity(channels.len());
        for &channel in channels {
            let mut name = usize::try_from(channel)
                .ok()
                .and_then(|index| self.logical.get(index))
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= 128
                        && name.trim() == *name
                        && !name.chars().any(char::is_control)
                })
                .cloned()
                .unwrap_or_else(|| format!("CAN{}", channel + 1));
            while names.contains(&name) {
                name = format!("CAN{}_{}", channel + 1, names.len());
            }
            names.push(name);
        }
        names
    }
}

/// The enabled DBCs of one channel, in the priority order of the Trace.
fn script_dbc(slots: &DbcSet, channel: ChannelId) -> Option<Arc<DbcCatalog<DbcMessage>>> {
    let sources: Vec<_> = slots
        .iter()
        .filter(|slot| slot.enabled && slot.scope.applies_to(channel))
        .filter_map(|slot| {
            let messages = slot.entry.messages.iter();
            let messages = messages.map(|entry| (entry.can_id, (*entry.message).clone()));
            DbcSource::new(slot.entry.id, true, messages).ok()
        })
        .collect();
    if sources.is_empty() {
        return None;
    }
    let scope = DbcChannel {
        source: crate::capture::SOURCE,
        channel,
    };
    DbcCatalog::new(scope, sources).ok().map(Arc::new)
}

impl LiveService {
    /// A handle on `service` for `session`.
    #[must_use]
    pub fn new(
        service: &SharedService,
        project: ProjectHandle,
        session: SessionHandle,
        virtual_endpoint: Option<TxEndpoint>,
    ) -> Self {
        Self {
            service: service.downgrade(),
            project,
            session,
            virtual_endpoint,
            scripts: None,
            replay: false,
        }
    }

    /// Marks the session of a replay.
    #[must_use]
    pub fn for_replay(mut self) -> Self {
        self.replay = true;
        self
    }

    /// Whether the capture still exists.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.service.strong_count() > 0
    }

    /// Adds the script route of the capture worker.
    #[must_use]
    pub fn with_scripts(mut self, scripts: ScriptPort) -> Self {
        self.scripts = Some(Arc::new(scripts));
        self
    }

    /// Binds one script to every channel of this measurement, with its DBC
    /// and, where the channel can transmit, the approval to send
    /// (DEV-DEC-076). Builds DBC indexes, so call it off the GUI thread. The
    /// binding never starts a capture or keeps the capture owner alive.
    pub(crate) fn script_access(
        &self,
        expires_at: Instant,
        project: &ScriptChannels,
    ) -> Result<ScriptAccess, ErrorKind> {
        let port = self.scripts.as_ref().ok_or(ErrorKind::InvalidScope)?;
        let state = self.service.upgrade().ok_or(ErrorKind::StaleHandle)?;
        let numbers: Vec<u32> = port.channels.iter().map(|(channel, _)| *channel).collect();
        let names = project.names(&numbers);
        port.status.set_frame_sources(Arc::clone(&project.pdos));
        Ok(ScriptAccess {
            service: Arc::clone(&state.service),
            project: self.project,
            session: Some(self.session),
            expires_at,
            project_info: false,
            trace: false,
            can_channels: port
                .channels
                .iter()
                .zip(names)
                // A script binds at most eight channels; the first ones win.
                .take(MAX_SCRIPT_CAN_CHANNELS)
                .map(|(&(channel, transmit), name)| ScriptCanChannel {
                    name,
                    source: crate::capture::SOURCE,
                    channel: ChannelId::new(channel),
                    dbc: script_dbc(&project.dbcs, ChannelId::new(channel)),
                    transmit,
                })
                .collect(),
            queue_batches: port.queue_batches,
            status: Some(Arc::clone(&port.status)),
            transmit: Some(Arc::clone(&port.transmit) as Arc<dyn ScriptTransmit>),
        })
    }

    /// Whether both handles refer to the same capture session.
    #[must_use]
    pub fn same_session(&self, other: &Self) -> bool {
        self.session == other.session && Weak::ptr_eq(&self.service, &other.service)
    }

    /// Runs `call` on the service without ever waiting for the worker.
    ///
    /// # Errors
    ///
    /// `StaleHandle` when the capture ended, `Unavailable` when the worker is
    /// using the service right now (try again).
    pub fn with<R>(&self, call: impl FnOnce(&mut AppService) -> R) -> Result<R, ErrorKind> {
        let service = self.service.upgrade().ok_or(ErrorKind::StaleHandle)?;
        for _ in 0..LOCK_ATTEMPTS {
            match service.service.try_lock() {
                Ok(mut guard) => {
                    service.drain_disconnects(&mut guard);
                    return Ok(call(&mut guard));
                }
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    let mut guard = poisoned.into_inner();
                    service.drain_disconnects(&mut guard);
                    return Ok(call(&mut guard));
                }
                Err(std::sync::TryLockError::WouldBlock) => std::thread::yield_now(),
            }
        }
        Err(ErrorKind::Unavailable)
    }

    /// [`Self::with`] for one explicit user action such as a button click: the
    /// worker holds the service only for short passes, so wait a bounded
    /// moment instead of refusing the click. Never call this per frame.
    ///
    /// # Errors
    ///
    /// The capture ended, or the service stayed busy for the whole wait.
    pub(crate) fn with_action<R>(
        &self,
        call: impl FnOnce(&mut AppService) -> R,
    ) -> Result<R, ErrorKind> {
        let deadline = Instant::now() + ACTION_WAIT;
        let mut call = Some(call);
        loop {
            let result = self.with(|service| call.take().map(|call| call(service)));
            match result {
                Err(ErrorKind::Unavailable) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_micros(200));
                }
                Ok(Some(value)) => return Ok(value),
                Ok(None) => return Err(ErrorKind::Unavailable),
                Err(kind) => return Err(kind),
            }
        }
    }

    /// Retire the existing virtual GUI client even when the worker is busy.
    /// No new approval can overtake this cleanup at a later lock acquisition.
    pub(crate) fn defer_disconnect(&self, client: ClientHandle) {
        if let Some(service) = self.service.upgrade() {
            let mut queue = service
                .disconnects
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !queue.contains(&client) {
                queue.push(client);
            }
        }
    }
}

impl LiveService {
    /// Short service operations on the plugin controller worker only.
    /// No native callback may execute within this closure.
    fn plugin_service<R>(
        &self,
        call: impl FnOnce(&mut AppService) -> Result<R, ErrorKind>,
    ) -> Result<R, ErrorKind> {
        let state = self.service.upgrade().ok_or(ErrorKind::StaleHandle)?;
        let mut service = state.service.lock().unwrap_or_else(PoisonError::into_inner);
        state.drain_disconnects(&mut service);
        if service.capture(self.session).is_none() {
            return Err(ErrorKind::StaleHandle);
        }
        call(&mut service)
    }
}

impl ServiceAccess for LiveService {
    fn bound_measurement(&self) -> Option<SessionHandle> {
        Some(self.session)
    }

    fn connect_plugin(
        &mut self,
        project: ProjectHandle,
        expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
        self.connect_measurement_plugin(project, self.session, expires_at)
    }

    fn validate_plugin_client(
        &self,
        project: ProjectHandle,
        client: ClientHandle,
    ) -> Result<(), ErrorKind> {
        if project != self.project {
            return Err(ErrorKind::PermissionDenied);
        }
        self.plugin_service(|service| {
            ServiceAccess::validate_plugin_client(service, project, client)
        })
    }

    fn connect_measurement_plugin(
        &mut self,
        project: ProjectHandle,
        session: SessionHandle,
        expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
        if project != self.project || session != self.session {
            return Err(ErrorKind::PermissionDenied);
        }
        self.plugin_service(|service| {
            ServiceAccess::connect_measurement_plugin(service, project, session, expires_at)
        })
    }

    fn validate_plugin_measurement(
        &self,
        project: ProjectHandle,
        session: SessionHandle,
    ) -> Result<(), ErrorKind> {
        if project != self.project || session != self.session {
            return Err(ErrorKind::PermissionDenied);
        }
        self.plugin_service(|service| {
            ServiceAccess::validate_plugin_measurement(service, project, session)
        })
    }

    fn dispatch_plugin(
        &mut self,
        client: ClientHandle,
        command: Command,
    ) -> Result<Reply, ErrorKind> {
        self.plugin_service(|service| {
            ServiceAccess::validate_plugin_client(service, self.project, client)?;
            ServiceAccess::dispatch_plugin(service, client, command)
        })
    }

    fn disconnect_plugin(&mut self, client: ClientHandle) {
        // Lease disposal immediately fences the client even if the capture
        // ends before the worker gets a chance to drain this queue.
        self.defer_disconnect(client);
    }
}

/// Where the worker publishes its [`LiveService`] while the capture runs.
pub type LiveSlot = Arc<Mutex<Option<LiveService>>>;

/// A request from the Access & Audit panel to the worker.
#[derive(Clone, Copy, Debug)]
pub enum ServiceRequest {
    /// Publish a fresh snapshot now.
    Refresh,
    /// Owner revoke of one listed approval. Revoking an arm approval also ends
    /// the dependent transmit approvals of that client and endpoint.
    Revoke {
        client: ClientHandle,
        session: SessionHandle,
        permission: Permission,
    },
    /// One bounded trace page through `QueryTrace`.
    Trace(TraceQuery),
    /// `ProjectInfo` through the service.
    Project,
}

/// One listed approval.
#[derive(Clone, Debug)]
pub struct ApprovalRow {
    pub client: ClientHandle,
    pub session: SessionHandle,
    pub permission: Permission,
    /// Display text of the client kind.
    pub origin: &'static str,
    pub endpoint: String,
    pub generation: u64,
    pub age: Duration,
    pub armed: bool,
}

/// One client with its limits.
#[derive(Clone, Debug)]
pub struct ClientRow {
    pub text: String,
}

/// One audit line.
#[derive(Clone, Debug)]
pub struct AuditLine {
    pub ok: bool,
    pub text: String,
}

/// One trace row of a page.
#[derive(Clone, Debug)]
pub struct TraceLine {
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub kind: u32,
    pub data: String,
}

/// Result of the last trace query.
#[derive(Clone, Debug)]
pub struct TraceOutcome {
    pub generation: u64,
    pub rows: Vec<TraceLine>,
    pub next_after: Option<u64>,
    pub truncated: bool,
}

/// Result of the last project query.
#[derive(Clone, Debug)]
pub struct ProjectOutcome {
    pub name: String,
    pub resources: Vec<String>,
    pub truncated: bool,
    pub sessions: usize,
}

/// Immutable view the worker publishes for the panel. Everything is bounded.
#[derive(Clone, Debug, Default)]
pub struct ServiceSnapshot {
    /// Monotonic publication counter (zero: nothing published yet).
    pub serial: u64,
    pub approvals: Vec<ApprovalRow>,
    pub clients: Vec<ClientRow>,
    pub control: Vec<AuditLine>,
    pub routine: Vec<AuditLine>,
    pub rejected: Vec<AuditLine>,
    /// Overwritten records per ring: control, routine, rejected.
    pub dropped: [u64; 3],
    pub deduped: u64,
    pub trace: Option<Result<TraceOutcome, String>>,
    pub project: Option<Result<ProjectOutcome, String>>,
    /// Result of the last owner action (revoke).
    pub notice: Option<String>,
}

/// UI-side handle: bounded requests in, immutable snapshots out. Never blocks.
#[derive(Clone)]
pub struct ServiceLink {
    requests: mpsc::SyncSender<ServiceRequest>,
    snapshot: Arc<Mutex<Arc<ServiceSnapshot>>>,
    visible: Arc<AtomicBool>,
    live: LiveSlot,
}

/// Worker-side ends of a [`ServiceLink`].
pub struct ServiceEnds {
    requests: mpsc::Receiver<ServiceRequest>,
    snapshot: Arc<Mutex<Arc<ServiceSnapshot>>>,
    visible: Arc<AtomicBool>,
    live: LiveSlot,
}

/// Creates a link and the worker's matching ends.
#[must_use]
pub fn service_channel() -> (ServiceLink, ServiceEnds) {
    let (requests, receiver) = mpsc::sync_channel(REQUEST_QUEUE);
    let snapshot: Arc<Mutex<Arc<ServiceSnapshot>>> = Arc::default();
    let visible = Arc::new(AtomicBool::new(false));
    let live: LiveSlot = Arc::default();
    (
        ServiceLink {
            requests,
            snapshot: Arc::clone(&snapshot),
            visible: Arc::clone(&visible),
            live: Arc::clone(&live),
        },
        ServiceEnds {
            requests: receiver,
            snapshot,
            visible,
            live,
        },
    )
}

impl ServiceLink {
    /// Queues a request without blocking; `false` means the queue is full or
    /// the capture ended.
    pub fn request(&self, request: ServiceRequest) -> bool {
        self.requests.try_send(request).is_ok()
    }

    /// The latest published snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<ServiceSnapshot> {
        Arc::clone(&self.snapshot.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Tells the worker whether the panel is on screen (it publishes only
    /// then).
    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    /// The running capture's service handle for non-blocking entry points.
    #[must_use]
    pub fn live(&self) -> Option<LiveService> {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Everything the worker lends for one pump pass.
pub struct Target<'a> {
    pub service: &'a SharedService,
    pub project: ProjectHandle,
    pub session: SessionHandle,
    pub trace_view: &'a TraceView,
    pub history: &'a TraceHistory<CanFrame>,
}

struct QueryClient {
    client: ClientHandle,
    until: Instant,
}

/// Worker-side state of the panel's service: queued requests, the read-only
/// query client and the last results.
pub struct ServiceWorker {
    ends: ServiceEnds,
    query: Option<QueryClient>,
    trace: Option<Result<TraceOutcome, String>>,
    project: Option<Result<ProjectOutcome, String>>,
    notice: Option<String>,
    serial: u64,
    last: Option<Duration>,
}

impl ServiceWorker {
    /// Takes over the worker ends.
    #[must_use]
    pub const fn new(ends: ServiceEnds) -> Self {
        Self {
            ends,
            query: None,
            trace: None,
            project: None,
            notice: None,
            serial: 0,
            last: None,
        }
    }

    /// Publishes (or clears) the live service handle.
    pub fn set_live(&self, live: Option<LiveService>) {
        *self
            .ends
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = live;
    }

    /// Handles queued requests and publishes a snapshot when due. Call once
    /// per worker pass; it does nothing while nobody looks and nothing was
    /// asked.
    pub fn pump(&mut self, target: &Target<'_>, now: Duration) {
        let mut asked = false;
        for _ in 0..REQUESTS_PER_PASS {
            let Ok(request) = self.ends.requests.try_recv() else {
                break;
            };
            asked = true;
            self.handle(request, target);
        }
        let due = self.ends.visible.load(Ordering::Relaxed)
            && self
                .last
                .is_none_or(|last| now.saturating_sub(last) >= PUBLISH_EVERY);
        if asked || due {
            self.publish(target.service, now);
        }
    }

    fn handle(&mut self, request: ServiceRequest, target: &Target<'_>) {
        match request {
            ServiceRequest::Refresh => {}
            ServiceRequest::Revoke {
                client,
                session,
                permission,
            } => {
                let mut service = target.service.lock();
                let scope = Scope::Session(session);
                let mut revoked = vec![permission];
                if let Permission::ArmTransmit(endpoint) = permission {
                    revoked.extend([
                        Permission::Transmit(endpoint),
                        Permission::DiagnosticRequest(endpoint),
                        Permission::CalibrationWrite(endpoint),
                    ]);
                }
                for permission in revoked {
                    service.revoke(client, scope, permission);
                }
                self.notice = Some("Approval revoked by the owner".into());
            }
            ServiceRequest::Trace(query) => {
                self.trace = Some(self.query_trace(target, query));
            }
            ServiceRequest::Project => {
                self.project = Some(self.query_project(target));
            }
        }
    }

    /// A GUI query client with exactly the read grants it needs, renewed
    /// before its lease ends.
    fn query_client(
        &mut self,
        service: &mut AppService,
        target: &Target<'_>,
    ) -> Option<ClientHandle> {
        let now = Instant::now();
        if let Some(query) = &self.query {
            if query.until > now + QUERY_MARGIN {
                return Some(query.client);
            }
            service.disconnect(query.client);
            self.query = None;
        }
        let until = now + QUERY_LEASE;
        let client = service.connect(target.project, Origin::Gui, until).ok()?;
        let granted = service
            .grant(
                client,
                Scope::Session(target.session),
                Permission::QueryTrace,
            )
            .and_then(|()| {
                service.grant(
                    client,
                    Scope::Project(target.project),
                    Permission::ProjectInfo,
                )
            });
        if granted.is_err() {
            service.disconnect(client);
            return None;
        }
        self.query = Some(QueryClient { client, until });
        Some(client)
    }

    fn query_trace(
        &mut self,
        target: &Target<'_>,
        query: TraceQuery,
    ) -> Result<TraceOutcome, String> {
        let mut service = target.service.lock();
        let client = self
            .query_client(&mut service, target)
            .ok_or("The service refused the query client")?;
        // The view is published for this call only, so no batch stays pinned.
        target
            .trace_view
            .set(Some(RetainedView::from_history(target.history)));
        let reply = service.dispatch(
            client,
            SERVICE_VERSION,
            Command::QueryTrace {
                session: target.session,
                query,
            },
        );
        target.trace_view.set(None);
        match reply {
            Ok(Reply::Trace(page)) => Ok(TraceOutcome {
                generation: page.generation.get(),
                rows: page
                    .rows
                    .iter()
                    .take(MAX_TRACE_PAGE)
                    .map(|row| TraceLine {
                        sequence: row.sequence,
                        timestamp_ns: row.timestamp_ns,
                        kind: row.kind,
                        data: hex(&row.data),
                    })
                    .collect(),
                next_after: page.next_after,
                truncated: page.truncated,
            }),
            Ok(other) => Err(format!("Unexpected reply {other:?}")),
            Err(error) => Err(describe(&error)),
        }
    }

    fn query_project(&mut self, target: &Target<'_>) -> Result<ProjectOutcome, String> {
        let mut service = target.service.lock();
        let client = self
            .query_client(&mut service, target)
            .ok_or("The service refused the query client")?;
        match service.dispatch(
            client,
            SERVICE_VERSION,
            Command::ProjectInfo(target.project),
        ) {
            Ok(Reply::Project(report)) => Ok(ProjectOutcome {
                name: report.name,
                resources: report
                    .resources
                    .iter()
                    .take(APPROVAL_ROWS)
                    .map(|resource| {
                        format!(
                            "{} {} ({:?})",
                            resource.kind, resource.path, resource.status
                        )
                    })
                    .collect(),
                truncated: report.truncated || report.resources.len() > APPROVAL_ROWS,
                sessions: report.sessions.len(),
            }),
            Ok(other) => Err(format!("Unexpected reply {other:?}")),
            Err(error) => Err(describe(&error)),
        }
    }

    fn publish(&mut self, service: &SharedService, now: Duration) {
        self.serial = self.serial.saturating_add(1);
        self.last = Some(now);
        let snapshot = {
            let service = service.lock();
            ServiceSnapshot {
                serial: self.serial,
                approvals: approvals(&service),
                clients: service
                    .client_summaries()
                    .into_iter()
                    .take(CLIENT_ROWS)
                    .map(client_row)
                    .collect(),
                control: lines(&service, AuditRing::Control),
                routine: lines(&service, AuditRing::Routine),
                rejected: lines(&service, AuditRing::Rejected),
                dropped: [
                    service.audit_dropped_accepted(),
                    service.audit_dropped_routine(),
                    service.audit_dropped_rejected(),
                ],
                deduped: service.audit_deduped(),
                trace: self.trace.clone(),
                project: self.project.clone(),
                notice: self.notice.clone(),
            }
        };
        *self
            .ends
            .snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(snapshot);
    }

    /// Ends the query client (capture end).
    pub fn close(&mut self, service: &SharedService) {
        if let Some(query) = self.query.take() {
            service.lock().disconnect(query.client);
        }
        self.set_live(None);
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 3);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            text.push(' ');
        }
        let _ = write!(text, "{byte:02X}");
    }
    text
}

const fn origin_name(origin: Origin) -> &'static str {
    match origin {
        Origin::Gui => "GUI",
        Origin::Cli => "CLI",
        Origin::Script => "Script",
        Origin::Plugin => "Plugin",
        Origin::Macro => "Macro",
        Origin::Mcp => "MCP",
        Origin::Assistant => "Assistant",
    }
}

fn endpoint_text(endpoint: TxEndpoint) -> String {
    match endpoint {
        TxEndpoint::Virtual(channel) => format!("virtual channel {}", channel + 1),
        TxEndpoint::Physical(endpoint) => format!(
            "{} device {} channel {}{}",
            endpoint.backend,
            endpoint.device,
            endpoint.channel,
            if endpoint.transmit_capable {
                ""
            } else {
                " (listen-only)"
            }
        ),
    }
}

fn approvals(service: &AppService) -> Vec<ApprovalRow> {
    let now = Instant::now();
    service
        .active_approvals()
        .into_iter()
        .take(APPROVAL_ROWS)
        .map(|info| ApprovalRow {
            client: info.client,
            session: info.session,
            permission: info.permission,
            origin: origin_name(info.origin),
            endpoint: endpoint_text(info.endpoint),
            generation: info.generation.get(),
            age: now.saturating_duration_since(info.since),
            armed: info.armed,
        })
        .collect()
}

/// Display name of an active permission.
#[must_use]
pub const fn permission_name(permission: Permission) -> &'static str {
    match permission {
        Permission::ArmTransmit(_) => "Arm",
        Permission::Transmit(_) => "Transmit",
        Permission::DiagnosticRequest(_) => "Diagnostic request",
        Permission::CalibrationWrite(_) => "Calibration write",
        Permission::Discover => "Discover",
        Permission::StartCapture(_) => "Start capture",
        Permission::StartPhysical(_) => "Start physical capture",
        Permission::ReadHealth => "Read health",
        Permission::ReceiveCapture(_) => "Receive capture",
        Permission::StopCapture => "Stop capture",
        Permission::QueryTrace => "Query trace",
        Permission::ProjectInfo => "Project info",
        Permission::SafetyStop => "Safety stop",
    }
}

fn client_row(summary: ClientSummary) -> ClientRow {
    let limits = summary.limits;
    ClientRow {
        text: format!(
            "{:?} {}: at most {} operations in flight, {} commands per {} ms, {} grant(s), lease {} s left",
            summary.client,
            origin_name(summary.origin),
            limits.max_in_flight,
            limits.max_commands,
            limits.window.as_millis(),
            summary.grants,
            summary.expires_in.as_secs(),
        ) + &summary.plugin_measurement.map_or_else(String::new, |session| {
            format!(" · measurement {}", session.generation().get())
        }),
    }
}

/// One audit entry as a bounded display line.
#[must_use]
pub fn audit_text(entry: &AuditEntry) -> String {
    let origin = entry.origin.map_or("owner", origin_name);
    let outcome = match entry.outcome {
        Ok(()) => "ok".to_owned(),
        Err(kind) => format!("{kind:?}"),
    };
    let action = match entry.action {
        AuditAction::Command(command) => command.descriptor().id.to_owned(),
        other => format!("{other:?}"),
    };
    let mut text = format!("#{} {origin} {action} -> {outcome}", entry.seq);
    if text.len() > LINE_BYTES {
        let mut end = LINE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn lines(service: &AppService, ring: AuditRing) -> Vec<AuditLine> {
    service
        .audit_tail(ring, AUDIT_ROWS)
        .iter()
        .map(|entry| AuditLine {
            ok: entry.outcome.is_ok(),
            text: audit_text(entry),
        })
        .collect()
}

/// A trace query for the panel: newest rows, or the page after `anchor`.
#[must_use]
pub const fn panel_query(after: Option<u64>) -> TraceQuery {
    TraceQuery {
        selector: match after {
            Some(anchor) => TraceSelector::After { anchor },
            None => TraceSelector::Newest,
        },
        limit: PANEL_PAGE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx_service::{
        tests::{sdo_rig, SdoRig},
        ProjectFacts, SdoGate,
    };
    use canexus_core::{
        app_service::{ProjectDetails, ResourceInfo, ResourceStatus},
        ingest::IngestConfig,
        trace_history::HistoryLimits,
        SourceId,
    };

    const SOURCE: SourceId = SourceId::new(1);

    struct Host {
        rig: SdoRig,
        link: ServiceLink,
        worker: ServiceWorker,
        view: TraceView,
        history: TraceHistory<CanFrame>,
    }

    fn host() -> Host {
        let rig = sdo_rig();
        let facts = ProjectFacts::default();
        facts.publish(Some(ProjectDetails {
            name: "demo".into(),
            resources: (0..3)
                .map(|index| ResourceInfo {
                    kind: "dbc".into(),
                    path: format!("dbc/{index}.dbc"),
                    status: ResourceStatus::Present,
                })
                .collect(),
        }));
        rig.service
            .lock()
            .set_project_info_provider(Box::new(crate::tx_service::DesktopProjectInfo::new(facts)));
        let view = TraceView::default();
        rig.service.lock().set_trace_provider(Box::new(
            crate::tx_service::DesktopTraceProvider::new(view.clone()),
        ));
        let (link, ends) = service_channel();
        let ingest = IngestConfig::new(4, 4, 1).unwrap();
        let limits = HistoryLimits::from_ingest_budget::<CanFrame>(1 << 19, ingest, 64).unwrap();
        Host {
            rig,
            link,
            worker: ServiceWorker::new(ends),
            view,
            history: TraceHistory::new(SOURCE, limits),
        }
    }

    impl Host {
        fn pump(&mut self, now: Duration) -> Arc<ServiceSnapshot> {
            let target = Target {
                service: &self.rig.service,
                project: self.rig.live.project,
                session: self.rig.live.session,
                trace_view: &self.view,
                history: &self.history,
            };
            self.worker.pump(&target, now);
            self.link.snapshot()
        }
    }

    #[test]
    fn plugin_worker_binding_uses_the_capture_service_and_fences_stop() {
        let host = host();
        let mut live = host.rig.live.clone();
        let project = live.project;
        let (client, lease) = live
            .connect_plugin(project, Instant::now() + Duration::from_secs(60))
            .unwrap();
        assert!(host
            .rig
            .service
            .lock()
            .client_summaries()
            .iter()
            .any(|entry| {
                entry.client == client
                    && entry.origin == Origin::Plugin
                    && entry.plugin_measurement == Some(live.session)
                    && entry.grants == 0
            }));
        assert_eq!(
            live.dispatch_plugin(client, Command::Discover(project))
                .unwrap_err(),
            ErrorKind::PermissionDenied
        );
        host.rig.service.lock().stop_capture(live.session).unwrap();
        assert!(!host
            .rig
            .service
            .lock()
            .client_summaries()
            .iter()
            .any(|entry| entry.client == client));
        assert_eq!(
            live.validate_plugin_client(project, client),
            Err(ErrorKind::StaleHandle)
        );
        live.disconnect_plugin(client);
        drop(lease);
        assert!(!host
            .rig
            .service
            .lock()
            .client_summaries()
            .iter()
            .any(|entry| entry.client == client));
    }

    #[test]
    fn nothing_is_published_until_the_panel_is_visible_or_asks() {
        let mut host = host();
        assert_eq!(host.pump(Duration::from_secs(1)).serial, 0);
        host.link.set_visible(true);
        let first = host.pump(Duration::from_secs(1));
        assert_eq!(first.serial, 1);
        // Within the publish period nothing new is built.
        assert_eq!(host.pump(Duration::from_millis(1100)).serial, 1);
        assert_eq!(host.pump(Duration::from_millis(1300)).serial, 2);
        host.link.set_visible(false);
        assert_eq!(host.pump(Duration::from_secs(9)).serial, 2);
        assert!(host.link.request(ServiceRequest::Refresh));
        assert_eq!(host.pump(Duration::from_secs(9)).serial, 3);
    }

    #[test]
    fn approvals_audit_counters_and_client_limits_are_published_bounded() {
        let mut host = host();
        {
            let mut service = host.rig.service.lock();
            host.rig.gate.arm(&mut service).unwrap();
        }
        let mut sdo = SdoGate::new();
        sdo.approve(Some(&host.rig.live)).unwrap();
        host.link.request(ServiceRequest::Refresh);
        let snapshot = host.pump(Duration::ZERO);
        // The Send panel's gate and the SDO gate are both listed, with kind,
        // endpoint, session and age.
        assert!(snapshot.approvals.len() >= 5);
        assert!(snapshot
            .approvals
            .iter()
            .all(|row| row.origin == "GUI"
                && row.generation == host.rig.live.session.generation().get()));
        assert!(snapshot
            .approvals
            .iter()
            .any(|row| row.permission == Permission::DiagnosticRequest(TxEndpoint::Virtual(0))));
        assert!(snapshot.clients.len() >= 2);
        assert!(snapshot.clients[0].text.contains("in flight"));
        assert!(snapshot
            .control
            .iter()
            .any(|line| line.text.contains("tx.arm")));
        assert!(snapshot.control.len() <= AUDIT_ROWS);
        assert_eq!(snapshot.dropped, [0, 0, 0]);
        // A flood of denied commands stays bounded and is only counted.
        {
            let mut service = host.rig.service.lock();
            let project = host.rig.live.project;
            let stranger = service
                .connect(
                    project,
                    Origin::Script,
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap();
            service
                .set_client_limits(
                    stranger,
                    canexus_core::app_service::ClientLimits {
                        max_in_flight: 8,
                        max_commands: 10_000,
                        window: Duration::from_secs(60),
                    },
                )
                .unwrap();
            for _ in 0..1500 {
                let _ = service.dispatch(stranger, SERVICE_VERSION, Command::Discover(project));
            }
        }
        host.link.request(ServiceRequest::Refresh);
        let snapshot = host.pump(Duration::ZERO);
        assert_eq!(snapshot.rejected.len(), AUDIT_ROWS);
        assert!(
            snapshot.dropped[2] > 0,
            "the overwrite is counted, not hidden"
        );
        assert!(snapshot.rejected.iter().all(|line| !line.ok));
        assert!(snapshot
            .rejected
            .iter()
            .all(|line| line.text.len() <= LINE_BYTES));
    }

    #[test]
    fn a_revoke_request_ends_the_listed_approval_on_the_worker() {
        let mut host = host();
        {
            let mut service = host.rig.service.lock();
            host.rig.gate.arm(&mut service).unwrap();
        }
        host.link.request(ServiceRequest::Refresh);
        let snapshot = host.pump(Duration::ZERO);
        let arm = snapshot
            .approvals
            .iter()
            .find(|row| {
                matches!(
                    row.permission,
                    Permission::ArmTransmit(TxEndpoint::Virtual(0))
                )
            })
            .expect("the arm approval is listed")
            .clone();
        assert!(host.link.request(ServiceRequest::Revoke {
            client: arm.client,
            session: arm.session,
            permission: arm.permission,
        }));
        let snapshot = host.pump(Duration::ZERO);
        assert_eq!(
            snapshot.notice.as_deref(),
            Some("Approval revoked by the owner")
        );
        let still: Vec<_> = snapshot
            .approvals
            .iter()
            .filter(|row| row.endpoint == arm.endpoint)
            .collect();
        assert!(
            still.is_empty(),
            "the dependent approvals ended too: {still:?}"
        );
        // The owner revoke is an audited control record.
        assert!(snapshot
            .control
            .iter()
            .any(|line| line.text.contains("Revoke")));
        // The worker's gate sees the loss and disarms the engine/service.
        let mut service = host.rig.service.lock();
        assert!(host.rig.gate.check_start(&service, &[0]).is_err());
        host.rig.gate.disarm(&mut service);
    }

    #[test]
    fn trace_and_project_queries_go_through_the_service_and_stay_bounded() {
        let mut host = host();
        assert!(host.link.request(ServiceRequest::Project));
        let snapshot = host.pump(Duration::ZERO);
        let project = snapshot.project.clone().unwrap().unwrap();
        assert_eq!(project.name, "demo");
        assert_eq!(project.resources.len(), 3);
        assert_eq!(project.sessions, 1);
        // No retained history is not a panic: an empty page.
        assert!(host.link.request(ServiceRequest::Trace(panel_query(None))));
        let snapshot = host.pump(Duration::ZERO);
        let page = snapshot.trace.clone().unwrap().unwrap();
        assert!(page.rows.is_empty());
        assert_eq!(page.generation, host.rig.live.session.generation().get());
        // The query client was granted exactly the two read permissions.
        let service = host.rig.service.lock();
        assert!(service
            .active_approvals()
            .iter()
            .all(|info| info.origin == Origin::Gui));
        drop(service);
        // Queue bound: more requests than the queue holds are refused, not
        // buffered without limit.
        let accepted = (0..REQUEST_QUEUE * 2)
            .filter(|_| host.link.request(ServiceRequest::Refresh))
            .count();
        assert_eq!(accepted, REQUEST_QUEUE);
    }

    #[test]
    fn ending_the_worker_withdraws_the_live_service() {
        let host = host();
        host.worker.set_live(Some(host.rig.live.clone()));
        let live = host.link.live().expect("published");
        assert!(live.is_alive());
        let mut host = host;
        let service = &host.rig.service;
        host.worker.close(service);
        assert!(host.link.live().is_none());
    }

    #[test]
    fn script_channels_use_project_names_and_stay_unique() {
        let project = ScriptChannels {
            logical: vec!["CAN2".into(), String::new()],
            ..ScriptChannels::default()
        };
        let names = project.names(&[0, 1, 2]);
        assert_eq!(names[0], "CAN2");
        assert_ne!(names[1], "CAN2");
        assert_eq!(names[2], "CAN3");
        assert_eq!(
            ScriptChannels::default().names(&[0, 1]),
            ["CAN1".to_owned(), "CAN2".to_owned()]
        );
        assert!(script_dbc(&project.dbcs, ChannelId::new(0)).is_none());
    }
}
