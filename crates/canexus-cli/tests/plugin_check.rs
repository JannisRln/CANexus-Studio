//! Process-level project plugin dependency diagnostics; fake binaries never execute.

use canexus_core::plugin_package::{
    inspect_package,
    trust::{Pin, Store},
    Sha256Digest, Target, MANIFEST_FILE,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "canexus-cli-plugins-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(project: &Path, root: &Path, store: Option<&Path>) -> Output {
    run_with_options(project, root, store, &[])
}

fn run_with_options(project: &Path, root: &Path, store: Option<&Path>, options: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_canexus-cli"));
    command
        .args(["plugins", "check"])
        .arg(project)
        .arg("--root")
        .arg(root);
    if let Some(store) = store {
        command.arg("--trust-store").arg(store);
    }
    command.args(options).output().unwrap()
}

#[test]
fn inspect_missing_unapproved_and_approved_metadata_without_execution() {
    let fixture = Fixture::new();
    let checkout = fixture.0.join("ecu");
    let root = fixture.0.join("installed");
    fs::create_dir(&checkout).unwrap();
    fs::create_dir(&root).unwrap();
    let project = checkout.join("canexus.toml");
    let text = "schema_version = 1\n[project]\nname = 'ECU'\n[plugins.\"example.panel\"]\nminimum = [1,0,0]\nmaximum_exclusive = [2,0,0]\n";
    fs::write(&project, text).unwrap();
    let out = run(&project, &root, None);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Missing"));
    let target = Target::current().unwrap();
    let name = match target {
        Target::LinuxX86_64 => "linux-x86_64",
        Target::LinuxAarch64 => "linux-aarch64",
        Target::WindowsX86_64 => "windows-x86_64",
        Target::WindowsAarch64 => "windows-aarch64",
    };
    let package = root.join("example.panel");
    fs::create_dir(&package).unwrap();
    let bytes = b"not a library";
    let digest = Sha256Digest::of(bytes);
    fs::write(package.join(target.filename()), bytes).unwrap();
    fs::write(package.join(MANIFEST_FILE), format!(
        r#"{{"schema_version":2,"id":"example.panel","version":[1,0,0],"host_contract":2,"kind":"panel","capabilities":{{"discover_capture":false,"read_capture_health":false,"receive_capture":false}},"actions":[],"artifacts":[{{"target":"{name}","size":{},"sha256":"{digest}"}}]}}"#, bytes.len()
    )).unwrap();
    let out = run(&project, &root, None);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("unapproved"));
    let pin = Pin::candidate(&inspect_package(&package).unwrap(), target).unwrap();
    let mut store = Store::default();
    store.approve(pin).unwrap();
    let store_file = fixture.0.join("trust.json");
    fs::write(&store_file, store.encode().unwrap()).unwrap();
    let out = run(&project, &root, Some(&store_file));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("approved-metadata"));
    let verified = run_with_options(&project, &root, Some(&store_file), &["--verify-integrity"]);
    assert_eq!(verified.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&verified.stdout).contains("integrity-verified"));

    let unapproved = run_with_options(&project, &root, None, &["--verify-integrity"]);
    assert_eq!(unapproved.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unapproved.stdout).contains("integrity-verified"));

    let inspect = || {
        Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
            .args(["plugins", "inspect"])
            .arg(&package)
            .output()
            .unwrap()
    };
    let out = inspect();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("no approval or ABI validation"));

    // Preserve size and manifest identity while changing the executable bytes.
    fs::write(package.join(target.filename()), vec![0; bytes.len()]).unwrap();
    assert_eq!(
        run(&project, &root, Some(&store_file)).status.code(),
        Some(0)
    );
    let out = run_with_options(&project, &root, Some(&store_file), &["--verify-integrity"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("DigestMismatch"));
    let out = inspect();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("DigestMismatch"));

    let out = run_with_options(
        &project,
        &root,
        Some(&store_file),
        &["--verify-integrity", "--verify-integrity"],
    );
    assert_eq!(out.status.code(), Some(2));

    fs::write(&store_file, b"invalid").unwrap();
    assert_eq!(
        run(&project, &root, Some(&store_file)).status.code(),
        Some(2)
    );
    assert_eq!(fs::read_to_string(&project).unwrap(), text);
    assert_eq!(fs::read_dir(checkout).unwrap().count(), 1);
}

#[test]
fn inspect_requires_an_absolute_package_path() {
    let out = Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["plugins", "inspect", "relative"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
