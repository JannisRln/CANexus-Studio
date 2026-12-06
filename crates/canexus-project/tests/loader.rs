//! DEV-029 loader tests; each names the requirement or scenario it covers.

use std::fs;
use std::path::{Path, PathBuf};

use canexus_project::{
    load, DiagnosticCode, LoadError, LoadedProject, ProjectDefinition, ResourceKind,
    ResourceStatus, Severity, MAX_PROJECT_FILE_BYTES,
};

const ECU: &str = r#"schema_version = 1

[project]
name = "Engine ECU"

[resources]
dbc = ["config/network.dbc"]
a2l = ["${workspaceFolder}/calibration/ecu.a2l"]
diagnostics = ["diagnostics/uds.yaml"]
scripts = ["tests/diagnostics.py"]

[channels.CAN1]
type = "can"
bitrate = 500000

[channels.FD1]
type = "canfd"
bitrate = 500000
data_bitrate = 2000000
"#;

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn ecu(root: &Path, dbc: &str) -> PathBuf {
    write(root, "canexus.toml", ECU);
    write(root, "config/network.dbc", dbc);
    write(root, "calibration/ecu.a2l", "a2l");
    write(root, "diagnostics/uds.yaml", "uds");
    write(root, "tests/diagnostics.py", "py");
    root.join("canexus.toml")
}

fn project_with(body: &str) -> (tempfile::TempDir, Result<LoadedProject, LoadError>) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "canexus.toml", body);
    let result = load(&dir.path().join("canexus.toml"));
    (dir, result)
}

fn codes(project: &LoadedProject) -> Vec<(String, DiagnosticCode)> {
    project
        .diagnostics
        .iter()
        .map(|d| (d.key_path.clone(), d.code.clone()))
        .collect()
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn loads_the_adr_example_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let file = ecu(dir.path(), "dbc-a");
    let project = load(&file).unwrap();
    assert!(project.diagnostics.is_empty(), "{:?}", project.diagnostics);
    assert_eq!(project.definition.name, "Engine ECU");
    assert_eq!(project.definition.channels.len(), 2);
    assert_eq!(project.resources.len(), 4);
    assert!(project
        .resources
        .iter()
        .all(|r| r.status == ResourceStatus::Present && r.path.starts_with(dir.path())));
    assert_eq!(project.instance.project_file(), file);
}

#[test]
fn copy_to_b_resolves_only_within_b() {
    // REQ-PATH-001/003, acceptance scenario 1.
    let base = tempfile::tempdir().unwrap();
    let (a, b) = (base.path().join("ECU-A"), base.path().join("ECU-B"));
    ecu(&a, "dbc-a");
    fs::create_dir_all(&b).unwrap();
    copy_dir(&a, &b);
    write(&b, "config/network.dbc", "dbc-b");
    let loaded_b = load(&b.join("canexus.toml")).unwrap();
    let dbc = loaded_b
        .resources
        .iter()
        .find(|r| r.kind == ResourceKind::Dbc)
        .unwrap();
    assert_eq!(dbc.path, b.join("config").join("network.dbc"));
    assert_eq!(fs::read_to_string(&dbc.path).unwrap(), "dbc-b");
}

#[test]
fn simultaneously_open_projects_are_independent() {
    // REQ-PATH-003, acceptance scenario 2.
    let base = tempfile::tempdir().unwrap();
    let (a, b) = (base.path().join("A"), base.path().join("B"));
    let fa = ecu(&a, "x");
    let fb = ecu(&b, "x");
    fs::remove_file(b.join("calibration/ecu.a2l")).unwrap();
    let pa = load(&fa).unwrap();
    let pb = load(&fb).unwrap();
    assert!(pa.diagnostics.is_empty());
    assert_eq!(pb.diagnostics.len(), 1);
    assert!(pa.resources.iter().all(|r| r.path.starts_with(&a)));
    assert!(pb.resources.iter().all(|r| r.path.starts_with(&b)));
    assert_ne!(pa.instance, pb.instance);
}

#[test]
fn relocation_keeps_the_definition_and_rebases_paths() {
    let base = tempfile::tempdir().unwrap();
    let first = base.path().join("one");
    let second = base.path().join("deeper").join("two");
    ecu(&first, "x");
    fs::create_dir_all(&second).unwrap();
    copy_dir(&first, &second);
    fs::remove_dir_all(&first).unwrap();
    let moved = load(&second.join("canexus.toml")).unwrap();
    assert!(moved.diagnostics.is_empty());
    assert!(moved.resources.iter().all(|r| r.path.starts_with(&second)));
    assert_eq!(moved.definition.to_toml_string(), ECU);
}

#[test]
fn missing_resource_is_a_diagnostic_and_others_stay_usable() {
    // REQ-PATH-012, acceptance scenario 6.
    let dir = tempfile::tempdir().unwrap();
    let file = ecu(dir.path(), "x");
    fs::remove_file(dir.path().join("config/network.dbc")).unwrap();
    let project = load(&file).unwrap();
    assert_eq!(
        codes(&project),
        vec![("resources.dbc[0]".into(), DiagnosticCode::MissingResource)]
    );
    assert_eq!(project.diagnostics[0].severity, Severity::Error);
    assert_eq!(project.resources.len(), 4);
    let present = project
        .resources
        .iter()
        .filter(|r| r.status == ResourceStatus::Present)
        .count();
    assert_eq!(present, 3);
}

#[test]
fn directory_in_place_of_file_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let file = ecu(dir.path(), "x");
    fs::remove_file(dir.path().join("tests/diagnostics.py")).unwrap();
    fs::create_dir(dir.path().join("tests/diagnostics.py")).unwrap();
    let project = load(&file).unwrap();
    assert_eq!(
        codes(&project),
        vec![("resources.scripts[0]".into(), DiagnosticCode::NotAFile)]
    );
}

#[test]
fn traversal_escape_fails_only_that_resource() {
    // REQ-PATH-007 (lexical), REQ-PATH-012, acceptance scenario 8.
    let (_dir, result) = project_with(
        "schema_version = 1\n[project]\nname = \"p\"\n[resources]\n\
         dbc = [\"../../other/file.dbc\", \"ok.dbc\", \"${workspaceFolder}/../x.dbc\"]\n",
    );
    let project = result.unwrap();
    assert_eq!(
        codes(&project),
        vec![
            ("resources.dbc[0]".into(), DiagnosticCode::EscapesProject),
            ("resources.dbc[1]".into(), DiagnosticCode::MissingResource),
            ("resources.dbc[2]".into(), DiagnosticCode::EscapesProject),
        ]
    );
    assert_eq!(project.resources.len(), 1);
}

#[test]
fn unknown_and_misplaced_variables_name_the_variable_and_field() {
    // REQ-PATH-006, acceptance scenario 7.
    let (_dir, result) = project_with(
        "schema_version = 1\n[project]\nname = \"p\"\n[resources]\n\
         dbc = [\"${env:HOME}/a.dbc\", \"${userHome}/a.dbc\", \"x/${workspaceFolder}/a.dbc\", \"${oops\"]\n\
         eds = [\"${workspaceFolder}a.eds\"]\n",
    );
    let project = result.unwrap();
    let found = codes(&project);
    assert_eq!(
        found[0],
        (
            "resources.dbc[0]".into(),
            DiagnosticCode::UnknownVariable {
                name: "env:HOME".into()
            }
        )
    );
    assert_eq!(
        found[1].1,
        DiagnosticCode::UnknownVariable {
            name: "userHome".into()
        }
    );
    assert_eq!(found[2].1, DiagnosticCode::MalformedExpression);
    assert_eq!(found[3].1, DiagnosticCode::MalformedExpression);
    assert_eq!(found[4].0, "resources.eds[0]");
    assert!(project.diagnostics[0].message.contains("env:HOME"));
    assert!(project.resources.is_empty());
}

#[test]
fn rooted_drive_and_backslash_paths_are_invalid_on_every_host() {
    // REQ-PATH-011: identical diagnostics on Windows and Linux.
    let (_dir, result) = project_with(
        "schema_version = 1\n[project]\nname = \"p\"\n[resources]\n\
         dbc = ['data\\engine.dbc', 'C:/engine.dbc', '/etc/engine.dbc', '\\\\server\\share\\a.dbc', 'nul.dbc']\n",
    );
    let project = result.unwrap();
    assert_eq!(project.diagnostics.len(), 5);
    assert!(project
        .diagnostics
        .iter()
        .all(|d| d.code == DiagnosticCode::InvalidPath));
}

#[test]
fn unknown_keys_are_warnings_with_key_paths() {
    let (_dir, result) = project_with(
        "schema_version = 1\nextra = 1\n[project]\nname = \"p\"\ncolor = \"red\"\n\
         [resources]\nmatlab = []\n[channels.CAN1]\ntype = \"can\"\nbitrate = 500000\nfoo = 1\n",
    );
    let project = result.unwrap();
    let mut paths: Vec<_> = project
        .diagnostics
        .iter()
        .map(|d| {
            assert_eq!(d.severity, Severity::Warning);
            assert_eq!(d.code, DiagnosticCode::UnknownKey);
            d.key_path.as_str()
        })
        .collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            "channels.CAN1.foo",
            "extra",
            "project.color",
            "resources.matlab"
        ]
    );
    assert!(project.is_clean_of_errors());
}

#[test]
fn newer_schema_is_refused() {
    let (_dir, result) = project_with("schema_version = 2\n[project]\nname = \"p\"\n");
    assert_eq!(
        result.unwrap_err(),
        LoadError::NewerSchema {
            found: 2,
            supported: 1
        }
    );
}

#[test]
fn structural_errors_are_hard_failures() {
    for (text, key) in [
        ("[project]\nname = \"p\"\n", "schema_version"),
        ("schema_version = \"1\"\n", "schema_version"),
        ("schema_version = 0\n[project]\nname = \"p\"\n", "schema_version"),
        ("schema_version = 1\n", "project"),
        ("schema_version = 1\n[project]\n", "project.name"),
        ("schema_version = 1\n[project]\nname = \"p\"\nresources = 3\n[resources]\ndbc = \"a\"\n", "resources.dbc"),
        ("schema_version = 1\n[project]\nname = \"p\"\n[resources]\ndbc = [1]\n", "resources.dbc[0]"),
    ] {
        let (_dir, result) = project_with(text);
        match result {
            Err(LoadError::Schema { key_path, .. }) => assert_eq!(key_path, key, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
    }
}

#[test]
fn oversize_file_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("canexus.toml");
    let mut text = String::from("schema_version = 1\n# ");
    text.push_str(&"x".repeat(usize::try_from(MAX_PROJECT_FILE_BYTES).unwrap()));
    fs::write(&file, text).unwrap();
    assert!(matches!(load(&file), Err(LoadError::TooLarge { .. })));
}

#[test]
fn non_utf8_and_missing_files_fail() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("canexus.toml");
    assert!(matches!(load(&file), Err(LoadError::Io { .. })));
    fs::write(&file, [0x73, 0xff, 0xfe]).unwrap();
    assert_eq!(load(&file), Err(LoadError::NotUtf8));
}

#[test]
fn relative_project_location_is_rejected_not_completed_from_cwd() {
    // REQ-PATH-001.
    assert!(matches!(
        load(Path::new("canexus.toml")),
        Err(LoadError::InvalidLocation(_))
    ));
}

#[test]
fn malformed_toml_reports_line_and_column() {
    let (_dir, result) = project_with("schema_version = 1\n[project]\nname = = \"p\"\n");
    match result {
        Err(LoadError::Parse { line, column, .. }) => {
            assert_eq!(line, 3);
            assert!(column >= 8, "column {column}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn bom_is_tolerated() {
    let (_dir, result) = project_with("\u{feff}schema_version = 1\n[project]\nname = \"p\"\n");
    assert!(result.unwrap().diagnostics.is_empty());
}

#[test]
fn channels_are_validated_individually() {
    let (_dir, result) = project_with(
        "schema_version = 1\n[project]\nname = \"p\"\n\
         [channels.GOOD]\ntype = \"can\"\nbitrate = 125000\n\
         [channels.ETH]\ntype = \"ethernet\"\nbitrate = 100\n\
         [channels.FAST]\ntype = \"can\"\nbitrate = 5000000\n\
         [channels.SLOW]\ntype = \"can\"\nbitrate = 1\n\
         [channels.FDX]\ntype = \"can\"\nbitrate = 500000\ndata_bitrate = 2000000\n\
         [channels.FDLOW]\ntype = \"canfd\"\nbitrate = 500000\ndata_bitrate = 250000\n\
         [channels.NOBR]\ntype = \"can\"\n\
         [channels.STR]\ntype = \"can\"\nbitrate = \"fast\"\n\
         [channels.\"bad name\"]\ntype = \"can\"\nbitrate = 500000\n",
    );
    let project = result.unwrap();
    assert_eq!(project.definition.channels.len(), 1);
    assert!(project.definition.channels.contains_key("GOOD"));
    let by_path = |p: &str| {
        project
            .diagnostics
            .iter()
            .find(|d| d.key_path == p)
            .unwrap_or_else(|| panic!("missing {p}: {:?}", project.diagnostics))
            .code
            .clone()
    };
    assert_eq!(
        by_path("channels.ETH.type"),
        DiagnosticCode::UnsupportedChannelType
    );
    assert_eq!(
        by_path("channels.FAST.bitrate"),
        DiagnosticCode::InvalidBitrate
    );
    assert_eq!(
        by_path("channels.SLOW.bitrate"),
        DiagnosticCode::InvalidBitrate
    );
    assert_eq!(
        by_path("channels.FDX.data_bitrate"),
        DiagnosticCode::InvalidBitrate
    );
    assert_eq!(
        by_path("channels.FDLOW.data_bitrate"),
        DiagnosticCode::InvalidBitrate
    );
    assert_eq!(
        by_path("channels.NOBR.bitrate"),
        DiagnosticCode::InvalidValue
    );
    assert_eq!(
        by_path("channels.STR.bitrate"),
        DiagnosticCode::InvalidValue
    );
    assert_eq!(by_path("channels.bad name"), DiagnosticCode::InvalidValue);
}

#[test]
fn serialization_is_deterministic_portable_and_round_trips_byte_identically() {
    // REQ-PATH-005/010.
    let dir = tempfile::tempdir().unwrap();
    let file = ecu(dir.path(), "x");
    let first = load(&file).unwrap().definition.to_toml_string();
    assert_eq!(first, ECU);
    assert!(!first.contains(dir.path().to_str().unwrap()));
    write(dir.path(), "canexus.toml", &first);
    let second = load(&file).unwrap().definition.to_toml_string();
    assert_eq!(first, second);
}

#[test]
fn serializer_escapes_and_empty_definition_round_trip() {
    let (definition, _) = canexus_project::parse_definition(
        "schema_version = 1\n[project]\nname = \"q\\\"uote\\\\ \\t\\u0001\"\n",
    )
    .unwrap();
    let text = definition.to_toml_string();
    let (again, diagnostics) = canexus_project::parse_definition(&text).unwrap();
    assert!(diagnostics.is_empty());
    assert_eq!(again, definition);
    assert_eq!(again.to_toml_string(), text);
    let _: &ProjectDefinition = &again;
}

#[test]
fn loading_writes_nothing_into_the_project_directory() {
    // Acceptance scenario 5: no generated files.
    let dir = tempfile::tempdir().unwrap();
    let file = ecu(dir.path(), "x");
    let list = |root: &Path| {
        let mut names = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in fs::read_dir(current).unwrap() {
                let entry = entry.unwrap();
                names.push(entry.path());
                if entry.file_type().unwrap().is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        names.sort();
        names
    };
    let before = list(dir.path());
    let bytes = fs::read(&file).unwrap();
    let _ = load(&file).unwrap();
    assert_eq!(list(dir.path()), before);
    assert_eq!(fs::read(&file).unwrap(), bytes);
}
