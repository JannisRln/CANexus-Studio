//! Cross-platform native loading with an independently compiled fixture.

use canexus_core::{
    plugin_host::{Requirement, CONTRACT_VERSION},
    plugin_package::{
        self,
        trust::{ArtifactImage, Pin, Store},
        Sha256Digest, Target, MANIFEST_FILE, SCHEMA_VERSION,
    },
};
use canexus_plugin_native::{Error, Module, MAX_INSTANCES};
use serde_json::json;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(1);

fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("canexus-native-test-{}-{id}", std::process::id()));
            match private_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("fixture: {error}"),
            }
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        private_dir(&path).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn requirement() -> Requirement<'static> {
    Requirement {
        id: "example.echo",
        minimum: [1, 0, 0],
        maximum_exclusive: Some([2, 0, 0]),
    }
}

fn target_name(target: Target) -> &'static str {
    match target {
        Target::LinuxX86_64 => "linux-x86_64",
        Target::LinuxAarch64 => "linux-aarch64",
        Target::WindowsX86_64 => "windows-x86_64",
        Target::WindowsAarch64 => "windows-aarch64",
    }
}

fn build(fixture: &Fixture, variant: &str) -> (Store, ArtifactImage, PathBuf) {
    let target = Target::current().expect("supported platform");
    let build = fixture.dir(&format!("build-{variant}"));
    let binary = build.join(target.filename());
    let receiving = variant.starts_with("rx_");
    let panel = variant == "panel_fixture";
    let trace_rows = variant == "trace_rows_fixture";
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(if panel {
        "tests/fixtures/panel.rs"
    } else if trace_rows {
        "tests/fixtures/trace_rows.rs"
    } else if receiving {
        "tests/fixtures/capture.rs"
    } else {
        "tests/fixtures/echo.rs"
    });
    let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--crate-type=cdylib", "--edition=2021", "-C", "panic=abort"])
        .arg("--cfg")
        .arg(variant)
        .arg(source)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "independent fixture compilation: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let package_dir = fixture.dir(&format!("package-{variant}"));
    let bytes = fs::read(&binary).unwrap();
    let artifact = package_dir.join(target.filename());
    fs::write(&artifact, &bytes).unwrap();
    let mut value = json!({
        "schema_version": SCHEMA_VERSION,
        "id": "example.echo",
        "version": [1, 0, 0],
        "host_contract": CONTRACT_VERSION,
        "kind": "automation",
        "capabilities": {
            "discover_capture": false,
            "read_capture_health": false,
            "receive_capture": receiving || trace_rows
        },
        "actions": [
            {"id": "echo", "title": "Echo", "max_request_bytes": 4, "max_reply_bytes": 4},
            {"id": "count", "title": "Count", "max_request_bytes": 4, "max_reply_bytes": 4}
        ],
        "artifacts": [{
            "target": target_name(target),
            "size": bytes.len(),
            "sha256": Sha256Digest::of(&bytes).to_string()
        }]
    });
    if panel {
        value["kind"] = json!("panel");
        value["actions"] = json!([
            {"id": "panel.describe", "title": "Panel description", "max_request_bytes": 0, "max_reply_bytes": 4096},
            {"id": "trace_view.describe", "title": "Trace views", "max_request_bytes": 0, "max_reply_bytes": 4096},
            {"id": "add", "title": "Add", "max_request_bytes": 1, "max_reply_bytes": 1},
            {"id": "read", "title": "Read", "max_request_bytes": 0, "max_reply_bytes": 16}
        ]);
    } else if trace_rows {
        value["kind"] = json!("panel");
        value["actions"] = json!([
            {"id": "trace_view.describe", "title": "Trace views", "max_request_bytes": 0, "max_reply_bytes": 4096},
            {"id": "trace_view.rows", "title": "Trace values", "max_request_bytes": 8192, "max_reply_bytes": 65536},
            {"id": "about", "title": "About", "max_request_bytes": 0, "max_reply_bytes": 16}
        ]);
    } else if receiving {
        value["actions"] = json!([
            {"id": "stats", "title": "Stats", "max_request_bytes": 0, "max_reply_bytes": 64}
        ]);
    }
    fs::write(
        package_dir.join(MANIFEST_FILE),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
    let package = plugin_package::inspect_package(&package_dir).unwrap();
    plugin_package::verify_integrity(&package).unwrap();
    let mut store = Store::default();
    store
        .approve(Pin::candidate(&package, target).unwrap())
        .unwrap();
    let image = store.prepare(&package, requirement(), target).unwrap();
    (store, image, artifact)
}

#[test]
fn independent_library_lifecycle_bounded_commands_and_revocation() {
    let fixture = Fixture::new();
    let root = fixture.dir("stage");
    let (mut store, image, artifact) = build(&fixture, "valid_fixture");
    // The verified image is independent of the original mutable package.
    fs::write(artifact, b"not a library").unwrap();
    // SAFETY: these binaries were built from the trusted, included fixture,
    // the test owns its private root and no third-party code is loaded.
    assert!(matches!(
        unsafe { Module::load(&Store::default(), &image, &root) },
        Err(Error::Unapproved)
    ));
    let module = unsafe { Module::load(&store, &image, &root) }.unwrap();
    let mut first = module.open(&store).unwrap();
    let mut second = module.open(&store).unwrap();
    let mut reply = [0xaa; 8];
    assert_eq!(first.invoke(&store, "echo", b"test", &mut reply), Ok(4));
    assert_eq!(reply, *b"test\xaa\xaa\xaa\xaa");
    assert_eq!(first.invoke(&store, "count", &[], &mut reply), Ok(1));
    assert_eq!(reply[0], 1);
    assert_eq!(first.invoke(&store, "count", &[], &mut reply), Ok(1));
    assert_eq!(reply[0], 2);
    assert_eq!(second.invoke(&store, "count", &[], &mut reply), Ok(1));
    assert_eq!(reply[0], 1);
    assert_eq!(
        first.invoke(&store, "echo", b"large", &mut reply),
        Err(Error::RequestTooLarge)
    );
    assert_eq!(
        first.invoke(&store, "echo", b"", &mut reply[..3]),
        Err(Error::ReplyBufferTooSmall)
    );
    assert_eq!(
        first.invoke(&store, "missing", &[], &mut reply),
        Err(Error::UnknownAction)
    );
    let remaining: Vec<_> = (2..MAX_INSTANCES)
        .map(|_| module.open(&store).unwrap())
        .collect();
    assert!(matches!(module.open(&store), Err(Error::InstanceLimit)));
    drop(remaining);
    assert!(store.revoke(image.pin()));
    assert!(matches!(module.open(&store), Err(Error::Unapproved)));
    assert_eq!(
        first.invoke(&store, "count", &[], &mut reply),
        Err(Error::Unapproved)
    );
    first.close().unwrap();
    second.close().unwrap();
    // Revocation doesn't prevent unloading or cleanup.
    drop(module);
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn rejects_bad_abi_missing_symbol_and_mismatched_metadata() {
    let fixture = Fixture::new();
    let root = fixture.dir("stage");
    for (variant, expected) in [
        ("wrong_abi", Error::AbiMismatch { actual: 99 }),
        ("missing_invoke", Error::Symbol("cx_plugin_invoke")),
        ("wrong_descriptor", Error::DescriptorMismatch),
    ] {
        let (store, image, _) = build(&fixture, variant);
        // SAFETY: all variants use the documented function signatures and
        // trusted test code; they intentionally return incompatible metadata.
        let result = unsafe { Module::load(&store, &image, &root) };
        assert!(
            matches!(result, Err(error) if error == expected),
            "{variant}"
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }
}

#[test]
fn malformed_reply_length_poisoning_never_exposes_unbounded_reply() {
    let fixture = Fixture::new();
    let root = fixture.dir("stage");
    let (store, image, _) = build(&fixture, "invalid_length");
    // SAFETY: fixture writes only within bounds but reports a bad length.
    let module = unsafe { Module::load(&store, &image, &root) }.unwrap();
    let mut instance = module.open(&store).unwrap();
    let mut reply = [0xaa; 4];
    assert_eq!(
        instance.invoke(&store, "echo", b"test", &mut reply),
        Err(Error::InvalidReplyLength)
    );
    assert_eq!(reply, [0; 4]);
    assert!(matches!(module.open(&store), Err(Error::Poisoned)));
    assert_eq!(
        instance.invoke(&store, "count", &[], &mut reply),
        Err(Error::Poisoned)
    );
    instance.close().unwrap();
    drop(module);
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn external_definition_uses_scoped_host_commands_and_live_owner_approval() {
    use canexus_core::{
        app_service::{AppService, ErrorKind},
        ingest::{BatchBudget, IngestConfig},
        plugin_host::{self, Host, Limits, ShutdownReport},
        session::{provider::CaptureProviders, FlushClock, SessionConfig},
        SourceId,
    };
    use canexus_plugin_native::runtime::{Definition, FAULT_UNAPPROVED};
    use std::{
        sync::{Arc, RwLock},
        time::Duration,
    };

    let fixture = Fixture::new();
    let root = fixture.dir("host-stage");
    let (store, image, _) = build(&fixture, "host_fixture");
    let image = Arc::new(image);
    let trust = Arc::new(RwLock::new(store));
    let definition = Definition::new(&image);
    let mut service = AppService::new(
        CaptureProviders::new(true),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = Host::new(project, Limits::default()).unwrap();
    // SAFETY: independently compiled trusted fixture, owner-controlled root.
    unsafe { definition.register(&mut host, Arc::clone(&trust), root.clone()) }.unwrap();
    assert_eq!(
        host.discover().collect::<Vec<_>>(),
        [(definition.manifest(), false)]
    );
    let lifetime = Duration::from_secs(60);
    assert_eq!(
        host.open(&mut service, requirement(), CONTRACT_VERSION, lifetime),
        Err(plugin_host::Error::Disabled)
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    host.set_enabled(definition.manifest().id, true).unwrap();
    let first = host
        .open(&mut service, requirement(), CONTRACT_VERSION, lifetime)
        .unwrap();
    let second = host
        .open(&mut service, requirement(), CONTRACT_VERSION, lifetime)
        .unwrap();
    let binding = |handle| {
        host.commands(&service)
            .into_iter()
            .find(|binding| binding.instance == handle && binding.action.id == "count")
            .unwrap()
    };
    let a = binding(first);
    let b = binding(second);
    let mut reply = [0; 4];
    assert_eq!(host.invoke_command(&mut service, a, &[], &mut reply), Ok(1));
    assert_eq!(reply[0], 1);
    assert_eq!(host.invoke_command(&mut service, a, &[], &mut reply), Ok(1));
    assert_eq!(reply[0], 2);
    assert_eq!(host.invoke_command(&mut service, b, &[], &mut reply), Ok(1));
    assert_eq!(reply[0], 1);
    assert!(trust.write().unwrap().revoke(image.pin()));
    assert_eq!(
        host.invoke_command(&mut service, a, &[], &mut reply),
        Err(plugin_host::Error::Plugin(FAULT_UNAPPROVED))
    );
    assert_eq!(reply, [0; 4]);
    assert_eq!(
        host.open(&mut service, requirement(), CONTRACT_VERSION, lifetime),
        Err(plugin_host::Error::Plugin(FAULT_UNAPPROVED))
    );
    assert_eq!(host.health(first).unwrap().failed_calls, 1);
    trust.write().unwrap().approve(image.pin().clone()).unwrap();
    service.close_project(project);
    assert!(matches!(
        host.invoke_command(&mut service, a, &[], &mut reply),
        Err(plugin_host::Error::Service(
            ErrorKind::UnknownClient | ErrorKind::StaleHandle
        ))
    ));
    assert!(host.commands(&service).is_empty());
    assert_eq!(
        host.close_all(&mut service),
        ShutdownReport {
            closed: 2,
            failed: 0
        }
    );
    assert_eq!(
        host.invoke_command(&mut service, a, &[], &mut reply),
        Err(plugin_host::Error::StaleHandle)
    );
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

mod capture_api {
    use super::*;
    use canexus_core::{
        app_service::{
            AppService, Command, ErrorKind, Origin, Permission, ProjectHandle, Reply, Scope,
            SessionHandle, SERVICE_VERSION,
        },
        event::{
            ethernet::synthetic::{EthernetFixture, VirtualEthernetAdapter},
            ChannelId, EventDirection,
        },
        ingest::{BatchBudget, IngestConfig},
        plugin_host::{self, capture::Poll, Host, Limits},
        session::{
            provider::{CaptureProviders, ProviderId, StartedProvider},
            FlushClock, SessionConfig,
        },
        time::{ClockDomainId, TimestampResolution},
        virtual_can::{fixtures, VirtualCanAdapter},
        SourceId,
    };
    use canexus_plugin_native::runtime::{Definition, FAULT_NATIVE, FAULT_UNAPPROVED};
    use std::{
        sync::{Arc, RwLock},
        time::{Duration, Instant},
    };

    const SOURCE: SourceId = SourceId::new(1);
    const OTHER: SourceId = SourceId::new(2);
    const LIFETIME: Duration = Duration::from_secs(60);

    fn service(batch_events: usize) -> AppService {
        AppService::new(
            CaptureProviders::new(true),
            SessionConfig {
                ingest: IngestConfig::new(batch_events, 4, 4).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(2 * 1024 * 1024),
        )
    }

    fn start(
        service: &mut AppService,
        project: ProjectHandle,
        provider: ProviderId,
    ) -> SessionHandle {
        let owner = service
            .connect(project, Origin::Cli, Instant::now() + LIFETIME)
            .unwrap();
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
            panic!("expected capture");
        };
        service.disconnect(owner);
        session
    }

    fn feed_can(service: &AppService, session: SessionHandle, repeat: usize) {
        let StartedProvider::Can(can) = service.capture(session).unwrap() else {
            panic!("CAN");
        };
        let pattern = fixtures::mixed_classic_fd();
        let script: Vec<_> = (0..repeat)
            .flat_map(|index| {
                pattern.iter().map(move |frame| {
                    let mut frame = *frame;
                    frame.at_tick += index as u64 * 30;
                    frame
                })
            })
            .collect();
        let mut adapter = VirtualCanAdapter::new(
            SOURCE,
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
    }

    fn feed_ethernet(service: &AppService, session: SessionHandle, count: usize) {
        let StartedProvider::Ethernet(ethernet) = service.capture(session).unwrap() else {
            panic!("Ethernet");
        };
        let mut bytes = [0; 60];
        bytes[..6].fill(0xff);
        bytes[12..14].copy_from_slice(&[8, 0]);
        let script = vec![
            EthernetFixture {
                at_tick: 1,
                channel: ChannelId::new(1),
                direction: EventDirection::Rx,
                bytes: &bytes,
            };
            count
        ];
        let mut adapter = VirtualEthernetAdapter::new(
            SOURCE,
            ClockDomainId::new(2),
            TimestampResolution::new(125, 2).unwrap(),
            &script,
        )
        .unwrap();
        adapter.start().unwrap();
        let input = ethernet.input();
        for _ in 0..count {
            assert!(input
                .poll_virtual(input.generation(), &mut adapter, 1)
                .unwrap());
        }
    }

    fn stats(
        host: &mut Host<'_>,
        service: &mut AppService,
        handle: plugin_host::Handle,
    ) -> [u64; 8] {
        let mut reply = [0; 64];
        assert_eq!(
            host.invoke(service, handle, "stats", &[], &mut reply),
            Ok(64)
        );
        std::array::from_fn(|i| u64::from_le_bytes(reply[i * 8..i * 8 + 8].try_into().unwrap()))
    }

    #[test]
    fn native_capture_uses_exact_grants_full_wire_metadata_and_independent_feeds() {
        let fixture = Fixture::new();
        let root = fixture.dir("stage");
        let (store, image, _) = build(&fixture, "rx_valid");
        let image = Arc::new(image);
        let trust = Arc::new(RwLock::new(store));
        let definition = Definition::new(&image);
        let mut service = service(1);
        let project = service.open_project(&[SOURCE, OTHER]).unwrap();
        let can = start(&mut service, project, ProviderId::VirtualCan);
        let eth = start(&mut service, project, ProviderId::SyntheticEthernet);
        let mut host = Host::new(project, Limits::default()).unwrap();
        // SAFETY: trusted independently compiled fixture and private stage.
        unsafe { definition.register(&mut host, Arc::clone(&trust), root.clone()) }.unwrap();
        host.set_enabled(requirement().id, true).unwrap();
        let handle = host
            .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
            .unwrap();
        assert_eq!(
            host.subscribe_capture(&service, handle, can, SOURCE, 4),
            Err(plugin_host::Error::Service(ErrorKind::PermissionDenied))
        );
        host.grant(
            &mut service,
            handle,
            Scope::Session(can),
            Permission::ReceiveCapture(SOURCE),
        )
        .unwrap();
        assert_eq!(
            host.subscribe_capture(&service, handle, can, OTHER, 4),
            Err(plugin_host::Error::Service(ErrorKind::PermissionDenied))
        );
        assert_eq!(
            host.subscribe_capture(&service, handle, eth, SOURCE, 1),
            Err(plugin_host::Error::Service(ErrorKind::PermissionDenied))
        );
        let can_feed = host
            .subscribe_capture(&service, handle, can, SOURCE, 4)
            .unwrap();
        host.grant(
            &mut service,
            handle,
            Scope::Session(eth),
            Permission::ReceiveCapture(SOURCE),
        )
        .unwrap();
        let eth_feed = host
            .subscribe_capture(&service, handle, eth, SOURCE, 1)
            .unwrap();
        assert_eq!(
            host.poll_capture(&service, handle, can_feed),
            Ok(Poll::Empty)
        );
        feed_can(&service, can, 2);
        feed_ethernet(&service, eth, 1);
        for _ in 0..4 {
            assert_eq!(
                host.poll_capture(&service, handle, can_feed),
                Ok(Poll::Delivered { events: 1 })
            );
        }
        assert_eq!(
            host.poll_capture(&service, handle, eth_feed),
            Ok(Poll::Delivered { events: 1 })
        );
        let counts = stats(&mut host, &mut service, handle);
        assert_eq!(&counts[..5], &[4, 1, 15, 126, 4]);
        assert_eq!(counts[5], can.generation().get());
        assert_eq!(counts[6], eth.generation().get());
        assert_eq!(counts[7], 5);
        // Revocation is checked again inside the native worker.
        assert!(trust.write().unwrap().revoke(image.pin()));
        feed_ethernet(&service, eth, 1);
        assert_eq!(
            host.poll_capture(&service, handle, eth_feed),
            Err(plugin_host::Error::Plugin(FAULT_UNAPPROVED))
        );
        assert_eq!(
            host.poll_capture(&service, handle, eth_feed),
            Err(plugin_host::Error::UnknownSubscription)
        );
        assert!(service.capture(eth).is_some());
        host.revoke(
            &mut service,
            handle,
            Scope::Session(can),
            Permission::ReceiveCapture(SOURCE),
        )
        .unwrap();
        assert_eq!(
            host.poll_capture(&service, handle, can_feed),
            Err(plugin_host::Error::UnknownSubscription)
        );
        host.close(&mut service, handle).unwrap();
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn native_capture_splits_large_batches_and_callback_failure_detaches_only_failed_feed() {
        let fixture = Fixture::new();
        let root = fixture.dir("stage");
        let (store, image, _) = build(&fixture, "rx_fail");
        let image = Arc::new(image);
        let definition = Definition::new(&image);
        let trust = Arc::new(RwLock::new(store));
        let mut service = service(300);
        let project = service.open_project(&[SOURCE]).unwrap();
        let can = start(&mut service, project, ProviderId::VirtualCan);
        let eth = start(&mut service, project, ProviderId::SyntheticEthernet);
        let mut host = Host::new(project, Limits::default()).unwrap();
        // SAFETY: trusted independently compiled fixture and private stage.
        unsafe { definition.register(&mut host, trust, root.clone()) }.unwrap();
        host.set_enabled(requirement().id, true).unwrap();
        let handle = host
            .open(&mut service, requirement(), CONTRACT_VERSION, LIFETIME)
            .unwrap();
        for session in [can, eth] {
            host.grant(
                &mut service,
                handle,
                Scope::Session(session),
                Permission::ReceiveCapture(SOURCE),
            )
            .unwrap();
        }
        let can_feed = host
            .subscribe_capture(&service, handle, can, SOURCE, 1)
            .unwrap();
        let eth_feed = host
            .subscribe_capture(&service, handle, eth, SOURCE, 1)
            .unwrap();
        feed_can(&service, can, 75);
        assert_eq!(
            host.poll_capture(&service, handle, can_feed),
            Ok(Poll::Delivered { events: 300 })
        );
        let counts = stats(&mut host, &mut service, handle);
        assert_eq!(counts[0], 300);
        assert_eq!(counts[7], 2);
        feed_ethernet(&service, eth, 300);
        assert_eq!(
            host.poll_capture(&service, handle, eth_feed),
            Err(plugin_host::Error::Plugin(FAULT_NATIVE))
        );
        assert_eq!(
            host.poll_capture(&service, handle, eth_feed),
            Err(plugin_host::Error::UnknownSubscription)
        );
        assert_eq!(
            host.poll_capture(&service, handle, can_feed),
            Ok(Poll::Empty)
        );
        assert!(service.capture(eth).is_some());
        assert!(service.capture(can).is_some());
        host.close(&mut service, handle).unwrap();
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn receive_capability_requires_abi_two_and_the_capture_symbol() {
        let fixture = Fixture::new();
        let root = fixture.dir("stage");
        for (variant, expected) in [
            ("rx_legacy", Error::UnsupportedCapabilities),
            ("rx_missing", Error::Symbol("cx_plugin_capture")),
        ] {
            let (store, image, _) = build(&fixture, variant);
            // SAFETY: trusted fixture variants conform to exported signatures.
            assert!(
                matches!(unsafe { Module::load(&store, &image, &root) }, Err(error) if error == expected)
            );
            assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        }
    }
}

#[test]
fn independent_native_panel_schema_and_commands_survive_view_recreation() {
    use canexus_core::{
        app_service::AppService,
        ingest::{BatchBudget, IngestConfig},
        plugin_host::{
            panel::{
                Catalog, Error as PanelError, Placement, Reply, SavedPanel, Status, Workspace,
            },
            Host, Limits,
        },
        session::{provider::CaptureProviders, FlushClock, SessionConfig},
        SourceId,
    };
    use canexus_plugin_native::runtime::Definition;
    use std::{
        sync::{Arc, RwLock},
        time::Duration,
    };

    let fixture = Fixture::new();
    let root = fixture.dir("stage");
    let (store, image, _) = build(&fixture, "panel_fixture");
    let image = Arc::new(image);
    let trust = Arc::new(RwLock::new(store));
    let definition = Definition::new(&image);
    let mut service = AppService::new(
        CaptureProviders::new(true),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 4).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(128 * 1024),
    );
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = Host::new(project, Limits::default()).unwrap();
    // SAFETY: independently compiled fixture and private stage.
    unsafe { definition.register(&mut host, Arc::clone(&trust), root.clone()) }.unwrap();
    host.set_enabled(requirement().id, true).unwrap();
    let handle = host
        .open(
            &mut service,
            requirement(),
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    let catalog = Catalog::query(&mut host, &mut service, handle).unwrap();
    assert_eq!(catalog.panels()[0].id, "counter");
    let mut workspace = Workspace::new(project);
    workspace
        .insert(SavedPanel::new("one", requirement().id, "counter", 1, Placement::Docked).unwrap())
        .unwrap();
    workspace
        .insert(SavedPanel::new("two", requirement().id, "counter", 1, Placement::Docked).unwrap())
        .unwrap();
    let first = workspace.bind(&host, &service, "one", &catalog).unwrap();
    let second = workspace.bind(&host, &service, "two", &catalog).unwrap();
    workspace.set_state(first, b"local-state").unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, first, "increment"),
        Ok(Reply::Command(vec![3]))
    );
    let floated = workspace.recreate(first, Placement::Floating).unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, first, "increment"),
        Err(PanelError::StaleView)
    );
    assert_eq!(
        workspace.invoke(&mut host, &mut service, second, "value"),
        Ok(Reply::Readout("3".into()))
    );
    let docked = workspace.recreate(floated, Placement::Docked).unwrap();
    workspace.hide(docked).unwrap();
    workspace.show("one").unwrap();
    let reopened = workspace.bind(&host, &service, "one", &catalog).unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, reopened, "value"),
        Ok(Reply::Readout("3".into()))
    );
    let bytes = workspace.encode().unwrap();
    let mut restored = Workspace::decode(project, &bytes).unwrap();
    assert_eq!(
        restored.presentation("one").unwrap().status,
        Status::Placeholder(None)
    );
    let restored_token = restored.bind(&host, &service, "one", &catalog).unwrap();
    assert_eq!(
        restored.presentation("one").unwrap().saved.state(),
        b"local-state"
    );
    assert_eq!(
        restored.invoke(&mut host, &mut service, restored_token, "value"),
        Ok(Reply::Readout("3".into()))
    );
    assert!(trust.write().unwrap().revoke(image.pin()));
    assert!(matches!(
        restored.invoke(&mut host, &mut service, restored_token, "increment"),
        Err(PanelError::Host(_))
    ));
    host.close(&mut service, handle).unwrap();
    assert_eq!(restored.prune(&host, &service), 1);
    assert!(matches!(
        restored.presentation("one").unwrap().status,
        Status::Placeholder(Some(_))
    ));
    assert_eq!(
        restored.presentation("one").unwrap().saved.state(),
        b"local-state"
    );
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn asynchronous_panel_owner_runs_real_native_commands_and_preserves_view_state() {
    use canexus_core::{
        app_service::{
            AppService, ClientHandle, Command, ErrorKind, Origin, Permission, ProjectHandle,
            Reply as ServiceReply, Scope, SERVICE_VERSION,
        },
        ingest::{BatchBudget, IngestConfig},
        plugin_host::{
            panel::{Placement, Reply, Status},
            ServiceAccess,
        },
        session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        },
        SourceId,
    };
    use canexus_plugin_native::panel_session::{
        Error as SessionError, Operation, Prepared, ServiceBinding, Session, Update,
    };
    use std::{
        sync::{Arc, Mutex, RwLock},
        thread,
        time::{Duration, Instant},
    };

    fn poll(session: &mut Session) -> Update {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(update) = session.poll() {
                return update;
            }
            assert!(Instant::now() < deadline, "panel owner did not respond");
            thread::sleep(Duration::from_millis(2));
        }
    }

    let fixture = Fixture::new();
    let root = fixture.dir("stage");
    let (store, image, _) = build(&fixture, "panel_fixture");
    let trust_path = fixture.0.join("trust.json");
    fs::write(&trust_path, store.encode().unwrap()).unwrap();
    let image = Arc::new(image);
    let trust = Arc::new(RwLock::new(store));
    let prepare = {
        let image = Arc::clone(&image);
        let trust = Arc::clone(&trust);
        let root = root.clone();
        let trust_path = trust_path.clone();
        move || {
            Ok(Prepared {
                image,
                trust,
                workspace_file: Some(root.join("views.json")),
                stage_root: root,
                trust_path: Some(trust_path),
                trace_rows: false,
            })
        }
    };
    // SAFETY: independently compiled fixture and owner-private staging root.
    let mut session = unsafe { Session::start(prepare, None) }.unwrap();
    assert_eq!(session.submit(Operation::Shutdown), Err(SessionError::Busy));
    let ready = poll(&mut session);
    assert_eq!(ready.result, Ok(None));
    let ready = ready.snapshot.unwrap();
    assert_eq!(ready.panels[0].id, "counter");
    // The independently built provider also describes a host-rendered Trace View.
    let traces = ready.trace_views.unwrap().unwrap();
    assert_eq!(traces.plugin_id(), "example.echo");
    assert_eq!(traces.views()[0].id, "counter-trace");
    assert_eq!(traces.views()[0].columns.len(), 5);
    session
        .submit(Operation::TraceAction {
            view: "counter-trace".into(),
            action: "counter".into(),
        })
        .unwrap();
    assert_eq!(
        poll(&mut session).result,
        Ok(Some(Reply::Readout("0".into())))
    );
    session
        .submit(Operation::TraceAction {
            view: "counter-trace".into(),
            action: "undeclared".into(),
        })
        .unwrap();
    assert!(matches!(
        poll(&mut session).result,
        Err(SessionError::TraceView(_))
    ));
    session
        .submit(Operation::Create {
            view: "one".into(),
            panel: "counter".into(),
        })
        .unwrap();
    let created = poll(&mut session);
    assert_eq!(created.result, Ok(None));
    let Status::Bound(token) = created.snapshot.unwrap().views[0].status else {
        panic!("bound");
    };
    session
        .submit(Operation::Invoke {
            token,
            control: "increment".into(),
        })
        .unwrap();
    assert_eq!(poll(&mut session).result, Ok(Some(Reply::Command(vec![3]))));
    session
        .submit(Operation::State {
            token,
            bytes: b"state".to_vec(),
        })
        .unwrap();
    assert_eq!(poll(&mut session).result, Ok(None));
    session
        .submit(Operation::Recreate {
            token,
            placement: Placement::Floating,
        })
        .unwrap();
    let moved = poll(&mut session).snapshot.unwrap();
    let Status::Bound(current) = moved.views[0].status else {
        panic!("bound");
    };
    assert_ne!(token, current);
    assert_eq!(moved.views[0].saved.state(), b"state");
    session
        .submit(Operation::Invoke {
            token,
            control: "increment".into(),
        })
        .unwrap();
    assert!(matches!(
        poll(&mut session).result,
        Err(SessionError::Panel(_))
    ));
    session
        .submit(Operation::Invoke {
            token: current,
            control: "value".into(),
        })
        .unwrap();
    assert_eq!(
        poll(&mut session).result,
        Ok(Some(Reply::Readout("3".into())))
    );
    session.submit(Operation::Save).unwrap();
    assert_eq!(poll(&mut session).result, Ok(None));
    assert_eq!(fs::read(root.join("views.json")).unwrap(), moved.saved);
    fs::write(&trust_path, Store::default().encode().unwrap()).unwrap();
    session.submit(Operation::Save).unwrap();
    assert_eq!(poll(&mut session).result, Ok(None));
    assert!(!trust.read().unwrap().is_approved(image.pin()));
    session
        .submit(Operation::Invoke {
            token: current,
            control: "increment".into(),
        })
        .unwrap();
    assert!(matches!(
        poll(&mut session).result,
        Err(SessionError::Panel(_))
    ));
    session.submit(Operation::Shutdown).unwrap();
    let closed = poll(&mut session);
    assert!(closed.closed);
    assert_eq!(closed.result, Ok(None));
    assert_eq!(
        session.submit(Operation::Shutdown),
        Err(SessionError::Closed)
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    assert!(root.join("views.json").is_file());

    let mut store = Store::default();
    store.approve(image.pin().clone()).unwrap();
    fs::write(&trust_path, store.encode().unwrap()).unwrap();
    let prepare = {
        let root = root.clone();
        let image = Arc::clone(&image);
        move || {
            Ok(Prepared {
                image,
                trust: Arc::new(RwLock::new(store)),
                workspace_file: Some(root.join("views.json")),
                stage_root: root,
                trust_path: Some(trust_path),
                trace_rows: false,
            })
        }
    };
    // The restored native plugin borrows an already running owner's service.
    struct Shared(Arc<Mutex<AppService>>);
    impl ServiceAccess for Shared {
        fn connect_plugin(
            &mut self,
            project: ProjectHandle,
            expires_at: Instant,
        ) -> Result<(ClientHandle, Arc<()>), ErrorKind> {
            ServiceAccess::connect_plugin(&mut *self.0.lock().unwrap(), project, expires_at)
        }

        fn validate_plugin_client(
            &self,
            project: ProjectHandle,
            client: ClientHandle,
        ) -> Result<(), ErrorKind> {
            ServiceAccess::validate_plugin_client(&*self.0.lock().unwrap(), project, client)
        }

        fn dispatch_plugin(
            &mut self,
            client: ClientHandle,
            command: Command,
        ) -> Result<ServiceReply, ErrorKind> {
            ServiceAccess::dispatch_plugin(&mut *self.0.lock().unwrap(), client, command)
        }

        fn disconnect_plugin(&mut self, client: ClientHandle) {
            ServiceAccess::disconnect_plugin(&mut *self.0.lock().unwrap(), client);
        }
    }

    let mut owner_service = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 4).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(128 * 1024),
    );
    let project = owner_service.open_project(&[SourceId::new(1)]).unwrap();
    let owner = owner_service
        .connect(
            project,
            Origin::Gui,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
    owner_service
        .grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    let ServiceReply::Started(capture) = owner_service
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
        panic!("capture");
    };
    let shared = Arc::new(Mutex::new(owner_service));
    let binding = ServiceBinding {
        project,
        access: Box::new(Shared(Arc::clone(&shared))),
    };
    // SAFETY: same independently compiled fixture and private stage.
    let mut restored = unsafe { Session::start_bound(prepare, None, Some(binding)) }.unwrap();
    let startup = poll(&mut restored);
    assert_eq!(startup.result, Ok(None));
    {
        let service = shared.lock().unwrap();
        assert!(service.capture(capture).is_some());
        assert!(service
            .client_summaries()
            .iter()
            .any(|client| client.origin == Origin::Plugin && client.grants == 0));
    }
    let restored_view = &startup.snapshot.as_ref().unwrap().views[0];
    assert_eq!(restored_view.saved.state(), b"state");
    assert_eq!(restored_view.saved.placement(), Placement::Floating);
    let Status::Bound(restored_token) = restored_view.status else {
        panic!("restored view not bound");
    };
    assert_ne!(restored_token, current);
    restored
        .submit(Operation::Invoke {
            token: current,
            control: "value".into(),
        })
        .unwrap();
    assert!(matches!(
        poll(&mut restored).result,
        Err(SessionError::Panel(_))
    ));
    restored
        .submit(Operation::Invoke {
            token: restored_token,
            control: "value".into(),
        })
        .unwrap();
    assert_eq!(
        poll(&mut restored).result,
        Ok(Some(Reply::Readout("0".into())))
    );
    restored.submit(Operation::Shutdown).unwrap();
    assert!(poll(&mut restored).closed);
    let mut service = shared.lock().unwrap();
    assert!(service.capture(capture).is_some());
    assert_eq!(service.client_summaries().len(), 1);
    service.stop_capture(capture).unwrap();
    service.close_project(project);
}

#[test]
fn trace_only_plugin_computes_columns_only_with_explicit_row_consent() {
    use canexus_core::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, Observed, RawEventId},
        plugin_host::trace_view::{self, Value},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use canexus_plugin_native::panel_session::{
        Error as SessionError, Operation, Prepared, Session, Update,
    };
    use std::{
        sync::{Arc, RwLock},
        thread,
        time::{Duration, Instant},
    };

    fn poll(session: &mut Session) -> Update {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(update) = session.poll() {
                return update;
            }
            assert!(Instant::now() < deadline, "panel owner did not respond");
            thread::sleep(Duration::from_millis(2));
        }
    }
    let row = |sequence, data: &[u8]| Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x100).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    };

    let fixture = Fixture::new();
    let root = fixture.dir("stage");
    let (store, image, _) = build(&fixture, "trace_rows_fixture");
    let image = Arc::new(image);
    let trust = Arc::new(RwLock::new(store));
    for consent in [false, true] {
        let prepare = {
            let (image, trust, stage_root) = (image.clone(), trust.clone(), root.clone());
            move || {
                Ok(Prepared {
                    image,
                    trust,
                    stage_root,
                    trust_path: None,
                    workspace_file: None,
                    trace_rows: consent,
                })
            }
        };
        // SAFETY: independently compiled fixture and owner-private staging root.
        let mut session = unsafe { Session::start(prepare, None) }.unwrap();
        let ready = poll(&mut session).snapshot.unwrap();
        // A plugin may contribute Trace Views without any dockable panel.
        assert!(ready.panels.is_empty());
        assert_eq!(ready.trace_views.unwrap().unwrap().views().len(), 2);
        session
            .submit(Operation::TraceRows {
                view: "values".into(),
                rows: vec![row(1, &[3, 4]), row(2, &[])],
            })
            .unwrap();
        let update = poll(&mut session);
        assert!(update.snapshot.is_none() && !update.closed);
        if consent {
            assert_eq!(update.result, Ok(None));
            assert_eq!(
                update.trace_rows,
                Some(vec![
                    vec![Value::Integer(7), Value::Number(1.5)],
                    vec![Value::Integer(0), Value::Missing],
                ])
            );
            // A reply that does not match the request is rejected as a whole.
            session
                .submit(Operation::TraceRows {
                    view: "broken".into(),
                    rows: vec![row(3, &[1])],
                })
                .unwrap();
            assert_eq!(
                poll(&mut session).result,
                Err(SessionError::TraceView(trace_view::Error::InvalidReply))
            );
            assert_eq!(
                session.submit(Operation::TraceRows {
                    view: "values".into(),
                    rows: vec![row(4, &[1]); trace_view::MAX_ROWS + 1],
                }),
                Err(SessionError::InvalidRequest)
            );
            // Revoked trust fences rows like every other native command.
            assert!(trust.write().unwrap().revoke(image.pin()));
            session
                .submit(Operation::TraceRows {
                    view: "values".into(),
                    rows: vec![row(5, &[1])],
                })
                .unwrap();
            assert!(poll(&mut session).result.is_err());
        } else {
            assert_eq!(update.result, Err(SessionError::RowAccessDenied));
            assert_eq!(update.trace_rows, None);
        }
        session.submit(Operation::Shutdown).unwrap();
        assert!(poll(&mut session).closed);
    }
}
