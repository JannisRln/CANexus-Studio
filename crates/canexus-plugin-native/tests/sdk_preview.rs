//! Acceptance of independently compiled C SDK packages through real host APIs.

use canexus_core::{
    app_service::{
        AppService, Command, ErrorKind, Origin, Permission, Reply, Scope, SERVICE_VERSION,
    },
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{self, capture::Poll, panel, Host, Limits, Requirement},
    plugin_package::{
        self,
        trust::{ArtifactImage, Pin, Store, TrustError},
        Target,
    },
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, SessionConfig,
    },
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};
use canexus_plugin_native::{runtime::Definition, Error, Module};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

fn prepare(name: &str, root: &Path) -> (Store, ArtifactImage) {
    let source =
        PathBuf::from(std::env::var_os("CANEXUS_SDK_PACKAGES").expect("build SDK fixtures first"))
            .join(name);
    let id = format!("org.canexus.sdk.{name}");
    let requirement = Requirement {
        id: &id,
        minimum: [0, 1, 0],
        maximum_exclusive: Some([0, 2, 0]),
    };
    let target = Target::current().unwrap();
    plugin_package::install(root, &source).unwrap();
    let catalog = plugin_package::discover(&[root.to_path_buf()]).unwrap();
    let package = catalog.resolve(requirement, target).unwrap();
    plugin_package::verify_integrity(package).unwrap();
    let mut store = Store::default();
    assert!(matches!(
        store.prepare(package, requirement, target),
        Err(TrustError::Unapproved)
    ));
    store
        .approve(Pin::candidate(package, target).unwrap())
        .unwrap();
    let image = store.prepare(package, requirement, target).unwrap();
    (store, image)
}

fn stage(path: &Path) -> PathBuf {
    let root = path.join("stage");
    fs::create_dir(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    root
}

#[test]
#[ignore = "requires externally built SDK packages; run in native SDK CI"]
fn install_discover_approve_and_reject_negative_sdk_packages() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("installed");
    fs::create_dir(&root).unwrap();
    let stage = stage(directory.path());

    for (name, expected) in [
        ("fault-version", Error::AbiMismatch { actual: 999 }),
        ("fault-symbol", Error::Symbol("cx_plugin_invoke")),
    ] {
        let (store, image) = prepare(name, &root);
        // SAFETY: independently built repository-owned fixtures and private stage.
        let result = unsafe { Module::load(&store, &image, &stage) };
        assert!(matches!(result, Err(error) if error == expected));
    }

    let (store, image) = prepare("fault-length", &root);
    // SAFETY: this fixture reports an invalid length without writing out of bounds.
    let module = unsafe { Module::load(&store, &image, &stage) }.unwrap();
    let mut instance = module.open(&store).unwrap();
    let mut reply = [0xaa];
    assert_eq!(
        instance.invoke(&store, "fault.length", &[], &mut reply),
        Err(Error::InvalidReplyLength)
    );
    assert_eq!(reply, [0]);
    assert!(matches!(module.open(&store), Err(Error::Poisoned)));
    instance.close().unwrap();
    drop(module);

    let (mut store, image) = prepare("format", &root);
    // SAFETY: trusted fixture; no real format registry or hardware is exposed.
    let module = unsafe { Module::load(&store, &image, &stage) }.unwrap();
    let mut instance = module.open(&store).unwrap();
    let mut encoded = [0; 4096];
    let mut decoded = [0; 4096];
    assert_eq!(
        instance.invoke(&store, "format.encode", b"sample", &mut encoded),
        Ok(6)
    );
    assert_eq!(
        instance.invoke(&store, "format.decode", &encoded[..6], &mut decoded),
        Ok(6)
    );
    assert_eq!(&decoded[..6], b"sample");
    assert!(store.revoke(image.pin()));
    assert_eq!(
        instance.invoke(&store, "format.encode", b"sample", &mut encoded),
        Err(Error::Unapproved)
    );
    instance.close().unwrap();
    drop(module);
    assert_eq!(fs::read_dir(stage).unwrap().count(), 0);
}

#[test]
#[ignore = "requires externally built SDK packages; run in native SDK CI"]
fn scoped_sdk_protocol_and_panel_commands() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("installed");
    fs::create_dir(&root).unwrap();
    let stage = stage(directory.path());
    let (store, image) = prepare("protocol", &root);
    let protocol_image = Arc::new(image);
    let protocol_trust = Arc::new(RwLock::new(store));
    let protocol = Definition::new(&protocol_image);
    let (store, image) = prepare("panel", &root);
    let panel_image = Arc::new(image);
    let panel_trust = Arc::new(RwLock::new(store));
    let panel = Definition::new(&panel_image);
    let lifetime = Duration::from_secs(60);
    let source = SourceId::new(1);
    let mut service = AppService::new(
        CaptureProviders::new(true),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 4).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = service.open_project(&[source]).unwrap();
    let owner = service
        .connect(project, Origin::Cli, Instant::now() + lifetime)
        .unwrap();
    service
        .grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    let Reply::Started(session) = service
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
        panic!("expected virtual capture");
    };
    service.disconnect(owner);
    let mut host = Host::new(project, Limits::default()).unwrap();
    // SAFETY: both libraries were built from repository fixtures; the test owns
    // the staging directory and loads no third-party binaries.
    unsafe {
        protocol
            .register(&mut host, protocol_trust, stage.clone())
            .unwrap();
        panel
            .register(&mut host, panel_trust, stage.clone())
            .unwrap();
    }
    let requirement = Requirement {
        id: protocol.manifest().id,
        minimum: [0, 1, 0],
        maximum_exclusive: Some([0, 2, 0]),
    };
    host.set_enabled(requirement.id, true).unwrap();
    let first = host
        .open(
            &mut service,
            requirement,
            plugin_host::CONTRACT_VERSION,
            lifetime,
        )
        .unwrap();
    let second = host
        .open(
            &mut service,
            requirement,
            plugin_host::CONTRACT_VERSION,
            lifetime,
        )
        .unwrap();
    assert_eq!(
        host.subscribe_capture(&service, first, session, source, 4),
        Err(plugin_host::Error::Service(ErrorKind::PermissionDenied))
    );
    assert_eq!(
        host.grant(
            &mut service,
            first,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        ),
        Err(plugin_host::Error::UndeclaredCapability)
    );
    host.grant(
        &mut service,
        first,
        Scope::Session(session),
        Permission::ReceiveCapture(source),
    )
    .unwrap();
    let feed = host
        .subscribe_capture(&service, first, session, source, 4)
        .unwrap();
    assert_eq!(
        host.subscribe_capture(&service, second, session, source, 4),
        Err(plugin_host::Error::Service(ErrorKind::PermissionDenied))
    );
    let StartedProvider::Can(can) = service.capture(session).unwrap() else {
        panic!("expected CAN provider");
    };
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        source,
        ClockDomainId::new(1),
        TimestampResolution::new(125, 2).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();
    let input = can.input();
    for frame in &script {
        assert!(input
            .poll_virtual(input.generation(), &mut adapter, frame.at_tick)
            .unwrap());
    }
    for _ in &script {
        assert_eq!(
            host.poll_capture(&service, first, feed),
            Ok(Poll::Delivered { events: 1 })
        );
    }
    let mut reply = [0; 9];
    assert_eq!(
        host.invoke(&mut service, first, "sample.read", &[], &mut reply),
        Ok(9)
    );
    assert_eq!(reply, [1, 0, 0, 0, 0, 0, 0, 0, 0x12]);
    assert_eq!(
        host.invoke(&mut service, second, "sample.read", &[], &mut reply),
        Ok(9)
    );
    assert_eq!(reply, [0; 9]);
    host.close(&mut service, first).unwrap();
    assert_eq!(
        host.invoke(&mut service, first, "sample.read", &[], &mut reply),
        Err(plugin_host::Error::StaleHandle)
    );
    let requirement = Requirement {
        id: panel.manifest().id,
        minimum: [0, 1, 0],
        maximum_exclusive: Some([0, 2, 0]),
    };
    host.set_enabled(requirement.id, true).unwrap();
    let handle = host
        .open(
            &mut service,
            requirement,
            plugin_host::CONTRACT_VERSION,
            lifetime,
        )
        .unwrap();
    let catalog = panel::Catalog::query(&mut host, &mut service, handle).unwrap();
    assert_eq!(catalog.panels().len(), 2);
    assert_eq!(catalog.panels()[0].id, "overview");
    assert_eq!(catalog.panels()[1].id, "details");
    assert_eq!(host.close_all(&mut service).failed, 0);
    assert_eq!(fs::read_dir(stage).unwrap().count(), 0);
}

#[test]
#[ignore = "requires independently built measurement package"]
fn measurement_preview_delivers_typed_observations_and_fences_revocation() {
    use canexus_core::{
        event::ChannelId,
        measurement::{
            external::{MeasurementService, TimedObservation},
            external_wire::{self as wire, Lifecycle},
            service::{ConsumerId, ConsumerRequest, OverflowPolicy},
            subscriptions::{Capabilities, DeliveryMode, Request, RequestedRate},
            MeasurementReading, MeasurementScalar, MeasurementSessionId, MeasurementSourceId,
            ReplaySessionId, SampleProvenance,
        },
    };
    use canexus_plugin_native::measurement::{Error as AdapterError, Provider};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("installed");
    fs::create_dir(&root).unwrap();
    let stage = stage(directory.path());
    let (mut store, image) = prepare("measurement", &root);
    // SAFETY: explicitly approved repository-owned virtual fixture in a private stage.
    let module = unsafe { Module::load(&store, &image, &stage) }.unwrap();
    let source = MeasurementSourceId {
        session: MeasurementSessionId::Replay(ReplaySessionId::allocate().unwrap()),
        source: SourceId::new(1),
        channel: ChannelId::new(2),
        acquisition_lease: None,
        artifact_revision: 1,
        data_generation: 1,
    };
    let clock = |id| (id == 7).then_some(ClockDomainId::new(99));
    assert!(matches!(
        Provider::start(&module, &store, source, 1, false, clock),
        Err(AdapterError::Wire(wire::Error::Unauthorized))
    ));
    let mut provider = Provider::start(&module, &store, source, 1, true, clock).unwrap();
    let mut service = MeasurementService::new(canexus_core::measurement::service::Limits {
        max_acquisitions: 2,
        max_subscriptions: 2,
        history_bytes: 65536,
        history_per_series: 16,
        delivery_bytes: 65536,
        every_sample_capacity: 16,
    })
    .unwrap();
    let requests = (1..=2)
        .map(|id| ConsumerRequest {
            request: Request {
                owner: ConsumerId::Recorder(u64::from(id)),
                key: provider.adapter().key(id).unwrap().clone(),
                rate: RequestedRate::Passive,
                delivery: DeliveryMode::EverySample,
                delivery_hz: None,
            },
            overflow: OverflowPolicy::FailClosed,
        })
        .collect();
    service
        .replace(requests, |_| Some(Capabilities::passive()), |_| true)
        .unwrap();
    let ids: Vec<_> = service
        .registry()
        .subscriptions()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(
        provider.poll(&store, 0, |_| panic!()),
        Err(AdapterError::Wire(wire::Error::Backpressure))
    );
    assert_eq!(
        provider.poll(&store, 8, |sample| {
            let observation = *sample.observation();
            let SampleProvenance::External {
                object_id,
                sequence,
                uncertainty_ns,
                ..
            } = observation.provenance
            else {
                panic!()
            };
            assert_eq!(uncertainty_ns, Some(250));
            assert_eq!(observation.timestamp.domain, ClockDomainId::new(99));
            assert_eq!(observation.provenance.can_event_id(), None);
            let route = service.route(ids[object_id as usize - 1]).unwrap();
            assert!(service.publish(
                route,
                sample.key(),
                TimedObservation {
                    timeline_seconds: sequence as f64 / 1000.,
                    observation
                },
                sequence * 1_000_000
            ));
        }),
        Ok(8)
    );
    assert_eq!(
        service.take(ids[0], 0).unwrap().observation.reading.raw(),
        Some(MeasurementScalar::Unsigned(u64::MAX))
    );
    assert_eq!(
        service.take(ids[1], 0).unwrap().observation.reading.raw(),
        Some(MeasurementScalar::Float32Bits(0x41c80000))
    );
    assert_eq!(
        service
            .history(service.route(ids[0]).unwrap())
            .unwrap()
            .latest()
            .unwrap()
            .observation
            .reading,
        MeasurementReading::Gap
    );
    provider.cancel(&store).unwrap();
    let mut next = Provider::start(
        &module,
        &store,
        MeasurementSourceId {
            data_generation: 2,
            ..source
        },
        2,
        true,
        clock,
    )
    .unwrap();
    assert!(store.revoke(image.pin()));
    assert_eq!(
        next.poll(&store, 1, |_| panic!()),
        Err(AdapterError::Native(Error::Unapproved))
    );
    assert_eq!(next.adapter().lifecycle(), Lifecycle::Revoked);
    assert_eq!(
        next.poll(&store, 1, |_| panic!()),
        Err(AdapterError::Wire(wire::Error::Retired))
    );
}

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{EventTimestamp, TimestampOrigin, TimestampQuality},
};
use canexus_plugin_native::panel_session::{Operation, Prepared, Session, Update};

fn poll(session: &mut Session) -> Update {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(update) = session.poll() {
            return update;
        }
        assert!(Instant::now() < deadline, "panel owner did not respond");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn session(example: &str) -> (tempfile::TempDir, Session) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("installed");
    fs::create_dir(&root).unwrap();
    let stage_root = stage(directory.path());
    let (store, image) = prepare(example, &root);
    let prepared = Prepared {
        image: Arc::new(image),
        trust: Arc::new(RwLock::new(store)),
        stage_root,
        trust_path: None,
        workspace_file: None,
    };
    // SAFETY: independently built repository-owned fixture and private stage.
    let session = unsafe { Session::start(move || Ok(prepared), None) }.unwrap();
    (directory, session)
}

fn frame(id: u16, sequence: u64, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            1,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    }
}

#[test]
#[ignore = "requires externally built SDK packages; run in native SDK CI"]
fn sdk_trace_view_computes_columns_through_the_panel_session() {
    use canexus_core::plugin_host::trace_view::Value;

    let (_directory, mut session) = session("trace-view");
    let catalog = poll(&mut session)
        .snapshot
        .unwrap()
        .trace_views
        .unwrap()
        .unwrap();
    assert_eq!(catalog.views()[0].value_columns().count(), 2);
    let frame = frame(0x123, 1, &[0xB0, 0x04, 0xB4]);
    session
        .submit(Operation::TraceRows {
            view: "checksum".into(),
            rows: vec![frame],
        })
        .unwrap();
    let update = poll(&mut session);
    assert_eq!(update.result, Ok(None));
    assert_eq!(
        update.trace_rows,
        Some(vec![vec![Value::Text("OK".into()), Value::Number(12.0)]])
    );
    session.submit(Operation::Shutdown).unwrap();
    assert!(poll(&mut session).closed);
}

#[test]
#[ignore = "requires externally built SDK packages; run in native SDK CI"]
fn sdk_trace_observer_matches_answers_through_the_panel_session() {
    use canexus_core::observer::Status;

    let (_directory, mut session) = session("trace-observer");
    let snapshot = poll(&mut session).snapshot.unwrap();
    assert_eq!(snapshot.trace_views, Ok(None));
    let observer = snapshot.trace_observer.unwrap().unwrap();
    assert_eq!(observer.info().title, "SDK commands");
    let mut observe = |restart, frames| {
        session
            .submit(Operation::Observe { restart, frames })
            .unwrap();
        let update = poll(&mut session);
        assert_eq!(update.result, Ok(None));
        let found = update.observed.unwrap();
        found
            .into_iter()
            .map(|one| one.map(|one| one.status))
            .collect::<Vec<_>>()
    };
    let command = frame(0x240, 1, &[0x11]);
    // More frames than one native call takes.
    let mut frames = vec![command];
    frames.extend((2..100).map(|at| frame(0x300, at, &[])));
    frames.push(frame(0x241, 100, &[0, 0x11]));
    let found = observe(true, frames);
    assert_eq!(found[0], Some(Status::Neutral));
    assert!(found[1..99].iter().all(Option::is_none));
    assert_eq!(found[99], Some(Status::Good));
    observe(false, vec![command]);
    let refused = frame(0x241, 102, &[7, 0x11]);
    assert_eq!(observe(false, vec![refused]), [Some(Status::Bad)]);
    observe(false, vec![command]);
    assert_eq!(observe(true, vec![refused]), [Some(Status::Caution)]);
    session.submit(Operation::Shutdown).unwrap();
    assert!(poll(&mut session).closed);
}
