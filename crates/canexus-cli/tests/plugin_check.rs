//! Process-level project plugin dependency diagnostics; fake binaries never execute.

use canexus_core::plugin_package::{
    inspect_package,
    trust::{Pin, Store},
    Sha256Digest, Target, MANIFEST_FILE,
};
use std::{
    ffi::OsStr,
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

fn manage(command: &str, arguments: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["plugins", command])
        .args(arguments)
        .output()
        .unwrap()
}

fn successful(output: Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn management_cli_keeps_installation_approval_and_update_separate() {
    let fixture = Fixture::new();
    let root = fixture.0.join("installed");
    let source = fixture.0.join("source");
    let store = fixture.0.join("trust.json");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&source).unwrap();
    let target = Target::current().unwrap();
    let target_name = match target {
        Target::LinuxX86_64 => "linux-x86_64",
        Target::LinuxAarch64 => "linux-aarch64",
        Target::WindowsX86_64 => "windows-x86_64",
        Target::WindowsAarch64 => "windows-aarch64",
    };
    let bytes = b"not executable";
    let digest = Sha256Digest::of(bytes);
    fs::write(source.join(target.filename()), bytes).unwrap();
    let manifest = format!(
        r#"{{"schema_version":2,"id":"example.panel","version":[1,0,0],"host_contract":2,"kind":"panel","capabilities":{{"discover_capture":true,"read_capture_health":false,"receive_capture":false}},"actions":[],"artifacts":[{{"target":"{target_name}","size":{},"sha256":"{digest}"}}]}}"#,
        bytes.len()
    );
    fs::write(source.join(MANIFEST_FILE), &manifest).unwrap();
    let old = inspect_package(&source)
        .unwrap()
        .manifest_digest()
        .to_string();
    let old_digest = OsStr::new(&old);
    let id = OsStr::new("example.panel");
    let old_version = OsStr::new("1.0.0");
    let installed = root.join("example.panel");

    let out = successful(manage("install", &[root.as_os_str(), source.as_os_str()]));
    assert!(out.contains("not approved or activated"));
    assert!(!store.exists());
    let out = successful(manage(
        "list",
        &[root.as_os_str(), OsStr::new("--verify-integrity")],
    ));
    assert!(out.contains("integrity-verified"));
    assert!(out.contains("unapproved"));
    assert!(out.contains("executable ABI not validated"));
    assert!(out.contains("discover_capture: true"));

    let wrong = Sha256Digest::of(b"wrong manifest").to_string();
    let out = manage(
        "approve",
        &[store.as_os_str(), installed.as_os_str(), OsStr::new(&wrong)],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(!store.exists());
    fs::write(installed.join(target.filename()), vec![0; bytes.len()]).unwrap();
    let out = manage(
        "approve",
        &[store.as_os_str(), installed.as_os_str(), old_digest],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(!store.exists());
    fs::write(installed.join(target.filename()), bytes).unwrap();
    let out = successful(manage(
        "approve",
        &[store.as_os_str(), installed.as_os_str(), old_digest],
    ));
    assert!(out.contains("no ABI validation, project grant or activation"));
    let out = successful(manage("trust-list", &[store.as_os_str()]));
    assert!(out.contains(&old));

    let next = manifest.replace("[1,0,0]", "[2,0,0]");
    fs::write(source.join(MANIFEST_FILE), next).unwrap();
    let new = inspect_package(&source)
        .unwrap()
        .manifest_digest()
        .to_string();
    let out = manage(
        "update",
        &[root.as_os_str(), source.as_os_str(), OsStr::new(&wrong)],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        inspect_package(&installed)
            .unwrap()
            .manifest_digest()
            .to_string(),
        old
    );
    successful(manage(
        "update",
        &[root.as_os_str(), source.as_os_str(), old_digest],
    ));
    let out = successful(manage(
        "list",
        &[
            root.as_os_str(),
            OsStr::new("--trust-store"),
            store.as_os_str(),
            OsStr::new("--verify-integrity"),
        ],
    ));
    assert!(out.contains("2.0.0"));
    assert!(out.contains("unapproved"));
    assert!(out.contains("integrity-verified"));
    assert!(!out.contains("approved-metadata"));

    // Revocation does not require the old binary to remain installed.
    successful(manage(
        "revoke",
        &[store.as_os_str(), id, old_version, old_digest],
    ));
    assert_eq!(Store::load(&store).unwrap(), Store::default());

    let out = manage(
        "uninstall",
        &[root.as_os_str(), id, OsStr::new("2.0.0"), old_digest],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(installed.exists());
    successful(manage(
        "uninstall",
        &[root.as_os_str(), id, OsStr::new("2.0.0"), OsStr::new(&new)],
    ));
    assert!(!installed.exists());
    assert!(source.join(MANIFEST_FILE).exists());
}

#[test]
fn management_cli_refuses_relative_paths_and_noncanonical_versions() {
    let fixture = Fixture::new();
    let out = manage("install", &[fixture.0.as_os_str(), OsStr::new("relative")]);
    assert_eq!(out.status.code(), Some(2));
    let digest = Sha256Digest::of(b"manifest").to_string();
    for version in ["1.0", "01.0.0", "1.0.0-alpha", "65536.0.0"] {
        let out = manage(
            "uninstall",
            &[
                fixture.0.as_os_str(),
                OsStr::new("example.panel"),
                OsStr::new(version),
                OsStr::new(&digest),
            ],
        );
        assert_eq!(out.status.code(), Some(2));
    }
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
}

#[test]
fn project_check_reports_transitive_dependencies_and_requires_their_own_pins() {
    let fixture = Fixture::new();
    let root = fixture.0.join("installed");
    let project = fixture.0.join("canexus.toml");
    let store_file = fixture.0.join("trust.json");
    fs::create_dir(&root).unwrap();
    let target = Target::current().unwrap();
    let name = match target {
        Target::LinuxX86_64 => "linux-x86_64",
        Target::LinuxAarch64 => "linux-aarch64",
        Target::WindowsX86_64 => "windows-x86_64",
        Target::WindowsAarch64 => "windows-aarch64",
    };
    let bytes = b"fixture";
    let digest = Sha256Digest::of(bytes);
    let write = |id: &str, dependencies: &str| {
        let path = root.join(id);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(target.filename()), bytes).unwrap();
        fs::write(
            path.join(MANIFEST_FILE),
            format!(
                r#"{{"schema_version":2,"id":"{id}","version":[1,0,0],"host_contract":2,"kind":"panel","capabilities":{{"discover_capture":false,"read_capture_health":false,"receive_capture":false}},"dependencies":{dependencies},"actions":[],"artifacts":[{{"target":"{name}","size":{},"sha256":"{digest}"}}]}}"#,
                bytes.len()
            ),
        )
        .unwrap();
        Pin::candidate(&inspect_package(&path).unwrap(), target).unwrap()
    };
    let parent = write(
        "example.parent",
        r#"[{"id":"example.child","minimum":[1,0,0]}]"#,
    );
    let child = write("example.child", "[]");
    let text = "schema_version = 1\n[project]\nname = 'ECU'\n[plugins.\"example.parent\"]\nminimum = [1,0,0]\n";
    fs::write(&project, text).unwrap();
    let mut store = Store::default();
    store.approve(parent).unwrap();
    fs::write(&store_file, store.encode().unwrap()).unwrap();

    let out = run(&project, &root, Some(&store_file));
    assert_eq!(out.status.code(), Some(1));
    let out = String::from_utf8_lossy(&out.stdout);
    assert!(out.contains("example.child transitive unapproved"));
    store.approve(child).unwrap();
    fs::write(&store_file, store.encode().unwrap()).unwrap();

    let out = run_with_options(&project, &root, Some(&store_file), &["--verify-integrity"]);
    assert_eq!(out.status.code(), Some(0));
    let out = String::from_utf8_lossy(&out.stdout);
    assert!(out.contains("example.child transitive approved-metadata"));
    assert!(out.contains("example.child integrity-verified"));
    assert!(out.find("example.child").unwrap() < out.find("example.parent").unwrap());

    write(
        "example.child",
        r#"[{"id":"example.parent","minimum":[1,0,0]}]"#,
    );
    let out = run(&project, &root, Some(&store_file));
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Cycle"));
    fs::remove_dir_all(root.join("example.child")).unwrap();
    let out = run(&project, &root, Some(&store_file));
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Missing"));
    assert_eq!(fs::read_to_string(&project).unwrap(), text);
}
