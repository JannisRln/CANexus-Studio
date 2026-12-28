use std::fs;
use std::path::Path;
use std::process::Command;

use canexus_project::{
    load, new_workspace_id, DockNode, WidgetInstance, WorkspaceCommand, WorkspaceDefinition,
    WorkspaceEdit, WorkspacePage, WorkspaceSaveError, WorkspaceSaveOutcome,
};

const ROOT: &str = "schema_version = 1\n[project]\nname = 'ECU' # keep\n";
const A: &str = "engine";
const B: &str = "diagnostics";
const C: &str = "measurement";

fn page(id: &str, name: &str) -> WorkspacePage {
    WorkspacePage {
        id: id.into(),
        name: name.into(),
        floating: false,
        root: None,
        widgets: vec![],
        nodes: vec![],
        floating_groups: vec![],
        minimized: Vec::new(),
        anchors: Vec::new(),
    }
}

fn model(pages: Vec<WorkspacePage>) -> WorkspaceDefinition {
    WorkspaceDefinition::new(pages[0].id.clone(), pages).unwrap()
}

fn page_path(root: &Path, id: &str) -> std::path::PathBuf {
    root.join("canexus/pages").join(id).join("page.toml")
}

fn init(root: &Path) -> std::path::PathBuf {
    let manifest = root.join("canexus.toml");
    fs::write(&manifest, ROOT).unwrap();
    manifest
}

#[test]
fn scoped_edits_selection_and_order() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    assert!(!dir.path().join("canexus").exists());
    let mut draft = model(vec![page(A, "A")]);
    edit.save(Some(&draft)).unwrap();
    let path_a = page_path(dir.path(), A);
    let initial_a = fs::read_to_string(&path_a).unwrap();
    draft
        .apply(WorkspaceCommand::AddPage {
            id: B.into(),
            name: "B".into(),
        })
        .unwrap();
    edit.save(Some(&draft)).unwrap();
    assert_eq!(fs::read_to_string(&path_a).unwrap(), initial_a);
    let path_b = page_path(dir.path(), B);
    let initial_b = fs::read_to_string(&path_b).unwrap();
    draft
        .apply(WorkspaceCommand::SelectPage { page: A.into() })
        .unwrap();
    assert_eq!(
        edit.save(Some(&draft)).unwrap(),
        WorkspaceSaveOutcome::Unchanged
    );
    assert_eq!(fs::read_to_string(&path_b).unwrap(), initial_b);
    draft
        .apply(WorkspaceCommand::RenamePage {
            page: A.into(),
            name: "Renamed".into(),
        })
        .unwrap();
    edit.save(Some(&draft)).unwrap();
    assert_eq!(fs::read_to_string(&path_b).unwrap(), initial_b);
    let before_a = fs::read_to_string(&path_a).unwrap();
    draft
        .apply(WorkspaceCommand::ReorderPage {
            page: B.into(),
            index: 0,
        })
        .unwrap();
    edit.save(Some(&draft)).unwrap();
    let after_a = fs::read_to_string(&path_a).unwrap();
    let after_b = fs::read_to_string(&path_b).unwrap();
    assert_ne!((before_a == after_a), (initial_b == after_b));
    let loaded = load(&manifest).unwrap().definition.workspace.unwrap();
    assert!(loaded.same_portable_layout(&draft));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), ROOT);
}

#[test]
fn comments_and_external_edits_are_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let mut draft = model(vec![page(A, "A")]);
    WorkspaceEdit::open(&manifest)
        .unwrap()
        .save(Some(&draft))
        .unwrap();
    let path = page_path(dir.path(), A);
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("name = \"A\"", "name = 'A' # inline comment");
    fs::write(&path, &text).unwrap();
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    draft
        .apply(WorkspaceCommand::RenamePage {
            page: A.into(),
            name: "B".into(),
        })
        .unwrap();
    edit.save(Some(&draft)).unwrap();
    let changed = fs::read_to_string(&path).unwrap();
    assert!(changed.contains("# inline comment"));
    let external = format!("{changed}# external edit\n");
    fs::write(&path, &external).unwrap();
    assert_eq!(
        edit.save(Some(&draft)).unwrap(),
        WorkspaceSaveOutcome::Unchanged
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), external);
}

#[test]
fn invalid_fragments_and_old_inline_layout_fail_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let draft = model(vec![page(A, "A")]);
    WorkspaceEdit::open(&manifest)
        .unwrap()
        .save(Some(&draft))
        .unwrap();
    let path = page_path(dir.path(), A);
    let before = fs::read_to_string(&path).unwrap();
    for damaged in [
        "name = \"A\"\n".to_owned(),
        format!("<<<<<<< HEAD\n{before}"),
        format!("{before}unknown = 1\n"),
        before.replace("\"A\"", "\"\""),
    ] {
        fs::write(&path, &damaged).unwrap();
        assert!(load(&manifest).is_err(), "{damaged}");
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
    }
    fs::write(&path, &before).unwrap();
    let old = format!("{ROOT}\n[workspace]\nschema_version = 1\n");
    fs::write(&manifest, &old).unwrap();
    assert!(WorkspaceEdit::open(&manifest).is_err());
    assert_eq!(fs::read_to_string(&manifest).unwrap(), old);
}

#[test]
fn generated_widget_ids_are_independent_uuid_v4() {
    let first = new_workspace_id().unwrap();
    let second = new_workspace_id().unwrap();
    assert_ne!(first, second);
    assert_eq!(first.len(), 36);
    assert_eq!(&first[14..15], "4");
    assert!("89ab".contains(&first[19..20]));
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
fn independent_git_additions_merge_without_a_manifest_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    git(dir.path(), &["init", "-b", "main"]);
    git(
        dir.path(),
        &["config", "user.email", "fixture@example.invalid"],
    );
    git(dir.path(), &["config", "user.name", "Fixture"]);
    git(dir.path(), &["config", "core.autocrlf", "false"]);
    git(dir.path(), &["add", "canexus.toml"]);
    git(dir.path(), &["commit", "-m", "root"]);
    git(dir.path(), &["checkout", "-b", "left"]);
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    edit.save(Some(&model(vec![page(A, "A")]))).unwrap();
    git(dir.path(), &["add", "canexus/pages"]);
    git(dir.path(), &["commit", "-m", "left"]);
    git(dir.path(), &["checkout", "main"]);
    git(dir.path(), &["checkout", "-b", "right"]);
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    edit.save(Some(&model(vec![page(B, "B")]))).unwrap();
    git(dir.path(), &["add", "canexus/pages"]);
    git(dir.path(), &["commit", "-m", "right"]);
    git(dir.path(), &["merge", "--no-edit", "left"]);
    let loaded = load(&manifest).unwrap().definition.workspace.unwrap();
    assert_eq!(loaded.pages()[0].id, B);
    assert_eq!(loaded.pages()[1].id, A);
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    let mut draft = loaded;
    draft
        .apply(WorkspaceCommand::AddPage {
            id: C.into(),
            name: "C".into(),
        })
        .unwrap();
    edit.save(Some(&draft)).unwrap();
    git(dir.path(), &["add", "canexus/pages"]);
    let status = Command::new("git")
        .current_dir(dir.path())
        .args(["diff", "--cached", "--name-only"])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert_eq!(
        String::from_utf8_lossy(&status.stdout).trim(),
        format!("canexus/pages/{C}/page.toml")
    );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), ROOT);
}

#[test]
fn three_way_merge_combines_independent_fields_and_pages() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let original = model(vec![page(A, "A")]);
    WorkspaceEdit::open(&manifest)
        .unwrap()
        .save(Some(&original))
        .unwrap();
    let mut left = WorkspaceEdit::open(&manifest).unwrap();
    let mut right = WorkspaceEdit::open(&manifest).unwrap();
    let left_draft = model(vec![page(A, "Left"), page(B, "B")]);
    let mut changed = page(A, "A");
    changed.floating = true;
    let right_draft = model(vec![changed, page(C, "C")]);
    left.save(Some(&left_draft)).unwrap();
    right.save(Some(&right_draft)).unwrap();
    let saved = right.workspace().unwrap();
    assert_eq!(saved.pages().len(), 3);
    assert_eq!(saved.pages()[0].name, "Left");
    assert!(saved.pages()[0].floating);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), ROOT);
}

#[test]
fn overlapping_field_and_delete_edit_conflicts_leave_files_intact() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let original = model(vec![page(A, "A"), page(B, "B")]);
    WorkspaceEdit::open(&manifest)
        .unwrap()
        .save(Some(&original))
        .unwrap();
    let mut left = WorkspaceEdit::open(&manifest).unwrap();
    let mut right = WorkspaceEdit::open(&manifest).unwrap();
    let mut deleting = WorkspaceEdit::open(&manifest).unwrap();
    left.save(Some(&model(vec![page(A, "Left"), page(B, "B")])))
        .unwrap();
    let before = fs::read_to_string(page_path(dir.path(), A)).unwrap();
    let error = right
        .save(Some(&model(vec![page(A, "Right"), page(B, "B")])))
        .unwrap_err();
    assert!(matches!(error, WorkspaceSaveError::Edit(_)));
    assert!(deleting.save(Some(&model(vec![page(B, "B")]))).is_err());
    assert_eq!(
        fs::read_to_string(page_path(dir.path(), A)).unwrap(),
        before
    );
}

#[test]
fn explicit_page_names_are_portable_and_collision_safe() {
    use canexus_project::valid_page_name;

    for valid in ["analysis", "engine-analysis", "can_fd_2"] {
        assert!(valid_page_name(valid), "{valid}");
    }
    for invalid in [
        "",
        ".",
        "..",
        "Engine",
        "engine.toml",
        "engine/trace",
        "con",
        "aux",
        "com1",
        "lpt9",
        "2engine",
        "ä",
    ] {
        assert!(!valid_page_name(invalid), "{invalid}");
    }
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let mut left = WorkspaceEdit::open(&manifest).unwrap();
    let mut right = WorkspaceEdit::open(&manifest).unwrap();
    let mut draft = model(vec![page(A, "Engine")]);
    left.save(Some(&draft)).unwrap();
    assert!(page_path(dir.path(), A).is_file());
    assert!(right
        .save(Some(&model(vec![page(A, "Other engine")])))
        .is_err());
    assert!(draft
        .apply(WorkspaceCommand::AddPage {
            id: A.into(),
            name: "Duplicate".into(),
        })
        .is_err());
    let before = page_path(dir.path(), A);
    draft
        .apply(WorkspaceCommand::RenamePage {
            page: A.into(),
            name: "Engine analysis".into(),
        })
        .unwrap();
    left.save(Some(&draft)).unwrap();
    assert!(before.is_file());
    assert_eq!(
        fs::read_dir(dir.path().join("canexus/pages"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn explicit_file_rename_preserves_comments_order_and_widget_identity() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = init(dir.path());
    let mut source = page(A, A);
    source.root = Some("root".into());
    let widget_id = new_workspace_id().unwrap();
    source.widgets.push(WidgetInstance {
        id: widget_id.clone(),
        kind: "builtin.trace".into(),
        title: "Trace".into(),
        configuration_version: 1,
        configuration: String::new(),
    });
    source.nodes.push(DockNode::Tabs {
        id: "root".into(),
        widgets: vec![widget_id.clone()],
        active: 0,
    });
    let mut draft = model(vec![source, page(B, "Diagnostics")]);
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    edit.save(Some(&draft)).unwrap();
    let original = page_path(dir.path(), A);
    let sibling = page_path(dir.path(), B);
    let original_text = fs::read_to_string(&original).unwrap();
    let sibling_text = fs::read_to_string(&sibling).unwrap();
    fs::write(&original, format!("# retain this comment\n{original_text}")).unwrap();
    let mut edit = WorkspaceEdit::open(&manifest).unwrap();
    assert!(draft
        .apply(WorkspaceCommand::RenamePageFile {
            page: A.into(),
            new_id: B.into(),
        })
        .is_err());
    draft
        .apply(WorkspaceCommand::RenamePageFile {
            page: A.into(),
            new_id: "engine-control".into(),
        })
        .unwrap();
    assert_eq!(draft.active_page(), "engine-control");
    edit.save(Some(&draft)).unwrap();
    assert!(!original.exists());
    let renamed = page_path(dir.path(), "engine-control");
    assert!(fs::read_to_string(&renamed)
        .unwrap()
        .starts_with("# retain this comment\n"));
    assert_eq!(fs::read_to_string(sibling).unwrap(), sibling_text);
    let restored = load(&manifest).unwrap().definition.workspace.unwrap();
    assert!(restored.same_portable_layout(&draft));
    assert_eq!(restored.pages()[0].id, "engine-control");
    assert_eq!(restored.pages()[0].widgets[0].id, widget_id);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), ROOT);
    assert_eq!(
        edit.save(Some(&draft)).unwrap(),
        WorkspaceSaveOutcome::Unchanged
    );
}
