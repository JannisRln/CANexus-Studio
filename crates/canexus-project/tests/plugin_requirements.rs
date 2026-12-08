//! REQ-PLG-006: portable requirements, independent resolution and explicit preparation.

use std::{fs, path::Path};

use canexus_core::{
    plugin_host::CONTRACT_VERSION,
    plugin_package::{
        self,
        trust::{Store, TrustError},
        Catalog, Problem, ResolveError, Sha256Digest, Target, MANIFEST_FILE,
    },
};
use canexus_project::{
    load, parse_definition, DiagnosticCode, LoadError, PluginRequirement, PluginRequirementError,
    PluginRequirements, PluginState, PreparePluginError, MAX_PROJECT_PLUGINS,
};

const BASE: &str = "schema_version = 1\n\n[project]\nname = \"ECU\"\n";
const ID: &str = "example.echo";

fn package(root: &Path, id: &str, version: [u16; 3], contract: u16, target: Target) {
    let directory = root.join(id);
    fs::create_dir(&directory).unwrap();
    let target_name = match target {
        Target::LinuxX86_64 => "linux-x86_64",
        Target::LinuxAarch64 => "linux-aarch64",
        Target::WindowsX86_64 => "windows-x86_64",
        Target::WindowsAarch64 => "windows-aarch64",
    };
    let [major, minor, patch] = version;
    let digest = Sha256Digest::of(b"probe");
    let manifest = format!(
        r#"{{"schema_version":2,"id":"{id}","version":[{major},{minor},{patch}],
        "host_contract":{contract},"kind":"automation",
        "capabilities":{{"discover_capture":false,"read_capture_health":false,"receive_capture":false}},
        "actions":[],"artifacts":[{{"target":"{target_name}","size":5,"sha256":"{digest}"}}]}}"#
    );
    fs::write(directory.join(MANIFEST_FILE), manifest).unwrap();
    // Intentionally not executable: project resolution must not load it.
    fs::write(directory.join(target.filename()), b"probe").unwrap();
}

#[test]
fn old_projects_unchanged_and_portable_dependencies_roundtrip_in_sorted_order() {
    let (old, diagnostics) = parse_definition(BASE).unwrap();
    assert!(old.plugins.is_empty());
    assert!(diagnostics.is_empty());
    assert_eq!(old.to_toml_string(), BASE);
    let source = format!(
        "{BASE}\n[plugins.\"z.example\"]\nminimum = [0, 1, 0]\n\n[plugins.\"example.echo\"]\nminimum = [1, 2, 0]\nmaximum_exclusive = [2, 0, 0]\n"
    );
    let (definition, diagnostics) = parse_definition(&source).unwrap();
    assert!(diagnostics.is_empty());
    assert_eq!(
        definition
            .plugins
            .iter()
            .map(PluginRequirement::id)
            .collect::<Vec<_>>(),
        [ID, "z.example"]
    );
    let canonical = definition.to_toml_string();
    assert!(canonical.find(ID).unwrap() < canonical.find("z.example").unwrap());
    let (again, diagnostics) = parse_definition(&canonical).unwrap();
    assert!(diagnostics.is_empty());
    assert_eq!(again, definition);
    assert_eq!(again.to_toml_string(), canonical);
}

#[test]
fn malformed_requirements_do_not_smuggle_paths_permissions_or_approvals() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("canexus.toml");
    let text = format!(
        "{BASE}\n[plugins.good]\nminimum=[1,0,0]\n\
         [plugins.\"../bad\"]\nminimum=[1,0,0]\n\
         [plugins.range]\nminimum=[2,0,0]\nmaximum_exclusive=[1,0,0]\n\
         [plugins.negative]\nminimum=[-1,0,0]\n\
         [plugins.huge]\nminimum=[65536,0,0]\n\
         [plugins.badmax]\nminimum=[1,0,0]\nmaximum_exclusive=\"latest\"\n\
         [plugins.evil]\nminimum=[1,0,0]\npath='/tmp/evil.so'\ntrusted=true\ntransmit=true\nauto_start=true\n"
    );
    fs::write(&project, &text).unwrap();
    let loaded = load(&project).unwrap();
    assert_eq!(loaded.definition.plugins.len(), 1);
    assert!(loaded.definition.plugins.get("good").is_some());
    assert!(!loaded.can_save_without_dropping_data());
    assert!(!loaded.is_clean_of_errors());
    assert!(loaded
        .diagnostics
        .iter()
        .all(|d| d.code == DiagnosticCode::InvalidValue));
    assert_eq!(loaded.diagnostics.len(), 9);
    assert_eq!(fs::read_to_string(&project).unwrap(), text);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn collection_and_parser_enforce_limits_and_duplicate_identity() {
    let mut requirements = PluginRequirements::default();
    for index in 0..MAX_PROJECT_PLUGINS {
        requirements
            .insert(PluginRequirement::new(&format!("example.p{index}"), [1, 0, 0], None).unwrap())
            .unwrap();
    }
    assert_eq!(
        requirements.insert(PluginRequirement::new("example.p0", [2, 0, 0], None).unwrap()),
        Err(PluginRequirementError::Duplicate)
    );
    assert_eq!(
        requirements.insert(PluginRequirement::new("extra", [1, 0, 0], None).unwrap()),
        Err(PluginRequirementError::Limit)
    );
    requirements.remove("example.p0").unwrap();
    requirements
        .insert(PluginRequirement::new("extra", [1, 0, 0], None).unwrap())
        .unwrap();
    assert_eq!(
        PluginRequirement::new("con", [1, 0, 0], None),
        Err(PluginRequirementError::InvalidId)
    );
    assert_eq!(
        PluginRequirement::new("example", [1, 0, 0], Some([1, 0, 0])),
        Err(PluginRequirementError::InvalidRange)
    );
    let mut text = BASE.to_owned();
    for index in 0..=MAX_PROJECT_PLUGINS {
        text.push_str(&format!("\n[plugins.p{index}]\nminimum=[1,0,0]\n"));
    }
    assert!(
        matches!(parse_definition(&text), Err(LoadError::Schema { key_path, .. }) if key_path == "plugins")
    );
    let duplicate =
        format!("{BASE}\n[plugins.same]\nminimum=[1,0,0]\n[plugins.same]\nminimum=[2,0,0]\n");
    assert!(matches!(
        parse_definition(&duplicate),
        Err(LoadError::Parse { .. })
    ));
}

#[test]
fn two_checkouts_resolve_independently_against_explicit_local_catalog_and_store() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("local-packages");
    let a = base.path().join("checkout-a");
    let b = base.path().join("checkout-b");
    for path in [&root, &a, &b] {
        fs::create_dir(path).unwrap();
    }
    let text_a = format!("{BASE}\n[plugins.\"{ID}\"]\nminimum=[1,0,0]\nmaximum_exclusive=[2,0,0]\n[plugins.missing]\nminimum=[1,0,0]\n");
    let text_b = format!("{BASE}\n[plugins.\"{ID}\"]\nminimum=[2,0,0]\n");
    fs::write(a.join("canexus.toml"), &text_a).unwrap();
    fs::write(b.join("canexus.toml"), &text_b).unwrap();
    let target = Target::LinuxX86_64;
    package(&root, ID, [1, 2, 0], CONTRACT_VERSION, target);
    let a = load(&a.join("canexus.toml")).unwrap();
    let b = load(&b.join("canexus.toml")).unwrap();
    let catalog = plugin_package::discover(&[root]).unwrap();
    let mut trust = Store::default();
    let rows = a.definition.plugins.resolve(&catalog, target, &trust);
    let PluginState::Available {
        pin,
        approved: false,
    } = &rows[0].state
    else {
        panic!("expected unapproved package");
    };
    assert_eq!(
        rows[1].state,
        PluginState::Unavailable(TrustError::Resolve(ResolveError::Missing))
    );
    assert_eq!(
        b.definition.plugins.resolve(&catalog, target, &trust)[0].state,
        PluginState::Unavailable(TrustError::Resolve(ResolveError::VersionMismatch {
            installed: [1, 2, 0]
        }))
    );
    assert!(matches!(
        a.definition.plugins.prepare(ID, &catalog, target, &trust),
        Err(PreparePluginError::Trust(TrustError::Unapproved))
    ));
    trust.approve(pin.clone()).unwrap();
    assert!(matches!(
        a.definition.plugins.resolve(&catalog, target, &trust)[0].state,
        PluginState::Available { approved: true, .. }
    ));
    let image = a
        .definition
        .plugins
        .prepare(ID, &catalog, target, &trust)
        .unwrap();
    assert_eq!(image.bytes(), b"probe");
    assert_eq!(image.pin(), pin);
    assert!(matches!(
        b.definition.plugins.prepare(ID, &catalog, target, &trust),
        Err(PreparePluginError::Trust(TrustError::Resolve(
            ResolveError::VersionMismatch { .. }
        )))
    ));
    assert!(matches!(
        a.definition
            .plugins
            .prepare("undeclared", &catalog, target, &trust),
        Err(PreparePluginError::NotDeclared)
    ));
    assert_eq!(
        fs::read_to_string(a.instance.project_file()).unwrap(),
        text_a
    );
    assert_eq!(
        fs::read_to_string(b.instance.project_file()).unwrap(),
        text_b
    );
    assert_eq!(
        fs::read_dir(a.instance.project_file().parent().unwrap())
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        fs::read_dir(b.instance.project_file().parent().unwrap())
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn incompatible_duplicate_and_tampered_packages_fail_closed() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("root");
    let second = base.path().join("second");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&second).unwrap();
    let target = Target::LinuxX86_64;
    package(&root, ID, [1, 0, 0], CONTRACT_VERSION, target);
    package(
        &root,
        "wrong.contract",
        [1, 0, 0],
        CONTRACT_VERSION + 1,
        target,
    );
    package(&second, ID, [1, 0, 0], CONTRACT_VERSION, target);
    let mut requirements = PluginRequirements::default();
    for id in [ID, "wrong.contract"] {
        requirements
            .insert(PluginRequirement::new(id, [1, 0, 0], None).unwrap())
            .unwrap();
    }
    let mut trust = Store::default();
    let duplicate = plugin_package::discover(&[root.clone(), second]).unwrap();
    assert_eq!(
        requirements.resolve(&duplicate, target, &trust)[0].state,
        PluginState::Unavailable(TrustError::Resolve(ResolveError::Duplicate))
    );
    let catalog = plugin_package::discover(std::slice::from_ref(&root)).unwrap();
    assert!(matches!(
        requirements.resolve(&catalog, target, &trust)[1].state,
        PluginState::Unavailable(TrustError::Resolve(ResolveError::ContractMismatch { .. }))
    ));
    assert!(matches!(
        requirements.resolve(&catalog, Target::WindowsX86_64, &trust)[0].state,
        PluginState::Unavailable(TrustError::Resolve(ResolveError::UnsupportedTarget))
    ));
    let rows = requirements.resolve(&catalog, target, &trust);
    let PluginState::Available { pin, .. } = &rows[0].state else {
        panic!("expected candidate");
    };
    trust.approve(pin.clone()).unwrap();
    fs::write(root.join(ID).join(target.filename()), b"wrong").unwrap();
    assert!(matches!(
        requirements.prepare(ID, &catalog, target, &trust),
        Err(PreparePluginError::Trust(TrustError::Package(
            Problem::DigestMismatch(_)
        )))
    ));
    assert!(trust.revoke(pin));
    assert!(matches!(
        requirements.prepare(ID, &catalog, target, &trust),
        Err(PreparePluginError::Trust(TrustError::Unapproved))
    ));
    assert_eq!(
        requirements.resolve(&Catalog::default(), target, &trust)[0].state,
        PluginState::Unavailable(TrustError::Resolve(ResolveError::Missing))
    );
}
