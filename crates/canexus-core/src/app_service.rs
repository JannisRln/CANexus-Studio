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
        Arc,
    },
    time::Instant,
};

use crate::{
    ingest::BatchBudget,
    session::{
        provider::{
            CaptureProviders, ProviderDescriptor, ProviderError, ProviderId, StartedProvider,
            CONTRACT_VERSION,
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
const AUDIT_LIMIT: usize = 1024;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> Result<u64, ServiceError> {
    NEXT_ID
        .fetch_update(Relaxed, Relaxed, |id| id.checked_add(1))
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
    ReadHealth,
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
                Permission::Discover | Permission::StartCapture(_)
            ) | (
                Self::Session(_),
                Permission::ReadHealth | Permission::StopCapture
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

/// Typed command arguments. No unimplemented or physical operation is exposed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    Discover(ProjectHandle),
    StartCapture {
        project: ProjectHandle,
        provider: ProviderId,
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
            Self::Discover(project) | Self::StartCapture { project, .. } => Scope::Project(project),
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
}

impl ServiceError {
    /// Returns the stable failure category without leaking provider internals.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::Rejected(kind) => *kind,
            Self::Provider(ProviderError::Disabled(_)) => ErrorKind::Unavailable,
            Self::Provider(_) => ErrorKind::ProviderFailure,
        }
    }
}

impl From<ErrorKind> for ServiceError {
    fn from(kind: ErrorKind) -> Self {
        Self::Rejected(kind)
    }
}

/// A bounded audit entry contains identities, the typed request and its outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuditEntry {
    pub client: ClientHandle,
    pub origin: Option<Origin>,
    pub version: u16,
    pub command: Command,
    pub session: Option<SessionHandle>,
    pub outcome: Result<(), ErrorKind>,
}

struct Client {
    project: ProjectHandle,
    origin: Origin,
    expires_at: Instant,
    grants: HashSet<(Scope, Permission)>,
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
    audit: VecDeque<AuditEntry>,
    audit_dropped: u64,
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
            audit: VecDeque::with_capacity(AUDIT_LIMIT),
            audit_dropped: 0,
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
        self.clients.retain(|_, client| client.expires_at > now);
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
            },
        );
        Ok(handle)
    }

    /// Owner-only: explicitly grants one permission to an exact live scope.
    /// Capture start grants additionally name a single provider.
    pub fn grant(
        &mut self,
        client: ClientHandle,
        scope: Scope,
        permission: Permission,
    ) -> Result<(), ServiceError> {
        self.validate_scope(scope)?;
        if !scope.allows(permission) {
            return Err(ErrorKind::InvalidScope.into());
        }
        let client = self
            .clients
            .get_mut(&client)
            .ok_or(ErrorKind::UnknownClient)?;
        if client.expires_at <= Instant::now() {
            return Err(ErrorKind::ExpiredClient.into());
        }
        if client.project != scope.project() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        client.grants.insert((scope, permission));
        Ok(())
    }

    /// Owner-only: removes one grant immediately.
    pub fn revoke(&mut self, client: ClientHandle, scope: Scope, permission: Permission) {
        if let Some(client) = self.clients.get_mut(&client) {
            client.grants.remove(&(scope, permission));
        }
    }

    /// Owner-only: revokes all access without stopping independently owned capture.
    pub fn disconnect(&mut self, client: ClientHandle) {
        self.clients.remove(&client);
    }

    /// Owner-only: fences all sessions and invalidates all clients of this project.
    pub fn close_project(&mut self, project: ProjectHandle) {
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
    }

    /// Owner-only: stops an exact session even if every client grant expired.
    ///
    /// The same invalidation is used by authorized stop commands. A safety
    /// stop does not require the presence of a connected client.
    pub fn stop_capture(
        &mut self,
        handle: SessionHandle,
    ) -> Result<Arc<SessionStatus>, ServiceError> {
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
        if self.audit.len() == AUDIT_LIMIT {
            self.audit.pop_front();
            self.audit_dropped = self.audit_dropped.saturating_add(1);
        }
        self.audit.push_back(AuditEntry {
            client,
            origin,
            version,
            command,
            session,
            outcome: result.as_ref().map(|_| ()).map_err(ServiceError::kind),
        });
        result
    }

    /// Owner-only: reads recent audit records in chronological order.
    pub fn audit(&self) -> impl Iterator<Item = &AuditEntry> {
        self.audit.iter()
    }

    /// Number of overwritten audit records, not hidden by the bounded ring.
    #[must_use]
    pub const fn audit_dropped(&self) -> u64 {
        self.audit_dropped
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
        if client.expires_at <= Instant::now() {
            return Err(ErrorKind::ExpiredClient.into());
        }
        // Do not leak whether a handle belonging to another project is live.
        if client.project != scope.project() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.validate_scope(scope)?;
        if !client
            .grants
            .contains(&(scope, command.descriptor().permission))
        {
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
            Command::ReadHealth(handle) => {
                let session = self.sessions.get(&handle).ok_or(ErrorKind::StaleHandle)?;
                let status = match session {
                    StartedProvider::Can(session) => session.status(),
                    StartedProvider::Ethernet(session) => session.status(),
                };
                Ok(Reply::Health(status))
            }
            Command::StopCapture(handle) => self.stop_capture(handle).map(Reply::Stopped),
        }
    }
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
