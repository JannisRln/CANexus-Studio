//! Non-executing package catalog and installation acceptance fixtures.

use canexus_core::{
    plugin_host::{Kind, Requirement, CONTRACT_VERSION},
    plugin_package::{
        self, Problem, ResolveError, Target, MANIFEST_FILE, MAX_ENTRIES, MAX_MANIFEST_BYTES,
    },
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(1);
const ID: &str = "example.inspector";
const VERSION: [u16; 3] = [1, 2, 3];

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "canexus-plugin-package-{}-{id}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("fixture: {error}"),
            }
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn manifest(id: &str) -> Value {
    json!({
        "schema_version": 2,
        "id": id,
        "version": VERSION,
        "host_contract": CONTRACT_VERSION,
        "kind": "panel",
        "capabilities": {
            "discover_capture": true,
            "read_capture_health": false,
            "receive_capture": false
        },
        "actions": [{
            "id": "inspect",
            "title": "Inspect",
            "max_request_bytes": 4,
            "max_reply_bytes": 8
        }],
        "artifacts": [
            {"target": "linux-x86_64", "size": 5, "sha256": plugin_package::Sha256Digest::of(b"probe").to_string()},
            {"target": "windows-x86_64", "size": 5, "sha256": plugin_package::Sha256Digest::of(b"probe").to_string()}
        ]
    })
}

fn write_manifest(path: &Path, value: &Value) {
    fs::write(path.join(MANIFEST_FILE), serde_json::to_vec(value).unwrap()).unwrap();
}

fn write_package(path: &Path, id: &str) {
    fs::create_dir_all(path).unwrap();
    write_manifest(path, &manifest(id));
    // Deliberately not executable: metadata discovery must never load it.
    for target in [Target::LinuxX86_64, Target::WindowsX86_64] {
        fs::write(path.join(target.filename()), b"probe").unwrap();
    }
}

fn requirement() -> Requirement<'static> {
    Requirement {
        id: ID,
        minimum: [1, 0, 0],
        maximum_exclusive: Some([2, 0, 0]),
    }
}

fn parse(value: &Value) -> Result<plugin_package::Manifest, Problem> {
    plugin_package::parse_manifest(&serde_json::to_vec(value).unwrap())
}

#[test]
fn strict_metadata_has_versioned_roles_capabilities_and_actions() {
    let original = manifest(ID);
    let parsed = parse(&original).unwrap();
    assert_eq!(parsed.id(), ID);
    assert_eq!(parsed.version(), VERSION);
    assert_eq!(parsed.host_contract(), CONTRACT_VERSION);
    assert_eq!(parsed.kind(), Kind::Panel);
    assert!(parsed.capabilities().discover_capture);
    assert!(!parsed.capabilities().read_capture_health);
    assert_eq!(parsed.actions()[0].id, "inspect");
    assert_eq!(parsed.artifacts().len(), 2);

    let mut value = original.clone();
    value["schema_version"] = json!(1);
    assert_eq!(parse(&value), Err(Problem::UnsupportedSchema(1)));
    let mut value = original.clone();
    value["extra"] = json!(true);
    assert_eq!(parse(&value), Err(Problem::MalformedManifest));
    let mut value = original.clone();
    value["capabilities"]["transmit"] = json!(true);
    assert_eq!(parse(&value), Err(Problem::MalformedManifest));
    let mut value = original.clone();
    value["artifacts"][0]["path"] = json!("../evil.so");
    assert_eq!(parse(&value), Err(Problem::MalformedManifest));
    let bytes = serde_json::to_string(&original).unwrap();
    let duplicate = format!("{{\"id\":\"other\",{}", &bytes[1..]);
    assert_eq!(
        plugin_package::parse_manifest(duplicate.as_bytes()),
        Err(Problem::MalformedManifest)
    );
    assert_eq!(
        plugin_package::parse_manifest(&vec![b' '; MAX_MANIFEST_BYTES + 1]),
        Err(Problem::ManifestTooLarge)
    );
}

#[test]
fn rejects_nonportable_ids_actions_and_artifacts() {
    for id in [
        "",
        ".",
        "..",
        "../other",
        "a/b",
        "a\\b",
        "C:drive",
        "CON",
        "con.txt",
        "com1",
        "a..b",
        "a.",
        "-bad",
        "with space",
        "Mixed",
    ] {
        assert_eq!(parse(&manifest(id)), Err(Problem::InvalidId), "{id}");
    }
    let original = manifest(ID);
    let mut value = original.clone();
    value["actions"] = json!([original["actions"][0], original["actions"][0]]);
    assert_eq!(parse(&value), Err(Problem::InvalidAction));
    let mut value = original.clone();
    value["actions"][0]["max_reply_bytes"] = json!(65537);
    assert_eq!(parse(&value), Err(Problem::InvalidAction));
    let mut value = original.clone();
    value["artifacts"][0]["size"] = json!(0);
    assert_eq!(parse(&value), Err(Problem::InvalidArtifact));
    let mut value = original.clone();
    value["artifacts"][1]["target"] = json!("linux-x86_64");
    assert_eq!(parse(&value), Err(Problem::InvalidArtifact));
    let mut value = original;
    value["artifacts"][1]["size"] = json!(plugin_package::MAX_ARTIFACT_BYTES + 1);
    assert_eq!(parse(&value), Err(Problem::InvalidArtifact));
}

#[test]
fn project_folders_are_optional_portable_and_unique() {
    let original = manifest(ID);
    assert!(parse(&original).unwrap().project_folders().is_empty());
    let mut value = original.clone();
    value["project_folders"] = json!(["flash", "seed-key_2"]);
    assert_eq!(
        parse(&value).unwrap().project_folders(),
        ["flash", "seed-key_2"]
    );
    let long = "a".repeat(65);
    for name in [
        "", ".", "..", "../up", "a/b", "a\\b", "C:", "/abs", ".git", "a.b", "Flash", "con", "com1",
        "1st", "a b", "-a", "a-", &long,
    ] {
        value["project_folders"] = json!([name]);
        assert_eq!(parse(&value), Err(Problem::InvalidProjectFolder), "{name}");
    }
    value["project_folders"] = json!(["flash", "flash"]);
    assert_eq!(parse(&value), Err(Problem::InvalidProjectFolder));
    let many: Vec<_> = (0..=plugin_package::MAX_PROJECT_FOLDERS)
        .map(|index| format!("folder{index}"))
        .collect();
    value["project_folders"] = json!(many);
    assert_eq!(parse(&value), Err(Problem::InvalidProjectFolder));
    value["project_folders"] = json!(many[1..]);
    assert!(parse(&value).is_ok());
}

#[test]
fn discovery_is_deterministic_and_reports_invalid_and_duplicate_packages() {
    let fixture = Fixture::new();
    let a = fixture.dir("a");
    let b = fixture.dir("b");
    write_package(&a.join(ID), ID);
    write_package(&a.join("aaa.other"), "aaa.other");
    write_package(&a.join("wrong.id"), "real.id");
    fs::create_dir(a.join("missing")).unwrap();
    fs::create_dir(a.join(".canexus-stage-123-456")).unwrap();

    let catalog = plugin_package::discover(&[a.clone(), b.clone()]).unwrap();
    assert_eq!(catalog.entries().len(), 4);
    let first = &catalog.entries()[0];
    assert_eq!(first.id.as_deref(), Some("aaa.other"));
    assert_eq!(catalog.entries()[3].result, Err(Problem::WrongDirectoryId));
    assert_eq!(
        catalog
            .resolve(requirement(), Target::WindowsX86_64)
            .unwrap()
            .manifest()
            .id(),
        ID
    );
    assert_eq!(
        catalog.resolve(requirement(), Target::LinuxAarch64),
        Err(ResolveError::UnsupportedTarget)
    );
    assert_eq!(
        catalog.resolve(
            Requirement {
                minimum: [2, 0, 0],
                maximum_exclusive: None,
                ..requirement()
            },
            Target::LinuxX86_64
        ),
        Err(ResolveError::VersionMismatch { installed: VERSION })
    );
    fs::create_dir(b.join(ID)).unwrap();
    let duplicate = plugin_package::discover(&[b.clone(), a.clone()]).unwrap();
    assert_eq!(
        duplicate.resolve(requirement(), Target::LinuxX86_64),
        Err(ResolveError::Duplicate)
    );
    assert_eq!(
        duplicate,
        plugin_package::discover(&[a.clone(), b]).unwrap()
    );
    assert_eq!(
        plugin_package::discover(&[a.clone(), a])
            .unwrap_err()
            .problem,
        Problem::DuplicateRoot
    );
}

#[test]
fn incompatible_contract_and_missing_or_wrong_size_artifacts_are_not_resolved() {
    let fixture = Fixture::new();
    let root = fixture.dir("root");
    let package = root.join(ID);
    write_package(&package, ID);
    let mut value = manifest(ID);
    value["host_contract"] = json!(99);
    write_manifest(&package, &value);
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        catalog.resolve(requirement(), Target::LinuxX86_64),
        Err(ResolveError::ContractMismatch {
            requested: 99,
            supported: CONTRACT_VERSION
        })
    );
    fs::write(package.join(Target::LinuxX86_64.filename()), b"x").unwrap();
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        catalog.resolve(requirement(), Target::LinuxX86_64),
        Err(ResolveError::InvalidPackage(Problem::SizeMismatch))
    );
    fs::remove_file(package.join(Target::LinuxX86_64.filename())).unwrap();
    let catalog = plugin_package::discover(&[root]).unwrap();
    assert_eq!(
        catalog.resolve(requirement(), Target::LinuxX86_64),
        Err(ResolveError::InvalidPackage(Problem::Io(
            std::io::ErrorKind::NotFound
        )))
    );
}

#[test]
fn installation_and_removal_are_explicit_non_overwriting_and_version_scoped() {
    let fixture = Fixture::new();
    let root = fixture.dir("installed");
    let source = fixture.0.join("download");
    write_package(&source, ID);
    let installed = plugin_package::install(&root, &source).unwrap();
    assert_eq!(installed.manifest().id(), ID);
    assert_eq!(
        fs::read(installed.directory().join(Target::LinuxX86_64.filename())).unwrap(),
        b"probe"
    );
    assert_eq!(
        plugin_package::install(&root, &source).unwrap_err().problem,
        Problem::AlreadyInstalled
    );
    assert_eq!(
        plugin_package::uninstall(&root, ID, [1, 0, 0]),
        Err(Problem::VersionChanged)
    );
    assert!(root.join(ID).is_dir());
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert!(catalog.resolve(requirement(), Target::LinuxX86_64).is_ok());
    assert_eq!(
        plugin_package::uninstall(&root, "../download", VERSION),
        Err(Problem::InvalidId)
    );
    let removal = plugin_package::uninstall(&root, ID, VERSION).unwrap();
    assert_eq!(removal.retained_stage, None);
    assert!(!root.join(ID).exists());
    assert!(source.join(MANIFEST_FILE).exists());
    assert_eq!(
        plugin_package::uninstall(&root, ID, VERSION),
        Err(Problem::NotInstalled)
    );
    assert!(plugin_package::discover(&[root])
        .unwrap()
        .entries()
        .is_empty());
}

#[test]
fn install_refuses_unexpected_files_and_never_steals_a_writer_lock() {
    let fixture = Fixture::new();
    let root = fixture.dir("root");
    let source = fixture.0.join("source");
    write_package(&source, ID);
    fs::write(source.join("unexpected.dll"), b"anything").unwrap();
    assert_eq!(
        plugin_package::install(&root, &source).unwrap_err().problem,
        Problem::UnexpectedEntry
    );
    assert!(!root.join(ID).exists());
    fs::remove_file(source.join("unexpected.dll")).unwrap();
    fs::write(root.join(".canexus-package-lock"), b"owner").unwrap();
    assert_eq!(
        plugin_package::install(&root, &source).unwrap_err().problem,
        Problem::Locked
    );
    assert_eq!(
        plugin_package::discover(std::slice::from_ref(&root))
            .unwrap_err()
            .problem,
        Problem::Locked
    );
    assert_eq!(
        fs::read(root.join(".canexus-package-lock")).unwrap(),
        b"owner"
    );
    assert!(!root.join(ID).exists());
}

#[test]
fn limits_and_invalid_roots_fail_without_a_partial_catalog() {
    let fixture = Fixture::new();
    let root = fixture.dir("root");
    for id in 0..=MAX_ENTRIES {
        fs::create_dir(root.join(format!("plugin-{id}"))).unwrap();
    }
    assert_eq!(
        plugin_package::discover(&[root]).unwrap_err().problem,
        Problem::EntryLimit
    );
    assert_eq!(
        plugin_package::discover(&[PathBuf::from("relative")])
            .unwrap_err()
            .problem,
        Problem::NotAbsolute
    );
    let root = fixture.dir("empty");
    let missing = fixture.0.join("missing");
    assert_eq!(
        plugin_package::discover(&[root, missing])
            .unwrap_err()
            .problem,
        Problem::Io(std::io::ErrorKind::NotFound)
    );
}

#[cfg(unix)]
#[test]
fn never_follows_package_or_artifact_symlinks() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let root = fixture.dir("root");
    let source = fixture.0.join("source");
    write_package(&source, ID);
    symlink(&source, root.join(ID)).unwrap();
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        catalog.resolve(requirement(), Target::LinuxX86_64),
        Err(ResolveError::InvalidPackage(Problem::Link))
    );
    assert_eq!(
        plugin_package::install(&root, &source).unwrap_err().problem,
        Problem::AlreadyInstalled
    );
    fs::remove_file(root.join(ID)).unwrap();
    let artifact = source.join(Target::LinuxX86_64.filename());
    let outside = fixture.0.join("outside");
    fs::write(&outside, b"probe").unwrap();
    fs::remove_file(&artifact).unwrap();
    symlink(&outside, &artifact).unwrap();
    assert_eq!(
        plugin_package::install(&root, &source).unwrap_err().problem,
        Problem::Link
    );
    assert!(!root.join(ID).exists());
    assert_eq!(fs::read(outside).unwrap(), b"probe");
}

#[cfg(windows)]
#[test]
fn rejects_windows_directory_junctions_without_touching_target() {
    use std::process::Command;

    let fixture = Fixture::new();
    let root = fixture.dir("root");
    let source = fixture.0.join("source");
    write_package(&source, ID);
    let link = root.join(ID);
    let output = Command::new("cmd.exe")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "junction fixture failed: {:?}",
        output
    );
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        catalog.resolve(requirement(), Target::WindowsX86_64),
        Err(ResolveError::InvalidPackage(Problem::Link))
    );
    assert_eq!(
        plugin_package::uninstall(&root, ID, VERSION),
        Err(Problem::Link)
    );
    assert_eq!(
        plugin_package::install(&root, &source).unwrap_err().problem,
        Problem::AlreadyInstalled
    );
    fs::remove_dir(&link).unwrap();
    assert!(source.join(MANIFEST_FILE).exists());
}

#[cfg(target_os = "linux")]
#[test]
fn rejects_fifo_manifests_before_reading_them() {
    use std::process::Command;

    let fixture = Fixture::new();
    let root = fixture.dir("root");
    let package = root.join(ID);
    fs::create_dir(&package).unwrap();
    let status = Command::new("mkfifo")
        .arg(package.join(MANIFEST_FILE))
        .status()
        .unwrap();
    assert!(status.success());
    let catalog = plugin_package::discover(&[root]).unwrap();
    assert_eq!(
        catalog.resolve(requirement(), Target::LinuxX86_64),
        Err(ResolveError::InvalidPackage(Problem::NotRegularFile))
    );
}

#[test]
fn target_names_are_explicit_and_portable() {
    for (name, target) in [
        ("linux-x86_64", Target::LinuxX86_64),
        ("linux-aarch64", Target::LinuxAarch64),
        ("windows-x86_64", Target::WindowsX86_64),
        ("windows-aarch64", Target::WindowsAarch64),
    ] {
        assert_eq!(
            serde_json::from_value::<Target>(json!(name)).unwrap(),
            target
        );
    }
    assert!(serde_json::from_value::<Target>(json!("linux-x86-64")).is_err());
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(Target::current(), Some(Target::LinuxX86_64));
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    assert_eq!(Target::current(), Some(Target::WindowsX86_64));
}

#[test]
fn sha256_uses_the_canonical_known_answer_and_rejects_bad_encodings() {
    use plugin_package::Sha256Digest;

    let known = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(Sha256Digest::of(b"abc").to_string(), known);
    assert_eq!(
        Sha256Digest::parse(known).unwrap(),
        Sha256Digest::of(b"abc")
    );
    for invalid in ["", "abc", &known.to_ascii_uppercase(), &"g".repeat(64)] {
        assert_eq!(Sha256Digest::parse(invalid), Err(Problem::InvalidDigest));
    }
    let mut value = manifest(ID);
    value["artifacts"][0]["sha256"] = json!("invalid");
    assert_eq!(parse(&value), Err(Problem::MalformedManifest));
    let mut value = manifest(ID);
    value["artifacts"][0]
        .as_object_mut()
        .unwrap()
        .remove("sha256");
    assert_eq!(parse(&value), Err(Problem::MalformedManifest));
}

#[test]
fn installation_rejects_same_length_tampering_and_cleans_stage() {
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let root = fixture.dir("root");
    write_package(&source, ID);
    fs::write(source.join(Target::LinuxX86_64.filename()), b"other").unwrap();
    let package = plugin_package::inspect_package(&source).unwrap();
    assert_eq!(
        plugin_package::verify_integrity(&package),
        Err(Problem::DigestMismatch(Target::LinuxX86_64))
    );
    let error = plugin_package::install(&root, &source).unwrap_err();
    assert_eq!(error.problem, Problem::DigestMismatch(Target::LinuxX86_64));
    assert_eq!(error.retained_stage, None);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    assert_eq!(
        fs::read(source.join(Target::LinuxX86_64.filename())).unwrap(),
        b"other"
    );
}

#[test]
fn owner_pins_bind_exact_manifest_version_target_and_artifact_bytes() {
    use plugin_package::trust::{Pin, Store, TrustError};

    let fixture = Fixture::new();
    let root = fixture.dir("root");
    let source = fixture.0.join("source");
    write_package(&source, ID);
    let package = plugin_package::install(&root, &source).unwrap();
    let mut store = Store::default();
    let linux = Pin::candidate(&package, Target::LinuxX86_64).unwrap();
    let windows = Pin::candidate(&package, Target::WindowsX86_64).unwrap();
    assert!(matches!(
        store.prepare(&package, requirement(), Target::LinuxX86_64),
        Err(TrustError::Unapproved)
    ));
    store.approve(linux.clone()).unwrap();
    assert!(!store.is_approved(&windows));
    assert!(matches!(
        store.prepare(&package, requirement(), Target::WindowsX86_64),
        Err(TrustError::Unapproved)
    ));
    let image = store
        .prepare(&package, requirement(), Target::LinuxX86_64)
        .unwrap();
    assert_eq!(image.bytes(), b"probe");
    assert_eq!(image.pin(), &linux);
    let path = package.directory().join(Target::LinuxX86_64.filename());
    fs::write(&path, b"other").unwrap();
    assert!(matches!(
        store.prepare(&package, requirement(), Target::LinuxX86_64),
        Err(TrustError::Package(Problem::DigestMismatch(
            Target::LinuxX86_64
        )))
    ));
    assert_eq!(image.bytes(), b"probe");
    fs::write(&path, b"probe").unwrap();
    // Even formatting-only changes invalidate a previously approved identity.
    let manifest_path = package.directory().join(MANIFEST_FILE);
    let mut original = fs::read(&manifest_path).unwrap();
    original.push(b' ');
    fs::write(&manifest_path, original).unwrap();
    assert!(matches!(
        store.prepare(&package, requirement(), Target::LinuxX86_64),
        Err(TrustError::Package(Problem::ManifestChanged))
    ));
    let changed = plugin_package::inspect_package(package.directory()).unwrap();
    assert!(matches!(
        store.prepare(&changed, requirement(), Target::LinuxX86_64),
        Err(TrustError::Unapproved)
    ));
    let changed_pin = Pin::candidate(&changed, Target::LinuxX86_64).unwrap();
    assert_eq!(
        store.approve(changed_pin.clone()),
        Err(TrustError::ConflictingApproval)
    );
    assert!(store.revoke(&linux));
    store.approve(changed_pin.clone()).unwrap();
    assert!(store
        .prepare(&changed, requirement(), Target::LinuxX86_64)
        .is_ok());
    assert!(store.revoke(&changed_pin));
    assert!(matches!(
        store.prepare(&changed, requirement(), Target::LinuxX86_64),
        Err(TrustError::Unapproved)
    ));
}

#[test]
fn trust_snapshot_is_bounded_strict_deterministic_and_deny_by_default() {
    use plugin_package::{
        trust::{Pin, Store, TrustError, MAX_APPROVALS, MAX_STORE_BYTES},
        Sha256Digest,
    };

    let make = |id: &str, version| {
        Pin::new(
            id,
            version,
            Target::LinuxX86_64,
            Sha256Digest::of(b"manifest"),
        )
        .unwrap()
    };
    let a = make("example.a", VERSION);
    let b = make("example.b", VERSION);
    let mut first = Store::default();
    first.approve(b.clone()).unwrap();
    first.approve(a.clone()).unwrap();
    first.approve(a.clone()).unwrap();
    let mut second = Store::default();
    second.approve(a).unwrap();
    second.approve(b).unwrap();
    let bytes = first.encode().unwrap();
    assert_eq!(bytes, second.encode().unwrap());
    assert_eq!(Store::decode(&bytes).unwrap(), first);
    assert_eq!(
        Store::decode(&vec![b' '; MAX_STORE_BYTES + 1]),
        Err(TrustError::Limit)
    );
    let mut value: Value = serde_json::from_slice(&bytes).unwrap();
    let first_pin = value["approvals"][0].clone();
    value["approvals"].as_array_mut().unwrap().push(first_pin);
    assert_eq!(
        Store::decode(&serde_json::to_vec(&value).unwrap()),
        Err(TrustError::DuplicateApproval)
    );
    let mut value: Value = serde_json::from_slice(&bytes).unwrap();
    value["approvals"][0]["id"] = json!("../bad");
    assert_eq!(
        Store::decode(&serde_json::to_vec(&value).unwrap()),
        Err(TrustError::InvalidPin)
    );
    let mut store = Store::default();
    for index in 0..MAX_APPROVALS {
        store
            .approve(make(&format!("example.p{index}"), VERSION))
            .unwrap();
    }
    assert_eq!(
        store.approve(make("example.overflow", VERSION)),
        Err(TrustError::Limit)
    );
    assert_eq!(Store::decode(&store.encode().unwrap()).unwrap(), store);
}

#[test]
fn update_verifies_all_artifacts_and_requires_exact_previous_identity() {
    let fixture = Fixture::new();
    let root = fixture.dir("root");
    let source = fixture.0.join("source");
    let replacement = fixture.0.join("replacement");
    write_package(&source, ID);
    write_package(&replacement, ID);
    let previous = plugin_package::install(&root, &source).unwrap();
    let digest = previous.manifest_digest();
    let mut next = manifest(ID);
    next["version"] = json!([1, 3, 0]);
    write_manifest(&replacement, &next);

    let wrong = plugin_package::Sha256Digest::of(b"not the previous manifest");
    assert_eq!(
        plugin_package::update(&root, &replacement, wrong)
            .unwrap_err()
            .problem,
        Problem::ManifestChanged
    );
    assert_eq!(
        plugin_package::update(&root, &source, digest)
            .unwrap_err()
            .problem,
        Problem::VersionChanged
    );
    // Corruption of the non-selected target must also prevent publication.
    fs::write(replacement.join(Target::WindowsX86_64.filename()), b"wrong").unwrap();
    let error = plugin_package::update(&root, &replacement, digest).unwrap_err();
    assert_eq!(
        error.problem,
        Problem::DigestMismatch(Target::WindowsX86_64)
    );
    assert_eq!(error.retained_stage, None);
    assert_eq!(
        plugin_package::inspect_package(&root.join(ID)).unwrap(),
        previous
    );
    fs::write(replacement.join(Target::WindowsX86_64.filename()), b"probe").unwrap();

    fs::write(root.join(".canexus-package-lock"), b"other writer").unwrap();
    assert_eq!(
        plugin_package::update(&root, &replacement, digest)
            .unwrap_err()
            .problem,
        Problem::Locked
    );
    fs::remove_file(root.join(".canexus-package-lock")).unwrap();

    let update = plugin_package::update(&root, &replacement, digest).unwrap();
    assert_eq!(update.package.manifest().version(), [1, 3, 0]);
    assert_eq!(update.retained_previous, None);
    assert_ne!(update.package.manifest_digest(), digest);
    assert_eq!(
        plugin_package::uninstall_exact(&root, ID, [1, 3, 0], digest),
        Err(Problem::ManifestChanged)
    );
    assert_eq!(
        plugin_package::uninstall_exact(&root, ID, [1, 3, 0], update.package.manifest_digest())
            .unwrap()
            .retained_stage,
        None
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    assert!(replacement.join(MANIFEST_FILE).exists());
}

#[test]
fn trust_edit_preserves_exact_baseline_and_rejects_external_changes() {
    use plugin_package::trust::{EditError, Pin, Store, TrustError};

    let fixture = Fixture::new();
    let path = fixture.0.join("trust.json");
    let pin = Pin::new(
        ID,
        VERSION,
        Target::LinuxX86_64,
        plugin_package::Sha256Digest::of(b"manifest"),
    )
    .unwrap();
    Store::edit(&path, |store| store.approve(pin.clone())).unwrap();
    assert!(Store::load(&path).unwrap().is_approved(&pin));

    let mut baseline = fs::read(&path).unwrap();
    baseline.push(b' ');
    fs::write(&path, &baseline).unwrap();
    Store::edit(&path, |store| store.approve(pin.clone())).unwrap();
    assert_eq!(fs::read(&path).unwrap(), baseline);

    let external = Store::default().encode().unwrap();
    let result = Store::edit(&path, |store| {
        assert!(store.revoke(&pin));
        fs::write(&path, &external).unwrap();
        Ok(())
    });
    assert_eq!(result, Err(EditError::Changed));
    assert_eq!(fs::read(&path).unwrap(), external);

    fs::write(&path, b"malformed").unwrap();
    assert_eq!(
        Store::edit(&path, |store| store.approve(pin.clone())),
        Err(EditError::Trust(TrustError::MalformedStore))
    );
    assert_eq!(fs::read(&path).unwrap(), b"malformed");

    let lock = fixture.0.join(".canexus-trust-lock");
    fs::write(&lock, b"other owner").unwrap();
    assert_eq!(
        Store::edit(&path, |store| store.approve(pin)),
        Err(EditError::Trust(TrustError::Package(Problem::Locked)))
    );
    assert_eq!(fs::read(&lock).unwrap(), b"other owner");
}

#[cfg(unix)]
#[test]
fn linked_ancestors_are_rejected_for_package_and_trust_operations() {
    use plugin_package::trust::{EditError, Store, TrustError};
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let real = fixture.dir("real");
    let root = real.join("installed");
    fs::create_dir(&root).unwrap();
    let source = real.join("source");
    write_package(&source, ID);
    let link = fixture.0.join("link");
    symlink(&real, &link).unwrap();

    assert_eq!(
        plugin_package::inspect_package(&link.join("source")),
        Err(Problem::Link)
    );
    assert_eq!(
        plugin_package::install(&link.join("installed"), &source)
            .unwrap_err()
            .problem,
        Problem::Link
    );
    assert_eq!(
        Store::edit(&link.join("trust.json"), |_| Ok(())),
        Err(EditError::Trust(TrustError::Package(Problem::Link)))
    );
    assert!(!real.join("trust.json").exists());
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

fn dependency_package(root: &Path, id: &str, dependencies: Value) {
    let path = root.join(id);
    write_package(&path, id);
    let mut value = manifest(id);
    value["dependencies"] = dependencies;
    write_manifest(&path, &value);
}

#[test]
fn dependency_plan_is_deterministic_and_checks_every_version_range() {
    use plugin_package::dependencies::PlanError;

    let fixture = Fixture::new();
    let root = fixture.dir("root");
    dependency_package(
        &root,
        "example.a",
        json!([
            {"id": "example.c", "minimum": [1, 0, 0]},
            {"id": "example.b", "minimum": [1, 0, 0]}
        ]),
    );
    dependency_package(
        &root,
        "example.b",
        json!([{"id": "example.d", "minimum": [1, 0, 0]}]),
    );
    dependency_package(
        &root,
        "example.c",
        json!([{"id": "example.d", "minimum": [1, 0, 0]}]),
    );
    write_package(&root.join("example.d"), "example.d");
    let requirement = |id| Requirement {
        id,
        minimum: [1, 0, 0],
        maximum_exclusive: None,
    };
    let roots = [requirement("example.c"), requirement("example.a")];
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    let order = |roots: &[Requirement<'_>]| {
        catalog
            .plan(roots, Target::LinuxX86_64)
            .unwrap()
            .iter()
            .map(|package| package.manifest().id())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        order(&roots),
        vec!["example.d", "example.b", "example.c", "example.a"]
    );
    assert_eq!(order(&[roots[1], roots[0]]), order(&roots));

    // The dependency already visited through B must still satisfy C.
    let mut changed = manifest("example.c");
    changed["dependencies"] = json!([{"id": "example.d", "minimum": [2, 0, 0]}]);
    write_manifest(&root.join("example.c"), &changed);
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        catalog.plan(&roots, Target::LinuxX86_64),
        Err(PlanError::Resolution {
            id: "example.d".into(),
            required_by: Some("example.c".into()),
            error: ResolveError::VersionMismatch { installed: VERSION },
        })
    );

    // A real cycle is diagnosed instead of a partial activation order.
    changed["dependencies"] = json!([{"id": "example.a", "minimum": [1, 0, 0]}]);
    write_manifest(&root.join("example.c"), &changed);
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        catalog.plan(&roots, Target::LinuxX86_64),
        Err(PlanError::Cycle(vec![
            "example.a".into(),
            "example.c".into(),
            "example.a".into(),
        ]))
    );

    fs::remove_dir_all(root.join("example.b")).unwrap();
    let catalog = plugin_package::discover(&[root]).unwrap();
    assert_eq!(
        catalog.plan(&roots, Target::LinuxX86_64),
        Err(PlanError::Resolution {
            id: "example.b".into(),
            required_by: Some("example.a".into()),
            error: ResolveError::Missing,
        })
    );
}

#[test]
fn dependency_metadata_rejects_bad_ranges_and_legacy_preparation_cannot_skip_edges() {
    use plugin_package::trust::{Pin, Store, TrustError};

    let mut invalid = manifest(ID);
    invalid["dependencies"] = json!([{"id": "../escape", "minimum": [1, 0, 0]}]);
    assert_eq!(parse(&invalid), Err(Problem::InvalidDependency));
    invalid["dependencies"] = json!([{
        "id": "example.other",
        "minimum": [2, 0, 0],
        "maximum_exclusive": [1, 0, 0]
    }]);
    assert_eq!(parse(&invalid), Err(Problem::InvalidDependency));
    invalid["dependencies"] = json!([
        {"id": "example.other", "minimum": [1, 0, 0]},
        {"id": "example.other", "minimum": [2, 0, 0]}
    ]);
    assert_eq!(parse(&invalid), Err(Problem::InvalidDependency));

    let fixture = Fixture::new();
    let root = fixture.dir("root");
    dependency_package(
        &root,
        ID,
        json!([{"id": "example.other", "minimum": [1, 0, 0]}]),
    );
    write_package(&root.join("example.other"), "example.other");
    let catalog = plugin_package::discover(&[root]).unwrap();
    let plan = catalog.plan(&[requirement()], Target::LinuxX86_64).unwrap();
    assert_eq!(plan.len(), 2);
    let package = plan[1];
    let mut store = Store::default();
    store
        .approve(Pin::candidate(package, Target::LinuxX86_64).unwrap())
        .unwrap();
    assert!(matches!(
        store.prepare(package, requirement(), Target::LinuxX86_64),
        Err(TrustError::UnresolvedDependencies)
    ));
}

#[test]
fn unified_catalog_refuses_native_shadowing_of_a_linked_factory() {
    use canexus_core::{
        plugin_host::catalog::{Catalog, Error, Provider},
        protocol_plugin::{builtin::Xcp, ProtocolPlugin},
    };

    let fixture = Fixture::new();
    let root = fixture.dir("installed");
    write_package(&root.join(ID), ID);
    let builtins = [Xcp::MANIFEST];
    let packages = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    let catalog = Catalog::new(&builtins, &packages);
    let native = catalog.resolve(requirement(), Target::LinuxX86_64).unwrap();
    assert!(matches!(native, Provider::Native(package) if package.manifest().id() == ID));
    let builtin = Requirement {
        id: Xcp::MANIFEST.id,
        minimum: Xcp::MANIFEST.version,
        maximum_exclusive: None,
    };
    assert_eq!(
        catalog.resolve(builtin, Target::LinuxX86_64),
        Ok(Provider::Builtin(Xcp::MANIFEST))
    );

    // Even an invalid directory with the built-in ID is a collision.
    fs::create_dir(root.join(Xcp::MANIFEST.id)).unwrap();
    let packages = plugin_package::discover(&[root]).unwrap();
    assert_eq!(
        Catalog::new(&builtins, &packages).resolve(builtin, Target::LinuxX86_64),
        Err(Error::Duplicate)
    );
}
