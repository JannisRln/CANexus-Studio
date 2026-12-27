//! Project-scoped, toolkit-independent plugin control plane.
//!
//! Internal, trusted Rust only. Do not expose this Rust ABI to DLLs/SOs or
//! treat an in-process plugin as sandboxed. Typed data delivery uses shared batches.

pub mod capture;
pub mod catalog;
pub mod panel;
pub mod trace_observer;
pub mod trace_view;
pub mod wire;

use crate::app_service::{
    AppService, ClientHandle, Command, ErrorKind, Permission, ProjectHandle, Reply, Scope,
    SessionHandle, SERVICE_VERSION,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// Internal host contract revision; not a public SDK compatibility promise.
pub const CONTRACT_VERSION: u16 = 2;
pub const MAX_PLUGINS: usize = 128;
pub const MAX_INSTANCES: usize = 128;
pub const MAX_ACTIONS: usize = 64;
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_DIAGNOSTICS: usize = 256;
/// Maximum service dispatch attempts within one plugin action.
pub const MAX_SERVICE_CALLS_PER_ACTION: usize = 32;
/// Maximum lifetime of an ephemeral application-service client.
pub const MAX_CLIENT_LIFETIME: Duration = Duration::from_secs(3600);

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

/// Ordered major, minor and patch version components.
pub type Version = [u16; 3];

/// Primary extension role, independent of transport and GUI toolkit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Protocol,
    Transport,
    Format,
    Panel,
    Automation,
}

/// Declared read-only service capabilities. These never grant access.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Capabilities {
    pub discover_capture: bool,
    pub read_capture_health: bool,
    pub receive_capture: bool,
}

impl Capabilities {
    /// Whether a permission is within the declared read-only capability set.
    /// The application service must still authorize the exact client and scope.
    #[must_use]
    pub const fn allows(self, permission: Permission) -> bool {
        match permission {
            Permission::Discover => self.discover_capture,
            Permission::ReadHealth => self.read_capture_health,
            Permission::ReceiveCapture(_) => self.receive_capture,
            _ => false,
        }
    }
}

/// A plugin-local action with explicitly bounded control-plane I/O.
/// Its globally qualified identity is the pair (plugin ID, action ID).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Action<'project> {
    pub id: &'project str,
    pub title: &'project str,
    pub max_request_bytes: usize,
    pub max_reply_bytes: usize,
}

/// Project-borrowed metadata for compiled or externally prepared extensions.
/// The owner retains metadata for the lifetime of the host and its bindings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Manifest<'project> {
    pub id: &'project str,
    pub version: Version,
    pub contract_version: u16,
    pub kind: Kind,
    pub capabilities: Capabilities,
    pub actions: &'project [Action<'project>],
}

/// Toolkit-neutral command contribution bound to a single live instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandBinding<'project> {
    pub instance: Handle,
    pub plugin_id: &'project str,
    pub action: Action<'project>,
}

/// A project dependency, independent of an installed version.
/// The upper bound is exclusive and is optional.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Requirement<'a> {
    pub id: &'a str,
    pub minimum: Version,
    pub maximum_exclusive: Option<Version>,
}

/// Owner-selected limits, all bounded by host ceilings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub plugins: usize,
    pub instances: usize,
    pub diagnostics_per_plugin: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            plugins: 32,
            instances: 32,
            diagnostics_per_plugin: 64,
        }
    }
}

/// Process-local, non-reused instance identifier, including across projects.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Handle(u64);

/// A bounded plugin-defined diagnostic code, not an arbitrary message or payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fault(pub u32);

/// Failure at the host control boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidLimits,
    InvalidManifest,
    IncompatibleContract { requested: u16, supported: u16 },
    DuplicatePlugin,
    PluginLimit,
    InstanceLimit,
    MissingPlugin,
    Disabled,
    Busy,
    InvalidRequirement,
    IncompatibleVersion { installed: Version },
    InvalidLifetime,
    StaleHandle,
    HandleExhausted,
    UnknownAction,
    RequestTooLarge,
    ReplyBufferTooSmall,
    InvalidReplyLength,
    UndeclaredCapability,
    ServiceCallLimit,
    SubscriptionLimit,
    DuplicateSubscription,
    UnknownSubscription,
    SubscriptionClosed,
    SubscriptionFailed,
    Service(ErrorKind),
    Plugin(Fault),
}

/// Trusted owner-side access to a plugin's application-service client.
///
/// Implementations borrowing a shared service must release their lock before
/// returning. The host never holds a service lock across plugin callbacks.
/// This is an internal Rust interface, not a native plugin ABI.
pub trait ServiceAccess {
    /// An owner adapter dedicated to a single live measurement advertises
    /// that identity, so native and built-in callers can use the same fence.
    fn bound_measurement(&self) -> Option<SessionHandle> {
        None
    }

    fn connect_plugin(
        &mut self,
        project: ProjectHandle,
        expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind>;

    fn validate_plugin_client(
        &self,
        project: ProjectHandle,
        client: ClientHandle,
    ) -> Result<(), ErrorKind>;

    /// Open an exact measurement-scoped service client. Project-only
    /// adapters must fail closed instead of silently widening this scope.
    fn connect_measurement_plugin(
        &mut self,
        _project: ProjectHandle,
        _session: SessionHandle,
        _expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
        Err(ErrorKind::PermissionDenied)
    }

    /// Validate the exact live measurement generation. Adapters without a
    /// measurement binding fail closed rather than treating a project as live.
    fn validate_plugin_measurement(
        &self,
        _project: ProjectHandle,
        _session: SessionHandle,
    ) -> Result<(), ErrorKind> {
        Err(ErrorKind::PermissionDenied)
    }

    fn dispatch_plugin(
        &mut self,
        client: ClientHandle,
        command: Command,
    ) -> Result<Reply, ErrorKind>;

    fn disconnect_plugin(&mut self, client: ClientHandle);
}

impl ServiceAccess for AppService {
    fn connect_plugin(
        &mut self,
        project: ProjectHandle,
        expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
        AppService::connect_plugin(self, project, expires_at).map_err(|error| error.kind())
    }

    fn validate_plugin_client(
        &self,
        project: ProjectHandle,
        client: ClientHandle,
    ) -> Result<(), ErrorKind> {
        AppService::validate_plugin_client(self, project, client)
    }

    fn connect_measurement_plugin(
        &mut self,
        project: ProjectHandle,
        session: SessionHandle,
        expires_at: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
        self.validate_plugin_measurement(project, session)?;
        AppService::connect_measurement_plugin(self, session, expires_at)
            .map_err(|error| error.kind())
    }

    fn validate_plugin_measurement(
        &self,
        project: ProjectHandle,
        session: SessionHandle,
    ) -> Result<(), ErrorKind> {
        if session.project() != project {
            return Err(ErrorKind::PermissionDenied);
        }
        self.capture(session)
            .map(|_| ())
            .ok_or(ErrorKind::StaleHandle)
    }

    fn dispatch_plugin(
        &mut self,
        client: ClientHandle,
        command: Command,
    ) -> Result<Reply, ErrorKind> {
        self.dispatch(client, SERVICE_VERSION, command)
            .map_err(|error| error.kind())
    }

    fn disconnect_plugin(&mut self, client: ClientHandle) {
        AppService::disconnect_plugin(self, client);
    }
}

/// A single plugin invocation can use only its bound, read-only client.
/// No owner APIs, raw device, scheduler, capture handle or grant API are exposed.
pub struct Context<'a> {
    service: &'a mut dyn ServiceAccess,
    client: ClientHandle,
    capabilities: Capabilities,
    remaining_calls: usize,
    measurement: Option<SessionHandle>,
}

impl Context<'_> {
    /// Dispatch through the existing application service. Capabilities are
    /// checked first; the service checks the exact live grant on every call.
    pub fn dispatch(&mut self, command: Command) -> Result<Reply, Error> {
        if self.remaining_calls == 0 {
            return Err(Error::ServiceCallLimit);
        }
        self.remaining_calls -= 1;
        match command {
            Command::Discover(_) => {}
            Command::ReadHealth(session) if matches_measurement(self.measurement, session) => {}
            _ => return Err(Error::UndeclaredCapability),
        }
        if !self.capabilities.allows(command.descriptor().permission) {
            return Err(Error::UndeclaredCapability);
        }
        self.service
            .dispatch_plugin(self.client, command)
            .map_err(Error::Service)
    }
}

/// Project-bound runtime. Implementations may safely borrow project data.
///
/// All calls are synchronous control-plane operations on an owner worker.
/// Factories and shutdown must not start or leave background I/O. This is
/// not a per-frame transport callback or a fault containment boundary.
pub trait Runtime: Send {
    /// Prepare local instance state after creation. No service grant is implied.
    fn initialize(&mut self) -> Result<(), Fault> {
        Ok(())
    }

    /// Enter a live measurement after initialization and generation validation.
    /// This callback must not create an independent capture or TX worker.
    fn start(&mut self) -> Result<(), Fault> {
        Ok(())
    }

    /// Writes at most the supplied reply slice length and returns bytes used.
    fn invoke(
        &mut self,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
        context: &mut Context<'_>,
    ) -> Result<usize, Fault>;

    /// Process a borrowed typed batch on the owner worker. No owned queue
    /// handle, producer or service context is exposed to the plugin.
    /// Implement this method when declaring receive_capture for a feed.
    fn on_capture(&mut self, _delivery: capture::Delivery<'_>) -> Result<(), Fault> {
        Err(Fault(0))
    }

    /// Release local runtime resources after application-service revocation.
    fn shutdown(&mut self) -> Result<(), Fault> {
        Ok(())
    }

    /// Report a terminal runtime fault after a callback. Unlike an ordinary
    /// action error, this permanently fences the instance's client and feeds.
    /// The owner must open a new instance to recover. Implementations must
    /// return promptly without I/O.
    fn terminal_fault(&self) -> Option<Fault> {
        None
    }
}

/// Owner-observed lifecycle phases of the functional host. Native factories
/// may combine module loading and ABI instance creation in one callback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleState {
    Discovery,
    Validation,
    Loading,
    Initialization,
    Ready,
    Running,
    Stopping,
    Unloading,
    Unloaded,
    Faulted,
}

/// Bounded phase history. Registration phases have no instance handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LifecycleTransition {
    pub handle: Option<Handle>,
    pub state: LifecycleState,
    pub error: Option<Error>,
}

/// Observable state of a live instance.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Health {
    pub successful_calls: u64,
    pub failed_calls: u64,
    pub last_error: Option<Error>,
}

/// Bounded owner-side lifecycle and failure evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Opened,
    OpenFailed(Error),
    InvocationFailed(Error),
    CaptureFailed(Error),
    Closed,
    ShutdownFailed(Fault),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub handle: Option<Handle>,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ShutdownReport {
    pub closed: usize,
    pub failed: usize,
}

/// Failure to activate an ordered group. Rollback failures are retained
/// separately from the original error; all newly opened handles are retired.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActivationError {
    pub error: Error,
    pub rollback: ShutdownReport,
}

type Factory<'project> = dyn Fn() -> Result<Box<dyn Runtime + 'project>, Fault> + Send + 'project;

struct Registration<'project> {
    manifest: Manifest<'project>,
    enabled: bool,
    factory: Box<Factory<'project>>,
    diagnostics: VecDeque<Diagnostic>,
    dropped: u64,
    lifecycle: VecDeque<LifecycleTransition>,
    lifecycle_dropped: u64,
}

impl Registration<'_> {
    fn record(&mut self, limit: usize, diagnostic: Diagnostic) {
        if self.diagnostics.len() == limit {
            self.diagnostics.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.diagnostics.push_back(diagnostic);
    }

    fn transition(
        &mut self,
        limit: usize,
        handle: Option<Handle>,
        state: LifecycleState,
        error: Option<Error>,
    ) {
        if self.lifecycle.len() == limit {
            self.lifecycle.pop_front();
            self.lifecycle_dropped = self.lifecycle_dropped.saturating_add(1);
        }
        self.lifecycle.push_back(LifecycleTransition {
            handle,
            state,
            error,
        });
    }
}

struct Instance<'project> {
    plugin_id: &'project str,
    client: ClientHandle,
    measurement: Option<SessionHandle>,
    // Drop the lease before dropping plugin state, even on implicit disposal.
    lease: Option<Arc<()>>,
    terminal_fault: Option<Fault>,
    feeds: BTreeMap<capture::FeedId, capture::Feed>,
    runtime: Box<dyn Runtime + 'project>,
    health: Health,
}

impl Instance<'_> {
    fn fence_fault(&mut self, fault: Fault) {
        self.terminal_fault = Some(fault);
        self.health.last_error = Some(Error::Plugin(fault));
        self.lease.take();
        self.feeds.clear();
    }
}

/// Owner-local plugin runtime for one project instance.
///
/// The owner must use the same AppService for every operation and call
/// close_all before disposal to run shutdown callbacks and record disconnects.
/// Implicit disposal drops each revocation lease, immediately fencing the
/// client; the service purges dead entries on the next connection.
/// Client identities and leases are never exposed to plugin code.
/// No grant is persisted. Separate projects have separate catalogs and state.
pub struct Host<'project> {
    project: ProjectHandle,
    limits: Limits,
    plugins: BTreeMap<&'project str, Registration<'project>>,
    instances: BTreeMap<Handle, Instance<'project>>,
}

fn matches_measurement(bound: Option<SessionHandle>, requested: SessionHandle) -> bool {
    bound.is_none_or(|session| session == requested)
}

fn validate_instance(
    service: &dyn ServiceAccess,
    project: ProjectHandle,
    instance: &Instance<'_>,
) -> Result<(), ErrorKind> {
    if instance.terminal_fault.is_some() {
        return Err(ErrorKind::StaleHandle);
    }
    if let Some(session) = instance.measurement {
        service.validate_plugin_measurement(project, session)?;
    }
    service.validate_plugin_client(project, instance.client)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'_')
        })
}

fn check_contract(requested: u16) -> Result<(), Error> {
    if requested == CONTRACT_VERSION {
        Ok(())
    } else {
        Err(Error::IncompatibleContract {
            requested,
            supported: CONTRACT_VERSION,
        })
    }
}

fn validate_manifest(manifest: Manifest<'_>) -> Result<(), Error> {
    check_contract(manifest.contract_version)?;
    if !valid_id(manifest.id) || manifest.actions.len() > MAX_ACTIONS {
        return Err(Error::InvalidManifest);
    }
    for (index, action) in manifest.actions.iter().enumerate() {
        if !valid_id(action.id)
            || action.title.trim().is_empty()
            || action.title.len() > 256
            || action.max_request_bytes > MAX_PAYLOAD_BYTES
            || action.max_reply_bytes > MAX_PAYLOAD_BYTES
            || manifest.actions[..index].iter().any(|a| a.id == action.id)
        {
            return Err(Error::InvalidManifest);
        }
    }
    Ok(())
}

impl<'project> Host<'project> {
    /// Creates an empty project host. Registration and opening are separate.
    pub fn new(project: ProjectHandle, limits: Limits) -> Result<Self, Error> {
        if limits.plugins == 0
            || limits.plugins > MAX_PLUGINS
            || limits.instances == 0
            || limits.instances > MAX_INSTANCES
            || limits.diagnostics_per_plugin == 0
            || limits.diagnostics_per_plugin > MAX_DIAGNOSTICS
        {
            return Err(Error::InvalidLimits);
        }
        Ok(Self {
            project,
            limits,
            plugins: BTreeMap::new(),
            instances: BTreeMap::new(),
        })
    }

    /// Register an initially disabled factory. Metadata, the closure and the
    /// returned runtime may borrow immutable resources for the project lifetime.
    pub fn register<R, F>(&mut self, manifest: Manifest<'project>, factory: F) -> Result<(), Error>
    where
        R: Runtime + 'project,
        F: Fn() -> Result<R, Fault> + Send + 'project,
    {
        validate_manifest(manifest)?;
        if self.plugins.contains_key(manifest.id) {
            return Err(Error::DuplicatePlugin);
        }
        if self.plugins.len() == self.limits.plugins {
            return Err(Error::PluginLimit);
        }
        let mut registration = Registration {
            manifest,
            enabled: false,
            factory: Box::new(move || {
                factory().map(|runtime| Box::new(runtime) as Box<dyn Runtime + 'project>)
            }),
            diagnostics: VecDeque::new(),
            dropped: 0,
            lifecycle: VecDeque::new(),
            lifecycle_dropped: 0,
        };
        let limit = self.limits.diagnostics_per_plugin;
        registration.transition(limit, None, LifecycleState::Discovery, None);
        registration.transition(limit, None, LifecycleState::Validation, None);
        self.plugins.insert(manifest.id, registration);
        Ok(())
    }

    /// Includes disabled plugins so a project loader can show diagnostics.
    pub fn discover(
        &self,
    ) -> impl Iterator<Item = (Manifest<'project>, bool)> + '_ + use<'_, 'project> {
        self.plugins
            .values()
            .map(|entry| (entry.manifest, entry.enabled))
    }

    /// Resolves a project dependency without executing any plugin code.
    pub fn resolve(&self, requirement: Requirement<'_>) -> Result<Manifest<'project>, Error> {
        if !valid_id(requirement.id)
            || requirement
                .maximum_exclusive
                .is_some_and(|maximum| maximum <= requirement.minimum)
        {
            return Err(Error::InvalidRequirement);
        }
        let entry = self
            .plugins
            .get(requirement.id)
            .ok_or(Error::MissingPlugin)?;
        let installed = entry.manifest.version;
        if installed < requirement.minimum
            || requirement
                .maximum_exclusive
                .is_some_and(|maximum| installed >= maximum)
        {
            return Err(Error::IncompatibleVersion { installed });
        }
        if !entry.enabled {
            return Err(Error::Disabled);
        }
        Ok(entry.manifest)
    }

    /// Disable only after all of the plugin's instances are closed.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), Error> {
        let entry = self.plugins.get_mut(id).ok_or(Error::MissingPlugin)?;
        if !enabled && self.instances.values().any(|item| item.plugin_id == id) {
            return Err(Error::Busy);
        }
        entry.enabled = enabled;
        Ok(())
    }

    /// Opens a fresh deny-by-default client and runtime. A failed factory
    /// cannot retain the application-service client. A measurement-bound
    /// service always opens a measurement-bound runtime.
    pub fn open(
        &mut self,
        service: &mut dyn ServiceAccess,
        requirement: Requirement<'_>,
        contract_version: u16,
        lifetime: Duration,
    ) -> Result<Handle, Error> {
        if let Some(session) = service.bound_measurement() {
            return self.open_measurement(
                service,
                session,
                requirement,
                contract_version,
                lifetime,
            );
        }
        self.open_inner(service, None, requirement, contract_version, lifetime)
    }

    fn open_inner(
        &mut self,
        service: &mut dyn ServiceAccess,
        measurement: Option<SessionHandle>,
        requirement: Requirement<'_>,
        contract_version: u16,
        lifetime: Duration,
    ) -> Result<Handle, Error> {
        check_contract(contract_version)?;
        let manifest = self.resolve(requirement)?;
        if self.instances.len() == self.limits.instances {
            return Err(Error::InstanceLimit);
        }
        if lifetime.is_zero() || lifetime > MAX_CLIENT_LIFETIME {
            return Err(Error::InvalidLifetime);
        }
        let expires_at = Instant::now()
            .checked_add(lifetime)
            .ok_or(Error::InvalidLifetime)?;
        let id = NEXT_HANDLE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Error::HandleExhausted)?;
        let handle = Handle(id);
        let entry = self
            .plugins
            .get_mut(manifest.id)
            .ok_or(Error::MissingPlugin)?;
        let limit = self.limits.diagnostics_per_plugin;
        entry.transition(limit, Some(handle), LifecycleState::Validation, None);
        let binding = match measurement {
            Some(session) => service.connect_measurement_plugin(self.project, session, expires_at),
            None => service.connect_plugin(self.project, expires_at),
        };
        let (client, lease) = match binding {
            Ok(binding) => binding,
            Err(error) => {
                let error = Error::Service(error);
                entry.transition(limit, Some(handle), LifecycleState::Faulted, Some(error));
                entry.record(
                    limit,
                    Diagnostic {
                        handle: None,
                        event: Event::OpenFailed(error),
                    },
                );
                return Err(error);
            }
        };
        entry.transition(limit, Some(handle), LifecycleState::Loading, None);
        let mut runtime = match (entry.factory)() {
            Ok(runtime) => runtime,
            Err(fault) => {
                service.disconnect_plugin(client);
                let error = Error::Plugin(fault);
                entry.transition(limit, Some(handle), LifecycleState::Faulted, Some(error));
                entry.record(
                    limit,
                    Diagnostic {
                        handle: None,
                        event: Event::OpenFailed(error),
                    },
                );
                return Err(error);
            }
        };
        let validate = || {
            if let Some(session) = measurement {
                service
                    .validate_plugin_measurement(self.project, session)
                    .map_err(Error::Service)?;
            }
            service
                .validate_plugin_client(self.project, client)
                .map_err(Error::Service)
        };
        let startup = (|| {
            validate()?;
            entry.transition(limit, Some(handle), LifecycleState::Initialization, None);
            runtime.initialize().map_err(Error::Plugin)?;
            validate()?;
            entry.transition(limit, Some(handle), LifecycleState::Ready, None);
            if measurement.is_some() {
                runtime.start().map_err(Error::Plugin)?;
                validate()?;
                entry.transition(limit, Some(handle), LifecycleState::Running, None);
            }
            if let Some(fault) = runtime.terminal_fault() {
                return Err(Error::Plugin(fault));
            }
            Ok(())
        })();
        if let Err(error) = startup {
            service.disconnect_plugin(client);
            drop(lease);
            entry.transition(limit, Some(handle), LifecycleState::Stopping, None);
            let shutdown = runtime.shutdown();
            entry.transition(limit, Some(handle), LifecycleState::Unloading, None);
            drop(runtime);
            if let Err(fault) = shutdown {
                entry.record(
                    limit,
                    Diagnostic {
                        handle: Some(handle),
                        event: Event::ShutdownFailed(fault),
                    },
                );
            }
            entry.transition(limit, Some(handle), LifecycleState::Faulted, Some(error));
            entry.record(
                limit,
                Diagnostic {
                    handle: None,
                    event: Event::OpenFailed(error),
                },
            );
            return Err(error);
        }
        self.instances.insert(
            handle,
            Instance {
                plugin_id: manifest.id,
                client,
                measurement,
                lease: Some(lease),
                terminal_fault: None,
                feeds: BTreeMap::new(),
                runtime,
                health: Health::default(),
            },
        );
        entry.record(
            self.limits.diagnostics_per_plugin,
            Diagnostic {
                handle: Some(handle),
                event: Event::Opened,
            },
        );
        Ok(handle)
    }

    /// Open a runtime for one live measurement. The owner selects the
    /// generation; registration or opening never grants any data access.
    pub fn open_measurement(
        &mut self,
        service: &mut dyn ServiceAccess,
        session: SessionHandle,
        requirement: Requirement<'_>,
        contract_version: u16,
        lifetime: Duration,
    ) -> Result<Handle, Error> {
        if session.project() != self.project {
            return Err(Error::Service(ErrorKind::PermissionDenied));
        }
        service
            .validate_plugin_measurement(self.project, session)
            .map_err(Error::Service)?;
        self.open_inner(
            service,
            Some(session),
            requirement,
            contract_version,
            lifetime,
        )
    }

    /// Open an ordered group for one live measurement as a single transaction.
    ///
    /// The owner provides dependency order. Repeated requirements create
    /// independent instances. No grants are issued and no handles are returned
    /// until all factories and final generation checks succeed. On failure,
    /// retire only this transaction's instances, in reverse creation order.
    /// Must run on the owner worker, not a capture producer or GUI thread.
    pub fn open_measurement_group(
        &mut self,
        service: &mut dyn ServiceAccess,
        session: SessionHandle,
        requirements: &[Requirement<'_>],
        contract_version: u16,
        lifetime: Duration,
    ) -> Result<Vec<Handle>, ActivationError> {
        let preflight = || -> Result<(), Error> {
            check_contract(contract_version)?;
            if session.project() != self.project {
                return Err(Error::Service(ErrorKind::PermissionDenied));
            }
            if requirements.len() > self.limits.instances - self.instances.len() {
                return Err(Error::InstanceLimit);
            }
            if lifetime.is_zero() || lifetime > MAX_CLIENT_LIFETIME {
                return Err(Error::InvalidLifetime);
            }
            service
                .validate_plugin_measurement(self.project, session)
                .map_err(Error::Service)?;
            for requirement in requirements {
                self.resolve(*requirement)?;
            }
            Ok(())
        };
        preflight().map_err(|error| ActivationError {
            error,
            rollback: ShutdownReport::default(),
        })?;

        let mut handles = Vec::with_capacity(requirements.len());
        let activation = (|| {
            for requirement in requirements {
                handles.push(self.open_measurement(
                    service,
                    session,
                    *requirement,
                    contract_version,
                    lifetime,
                )?);
            }
            // A later factory may have outlasted an earlier client's lease,
            // or the owner may have retired the measurement during startup.
            for handle in &handles {
                let instance = self.instances.get(handle).ok_or(Error::StaleHandle)?;
                validate_instance(service, self.project, instance).map_err(Error::Service)?;
            }
            Ok(())
        })();
        if let Err(error) = activation {
            return Err(ActivationError {
                error,
                rollback: self.close_handles(service, handles),
            });
        }
        Ok(handles)
    }

    /// Retire exactly the stopped measurement, not offline instances or
    /// other concurrent sessions. Disconnect before invoking shutdown.
    pub fn retire_measurement(
        &mut self,
        service: &mut dyn ServiceAccess,
        session: SessionHandle,
    ) -> ShutdownReport {
        let handles: Vec<_> = self
            .instances
            .iter()
            .filter_map(|(&handle, instance)| {
                (instance.measurement == Some(session)).then_some(handle)
            })
            .collect();
        self.close_handles(service, handles)
    }

    /// Owner-worker maintenance after a stop, disconnect or lease expiry.
    /// No invalid measurement instance can remain callable while awaiting cleanup.
    pub fn reap_measurements(&mut self, service: &mut dyn ServiceAccess) -> ShutdownReport {
        let handles: Vec<_> = self
            .instances
            .iter()
            .filter_map(|(&handle, instance)| {
                (instance.measurement.is_some()
                    && validate_instance(service, self.project, instance).is_err())
                .then_some(handle)
            })
            .collect();
        self.close_handles(service, handles)
    }

    fn close_handles(
        &mut self,
        service: &mut dyn ServiceAccess,
        handles: Vec<Handle>,
    ) -> ShutdownReport {
        let mut report = ShutdownReport::default();
        let mut retiring = Vec::with_capacity(handles.len());
        // Remove every target and release its access and feeds before the
        // first plugin callback. A slow shutdown cannot leave siblings live.
        for handle in handles.into_iter().rev() {
            if let Some(mut instance) = self.instances.remove(&handle) {
                service.disconnect_plugin(instance.client);
                drop(instance.lease);
                instance.feeds.clear();
                retiring.push((handle, instance.plugin_id, instance.runtime));
            }
        }
        for (handle, plugin_id, runtime) in retiring {
            report.closed += 1;
            if self.finish_close(handle, plugin_id, runtime).is_err() {
                report.failed += 1;
            }
        }
        report
    }

    /// Owner-only: forwards an exact read permission to the existing service.
    /// No manifest or plugin invocation can grant itself access.
    pub fn grant(
        &self,
        service: &mut AppService,
        handle: Handle,
        scope: Scope,
        permission: Permission,
    ) -> Result<(), Error> {
        let instance = self.instances.get(&handle).ok_or(Error::StaleHandle)?;
        if matches!(scope, Scope::Session(session) if !matches_measurement(instance.measurement, session))
        {
            return Err(Error::Service(ErrorKind::PermissionDenied));
        }
        validate_instance(service, self.project, instance).map_err(Error::Service)?;
        let entry = self
            .plugins
            .get(instance.plugin_id)
            .ok_or(Error::MissingPlugin)?;
        if !entry.manifest.capabilities.allows(permission) {
            return Err(Error::UndeclaredCapability);
        }
        service
            .grant(instance.client, scope, permission)
            .map_err(|error| Error::Service(error.kind()))
    }

    /// Owner-only: removes a grant immediately using the same service.
    pub fn revoke(
        &mut self,
        service: &mut AppService,
        handle: Handle,
        scope: Scope,
        permission: Permission,
    ) -> Result<(), Error> {
        let instance = self.instances.get_mut(&handle).ok_or(Error::StaleHandle)?;
        if matches!(scope, Scope::Session(session) if !matches_measurement(instance.measurement, session))
        {
            return Err(Error::Service(ErrorKind::PermissionDenied));
        }
        service.revoke(instance.client, scope, permission);
        if let (Scope::Session(session), Permission::ReceiveCapture(source)) = (scope, permission) {
            instance
                .feeds
                .retain(|_, feed| feed.session != session || feed.source != source);
        }
        Ok(())
    }

    /// Enumerate live instance actions with stable qualified command identities.
    /// GUI, CLI and automation can build their presentation from the same
    /// metadata. Disabled or expired instances do not contribute commands.
    pub fn commands(&self, service: &dyn ServiceAccess) -> Vec<CommandBinding<'project>> {
        let mut commands = Vec::new();
        for (&handle, instance) in &self.instances {
            if validate_instance(service, self.project, instance).is_err() {
                continue;
            }
            if let Some(entry) = self.plugins.get(instance.plugin_id) {
                commands.extend(entry.manifest.actions.iter().map(|action| CommandBinding {
                    instance: handle,
                    plugin_id: instance.plugin_id,
                    action: *action,
                }));
            }
        }
        commands
    }

    /// Invoke a previously selected qualified binding. A different or stale
    /// instance cannot inherit a command binding after close/reopen.
    pub fn invoke_command(
        &mut self,
        service: &mut dyn ServiceAccess,
        binding: CommandBinding<'project>,
        request: &[u8],
        reply: &mut [u8],
    ) -> Result<usize, Error> {
        let instance = self
            .instances
            .get(&binding.instance)
            .ok_or(Error::StaleHandle)?;
        if instance.plugin_id != binding.plugin_id {
            return Err(Error::UnknownAction);
        }
        self.invoke(service, binding.instance, binding.action.id, request, reply)
    }

    /// Invokes one declared action on the owner worker. The output slice
    /// exposed to the plugin is bounded by the manifest, not caller capacity.
    /// On any failure the caller must discard the response.
    pub fn invoke(
        &mut self,
        service: &mut dyn ServiceAccess,
        handle: Handle,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
    ) -> Result<usize, Error> {
        let instance = self.instances.get_mut(&handle).ok_or(Error::StaleHandle)?;
        let entry = self
            .plugins
            .get_mut(instance.plugin_id)
            .ok_or(Error::MissingPlugin)?;
        if instance.terminal_fault.is_some() {
            return Err(Error::StaleHandle);
        }
        let mut result = invoke(
            self.project,
            service,
            instance,
            entry.manifest,
            action,
            request,
            reply,
        );
        if let Some(fault) = instance.runtime.terminal_fault() {
            instance.fence_fault(fault);
            service.disconnect_plugin(instance.client);
            reply.fill(0);
            result = Err(Error::Plugin(fault));
            entry.transition(
                self.limits.diagnostics_per_plugin,
                Some(handle),
                LifecycleState::Faulted,
                Some(Error::Plugin(fault)),
            );
        }
        match result {
            Ok(_) => {
                instance.health.successful_calls =
                    instance.health.successful_calls.saturating_add(1);
            }
            Err(error) => {
                instance.health.failed_calls = instance.health.failed_calls.saturating_add(1);
                instance.health.last_error = Some(error);
                entry.record(
                    self.limits.diagnostics_per_plugin,
                    Diagnostic {
                        handle: Some(handle),
                        event: Event::InvocationFailed(error),
                    },
                );
            }
        }
        result
    }

    /// Returns per-instance counters without exposing runtime state or client.
    pub fn health(&self, handle: Handle) -> Result<Health, Error> {
        self.instances
            .get(&handle)
            .map(|instance| instance.health)
            .ok_or(Error::StaleHandle)
    }

    /// Terminal faults retain diagnostic state but never live access.
    pub fn terminal_fault(&self, handle: Handle) -> Result<Option<Fault>, Error> {
        self.instances
            .get(&handle)
            .map(|instance| instance.terminal_fault)
            .ok_or(Error::StaleHandle)
    }

    /// Reap all invalid clients, including project-only clients, on the owner
    /// worker. A faulted handle is never reactivated or assigned a new lease.
    pub fn reap_invalid(&mut self, service: &mut dyn ServiceAccess) -> ShutdownReport {
        let handles = self
            .instances
            .iter()
            .filter_map(|(&handle, instance)| {
                validate_instance(service, self.project, instance)
                    .is_err()
                    .then_some(handle)
            })
            .collect();
        self.close_handles(service, handles)
    }

    /// Last owner-observed phase. A generation may have become invalid since
    /// the last callback; this is not an authorization or liveness check.
    pub fn lifecycle_state(&self, handle: Handle) -> Result<LifecycleState, Error> {
        let instance = self.instances.get(&handle).ok_or(Error::StaleHandle)?;
        Ok(if instance.terminal_fault.is_some() {
            LifecycleState::Faulted
        } else if instance.measurement.is_some() {
            LifecycleState::Running
        } else {
            LifecycleState::Ready
        })
    }

    /// Bounded phase history, separate from the existing diagnostic ring.
    pub fn lifecycle_history(
        &self,
        id: &str,
    ) -> Result<(&VecDeque<LifecycleTransition>, u64), Error> {
        self.plugins
            .get(id)
            .map(|entry| (&entry.lifecycle, entry.lifecycle_dropped))
            .ok_or(Error::MissingPlugin)
    }

    /// Retained plugin-local evidence in insertion order, with loss count.
    pub fn diagnostics(&self, id: &str) -> Result<(&VecDeque<Diagnostic>, u64), Error> {
        self.plugins
            .get(id)
            .map(|entry| (&entry.diagnostics, entry.dropped))
            .ok_or(Error::MissingPlugin)
    }

    /// Revokes access first, then calls shutdown and removes the state.
    /// A failed shutdown is observable and never restores the old handle.
    pub fn close(&mut self, service: &mut dyn ServiceAccess, handle: Handle) -> Result<(), Error> {
        let mut instance = self.instances.remove(&handle).ok_or(Error::StaleHandle)?;
        service.disconnect_plugin(instance.client);
        drop(instance.lease);
        instance.feeds.clear();
        self.finish_close(handle, instance.plugin_id, instance.runtime)
    }

    fn finish_close(
        &mut self,
        handle: Handle,
        plugin_id: &'project str,
        mut runtime: Box<dyn Runtime + 'project>,
    ) -> Result<(), Error> {
        let entry = self
            .plugins
            .get_mut(plugin_id)
            .ok_or(Error::MissingPlugin)?;
        let limit = self.limits.diagnostics_per_plugin;
        entry.transition(limit, Some(handle), LifecycleState::Stopping, None);
        let result = runtime.shutdown();
        entry.transition(limit, Some(handle), LifecycleState::Unloading, None);
        drop(runtime);
        match result {
            Ok(()) => entry.transition(limit, Some(handle), LifecycleState::Unloaded, None),
            Err(fault) => entry.transition(
                limit,
                Some(handle),
                LifecycleState::Faulted,
                Some(Error::Plugin(fault)),
            ),
        }
        entry.record(
            self.limits.diagnostics_per_plugin,
            Diagnostic {
                handle: Some(handle),
                event: match result {
                    Ok(()) => Event::Closed,
                    Err(fault) => Event::ShutdownFailed(fault),
                },
            },
        );
        result.map_err(Error::Plugin)
    }

    /// Closes all instances even if individual shutdown callbacks fail.
    /// Invoke before closing the project and disposing its borrowed resources.
    pub fn close_all(&mut self, service: &mut dyn ServiceAccess) -> ShutdownReport {
        let handles = self.instances.keys().copied().collect();
        self.close_handles(service, handles)
    }
}

fn invoke(
    project: ProjectHandle,
    service: &mut dyn ServiceAccess,
    instance: &mut Instance<'_>,
    manifest: Manifest<'_>,
    action: &str,
    request: &[u8],
    reply: &mut [u8],
) -> Result<usize, Error> {
    validate_instance(service, project, instance).map_err(Error::Service)?;
    let descriptor = manifest
        .actions
        .iter()
        .find(|entry| entry.id == action)
        .ok_or(Error::UnknownAction)?;
    if request.len() > descriptor.max_request_bytes {
        return Err(Error::RequestTooLarge);
    }
    if reply.len() < descriptor.max_reply_bytes {
        return Err(Error::ReplyBufferTooSmall);
    }
    let reply = &mut reply[..descriptor.max_reply_bytes];
    reply.fill(0);
    let mut context = Context {
        service,
        client: instance.client,
        capabilities: manifest.capabilities,
        remaining_calls: MAX_SERVICE_CALLS_PER_ACTION,
        measurement: instance.measurement,
    };
    let result = instance
        .runtime
        .invoke(action, request, reply, &mut context);
    // The owner may have stopped the capture or revoked the client while a
    // callback was running. Never publish a late response from that client.
    if let Err(error) = validate_instance(service, project, instance) {
        reply.fill(0);
        return Err(Error::Service(error));
    }
    match result {
        Ok(len) if len <= reply.len() => Ok(len),
        Ok(_) => {
            reply.fill(0);
            Err(Error::InvalidReplyLength)
        }
        Err(fault) => {
            reply.fill(0);
            Err(Error::Plugin(fault))
        }
    }
}
