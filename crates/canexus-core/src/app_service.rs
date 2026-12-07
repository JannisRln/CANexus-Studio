//! Versioned, toolkit-neutral application commands for built-in capture.
//!
//! The owner creates project instances, binds authenticated clients and grants
//! exact permissions. Client requests cannot choose their origin, grant access,
//! configure resource budgets, or obtain a raw capture input. This in-process
//! boundary is not a native-plugin sandbox or a wire authentication protocol.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Weak,
    },
    time::Instant,
};

use crate::{
    ingest::BatchBudget,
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

/// A bounded, validated, non-empty set of endpoints of one backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhysicalSelection {
    items: [PhysicalEndpoint; MAX_PHYSICAL_ENDPOINTS],
    len: usize,
}

impl PhysicalSelection {
    /// Validates one to [`MAX_PHYSICAL_ENDPOINTS`] unique endpoints of one
    /// backend and transport.
    pub fn new(endpoints: &[PhysicalEndpoint]) -> Result<Self, ServiceError> {
        let Some(first) = endpoints.first().copied() else {
            return Err(ErrorKind::InvalidSources.into());
        };
        if endpoints.len() > MAX_PHYSICAL_ENDPOINTS
            || endpoints
                .iter()
                .any(|e| e.backend != first.backend || e.transport != first.transport)
            || endpoints.iter().copied().collect::<HashSet<_>>().len() != endpoints.len()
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
                Permission::Discover | Permission::StartCapture(_) | Permission::StartPhysical(_)
            ) | (
                Self::Session(_),
                Permission::ReadHealth | Permission::ReceiveCapture(_) | Permission::StopCapture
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
}

impl Command {
    /// Returns the stable command descriptor for this operation.
    #[must_use]
    pub const fn descriptor(self) -> CommandDescriptor {
        match self {
            Self::Discover(_) => CommandDescriptor {
                id: "capture.providers",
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
        }
    }

    const fn scope(self) -> Scope {
        match self {
            Self::Discover(project)
            | Self::StartCapture { project, .. }
            | Self::StartPhysical { project, .. } => Scope::Project(project),
            Self::ReadHealth(session) | Self::StopCapture(session) => Scope::Session(session),
        }
    }
}

/// Structured command results; capture data never passes through the dispatcher.
#[derive(Debug)]
pub enum Reply {
    Providers(Vec<ProviderDescriptor>),
    Started(SessionHandle),
    Health(SessionStatus),
    Stopped(Arc<SessionStatus>),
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
    ProviderFailure,
}

/// Structured failure, retaining the underlying provider diagnostic when present.
#[derive(Debug)]
pub enum ServiceError {
    Rejected(ErrorKind),
    Provider(ProviderError),
    Physical(PhysicalStartError),
}

impl ServiceError {
    /// Returns the stable failure category without leaking provider internals.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::Rejected(kind) => *kind,
            Self::Provider(ProviderError::Disabled(_)) => ErrorKind::Unavailable,
            Self::Provider(_) | Self::Physical(_) => ErrorKind::ProviderFailure,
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

struct Client {
    project: ProjectHandle,
    origin: Origin,
    expires_at: Instant,
    grants: HashSet<(Scope, Permission)>,
    /// Only the plugin host owns the matching strong lease.
    plugin_lease: Option<Weak<()>>,
}

impl Client {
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
    projects: HashMap<ProjectHandle, Vec<SourceId>>,
    clients: HashMap<ClientHandle, Client>,
    sessions: HashMap<SessionHandle, StartedProvider>,
    physical: HashMap<&'static str, Box<dyn PhysicalStarter>>,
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
            budget,
            projects: HashMap::new(),
            clients: HashMap::new(),
            sessions: HashMap::new(),
            physical: HashMap::new(),
            audit: VecDeque::new(),
            audit_routine: VecDeque::new(),
            audit_rejected: VecDeque::new(),
            audit_dropped: 0,
            audit_dropped_routine: 0,
            audit_dropped_rejected: 0,
            audit_seq: 0,
        }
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
    pub fn connect(
        &mut self,
        project: ProjectHandle,
        origin: Origin,
        expires_at: Instant,
    ) -> Result<ClientHandle, ServiceError> {
        if !self.projects.contains_key(&project) {
            return Err(ErrorKind::StaleHandle.into());
        }
        let now = Instant::now();
        if expires_at <= now {
            return Err(ErrorKind::ExpiredClient.into());
        }
        self.clients
            .retain(|_, client| client.check_live(now).is_ok());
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
            },
        );
        Ok(handle)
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
        if !self.projects.contains_key(&project) {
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
        if !client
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
            Permission::Discover
            | Permission::ReadHealth
            | Permission::ReceiveCapture(_)
            | Permission::StopCapture => true,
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
        let client = self
            .clients
            .get_mut(&client)
            .ok_or(ErrorKind::UnknownClient)?;
        client.check_live(Instant::now())?;
        if client.project != scope.project() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        client.grants.insert((scope, permission));
        Ok(())
    }

    /// Owner-only: removes one grant immediately.
    pub fn revoke(&mut self, client: ClientHandle, scope: Scope, permission: Permission) {
        let outcome = match self.clients.get_mut(&client) {
            Some(entry) => {
                entry.grants.remove(&(scope, permission));
                Ok(())
            }
            None => Err(ErrorKind::UnknownClient),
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
        self.clients.retain(|_, client| client.project != project);
        self.sessions.retain(|handle, session| {
            if handle.project == project {
                stop_provider(session);
                false
            } else {
                true
            }
        });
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
        let status = stop_provider(&session);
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
        self.audit_seq = self.audit_seq.saturating_add(1);
        let entry = AuditEntry {
            seq: self.audit_seq,
            client: Some(client),
            origin,
            version,
            action: AuditAction::Command(command),
            session,
            outcome: result.as_ref().map(|_| ()).map_err(ServiceError::kind),
        };
        // Rejected and routine read-only commands cannot evict owner or
        // accepted mutating entries.
        if result.is_ok() && command.descriptor().mutates {
            push_ring(&mut self.audit, &mut self.audit_dropped, entry);
        } else if result.is_ok() {
            push_ring(
                &mut self.audit_routine,
                &mut self.audit_dropped_routine,
                entry,
            );
        } else {
            push_ring(
                &mut self.audit_rejected,
                &mut self.audit_dropped_rejected,
                entry,
            );
        }
        result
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
        self.audit_seq = self.audit_seq.saturating_add(1);
        let entry = AuditEntry {
            seq: self.audit_seq,
            client,
            origin,
            version: SERVICE_VERSION,
            action,
            session,
            outcome,
        };
        push_ring(&mut self.audit, &mut self.audit_dropped, entry);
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
        let scope = command.scope();
        let client = self.clients.get(&client).ok_or(ErrorKind::UnknownClient)?;
        client.check_live(Instant::now())?;
        // Do not leak whether a handle belonging to another project is live.
        if client.project != scope.project() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.validate_scope(scope)?;
        let granted = match command {
            // One explicit grant per endpoint; none implies another. The
            // descriptor below is only a summary (first endpoint).
            Command::StartPhysical { selection, .. } => selection.endpoints().iter().all(|e| {
                client
                    .grants
                    .contains(&(scope, Permission::StartPhysical(*e)))
            }),
            _ => client
                .grants
                .contains(&(scope, command.descriptor().permission)),
        };
        if !granted {
            return Err(ErrorKind::PermissionDenied.into());
        }

        match command {
            Command::Discover(_) => Ok(Reply::Providers(self.providers.discover().collect())),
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
                        self.budget.clone(),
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
                    stop_provider(&session);
                    return Err(ErrorKind::ProviderFailure.into());
                }
                let handle = SessionHandle {
                    project,
                    generation,
                };
                self.sessions.insert(handle, session);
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
        }
    }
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
                Origin::Mcp,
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
