//! Portable application-service acceptance fixtures.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, ApprovalInfo, AuditAction, AuditRing, AuthDenied, Authenticator, ClientHandle,
        ClientLimits, Command, DiscoveredEndpoint, ErrorKind, HardwareDiscovery, HostError,
        OperationEvent, OperationState, Origin, Permission, PhysicalEndpoint, PhysicalSelection,
        PhysicalStartError, PhysicalStartRequest, PhysicalStarter, ProjectDetails, ProjectHandle,
        ProjectInfoProvider, Reply, ResourceInfo, ResourceStatus, RevokeReason, Scope,
        ServiceError, SessionHandle, TraceProvider, TraceQuery, TraceRow, TraceSelector,
        TxArmRequest, TxAuthority, TxEndpoint, MAX_DISCOVERED_ENDPOINTS, MAX_DISCOVERED_TEXT,
        MAX_RECORDS_PER_CLIENT, MAX_RESULT_BYTES, MAX_TRACE_PAGE, SERVICE_VERSION,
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

/// Accepts exactly one bearer token for external adapters.
struct TokenAuth;

impl Authenticator for TokenAuth {
    fn authenticate(&mut self, _origin: Origin, credentials: &[u8]) -> Result<(), AuthDenied> {
        if credentials == b"test-token" {
            Ok(())
        } else {
            Err(AuthDenied)
        }
    }
}

fn bare_service(ethernet: bool) -> AppService {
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

fn service(ethernet: bool) -> AppService {
    let mut host = bare_service(ethernet);
    host.set_authenticator(Box::new(TokenAuth));
    host
}

fn connect(host: &mut AppService, project: ProjectHandle, origin: Origin) -> ClientHandle {
    let expiry = Instant::now() + Duration::from_secs(60);
    if origin.is_external() {
        host.connect_authenticated(project, origin, expiry, b"test-token")
            .unwrap()
    } else {
        host.connect(project, origin, expiry).unwrap()
    }
}

fn unthrottle(host: &mut AppService, client: ClientHandle) {
    host.set_client_limits(
        client,
        ClientLimits {
            max_in_flight: 8,
            max_commands: 10_000,
            window: Duration::from_secs(60),
        },
    )
    .unwrap();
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
        if origin == Origin::Plugin {
            // Plugins may discover and observe, but capture control belongs
            // to the measurement owner even for project-scoped clients.
            assert_eq!(
                host.grant(
                    client,
                    Scope::Project(project),
                    Permission::StartCapture(ProviderId::VirtualCan),
                )
                .unwrap_err()
                .kind(),
                ErrorKind::PermissionDenied
            );
            error(run(&mut host, client, command), ErrorKind::PermissionDenied);
            let owner = connect(&mut host, project, Origin::Gui);
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let handle = start(&mut host, owner, project, ProviderId::VirtualCan);
            assert_eq!(
                host.grant(client, Scope::Session(handle), Permission::StopCapture)
                    .unwrap_err()
                    .kind(),
                ErrorKind::PermissionDenied
            );
            error(
                run(&mut host, client, Command::StopCapture(handle)),
                ErrorKind::PermissionDenied,
            );
            error(
                run(&mut host, client, Command::ReadHealth(handle)),
                ErrorKind::PermissionDenied,
            );
            host.grant(client, Scope::Session(handle), Permission::ReadHealth)
                .unwrap();
            assert!(matches!(
                run(&mut host, client, Command::ReadHealth(handle)).unwrap(),
                Reply::Health(_)
            ));
            assert_eq!(host.audit().last().unwrap().origin, Some(origin));
            host.grant(owner, Scope::Session(handle), Permission::StopCapture)
                .unwrap();
            assert!(matches!(
                run(&mut host, owner, Command::StopCapture(handle)).unwrap(),
                Reply::Stopped(_)
            ));
            host.disconnect(owner);
            host.disconnect(client);
            continue;
        }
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
        host.connect(project, Origin::Script, Instant::now())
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
    let client = connect(&mut host, project, Origin::Script);
    host.set_client_limits(
        client,
        ClientLimits {
            max_in_flight: 1,
            max_commands: 10_000,
            window: Duration::from_secs(60),
        },
    )
    .unwrap();
    for _ in 0..1100 {
        error(
            run(&mut host, client, Command::Discover(project)),
            ErrorKind::PermissionDenied,
        );
    }
    // 1024 retained rejected entries plus the routine connect record.
    assert_eq!(host.audit().count(), 1025);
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
fn physical_selection_rejects_the_same_resource_in_different_opening_modes() {
    let a = endpoint(7, 0, false);
    let b = endpoint(7, 0, true);
    assert_eq!(
        PhysicalSelection::new(&[a, b]).unwrap_err().kind(),
        ErrorKind::InvalidSources
    );
    let mut other_controller = b;
    other_controller.controller = 1;
    assert!(PhysicalSelection::new(&[a, other_controller]).is_ok());
}

#[test]
fn physical_reservations_are_exclusive_across_projects_and_reusable_after_stop() {
    let (mut host, starts) = physical_host(false);
    let p1 = host.open_project(&[SOURCE]).unwrap();
    let p2 = host.open_project(&[SOURCE]).unwrap();
    let c1 = connect(&mut host, p1, Origin::Gui);
    let c2 = connect(&mut host, p2, Origin::Cli);
    let read_only = endpoint(7, 0, false);
    let transmit = endpoint(7, 0, true);
    let independent = endpoint(7, 1, false);
    for (client, project, ep) in [
        (c1, p1, read_only),
        (c2, p2, transmit),
        (c2, p2, independent),
    ] {
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartPhysical(ep),
        )
        .unwrap();
    }

    let first = start_physical_session(&mut host, c1, p1, read_only);
    error(
        run(&mut host, c1, start_physical(p1, &[read_only])),
        ErrorKind::ResourceBusy,
    );
    let conflict = start_physical(p2, &[independent, transmit]);
    error(run(&mut host, c2, conflict), ErrorKind::ResourceBusy);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(host.audit().any(|entry| {
        entry.action == AuditAction::Command(conflict)
            && entry.outcome == Err(ErrorKind::ResourceBusy)
    }));

    // A rejected multi-endpoint start did not reserve the independent endpoint.
    let second = start_physical_session(&mut host, c2, p2, independent);
    assert_ne!(first, second);
    host.stop_capture(first).unwrap();
    let third = start_physical_session(&mut host, c2, p2, transmit);
    assert_ne!(first, third);
    assert_eq!(starts.load(Ordering::SeqCst), 3);
    host.close_project(p2);
    assert!(host.capture(second).is_none());
    assert!(host.capture(third).is_none());

    // Project close releases the same resource for another live project.
    let fourth = start_physical_session(&mut host, c1, p1, read_only);
    assert_ne!(first, fourth);
    host.stop_capture(fourth).unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 4);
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
    // Failed starts never register a reservation; retry reaches the backend.
    error(run(&mut host, client, command), ErrorKind::ProviderFailure);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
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
    unthrottle(&mut host, client);
    for _ in 0..3000 {
        run(&mut host, client, Command::ReadHealth(handle)).unwrap();
    }
    // 3000 health reads, the routine connect and the start-session reads.
    assert_eq!(host.audit_dropped_routine(), 3001 - 1024);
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

// ---- DEV-017 contract v2: TX authority, operations, queries, adapters ----

type TxLog = Arc<Mutex<Vec<String>>>;

/// Virtual-fixture arming hook that records every call it receives.
struct FakeTx {
    log: TxLog,
    fail: bool,
}

impl TxAuthority for FakeTx {
    fn arm(&mut self, request: TxArmRequest) -> Result<(), HostError> {
        if self.fail {
            return Err(HostError("bridge refused".into()));
        }
        self.log
            .lock()
            .unwrap()
            .push(format!("arm {:?}", request.endpoint));
        Ok(())
    }

    fn disarm(&mut self, _session: SessionHandle, endpoint: TxEndpoint) {
        self.log
            .lock()
            .unwrap()
            .push(format!("disarm {endpoint:?}"));
    }

    fn stop_all(&mut self, _project: ProjectHandle) {
        self.log.lock().unwrap().push("stop_all".into());
    }
}

const VCH: TxEndpoint = TxEndpoint::Virtual(1);
const VCH2: TxEndpoint = TxEndpoint::Virtual(2);

struct Fixture {
    host: AppService,
    project: ProjectHandle,
    session: SessionHandle,
    log: TxLog,
}

/// A running virtual capture with the arming hook installed. The session is
/// started by an owner-side client that is then disconnected.
fn fixture() -> Fixture {
    let mut host = service(false);
    let log: TxLog = Arc::default();
    host.set_tx_authority(Box::new(FakeTx {
        log: Arc::clone(&log),
        fail: false,
    }));
    let project = host.open_project(&[SOURCE]).unwrap();
    let starter = connect(&mut host, project, Origin::Gui);
    host.grant(
        starter,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let session = start(&mut host, starter, project, ProviderId::VirtualCan);
    host.disconnect(starter);
    Fixture {
        host,
        project,
        session,
        log,
    }
}

fn arm(session: SessionHandle, endpoint: TxEndpoint) -> Command {
    Command::ArmTransmit { session, endpoint }
}

fn approve_arm(f: &mut Fixture, client: ClientHandle, endpoint: TxEndpoint) {
    f.host
        .grant(
            client,
            Scope::Session(f.session),
            Permission::ArmTransmit(endpoint),
        )
        .unwrap();
}

/// The (command id, outcome) trail of one client, independent of handles.
fn trail(host: &AppService, client: ClientHandle) -> Vec<(String, Result<(), ErrorKind>)> {
    host.audit()
        .filter(|e| e.client == Some(client))
        .map(|e| {
            let label = match e.action {
                AuditAction::Command(c) => c.descriptor().id.to_string(),
                AuditAction::Grant(_, p) => format!("grant {:?}", std::mem::discriminant(&p)),
                other => format!("{:?}", std::mem::discriminant(&other)),
            };
            (label, e.outcome)
        })
        .collect()
}

#[test]
fn same_arm_from_gui_and_cli_entry_points_is_equivalent() {
    let mut trails = Vec::new();
    let mut approvals: Vec<Vec<ApprovalInfo>> = Vec::new();
    for origin in [Origin::Gui, Origin::Cli] {
        let mut f = fixture();
        let client = connect(&mut f.host, f.project, origin);
        // Not armable before an exact approval.
        error(
            run(&mut f.host, client, arm(f.session, VCH)),
            ErrorKind::PermissionDenied,
        );
        approve_arm(&mut f, client, VCH);
        assert!(matches!(
            run(&mut f.host, client, arm(f.session, VCH)).unwrap(),
            Reply::TxArmed { changed: true }
        ));
        assert_eq!(f.host.armed_endpoints(f.session), vec![VCH]);
        assert_eq!(*f.log.lock().unwrap(), vec![format!("arm {VCH:?}")]);
        assert!(matches!(
            run(&mut f.host, client, arm(f.session, VCH)).unwrap(),
            Reply::TxArmed { changed: false }
        ));
        assert!(matches!(
            run(
                &mut f.host,
                client,
                Command::DisarmTransmit {
                    session: f.session,
                    endpoint: VCH
                }
            )
            .unwrap(),
            Reply::TxDisarmed { count: 1 }
        ));
        trails.push(trail(&f.host, client));
        approvals.push(f.host.active_approvals());
    }
    assert_eq!(trails[0], trails[1]);
    assert!(trails[0].iter().any(|(id, r)| id == "tx.arm" && r.is_err()));
    assert!(trails[0].iter().any(|(id, r)| id == "tx.arm" && r.is_ok()));
    assert!(trails[0].iter().any(|(id, _)| id == "tx.disarm"));
    // Disarm consumed the approval: re-arming needs a fresh owner approval.
    assert!(approvals.iter().all(Vec::is_empty));
}

#[test]
fn approvals_listing_is_exact_inspectable_and_per_endpoint() {
    let mut f = fixture();
    let gui = connect(&mut f.host, f.project, Origin::Gui);
    let script = connect(&mut f.host, f.project, Origin::Script);
    assert!(f.host.active_approvals().is_empty());
    approve_arm(&mut f, gui, VCH);
    approve_arm(&mut f, script, VCH2);
    let list = f.host.active_approvals();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].client, gui);
    assert_eq!(list[0].origin, Origin::Gui);
    assert_eq!(list[0].session, f.session);
    assert_eq!(list[0].generation, f.session.generation());
    assert_eq!(list[0].endpoint, VCH);
    assert_eq!(list[0].permission, Permission::ArmTransmit(VCH));
    assert!(!list[0].armed);
    assert!(list[0].since <= list[1].since);
    // The approval is per endpoint: it does not arm another endpoint.
    error(
        run(&mut f.host, gui, arm(f.session, VCH2)),
        ErrorKind::PermissionDenied,
    );
    run(&mut f.host, gui, arm(f.session, VCH)).unwrap();
    assert!(f.host.active_approvals().iter().any(|a| a.armed));
    // Explicit revoke removes the listing entry and disarms.
    f.host
        .revoke(gui, Scope::Session(f.session), Permission::ArmTransmit(VCH));
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert_eq!(f.host.active_approvals().len(), 1);
    assert!(f.log.lock().unwrap().contains(&format!("disarm {VCH:?}")));
}

#[test]
fn plugin_and_external_clients_never_get_active_operation_permission() {
    let mut f = fixture();
    for origin in [Origin::Plugin, Origin::Mcp, Origin::Assistant] {
        let client = connect(&mut f.host, f.project, origin);
        for permission in [
            Permission::ArmTransmit(VCH),
            Permission::Transmit(VCH),
            Permission::DiagnosticRequest(VCH),
            Permission::CalibrationWrite(VCH),
        ] {
            let denied = f
                .host
                .grant(client, Scope::Session(f.session), permission)
                .unwrap_err();
            assert_eq!(denied.kind(), ErrorKind::PermissionDenied);
        }
        error(
            run(&mut f.host, client, arm(f.session, VCH)),
            ErrorKind::PermissionDenied,
        );
        // Read permissions stay grantable.
        f.host
            .grant(client, Scope::Session(f.session), Permission::ReadHealth)
            .unwrap();
    }
    assert!(f.host.active_approvals().is_empty());
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert!(f.log.lock().unwrap().is_empty());
    // A listen-only physical endpoint can never be approved for anyone.
    let (mut host, _) = physical_host(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartPhysical(endpoint(1, 0, false)),
    )
    .unwrap();
    let handle = start_physical_session(&mut host, client, project, endpoint(1, 0, false));
    let listen_only = TxEndpoint::Physical(endpoint(1, 0, false));
    assert_eq!(
        host.grant(
            client,
            Scope::Session(handle),
            Permission::ArmTransmit(listen_only)
        )
        .unwrap_err()
        .kind(),
        ErrorKind::InvalidScope
    );
}

fn start_physical_session(
    host: &mut AppService,
    client: ClientHandle,
    project: ProjectHandle,
    ep: PhysicalEndpoint,
) -> SessionHandle {
    let Reply::Started(handle) = run(host, client, start_physical(project, &[ep])).unwrap() else {
        panic!("expected session");
    };
    handle
}

#[test]
fn physical_arm_approval_is_exact_per_endpoint_and_session() {
    let (mut host, _) = physical_host(false);
    let log: TxLog = Arc::default();
    host.set_tx_authority(Box::new(FakeTx {
        log: Arc::clone(&log),
        fail: false,
    }));
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let (a, b) = (endpoint(1, 0, true), endpoint(1, 1, true));
    for e in [a, b] {
        host.grant(
            client,
            Scope::Project(project),
            Permission::StartPhysical(e),
        )
        .unwrap();
    }
    let handle = start_physical_session(&mut host, client, project, a);
    host.grant(
        client,
        Scope::Session(handle),
        Permission::ArmTransmit(TxEndpoint::Physical(a)),
    )
    .unwrap();
    run(&mut host, client, arm(handle, TxEndpoint::Physical(a))).unwrap();
    error(
        run(&mut host, client, arm(handle, TxEndpoint::Physical(b))),
        ErrorKind::PermissionDenied,
    );
    // A new session generation needs a new approval.
    host.stop_capture(handle).unwrap();
    let again = start_physical_session(&mut host, client, project, a);
    assert_ne!(again, handle);
    error(
        run(&mut host, client, arm(again, TxEndpoint::Physical(a))),
        ErrorKind::PermissionDenied,
    );
}

#[test]
fn arm_without_authority_or_with_failing_authority_stays_disarmed() {
    let mut f = fixture();
    let client = connect(&mut f.host, f.project, Origin::Gui);
    approve_arm(&mut f, client, VCH);
    // Service without installed authority: unavailable.
    let mut bare = service(false);
    let project = bare.open_project(&[SOURCE]).unwrap();
    let c = connect(&mut bare, project, Origin::Gui);
    bare.grant(
        c,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let handle = start(&mut bare, c, project, ProviderId::VirtualCan);
    bare.grant(c, Scope::Session(handle), Permission::ArmTransmit(VCH))
        .unwrap();
    error(run(&mut bare, c, arm(handle, VCH)), ErrorKind::Unavailable);
    assert!(bare.armed_endpoints(handle).is_empty());
    // Failing hook: provider failure, not armed, refusal audited.
    let mut failing = service(false);
    failing.set_tx_authority(Box::new(FakeTx {
        log: Arc::default(),
        fail: true,
    }));
    let project = failing.open_project(&[SOURCE]).unwrap();
    let c = connect(&mut failing, project, Origin::Cli);
    failing
        .grant(
            c,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    let handle = start(&mut failing, c, project, ProviderId::VirtualCan);
    failing
        .grant(c, Scope::Session(handle), Permission::ArmTransmit(VCH))
        .unwrap();
    error(
        run(&mut failing, c, arm(handle, VCH)),
        ErrorKind::ProviderFailure,
    );
    assert!(failing.armed_endpoints(handle).is_empty());
    assert!(failing.audit().any(|e| matches!(
        e.action,
        AuditAction::Command(Command::ArmTransmit { .. })
    ) && e.outcome == Err(ErrorKind::ProviderFailure)));
}

#[test]
fn disarm_and_stop_all_are_always_permitted_and_never_throttled() {
    let mut f = fixture();
    let armer = connect(&mut f.host, f.project, Origin::Gui);
    approve_arm(&mut f, armer, VCH);
    approve_arm(&mut f, armer, VCH2);
    run(&mut f.host, armer, arm(f.session, VCH)).unwrap();
    run(&mut f.host, armer, arm(f.session, VCH2)).unwrap();
    // Even a plugin or MCP client without any grant can disarm and stop all.
    let plugin = connect(&mut f.host, f.project, Origin::Plugin);
    let mcp = connect(&mut f.host, f.project, Origin::Mcp);
    f.host
        .set_client_limits(
            plugin,
            ClientLimits {
                max_in_flight: 1,
                max_commands: 1,
                window: Duration::from_secs(60),
            },
        )
        .unwrap();
    // Exhaust the plugin's budget; the safety commands still pass.
    run(&mut f.host, plugin, Command::ProjectInfo(f.project)).ok();
    error(
        run(&mut f.host, plugin, Command::ProjectInfo(f.project)),
        ErrorKind::RateLimited,
    );
    assert!(matches!(
        run(
            &mut f.host,
            plugin,
            Command::DisarmTransmit {
                session: f.session,
                endpoint: VCH
            }
        )
        .unwrap(),
        Reply::TxDisarmed { count: 1 }
    ));
    assert_eq!(f.host.armed_endpoints(f.session), vec![VCH2]);
    assert!(matches!(
        run(&mut f.host, mcp, Command::StopAllTx(f.project)).unwrap(),
        Reply::TxStopped { count: 1 }
    ));
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert!(f.host.active_approvals().is_empty());
    assert!(f.log.lock().unwrap().contains(&"stop_all".to_string()));
    // The safety grant does not exist and cannot be granted.
    assert_eq!(
        f.host
            .grant(mcp, Scope::Project(f.project), Permission::SafetyStop)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidScope
    );
    // Disarm of a stopped (stale) session is idempotent, not an error.
    let stale = f.session;
    f.host.stop_capture(stale).unwrap();
    assert!(matches!(
        run(
            &mut f.host,
            mcp,
            Command::DisarmTransmit {
                session: stale,
                endpoint: VCH
            }
        )
        .unwrap(),
        Reply::TxDisarmed { count: 0 }
    ));
    // The owner path needs no client at all and is audited.
    f.host.stop_all_tx(f.project);
    assert!(f
        .host
        .audit()
        .any(|e| e.action == AuditAction::OwnerStopAllTx(f.project)));
    // A client of another project cannot use them (isolation, not a grant).
    let other = f.host.open_project(&[SOURCE]).unwrap();
    let outsider = connect(&mut f.host, other, Origin::Gui);
    error(
        run(&mut f.host, outsider, Command::StopAllTx(f.project)),
        ErrorKind::PermissionDenied,
    );
}

#[test]
fn stale_disarm_does_not_notify_reopened_endpoint() {
    let mut f = fixture();
    let client = connect(&mut f.host, f.project, Origin::Gui);
    approve_arm(&mut f, client, VCH);
    run(&mut f.host, client, arm(f.session, VCH)).unwrap();
    let stale = f.session;
    f.host.stop_capture(stale).unwrap();
    f.host
        .grant(
            client,
            Scope::Project(f.project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    f.session = start(&mut f.host, client, f.project, ProviderId::VirtualCan);
    approve_arm(&mut f, client, VCH);
    run(&mut f.host, client, arm(f.session, VCH)).unwrap();
    let before = f.log.lock().unwrap().len();
    assert!(matches!(
        run(
            &mut f.host,
            client,
            Command::DisarmTransmit {
                session: stale,
                endpoint: VCH,
            },
        )
        .unwrap(),
        Reply::TxDisarmed { count: 0 }
    ));
    assert_eq!(f.log.lock().unwrap().len(), before);
    assert_eq!(f.host.armed_endpoints(f.session), vec![VCH]);
    // The same safety command against the live generation is still effective.
    assert!(matches!(
        run(
            &mut f.host,
            client,
            Command::DisarmTransmit {
                session: f.session,
                endpoint: VCH,
            },
        )
        .unwrap(),
        Reply::TxDisarmed { count: 1 }
    ));
}

#[test]
fn approvals_are_revoked_on_stop_close_expiry_and_stale_generation() {
    // Session stop.
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Gui);
    approve_arm(&mut f, c, VCH);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    f.host.stop_capture(f.session).unwrap();
    assert!(f.host.active_approvals().is_empty());
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert!(f.log.lock().unwrap().contains(&format!("disarm {VCH:?}")));
    assert!(f.host.audit().any(|e| matches!(
        e.action,
        AuditAction::ApprovalRevoked {
            reason: RevokeReason::SessionStopped,
            ..
        }
    )));
    // Stale generation: the old handle never matches a restarted session.
    error(
        run(&mut f.host, c, arm(f.session, VCH)),
        ErrorKind::StaleHandle,
    );

    // Project close.
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Cli);
    approve_arm(&mut f, c, VCH);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    f.host.close_project(f.project);
    assert!(f.host.active_approvals().is_empty());
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert!(f.log.lock().unwrap().contains(&"stop_all".to_string()));

    // Client expiry: a short-lived client is swept without any dispatch.
    let mut f = fixture();
    let short = f
        .host
        .connect(
            f.project,
            Origin::Script,
            Instant::now() + Duration::from_millis(40),
        )
        .unwrap();
    approve_arm(&mut f, short, VCH);
    run(&mut f.host, short, arm(f.session, VCH)).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    f.host.sweep_expired();
    assert!(f.host.active_approvals().is_empty());
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert!(f.host.audit().any(|e| matches!(
        e.action,
        AuditAction::ApprovalRevoked {
            reason: RevokeReason::ClientExpired,
            ..
        }
    )));
    error(
        run(&mut f.host, short, arm(f.session, VCH)),
        ErrorKind::ExpiredClient,
    );

    // Disconnect.
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Macro);
    approve_arm(&mut f, c, VCH);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    f.host.disconnect(c);
    assert!(f.host.active_approvals().is_empty());
    assert!(f.host.armed_endpoints(f.session).is_empty());
}

fn transmit_op_fixture() -> (Fixture, ClientHandle) {
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Gui);
    approve_arm(&mut f, c, VCH);
    f.host
        .grant(c, Scope::Session(f.session), Permission::Transmit(VCH))
        .unwrap();
    (f, c)
}

#[test]
fn operations_need_approval_and_armed_endpoint_and_carry_the_generation() {
    let (mut f, c) = transmit_op_fixture();
    let scope = Scope::Session(f.session);
    // Approved but not armed: refused (DEV-DEC-016 second condition).
    assert_eq!(
        f.host
            .begin_operation(c, SERVICE_VERSION, scope, Permission::Transmit(VCH))
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    let id = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::Transmit(VCH))
        .unwrap();
    assert_eq!(
        f.host.operation_status(c, id).unwrap().state,
        OperationState::Pending
    );
    f.host.start_operation(c, id).unwrap();
    assert_eq!(
        f.host.operation_status(c, id).unwrap().state,
        OperationState::Running
    );
    f.host.complete_operation(id, scope, vec![1, 2, 3]).unwrap();
    let status = f.host.operation_status(c, id).unwrap();
    assert_eq!(status.state, OperationState::Done);
    let result = status.result.unwrap();
    assert_eq!(result.scope, scope);
    assert_eq!(result.bytes, vec![1, 2, 3]);
    // A finished operation cannot be delivered twice.
    assert!(f.host.complete_operation(id, scope, vec![9]).is_err());
    // Another client cannot see or cancel it.
    let other = connect(&mut f.host, f.project, Origin::Cli);
    assert!(f.host.operation_status(other, id).is_err());
    assert!(f.host.cancel_operation(other, id).is_err());
    // Audit trail: begin, dispatch, complete.
    let events: Vec<_> = f
        .host
        .audit()
        .filter_map(|e| match e.action {
            AuditAction::Operation(i, ev) if i == id => Some(ev),
            _ => None,
        })
        .collect();
    assert_eq!(
        events,
        vec![
            OperationEvent::Begin,
            OperationEvent::Dispatch,
            OperationEvent::Complete,
            // The repeated delivery above was refused and audited.
            OperationEvent::RejectResult
        ]
    );
}

#[test]
fn stale_async_results_are_rejected_at_delivery() {
    let (mut f, c) = transmit_op_fixture();
    let scope = Scope::Session(f.session);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();

    // Result tagged with another generation is refused and dropped.
    let id = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::Transmit(VCH))
        .unwrap();
    f.host.start_operation(c, id).unwrap();
    let other_scope = Scope::Project(f.project);
    assert_eq!(
        f.host
            .complete_operation(id, other_scope, vec![1])
            .unwrap_err()
            .kind(),
        ErrorKind::StaleHandle
    );
    let status = f.host.operation_status(c, id).unwrap();
    assert_eq!(status.state, OperationState::Cancelled);
    assert!(status.result.is_none());

    // Session stop while running: the late result is rejected.
    let id = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::Transmit(VCH))
        .unwrap();
    f.host.start_operation(c, id).unwrap();
    f.host.stop_capture(f.session).unwrap();
    assert_eq!(
        f.host.operation_status(c, id).unwrap().state,
        OperationState::Cancelled
    );
    assert_eq!(
        f.host
            .complete_operation(id, scope, vec![1])
            .unwrap_err()
            .kind(),
        ErrorKind::StaleHandle
    );
    assert!(f.host.operation_status(c, id).unwrap().result.is_none());
    assert!(f.host.audit().any(|e| e.action
        == AuditAction::Operation(id, OperationEvent::RejectResult)
        && e.outcome.is_err()));
}

#[test]
fn readiness_owner_revocation_fences_other_clients_across_rearm() {
    let (mut f, owner) = transmit_op_fixture();
    let client = connect(&mut f.host, f.project, Origin::Script);
    let scope = Scope::Session(f.session);
    let permission = Permission::Transmit(VCH);
    f.host.grant(client, scope, permission).unwrap();
    run(&mut f.host, owner, arm(f.session, VCH)).unwrap();
    let begin = |host: &mut AppService| {
        host.begin_operation(client, SERVICE_VERSION, scope, permission)
            .unwrap()
    };
    let pending = begin(&mut f.host);
    let running = begin(&mut f.host);
    f.host.start_operation(client, running).unwrap();
    let done = begin(&mut f.host);
    f.host.start_operation(client, done).unwrap();
    f.host.complete_operation(done, scope, vec![7]).unwrap();

    f.host.revoke(owner, scope, Permission::ArmTransmit(VCH));
    for id in [pending, running] {
        assert_eq!(
            f.host.operation_status(client, id).unwrap().state,
            OperationState::Cancelled
        );
    }
    assert!(f
        .host
        .operation_status(client, done)
        .unwrap()
        .result
        .is_none());

    // A new readiness transition permits new work, not old tickets.
    approve_arm(&mut f, owner, VCH);
    run(&mut f.host, owner, arm(f.session, VCH)).unwrap();
    assert_eq!(
        f.host.start_operation(client, pending).unwrap_err().kind(),
        ErrorKind::StaleHandle
    );
    assert_eq!(
        f.host
            .complete_operation(running, scope, vec![8])
            .unwrap_err()
            .kind(),
        ErrorKind::StaleHandle
    );
    assert!(f
        .host
        .operation_status(client, done)
        .unwrap()
        .result
        .is_none());
    let fresh = begin(&mut f.host);
    f.host.start_operation(client, fresh).unwrap();
    f.host.complete_operation(fresh, scope, vec![9]).unwrap();
    assert_eq!(
        f.host
            .operation_status(client, fresh)
            .unwrap()
            .result
            .unwrap()
            .bytes,
        vec![9]
    );
}

#[test]
fn revoked_approval_rejects_dispatch_and_delivery() {
    let (mut f, c) = transmit_op_fixture();
    let scope = Scope::Session(f.session);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();

    // Revoked between begin and dispatch.
    let id = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::Transmit(VCH))
        .unwrap();
    f.host.revoke(c, scope, Permission::Transmit(VCH));
    assert_eq!(
        f.host.start_operation(c, id).unwrap_err().kind(),
        ErrorKind::StaleHandle
    );

    // Revoked while running: delivery is rejected.
    f.host.grant(c, scope, Permission::Transmit(VCH)).unwrap();
    let id = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::Transmit(VCH))
        .unwrap();
    f.host.start_operation(c, id).unwrap();
    f.host.revoke(c, scope, Permission::Transmit(VCH));
    assert!(f.host.complete_operation(id, scope, vec![7]).is_err());
    assert_eq!(
        f.host.operation_status(c, id).unwrap().state,
        OperationState::Cancelled
    );

    // Disarm cancels in-flight active operations of that endpoint.
    f.host.grant(c, scope, Permission::Transmit(VCH)).unwrap();
    let id = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::Transmit(VCH))
        .unwrap();
    run(
        &mut f.host,
        c,
        Command::DisarmTransmit {
            session: f.session,
            endpoint: VCH,
        },
    )
    .unwrap();
    assert_eq!(
        f.host.operation_status(c, id).unwrap().state,
        OperationState::Cancelled
    );
    assert!(f.host.start_operation(c, id).is_err());
}

#[test]
fn operation_limits_cancel_and_result_bounds_are_enforced() {
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Gui);
    let scope = Scope::Session(f.session);
    f.host.grant(c, scope, Permission::ReadHealth).unwrap();
    f.host
        .set_client_limits(
            c,
            ClientLimits {
                max_in_flight: 2,
                max_commands: 1000,
                window: Duration::from_secs(60),
            },
        )
        .unwrap();
    let a = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
        .unwrap();
    let b = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
        .unwrap();
    assert_eq!(
        f.host
            .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
            .unwrap_err()
            .kind(),
        ErrorKind::LimitReached
    );
    // Another client has its own budget.
    let d = connect(&mut f.host, f.project, Origin::Cli);
    f.host.grant(d, scope, Permission::ReadHealth).unwrap();
    f.host
        .begin_operation(d, SERVICE_VERSION, scope, Permission::ReadHealth)
        .unwrap();
    // Cancelling frees a slot; a cancelled operation cannot start or deliver.
    f.host.cancel_operation(c, a).unwrap();
    assert_eq!(
        f.host.operation_status(c, a).unwrap().state,
        OperationState::Cancelled
    );
    assert!(f.host.start_operation(c, a).is_err());
    assert!(f.host.complete_operation(a, scope, vec![]).is_err());
    let e = f
        .host
        .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
        .unwrap();
    // Oversized results fail the operation instead of being stored.
    f.host.start_operation(c, b).unwrap();
    assert_eq!(
        f.host
            .complete_operation(b, scope, vec![0; MAX_RESULT_BYTES + 1])
            .unwrap_err()
            .kind(),
        ErrorKind::LimitReached
    );
    assert_eq!(
        f.host.operation_status(c, b).unwrap().state,
        OperationState::Failed(ErrorKind::LimitReached)
    );
    // Worker-reported failure is a normal terminal state.
    f.host.start_operation(c, e).unwrap();
    f.host
        .fail_operation(e, scope, ErrorKind::ProviderFailure)
        .unwrap();
    assert_eq!(
        f.host.operation_status(c, e).unwrap().state,
        OperationState::Failed(ErrorKind::ProviderFailure)
    );
    // The registry stays bounded under churn.
    unthrottle(&mut f.host, c);
    for _ in 0..1000 {
        let id = f
            .host
            .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
            .unwrap();
        f.host.cancel_operation(c, id).unwrap();
    }
    assert!(f.host.operation_count() <= canexus_core::app_service::MAX_OPERATIONS);
}

#[test]
fn command_rate_cap_uses_a_bounded_window() {
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Script);
    f.host
        .grant(c, Scope::Session(f.session), Permission::ReadHealth)
        .unwrap();
    for bad in [
        ClientLimits {
            max_in_flight: 0,
            max_commands: 1,
            window: Duration::from_secs(1),
        },
        ClientLimits {
            max_in_flight: 1,
            max_commands: 0,
            window: Duration::from_secs(1),
        },
        ClientLimits {
            max_in_flight: 1,
            max_commands: 1,
            window: Duration::ZERO,
        },
        ClientLimits {
            max_in_flight: 1,
            max_commands: 1,
            window: Duration::from_secs(3600),
        },
        ClientLimits {
            max_in_flight: 10_000,
            max_commands: 1,
            window: Duration::from_secs(1),
        },
    ] {
        assert_eq!(
            f.host.set_client_limits(c, bad).unwrap_err().kind(),
            ErrorKind::LimitReached
        );
    }
    f.host
        .set_client_limits(
            c,
            ClientLimits {
                max_in_flight: 1,
                max_commands: 3,
                window: Duration::from_millis(60),
            },
        )
        .unwrap();
    let health = Command::ReadHealth(f.session);
    for _ in 0..3 {
        run(&mut f.host, c, health).unwrap();
    }
    error(run(&mut f.host, c, health), ErrorKind::RateLimited);
    assert!(f
        .host
        .audit()
        .any(|e| e.outcome == Err(ErrorKind::RateLimited)));
    std::thread::sleep(Duration::from_millis(120));
    run(&mut f.host, c, health).unwrap();
    // External adapters start with stricter defaults than internal clients.
    assert!(
        ClientLimits::for_origin(Origin::Mcp).max_commands
            < ClientLimits::for_origin(Origin::Gui).max_commands
    );
}

#[test]
fn external_clients_are_denied_without_a_host_authenticator() {
    let mut host = bare_service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let expiry = Instant::now() + Duration::from_secs(60);
    for origin in [Origin::Mcp, Origin::Assistant] {
        assert_eq!(
            host.connect(project, origin, expiry).unwrap_err().kind(),
            ErrorKind::Unauthenticated
        );
        assert_eq!(
            host.connect_authenticated(project, origin, expiry, b"test-token")
                .unwrap_err()
                .kind(),
            ErrorKind::Unauthenticated
        );
    }
    // Internal kinds are owner-bound and need no authenticator.
    host.connect(project, Origin::Gui, expiry).unwrap();
    // With an authenticator: a wrong, missing or oversized credential fails.
    host.set_authenticator(Box::new(TokenAuth));
    for credentials in [&b"wrong"[..], &b""[..], &vec![b'x'; 5000][..]] {
        assert_eq!(
            host.connect_authenticated(project, Origin::Mcp, expiry, credentials)
                .unwrap_err()
                .kind(),
            ErrorKind::Unauthenticated
        );
    }
    assert_eq!(
        host.connect(project, Origin::Assistant, expiry)
            .unwrap_err()
            .kind(),
        ErrorKind::Unauthenticated
    );
    let denied = host
        .audit()
        .filter(|e| matches!(e.action, AuditAction::ConnectDenied(_)))
        .count();
    assert_eq!(denied, 8);
    let ok = host
        .connect_authenticated(project, Origin::Mcp, expiry, b"test-token")
        .unwrap();
    // No implicit grants after authentication.
    error(
        run(&mut host, ok, Command::Discover(project)),
        ErrorKind::PermissionDenied,
    );
}

struct FakeTrace {
    oversize: bool,
}

impl TraceProvider for FakeTrace {
    fn query(
        &self,
        _session: SessionHandle,
        query: TraceQuery,
        max_rows: usize,
    ) -> Result<Vec<TraceRow>, HostError> {
        let row = |sequence: u64| TraceRow {
            sequence,
            source: SOURCE,
            timestamp_ns: sequence * 1000,
            kind: 0,
            data: vec![0xAA; if self.oversize { 200 } else { 8 }],
            truncated: false,
        };
        let seqs: Vec<u64> = match query.selector {
            TraceSelector::Range { first, last } => (first..=last.min(1000)).collect(),
            TraceSelector::After { anchor } => (anchor + 1..=1000).collect(),
            TraceSelector::Before { anchor } => (1..anchor).collect(),
            TraceSelector::Newest => (1..=1000).collect(),
        };
        let take = if self.oversize { seqs.len() } else { max_rows };
        let slice: Vec<u64> = match query.selector {
            TraceSelector::Before { .. } | TraceSelector::Newest => {
                seqs[seqs.len().saturating_sub(take)..].to_vec()
            }
            _ => seqs.into_iter().take(take).collect(),
        };
        Ok(slice.into_iter().map(row).collect())
    }
}

struct FakeInfo;

impl ProjectInfoProvider for FakeInfo {
    fn project_info(&self, _project: ProjectHandle) -> Result<ProjectDetails, HostError> {
        Ok(ProjectDetails {
            name: "n".repeat(2000),
            resources: (0..400)
                .map(|i| ResourceInfo {
                    kind: "dbc".into(),
                    path: format!("dbc/{i}.dbc"),
                    status: if i == 0 {
                        ResourceStatus::Missing
                    } else {
                        ResourceStatus::Present
                    },
                })
                .collect(),
        })
    }
}

fn query_cmd(session: SessionHandle, selector: TraceSelector, limit: u32) -> Command {
    Command::QueryTrace {
        session,
        query: TraceQuery { selector, limit },
    }
}

#[test]
fn trace_query_is_read_only_paged_bounded_and_generation_tagged() {
    let mut f = fixture();
    f.host
        .set_trace_provider(Box::new(FakeTrace { oversize: false }));
    let c = connect(&mut f.host, f.project, Origin::Mcp);
    let after = query_cmd(f.session, TraceSelector::After { anchor: 0 }, 10);
    error(run(&mut f.host, c, after), ErrorKind::PermissionDenied);
    f.host
        .grant(c, Scope::Session(f.session), Permission::QueryTrace)
        .unwrap();
    unthrottle(&mut f.host, c);
    let Reply::Trace(page) = run(&mut f.host, c, after).unwrap() else {
        panic!("expected page");
    };
    assert_eq!(page.generation, f.session.generation());
    assert_eq!(page.session, f.session);
    assert_eq!(page.rows.len(), 10);
    assert_eq!(page.next_after, Some(10));
    let Reply::Trace(next) = run(
        &mut f.host,
        c,
        query_cmd(f.session, TraceSelector::After { anchor: 10 }, 10),
    )
    .unwrap() else {
        panic!("expected page");
    };
    assert_eq!(next.rows[0].sequence, 11);
    // Page size is capped whatever the client asks.
    let Reply::Trace(big) = run(
        &mut f.host,
        c,
        query_cmd(f.session, TraceSelector::Newest, u32::MAX),
    )
    .unwrap() else {
        panic!("expected page");
    };
    assert_eq!(big.rows.len(), MAX_TRACE_PAGE);
    assert_eq!(big.rows.last().unwrap().sequence, 1000);
    // Anchor and range forms; invalid requests fail closed.
    let Reply::Trace(range) = run(
        &mut f.host,
        c,
        query_cmd(f.session, TraceSelector::Range { first: 5, last: 9 }, 100),
    )
    .unwrap() else {
        panic!("expected page");
    };
    assert_eq!(range.rows.len(), 5);
    assert_eq!(range.next_after, None);
    error(
        run(
            &mut f.host,
            c,
            query_cmd(f.session, TraceSelector::Range { first: 9, last: 5 }, 10),
        ),
        ErrorKind::InvalidScope,
    );
    error(
        run(
            &mut f.host,
            c,
            query_cmd(f.session, TraceSelector::Newest, 0),
        ),
        ErrorKind::InvalidScope,
    );
    // A misbehaving provider cannot exceed the bounds.
    f.host
        .set_trace_provider(Box::new(FakeTrace { oversize: true }));
    let Reply::Trace(capped) = run(&mut f.host, c, after).unwrap() else {
        panic!("expected page");
    };
    assert_eq!(capped.rows.len(), 10);
    assert!(capped.truncated);
    assert!(capped
        .rows
        .iter()
        .all(|r| r.data.len() <= 64 && r.truncated));
    // Stale session: the grant died with the generation.
    f.host.stop_capture(f.session).unwrap();
    error(run(&mut f.host, c, after), ErrorKind::StaleHandle);
    // Query commands are not mutating: routine ring, no control-ring entry.
    assert!(f.host.audit().any(|e| matches!(
        e.action,
        AuditAction::Command(Command::QueryTrace { .. })
    ) && e.outcome.is_ok()));
}

#[test]
fn trace_query_and_project_info_need_a_provider() {
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Cli);
    f.host
        .grant(c, Scope::Session(f.session), Permission::QueryTrace)
        .unwrap();
    f.host
        .grant(c, Scope::Project(f.project), Permission::ProjectInfo)
        .unwrap();
    error(
        run(
            &mut f.host,
            c,
            query_cmd(f.session, TraceSelector::Newest, 4),
        ),
        ErrorKind::Unavailable,
    );
    error(
        run(&mut f.host, c, Command::ProjectInfo(f.project)),
        ErrorKind::Unavailable,
    );
    // ProjectInfo is project scope; it cannot be granted per session.
    assert_eq!(
        f.host
            .grant(c, Scope::Session(f.session), Permission::ProjectInfo)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidScope
    );
}

#[test]
fn project_info_is_bounded_read_only_and_reports_live_generations() {
    let mut f = fixture();
    f.host.set_project_info_provider(Box::new(FakeInfo));
    let c = connect(&mut f.host, f.project, Origin::Assistant);
    error(
        run(&mut f.host, c, Command::ProjectInfo(f.project)),
        ErrorKind::PermissionDenied,
    );
    f.host
        .grant(c, Scope::Project(f.project), Permission::ProjectInfo)
        .unwrap();
    let Reply::Project(report) = run(&mut f.host, c, Command::ProjectInfo(f.project)).unwrap()
    else {
        panic!("expected report");
    };
    assert_eq!(report.project, f.project);
    assert!(report.name.len() <= 512);
    assert_eq!(report.resources.len(), 256);
    assert_eq!(report.resources[0].status, ResourceStatus::Missing);
    assert!(report.truncated);
    assert_eq!(report.sources, vec![SOURCE]);
    assert_eq!(report.sessions, vec![f.session]);
    // A client of another project cannot read it.
    let other = f.host.open_project(&[SOURCE]).unwrap();
    let outsider = connect(&mut f.host, other, Origin::Assistant);
    error(
        run(&mut f.host, outsider, Command::ProjectInfo(f.project)),
        ErrorKind::PermissionDenied,
    );
}

#[test]
fn approvals_and_arming_are_never_persisted() {
    let mut f = fixture();
    let c = connect(&mut f.host, f.project, Origin::Gui);
    approve_arm(&mut f, c, VCH);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    assert_eq!(f.host.active_approvals().len(), 1);
    drop(f.host);
    // A fresh service (a restart) starts disarmed, with no approvals, and the
    // old session handle does not exist in it.
    let mut host = service(false);
    host.set_tx_authority(Box::new(FakeTx {
        log: Arc::default(),
        fail: false,
    }));
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    assert!(host.active_approvals().is_empty());
    assert!(host.armed_endpoints(f.session).is_empty());
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let fresh = start(&mut host, client, project, ProviderId::VirtualCan);
    assert_ne!(fresh, f.session);
    // Every session starts disarmed; arming needs a new explicit approval.
    assert!(host.armed_endpoints(fresh).is_empty());
    error(
        run(&mut host, client, arm(fresh, VCH)),
        ErrorKind::PermissionDenied,
    );
}

// ---- Review fixes ----

/// Hook that records calls and can fail or panic on demand.
struct ScriptedTx {
    log: TxLog,
    fail_arm: bool,
    panic_on_stop: bool,
}

impl TxAuthority for ScriptedTx {
    fn arm(&mut self, request: TxArmRequest) -> Result<(), HostError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("arm {:?}", request.endpoint));
        if self.fail_arm {
            return Err(HostError("partial arm".into()));
        }
        Ok(())
    }

    fn disarm(&mut self, _session: SessionHandle, endpoint: TxEndpoint) {
        self.log
            .lock()
            .unwrap()
            .push(format!("disarm {endpoint:?}"));
        assert!(!self.panic_on_stop, "hook panic");
    }

    fn stop_all(&mut self, _project: ProjectHandle) {
        self.log.lock().unwrap().push("stop_all".into());
        assert!(!self.panic_on_stop, "hook panic");
    }
}

fn scripted(fail_arm: bool, panic_on_stop: bool) -> (Fixture, ClientHandle) {
    let mut f = fixture();
    f.host.set_tx_authority(Box::new(ScriptedTx {
        log: Arc::clone(&f.log),
        fail_arm,
        panic_on_stop,
    }));
    let c = connect(&mut f.host, f.project, Origin::Gui);
    approve_arm(&mut f, c, VCH);
    (f, c)
}

#[test]
fn failed_arm_compensates_with_a_disarm_call() {
    let (mut f, c) = scripted(true, false);
    error(
        run(&mut f.host, c, arm(f.session, VCH)),
        ErrorKind::ProviderFailure,
    );
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert_eq!(
        *f.log.lock().unwrap(),
        vec![format!("arm {VCH:?}"), format!("disarm {VCH:?}")]
    );
}

#[test]
fn panicking_hook_cannot_leave_state_half_closed() {
    // Stop-all.
    let (mut f, c) = scripted(false, false);
    f.host
        .grant(c, Scope::Session(f.session), Permission::Transmit(VCH))
        .unwrap();
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    let id = f
        .host
        .begin_operation(
            c,
            SERVICE_VERSION,
            Scope::Session(f.session),
            Permission::Transmit(VCH),
        )
        .unwrap();
    f.host.set_tx_authority(Box::new(ScriptedTx {
        log: Arc::clone(&f.log),
        fail_arm: false,
        panic_on_stop: true,
    }));
    assert!(matches!(
        run(&mut f.host, c, Command::StopAllTx(f.project)).unwrap(),
        Reply::TxStopped { count: 1 }
    ));
    assert!(f.host.active_approvals().is_empty());
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert_eq!(
        f.host.operation_status(c, id).unwrap().state,
        OperationState::Cancelled
    );
    assert!(f
        .host
        .begin_operation(
            c,
            SERVICE_VERSION,
            Scope::Session(f.session),
            Permission::Transmit(VCH)
        )
        .is_err());
    assert!(f.host.audit().any(|e| e.action == AuditAction::HostFault));

    // Project close with a panicking hook.
    let (mut f, c) = scripted(false, false);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    f.host.set_tx_authority(Box::new(ScriptedTx {
        log: Arc::clone(&f.log),
        fail_arm: false,
        panic_on_stop: true,
    }));
    f.host.close_project(f.project);
    assert!(f.host.active_approvals().is_empty());
    assert!(f.host.armed_endpoints(f.session).is_empty());
    assert!(f.host.audit().any(|e| e.action == AuditAction::HostFault));
}

#[test]
fn physical_session_rejects_all_virtual_active_permissions() {
    let (mut host, _) = physical_host(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let physical = endpoint(1, 0, true);
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartPhysical(physical),
    )
    .unwrap();
    let session = start_physical_session(&mut host, client, project, physical);
    let scope = Scope::Session(session);
    let virtual_endpoint = TxEndpoint::Virtual(0);
    for permission in [
        Permission::ArmTransmit(virtual_endpoint),
        Permission::Transmit(virtual_endpoint),
        Permission::DiagnosticRequest(virtual_endpoint),
        Permission::CalibrationWrite(virtual_endpoint),
    ] {
        assert_eq!(
            host.grant(client, scope, permission).unwrap_err().kind(),
            ErrorKind::InvalidScope
        );
    }
    assert!(host.active_approvals().is_empty());
    host.grant(
        client,
        scope,
        Permission::Transmit(TxEndpoint::Physical(physical)),
    )
    .unwrap();
}

#[test]
fn physical_approval_requires_an_endpoint_the_session_opened() {
    let (mut host, _) = physical_host(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let (a, b) = (endpoint(1, 0, true), endpoint(1, 1, true));
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartPhysical(a),
    )
    .unwrap();
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartPhysical(b),
    )
    .unwrap();
    let handle = start_physical_session(&mut host, client, project, a);
    // Other registered endpoint, or the same one with another open mode.
    for other in [b, endpoint(1, 0, false)] {
        assert_eq!(
            host.grant(
                client,
                Scope::Session(handle),
                Permission::ArmTransmit(TxEndpoint::Physical(other))
            )
            .unwrap_err()
            .kind(),
            ErrorKind::InvalidScope
        );
    }
    host.grant(
        client,
        Scope::Session(handle),
        Permission::ArmTransmit(TxEndpoint::Physical(a)),
    )
    .unwrap();
    // A virtual session never accepts a physical endpoint approval.
    let f = fixture();
    let mut f = f;
    let c = connect(&mut f.host, f.project, Origin::Gui);
    assert!(f
        .host
        .grant(
            c,
            Scope::Session(f.session),
            Permission::ArmTransmit(TxEndpoint::Physical(a))
        )
        .is_err());
}

#[test]
fn safety_and_operation_floods_cannot_evict_owner_records() {
    let (mut f, c) = scripted(false, false);
    f.host
        .grant(c, Scope::Session(f.session), Permission::ReadHealth)
        .unwrap();
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    unthrottle(&mut f.host, c);
    let flood = connect(&mut f.host, f.project, Origin::Cli);
    let disarm = Command::DisarmTransmit {
        session: f.session,
        endpoint: VCH2,
    };
    for _ in 0..3000 {
        run(&mut f.host, flood, disarm).unwrap();
        run(&mut f.host, flood, Command::StopAllTx(f.project)).unwrap();
    }
    assert!(f.host.audit_deduped() > 5000);
    // Operation lifecycle and failed cancels stay out of the control ring.
    let scope = Scope::Session(f.session);
    for _ in 0..1500 {
        let id = f
            .host
            .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
            .unwrap();
        f.host.start_operation(c, id).unwrap();
        f.host.complete_operation(id, scope, vec![]).unwrap();
        assert!(f.host.cancel_operation(c, id).is_err());
    }
    assert_eq!(f.host.audit_dropped_accepted(), 0);
    let actions: Vec<_> = f.host.audit().map(|e| e.action).collect();
    assert!(actions.contains(&AuditAction::Grant(scope, Permission::ArmTransmit(VCH))));
    assert!(actions
        .iter()
        .any(|a| matches!(a, AuditAction::Command(Command::ArmTransmit { .. }))));
}

#[test]
fn session_stop_drops_completed_read_results_without_affecting_other_sessions() {
    let mut f = fixture();
    let client = connect(&mut f.host, f.project, Origin::Gui);
    f.host
        .grant(
            client,
            Scope::Project(f.project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    let other = start(&mut f.host, client, f.project, ProviderId::VirtualCan);
    let complete = |host: &mut AppService, session: SessionHandle| {
        let scope = Scope::Session(session);
        host.grant(client, scope, Permission::ReadHealth).unwrap();
        let id = host
            .begin_operation(client, SERVICE_VERSION, scope, Permission::ReadHealth)
            .unwrap();
        host.start_operation(client, id).unwrap();
        host.complete_operation(id, scope, vec![1]).unwrap();
        id
    };
    let stopped_result = complete(&mut f.host, f.session);
    let live_result = complete(&mut f.host, other);
    assert!(f
        .host
        .operation_status(client, stopped_result)
        .unwrap()
        .result
        .is_some());
    f.host.stop_capture(f.session).unwrap();
    let stopped = f.host.operation_status(client, stopped_result).unwrap();
    assert_eq!(stopped.state, OperationState::Done);
    assert!(stopped.result.is_none());
    assert!(f
        .host
        .operation_status(client, live_result)
        .unwrap()
        .result
        .is_some());
    assert_eq!(
        f.host
            .complete_operation(stopped_result, Scope::Session(f.session), vec![2])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidScope
    );
    assert!(f
        .host
        .operation_status(client, stopped_result)
        .unwrap()
        .result
        .is_none());
}

#[test]
fn operation_queries_need_a_live_client_and_results_are_dropped() {
    let mut f = fixture();
    let c = f
        .host
        .connect(
            f.project,
            Origin::Script,
            Instant::now() + Duration::from_millis(60),
        )
        .unwrap();
    let scope = Scope::Session(f.session);
    f.host.grant(c, scope, Permission::ReadHealth).unwrap();
    let make = |host: &mut AppService| {
        let id = host
            .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
            .unwrap();
        host.start_operation(c, id).unwrap();
        host.complete_operation(id, scope, vec![1]).unwrap();
        id
    };
    // Explicit revoke drops the stored result.
    let id = make(&mut f.host);
    assert!(f.host.operation_status(c, id).unwrap().result.is_some());
    f.host.revoke(c, scope, Permission::ReadHealth);
    assert!(f.host.operation_status(c, id).unwrap().result.is_none());
    // Expiry: status and cancel are refused and the result is gone.
    f.host.grant(c, scope, Permission::ReadHealth).unwrap();
    let id = make(&mut f.host);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        f.host.operation_status(c, id).unwrap_err().kind(),
        ErrorKind::ExpiredClient
    );
    assert_eq!(
        f.host.cancel_operation(c, id).unwrap_err().kind(),
        ErrorKind::ExpiredClient
    );
    f.host.sweep_expired();
    assert_eq!(f.host.operation_count(), 0);
    // Disconnect forgets results; a stranger cannot read.
    let d = connect(&mut f.host, f.project, Origin::Cli);
    f.host.disconnect(d);
    assert_eq!(
        f.host.operation_status(d, id).unwrap_err().kind(),
        ErrorKind::UnknownClient
    );
}

#[test]
fn per_client_record_cap_protects_the_shared_registry() {
    let mut f = fixture();
    let scope = Scope::Session(f.session);
    for _ in 0..3 {
        let c = connect(&mut f.host, f.project, Origin::Cli);
        f.host.grant(c, scope, Permission::ReadHealth).unwrap();
        f.host
            .set_client_limits(
                c,
                ClientLimits {
                    max_in_flight: 64,
                    max_commands: 10_000,
                    window: Duration::from_secs(60),
                },
            )
            .unwrap();
        for _ in 0..MAX_RECORDS_PER_CLIENT {
            f.host
                .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
                .unwrap();
        }
        assert_eq!(
            f.host
                .begin_operation(c, SERVICE_VERSION, scope, Permission::ReadHealth)
                .unwrap_err()
                .kind(),
            ErrorKind::LimitReached
        );
    }
    // Another client still gets capacity.
    let other = connect(&mut f.host, f.project, Origin::Gui);
    f.host.grant(other, scope, Permission::ReadHealth).unwrap();
    f.host
        .begin_operation(other, SERVICE_VERSION, scope, Permission::ReadHealth)
        .unwrap();
}

#[test]
fn authentication_is_first_rate_limited_and_connects_are_audited() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    // Bad credentials learn nothing about project or expiry validity.
    let stale_project = host.open_project(&[SOURCE]).unwrap();
    host.close_project(stale_project);
    let err = host
        .connect_authenticated(stale_project, Origin::Mcp, Instant::now(), b"bad")
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unauthenticated);
    // Valid credentials with a bad project still fail with the project error.
    assert_eq!(
        host.connect_authenticated(
            stale_project,
            Origin::Mcp,
            Instant::now() + Duration::from_secs(5),
            b"test-token"
        )
        .unwrap_err()
        .kind(),
        ErrorKind::StaleHandle
    );
    // Successful connects are routine audit records.
    let gui = connect(&mut host, project, Origin::Gui);
    assert!(host
        .audit()
        .any(|e| e.action == AuditAction::Connect(Origin::Gui) && e.client == Some(gui)));
    // Brute force is throttled: even the right token is refused in a burst.
    let expiry = Instant::now() + Duration::from_secs(60);
    let mut refused = 0;
    for _ in 0..40 {
        if host
            .connect_authenticated(project, Origin::Mcp, expiry, b"test-token")
            .is_err()
        {
            refused += 1;
        }
    }
    assert!(refused > 0);
}

#[test]
fn explicit_disarm_audits_each_revoked_approval() {
    let (mut f, c) = scripted(false, false);
    run(&mut f.host, c, arm(f.session, VCH)).unwrap();
    run(
        &mut f.host,
        c,
        Command::DisarmTransmit {
            session: f.session,
            endpoint: VCH,
        },
    )
    .unwrap();
    assert!(f.host.audit().any(|e| matches!(
        e.action,
        AuditAction::ApprovalRevoked {
            reason: RevokeReason::Disarmed,
            ..
        }
    )));
}

/// Enumerates `count` endpoints and counts calls. Opens nothing.
struct FakeDiscovery {
    count: usize,
    long_text: bool,
    calls: Arc<AtomicUsize>,
}

impl HardwareDiscovery for FakeDiscovery {
    fn discover(
        &self,
        _project: ProjectHandle,
        max: usize,
    ) -> Result<Vec<DiscoveredEndpoint>, HostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // A misbehaving host may ignore `max`; the service still bounds it.
        let _ = max;
        Ok((0..self.count)
            .map(|index| DiscoveredEndpoint {
                backend: "fake".into(),
                device: if self.long_text {
                    "x".repeat(MAX_DISCOVERED_TEXT * 2)
                } else {
                    format!("{index}")
                },
                channel: u32::try_from(index).unwrap(),
                controller: 0,
                flags: 1,
                label: format!("ch {index}"),
            })
            .collect())
    }
}

#[test]
fn hardware_discovery_is_a_granted_bounded_read_only_command() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Gui);
    let command = Command::DiscoverHardware(project);
    assert_eq!(command.descriptor().id, "hardware.discover");
    assert_eq!(command.descriptor().permission, Permission::Discover);
    assert!(!command.descriptor().mutates);
    // Deny by default, then Unavailable without a provider.
    error(run(&mut host, client, command), ErrorKind::PermissionDenied);
    host.grant(client, Scope::Project(project), Permission::Discover)
        .unwrap();
    error(run(&mut host, client, command), ErrorKind::Unavailable);
    let calls = Arc::new(AtomicUsize::new(0));
    host.set_hardware_discovery(Box::new(FakeDiscovery {
        count: MAX_DISCOVERED_ENDPOINTS + 40,
        long_text: true,
        calls: Arc::clone(&calls),
    }));
    let Reply::Hardware(report) = run(&mut host, client, command).unwrap() else {
        panic!("expected a hardware report");
    };
    assert_eq!(report.endpoints.len(), MAX_DISCOVERED_ENDPOINTS);
    assert!(report.truncated);
    assert!(report
        .endpoints
        .iter()
        .all(|endpoint| endpoint.device.len() <= MAX_DISCOVERED_TEXT));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Discovery is routine and never creates a session, arms or opens TX.
    assert!(host
        .audit_tail(AuditRing::Routine, 8)
        .iter()
        .any(|entry| matches!(
            entry.action,
            AuditAction::Command(Command::DiscoverHardware(_))
        )));
    assert!(host.active_approvals().is_empty());
    host.grant(client, Scope::Project(project), Permission::ProjectInfo)
        .unwrap();
    host.set_project_info_provider(Box::new(FakeInfo));
    let Reply::Project(report) = run(&mut host, client, Command::ProjectInfo(project)).unwrap()
    else {
        panic!("expected project");
    };
    assert!(report.sessions.is_empty(), "discovery started no session");
}

#[test]
fn hardware_discovery_is_denied_to_other_projects_and_ungranted_kinds() {
    let mut host = service(false);
    let first = host.open_project(&[SOURCE]).unwrap();
    let second = host.open_project(&[SourceId::new(2)]).unwrap();
    host.set_hardware_discovery(Box::new(FakeDiscovery {
        count: 2,
        long_text: false,
        calls: Arc::default(),
    }));
    let client = connect(&mut host, first, Origin::Cli);
    host.grant(client, Scope::Project(first), Permission::Discover)
        .unwrap();
    assert!(run(&mut host, client, Command::DiscoverHardware(first)).is_ok());
    error(
        run(&mut host, client, Command::DiscoverHardware(second)),
        ErrorKind::PermissionDenied,
    );
    // A listen-only discovery grant never implies a capture start or arm.
    error(
        run(
            &mut host,
            client,
            Command::StartCapture {
                project: first,
                provider: ProviderId::VirtualCan,
            },
        ),
        ErrorKind::PermissionDenied,
    );
}

#[test]
fn audit_tail_and_client_summaries_are_bounded_read_only_views() {
    let mut host = service(false);
    let project = host.open_project(&[SOURCE]).unwrap();
    let client = connect(&mut host, project, Origin::Script);
    for _ in 0..5 {
        let _ = run(&mut host, client, Command::Discover(project));
    }
    let tail = host.audit_tail(AuditRing::Rejected, 3);
    assert_eq!(tail.len(), 3);
    assert!(tail.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert!(host.audit_tail(AuditRing::Control, 0).is_empty());
    let summaries = host.client_summaries();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].client, client);
    assert_eq!(summaries[0].origin, Origin::Script);
    assert_eq!(
        summaries[0].limits,
        ClientLimits::for_origin(Origin::Script)
    );
    assert_eq!(summaries[0].grants, 0);
}

/// Defaults a future script or macro runner inherits (DEV-017 integration
/// contract): no grants, the strict non-external limits, active approvals only
/// through an explicit owner grant, safety stop always available.
#[test]
fn script_and_macro_clients_have_the_documented_defaults() {
    for origin in [Origin::Script, Origin::Macro] {
        assert!(origin.may_hold_active_approval());
        assert!(!origin.is_external());
        assert_eq!(
            ClientLimits::for_origin(origin),
            ClientLimits::for_origin(Origin::Gui)
        );
    }
    assert!(!Origin::Plugin.may_hold_active_approval());
    for origin in [Origin::Script, Origin::Macro] {
        let mut host = service(false);
        let project = host.open_project(&[SOURCE]).unwrap();
        let client = connect(&mut host, project, origin);
        let session = {
            let starter = connect(&mut host, project, Origin::Gui);
            host.grant(
                starter,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            start(&mut host, starter, project, ProviderId::VirtualCan)
        };
        let endpoint = TxEndpoint::Virtual(0);
        // Deny by default: no inherited or implicit approval.
        assert!(host.active_approvals().is_empty());
        error(
            run(
                &mut host,
                client,
                Command::ArmTransmit { session, endpoint },
            ),
            ErrorKind::PermissionDenied,
        );
        // Stop all and disarm never need a grant.
        assert!(run(&mut host, client, Command::StopAllTx(project)).is_ok());
        // An explicit owner grant is the only way to an approval, and the
        // audit names the client kind.
        host.set_tx_authority(Box::new(FakeTx {
            log: TxLog::default(),
            fail: false,
        }));
        host.grant(
            client,
            Scope::Session(session),
            Permission::ArmTransmit(endpoint),
        )
        .unwrap();
        assert!(run(
            &mut host,
            client,
            Command::ArmTransmit { session, endpoint }
        )
        .is_ok());
        assert!(host
            .active_approvals()
            .iter()
            .all(|info| info.origin == origin));
    }
}
