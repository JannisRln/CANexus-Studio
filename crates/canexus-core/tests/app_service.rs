//! Portable application-service acceptance fixtures.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, AuditAction, ClientHandle, Command, ErrorKind, Origin, Permission,
        PhysicalEndpoint, PhysicalSelection, PhysicalStartError, PhysicalStartRequest,
        PhysicalStarter, ProjectHandle, Reply, Scope, ServiceError, SessionHandle, SERVICE_VERSION,
    },
    ingest::{BatchBudget, IngestConfig},
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider, Transport},
        CaptureSession, FlushClock, SessionConfig, SessionError, SessionPhase,
    },
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(1);

fn service(ethernet: bool) -> AppService {
    AppService::new(
        CaptureProviders::new(ethernet),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    )
}

fn connect(host: &mut AppService, project: ProjectHandle, origin: Origin) -> ClientHandle {
    host.connect(project, origin, Instant::now() + Duration::from_secs(60))
        .unwrap()
}

fn run(
    host: &mut AppService,
    client: ClientHandle,
    command: Command,
) -> Result<Reply, ServiceError> {
    host.dispatch(client, SERVICE_VERSION, command)
}

fn error(result: Result<Reply, ServiceError>, expected: ErrorKind) {
    assert_eq!(result.unwrap_err().kind(), expected);
}

fn start(
    host: &mut AppService,
    client: ClientHandle,
    project: ProjectHandle,
    provider: ProviderId,
) -> SessionHandle {
    let Reply::Started(handle) =
        run(host, client, Command::StartCapture { project, provider }).unwrap()
    else {
        panic!("expected session");
    };
    handle
}

#[test]
fn same_dispatcher_denies_every_origin_until_explicitly_granted() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let command = Command::StartCapture {
        project,
        provider: ProviderId::VirtualCan,
    };
    for origin in [
        Origin::Gui,
        Origin::Cli,
        Origin::Script,
        Origin::Plugin,
        Origin::Macro,
        Origin::Mcp,
        Origin::Assistant,
    ] {
        let client = connect(&mut host, project, origin);
        error(run(&mut host, client, command), ErrorKind::PermissionDenied);
        host.grant(client, Scope::Project(project), Permission::Discover)
            .unwrap();
        error(run(&mut host, client, command), ErrorKind::PermissionDenied);
        let Reply::Providers(providers) =
            run(&mut host, client, Command::Discover(project)).unwrap()
        else {
            panic!("expected discovery");
        };
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, ProviderId::VirtualCan);
        assert!(!providers[0].transmit);
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
        let handle = start(&mut host, client, project, ProviderId::VirtualCan);
        error(
            run(&mut host, client, Command::StopCapture(handle)),
            ErrorKind::PermissionDenied,
        );
        host.grant(client, Scope::Session(handle), Permission::StopCapture)
            .unwrap();
        assert!(matches!(
            run(&mut host, client, Command::StopCapture(handle)).unwrap(),
            Reply::Stopped(_)
        ));
        assert_eq!(host.audit().last().unwrap().origin, Some(origin));
        host.disconnect(client);
    }
}

#[test]
fn virtual_fixture_preserves_generation_and_health_through_dispatch() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Cli);
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let handle = start(&mut host, client, project, ProviderId::VirtualCan);
    let Some(StartedProvider::Can(capture)) = host.capture(handle) else {
        panic!("expected typed CAN session");
    };
    let subscription = capture.subscribe(SOURCE, 1).unwrap();
    let input = capture.input();
    assert_eq!(input.generation(), handle.generation());
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        SOURCE,
        ClockDomainId::new(1),
        TimestampResolution::new(1, 1).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();
    assert!(input
        .poll_virtual(handle.generation(), &mut adapter, script[0].at_tick)
        .unwrap());
    let batch = subscription.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(batch.generation, handle.generation());
    assert_eq!(batch.batch.events()[0].id.source, SOURCE);
    error(
        run(&mut host, client, Command::ReadHealth(handle)),
        ErrorKind::PermissionDenied,
    );
    host.grant(client, Scope::Session(handle), Permission::ReadHealth)
        .unwrap();
    let Reply::Health(status) = run(&mut host, client, Command::ReadHealth(handle)).unwrap() else {
        panic!("expected health");
    };
    assert_eq!(status.generation, handle.generation());
    assert_eq!(status.sources[0].ingest.accepted_events, 1);
    assert_eq!(status.phase, SessionPhase::Running);
    error(
        run(&mut host, client, Command::StopCapture(handle)),
        ErrorKind::PermissionDenied,
    );
    host.grant(client, Scope::Session(handle), Permission::StopCapture)
        .unwrap();
    let Reply::Stopped(status) = run(&mut host, client, Command::StopCapture(handle)).unwrap()
    else {
        panic!("expected stopped");
    };
    assert_eq!(status.phase, SessionPhase::Stopped);
    assert!(host.capture(handle).is_none());
    assert_eq!(
        input.poll_virtual(handle.generation(), &mut adapter, script[0].at_tick),
        Err(SessionError::Stopped)
    );
}

#[test]
fn independent_clients_and_worktrees_cannot_use_each_others_grants() {
    let mut host = service(true);
    let project = host.open_project(&[SOURCE]).unwrap();
    let sibling = host.open_project(&[SOURCE]).unwrap();
    let owner = connect(&mut host, project, Origin::Gui);
    let reader = connect(&mut host, project, Origin::Mcp);
    let other = connect(&mut host, sibling, Origin::Gui);
    host.grant(
        owner,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    host.grant(
        other,
        Scope::Project(sibling),
        Permission::StartCapture(ProviderId::SyntheticEthernet),
    )
    .unwrap();
    error(
        run(
            &mut host,
            owner,
            Command::StartCapture {
                project,
                provider: ProviderId::SyntheticEthernet,
            },
        ),
        ErrorKind::PermissionDenied,
    );
    let can = start(&mut host, owner, project, ProviderId::VirtualCan);
    let ethernet = start(&mut host, other, sibling, ProviderId::SyntheticEthernet);
    assert_ne!(can.generation(), ethernet.generation());
    assert_ne!(can.project(), ethernet.project());
    assert!(matches!(
        host.capture(ethernet),
        Some(StartedProvider::Ethernet(_))
    ));
    host.grant(owner, Scope::Session(can), Permission::ReadHealth)
        .unwrap();
    error(
        run(&mut host, reader, Command::ReadHealth(can)),
        ErrorKind::PermissionDenied,
    );
    error(
        run(&mut host, other, Command::ReadHealth(can)),
        ErrorKind::PermissionDenied,
    );
    assert_eq!(
        host.grant(other, Scope::Session(can), Permission::ReadHealth)
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    host.grant(reader, Scope::Session(can), Permission::ReadHealth)
        .unwrap();
    assert!(matches!(
        run(&mut host, reader, Command::ReadHealth(can)).unwrap(),
        Reply::Health(_)
    ));
    host.revoke(reader, Scope::Session(can), Permission::ReadHealth);
    error(
        run(&mut host, reader, Command::ReadHealth(can)),
        ErrorKind::PermissionDenied,
    );
    host.close_project(project);
    assert!(host.capture(can).is_none());
    assert!(host.capture(ethernet).is_some());
    error(
        run(&mut host, owner, Command::ReadHealth(can)),
        ErrorKind::UnknownClient,
    );
    let reopened = host.open_project(&[SOURCE]).unwrap();
    assert_ne!(reopened, project);
    let new_owner = connect(&mut host, reopened, Origin::Gui);
    error(
        run(&mut host, new_owner, Command::ReadHealth(can)),
        ErrorKind::PermissionDenied,
    );
}

#[test]
fn stopped_handle_cannot_access_replacement_generation() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Script);
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let old = start(&mut host, client, project, ProviderId::VirtualCan);
    host.grant(client, Scope::Session(old), Permission::StopCapture)
        .unwrap();
    host.grant(client, Scope::Session(old), Permission::ReadHealth)
        .unwrap();
    run(&mut host, client, Command::StopCapture(old)).unwrap();
    let new = start(&mut host, client, project, ProviderId::VirtualCan);
    assert_ne!(old, new);
    error(
        run(&mut host, client, Command::ReadHealth(old)),
        ErrorKind::StaleHandle,
    );
    error(
        run(&mut host, client, Command::ReadHealth(new)),
        ErrorKind::PermissionDenied,
    );
    error(
        run(&mut host, client, Command::StopCapture(old)),
        ErrorKind::StaleHandle,
    );
    assert!(host.capture(new).is_some());
}

#[test]
fn version_disabled_provider_and_invalid_scope_fail_closed() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    assert_eq!(
        host.connect(project, Origin::Mcp, Instant::now())
            .unwrap_err()
            .kind(),
        ErrorKind::ExpiredClient
    );
    let client = connect(&mut host, project, Origin::Mcp);
    assert_eq!(
        host.grant(client, Scope::Project(project), Permission::StopCapture)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidScope
    );
    // A disabled provider is rejected at grant time, not at start.
    assert_eq!(
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::SyntheticEthernet),
        )
        .unwrap_err()
        .kind(),
        ErrorKind::Unavailable
    );
    let command = Command::StartCapture {
        project,
        provider: ProviderId::SyntheticEthernet,
    };
    error(
        host.dispatch(client, SERVICE_VERSION + 1, command),
        ErrorKind::IncompatibleVersion,
    );
    error(run(&mut host, client, command), ErrorKind::PermissionDenied);
    host.disconnect(client);
    error(run(&mut host, client, command), ErrorKind::UnknownClient);
}

#[test]
fn registry_and_audit_are_bounded_and_report_overwrite() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Assistant);
    for _ in 0..1100 {
        error(
            run(&mut host, client, Command::Discover(project)),
            ErrorKind::PermissionDenied,
        );
    }
    assert_eq!(host.audit().count(), 1024);
    assert_eq!(host.audit_dropped(), 76);
    assert_eq!(
        host.open_project(&[SOURCE, SOURCE]).unwrap_err().kind(),
        ErrorKind::InvalidSources
    );
    for _ in 1..32 {
        host.open_project(&[SOURCE]).unwrap();
    }
    assert_eq!(
        host.open_project(&[SOURCE]).unwrap_err().kind(),
        ErrorKind::LimitReached
    );
}

/// Starts a real virtual-CAN typed session as a stand-in for a driver backend.
struct MockStarter {
    starts: Arc<AtomicUsize>,
    fail: bool,
}

impl PhysicalStarter for MockStarter {
    fn backend(&self) -> &'static str {
        "mock-vendor"
    }

    fn transport(&self) -> Transport {
        Transport::Can
    }

    fn start(
        &self,
        request: PhysicalStartRequest<'_>,
    ) -> Result<StartedProvider, PhysicalStartError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(PhysicalStartError("no adapter".into()));
        }
        CaptureSession::start(request.config, request.budget, request.sources)
            .map(StartedProvider::Can)
            .map_err(|error| PhysicalStartError(format!("{error:?}")))
    }
}

fn endpoint(device: u32, channel: u32, transmit_capable: bool) -> PhysicalEndpoint {
    PhysicalEndpoint {
        backend: "mock-vendor",
        transport: Transport::Can,
        device,
        channel,
        controller: 0,
        transmit_capable,
    }
}

fn physical_host(fail: bool) -> (AppService, Arc<AtomicUsize>) {
    let mut host = service(false);
    let starts = Arc::new(AtomicUsize::new(0));
    host.register_physical(Box::new(MockStarter {
        starts: Arc::clone(&starts),
        fail,
    }))
    .unwrap();
    (host, starts)
}

fn start_physical(project: ProjectHandle, endpoints: &[PhysicalEndpoint]) -> Command {
    Command::StartPhysical {
        project,
        selection: PhysicalSelection::new(endpoints).unwrap(),
    }
}

#[test]
fn physical_start_needs_an_exact_grant_per_endpoint() {
    let (mut host, starts) = physical_host(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let a = endpoint(7, 0, false);
    let b = endpoint(7, 1, false);
    let command = start_physical(project, &[a, b]);
    // No grant at all.
    error(run(&mut host, client, command), ErrorKind::PermissionDenied);
    // Only one of the two endpoints, wrong device and transmit-capable
    // variants do not authorize the selection.
    for granted in [a, endpoint(8, 1, false), endpoint(7, 1, true)] {
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartPhysical(granted),
        )
        .unwrap();
    }
    error(run(&mut host, client, command), ErrorKind::PermissionDenied);
    assert_eq!(
        starts.load(Ordering::SeqCst),
        0,
        "hook not called when denied"
    );
    // A physical grant never implies virtual capture or discovery.
    error(
        run(
            &mut host,
            client,
            Command::StartCapture {
                project,
                provider: ProviderId::VirtualCan,
            },
        ),
        ErrorKind::PermissionDenied,
    );
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartPhysical(b),
    )
    .unwrap();
    let Reply::Started(handle) = run(&mut host, client, command).unwrap() else {
        panic!("expected session");
    };
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(matches!(
        host.capture(handle),
        Some(StartedProvider::Can(_))
    ));
    // Owner stop (safety path) and stale handle afterwards.
    let status = host.stop_capture(handle).unwrap();
    assert!(matches!(status.phase, SessionPhase::Stopped));
    assert_eq!(
        host.stop_capture(handle).unwrap_err().kind(),
        ErrorKind::StaleHandle
    );
    assert!(host.capture(handle).is_none());
    let actions: Vec<_> = host.audit().map(|e| (e.action, e.outcome)).collect();
    assert!(actions.contains(&(AuditAction::Command(command), Ok(()))));
    assert!(actions.contains(&(AuditAction::OwnerStop(handle), Ok(()))));
    assert!(actions.contains(&(
        AuditAction::Command(command),
        Err(ErrorKind::PermissionDenied)
    )));
}

#[test]
fn physical_grants_for_unknown_or_mismatched_backends_are_rejected() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let grant = |host: &mut AppService, e| {
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartPhysical(e),
        )
        .unwrap_err()
        .kind()
    };
    // No backend registered.
    assert_eq!(
        grant(&mut host, endpoint(1, 0, false)),
        ErrorKind::Unavailable
    );
    let starts = Arc::new(AtomicUsize::new(0));
    host.register_physical(Box::new(MockStarter {
        starts,
        fail: false,
    }))
    .unwrap();
    assert_eq!(
        host.register_physical(Box::new(MockStarter {
            starts: Arc::default(),
            fail: false
        }))
        .unwrap_err()
        .kind(),
        ErrorKind::InvalidScope
    );
    let mut other = endpoint(1, 0, false);
    other.backend = "other";
    assert_eq!(grant(&mut host, other), ErrorKind::Unavailable);
    let mut wrong_transport = endpoint(1, 0, false);
    wrong_transport.transport = Transport::Ethernet;
    assert_eq!(grant(&mut host, wrong_transport), ErrorKind::Unavailable);
    // Selections are validated: empty, duplicate and mixed backends.
    assert!(PhysicalSelection::new(&[]).is_err());
    assert!(PhysicalSelection::new(&[endpoint(1, 0, false), endpoint(1, 0, false)]).is_err());
    assert!(PhysicalSelection::new(&[endpoint(1, 0, false), other]).is_err());
    let many: Vec<_> = (0..9).map(|c| endpoint(1, c, false)).collect();
    assert!(PhysicalSelection::new(&many).is_err());
    // Rejected grants are audited as owner events.
    assert!(host
        .audit()
        .any(|e| matches!(e.action, AuditAction::Grant(..))
            && e.outcome == Err(ErrorKind::Unavailable)));
}

#[test]
fn physical_start_failure_is_a_provider_failure_and_leaves_no_session() {
    let (mut host, starts) = physical_host(true);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let e = endpoint(3, 0, false);
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartPhysical(e),
    )
    .unwrap();
    let command = start_physical(project, &[e]);
    let err = run(&mut host, client, command).unwrap_err();
    assert!(matches!(err, ServiceError::Physical(_)));
    assert_eq!(err.kind(), ErrorKind::ProviderFailure);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        host.audit().last().unwrap().outcome,
        Err(ErrorKind::ProviderFailure)
    );
}

#[test]
fn physical_grant_is_project_scoped_and_expires_with_close() {
    let (mut host, _) = physical_host(false);
    let p1 = host.open_project(&[SOURCE]).unwrap();
    let p2 = host.open_project(&[SOURCE]).unwrap();
    let c1 = connect(&mut host, p1, Origin::Gui);
    let e = endpoint(5, 0, false);
    host.grant(c1, Scope::Project(p1), Permission::StartPhysical(e))
        .unwrap();
    // Another project's scope is denied for this client.
    assert_eq!(
        host.grant(c1, Scope::Project(p2), Permission::StartPhysical(e))
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    error(
        run(&mut host, c1, start_physical(p2, &[e])),
        ErrorKind::PermissionDenied,
    );
    let Reply::Started(handle) = run(&mut host, c1, start_physical(p1, &[e])).unwrap() else {
        panic!("expected session");
    };
    host.close_project(p1);
    assert!(host.capture(handle).is_none());
    error(
        run(&mut host, c1, start_physical(p1, &[e])),
        ErrorKind::UnknownClient,
    );
    assert!(host
        .audit()
        .any(|entry| entry.action == AuditAction::CloseProject(p1)));
}

#[test]
fn owner_mutations_are_audited_and_floods_cannot_evict_them() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Cli);
    let scope = Scope::Project(project);
    host.grant(client, scope, Permission::Discover).unwrap();
    host.revoke(client, scope, Permission::Discover);
    host.grant(
        client,
        scope,
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let handle = start(&mut host, client, project, ProviderId::VirtualCan);
    host.stop_capture(handle).unwrap();
    // Denied/unknown clients flood the rejected ring.
    let intruder = connect(&mut host, project, Origin::Mcp);
    host.disconnect(intruder);
    for _ in 0..3000 {
        error(
            run(&mut host, intruder, Command::Discover(project)),
            ErrorKind::UnknownClient,
        );
    }
    assert_eq!(host.audit_dropped_accepted(), 0);
    assert_eq!(host.audit_dropped_rejected(), 3000 - 1024);
    assert_eq!(host.audit_dropped(), 3000 - 1024);
    let kinds: Vec<_> = host.audit().map(|e| e.action).collect();
    assert!(kinds.contains(&AuditAction::Grant(scope, Permission::Discover)));
    assert!(kinds.contains(&AuditAction::Revoke(scope, Permission::Discover)));
    assert!(kinds.contains(&AuditAction::OwnerStop(handle)));
    assert!(kinds.contains(&AuditAction::Disconnect));
    // Chronological across both rings.
    let seqs: Vec<_> = host.audit().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));
    // The owner ring is bounded too and reports overwrite.
    for _ in 0..1100 {
        host.revoke(client, scope, Permission::Discover);
    }
    assert!(host.audit_dropped_accepted() > 0);
    host.close_project(project);
    assert_eq!(
        host.audit().last().unwrap().action,
        AuditAction::CloseProject(project)
    );
}

#[test]
fn routine_health_polling_cannot_evict_owner_and_start_records() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let scope = Scope::Project(project);
    host.grant(
        client,
        scope,
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let handle = start(&mut host, client, project, ProviderId::VirtualCan);
    host.grant(client, Scope::Session(handle), Permission::ReadHealth)
        .unwrap();
    for _ in 0..3000 {
        run(&mut host, client, Command::ReadHealth(handle)).unwrap();
    }
    assert_eq!(host.audit_dropped_routine(), 3000 - 1024);
    assert_eq!(host.audit_dropped_accepted(), 0);
    host.stop_capture(handle).unwrap();
    let actions: Vec<_> = host.audit().map(|e| e.action).collect();
    assert!(actions.contains(&AuditAction::Grant(
        scope,
        Permission::StartCapture(ProviderId::VirtualCan)
    )));
    assert!(actions
        .iter()
        .any(|a| matches!(a, AuditAction::Command(Command::StartCapture { .. }))));
    assert!(actions.contains(&AuditAction::OwnerStop(handle)));
    let seqs: Vec<_> = host.audit().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));
}
