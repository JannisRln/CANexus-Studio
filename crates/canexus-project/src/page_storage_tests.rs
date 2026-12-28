use super::*;
use crate::personal::tests::{add, personal_edit, start, Random};
use crate::{DockAxis, DockSplit, WorkspaceCommand};

fn page(id: &str, name: &str) -> WorkspacePage {
    empty_page(id, name)
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("canexus.toml");
    fs::write(&project, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
    (dir, project)
}

fn model(store: &PageStore) -> WorkspaceDefinition {
    store.model().unwrap().unwrap()
}

/// The workspace from the files, without any problem.
fn sound(project: &Path) -> WorkspaceDefinition {
    let (model, problems) = PageStore::read(project).unwrap().open().unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    model.unwrap()
}

fn changed(before: &PageStore, after: &PageStore) -> usize {
    let keys: BTreeSet<_> = before.files.keys().chain(after.files.keys()).collect();
    keys.into_iter()
        .filter(|key| before.files.get(key) != after.files.get(key))
        .count()
}

#[test]
fn every_layout_is_saved_and_opened_again() {
    let (_dir, project) = project();
    let mut random = Random(3);
    let mut added = [0; 4];
    for _ in 0..200 {
        let mut store = PageStore::read(&project).unwrap();
        store.save(&project, None).unwrap();
        let mut draft = start(&mut random);
        for _ in 0..random.next(8) {
            personal_edit(&mut draft, &mut random);
        }
        store.save(&project, Some(&draft)).unwrap();
        assert!(sound(&project).same_portable_layout(&draft));
        assert_eq!(
            store.save(&project, Some(&draft)).unwrap(),
            WorkspaceSaveOutcome::Unchanged
        );
        let mut before = store.clone();
        personal_edit(&mut draft, &mut random);
        store.save(&project, Some(&draft)).unwrap();
        assert!(sound(&project).same_portable_layout(&draft));
        std::mem::swap(&mut before, &mut store);
        let mut store = before;
        let before = store.clone();
        add(&mut draft, "new", &mut random);
        store.save(&project, Some(&draft)).unwrap();
        assert!(sound(&project).same_portable_layout(&draft));
        added[changed(&before, &store).min(3)] += 1;
    }
    // A docked widget is one new file, nearly always the only change.
    assert!(added[1] >= 190, "{added:?}");
}

/// REQ-GIT-017: what Git merges always opens.
#[test]
fn any_combination_of_files_opens() {
    let (dir, project) = project();
    let folder = dir.path().join("canexus/pages/main");
    let mut random = Random(9);
    for _ in 0..300 {
        let mut store = PageStore::read(&project).unwrap();
        store.save(&project, None).unwrap();
        let base = start(&mut random);
        let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
        // Files of different versions of the page.
        for version in 0..4 {
            let mut draft = base.clone();
            for index in 0..version {
                personal_edit(&mut draft, &mut random);
                add(&mut draft, &format!("t{version}{index}"), &mut random);
            }
            store.save(&project, Some(&draft)).unwrap();
            for (key, file) in &store.files {
                let versions = texts.entry(key.file.clone()).or_default();
                versions.push(file.text.clone());
            }
        }
        for (name, versions) in &texts {
            let path = folder.join(format!("{name}.toml"));
            if random.next(4) == 0 {
                let _ = fs::remove_file(path);
            } else {
                fs::write(path, &versions[random.next(versions.len())]).unwrap();
            }
        }
        let mut store = PageStore::read(&project).unwrap();
        let widgets = store.files.values().filter_map(PageFile::widget).count();
        let Some(model) = store.model().unwrap() else {
            continue;
        };
        assert_eq!(model.pages()[0].widgets.len(), widgets);
        // It can also be changed and saved without problems.
        if widgets > 0 {
            let mut draft = model;
            add(&mut draft, "last", &mut random);
            store.save(&project, Some(&draft)).unwrap();
            assert!(PageStore::read(&project)
                .unwrap()
                .model()
                .unwrap()
                .unwrap()
                .same_portable_layout(&draft));
        }
    }
}

#[test]
fn more_widgets_beside_each_other_than_possible_become_tabs() {
    let (dir, project) = project();
    let mut draft = WorkspaceDefinition::new("main".into(), vec![page("main", "Main")]).unwrap();
    add(&mut draft, "w00", &mut Random(1));
    let mut store = PageStore::read(&project).unwrap();
    store.save(&project, Some(&draft)).unwrap();
    // Twenty people dock at the same widget, each on a branch.
    let mut texts = Vec::new();
    for index in 1..=20 {
        let id = format!("w{index:02}");
        let mut own = draft.clone();
        own.apply(WorkspaceCommand::AddWidgetBeside {
            page: "main".into(),
            peer: "w00".into(),
            split: Some(DockSplit {
                axis: DockAxis::Horizontal,
                ratio_per_mille: 500,
                first: false,
            }),
            widget: WidgetInstance {
                id: id.clone(),
                ..draft.pages()[0].widgets[0].clone()
            },
        })
        .unwrap();
        store.save(&project, Some(&own)).unwrap();
        let name = format!("canexus/pages/main/test-{id}.toml");
        texts.push((name.clone(), fs::read(dir.path().join(name)).unwrap()));
        store.save(&project, Some(&draft)).unwrap();
    }
    for (name, text) in texts {
        fs::write(dir.path().join(name), text).unwrap();
    }
    let (model, problems) = PageStore::read(&project).unwrap().open().unwrap();
    assert_eq!(model.unwrap().pages()[0].widgets.len(), 21);
    assert_eq!(problems.len(), 1, "{problems:?}");
}

#[test]
fn foreign_files_and_folders_are_reported_and_kept() {
    let (dir, project) = project();
    let pages = dir.path().join("canexus/pages");
    let draft = WorkspaceDefinition::new("main".into(), vec![page("main", "Main")]).unwrap();
    let mut store = PageStore::read(&project).unwrap();
    store.save(&project, Some(&draft)).unwrap();
    fs::create_dir(pages.join("Main copy")).unwrap();
    fs::copy(
        pages.join("main/page.toml"),
        pages.join("Main copy/page.toml"),
    )
    .unwrap();
    fs::write(pages.join("old.toml"), "schema_version = 1\n").unwrap();
    fs::write(pages.join("readme.md"), "text").unwrap();
    fs::create_dir(pages.join("empty")).unwrap();
    let mut store = PageStore::read(&project).unwrap();
    let (found, problems) = store.open().unwrap();
    assert_eq!(found.unwrap().pages().len(), 1);
    let paths: Vec<_> = problems.iter().map(|p| p.key_path.as_str()).collect();
    assert_eq!(paths, ["canexus/pages/Main copy", "canexus/pages/old.toml"]);
    store.save(&project, None).unwrap();
    assert!(pages.join("Main copy/page.toml").exists() && pages.join("old.toml").exists());
    assert!(!pages.join("main").exists());

    // A page whose own file was deleted on another branch.
    let mut store = PageStore::read(&project).unwrap();
    let mut draft = draft;
    add(&mut draft, "w1", &mut Random(1));
    store.save(&project, Some(&draft)).unwrap();
    fs::remove_file(pages.join("main/page.toml")).unwrap();
    let mut store = PageStore::read(&project).unwrap();
    assert_eq!(model(&store).pages()[0].name, "main");
    assert_eq!(store.open().unwrap().1.len(), 3);
    store.save(&project, Some(&model(&store))).unwrap();
    assert!(pages.join("main/page.toml").exists());
}

#[test]
fn two_sessions_combine_layout_changes_of_different_widgets() {
    let (_dir, project) = project();
    let mut draft = WorkspaceDefinition::new("main".into(), vec![page("main", "Main")]).unwrap();
    let mut random = Random(5);
    add(&mut draft, "w1", &mut random);
    let mut left = PageStore::read(&project).unwrap();
    left.save(&project, Some(&draft)).unwrap();
    let mut right = left.clone();
    let (mut a, mut b) = (draft.clone(), draft);
    add(&mut a, "a", &mut random);
    add(&mut b, "b", &mut random);
    left.save(&project, Some(&a)).unwrap();
    right.save(&project, Some(&b)).unwrap();
    assert_eq!(sound(&project).pages()[0].widgets.len(), 3);

    // One moves a widget to another page, the other one deletes that page.
    let mut both = sound(&project);
    let add_page = WorkspaceCommand::AddPage {
        id: "other".into(),
        name: "Other".into(),
    };
    both.apply(add_page).unwrap();
    right.save(&project, Some(&both)).unwrap();
    let mut left = right.clone();
    let mut moved = both.clone();
    moved
        .apply(WorkspaceCommand::MoveWidget {
            widget: "a".into(),
            page: "other".into(),
            tabs: "tabs".into(),
        })
        .unwrap();
    both.apply(WorkspaceCommand::RemovePage {
        page: "other".into(),
        discard_widgets: true,
    })
    .unwrap();
    left.save(&project, Some(&both)).unwrap();
    let error = right.save(&project, Some(&moved)).unwrap_err().to_string();
    assert!(error.contains("page other: conflicting"), "{error}");
    assert!(sound(&project).same_portable_layout(&both));
}

#[test]
fn the_same_place_changed_twice_is_a_conflict() {
    let place = |side, share| Place {
        beside: Some("w0".into()),
        side,
        share,
        ..first()
    };
    let widget = WidgetInstance {
        id: "w1".into(),
        kind: "test".into(),
        title: "Test".into(),
        configuration_version: 1,
        configuration: String::new(),
    };
    let file = |place| {
        let content = Content::Widget(widget.clone(), place);
        PageFile {
            root: "canexus/pages".into(),
            text: content.text(),
            content,
        }
    };
    let key = Key {
        page: "main".into(),
        file: "test-w1".into(),
    };
    let base = file(place(Side::Left, 300));
    let merge = |a: Place, b: Place| merge_file(&key, &base, &file(a), &file(b));
    let error = merge(place(Side::Right, 300), place(Side::Left, 400)).unwrap_err();
    assert!(error.to_string().contains("page.place"), "{error}");
    let same = place(Side::Top, 1);
    assert_eq!(
        merge(same.clone(), same.clone()).unwrap().content,
        file(same).content
    );
}

#[test]
fn file_names_are_readable_portable_and_unique() {
    let widget = |kind: &str, id: &str| WidgetInstance {
        id: id.into(),
        kind: kind.into(),
        title: "Test".into(),
        configuration_version: 1,
        configuration: String::new(),
    };
    let none = BTreeSet::new();
    let uuid = "5149205b-0cf0-4ad5-a2f3-9a8f4bd4f7b5";
    let name = file_name(&widget("builtin.xcp.array", uuid), &none);
    assert_eq!(name, "xcp-array-5149205b");
    let taken: BTreeSet<String> = [name].into();
    let long = file_name(&widget("builtin.xcp.array", uuid), &taken);
    assert_eq!(long, format!("xcp-array-{uuid}"));
    assert_eq!(file_name(&widget("Vendor.X", "A.b"), &none), "vendor-x-a-b");
    let taken: BTreeSet<String> = ["test-a".into(), "test-a-2".into()].into();
    assert_eq!(file_name(&widget("test", "A"), &taken), "test-a-3");
}

#[test]
fn partial_save_retry_preserves_external_page_and_exact_baseline() {
    let (_dir, project) = project();
    let a = "analysis";
    let b = "measurement";
    let c = "diagnostics";
    let d = "external";
    let original = WorkspaceDefinition::new(a.into(), vec![page(a, "A")]).unwrap();
    let mut store = PageStore::read(&project).unwrap();
    store.save(&project, Some(&original)).unwrap();
    let mut external = PageStore::read(&project).unwrap();
    let other = WorkspaceDefinition::new(a.into(), vec![page(a, "A"), page(d, "D")]).unwrap();
    external.save(&project, Some(&other)).unwrap();

    let draft = WorkspaceDefinition::new(
        a.into(),
        vec![page(a, "Renamed"), page(b, "B"), page(c, "C")],
    )
    .unwrap();
    let mut count = 0;
    let mut files = Vec::new();
    let error = store
        .save_with(
            &project,
            Some(&draft),
            &mut files,
            |project, folder, path, old, new| {
                count += 1;
                if count == 2 {
                    return Err(io::Error::other("injected write failure").into());
                }
                publish_text(project, folder, path, old, new)
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("partial page save"));
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].relative_path, "canexus/pages/analysis/page.toml");
    assert_eq!(files[0].result, Ok(ProjectFileAction::Updated));
    assert_eq!(
        files[1].relative_path,
        "canexus/pages/diagnostics/page.toml"
    );
    assert!(files[1].result.is_err());
    assert_eq!(store.files, PageStore::read(&project).unwrap().files);
    assert!(store.pending.is_some());
    assert!(store.save(&project, Some(&original)).is_err());

    store.save(&project, Some(&draft)).unwrap();
    let reopened = PageStore::read(&project).unwrap();
    assert_eq!(reopened.files.len(), 4);
    let name = |id: &str| reopened.files[&Key::head(id)].head().unwrap().name.clone();
    assert_eq!(name(d), "D");
    assert_eq!(name(a), "Renamed");
    assert!(store.pending.is_none());
}

#[test]
fn partial_rename_retry_merges_independent_external_edit() {
    let (dir, project) = project();
    let mut draft = WorkspaceDefinition::new(
        "analysis".into(),
        vec![page("analysis", "Analysis"), page("other", "Other")],
    )
    .unwrap();
    add(&mut draft, "w1", &mut Random(1));
    let mut store = PageStore::read(&project).unwrap();
    store.save(&project, Some(&draft)).unwrap();
    draft
        .apply(WorkspaceCommand::RenamePageFile {
            page: "analysis".into(),
            new_id: "renamed".into(),
        })
        .unwrap();
    let mut files = Vec::new();
    let error = store
        .save_with(
            &project,
            Some(&draft),
            &mut files,
            |project, folder, path, old, new| {
                if new.is_none() {
                    return Err(io::Error::other("injected delete failure").into());
                }
                publish_text(project, folder, path, old, new)
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("partial page save"));
    // Both folders are there; each widget is shown once.
    let (interrupted, problems) = PageStore::read(&project).unwrap().open().unwrap();
    let widgets = |model: &WorkspaceDefinition| -> usize {
        model.pages().iter().map(|page| page.widgets.len()).sum()
    };
    assert_eq!((widgets(&interrupted.unwrap()), problems.len()), (1, 1));
    let other = dir.path().join("canexus/pages/other/page.toml");
    let text = fs::read_to_string(&other).unwrap();
    fs::write(&other, format!("# independent edit\n{text}")).unwrap();

    store.save(&project, Some(&draft)).unwrap();
    assert!(sound(&project).same_portable_layout(&draft));
    assert!(!dir.path().join("canexus/pages/analysis").exists());
    let reopened = PageStore::read(&project).unwrap();
    assert!(reopened.files[&Key::head("other")]
        .text
        .starts_with("# independent edit\n"));
    assert!(store.pending.is_none());
}

#[test]
fn the_page_limit_never_makes_a_project_unreadable() {
    let (dir, project) = project();
    let pages = (0..MAX_WORKSPACE_PAGES)
        .map(|index| page(&format!("page-{index:02}"), "Page"))
        .collect();
    let mut draft = WorkspaceDefinition::new("page-00".into(), pages).unwrap();
    let mut store = PageStore::read(&project).unwrap();
    store.save(&project, Some(&draft)).unwrap();
    // A rename needs both names for a moment.
    draft
        .apply(WorkspaceCommand::RenamePageFile {
            page: "page-00".into(),
            new_id: "renamed".into(),
        })
        .unwrap();
    store.save(&project, Some(&draft)).unwrap();
    assert!(sound(&project).same_portable_layout(&draft));

    // Two branches together have too many pages.
    let folder = dir.path().join("canexus/pages/zz");
    fs::create_dir(&folder).unwrap();
    fs::write(
        folder.join("page.toml"),
        "schema_version = 1\nname = \"Z\"\n",
    )
    .unwrap();
    let mut store = PageStore::read(&project).unwrap();
    let (found, problems) = store.open().unwrap();
    assert_eq!(found.unwrap().pages().len(), MAX_WORKSPACE_PAGES);
    assert_eq!(problems.len(), 1);
    let error = store.save(&project, Some(&draft)).unwrap_err().to_string();
    assert!(error.contains("too many pages"), "{error}");
}

#[cfg(unix)]
#[test]
fn writer_lock_releases_with_an_inherited_descriptor_still_open() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("canexus.toml");
    let first = writer_lock(&project).unwrap();
    // A cloned descriptor shares the open file description, just like
    // a descriptor inherited by a child between fork and exec.
    let inherited = first.0.try_clone().unwrap();
    assert!(writer_lock(&project).is_err());
    drop(first);
    let second = writer_lock(&project).unwrap();
    drop(inherited);
    assert!(writer_lock(&project).is_err());
    drop(second);
    assert!(writer_lock(&project).is_ok());
}

#[test]
fn cooperating_writer_lock_refuses_second_writer() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("canexus.toml");
    let first = writer_lock(&project).unwrap();
    assert!(writer_lock(&project).is_err());
    drop(first);
    assert!(writer_lock(&project).is_ok());
}

/// Changes of one page by two people, merged by Git.
struct Repository {
    folder: tempfile::TempDir,
}

impl Repository {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let repository = Self { folder };
        assert!(repository.git(&["init", "-q"]));
        for (name, value) in [
            ("user.email", "test@example.invalid"),
            ("user.name", "Test"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
            ("gc.auto", "0"),
        ] {
            assert!(repository.git(&["config", name, value]));
        }
        let text = "schema_version = 1\n[project]\nname = 'ECU'\n";
        fs::write(repository.project(), text).unwrap();
        repository
    }

    fn project(&self) -> PathBuf {
        self.folder.path().join("canexus.toml")
    }

    fn git(&self, args: &[&str]) -> bool {
        let mut command = std::process::Command::new("git");
        let output = command.current_dir(&self.folder).args(args).output();
        output.unwrap().status.success()
    }

    fn commit(&self, draft: &WorkspaceDefinition) {
        let mut store = PageStore::read(&self.project()).unwrap();
        store.save(&self.project(), Some(draft)).unwrap();
        assert!(self.git(&["add", "-A"]));
        assert!(self.git(&["commit", "-q", "--allow-empty", "-m", "change"]));
    }

    /// The result of two changes of `base`, with the number of reported
    /// problems; `None` is a conflict.
    fn merge(
        &self,
        base: &WorkspaceDefinition,
        left: &WorkspaceDefinition,
        right: &WorkspaceDefinition,
    ) -> Option<(WorkspaceDefinition, usize)> {
        self.commit(base);
        assert!(self.git(&["tag", "-f", "base"]));
        self.commit(left);
        assert!(self.git(&["tag", "-f", "left"]));
        assert!(self.git(&["checkout", "-q", "--detach", "base"]));
        self.commit(right);
        if !self.git(&["merge", "-q", "--no-edit", "left"]) {
            assert!(self.git(&["merge", "--abort"]));
            return None;
        }
        let (model, problems) = PageStore::read(&self.project()).unwrap().open().unwrap();
        Some((model.unwrap(), problems.len()))
    }
}

/// REQ-GIT-021: limits for the conflicts of independent changes.
#[test]
fn few_layout_changes_of_two_people_conflict() {
    const PAIRS: usize = 40;
    type Edit = fn(&mut WorkspaceDefinition, &str, &mut Random);
    let dock: Edit = |draft, id, random| add(draft, id, random);
    let arrange: Edit = |draft, id, random| {
        let widgets = &draft.pages()[0].widgets;
        match random.next(4) {
            0 => add(draft, id, random),
            1 if widgets.len() > 1 => {
                let widget = widgets[random.next(widgets.len())].id.clone();
                let command = WorkspaceCommand::RemoveWidget { widget };
                draft.apply(command).unwrap();
            }
            _ => personal_edit(draft, random),
        }
    };
    let rename: Edit = |draft, id, random| {
        let widgets = &draft.pages()[0].widgets;
        let command = WorkspaceCommand::RenameWidget {
            widget: widgets[random.next(widgets.len())].id.clone(),
            title: id.into(),
        };
        draft.apply(command).unwrap();
    };
    let repository = Repository::new();
    let mut random = Random(21);
    for (name, left, right, limit) in [
        ("both dock a widget", dock, dock, 0),
        ("both change the layout", arrange, arrange, 10),
        ("one arranges, one changes a widget", arrange, rename, 4),
    ] {
        let (mut conflicts, mut reported) = (0, 0);
        for _ in 0..PAIRS {
            let mut base = start(&mut random);
            for id in ["x1", "x2", "x3"] {
                add(&mut base, id, &mut random);
            }
            let (mut a, mut b) = (base.clone(), base.clone());
            left(&mut a, "left", &mut random);
            right(&mut b, "right", &mut random);
            let Some((merged, problems)) = repository.merge(&base, &a, &b) else {
                conflicts += 1;
                continue;
            };
            reported += usize::from(problems > 0);
            // Nothing that one of them added or kept is lost.
            let has = |model: &WorkspaceDefinition, id: &str| {
                model.pages()[0].widgets.iter().any(|w| w.id == id)
            };
            for widget in a.pages()[0].widgets.iter().chain(&b.pages()[0].widgets) {
                let kept = has(&a, &widget.id) && has(&b, &widget.id);
                let new = !has(&base, &widget.id);
                assert_eq!(has(&merged, &widget.id), kept || new, "{name}");
            }
        }
        println!("{name}: {conflicts} conflicts, {reported} reported of {PAIRS}");
        assert!(
            conflicts <= limit,
            "{name}: {conflicts} of {PAIRS} conflict"
        );
    }
}
