//! Portable application-service acceptance fixtures.

use std::time::{Duration, Instant};

use canexus_core::{
    app_service::{
        AppService, ClientHandle, Command, ErrorKind, Origin, Permission, ProjectHandle, Reply,
        Scope, ServiceError, SessionHandle, SERVICE_VERSION,
    },
    ingest::{BatchBudget, IngestConfig},
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, SessionConfig, SessionError, SessionPhase,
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
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::SyntheticEthernet),
    )
    .unwrap();
    let command = Command::StartCapture {
        project,
        provider: ProviderId::SyntheticEthernet,
    };
    error(
        host.dispatch(client, SERVICE_VERSION + 1, command),
        ErrorKind::IncompatibleVersion,
    );
    error(run(&mut host, client, command), ErrorKind::Unavailable);
    assert_eq!(
        host.audit().last().unwrap().outcome,
        Err(ErrorKind::Unavailable)
    );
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
