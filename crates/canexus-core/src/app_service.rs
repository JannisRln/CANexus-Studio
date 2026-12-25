//! Versioned, toolkit-neutral application commands for built-in capture.
//!
//! The owner creates project instances, binds authenticated clients and grants
//! exact permissions. Client requests cannot choose their origin, grant access,
//! configure resource budgets, or obtain a raw capture input. This in-process
//! boundary is not a native-plugin sandbox or a wire authentication protocol.

mod auth;
mod hardware;
mod operations;
mod query;
mod tx;

pub use auth::{
    AuthDenied, Authenticator, ClientLimits, MAX_COMMANDS_HARD, MAX_CREDENTIAL_BYTES,
    MAX_IN_FLIGHT_HARD,
};
pub use hardware::{
    DiscoveredEndpoint, HardwareDiscovery, HardwareReport, MAX_DISCOVERED_ENDPOINTS,
    MAX_DISCOVERED_TEXT,
};
pub use operations::{
    OperationId, OperationResult, OperationState, OperationStatus, MAX_OPERATIONS,
    MAX_RECORDS_PER_CLIENT, MAX_RESULT_BYTES,
};
pub use query::{
    ProjectDetails, ProjectInfoProvider, ProjectReport, ResourceInfo, ResourceStatus, TracePage,
    TraceProvider, TraceQuery, TraceRow, TraceSelector, MAX_PROJECT_RESOURCES, MAX_ROW_BYTES,
    MAX_TRACE_PAGE,
};
pub use tx::{
    ApprovalInfo, HostError, RevokeReason, TxArmRequest, TxAuthority, TxEndpoint,
    MAX_APPROVALS_PER_CLIENT, MAX_ARMED,
};

use auth::RateWindow;
use operations::OperationRegistry;
use tx::ArmRecord;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Weak,
    },
    time::Instant,
};

use crate::{
    ingest::{BatchBudget, ResourceManager},
    session::{
        provider::{
            CaptureProviders, ProviderDescriptor, ProviderError, ProviderId, StartedProvider,
            Transport, CONTRACT_VERSION,
        },
        Generation, SessionConfig, SessionStatus,
    },
    SourceId,
};

/// Application service contract revision; independent of transport SDK versions.
pub const SERVICE_VERSION: u16 = 1;
const MAX_PROJECTS: usize = 32;
const MAX_CLIENTS: usize = 128;
const MAX_SESSIONS: usize = 32;
const MAX_SOURCES: usize = 32;
/// Retention of each of the two audit rings (accepted/owner and rejected).
const AUDIT_LIMIT: usize = 1024;
const MAX_BACKENDS: usize = 8;
/// External authentication attempts allowed per second, service wide.
const AUTH_ATTEMPT_LIMITS: ClientLimits = ClientLimits {
    max_in_flight: 1,
    max_commands: 10,
    window: std::time::Duration::from_secs(1),
};
/// Largest number of physical endpoints one capture start can name.
pub const MAX_PHYSICAL_ENDPOINTS: usize = 8;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> Result<u64, ServiceError> {
    NEXT_ID
        .try_update(Relaxed, Relaxed, |id| id.checked_add(1))
        .map_err(|_| ErrorKind::LimitReached.into())
}

/// Process-local project instance; reopening or a second worktree gets a new ID.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ProjectHandle(u64);

/// Identity of a client authenticated by the trusted application owner.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ClientHandle(u64);

/// The capture generation and its owning project, independent of transport.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SessionHandle {
    project: ProjectHandle,
    generation: Generation,
}

impl SessionHandle {
    /// Returns the owning project instance.
    #[must_use]
    pub const fn project(self) -> ProjectHandle {
        self.project
    }

    /// Returns the underlying typed capture generation.
    #[must_use]
    pub const fn generation(self) -> Generation {
        self.generation
    }
}

/// Transport-neutral identity of one physical capture endpoint.
///
/// Identity fields are backend-defined opaque numbers (for example adapter
/// serial, channel index and controller index). Discovery of real devices is
/// explicit and runs on a host worker; this value is only a grant target and
/// never carries a driver handle or toolkit type.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PhysicalEndpoint {
    /// Stable backend name, matching a registered [`PhysicalStarter`].
    pub backend: &'static str,
    /// Transport carried by this endpoint.
    pub transport: Transport,
    /// Backend-defined device identity.
    pub device: u32,
    /// Backend-defined channel index on the device.
    pub channel: u32,
    /// Backend-defined controller index on the channel.
    pub controller: u32,
    /// Whether the endpoint is opened transmit-capable. A grant for a
    /// listen-only endpoint never authorizes a transmit-capable open. Opening
    /// transmit-capable still does not arm transmission (DEV-DEC-016).
    pub transmit_capable: bool,
}

impl PhysicalEndpoint {
    // Opening mode is authorization metadata, not a separate hardware resource.
    fn resource_key(&self) -> (&'static str, u32, u32, u32) {
        (self.backend, self.device, self.channel, self.controller)
    }
}

/// A bounded, validated, non-empty set of endpoints of one backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhysicalSelection {
    items: [PhysicalEndpoint; MAX_PHYSICAL_ENDPOINTS],
    len: usize,
}

impl PhysicalSelection {
    /// Validates one to [`MAX_PHYSICAL_ENDPOINTS`] unique endpoints of one
    /// backend and transport. Different opening modes of the same physical
    /// resource are not distinct endpoints.
    pub fn new(endpoints: &[PhysicalEndpoint]) -> Result<Self, ServiceError> {
        let Some(first) = endpoints.first().copied() else {
            return Err(ErrorKind::InvalidSources.into());
        };
        if endpoints.len() > MAX_PHYSICAL_ENDPOINTS
            || endpoints
                .iter()
                .any(|e| e.backend != first.backend || e.transport != first.transport)
            || endpoints
                .iter()
                .map(PhysicalEndpoint::resource_key)
                .collect::<HashSet<_>>()
                .len()
                != endpoints.len()
        {
            return Err(ErrorKind::InvalidSources.into());
        }
        let mut items = [first; MAX_PHYSICAL_ENDPOINTS];
        items[..endpoints.len()].copy_from_slice(endpoints);
        Ok(Self {
            items,
            len: endpoints.len(),
        })
    }

    /// The selected endpoints in the caller's order.
    #[must_use]
    pub fn endpoints(&self) -> &[PhysicalEndpoint] {
        &self.items[..self.len]
    }

    const fn first(&self) -> PhysicalEndpoint {
        self.items[0]
    }
}

/// Failure reported by a [`PhysicalStarter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhysicalStartError(pub String);

/// Parameters the service passes to a physical start hook after authorization.
pub struct PhysicalStartRequest<'a> {
    /// Fixed host session settings.
    pub config: SessionConfig,
    /// Shared admission budget.
    pub budget: BatchBudget,
    /// Project source identities.
    pub sources: &'a [SourceId],
    /// Authorized endpoints, one grant per endpoint.
    pub endpoints: &'a [PhysicalEndpoint],
}

/// Host-provided start hook of one physical backend.
///
/// The service owns no driver handles and no toolkit types. The hook is called
/// only under authorization, on the calling worker, and returns the typed
/// capture session that receives frames. Opening the actual device stays with
/// the host and follows a successful, audited start; it must not happen
/// before. The hook must not probe devices implicitly.
pub trait PhysicalStarter: Send {
    /// Stable backend name matched against [`PhysicalEndpoint::backend`].
    fn backend(&self) -> &'static str;
    /// Transport of the sessions this backend starts.
    fn transport(&self) -> Transport;
    /// Starts the typed capture session for the authorized endpoints.
    fn start(
        &self,
        request: PhysicalStartRequest<'_>,
    ) -> Result<StartedProvider, PhysicalStartError>;
    /// Called once for every session this hook started, after the service
    /// removed it from its registry and before the typed capture session is
    /// stopped (authorized stop, owner stop and project close alike).
    ///
    /// A backend that opened device handles in [`Self::start`] closes them
    /// here, so the service session is the only owner of the device
    /// lifetime. The session is still live, so a backend can drain data it
    /// still holds into it. Must not fail and must be idempotent. The default
    /// does nothing.
    fn release(&self, _session: SessionHandle) {}
}

/// Origin assigned by the trusted host, not by the command payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin {
    Gui,
    Cli,
    Script,
    Plugin,
    Macro,
    Mcp,
    Assistant,
}

/// No permission implies any other permission, including stopping or reading.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Permission {
    Discover,
    StartCapture(ProviderId),
    /// Starts a capture on exactly one physical endpoint; granted per endpoint.
    /// It never implies transmission, arming or any other active operation.
    StartPhysical(PhysicalEndpoint),
    ReadHealth,
    /// Receive observations from exactly one source in an authorized session.
    ReceiveCapture(SourceId),
    StopCapture,
    /// Read-only bounded trace query of one session generation.
    QueryTrace,
    /// Read-only project resources and status.
    ProjectInfo,
    /// Active: arm transmission on one endpoint of one session (DEV-DEC-016).
    ArmTransmit(TxEndpoint),
    /// Active: transmit on one armed endpoint of one session.
    Transmit(TxEndpoint),
    /// Active: send a diagnostic request on one armed endpoint.
    DiagnosticRequest(TxEndpoint),
    /// Active: write a calibration value through one armed endpoint.
    CalibrationWrite(TxEndpoint),
    /// Descriptor marker of disarm and stop-all. Always permitted for every
    /// live client of the project; it is never granted and never needed.
    SafetyStop,
}

impl Permission {
    /// The endpoint of an active-operation permission, or `None` for read and
    /// capture-control permissions (DEV-DEC-021 classes).
    #[must_use]
    pub const fn active_endpoint(self) -> Option<TxEndpoint> {
        match self {
            Self::ArmTransmit(e)
            | Self::Transmit(e)
            | Self::DiagnosticRequest(e)
            | Self::CalibrationWrite(e) => Some(e),
            _ => None,
        }
    }

    /// Whether this is an active-operation permission.
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.active_endpoint().is_some()
    }
}

/// A grant is bound to an exact live project or session generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Scope {
    Project(ProjectHandle),
    Session(SessionHandle),
}

impl Scope {
    const fn project(self) -> ProjectHandle {
        match self {
            Self::Project(project) => project,
            Self::Session(session) => session.project,
        }
    }

    const fn allows(self, permission: Permission) -> bool {
        matches!(
            (self, permission),
            (
                Self::Project(_),
                Permission::Discover
                    | Permission::StartCapture(_)
                    | Permission::StartPhysical(_)
                    | Permission::ProjectInfo
            ) | (
                Self::Session(_),
                Permission::ReadHealth
                    | Permission::ReceiveCapture(_)
                    | Permission::StopCapture
                    | Permission::QueryTrace
                    | Permission::ArmTransmit(_)
                    | Permission::Transmit(_)
                    | Permission::DiagnosticRequest(_)
                    | Permission::CalibrationWrite(_)
            )
        )
    }
}

/// Stable command identifiers and permission metadata for the supported surface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandDescriptor {
    pub id: &'static str,
    pub permission: Permission,
    pub mutates: bool,
}

/// Typed command arguments. No unimplemented or active physical operation is exposed.
#[allow(clippy::large_enum_variant)] // Copy control-plane value, never on a hot path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    Discover(ProjectHandle),
    /// Read-only, bounded hardware enumeration through the host provider
    /// (`Permission::Discover`). It opens no channel and starts no session.
    DiscoverHardware(ProjectHandle),
    StartCapture {
        project: ProjectHandle,
        provider: ProviderId,
    },
    /// Starts one capture over an authorized set of physical endpoints.
    /// The descriptor permission is a summary naming the first endpoint;
    /// dispatch checks a grant for every selected endpoint.
    StartPhysical {
        project: ProjectHandle,
        selection: PhysicalSelection,
    },
    ReadHealth(SessionHandle),
    StopCapture(SessionHandle),
    /// Bounded, paged, read-only trace query.
    QueryTrace {
        session: SessionHandle,
        query: TraceQuery,
    },
    /// Read-only project resources and status.
    ProjectInfo(ProjectHandle),
    /// Arms one endpoint. Needs an exact `ArmTransmit` approval.
    ArmTransmit {
        session: SessionHandle,
        endpoint: TxEndpoint,
    },
    /// Disarms one endpoint. Always permitted for live clients of the project.
    DisarmTransmit {
        session: SessionHandle,
        endpoint: TxEndpoint,
    },
    /// Stops all transmission of a project. Always permitted, never throttled.
    StopAllTx(ProjectHandle),
}

impl Command {
    /// Disarm and stop-all can never be lost, denied or rate limited.
    #[must_use]
    pub const fn is_safety(self) -> bool {
        matches!(self, Self::DisarmTransmit { .. } | Self::StopAllTx(_))
    }

    /// Returns the stable command descriptor for this operation.
    #[must_use]
    pub const fn descriptor(self) -> CommandDescriptor {
        match self {
            Self::Discover(_) => CommandDescriptor {
                id: "capture.providers",
                permission: Permission::Discover,
                mutates: false,
            },
            Self::DiscoverHardware(_) => CommandDescriptor {
                id: "hardware.discover",
                permission: Permission::Discover,
                mutates: false,
            },
            Self::StartCapture { provider, .. } => CommandDescriptor {
                id: "capture.start",
                permission: Permission::StartCapture(provider),
                mutates: true,
            },
            Self::StartPhysical { selection, .. } => CommandDescriptor {
                id: "capture.start_physical",
                permission: Permission::StartPhysical(selection.first()),
                mutates: true,
            },
            Self::ReadHealth(_) => CommandDescriptor {
                id: "capture.health",
                permission: Permission::ReadHealth,
                mutates: false,
            },
            Self::StopCapture(_) => CommandDescriptor {
                id: "capture.stop",
                permission: Permission::StopCapture,
                mutates: true,
            },
            Self::QueryTrace { .. } => CommandDescriptor {
                id: "trace.query",
                permission: Permission::QueryTrace,
                mutates: false,
            },
            Self::ProjectInfo(_) => CommandDescriptor {
                id: "project.info",
                permission: Permission::ProjectInfo,
                mutates: false,
            },
            Self::ArmTransmit { endpoint, .. } => CommandDescriptor {
                id: "tx.arm",
                permission: Permission::ArmTransmit(endpoint),
                mutates: true,
            },
            Self::DisarmTransmit { .. } => CommandDescriptor {
                id: "tx.disarm",
                permission: Permission::SafetyStop,
                mutates: true,
            },
            Self::StopAllTx(_) => CommandDescriptor {
                id: "tx.stop_all",
                permission: Permission::SafetyStop,
                mutates: true,
            },
        }
    }

    const fn scope(self) -> Scope {
        match self {
            Self::Discover(project)
            | Self::DiscoverHardware(project)
            | Self::StartCapture { project, .. }
            | Self::StartPhysical { project, .. }
            | Self::ProjectInfo(project)
            | Self::StopAllTx(project) => Scope::Project(project),
            Self::ReadHealth(session)
            | Self::StopCapture(session)
            | Self::QueryTrace { session, .. }
            | Self::ArmTransmit { session, .. }
            | Self::DisarmTransmit { session, .. } => Scope::Session(session),
        }
    }
}

/// Structured command results; capture data never passes through the dispatcher.
#[derive(Debug)]
pub enum Reply {
    Providers(Vec<ProviderDescriptor>),
    /// Bounded hardware discovery result.
    Hardware(HardwareReport),
    Started(SessionHandle),
    Health(SessionStatus),
    Stopped(Arc<SessionStatus>),
    /// One bounded trace page.
    Trace(TracePage),
    /// Bounded project report.
    Project(ProjectReport),
    /// The endpoint is armed; `changed` is false if it already was.
    TxArmed {
        changed: bool,
    },
    /// Number of endpoints that were armed and are now disarmed.
    TxDisarmed {
        count: usize,
    },
    /// Number of armed endpoints stopped across the project.
    TxStopped {
        count: usize,
    },
}

/// Stable error categories for clients and bounded audit records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    IncompatibleVersion,
    UnknownClient,
    ExpiredClient,
    PermissionDenied,
    StaleHandle,
    InvalidScope,
    InvalidSources,
    LimitReached,
    Unavailable,
    /// A physical endpoint is already reserved by a live service session.
    ResourceBusy,
    ProviderFailure,
    /// The client exceeded its command rate window.
    RateLimited,
    /// An external client failed or lacked authentication.
    Unauthenticated,
}

/// Structured failure, retaining the underlying provider diagnostic when present.
#[derive(Debug)]
pub enum ServiceError {
    Rejected(ErrorKind),
    Provider(ProviderError),
    Physical(PhysicalStartError),
    /// A host hook (arming authority or query provider) failed.
    Host(HostError),
}

impl ServiceError {
    /// Returns the stable failure category without leaking provider internals.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::Rejected(kind) => *kind,
            Self::Provider(ProviderError::Disabled(_)) => ErrorKind::Unavailable,
            Self::Provider(_) | Self::Physical(_) | Self::Host(_) => ErrorKind::ProviderFailure,
        }
    }
}

impl From<ErrorKind> for ServiceError {
    fn from(kind: ErrorKind) -> Self {
        Self::Rejected(kind)
    }
}

#[allow(clippy::large_enum_variant)] // Copy control-plane record, never on a hot path.
/// What an audit entry records: a dispatched command or an owner mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditAction {
    /// A client command through the dispatcher.
    Command(Command),
    /// Owner granted a permission.
    Grant(Scope, Permission),
    /// Owner revoked a permission.
    Revoke(Scope, Permission),
    /// Owner disconnected a client.
    Disconnect,
    /// Owner closed a project and fenced its sessions.
    CloseProject(ProjectHandle),
    /// Owner stopped an exact session (safety stop).
    OwnerStop(SessionHandle),
    /// Owner stopped all transmission of a project.
    OwnerStopAllTx(ProjectHandle),
    /// An approval ended automatically (session stop, expiry, close, stale).
    ApprovalRevoked {
        session: SessionHandle,
        endpoint: TxEndpoint,
        reason: RevokeReason,
    },
    /// An asynchronous operation changed state.
    Operation(OperationId, OperationEvent),
    /// An asynchronous operation was refused before it got an identity.
    OperationRefused(Scope, Permission),
    /// An external client was refused at connect.
    ConnectDenied(Origin),
    /// A client was connected (routine ring).
    Connect(Origin),
    /// A host hook panicked; the service state was already cleared.
    HostFault,
}

/// Audited asynchronous-operation events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationEvent {
    Begin,
    Dispatch,
    Complete,
    Fail,
    Cancel,
    /// A result was refused at delivery (stale generation or revoked approval).
    RejectResult,
}

/// A bounded audit entry contains identities, the typed request and its outcome.
///
/// Owner mutations (including failed ones) and accepted mutating commands
/// share a control ring; accepted read-only commands and rejected client
/// commands have their own rings, so polling or denied/unknown clients cannot
/// evict grant, start or stop records. `seq` orders entries across rings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuditEntry {
    pub seq: u64,
    pub client: Option<ClientHandle>,
    pub origin: Option<Origin>,
    pub version: u16,
    pub action: AuditAction,
    pub session: Option<SessionHandle>,
    pub outcome: Result<(), ErrorKind>,
}

/// Read-only summary of one connected client for owner displays.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientSummary {
    pub client: ClientHandle,
    pub project: ProjectHandle,
    pub origin: Origin,
    /// Exact measurement for a bound plugin client, never persisted.
    pub plugin_measurement: Option<SessionHandle>,
    pub limits: ClientLimits,
    /// Remaining lease time (zero once expired).
    pub expires_in: std::time::Duration,
    /// Number of grants held (read and capture control plus active).
    pub grants: usize,
}

struct Client {
    project: ProjectHandle,
    origin: Origin,
    expires_at: Instant,
    grants: HashSet<(Scope, Permission)>,
    /// Only the plugin host owns the matching strong lease.
    plugin_lease: Option<Weak<()>>,
    plugin_measurement: Option<SessionHandle>,
    limits: ClientLimits,
    rate: RateWindow,
    /// When each active-operation approval was granted (never persisted).
    active_since: HashMap<(Scope, Permission), Instant>,
}

impl Client {
    fn allows_scope(&self, scope: Scope) -> bool {
        self.project == scope.project()
            && match scope {
                Scope::Project(_) => true,
                Scope::Session(session) => {
                    self.plugin_measurement.is_none_or(|bound| bound == session)
                }
            }
    }

    fn check_live(&self, now: Instant) -> Result<(), ErrorKind> {
        if self
            .plugin_lease
            .as_ref()
            .is_some_and(|lease| lease.upgrade().is_none())
        {
            return Err(ErrorKind::UnknownClient);
        }
        if self.expires_at <= now {
            return Err(ErrorKind::ExpiredClient);
        }
        Ok(())
    }
}

/// Single-owner control plane; call from a service worker, not a capture hot path.
///
/// The owner supplies a shared budget and fixed capture settings. Client
/// requests cannot allocate unbounded per-request queues or sources. Capture
/// workers keep the original typed data plane and session generation.
pub struct AppService {
    providers: CaptureProviders,
    config: SessionConfig,
    budget: BatchBudget,
    synthetic_ethernet_budget: BatchBudget,
    projects: HashMap<ProjectHandle, Vec<SourceId>>,
    clients: HashMap<ClientHandle, Client>,
    sessions: HashMap<SessionHandle, StartedProvider>,
    physical: HashMap<&'static str, Box<dyn PhysicalStarter>>,
    /// Which backend started each live physical session (for `release`).
    physical_sessions: HashMap<SessionHandle, &'static str>,
    authority: Option<Box<dyn TxAuthority>>,
    /// Physical endpoints each live session was opened with.
    session_endpoints: HashMap<SessionHandle, Vec<PhysicalEndpoint>>,
    auth_rate: RateWindow,
    /// No-op safety commands already recorded since the last other record.
    noop_seen: Vec<(ClientHandle, Command)>,
    audit_deduped: u64,
    armed: HashMap<(SessionHandle, TxEndpoint), ArmRecord>,
    trace: Option<Box<dyn TraceProvider>>,
    project_info: Option<Box<dyn ProjectInfoProvider>>,
    hardware: Option<Box<dyn HardwareDiscovery>>,
    authenticator: Option<Box<dyn Authenticator>>,
    operations: OperationRegistry,
    /// Owner mutations and accepted mutating commands (control ring).
    audit: VecDeque<AuditEntry>,
    /// Accepted read-only commands such as health polling and discovery.
    audit_routine: VecDeque<AuditEntry>,
    /// Rejected client commands (denied, unknown or failing clients).
    audit_rejected: VecDeque<AuditEntry>,
    audit_dropped: u64,
    audit_dropped_routine: u64,
    audit_dropped_rejected: u64,
    audit_seq: u64,
}

impl AppService {
    /// Creates an empty, deny-by-default service with host-selected limits.
    #[must_use]
    pub fn new(providers: CaptureProviders, config: SessionConfig, budget: BatchBudget) -> Self {
        Self {
            providers,
            config,
            synthetic_ethernet_budget: budget.clone(),
            budget,
            projects: HashMap::new(),
            clients: HashMap::new(),
            sessions: HashMap::new(),
            physical: HashMap::new(),
            physical_sessions: HashMap::new(),
            authority: None,
            session_endpoints: HashMap::new(),
            auth_rate: RateWindow::new(Instant::now()),
            noop_seen: Vec::new(),
            audit_deduped: 0,
            armed: HashMap::new(),
            trace: None,
            project_info: None,
            hardware: None,
            authenticator: None,
            operations: OperationRegistry::default(),
            audit: VecDeque::new(),
            audit_routine: VecDeque::new(),
            audit_rejected: VecDeque::new(),
            audit_dropped: 0,
            audit_dropped_routine: 0,
            audit_dropped_rejected: 0,
            audit_seq: 0,
        }
    }

    /// Creates a service in one managed admission domain. Synthetic Ethernet
    /// fixtures use only shared capacity; CAN capture retains its reserved
    /// headroom even when an Ethernet consumer holds every admitted batch.
    #[must_use]
    pub fn with_resource_manager(
        providers: CaptureProviders,
        config: SessionConfig,
        resources: &ResourceManager,
    ) -> Self {
        let mut service = Self::new(providers, config, resources.capture_budget());
        service.synthetic_ethernet_budget = resources.flexible_budget();
        service
    }

    /// Owner-only: registers a new project instance and its configured sources.
    pub fn open_project(&mut self, sources: &[SourceId]) -> Result<ProjectHandle, ServiceError> {
        if sources.is_empty()
            || sources.len() > MAX_SOURCES
            || sources.iter().copied().collect::<HashSet<_>>().len() != sources.len()
        {
            return Err(ErrorKind::InvalidSources.into());
        }
        if self.projects.len() == MAX_PROJECTS {
            return Err(ErrorKind::LimitReached.into());
        }
        let project = ProjectHandle(next_id()?);
        self.projects.insert(project, sources.to_vec());
        Ok(project)
    }

    /// Owner-only: authenticates a project-scoped client with no initial grants.
    ///
    /// External adapter kinds (MCP, assistant) are refused here with
    /// `Unauthenticated`; they must use [`Self::connect_authenticated`].
    pub fn connect(
        &mut self,
        project: ProjectHandle,
        origin: Origin,
        expires_at: Instant,
    ) -> Result<ClientHandle, ServiceError> {
        self.connect_inner(project, origin, expires_at, None)
    }

    /// Owner-only: connects a client after checking its credentials with the
    /// installed [`Authenticator`]. Only external kinds are checked; with no
    /// authenticator installed, external kinds are always denied.
    pub fn connect_authenticated(
        &mut self,
        project: ProjectHandle,
        origin: Origin,
        expires_at: Instant,
        credentials: &[u8],
    ) -> Result<ClientHandle, ServiceError> {
        self.connect_inner(project, origin, expires_at, Some(credentials))
    }

    /// Owner-only: installs the authenticator for external adapters.
    pub fn set_authenticator(&mut self, authenticator: Box<dyn Authenticator>) {
        self.authenticator = Some(authenticator);
    }

    fn connect_inner(
        &mut self,
        project: ProjectHandle,
        origin: Origin,
        expires_at: Instant,
        credentials: Option<&[u8]>,
    ) -> Result<ClientHandle, ServiceError> {
        let now = Instant::now();
        // Authenticate first so an unauthenticated caller learns nothing
        // about projects or expiry handling.
        if origin.is_external() {
            let attempt = AUTH_ATTEMPT_LIMITS;
            let allowed = self.auth_rate.take(attempt, now).is_ok()
                && match (credentials, self.authenticator.as_mut()) {
                    (Some(credentials), Some(authenticator))
                        if credentials.len() <= MAX_CREDENTIAL_BYTES =>
                    {
                        authenticator.authenticate(origin, credentials).is_ok()
                    }
                    _ => false,
                };
            if !allowed {
                self.record(
                    AuditRing::Rejected,
                    None,
                    Some(origin),
                    SERVICE_VERSION,
                    AuditAction::ConnectDenied(origin),
                    None,
                    Err(ErrorKind::Unauthenticated),
                );
                return Err(ErrorKind::Unauthenticated.into());
            }
        }
        if !self.projects.contains_key(&project) {
            return Err(ErrorKind::StaleHandle.into());
        }
        if expires_at <= now {
            return Err(ErrorKind::ExpiredClient.into());
        }
        self.sweep(now);
        self.clients
            .retain(|_, client| client.check_live(now).is_ok());
        self.operations
            .forget_matching(|op| !self.clients.contains_key(&op.client));
        if self.clients.len() == MAX_CLIENTS {
            return Err(ErrorKind::LimitReached.into());
        }
        let handle = ClientHandle(next_id()?);
        self.clients.insert(
            handle,
            Client {
                project,
                origin,
                expires_at,
                grants: HashSet::new(),
                plugin_lease: None,
                plugin_measurement: None,
                limits: ClientLimits::for_origin(origin),
                rate: RateWindow::new(now),
                active_since: HashMap::new(),
            },
        );
        self.record(
            AuditRing::Routine,
            Some(handle),
            Some(origin),
            SERVICE_VERSION,
            AuditAction::Connect(origin),
            None,
            Ok(()),
        );
        Ok(handle)
    }

    /// Owner-only: sets a client's resource limits within the hard ceilings.
    pub fn set_client_limits(
        &mut self,
        client: ClientHandle,
        limits: ClientLimits,
    ) -> Result<(), ServiceError> {
        limits.validate()?;
        self.clients
            .get_mut(&client)
            .ok_or(ErrorKind::UnknownClient)?
            .limits = limits;
        Ok(())
    }

    /// Connects a plugin with a non-persistent, owner-held revocation lease.
    ///
    /// Dropping the lease immediately fences subsequent dispatch and grants.
    /// The next connection also purges revoked clients from the bounded table.
    pub(crate) fn connect_plugin(
        &mut self,
        project: ProjectHandle,
        expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ServiceError> {
        let handle = self.connect(project, Origin::Plugin, expires_at)?;
        let lease = Arc::new(());
        self.clients
            .get_mut(&handle)
            .ok_or(ErrorKind::UnknownClient)?
            .plugin_lease = Some(Arc::downgrade(&lease));
        Ok((handle, lease))
    }

    /// Connect a plugin directly to a live measurement, not merely its
    /// project. No permission is granted by this binding.
    pub(crate) fn connect_measurement_plugin(
        &mut self,
        session: SessionHandle,
        expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ServiceError> {
        self.validate_scope(Scope::Session(session))?;
        let (handle, lease) = self.connect_plugin(session.project, expires_at)?;
        self.clients
            .get_mut(&handle)
            .ok_or(ErrorKind::UnknownClient)?
            .plugin_measurement = Some(session);
        Ok((handle, lease))
    }

    /// Idempotent host cleanup: the measurement stop may already have
    /// disconnected the client. Never disconnect a different client origin.
    pub(crate) fn disconnect_plugin(&mut self, client: ClientHandle) {
        if self
            .clients
            .get(&client)
            .is_some_and(|entry| entry.origin == Origin::Plugin)
        {
            self.disconnect(client);
        }
    }

    /// Internal plugin host preflight, without granting or dispatching anything.
    ///
    /// A locally executed plugin action must also be fenced after project
    /// close or client expiry, even if it never invokes a service command.
    pub(crate) fn validate_plugin_client(
        &self,
        project: ProjectHandle,
        handle: ClientHandle,
    ) -> Result<(), ErrorKind> {
        let client = self.clients.get(&handle).ok_or(ErrorKind::UnknownClient)?;
        if client.project != project || client.origin != Origin::Plugin {
            return Err(ErrorKind::PermissionDenied);
        }
        client.check_live(Instant::now())?;
        if !self.projects.contains_key(&project)
            || client
                .plugin_measurement
                .is_some_and(|session| !self.sessions.contains_key(&session))
        {
            return Err(ErrorKind::StaleHandle);
        }
        Ok(())
    }

    /// Internal plugin data-plane authorization, checked before each delivery.
    /// No producer or subscription handle crosses the plugin boundary.
    pub(crate) fn authorize_plugin_receive(
        &self,
        client: ClientHandle,
        session: SessionHandle,
        source: SourceId,
    ) -> Result<(), ErrorKind> {
        self.validate_plugin_client(session.project, client)?;
        self.validate_scope(Scope::Session(session))
            .map_err(|error| error.kind())?;
        let client = self.clients.get(&client).ok_or(ErrorKind::UnknownClient)?;
        if !client.allows_scope(Scope::Session(session))
            || !client
                .grants
                .contains(&(Scope::Session(session), Permission::ReceiveCapture(source)))
        {
            return Err(ErrorKind::PermissionDenied);
        }
        Ok(())
    }

    /// Owner-only: registers the start hook of one physical backend.
    ///
    /// Registration does not probe or open any device. Only registered
    /// backends can be granted; a duplicate backend name is refused.
    pub fn register_physical(
        &mut self,
        starter: Box<dyn PhysicalStarter>,
    ) -> Result<(), ServiceError> {
        let backend = starter.backend();
        if self.physical.contains_key(backend) {
            return Err(ErrorKind::InvalidScope.into());
        }
        if self.physical.len() == MAX_BACKENDS {
            return Err(ErrorKind::LimitReached.into());
        }
        self.physical.insert(backend, starter);
        Ok(())
    }

    /// Reports whether the permission targets an enabled, registered provider.
    fn target_enabled(&self, permission: Permission) -> bool {
        match permission {
            Permission::StartCapture(provider) => self.providers.is_enabled(provider),
            Permission::StartPhysical(endpoint) => self
                .physical
                .get(endpoint.backend)
                .is_some_and(|starter| starter.transport() == endpoint.transport),
            Permission::ArmTransmit(endpoint)
            | Permission::Transmit(endpoint)
            | Permission::DiagnosticRequest(endpoint)
            | Permission::CalibrationWrite(endpoint) => match endpoint {
                TxEndpoint::Virtual(_) => true,
                TxEndpoint::Physical(e) => self
                    .physical
                    .get(e.backend)
                    .is_some_and(|starter| starter.transport() == e.transport),
            },
            Permission::SafetyStop => false,
            Permission::Discover
            | Permission::ReadHealth
            | Permission::ReceiveCapture(_)
            | Permission::StopCapture
            | Permission::QueryTrace
            | Permission::ProjectInfo => true,
        }
    }

    /// Owner-only: explicitly grants one permission to an exact live scope.
    /// Capture start grants additionally name a single provider or physical
    /// endpoint. Disabled or unregistered providers are rejected here.
    pub fn grant(
        &mut self,
        client: ClientHandle,
        scope: Scope,
        permission: Permission,
    ) -> Result<(), ServiceError> {
        let result = self.grant_inner(client, scope, permission);
        self.owner_audit(
            Some(client),
            AuditAction::Grant(scope, permission),
            None,
            result.as_ref().map(|_| ()).map_err(ServiceError::kind),
        );
        result
    }

    fn grant_inner(
        &mut self,
        client: ClientHandle,
        scope: Scope,
        permission: Permission,
    ) -> Result<(), ServiceError> {
        self.validate_scope(scope)?;
        if !scope.allows(permission) {
            return Err(ErrorKind::InvalidScope.into());
        }
        if !self.target_enabled(permission) {
            return Err(ErrorKind::Unavailable.into());
        }
        if let Permission::ReceiveCapture(source) = permission {
            if !self
                .projects
                .get(&scope.project())
                .is_some_and(|sources| sources.contains(&source))
            {
                return Err(ErrorKind::InvalidSources.into());
            }
        }
        if let (Some(TxEndpoint::Virtual(_)), Scope::Session(session)) =
            (permission.active_endpoint(), scope)
        {
            // A physical CAN session must use its exact opened endpoints;
            // it cannot acquire virtual endpoint permissions. Synthetic
            // Ethernet is a capture-only fixture, not a TX backend.
            if self.physical_sessions.contains_key(&session)
                || !matches!(self.sessions.get(&session), Some(StartedProvider::Can(_)))
            {
                return Err(ErrorKind::InvalidScope.into());
            }
        }
        if let (Some(TxEndpoint::Physical(physical)), Scope::Session(session)) =
            (permission.active_endpoint(), scope)
        {
            // The endpoint must be one this exact session was opened with,
            // including its transmit-capable flag.
            if !self
                .session_endpoints
                .get(&session)
                .is_some_and(|opened| opened.contains(&physical))
            {
                return Err(ErrorKind::InvalidScope.into());
            }
        }
        let client = self
            .clients
            .get_mut(&client)
            .ok_or(ErrorKind::UnknownClient)?;
        client.check_live(Instant::now())?;
        if !client.allows_scope(scope) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        // Capture control belongs to the measurement owner, including when
        // a plugin uses a project-scoped client rather than a live adapter.
        if client.origin == Origin::Plugin
            && matches!(
                permission,
                Permission::StartCapture(_)
                    | Permission::StartPhysical(_)
                    | Permission::StopCapture
            )
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if client.plugin_measurement.is_some()
            && !matches!(
                permission,
                Permission::Discover | Permission::ReadHealth | Permission::ReceiveCapture(_)
            )
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if let Some(endpoint) = permission.active_endpoint() {
            // DEV-DEC-021: untrusted extension and AI clients never hold
            // active-operation approvals in v1, and a listen-only endpoint
            // can never be approved.
            if !client.origin.may_hold_active_approval() {
                return Err(ErrorKind::PermissionDenied.into());
            }
            if !endpoint.is_transmit_capable() {
                return Err(ErrorKind::InvalidScope.into());
            }
            if !client.active_since.contains_key(&(scope, permission))
                && client.active_since.len() >= MAX_APPROVALS_PER_CLIENT
            {
                return Err(ErrorKind::LimitReached.into());
            }
            client
                .active_since
                .entry((scope, permission))
                .or_insert_with(Instant::now);
        }
        client.grants.insert((scope, permission));
        Ok(())
    }

    /// Owner-only: removes one grant immediately.
    pub fn revoke(&mut self, client: ClientHandle, scope: Scope, permission: Permission) {
        let outcome = if self.clients.contains_key(&client) {
            self.revoke_active(RevokeReason::Explicit, |c, s, p| {
                c == client && s == scope && p == permission
            });
            if let Some(entry) = self.clients.get_mut(&client) {
                entry.grants.remove(&(scope, permission));
            }
            self.operations.cancel_matching(|op| {
                op.client == client && op.scope == scope && op.permission == permission
            });
            self.operations.clear_results(|op| {
                op.client == client && op.scope == scope && op.permission == permission
            });
            Ok(())
        } else {
            Err(ErrorKind::UnknownClient)
        };
        self.owner_audit(
            Some(client),
            AuditAction::Revoke(scope, permission),
            None,
            outcome,
        );
    }

    /// Owner-only: revokes all access without stopping independently owned capture.
    pub fn disconnect(&mut self, client: ClientHandle) {
        let origin = self.clients.get(&client).map(|entry| entry.origin);
        self.revoke_active(RevokeReason::ClientDisconnected, |c, _, _| c == client);
        self.operations.cancel_matching(|op| op.client == client);
        self.operations.forget_matching(|op| op.client == client);
        let outcome = if self.clients.remove(&client).is_some() {
            Ok(())
        } else {
            Err(ErrorKind::UnknownClient)
        };
        self.audit_owner_entry(Some(client), origin, AuditAction::Disconnect, None, outcome);
    }

    /// Owner-only: fences all sessions and invalidates all clients of this project.
    pub fn close_project(&mut self, project: ProjectHandle) {
        let outcome = if self.projects.contains_key(&project) {
            Ok(())
        } else {
            Err(ErrorKind::StaleHandle)
        };
        if outcome.is_ok() {
            self.revoke_active(RevokeReason::ProjectClosed, |_, scope, _| {
                scope.project() == project
            });
            self.disarm_project(project);
            self.operations
                .cancel_matching(|op| op.scope.project() == project);
            self.operations
                .forget_matching(|op| op.scope.project() == project);
        }
        self.clients.retain(|_, client| client.project != project);
        let mut closing: Vec<SessionHandle> = self
            .sessions
            .keys()
            .copied()
            .filter(|handle| handle.project == project)
            .collect();
        closing.sort_by_key(|handle| handle.generation.get());
        for handle in closing.into_iter().rev() {
            if let Some(session) = self.sessions.remove(&handle) {
                self.release_physical(handle);
                stop_provider(&session);
            }
        }
        self.session_endpoints.retain(|h, _| h.project != project);
        self.projects.remove(&project);
        self.owner_audit(None, AuditAction::CloseProject(project), None, outcome);
    }

    /// Owner-only: stops an exact session even if every client grant expired.
    ///
    /// The same invalidation is used by authorized stop commands. A safety
    /// stop does not require the presence of a connected client. The stop is
    /// recorded in the owner audit ring.
    pub fn stop_capture(
        &mut self,
        handle: SessionHandle,
    ) -> Result<Arc<SessionStatus>, ServiceError> {
        let result = self.stop_session(handle);
        self.owner_audit(
            None,
            AuditAction::OwnerStop(handle),
            Some(handle),
            result.as_ref().map(|_| ()).map_err(ServiceError::kind),
        );
        result
    }

    fn stop_session(&mut self, handle: SessionHandle) -> Result<Arc<SessionStatus>, ServiceError> {
        let session = self
            .sessions
            .remove(&handle)
            .ok_or(ErrorKind::StaleHandle)?;
        // Fence measurement-bound clients before any potentially blocking
        // provider teardown. Offline and other measurement clients survive.
        let mut retiring: Vec<_> = self
            .clients
            .iter()
            .filter_map(|(&client, entry)| {
                (entry.plugin_measurement == Some(handle)).then_some(client)
            })
            .collect();
        retiring.sort_by_key(|client| client.0);
        for client in retiring.into_iter().rev() {
            self.disconnect_plugin(client);
        }
        self.release_physical(handle);
        let status = stop_provider(&session);
        self.session_endpoints.remove(&handle);
        self.revoke_active(RevokeReason::SessionStopped, |_, scope, _| {
            scope == Scope::Session(handle)
        });
        self.disarm_session(handle);
        self.operations
            .cancel_matching(|op| op.scope == Scope::Session(handle));
        // Finished read operations also lose their session-scoped grants.
        // Keep terminal status for diagnostics, but never retain the payload.
        self.operations
            .clear_results(|op| op.scope == Scope::Session(handle));
        for client in self.clients.values_mut() {
            client
                .grants
                .retain(|(scope, _)| *scope != Scope::Session(handle));
        }
        Ok(status)
    }

    /// Owner-only: wires trusted capture producers/subscribers to a live session.
    ///
    /// Never expose this reference to external clients or untrusted scripts.
    /// The typed session itself fences late inputs on shutdown.
    #[must_use]
    pub fn capture(&self, handle: SessionHandle) -> Option<&StartedProvider> {
        self.sessions.get(&handle)
    }

    /// Dispatches a client command. The caller binding must be supplied by the
    /// trusted host, never decoded from an untrusted request body.
    ///
    /// Authorization and effects run in the same exclusive owner call. There
    /// is no reusable authorization token for a later mutation.
    pub fn dispatch(
        &mut self,
        client: ClientHandle,
        version: u16,
        command: Command,
    ) -> Result<Reply, ServiceError> {
        let origin = self.clients.get(&client).map(|client| client.origin);
        let result = self.dispatch_inner(client, version, command);
        let session = match (&result, command.scope()) {
            (Ok(Reply::Started(handle)), _) => Some(*handle),
            (_, Scope::Session(handle)) => Some(handle),
            _ => None,
        };
        // Rejected and routine read-only commands cannot evict owner or
        // accepted mutating entries.
        // No-op safety commands (nothing was armed) are routine, and a
        // repeated identical no-op is counted instead of recorded, so an
        // unthrottled safety flood cannot evict owner records.
        let noop_safety = matches!(
            &result,
            Ok(Reply::TxDisarmed { count: 0 } | Reply::TxStopped { count: 0 })
        );
        if noop_safety && self.noop_seen.contains(&(client, command)) {
            self.audit_deduped = self.audit_deduped.saturating_add(1);
            return result;
        }
        let mut seen = if noop_safety {
            std::mem::take(&mut self.noop_seen)
        } else {
            Vec::new()
        };
        let ring = if result.is_err() {
            AuditRing::Rejected
        } else if command.descriptor().mutates && !noop_safety {
            AuditRing::Control
        } else {
            AuditRing::Routine
        };
        self.record(
            ring,
            Some(client),
            origin,
            version,
            AuditAction::Command(command),
            session,
            result.as_ref().map(|_| ()).map_err(ServiceError::kind),
        );
        if noop_safety {
            // Remember this no-op until any other audit record arrives.
            if seen.len() < 16 {
                seen.push((client, command));
            }
            self.noop_seen = seen;
        }
        result
    }

    /// Number of repeated no-op safety commands counted instead of recorded.
    #[must_use]
    pub const fn audit_deduped(&self) -> u64 {
        self.audit_deduped
    }

    /// Owner-only: reads retained audit records in chronological order across
    /// all three rings.
    pub fn audit(&self) -> impl Iterator<Item = &AuditEntry> {
        let mut rings = [
            self.audit.iter().peekable(),
            self.audit_routine.iter().peekable(),
            self.audit_rejected.iter().peekable(),
        ];
        std::iter::from_fn(move || {
            let next = (0..rings.len())
                .filter_map(|i| rings[i].peek().map(|e| (e.seq, i)))
                .min()?;
            rings[next.1].next()
        })
    }

    /// Owner-only: the newest `max` retained records of one ring, oldest
    /// first. Bounded by the ring size; read-only and unaudited.
    #[must_use]
    pub fn audit_tail(&self, ring: AuditRing, max: usize) -> Vec<AuditEntry> {
        let ring = match ring {
            AuditRing::Control => &self.audit,
            AuditRing::Routine => &self.audit_routine,
            AuditRing::Rejected => &self.audit_rejected,
        };
        ring.iter()
            .skip(ring.len().saturating_sub(max))
            .copied()
            .collect()
    }

    /// Owner-only: summaries of every connected client with its limits, in
    /// handle order (at most 128).
    #[must_use]
    pub fn client_summaries(&self) -> Vec<ClientSummary> {
        let now = Instant::now();
        let mut list: Vec<ClientSummary> = self
            .clients
            .iter()
            .map(|(&client, entry)| ClientSummary {
                client,
                project: entry.project,
                origin: entry.origin,
                plugin_measurement: entry.plugin_measurement,
                limits: entry.limits,
                expires_in: entry.expires_at.saturating_duration_since(now),
                grants: entry.grants.len(),
            })
            .collect();
        list.sort_by_key(|summary| summary.client.0);
        list
    }

    /// Number of overwritten audit records in all rings, not hidden.
    #[must_use]
    pub const fn audit_dropped(&self) -> u64 {
        self.audit_dropped
            .saturating_add(self.audit_dropped_routine)
            .saturating_add(self.audit_dropped_rejected)
    }

    /// Overwritten routine read-only command records.
    #[must_use]
    pub const fn audit_dropped_routine(&self) -> u64 {
        self.audit_dropped_routine
    }

    /// Overwritten owner and accepted mutating records (control ring).
    #[must_use]
    pub const fn audit_dropped_accepted(&self) -> u64 {
        self.audit_dropped
    }

    /// Overwritten rejected-command records.
    #[must_use]
    pub const fn audit_dropped_rejected(&self) -> u64 {
        self.audit_dropped_rejected
    }

    fn owner_audit(
        &mut self,
        client: Option<ClientHandle>,
        action: AuditAction,
        session: Option<SessionHandle>,
        outcome: Result<(), ErrorKind>,
    ) {
        let origin = client.and_then(|c| self.clients.get(&c).map(|entry| entry.origin));
        self.audit_owner_entry(client, origin, action, session, outcome);
    }

    fn audit_owner_entry(
        &mut self,
        client: Option<ClientHandle>,
        origin: Option<Origin>,
        action: AuditAction,
        session: Option<SessionHandle>,
        outcome: Result<(), ErrorKind>,
    ) {
        self.record(
            AuditRing::Control,
            client,
            origin,
            SERVICE_VERSION,
            action,
            session,
            outcome,
        );
    }

    #[allow(clippy::too_many_arguments)] // Flat audit record fields, internal helper.
    fn record(
        &mut self,
        ring: AuditRing,
        client: Option<ClientHandle>,
        origin: Option<Origin>,
        version: u16,
        action: AuditAction,
        session: Option<SessionHandle>,
        outcome: Result<(), ErrorKind>,
    ) {
        self.noop_seen.clear();
        self.audit_seq = self.audit_seq.saturating_add(1);
        let entry = AuditEntry {
            seq: self.audit_seq,
            client,
            origin,
            version,
            action,
            session,
            outcome,
        };
        match ring {
            AuditRing::Control => push_ring(&mut self.audit, &mut self.audit_dropped, entry),
            AuditRing::Routine => push_ring(
                &mut self.audit_routine,
                &mut self.audit_dropped_routine,
                entry,
            ),
            AuditRing::Rejected => push_ring(
                &mut self.audit_rejected,
                &mut self.audit_dropped_rejected,
                entry,
            ),
        }
    }

    fn validate_scope(&self, scope: Scope) -> Result<(), ServiceError> {
        if !self.projects.contains_key(&scope.project()) {
            return Err(ErrorKind::StaleHandle.into());
        }
        if let Scope::Session(session) = scope {
            if !self.sessions.contains_key(&session) {
                return Err(ErrorKind::StaleHandle.into());
            }
        }
        Ok(())
    }

    fn dispatch_inner(
        &mut self,
        client: ClientHandle,
        version: u16,
        command: Command,
    ) -> Result<Reply, ServiceError> {
        if version != SERVICE_VERSION {
            return Err(ErrorKind::IncompatibleVersion.into());
        }
        let now = Instant::now();
        self.sweep(now);
        let scope = command.scope();
        let handle = client;
        let client = self
            .clients
            .get_mut(&handle)
            .ok_or(ErrorKind::UnknownClient)?;
        client.check_live(now)?;
        // Do not leak whether a handle belonging to another project is live.
        if client.project != scope.project()
            || (!command.is_safety() && !client.allows_scope(scope))
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
        // Disarm and stop-all are never throttled.
        if !command.is_safety() {
            client.rate.take(client.limits, now)?;
        }
        let origin = client.origin;
        match command {
            // A stopped session is already disarmed; disarm stays idempotent.
            Command::DisarmTransmit { .. } => {
                if !self.projects.contains_key(&scope.project()) {
                    return Err(ErrorKind::StaleHandle.into());
                }
            }
            _ => self.validate_scope(scope)?,
        }
        let client = self.clients.get(&handle).ok_or(ErrorKind::UnknownClient)?;
        let granted = match command {
            // One explicit grant per endpoint; none implies another. The
            // descriptor below is only a summary (first endpoint).
            Command::StartPhysical { selection, .. } => selection.endpoints().iter().all(|e| {
                client
                    .grants
                    .contains(&(scope, Permission::StartPhysical(*e)))
            }),
            // Safety commands need no grant: they cannot be lost.
            Command::DisarmTransmit { .. } | Command::StopAllTx(_) => true,
            _ => client
                .grants
                .contains(&(scope, command.descriptor().permission)),
        };
        if !granted {
            return Err(ErrorKind::PermissionDenied.into());
        }

        match command {
            Command::Discover(_) => Ok(Reply::Providers(self.providers.discover().collect())),
            Command::DiscoverHardware(project) => {
                let provider = self.hardware.as_ref().ok_or(ErrorKind::Unavailable)?;
                // The host enumeration is contained like the other hooks.
                let found = catch_unwind(AssertUnwindSafe(|| {
                    provider.discover(project, MAX_DISCOVERED_ENDPOINTS.saturating_add(1))
                }));
                match found {
                    Ok(Ok(endpoints)) => Ok(Reply::Hardware(hardware::bound_report(endpoints))),
                    Ok(Err(error)) => Err(ServiceError::Host(error)),
                    Err(_) => {
                        self.record(
                            AuditRing::Rejected,
                            None,
                            None,
                            SERVICE_VERSION,
                            AuditAction::HostFault,
                            None,
                            Err(ErrorKind::ProviderFailure),
                        );
                        Err(ServiceError::Host(HostError(
                            "hardware discovery panicked".into(),
                        )))
                    }
                }
            }
            Command::StartCapture { project, provider } => {
                if self.sessions.len() == MAX_SESSIONS {
                    return Err(ErrorKind::LimitReached.into());
                }
                let sources = self.projects.get(&project).ok_or(ErrorKind::StaleHandle)?;
                let session = self
                    .providers
                    .start(
                        provider,
                        CONTRACT_VERSION,
                        self.config,
                        match provider {
                            ProviderId::VirtualCan => self.budget.clone(),
                            ProviderId::SyntheticEthernet => self.synthetic_ethernet_budget.clone(),
                        },
                        sources,
                    )
                    .map_err(ServiceError::Provider)?;
                let generation = match &session {
                    StartedProvider::Can(session) => session.input().generation(),
                    StartedProvider::Ethernet(session) => session.input().generation(),
                };
                let handle = SessionHandle {
                    project,
                    generation,
                };
                self.sessions.insert(handle, session);
                Ok(Reply::Started(handle))
            }
            Command::StartPhysical { project, selection } => {
                if self.sessions.len() == MAX_SESSIONS {
                    return Err(ErrorKind::LimitReached.into());
                }
                // The exclusive service call serializes admission and registration.
                // Check the whole selection before invoking any backend hook.
                if self.session_endpoints.values().flatten().any(|active| {
                    selection
                        .endpoints()
                        .iter()
                        .any(|requested| requested.resource_key() == active.resource_key())
                }) {
                    return Err(ErrorKind::ResourceBusy.into());
                }
                let first = selection.first();
                let starter = self
                    .physical
                    .get(first.backend)
                    .filter(|starter| starter.transport() == first.transport)
                    .ok_or(ErrorKind::Unavailable)?;
                let sources = self.projects.get(&project).ok_or(ErrorKind::StaleHandle)?;
                let session = starter
                    .start(PhysicalStartRequest {
                        config: self.config,
                        budget: self.budget.clone(),
                        sources,
                        endpoints: selection.endpoints(),
                    })
                    .map_err(ServiceError::Physical)?;
                let (generation, transport) = match &session {
                    StartedProvider::Can(session) => (session.input().generation(), Transport::Can),
                    StartedProvider::Ethernet(session) => {
                        (session.input().generation(), Transport::Ethernet)
                    }
                };
                if transport != first.transport {
                    // The backend opened handles in `start`: release them
                    // before the typed session stops, as on every stop path.
                    starter.release(SessionHandle {
                        project,
                        generation,
                    });
                    stop_provider(&session);
                    return Err(ErrorKind::ProviderFailure.into());
                }
                let handle = SessionHandle {
                    project,
                    generation,
                };
                self.sessions.insert(handle, session);
                self.physical_sessions.insert(handle, first.backend);
                self.session_endpoints
                    .insert(handle, selection.endpoints().to_vec());
                Ok(Reply::Started(handle))
            }
            Command::ReadHealth(handle) => {
                let session = self.sessions.get(&handle).ok_or(ErrorKind::StaleHandle)?;
                let status = match session {
                    StartedProvider::Can(session) => session.status(),
                    StartedProvider::Ethernet(session) => session.status(),
                };
                Ok(Reply::Health(status))
            }
            Command::StopCapture(handle) => self.stop_session(handle).map(Reply::Stopped),
            Command::QueryTrace { session, query } => {
                let max = query::validate_query(query)?;
                let provider = self.trace.as_ref().ok_or(ErrorKind::Unavailable)?;
                let rows = provider
                    .query(session, query, max.saturating_add(1))
                    .map_err(ServiceError::Host)?;
                Ok(Reply::Trace(query::bound_page(session, query, rows, max)))
            }
            Command::ProjectInfo(project) => {
                let provider = self.project_info.as_ref().ok_or(ErrorKind::Unavailable)?;
                let mut details = provider.project_info(project).map_err(ServiceError::Host)?;
                let mut truncated = query::bounded_text(&mut details.name);
                if details.resources.len() > MAX_PROJECT_RESOURCES {
                    details.resources.truncate(MAX_PROJECT_RESOURCES);
                    truncated = true;
                }
                for resource in &mut details.resources {
                    truncated |= query::bounded_text(&mut resource.kind);
                    truncated |= query::bounded_text(&mut resource.path);
                }
                let mut sessions: Vec<SessionHandle> = self
                    .sessions
                    .keys()
                    .copied()
                    .filter(|handle| handle.project == project)
                    .collect();
                sessions.sort_by_key(|handle| handle.generation.get());
                Ok(Reply::Project(ProjectReport {
                    project,
                    name: details.name,
                    resources: details.resources,
                    truncated,
                    sources: self.projects.get(&project).cloned().unwrap_or_default(),
                    sessions,
                }))
            }
            Command::ArmTransmit { session, endpoint } => {
                // Defence in depth: the grant itself is already refused for
                // these client kinds.
                if !origin.may_hold_active_approval() || !endpoint.is_transmit_capable() {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                if self.armed.contains_key(&(session, endpoint)) {
                    return Ok(Reply::TxArmed { changed: false });
                }
                if self.armed.len() >= MAX_ARMED {
                    return Err(ErrorKind::LimitReached.into());
                }
                let request = TxArmRequest {
                    client: handle,
                    origin,
                    session,
                    endpoint,
                };
                match self.hook(|authority| authority.arm(request)) {
                    None => return Err(ErrorKind::Unavailable.into()),
                    Some(Ok(Ok(()))) => {}
                    Some(failure) => {
                        // Compensate: the host may have applied part of the
                        // arm before failing, so make sure it is disarmed.
                        self.hook(|authority| authority.disarm(session, endpoint));
                        let error = match failure {
                            Ok(Err(error)) | Err(error) => error,
                            Ok(Ok(())) => unreachable!("handled above"),
                        };
                        return Err(ServiceError::Host(error));
                    }
                }
                self.armed
                    .insert((session, endpoint), ArmRecord { client: handle });
                Ok(Reply::TxArmed { changed: true })
            }
            Command::DisarmTransmit { session, endpoint } => {
                // A stopped generation is already disarmed. Do not send a
                // stale request to a backend that may have reopened the port.
                if !self.sessions.contains_key(&session) {
                    return Ok(Reply::TxDisarmed { count: 0 });
                }
                let was_armed = self.disarm_endpoint(session, endpoint);
                Ok(Reply::TxDisarmed {
                    count: usize::from(was_armed),
                })
            }
            Command::StopAllTx(project) => Ok(Reply::TxStopped {
                count: self.disarm_project(project),
            }),
        }
    }

    /// Tells the starting backend that its session ends (device close).
    fn release_physical(&mut self, handle: SessionHandle) {
        if let Some(backend) = self.physical_sessions.remove(&handle) {
            if let Some(starter) = self.physical.get(backend) {
                starter.release(handle);
            }
        }
    }

    /// Read-only dispatch-time check that `client` still holds the exact
    /// approval for `permission` in `session`: the client is live, the session
    /// generation is current, the grant exists and, for every active
    /// permission except arming itself, the endpoint is armed.
    ///
    /// It changes no state and writes no audit record, so a host may call it
    /// before every emission of an already authorized job (sequence step,
    /// trigger start) without evicting control records. It is not an
    /// authorization token: the approval can be revoked right after.
    ///
    /// # Errors
    ///
    /// The category of the first failed check (`UnknownClient`,
    /// `ExpiredClient`, `StaleHandle`, `PermissionDenied`, `InvalidScope`).
    pub fn verify_approval(
        &self,
        client: ClientHandle,
        session: SessionHandle,
        permission: Permission,
    ) -> Result<(), ServiceError> {
        self.authorize_operation(client, Scope::Session(session), permission)
            .map_err(ServiceError::from)
    }

    /// Owner-only: registers the host arming hook. There is no other arming
    /// path for entry points that adopt the service.
    pub fn set_tx_authority(&mut self, authority: Box<dyn TxAuthority>) {
        self.authority = Some(authority);
    }

    /// Owner-only: registers the host trace reader.
    pub fn set_trace_provider(&mut self, provider: Box<dyn TraceProvider>) {
        self.trace = Some(provider);
    }

    /// Owner-only: registers the host hardware enumeration. It is read-only
    /// by contract and never opens a channel for transmission.
    pub fn set_hardware_discovery(&mut self, provider: Box<dyn HardwareDiscovery>) {
        self.hardware = Some(provider);
    }

    /// Owner-only: registers the host project-facts provider.
    pub fn set_project_info_provider(&mut self, provider: Box<dyn ProjectInfoProvider>) {
        self.project_info = Some(provider);
    }

    /// Owner-only: unconditional stop of all transmission of a project, even
    /// without any connected client. Audited; returns the endpoints disarmed.
    pub fn stop_all_tx(&mut self, project: ProjectHandle) -> usize {
        let count = self.disarm_project(project);
        self.audit_owner_entry(
            None,
            None,
            AuditAction::OwnerStopAllTx(project),
            None,
            Ok(()),
        );
        count
    }

    /// Owner-only: records a completed host-side measurement Stop all.
    ///
    /// The host must first cancel its scheduler jobs and withdraw unclaimed
    /// adapter requests. Ordinary endpoint readiness is retained; protected
    /// operation approvals and in-flight active operations are cancelled.
    /// Unlike `stop_all_tx`, this does not restore or establish readiness.
    pub fn stop_measurement_tx_jobs(&mut self, session: SessionHandle) {
        let scope = Scope::Session(session);
        self.revoke_active(RevokeReason::StopAll, |_, granted_scope, permission| {
            granted_scope == scope
                && permission.is_active()
                && !matches!(
                    permission,
                    Permission::ArmTransmit(_) | Permission::Transmit(_)
                )
        });
        self.operations
            .cancel_matching(|op| op.scope == scope && op.permission.is_active());
        self.audit_owner_entry(
            None,
            None,
            AuditAction::OwnerStopAllTx(session.project),
            Some(session),
            Ok(()),
        );
    }

    /// Owner-only: withdraws the `Transmit` approvals of every script client
    /// of `session`. A free-running script would otherwise continue to send
    /// after a Stop all; only a newly started script receives an approval.
    pub fn revoke_script_transmit(&mut self, session: SessionHandle) {
        let scripts: Vec<ClientHandle> = self
            .clients
            .iter()
            .filter(|(_, client)| client.origin == Origin::Script)
            .map(|(&handle, _)| handle)
            .collect();
        let scope = Scope::Session(session);
        self.revoke_active(RevokeReason::StopAll, |client, granted, permission| {
            granted == scope
                && matches!(permission, Permission::Transmit(_))
                && scripts.contains(&client)
        });
    }

    /// Owner-only: revokes the approvals and armed state of expired or
    /// revoked clients. Dispatch and connect call this too; the host should
    /// also call it periodically so an idle expired client cannot stay armed.
    pub fn sweep_expired(&mut self) {
        self.sweep(Instant::now());
    }

    /// Owner-only: lists every live active-operation approval, oldest first.
    /// The listing is read from in-memory state only and is never persisted.
    #[must_use]
    pub fn active_approvals(&self) -> Vec<ApprovalInfo> {
        let mut list = Vec::new();
        for (&handle, client) in &self.clients {
            for (&(scope, permission), &since) in &client.active_since {
                if let (Scope::Session(session), Some(endpoint)) =
                    (scope, permission.active_endpoint())
                {
                    list.push(ApprovalInfo {
                        client: handle,
                        origin: client.origin,
                        session,
                        generation: session.generation(),
                        endpoint,
                        permission,
                        since,
                        armed: self.armed.contains_key(&(session, endpoint)),
                    });
                }
            }
        }
        list.sort_by_key(|info| (info.since, info.client.0, info.session.generation.get()));
        list
    }

    /// Endpoints currently armed in one session.
    #[must_use]
    pub fn armed_endpoints(&self, session: SessionHandle) -> Vec<TxEndpoint> {
        self.armed
            .keys()
            .filter(|(s, _)| *s == session)
            .map(|(_, e)| *e)
            .collect()
    }

    /// Runs one host hook. A panic is contained, audited and reported as a
    /// host error; it can never unwind through the service. `None` means no
    /// authority is installed.
    fn hook<R>(
        &mut self,
        call: impl FnOnce(&mut dyn TxAuthority) -> R,
    ) -> Option<Result<R, HostError>> {
        let authority = self.authority.as_mut()?;
        match catch_unwind(AssertUnwindSafe(|| call(&mut **authority))) {
            Ok(value) => Some(Ok(value)),
            Err(_) => {
                self.record(
                    AuditRing::Rejected,
                    None,
                    None,
                    SERVICE_VERSION,
                    AuditAction::HostFault,
                    None,
                    Err(ErrorKind::ProviderFailure),
                );
                Some(Err(HostError("host hook panicked".into())))
            }
        }
    }

    fn disarm_endpoint(&mut self, session: SessionHandle, endpoint: TxEndpoint) -> bool {
        // Clear all service state first; only then tell the host. Disarming
        // always notifies the host, even for an endpoint the service did not
        // know: it must fail safe.
        let was_armed = self.armed.remove(&(session, endpoint)).is_some();
        self.revoke_active(RevokeReason::Disarmed, |_, scope, permission| {
            scope == Scope::Session(session) && permission.active_endpoint() == Some(endpoint)
        });
        self.operations.cancel_matching(|op| {
            op.scope == Scope::Session(session) && op.permission.active_endpoint() == Some(endpoint)
        });
        self.hook(|authority| authority.disarm(session, endpoint));
        was_armed
    }

    fn disarm_session(&mut self, session: SessionHandle) {
        let endpoints = self.armed_endpoints(session);
        for endpoint in endpoints {
            self.disarm_endpoint(session, endpoint);
        }
    }

    fn disarm_project(&mut self, project: ProjectHandle) -> usize {
        let count = self
            .armed
            .keys()
            .filter(|(s, _)| s.project == project)
            .count();
        self.armed.retain(|(s, _), _| s.project != project);
        self.revoke_active(RevokeReason::StopAll, |_, scope, permission| {
            scope.project() == project && permission.is_active()
        });
        self.operations
            .cancel_matching(|op| op.scope.project() == project && op.permission.is_active());
        self.hook(|authority| authority.stop_all(project));
        count
    }

    /// Removes matching active approvals, disarms endpoints armed under them,
    /// cancels the matching client's operations on that endpoint and audits
    /// every automatic revocation.
    fn revoke_active(
        &mut self,
        reason: RevokeReason,
        matches: impl Fn(ClientHandle, Scope, Permission) -> bool,
    ) {
        let mut removed = Vec::new();
        for (&handle, client) in &mut self.clients {
            let hits: Vec<(Scope, Permission)> = client
                .active_since
                .keys()
                .copied()
                .filter(|&(scope, permission)| matches(handle, scope, permission))
                .collect();
            for key in hits {
                client.active_since.remove(&key);
                client.grants.remove(&key);
                removed.push((handle, client.origin, key.0, key.1));
            }
        }
        removed.sort_by_key(|(client, ..)| client.0);
        let mut hooks = Vec::new();
        for (client, origin, scope, permission) in removed {
            let (Scope::Session(session), Some(endpoint)) = (scope, permission.active_endpoint())
            else {
                continue;
            };
            if matches!(permission, Permission::ArmTransmit(_))
                && self
                    .armed
                    .get(&(session, endpoint))
                    .is_some_and(|record| record.client == client)
            {
                self.armed.remove(&(session, endpoint));
                hooks.push((session, endpoint));
            }
            self.operations.cancel_matching(|op| {
                op.client == client
                    && op.scope == scope
                    && op.permission.active_endpoint() == Some(endpoint)
            });
            self.operations.clear_results(|op| {
                op.client == client
                    && op.scope == scope
                    && op.permission.active_endpoint() == Some(endpoint)
            });
            if reason != RevokeReason::Explicit {
                self.record(
                    AuditRing::Control,
                    Some(client),
                    Some(origin),
                    SERVICE_VERSION,
                    AuditAction::ApprovalRevoked {
                        session,
                        endpoint,
                        reason,
                    },
                    Some(session),
                    Ok(()),
                );
            }
        }
        // A lost readiness owner invalidates every client's outstanding
        // active operation on that endpoint, not only the owner's operations.
        // Never allow an old ticket or result to survive a later re-arm.
        for (session, endpoint) in hooks {
            let affected = |op: &OperationStatus| {
                op.scope == Scope::Session(session)
                    && op.permission.active_endpoint() == Some(endpoint)
            };
            self.operations.cancel_matching(affected);
            self.operations.clear_results(affected);
            self.hook(|authority| authority.disarm(session, endpoint));
        }
    }

    /// Revokes everything held by expired or revoked clients and every
    /// approval bound to a session generation that no longer exists.
    fn sweep(&mut self, now: Instant) {
        let dead: HashSet<ClientHandle> = self
            .clients
            .iter()
            .filter(|(_, client)| client.check_live(now).is_err())
            .map(|(&handle, _)| handle)
            .collect();
        if !dead.is_empty() {
            self.revoke_active(RevokeReason::ClientExpired, |c, _, _| dead.contains(&c));
            self.operations
                .cancel_matching(|op| dead.contains(&op.client));
            // Expired clients keep no stored results.
            self.operations
                .forget_matching(|op| dead.contains(&op.client));
        }
        let sessions = &self.sessions;
        let has_stale = self.clients.values().any(|client| {
            client
                .active_since
                .keys()
                .any(|(scope, _)| matches!(scope, Scope::Session(s) if !sessions.contains_key(s)))
        });
        if has_stale {
            let live: HashSet<SessionHandle> = self.sessions.keys().copied().collect();
            self.revoke_active(
                RevokeReason::StaleGeneration,
                |_, scope, _| matches!(scope, Scope::Session(s) if !live.contains(&s)),
            );
        }
        let stale: Vec<(SessionHandle, TxEndpoint)> = self
            .armed
            .keys()
            .filter(|(s, _)| !self.sessions.contains_key(s))
            .copied()
            .collect();
        for (session, endpoint) in stale {
            self.disarm_endpoint(session, endpoint);
        }
    }

    // ---- Asynchronous operations -------------------------------------

    /// Re-checks everything an operation depends on: live client, live exact
    /// scope generation, the exact grant, and for active operations the
    /// origin rule and the armed endpoint.
    fn authorize_operation(
        &self,
        client: ClientHandle,
        scope: Scope,
        permission: Permission,
    ) -> Result<(), ErrorKind> {
        let now = Instant::now();
        let entry = self.clients.get(&client).ok_or(ErrorKind::UnknownClient)?;
        entry.check_live(now)?;
        if !entry.allows_scope(scope) {
            return Err(ErrorKind::PermissionDenied);
        }
        self.validate_scope(scope).map_err(|e| e.kind())?;
        if !scope.allows(permission) {
            return Err(ErrorKind::InvalidScope);
        }
        if !entry.grants.contains(&(scope, permission)) {
            return Err(ErrorKind::PermissionDenied);
        }
        if let (Some(endpoint), Scope::Session(session)) = (permission.active_endpoint(), scope) {
            if !entry.origin.may_hold_active_approval() {
                return Err(ErrorKind::PermissionDenied);
            }
            if !matches!(permission, Permission::ArmTransmit(_)) {
                let record = self
                    .armed
                    .get(&(session, endpoint))
                    .ok_or(ErrorKind::PermissionDenied)?;
                // Read-only checks cannot sweep expired clients. Validate the
                // readiness owner directly, even before the next worker sweep.
                let owner = self
                    .clients
                    .get(&record.client)
                    .ok_or(ErrorKind::PermissionDenied)?;
                if owner.check_live(now).is_err()
                    || !owner
                        .grants
                        .contains(&(scope, Permission::ArmTransmit(endpoint)))
                {
                    return Err(ErrorKind::PermissionDenied);
                }
            }
        }
        Ok(())
    }

    /// Accepts a new asynchronous operation bound to the exact scope and
    /// permission. Counts against the client's command rate and its
    /// in-flight limit. The operation starts `Pending`.
    pub fn begin_operation(
        &mut self,
        client: ClientHandle,
        version: u16,
        scope: Scope,
        permission: Permission,
    ) -> Result<OperationId, ServiceError> {
        let origin = self.clients.get(&client).map(|entry| entry.origin);
        let result = self.begin_operation_inner(client, version, scope, permission);
        let session = match scope {
            Scope::Session(handle) => Some(handle),
            Scope::Project(_) => None,
        };
        let (action, ring, outcome) = match &result {
            Ok(id) => (
                AuditAction::Operation(*id, OperationEvent::Begin),
                AuditRing::Routine,
                Ok(()),
            ),
            // No id exists yet; the refusal names the exact scope and permission.
            Err(error) => (
                AuditAction::OperationRefused(scope, permission),
                AuditRing::Rejected,
                Err(error.kind()),
            ),
        };
        self.record(
            ring,
            Some(client),
            origin,
            version,
            action,
            session,
            outcome,
        );
        result
    }

    fn begin_operation_inner(
        &mut self,
        client: ClientHandle,
        version: u16,
        scope: Scope,
        permission: Permission,
    ) -> Result<OperationId, ServiceError> {
        if version != SERVICE_VERSION {
            return Err(ErrorKind::IncompatibleVersion.into());
        }
        let now = Instant::now();
        self.sweep(now);
        let entry = self
            .clients
            .get_mut(&client)
            .ok_or(ErrorKind::UnknownClient)?;
        entry.check_live(now)?;
        entry.rate.take(entry.limits, now)?;
        let max = entry.limits.max_in_flight;
        self.authorize_operation(client, scope, permission)?;
        self.operations.begin(client, scope, permission, max)
    }

    /// Dispatches a pending operation to its worker. Authorization is checked
    /// again here, so a revoked approval rejects the dispatch and cancels it.
    pub fn start_operation(
        &mut self,
        client: ClientHandle,
        id: OperationId,
    ) -> Result<(), ServiceError> {
        self.sweep(Instant::now());
        let op = self
            .operations
            .get(id)
            .filter(|op| op.client == client)
            .ok_or(ErrorKind::StaleHandle)?;
        let (scope, permission, state) = (op.scope, op.permission, op.state);
        let session = match scope {
            Scope::Session(handle) => Some(handle),
            Scope::Project(_) => None,
        };
        let origin = self.clients.get(&client).map(|entry| entry.origin);
        let result = if state == OperationState::Pending {
            self.authorize_operation(client, scope, permission)
        } else if state == OperationState::Cancelled {
            Err(ErrorKind::StaleHandle)
        } else {
            Err(ErrorKind::InvalidScope)
        };
        match result {
            Ok(()) => {
                if let Some(op) = self.operations.get_mut(id) {
                    op.state = OperationState::Running;
                }
                self.record(
                    AuditRing::Routine,
                    Some(client),
                    origin,
                    SERVICE_VERSION,
                    AuditAction::Operation(id, OperationEvent::Dispatch),
                    session,
                    Ok(()),
                );
                Ok(())
            }
            Err(kind) => {
                if state == OperationState::Pending {
                    if let Some(op) = self.operations.get_mut(id) {
                        op.state = OperationState::Cancelled;
                    }
                }
                self.record(
                    AuditRing::Rejected,
                    Some(client),
                    origin,
                    SERVICE_VERSION,
                    AuditAction::Operation(id, OperationEvent::Dispatch),
                    session,
                    Err(kind),
                );
                Err(kind.into())
            }
        }
    }

    /// Host worker: delivers a result. `scope` is the exact scope the worker
    /// was started with. A stale generation, a cancelled operation or a
    /// revoked approval rejects the delivery and the result is dropped.
    pub fn complete_operation(
        &mut self,
        id: OperationId,
        scope: Scope,
        bytes: Vec<u8>,
    ) -> Result<(), ServiceError> {
        self.finish_operation(id, scope, Ok(bytes))
    }

    /// Host worker: reports a failed operation, with the same delivery checks.
    pub fn fail_operation(
        &mut self,
        id: OperationId,
        scope: Scope,
        kind: ErrorKind,
    ) -> Result<(), ServiceError> {
        self.finish_operation(id, scope, Err(kind))
    }

    fn finish_operation(
        &mut self,
        id: OperationId,
        scope: Scope,
        outcome: Result<Vec<u8>, ErrorKind>,
    ) -> Result<(), ServiceError> {
        self.sweep(Instant::now());
        let op = self.operations.get(id).ok_or(ErrorKind::StaleHandle)?;
        let (client, op_scope, permission, state) = (op.client, op.scope, op.permission, op.state);
        let origin = self.clients.get(&client).map(|entry| entry.origin);
        let session = match op_scope {
            Scope::Session(handle) => Some(handle),
            Scope::Project(_) => None,
        };
        let checked = match state {
            OperationState::Running if scope == op_scope => {
                self.authorize_operation(client, op_scope, permission)
            }
            OperationState::Running | OperationState::Cancelled => Err(ErrorKind::StaleHandle),
            _ => Err(ErrorKind::InvalidScope),
        };
        let (event, result) = match (checked, outcome) {
            (Err(kind), _) => {
                if state == OperationState::Running {
                    if let Some(op) = self.operations.get_mut(id) {
                        op.state = OperationState::Cancelled;
                        op.result = None;
                    }
                }
                (OperationEvent::RejectResult, Err(kind))
            }
            (Ok(()), Ok(bytes)) if bytes.len() > MAX_RESULT_BYTES => {
                self.set_operation(id, OperationState::Failed(ErrorKind::LimitReached), None);
                (OperationEvent::RejectResult, Err(ErrorKind::LimitReached))
            }
            (Ok(()), Ok(bytes)) => {
                self.set_operation(
                    id,
                    OperationState::Done,
                    Some(OperationResult { scope, bytes }),
                );
                (OperationEvent::Complete, Ok(()))
            }
            (Ok(()), Err(kind)) => {
                self.set_operation(id, OperationState::Failed(kind), None);
                (OperationEvent::Fail, Ok(()))
            }
        };
        let ring = if result.is_ok() {
            AuditRing::Routine
        } else {
            AuditRing::Rejected
        };
        self.record(
            ring,
            Some(client),
            origin,
            SERVICE_VERSION,
            AuditAction::Operation(id, event),
            session,
            result,
        );
        result.map_err(Into::into)
    }

    fn set_operation(
        &mut self,
        id: OperationId,
        state: OperationState,
        result: Option<OperationResult>,
    ) {
        if let Some(op) = self.operations.get_mut(id) {
            op.state = state;
            op.result = result;
        }
    }

    /// Cancels the client's own non-terminal operation. Needs a live client;
    /// no grant. Failed cancels (unknown or finished) go to the rejected ring.
    pub fn cancel_operation(
        &mut self,
        client: ClientHandle,
        id: OperationId,
    ) -> Result<(), ServiceError> {
        self.sweep(Instant::now());
        let entry = self.clients.get(&client).ok_or(ErrorKind::UnknownClient)?;
        entry.check_live(Instant::now())?;
        let origin = Some(entry.origin);
        let found = self
            .operations
            .get(id)
            .filter(|op| op.client == client)
            .map(|op| op.scope);
        let Some(scope) = found else {
            return Err(ErrorKind::StaleHandle.into());
        };
        let cancelled = self
            .operations
            .cancel_matching(|op| op.id == id && op.client == client)
            > 0;
        let session = match scope {
            Scope::Session(handle) => Some(handle),
            Scope::Project(_) => None,
        };
        self.record(
            if cancelled {
                AuditRing::Routine
            } else {
                AuditRing::Rejected
            },
            Some(client),
            origin,
            SERVICE_VERSION,
            AuditAction::Operation(id, OperationEvent::Cancel),
            session,
            if cancelled {
                Ok(())
            } else {
                Err(ErrorKind::InvalidScope)
            },
        );
        if cancelled {
            Ok(())
        } else {
            Err(ErrorKind::InvalidScope.into())
        }
    }

    /// Reads the status (and tagged result) of the client's own operation.
    /// Needs a live client; results are dropped when approval is revoked.
    pub fn operation_status(
        &self,
        client: ClientHandle,
        id: OperationId,
    ) -> Result<OperationStatus, ServiceError> {
        self.clients
            .get(&client)
            .ok_or(ErrorKind::UnknownClient)?
            .check_live(Instant::now())?;
        let mut status = self
            .operations
            .get(id)
            .filter(|op| op.client == client)
            .cloned()
            .ok_or(ErrorKind::StaleHandle)?;
        // A read-only status call cannot sweep expired readiness owners.
        // Keep terminal metadata, but never expose an unauthorized payload.
        if status.result.is_some()
            && self
                .authorize_operation(client, status.scope, status.permission)
                .is_err()
        {
            status.result = None;
        }
        Ok(status)
    }

    /// Number of retained operation records (bounded by [`MAX_OPERATIONS`]).
    #[must_use]
    pub fn operation_count(&self) -> usize {
        self.operations.len()
    }
}

/// Which audit ring an entry belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditRing {
    Control,
    Routine,
    Rejected,
}

fn push_ring(ring: &mut VecDeque<AuditEntry>, dropped: &mut u64, entry: AuditEntry) {
    if ring.len() == AUDIT_LIMIT {
        ring.pop_front();
        *dropped = dropped.saturating_add(1);
    }
    ring.push_back(entry);
}

fn stop_provider(session: &StartedProvider) -> Arc<SessionStatus> {
    match session {
        StartedProvider::Can(session) => session.stop(),
        StartedProvider::Ethernet(session) => session.stop(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ingest::IngestConfig, session::FlushClock};
    use std::time::Duration;

    #[test]
    fn dropped_plugin_lease_revokes_grants_and_pure_action_preflight() {
        let mut host = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 2, 1).unwrap(),
                flush_after: Duration::from_millis(1),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(4096),
        );
        let project = host.open_project(&[SourceId::new(1)]).unwrap();
        let expiry = Instant::now() + Duration::from_secs(60);
        let (client, lease) = host.connect_plugin(project, expiry).unwrap();
        host.grant(client, Scope::Project(project), Permission::Discover)
            .unwrap();
        assert!(host.validate_plugin_client(project, client).is_ok());
        assert!(host
            .dispatch(client, SERVICE_VERSION, Command::Discover(project))
            .is_ok());
        drop(lease);
        assert_eq!(
            host.validate_plugin_client(project, client),
            Err(ErrorKind::UnknownClient)
        );
        assert_eq!(
            host.dispatch(client, SERVICE_VERSION, Command::Discover(project))
                .unwrap_err()
                .kind(),
            ErrorKind::UnknownClient
        );
        assert_eq!(
            host.grant(client, Scope::Project(project), Permission::Discover)
                .unwrap_err()
                .kind(),
            ErrorKind::UnknownClient
        );
        let (replacement, lease) = host.connect_plugin(project, expiry).unwrap();
        assert_ne!(replacement, client);
        assert!(!host.clients.contains_key(&client));
        host.clients.get_mut(&replacement).unwrap().expires_at = Instant::now();
        assert_eq!(
            host.validate_plugin_client(project, replacement),
            Err(ErrorKind::ExpiredClient)
        );
        drop(lease);
    }

    #[test]
    fn expired_readiness_owner_fences_other_client_before_sweep() {
        let mut host = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 2, 1).unwrap(),
                flush_after: Duration::from_millis(1),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(4096),
        );
        let project = host.open_project(&[SourceId::new(1)]).unwrap();
        let expiry = Instant::now() + Duration::from_secs(60);
        let owner = host.connect(project, Origin::Gui, expiry).unwrap();
        let caller = host.connect(project, Origin::Script, expiry).unwrap();
        host.grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
        let Reply::Started(session) = host
            .dispatch(
                owner,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("expected session");
        };
        let endpoint = TxEndpoint::Virtual(1);
        let scope = Scope::Session(session);
        let permission = Permission::Transmit(endpoint);
        host.grant(owner, scope, Permission::ArmTransmit(endpoint))
            .unwrap();
        host.grant(caller, scope, permission).unwrap();
        // Install the readiness record directly to exercise the read-only
        // authorization path without hardware or a wall-clock sleep.
        host.armed
            .insert((session, endpoint), ArmRecord { client: owner });
        assert!(host.verify_approval(caller, session, permission).is_ok());
        let id = host
            .begin_operation(caller, SERVICE_VERSION, scope, permission)
            .unwrap();
        host.start_operation(caller, id).unwrap();
        host.complete_operation(id, scope, vec![1]).unwrap();
        assert!(host.operation_status(caller, id).unwrap().result.is_some());

        host.clients.get_mut(&owner).unwrap().expires_at = Instant::now();
        assert_eq!(
            host.verify_approval(caller, session, permission)
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert!(host.operation_status(caller, id).unwrap().result.is_none());
        host.sweep_expired();
        assert!(host.armed_endpoints(session).is_empty());
        assert!(host.operations.get(id).unwrap().result.is_none());
    }

    #[test]
    fn expired_client_cannot_reuse_grants_but_owner_can_stop() {
        let mut host = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 2, 1).unwrap(),
                flush_after: Duration::from_millis(1),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(4096),
        );
        let project = host.open_project(&[SourceId::new(1)]).unwrap();
        let client = host
            .connect(
                project,
                Origin::Script,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
        let Reply::Started(handle) = host
            .dispatch(
                client,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("expected session");
        };
        assert_eq!(host.audit().last().unwrap().session, Some(handle));
        host.grant(client, Scope::Session(handle), Permission::StopCapture)
            .unwrap();
        // Advance the trusted expiry boundary without timing-dependent sleeps.
        host.clients.get_mut(&client).unwrap().expires_at = Instant::now();
        assert_eq!(
            host.dispatch(client, SERVICE_VERSION, Command::StopCapture(handle))
                .unwrap_err()
                .kind(),
            ErrorKind::ExpiredClient
        );
        assert!(host.capture(handle).is_some());
        host.stop_capture(handle).unwrap();
        assert!(host.capture(handle).is_none());
    }
}
