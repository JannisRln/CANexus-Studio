//! DEV-029 / REQ-GIT-011–015. Git is only a test harness.
use canexus_project::{
    discovery::Kind,
    load,
    objects::{ObjectEdit, ObjectId},
    ConflictChoices, Keep, WorkspaceDefinition, WorkspaceEdit, WorkspacePage, WorkspaceSaveError,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use toml::Table;

fn init(dir: &Path, extra: &str) -> PathBuf {
    let project = dir.join("canexus.toml");
    fs::write(
        &project,
        format!("schema_version=1\n[project]\nname='Test'\n{extra}"),
    )
    .unwrap();
    project
}
fn page(id: &str, title: &str) -> WorkspaceDefinition {
    WorkspaceDefinition::new(
        id.into(),
        vec![WorkspacePage {
            id: id.into(),
            name: title.into(),
            floating: false,
            root: None,
            widgets: vec![],
            nodes: vec![],
            floating_groups: vec![],
            minimized: Vec::new(),
            anchors: Vec::new(),
        }],
    )
    .unwrap()
}
fn stage(session: &mut ObjectEdit, kind: Kind, id: &str, body: &str) {
    let table = format!("schema_version=1\nid='{id}'\n{body}")
        .parse()
        .unwrap();
    session
        .stage(ObjectId(kind, id.into()), Some(table))
        .unwrap();
}
fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

fn write_set(dir: &Path, id: &str, title: &str) {
    let project = dir.join("canexus.toml");
    let mut session = ObjectEdit::shared(&project).unwrap();
    stage(
        &mut session,
        Kind::Ecus,
        id,
        &format!("name='{title}'\nelf='build/app.elf'"),
    );
    for (kind, body) in [
        (Kind::Symbols, "[aliases]\nrpm='missing.rpm'"),
        (Kind::Metadata, "[metadata.rpm]\nunit='rpm'"),
        (Kind::Calibration, "[values]\nrpm=42"),
        (Kind::Measurements, "[signals]\nrpm=true"),
    ] {
        stage(
            &mut session,
            kind,
            id,
            &format!("name='{title}'\necu='{id}'\n{body}"),
        );
    }
    stage(
        &mut session,
        Kind::Triggers,
        id,
        &format!(
            "name='{title}'\nenabled=true\nrearm='every'\npre_frames=0\npost_frames=0\n\
             conditions=[{{kind='after_start',ms=5}}]"
        ),
    );
    stage(
        &mut session,
        Kind::Computed,
        id,
        &format!("name='{title}'\nformula='rpm * 2'"),
    );
    stage(
        &mut session,
        Kind::TracePresets,
        id,
        &format!("name='{title}'\n[parts]\ncolors=true"),
    );
    stage(
        &mut session,
        Kind::Macros,
        id,
        &format!("name='{title}'\nsteps=[{{run='measurement.start'}}, {{wait_ms=5}}]"),
    );
    stage(&mut session, Kind::Diagnostics, id,
          &format!("name='{title}'\n[transport]\nchannel='can1'\nrequest_id='7E0'\nresponse_id='7E8'\ntimeout_ms=1000\n[requests]\nvin='22 F1 90'"));
    session.save().unwrap();
    assert_eq!(session.outcomes().len(), 10);
    WorkspaceEdit::open(&project)
        .unwrap()
        .save(Some(&page(id, title)))
        .unwrap();
}

#[test]
fn parallel_additions_edits_and_rebuild_keep_git_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    fs::create_dir(&a).unwrap();
    let project = init(&a, "");
    git(&a, &["init", "-b", "main"]);
    git(&a, &["config", "user.email", "test@example.invalid"]);
    git(&a, &["config", "user.name", "Test"]);
    git(&a, &["add", "."]);
    git(&a, &["commit", "-m", "root"]);
    git(&a, &["worktree", "add", "-b", "other", b.to_str().unwrap()]);
    for title in ["Added", "Edited"] {
        for (root, id) in [(&a, "engine"), (&b, "brakes")] {
            write_set(root, id, title);
            git(root, &["add", "."]);
            let diff = git(root, &["diff", "--cached", "--name-only"]);
            assert_eq!(diff.lines().count(), 11);
            let own = |p: &str| {
                p.ends_with(&format!("/{id}.toml"))
                    || p.ends_with(&format!("/pages/{id}/page.toml"))
            };
            assert!(diff.lines().all(own), "{diff}");
            git(root, &["commit", "-m", title]);
        }
    }
    git(&a, &["merge", "--no-edit", "other"]);
    fs::create_dir(a.join("build")).unwrap();
    for bytes in ["first", "rebuilt"] {
        fs::write(a.join("build/app.elf"), bytes).unwrap();
        let loaded = load(&project).unwrap();
        assert_eq!(loaded.objects.files().len(), 20);
        assert_eq!(loaded.resources.len(), 1);
        assert_eq!(loaded.resources[0].path, a.join("build/app.elf"));
        assert!(loaded.definition.resources.is_empty());
        assert_eq!(loaded.definition.workspace.unwrap().pages().len(), 2);
        let mut session = ObjectEdit::shared(&project).unwrap();
        for (key, file) in loaded.objects.files() {
            session
                .stage(key.clone(), Some(file.text.parse().unwrap()))
                .unwrap();
        }
        session.save().unwrap();
        assert!(session.outcomes().is_empty());
        assert_eq!(git(&a, &["diff", "--name-only"]), "");
    }
    assert_eq!(
        load(&b.join("canexus.toml")).unwrap().objects.files().len(),
        10
    );
}

#[test]
fn moved_project_reopens_and_saves_without_using_the_old_location() {
    let tmp = tempfile::tempdir().unwrap();
    let original = tmp.path().join("original");
    let moved = tmp.path().join("relocated");
    fs::create_dir(&original).unwrap();
    init(&original, "");
    write_set(&original, "engine", "Engine");
    fs::create_dir(original.join("build")).unwrap();
    fs::write(original.join("build/app.elf"), b"original build").unwrap();

    let mut portable_files = vec![PathBuf::from("canexus.toml")];
    portable_files.extend(
        Kind::ALL
            .into_iter()
            .map(|kind| PathBuf::from(format!("canexus/{}/engine.toml", kind.key()))),
    );
    portable_files.retain(|path| !path.starts_with("canexus/pages"));
    portable_files.push("canexus/pages/engine/page.toml".into());
    let snapshot: Vec<_> = portable_files
        .iter()
        .map(|path| fs::read(original.join(path)).unwrap())
        .collect();
    fs::rename(&original, &moved).unwrap();
    // An identically named build at the former location must never satisfy
    // the moved project's resource lookup.
    fs::create_dir_all(original.join("build")).unwrap();
    fs::write(original.join("build/app.elf"), b"unrelated build").unwrap();

    let manifest = moved.join("canexus.toml");
    let (loaded, mut edit) = WorkspaceEdit::open_project(&manifest).unwrap();
    assert_eq!(loaded.objects.files().len(), 10);
    assert_eq!(loaded.resources.len(), 1);
    assert_eq!(loaded.resources[0].path, moved.join("build/app.elf"));
    assert_eq!(
        loaded.resources[0].status,
        canexus_project::ResourceStatus::Present
    );
    let expected = page("engine", "Engine");
    assert!(edit.workspace().unwrap().same_portable_layout(&expected));

    fs::remove_file(moved.join("build/app.elf")).unwrap();
    let missing = edit.discard_draft().unwrap();
    assert_eq!(missing.resources[0].path, moved.join("build/app.elf"));
    assert_eq!(
        missing.resources[0].status,
        canexus_project::ResourceStatus::Missing
    );
    let draft = edit.saved_draft().unwrap();
    let report = edit.save_project(&draft).unwrap();
    assert!(report.is_complete());
    assert!(report.files.is_empty());

    fs::write(moved.join("build/app.elf"), b"rebuilt firmware").unwrap();
    let restored = load(&manifest).unwrap();
    assert_eq!(
        restored.resources[0].status,
        canexus_project::ResourceStatus::Present
    );
    let mut objects = ObjectEdit::shared(&manifest).unwrap();
    for (key, file) in restored.objects.files() {
        objects
            .stage(key.clone(), Some(file.text.parse().unwrap()))
            .unwrap();
    }
    objects.save().unwrap();
    assert!(objects.outcomes().is_empty());

    for (path, expected) in portable_files.iter().zip(snapshot) {
        assert_eq!(fs::read(moved.join(path)).unwrap(), expected);
        assert!(!original.join(path).exists());
    }
    assert_eq!(
        fs::read(original.join("build/app.elf")).unwrap(),
        b"unrelated build"
    );
    assert!(!moved.join(".git").exists());
}

#[test]
fn multiple_roots_preserve_origin_comments_and_dirty_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let manifest = init(
        dir,
        "[discovery]\necus=['new','old']\npages=['views','legacy']\n",
    );
    fs::create_dir(dir.join("old")).unwrap();
    let path = dir.join("old/motor.toml");
    let text = "schema_version=1\r\nid='motor'\r\nname = 'A' # keep\r\nfuture = 1\r\n";
    fs::write(&path, text).unwrap();
    let mut session = ObjectEdit::shared(&manifest).unwrap();
    let key = ObjectId(Kind::Ecus, "motor".into());
    let mut draft: Table = text.parse().unwrap();
    draft.insert("name".into(), "B".into());
    session.stage(key.clone(), Some(draft.clone())).unwrap();
    fs::write(&path, text.replace("future = 1", "future = 2")).unwrap();
    let preview = session.preview().unwrap();
    assert!(preview.files()[&key].text.contains("future = 2"));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        text.replace("future = 1", "future = 2")
    );
    session.save().unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("# keep\r\nfuture = 2\r\n"), "{saved:?}");
    assert!(!dir.join("new").exists());
    draft.insert("name".into(), "C".into());
    session.stage(key.clone(), Some(draft)).unwrap();
    fs::write(&path, text).unwrap();
    let conflicts = |session: &mut ObjectEdit| match session.save().unwrap_err() {
        WorkspaceSaveError::Conflicts(conflicts) => conflicts,
        error => panic!("{error}"),
    };
    let found = conflicts(&mut session);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, "old/motor.toml");
    assert_eq!(found[0].field, "name");
    assert_eq!(found[0].disk.as_deref(), Some("\"A\""));
    fs::remove_file(&path).unwrap();
    let found = conflicts(&mut session);
    assert_eq!((found[0].field.as_str(), &found[0].disk), ("", &None));
    assert!(session.drafts().contains_key(&key));
    for (keep, exists) in [(Keep::Disk, false), (Keep::Mine, true)] {
        let mut session = session.clone();
        let mut choices = ConflictChoices::default();
        choices.choose(found[0].clone(), keep);
        session.resolve(choices);
        session.save().unwrap();
        assert!(session.drafts().is_empty());
        assert_eq!(path.exists(), exists);
        assert_eq!(session.baseline().files().contains_key(&key), exists);
    }
    WorkspaceEdit::open(&manifest)
        .unwrap()
        .save(Some(&page("main", "First")))
        .unwrap();
    fs::rename(dir.join("views"), dir.join("legacy")).unwrap();
    WorkspaceEdit::open(&manifest)
        .unwrap()
        .save(Some(&page("main", "Changed")))
        .unwrap();
    assert!(dir.join("legacy/main/page.toml").exists());
    assert!(!dir.join("views").exists());
}

#[test]
fn personal_data_is_isolated_and_export_is_explicit() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let project = init(tmp.path(), "");
    let second = init(other.path(), "");
    let mut shared = ObjectEdit::shared(&project).unwrap();
    stage(&mut shared, Kind::Ecus, "engine", "");
    shared.save().unwrap();
    assert!(ObjectEdit::personal(&project, tmp.path()).is_err());
    let mut local = ObjectEdit::personal(&project, config.path()).unwrap();
    stage(
        &mut local,
        Kind::Calibration,
        "tune",
        "ecu='engine'\nprivate_note='local'\n[values]\nrpm=42",
    );
    local.save().unwrap();
    let mut pages = local.personal_pages().unwrap();
    pages.save(Some(&page("mine", "Personal"))).unwrap();
    let isolated = ObjectEdit::personal(&second, config.path()).unwrap();
    assert!(isolated.baseline().files().is_empty());
    assert!(isolated
        .personal_pages()
        .unwrap()
        .workspace()
        .unwrap()
        .is_none());
    assert_eq!(load(&project).unwrap().objects.files().len(), 1);
    assert!(load(&project).unwrap().definition.workspace.is_none());
    let key = ObjectId(Kind::Calibration, "tune".into());
    local.export(&key, &mut shared).unwrap();
    shared.save().unwrap();
    pages.export("mine").unwrap();
    let published = load(&project).unwrap();
    assert!(!published.objects.files()[&key]
        .text
        .contains("private_note"));
    assert!(published.definition.workspace.is_some());
    assert!(ObjectEdit::personal(&project, config.path())
        .unwrap()
        .baseline()
        .files()
        .contains_key(&key));
}

#[test]
fn preflight_rejects_unsafe_roots_duplicates_and_dangling_references() {
    let tmp = tempfile::tempdir().unwrap();
    for roots in [
        "['../outside']",
        "['/tmp']",
        "['a','A']",
        "['canexus/pages']",
        "['COM1.txt']",
    ] {
        assert!(load(&init(tmp.path(), &format!("[discovery]\necus={roots}"))).is_err());
    }
    let project = init(tmp.path(), "");
    let mut session = ObjectEdit::shared(&project).unwrap();
    stage(
        &mut session,
        Kind::Symbols,
        "a",
        "ecu='engine'\n[aliases]\nrpm='a'",
    );
    assert!(session.save().is_err());
    stage(&mut session, Kind::Ecus, "engine", "");
    stage(
        &mut session,
        Kind::Symbols,
        "b",
        "ecu='engine'\n[aliases]\nrpm='b'",
    );
    assert!(session.save().is_err());
    assert!(!tmp.path().join("canexus").exists());
}

#[test]
fn external_additions_and_deletions_refresh_without_clobbering_creation() {
    let dir = tempfile::tempdir().unwrap();
    let project = init(dir.path(), "");
    let mut first = ObjectEdit::shared(&project).unwrap();
    let mut second = ObjectEdit::shared(&project).unwrap();
    stage(&mut first, Kind::Ecus, "left", "name='first'");
    stage(&mut second, Kind::Ecus, "left", "name='second'");
    first.save().unwrap();
    assert!(second.save().is_err());
    assert_eq!(second.drafts().len(), 1);
    let path = dir.path().join("canexus/ecus/left.toml");
    assert!(fs::read_to_string(&path).unwrap().contains("first"));
    fs::rename(&path, path.with_file_name("hidden.tmp")).unwrap();
    first.save().unwrap();
    assert!(first.baseline().files().is_empty());
    assert!(first.outcomes().is_empty());
    fs::write(&path, "schema_version=1\nid='left'").unwrap();
    first.save().unwrap();
    assert_eq!(first.baseline().files().len(), 1);
    assert!(first.outcomes().is_empty());
}

#[test]
fn malformed_or_duplicate_fragments_are_rejected_without_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let project = init(tmp.path(), "[discovery]\necus=['one','two']");
    for dir in ["one", "two"] {
        fs::create_dir(tmp.path().join(dir)).unwrap()
    }
    let file = tmp.path().join("one/motor.toml");
    for invalid in [
        "schema_version=2\nid='motor'",
        "schema_version=1\nid='other'",
        "malformed",
    ] {
        fs::write(&file, invalid).unwrap();
        assert!(load(&project).is_err(), "{invalid}");
        assert_eq!(fs::read_to_string(&file).unwrap(), invalid);
    }
    fs::write(&file, "schema_version=1\nid='motor'").unwrap();
    fs::copy(&file, tmp.path().join("two/motor.toml")).unwrap();
    assert!(load(&project).is_err());
}

#[cfg(unix)]
#[test]
fn linked_custom_root_cannot_redirect_a_save() {
    let tmp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let project = init(tmp.path(), "[discovery]\necus=['custom/sub']");
    let mut session = ObjectEdit::shared(&project).unwrap();
    stage(&mut session, Kind::Ecus, "motor", "");
    std::os::unix::fs::symlink(external.path(), tmp.path().join("custom")).unwrap();
    assert!(session.save().is_err());
    assert!(!external.path().join("sub").exists());
    assert_eq!(session.drafts().len(), 1);
}
