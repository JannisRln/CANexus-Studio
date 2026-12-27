use std::{collections::BTreeMap, fs, path::Path, process::Command};

use canexus_project::{
    interactive_generator::{
        DbcReference, GeneratorConfig, MessageConfig, MessageGroup, SendMode, SignalWaveform,
        Waveform, WaveformConfig,
    },
    interactive_generator_binding::LiveValue,
    load, new_workspace_id, DockNode, ProjectInstance, ResourceStatus, WidgetInstance,
    WorkspaceDefinition, WorkspaceEdit, WorkspacePage, WorkspaceSaveOutcome,
};

const ROOT: &str = "schema_version = 1\n[project]\nname = 'ECU'\n";

fn config() -> GeneratorConfig {
    let mut config = GeneratorConfig::default();
    config.groups.push(MessageGroup {
        id: "group-a".into(),
        name: "Engine".into(),
    });
    config.messages.push(MessageConfig {
        id: "message-a".into(),
        name: "Engine status".into(),
        group: Some("group-a".into()),
        enabled: true,
        channel: "can1".into(),
        can_id: 0x123,
        extended: false,
        fd: false,
        brs: false,
        payload: vec![1, 2],
        mode: SendMode::Waveform,
        period_ms: 10,
        delay_ms: 0,
        repetitions: 0,
        dbc: Some(DbcReference {
            path: "config/network.dbc".into(),
            message: "EngineStatus".into(),
            definition: String::new(),
            signals: BTreeMap::from([("Speed".into(), 12.5)]),
        }),
        waveform: Some(WaveformConfig {
            slots: 4,
            signals: BTreeMap::from([(
                "Speed".into(),
                SignalWaveform {
                    phase_slots: 0,
                    shape: Waveform::Ramp {
                        start: 0.0,
                        end: 100.0,
                    },
                },
            )]),
        }),
        requested_pgn: None,
    });
    config
}

fn page(name: &str, widgets: Vec<WidgetInstance>) -> WorkspacePage {
    let root = new_workspace_id().unwrap();
    WorkspacePage {
        id: name.into(),
        name: name.into(),
        floating: false,
        root: Some(root.clone()),
        nodes: vec![DockNode::Tabs {
            id: root,
            widgets: widgets.iter().map(|widget| widget.id.clone()).collect(),
            active: 0,
        }],
        widgets,
        floating_groups: vec![],
        minimized: Vec::new(),
        anchors: Vec::new(),
    }
}

fn model(pages: Vec<WorkspacePage>) -> WorkspaceDefinition {
    WorkspaceDefinition::new(pages[0].id.clone(), pages).unwrap()
}

fn init(root: &Path) -> std::path::PathBuf {
    let manifest = root.join("canexus.toml");
    fs::write(&manifest, ROOT).unwrap();
    manifest
}

fn page_path(root: &Path, name: &str) -> std::path::PathBuf {
    root.join("canexus/pages").join(format!("{name}.toml"))
}

fn edited(
    workspace: &WorkspaceDefinition,
    mutate: impl FnOnce(&mut GeneratorConfig),
) -> WorkspaceDefinition {
    let (active, mut pages) = workspace.clone().into_parts();
    let widget = &mut pages[0].widgets[0];
    let mut config = GeneratorConfig::from_widget(widget).unwrap();
    mutate(&mut config);
    assert!(config.update_widget(widget).unwrap());
    WorkspaceDefinition::new(active, pages).unwrap()
}

#[test]
fn roundtrip_and_independent_instances() {
    let config = config();
    let text = config.encode().unwrap();
    assert_eq!(GeneratorConfig::decode(&text).unwrap(), config);
    assert_eq!(
        GeneratorConfig::decode(&text).unwrap().encode().unwrap(),
        text
    );
    let first = config.new_widget("Generator A".into()).unwrap();
    let second = GeneratorConfig::duplicate_widget(&first).unwrap();
    let third = config.new_widget("Generator B".into()).unwrap();
    assert_ne!(first.id, second.id);
    assert_ne!(first.id, third.id);
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let original = model(vec![
        page("engine", vec![first, second]),
        page("body", vec![third]),
    ]);
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    edit.save(Some(&original)).unwrap();
    let loaded = load(&manifest).unwrap().definition.workspace.unwrap();
    assert!(loaded.same_portable_layout(&original));
    let before = fs::read(page_path(dir.path(), "engine")).unwrap();
    assert_eq!(
        edit.save(Some(&original)).unwrap(),
        WorkspaceSaveOutcome::Unchanged
    );
    assert_eq!(fs::read(page_path(dir.path(), "engine")).unwrap(), before);
    let body_before = fs::read(page_path(dir.path(), "body")).unwrap();
    let changed = edited(&original, |config| config.messages[0].period_ms = 25);
    edit.save(Some(&changed)).unwrap();
    let loaded = load(&manifest).unwrap().definition.workspace.unwrap();
    let widgets = &loaded.pages()[0].widgets;
    assert_eq!(
        GeneratorConfig::from_widget(&widgets[0]).unwrap().messages[0].period_ms,
        25
    );
    assert_eq!(GeneratorConfig::from_widget(&widgets[1]).unwrap(), config);
    assert_eq!(
        fs::read(page_path(dir.path(), "body")).unwrap(),
        body_before
    );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), ROOT);
}

#[test]
fn missing_dbc_and_project_relocation_are_recoverable() {
    let config = config();
    let first = tempfile::tempdir().unwrap();
    let manifest = init(first.path());
    let instance = ProjectInstance::new(&manifest).unwrap();
    assert_eq!(
        config.resource_issues(&instance)[0].status,
        ResourceStatus::Missing
    );
    let second = tempfile::tempdir().unwrap();
    let moved = init(second.path());
    fs::create_dir(second.path().join("config")).unwrap();
    fs::write(second.path().join("config/network.dbc"), "").unwrap();
    assert!(config
        .resource_issues(&ProjectInstance::new(&moved).unwrap())
        .is_empty());
    assert_eq!(
        config.resource_issues(&instance)[0].status,
        ResourceStatus::Missing
    );
    assert_eq!(
        config.missing_channels(&load(&moved).unwrap().definition),
        ["message-a"]
    );
}

#[test]
fn invalid_schema_paths_runtime_fields_and_payloads_are_refused() {
    let config = config();
    let text = config.encode().unwrap();
    assert!(GeneratorConfig::decode("not TOML").is_err());
    assert!(
        GeneratorConfig::decode(&text.replace("schema_version = 1", "schema_version = 2")).is_err()
    );
    assert!(GeneratorConfig::decode(&format!("active_transmission = true\n{text}")).is_err());
    assert!(GeneratorConfig::decode(&format!("session_authorization = true\n{text}")).is_err());
    for path in ["/tmp/a.dbc", "C:/a.dbc", "../a.dbc", "\\\\host\\a.dbc"] {
        let mut bad = config.clone();
        bad.messages[0].dbc.as_mut().unwrap().path = path.into();
        assert!(bad.encode().is_err(), "{path}");
    }
    let mut bad = config.clone();
    bad.messages.push(bad.messages[0].clone());
    assert!(bad.encode().is_err());
    let mut bad = config.clone();
    bad.messages[0].payload = vec![0; 9];
    assert!(bad.encode().is_err());
    let mut bad = config.clone();
    bad.messages[0].period_ms = 0;
    assert!(bad.encode().is_err());
    let mut widget = config.new_widget("Generator".into()).unwrap();
    widget.configuration.clear();
    assert_eq!(
        GeneratorConfig::from_widget(&widget).unwrap(),
        GeneratorConfig::default()
    );
    assert!(!GeneratorConfig::default()
        .update_widget(&mut widget)
        .unwrap());
    assert!(widget.configuration.is_empty());
    assert!(config.update_widget(&mut widget).unwrap());
    widget.configuration_version = 99;
    let original = widget.clone();
    assert!(config.update_widget(&mut widget).is_err());
    assert_eq!(widget, original);
}

#[test]
fn external_edits_merge_or_conflict_without_clobbering() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let config = config();
    let draft = model(vec![page(
        "engine",
        vec![config.new_widget("Generator".into()).unwrap()],
    )]);
    let mut writer = WorkspaceEdit::open(&manifest).unwrap();
    writer.save(Some(&draft)).unwrap();
    let mut external = WorkspaceEdit::open(&manifest).unwrap();
    let local_draft = edited(&draft, |config| config.messages[0].period_ms = 25);
    let external_draft = edited(&draft, |config| config.messages[0].name = "External".into());
    external.save(Some(&external_draft)).unwrap();
    writer.save(Some(&local_draft)).unwrap();
    let merged = load(&manifest).unwrap().definition.workspace.unwrap();
    let config = GeneratorConfig::from_widget(&merged.pages()[0].widgets[0]).unwrap();
    assert_eq!(config.messages[0].name, "External");
    assert_eq!(config.messages[0].period_ms, 25);
    let mut a = WorkspaceEdit::open(&manifest).unwrap();
    let mut b = WorkspaceEdit::open(&manifest).unwrap();
    let a_draft = edited(&merged, |config| config.messages[0].period_ms = 50);
    let b_draft = edited(&merged, |config| config.messages[0].period_ms = 75);
    a.save(Some(&a_draft)).unwrap();
    let path = page_path(dir.path(), "engine");
    let bytes = fs::read(&path).unwrap();
    assert!(b.save(Some(&b_draft)).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn legacy_send_list_requires_explicit_channel_mapping() {
    let mut config = config();
    config.groups.clear();
    let message = &mut config.messages[0];
    message.group = None;
    message.dbc = None;
    message.waveform = None;
    message.mode = SendMode::Cyclic;
    let exported = config
        .export_send_list(&BTreeMap::from([("can1".into(), 0)]))
        .unwrap();
    assert!(GeneratorConfig::import_send_list(&exported, &BTreeMap::new()).is_err());
    let mut imported =
        GeneratorConfig::import_send_list(&exported, &BTreeMap::from([(0, "can1".into())]))
            .unwrap();
    assert_ne!(imported.messages[0].id, config.messages[0].id);
    imported.messages[0].id = config.messages[0].id.clone();
    assert_eq!(imported, config);
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn separate_worktrees_and_git_merge_of_independent_pages() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let other = dir.path().join("other");
    fs::create_dir(&repo).unwrap();
    let manifest = init(&repo);
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    git(&repo, &["config", "user.name", "Fixture"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["add", "canexus.toml"]);
    git(&repo, &["commit", "-m", "root"]);
    git(
        &repo,
        &["worktree", "add", "-b", "other", other.to_str().unwrap()],
    );
    let config = config();
    let left = model(vec![page(
        "engine",
        vec![config.new_widget("Engine".into()).unwrap()],
    )]);
    WorkspaceEdit::open(&manifest)
        .unwrap()
        .save(Some(&left))
        .unwrap();
    git(&repo, &["add", "canexus"]);
    git(&repo, &["commit", "-m", "engine"]);
    let right = model(vec![page(
        "body",
        vec![config.new_widget("Body".into()).unwrap()],
    )]);
    WorkspaceEdit::open(&other.join("canexus.toml"))
        .unwrap()
        .save(Some(&right))
        .unwrap();
    git(&other, &["add", "canexus"]);
    git(&other, &["commit", "-m", "body"]);
    fs::create_dir(other.join("config")).unwrap();
    fs::write(other.join("config/network.dbc"), "").unwrap();
    assert!(config
        .resource_issues(&ProjectInstance::new(&other.join("canexus.toml")).unwrap())
        .is_empty());
    assert_eq!(
        config.resource_issues(&ProjectInstance::new(&manifest).unwrap())[0].status,
        ResourceStatus::Missing
    );
    git(&repo, &["merge", "--no-edit", "other"]);
    let loaded = load(&manifest).unwrap().definition.workspace.unwrap();
    assert_eq!(loaded.pages().len(), 2);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), ROOT);
}

/// A cyclic request for the vehicle identification (REQ-J1939-009).
fn request_config() -> GeneratorConfig {
    let mut config = config();
    let message = &mut config.messages[0];
    message.dbc = None;
    message.waveform = None;
    message.mode = SendMode::Cyclic;
    message.period_ms = 1000;
    message.can_id = 0x18EA_00F9;
    message.extended = true;
    message.payload = Vec::new();
    message.requested_pgn = Some(0xFEEC);
    config
}

#[test]
fn a_j1939_request_is_saved_without_its_derived_payload() {
    let config = request_config();
    let text = config.encode().unwrap();
    assert!(text.contains("requested_pgn = 65260"), "{text}");
    assert_eq!(GeneratorConfig::decode(&text).unwrap(), config);
    let request = config.messages[0].j1939_request().unwrap();
    assert_eq!((request.source, request.destination), (0xF9, 0x00));
    // A frame without a request has no trace of the field.
    assert!(!self::config().encode().unwrap().contains("requested_pgn"));
    // The old send list has no place for it.
    let mut plain = config;
    plain.groups.clear();
    plain.messages[0].group = None;
    let channels = BTreeMap::from([("can1".into(), 0)]);
    assert!(plain.export_send_list(&channels).is_err());
}

#[test]
fn a_request_that_contradicts_its_frame_is_refused() {
    let edits: [fn(&mut MessageConfig); 7] = [
        |row| row.requested_pgn = Some(0xEA01),
        |row| row.requested_pgn = Some(0x4_0000),
        |row| row.can_id = 0x18EB_00F9,
        |row| row.can_id = 0x18EA_F9F9,
        |row| row.can_id = 0x18EA_00FF,
        |row| row.payload = vec![0xEC, 0xFE, 0x00],
        |row| row.fd = true,
    ];
    for edit in edits {
        let mut config = request_config();
        edit(&mut config.messages[0]);
        assert!(config.validate().is_err(), "{:?}", config.messages[0]);
    }
}

#[test]
fn only_harmless_requests_can_be_repeated_and_clearing_ones_never_sent() {
    let value = |pgn, mode| {
        let mut config = request_config();
        config.messages[0].requested_pgn = Some(pgn);
        config.messages[0].mode = mode;
        LiveValue::of(&config.messages[0], None)
    };
    let sent = value(0xFEEC, SendMode::Cyclic).unwrap();
    assert_eq!(sent.frame.id().raw(), 0x18EA_00F9);
    assert_eq!(sent.frame.data(), [0xEC, 0xFE, 0x00]);
    assert!(value(0xFF10, SendMode::OneShot).is_ok());
    let refusal = value(0xFF10, SendMode::Cyclic).unwrap_err();
    assert!(refusal.contains("0xFF10"), "{refusal}");
    assert!(value(0xFEEC, SendMode::OnChange).is_err());
    for clearing in [0xFECC, 0xFED3, 0xC300] {
        for mode in [SendMode::OneShot, SendMode::Cyclic] {
            let refusal = value(clearing, mode).unwrap_err();
            assert!(refusal.contains("clear faults"), "{refusal}");
        }
    }
}
