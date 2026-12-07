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
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo.rs");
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
    let value = json!({
        "schema_version": SCHEMA_VERSION,
        "id": "example.echo",
        "version": [1, 0, 0],
        "host_contract": CONTRACT_VERSION,
        "kind": "automation",
        "capabilities": {
            "discover_capture": false,
            "read_capture_health": false,
            "receive_capture": false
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
