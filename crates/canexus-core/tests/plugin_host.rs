//! Generic plugin runtime contract fixtures, independent of protocol modules.

use canexus_core::{
    app_service::{
        AppService, AuditAction, ClientHandle, Command, ErrorKind, Origin, Permission,
        ProjectHandle, Reply, Scope, SessionHandle, SERVICE_VERSION,
    },
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{
        Action, Capabilities, Context, Error, Event, Fault, Host, Kind, Limits, Manifest,
        Requirement, Runtime, ServiceAccess, ShutdownReport, CONTRACT_VERSION, MAX_PAYLOAD_BYTES,
        MAX_SERVICE_CALLS_PER_ACTION,
    },
    session::{
        provider::{CaptureProviders, ProviderId},
        FlushClock, SessionConfig,
    },
    SourceId,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const LIFETIME: Duration = Duration::from_secs(60);
const ACTION: Action<'static> = Action {
    id: "inspect",
    title: "Inspect",
    max_request_bytes: 4,
    max_reply_bytes: 4,
};
const MANIFEST: Manifest<'static> = Manifest {
    id: "example.inspect",
    version: [1, 2, 3],
    contract_version: CONTRACT_VERSION,
    kind: Kind::Panel,
    capabilities: Capabilities {
        discover_capture: true,
        read_capture_health: false,
        receive_capture: false,
    },
    actions: &[ACTION],
};

fn requirement() -> Requirement<'static> {
    Requirement {
        id: MANIFEST.id,
        minimum: [1, 0, 0],
        maximum_exclusive: Some([2, 0, 0]),
    }
}

fn service() -> AppService {
    AppService::new(
        CaptureProviders::new(true),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    )
}

struct Probe<'a> {
    bytes: &'a [u8],
    calls: u8,
    closed: &'a AtomicUsize,
    bad_shutdown: bool,
}

impl Runtime for Probe<'_> {
    fn invoke(
        &mut self,
        _: &str,
        request: &[u8],
        reply: &mut [u8],
        _: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        self.calls += 1;
        if request == [0xff] {
            reply[0] = 0xff;
            return Ok(reply.len() + 1);
        }
        reply[0] = self.bytes[0];
        reply[1] = self.calls;
        Ok(2)
    }

    fn shutdown(&mut self) -> Result<(), Fault> {
        self.closed.fetch_add(1, Ordering::Relaxed);
        if self.bad_shutdown {
            Err(Fault(7))
        } else {
            Ok(())
        }
    }
}

#[test]
fn discovery_and_project_requirements_do_not_execute_factories() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let constructed = AtomicUsize::new(0);
    let closed = AtomicUsize::new(0);
    let bytes = vec![42];
    let mut host = Host::new(project, Limits::default()).unwrap();
    assert_eq!(host.resolve(requirement()), Err(Error::MissingPlugin));
    let factory = || {
        constructed.fetch_add(1, Ordering::Relaxed);
        Ok(Probe {
            bytes: &bytes,
            calls: 0,
            closed: &closed,
            bad_shutdown: false,
        })
    };
    assert_eq!(
        host.register(
            Manifest {
                contract_version: 99,
                ..MANIFEST
            },
            factory
        ),
        Err(Error::IncompatibleContract {
            requested: 99,
            supported: CONTRACT_VERSION
        })
    );
    assert_eq!(
        host.register(
            Manifest {
                actions: &[ACTION, ACTION],
                ..MANIFEST
            },
            factory
        ),
        Err(Error::InvalidManifest)
    );
    assert_eq!(
        host.register(
            Manifest {
                actions: &[Action {
                    max_reply_bytes: MAX_PAYLOAD_BYTES + 1,
                    ..ACTION
                }],
                ..MANIFEST
            },
            factory
        ),
        Err(Error::InvalidManifest)
    );
    host.register(MANIFEST, factory).unwrap();
    assert_eq!(
        host.register(MANIFEST, factory),
        Err(Error::DuplicatePlugin)
    );
    assert_eq!(host.discover().collect::<Vec<_>>(), [(MANIFEST, false)]);
    assert_eq!(host.resolve(requirement()), Err(Error::Disabled));
    host.set_enabled(MANIFEST.id, true).unwrap();
    assert_eq!(host.resolve(requirement()), Ok(MANIFEST));
    assert_eq!(
        host.resolve(Requirement {
            minimum: [2, 0, 0],
            maximum_exclusive: None,
            ..requirement()
        }),
        Err(Error::IncompatibleVersion {
            installed: MANIFEST.version
        })
    );
    assert_eq!(
        host.resolve(Requirement {
            maximum_exclusive: Some([0, 0, 0]),
            ..requirement()
        }),
        Err(Error::InvalidRequirement)
    );
    assert_eq!(constructed.load(Ordering::Relaxed), 0);
    let handle = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    assert_eq!(constructed.load(Ordering::Relaxed), 1);
    assert_eq!(host.set_enabled(MANIFEST.id, false), Err(Error::Busy));
    host.close(&mut service, handle).unwrap();
    assert_eq!(closed.load(Ordering::Relaxed), 1);
    host.set_enabled(MANIFEST.id, false).unwrap();
}

#[test]
fn borrowed_project_resources_and_control_plane_bounds() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let other_project = service.open_project(&[SourceId::new(2)]).unwrap();
    let bytes = vec![42];
    let closed = AtomicUsize::new(0);
    let factory = || {
        Ok(Probe {
            bytes: &bytes,
            calls: 0,
            closed: &closed,
            bad_shutdown: false,
        })
    };
    let mut host = Host::new(
        project,
        Limits {
            plugins: 1,
            instances: 2,
            diagnostics_per_plugin: 2,
        },
    )
    .unwrap();
    host.register(MANIFEST, factory).unwrap();
    assert_eq!(
        host.register(
            Manifest {
                id: "example.other",
                ..MANIFEST
            },
            factory
        ),
        Err(Error::PluginLimit)
    );
    host.set_enabled(MANIFEST.id, true).unwrap();
    let first = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    let second = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    assert_eq!(
        host.open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME),
        Err(Error::InstanceLimit)
    );
    let mut output = [0xaa; 8];
    assert_eq!(
        host.invoke(&mut service, first, "missing", &[], &mut output),
        Err(Error::UnknownAction)
    );
    assert_eq!(
        host.invoke(&mut service, first, ACTION.id, &[0; 5], &mut output),
        Err(Error::RequestTooLarge)
    );
    assert_eq!(
        host.invoke(&mut service, first, ACTION.id, &[], &mut output[..3]),
        Err(Error::ReplyBufferTooSmall)
    );
    assert_eq!(
        host.invoke(&mut service, first, ACTION.id, &[], &mut output),
        Ok(2)
    );
    assert_eq!(output, [42, 1, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa]);
    assert_eq!(
        host.invoke(&mut service, first, ACTION.id, &[], &mut output),
        Ok(2)
    );
    assert_eq!(output[1], 2);
    assert_eq!(
        host.invoke(&mut service, second, ACTION.id, &[], &mut output),
        Ok(2)
    );
    assert_eq!(output[1], 1);
    assert_eq!(
        host.invoke(&mut service, first, ACTION.id, &[0xff], &mut output),
        Err(Error::InvalidReplyLength)
    );
    assert_eq!(&output[..4], &[0; 4]);
    let health = host.health(first).unwrap();
    assert_eq!((health.successful_calls, health.failed_calls), (2, 4));
    let (diagnostics, dropped) = host.diagnostics(MANIFEST.id).unwrap();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(dropped, 4);
    assert_eq!(
        diagnostics.back().unwrap().event,
        Event::InvocationFailed(Error::InvalidReplyLength)
    );
    let mut other = Host::new(other_project, Limits::default()).unwrap();
    other.register(MANIFEST, factory).unwrap();
    other.set_enabled(MANIFEST.id, true).unwrap();
    let foreign = other
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    assert_ne!(first, foreign);
    assert_eq!(
        other.invoke(&mut service, first, ACTION.id, &[], &mut output),
        Err(Error::StaleHandle)
    );
    host.close(&mut service, first).unwrap();
    assert_eq!(host.health(first), Err(Error::StaleHandle));
    assert_eq!(
        host.close_all(&mut service),
        ShutdownReport {
            closed: 1,
            failed: 0
        }
    );
    assert_eq!(other.close_all(&mut service).closed, 1);
    assert_eq!(closed.load(Ordering::Relaxed), 3);
}

struct ServiceProbe {
    project: ProjectHandle,
    expected: Error,
}

impl Runtime for ServiceProbe {
    fn invoke(
        &mut self,
        _: &str,
        request: &[u8],
        reply: &mut [u8],
        context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        let command = if request == [1] {
            Command::StartCapture {
                project: self.project,
                provider: ProviderId::VirtualCan,
            }
        } else {
            Command::Discover(self.project)
        };
        reply[0] = match context.dispatch(command) {
            Ok(Reply::Providers(providers)) => providers.len() as u8,
            Err(error) if error == self.expected => 0,
            Err(Error::UndeclaredCapability) => 0xff,
            _ => return Err(Fault(11)),
        };
        Ok(1)
    }
}

#[test]
fn service_grants_are_exact_revocable_and_never_implicit() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let foreign = service.open_project(&[SourceId::new(2)]).unwrap();
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(MANIFEST, || {
        Ok(ServiceProbe {
            project,
            expected: Error::Service(ErrorKind::PermissionDenied),
        })
    })
    .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    let handle = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    let mut output = [0; 4];
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 0);
    assert_eq!(
        host.grant(
            &mut service,
            handle,
            Scope::Project(foreign),
            Permission::Discover
        ),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    assert_eq!(
        host.grant(
            &mut service,
            handle,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan)
        ),
        Err(Error::UndeclaredCapability)
    );
    host.grant(
        &mut service,
        handle,
        Scope::Project(project),
        Permission::Discover,
    )
    .unwrap();
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 2);
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[1], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 0xff);
    host.revoke(
        &mut service,
        handle,
        Scope::Project(project),
        Permission::Discover,
    )
    .unwrap();
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 0);
    let audit: Vec<_> = service
        .audit()
        .filter(|entry| matches!(entry.action, AuditAction::Command(_)))
        .collect();
    assert_eq!(audit.len(), 3);
    assert!(audit
        .iter()
        .all(|entry| entry.origin == Some(Origin::Plugin)));
    assert!(audit
        .iter()
        .all(|entry| { matches!(entry.action, AuditAction::Command(Command::Discover(_))) }));
    service.close_project(project);
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[], &mut output),
        Err(Error::Service(ErrorKind::UnknownClient))
    );
    assert_eq!(host.close_all(&mut service).closed, 1);
}

#[test]
fn close_all_revokes_clients_even_when_one_shutdown_fails() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let closed = AtomicUsize::new(0);
    let bytes = [42];
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(MANIFEST, || {
        Ok(Probe {
            bytes: &bytes,
            calls: 0,
            closed: &closed,
            bad_shutdown: true,
        })
    })
    .unwrap();
    let other = Manifest {
        id: "example.good",
        ..MANIFEST
    };
    host.register(other, || {
        Ok(Probe {
            bytes: &bytes,
            calls: 0,
            closed: &closed,
            bad_shutdown: false,
        })
    })
    .unwrap();
    let bad = host.open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME);
    assert_eq!(bad, Err(Error::Disabled));
    host.set_enabled(MANIFEST.id, true).unwrap();
    host.set_enabled(other.id, true).unwrap();
    let first = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    let second = host
        .open(
            &mut service,
            Requirement {
                id: other.id,
                ..requirement()
            },
            CONTRACT_VERSION,
            LIFETIME,
        )
        .unwrap();
    host.grant(
        &mut service,
        first,
        Scope::Project(project),
        Permission::Discover,
    )
    .unwrap();
    let report = host.close_all(&mut service);
    assert_eq!(
        report,
        ShutdownReport {
            closed: 2,
            failed: 1
        }
    );
    assert_eq!(closed.load(Ordering::Relaxed), 2);
    assert_eq!(host.health(first), Err(Error::StaleHandle));
    assert_eq!(host.health(second), Err(Error::StaleHandle));
    assert_eq!(
        host.diagnostics(MANIFEST.id)
            .unwrap()
            .0
            .back()
            .unwrap()
            .event,
        Event::ShutdownFailed(Fault(7))
    );
    assert_eq!(
        service
            .audit()
            .filter(|entry| matches!(entry.action, AuditAction::Disconnect))
            .count(),
        2
    );
    assert_eq!(host.close_all(&mut service), ShutdownReport::default());
}

struct Broken;

impl Runtime for Broken {
    fn invoke(
        &mut self,
        _: &str,
        _: &[u8],
        _: &mut [u8],
        _: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        unreachable!()
    }
}

#[test]
fn failed_open_is_bounded_and_leaves_no_client_grant() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register::<Broken, _>(MANIFEST, || Err(Fault(5)))
        .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    assert_eq!(
        host.open(
            &mut service,
            requirement(),
            CONTRACT_VERSION,
            Duration::ZERO
        ),
        Err(Error::InvalidLifetime)
    );
    for _ in 0..130 {
        assert_eq!(
            host.open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME),
            Err(Error::Plugin(Fault(5)))
        );
    }
    let (diagnostics, dropped) = host.diagnostics(MANIFEST.id).unwrap();
    assert_eq!((diagnostics.len(), dropped), (64, 66));
    assert_eq!(
        diagnostics.back().unwrap().event,
        Event::OpenFailed(Error::Plugin(Fault(5)))
    );
    let client = service
        .connect(project, Origin::Cli, Instant::now() + LIFETIME)
        .unwrap();
    assert_eq!(
        service
            .dispatch(client, SERVICE_VERSION, Command::Discover(project))
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
}

struct QuotaProbe {
    project: ProjectHandle,
}

impl Runtime for QuotaProbe {
    fn invoke(
        &mut self,
        _: &str,
        _: &[u8],
        reply: &mut [u8],
        context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        for _ in 0..MAX_SERVICE_CALLS_PER_ACTION {
            if !matches!(
                context.dispatch(Command::Discover(self.project)),
                Ok(Reply::Providers(_))
            ) {
                return Err(Fault(12));
            }
        }
        if !matches!(
            context.dispatch(Command::Discover(self.project)),
            Err(Error::ServiceCallLimit)
        ) {
            return Err(Fault(13));
        }
        reply[0] = 1;
        Ok(1)
    }
}

#[test]
fn action_service_quota_resets_and_implicit_disposal_releases_client_capacity() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    // Exceed the total service client capacity without explicit shutdown.
    // Each dropped host must fence its own client and allow the next open.
    for _ in 0..130 {
        let mut host = Host::new(project, Limits::default()).unwrap();
        host.register(MANIFEST, || Ok(QuotaProbe { project }))
            .unwrap();
        host.set_enabled(MANIFEST.id, true).unwrap();
        let handle = host
            .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
            .unwrap();
        host.grant(
            &mut service,
            handle,
            Scope::Project(project),
            Permission::Discover,
        )
        .unwrap();
    }
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(MANIFEST, || Ok(QuotaProbe { project }))
        .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    let handle = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    host.grant(
        &mut service,
        handle,
        Scope::Project(project),
        Permission::Discover,
    )
    .unwrap();
    let mut output = [0; 4];
    for _ in 0..2 {
        assert_eq!(
            host.invoke(&mut service, handle, ACTION.id, &[], &mut output),
            Ok(1)
        );
        assert_eq!(output[0], 1);
    }
    assert_eq!(
        service
            .audit()
            .filter(|entry| matches!(entry.action, AuditAction::Command(_)))
            .count(),
        2 * MAX_SERVICE_CALLS_PER_ACTION
    );
    assert_eq!(host.close_all(&mut service).closed, 1);
}

struct HealthProbe {
    sessions: [SessionHandle; 2],
}

impl Runtime for HealthProbe {
    fn invoke(
        &mut self,
        _: &str,
        request: &[u8],
        reply: &mut [u8],
        context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        let index = usize::from(request.first().copied().unwrap_or(0));
        let session = self.sessions.get(index).ok_or(Fault(14))?;
        reply[0] = match context.dispatch(Command::ReadHealth(*session)) {
            Ok(Reply::Health(status)) if status.generation == session.generation() => 1,
            Err(Error::Service(ErrorKind::PermissionDenied)) => 2,
            Err(Error::Service(ErrorKind::StaleHandle)) => 3,
            _ => return Err(Fault(15)),
        };
        Ok(1)
    }
}

#[test]
fn health_grants_are_generation_scoped_for_both_transport_providers() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let owner = service
        .connect(project, Origin::Cli, Instant::now() + LIFETIME)
        .unwrap();
    let sessions = [ProviderId::VirtualCan, ProviderId::SyntheticEthernet].map(|provider| {
        service
            .grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(provider),
            )
            .unwrap();
        let Reply::Started(session) = service
            .dispatch(
                owner,
                SERVICE_VERSION,
                Command::StartCapture { project, provider },
            )
            .unwrap()
        else {
            panic!("expected capture session");
        };
        session
    });
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(
        Manifest {
            capabilities: Capabilities {
                discover_capture: false,
                read_capture_health: true,
                receive_capture: false,
            },
            ..MANIFEST
        },
        || Ok(HealthProbe { sessions }),
    )
    .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    let handle = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    assert_eq!(
        host.grant(
            &mut service,
            handle,
            Scope::Project(project),
            Permission::Discover
        ),
        Err(Error::UndeclaredCapability)
    );
    let mut output = [0; 4];
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[0], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 2);
    host.grant(
        &mut service,
        handle,
        Scope::Session(sessions[0]),
        Permission::ReadHealth,
    )
    .unwrap();
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[0], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 1);
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[1], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 2);
    host.grant(
        &mut service,
        handle,
        Scope::Session(sessions[1]),
        Permission::ReadHealth,
    )
    .unwrap();
    service.stop_capture(sessions[0]).unwrap();
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[0], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 3);
    assert_eq!(
        host.invoke(&mut service, handle, ACTION.id, &[1], &mut output),
        Ok(1)
    );
    assert_eq!(output[0], 1);
    host.close_all(&mut service);
    assert!(service.capture(sessions[1]).is_some());
    service.stop_capture(sessions[1]).unwrap();
    service.close_project(project);
}

struct RevocableService {
    service: AppService,
    live: Arc<AtomicBool>,
    bound: Option<SessionHandle>,
}

impl ServiceAccess for RevocableService {
    fn bound_measurement(&self) -> Option<SessionHandle> {
        self.bound
    }

    fn connect_measurement_plugin(
        &mut self,
        project: ProjectHandle,
        session: SessionHandle,
        expiry: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
        self.validate_plugin_measurement(project, session)?;
        ServiceAccess::connect_measurement_plugin(&mut self.service, project, session, expiry)
    }

    fn validate_plugin_measurement(
        &self,
        project: ProjectHandle,
        session: SessionHandle,
    ) -> Result<(), ErrorKind> {
        if self.bound != Some(session) {
            return Err(ErrorKind::PermissionDenied);
        }
        ServiceAccess::validate_plugin_measurement(&self.service, project, session)
    }

    fn connect_plugin(
        &mut self,
        project: ProjectHandle,
        expiry: Instant,
    ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
        ServiceAccess::connect_plugin(&mut self.service, project, expiry)
    }

    fn validate_plugin_client(
        &self,
        project: ProjectHandle,
        client: ClientHandle,
    ) -> Result<(), ErrorKind> {
        if !self.live.load(Ordering::Acquire) {
            return Err(ErrorKind::StaleHandle);
        }
        ServiceAccess::validate_plugin_client(&self.service, project, client)
    }

    fn dispatch_plugin(
        &mut self,
        client: ClientHandle,
        command: Command,
    ) -> Result<Reply, ErrorKind> {
        ServiceAccess::dispatch_plugin(&mut self.service, client, command)
    }

    fn disconnect_plugin(&mut self, client: ClientHandle) {
        ServiceAccess::disconnect_plugin(&mut self.service, client);
    }
}

struct LateReply(Arc<AtomicBool>);

impl Runtime for LateReply {
    fn invoke(
        &mut self,
        _: &str,
        _: &[u8],
        reply: &mut [u8],
        _: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        // Model the owner retiring the project while native code is running.
        self.0.store(false, Ordering::Release);
        reply[0] = 42;
        Ok(1)
    }
}

#[test]
fn shared_service_rejects_and_clears_a_reply_after_owner_retirement() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let live = Arc::new(AtomicBool::new(true));
    let mut access = RevocableService {
        service,
        live: Arc::clone(&live),
        bound: None,
    };
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(MANIFEST, move || Ok(LateReply(Arc::clone(&live))))
        .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    let handle = host
        .open(&mut access, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    let mut reply = [0; 4];
    assert_eq!(
        host.invoke(&mut access, handle, ACTION.id, &[], &mut reply),
        Err(Error::Service(ErrorKind::StaleHandle))
    );
    assert_eq!(reply, [0; 4]);
    assert!(host.commands(&access).is_empty());
    assert_eq!(host.health(handle).unwrap().failed_calls, 1);
    host.close(&mut access, handle).unwrap();
    assert!(access.service.client_summaries().is_empty());
}

#[test]
fn generic_open_inherits_the_service_measurement_and_retires_on_stop() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let owner = service
        .connect(project, Origin::Cli, Instant::now() + LIFETIME)
        .unwrap();
    let provider = ProviderId::VirtualCan;
    service
        .grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(provider),
        )
        .unwrap();
    let Reply::Started(session) = service
        .dispatch(
            owner,
            SERVICE_VERSION,
            Command::StartCapture { project, provider },
        )
        .unwrap()
    else {
        panic!("expected capture session");
    };
    service.disconnect(owner);
    let mut access = RevocableService {
        service,
        live: Arc::new(AtomicBool::new(true)),
        bound: Some(session),
    };
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(MANIFEST, || {
        Ok(LateReply(Arc::new(AtomicBool::new(true))))
    })
    .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    let handle = host
        .open(&mut access, requirement(), CONTRACT_VERSION, LIFETIME)
        .unwrap();
    assert_eq!(
        access.service.client_summaries()[0].plugin_measurement,
        Some(session)
    );
    access.service.stop_capture(session).unwrap();
    assert!(access.service.client_summaries().is_empty());
    assert_eq!(host.reap_measurements(&mut access).closed, 1);
    assert_eq!(host.health(handle), Err(Error::StaleHandle));
    assert_eq!(
        host.open(&mut access, requirement(), CONTRACT_VERSION, LIFETIME),
        Err(Error::Service(ErrorKind::StaleHandle))
    );
}

#[test]
fn project_scoped_plugin_cannot_get_capture_control_grants() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let owner = service
        .connect(project, Origin::Cli, Instant::now() + LIFETIME)
        .unwrap();
    let provider = ProviderId::VirtualCan;
    service
        .grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(provider),
        )
        .unwrap();
    let Reply::Started(session) = service
        .dispatch(
            owner,
            SERVICE_VERSION,
            Command::StartCapture { project, provider },
        )
        .unwrap()
    else {
        panic!("expected capture session");
    };
    let (client, _lease) =
        ServiceAccess::connect_plugin(&mut service, project, Instant::now() + LIFETIME).unwrap();
    for (scope, permission) in [
        (Scope::Project(project), Permission::StartCapture(provider)),
        (Scope::Session(session), Permission::StopCapture),
    ] {
        assert_eq!(
            service.grant(client, scope, permission).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }
    service.stop_capture(session).unwrap();
}
