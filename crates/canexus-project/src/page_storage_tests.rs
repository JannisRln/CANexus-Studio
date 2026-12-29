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
    assert!(error.ends_with("canexus/pages/other"), "{error}");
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
    let choices = ConflictChoices::default();
    let merge = |a: Place, b: Place| {
        let mut resolver = Resolver::new(&choices);
        let merged = merge_file(&key, &base, &file(a), &file(b), None, &mut resolver)?;
        resolver.finish().map(|()| merged)
    };
    let error = merge(place(Side::Right, 300), place(Side::Left, 400)).unwrap_err();
    assert!(error.to_string().ends_with(": place"), "{error}");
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

/// Objects of a widget in files of their own.
mod objects {
    use super::*;

    const ENGINE: &str = r#"{"name": "Engine", "pass": [{"id": "0x100"}, {"id": "0x200"}]}"#;

    fn configuration(objects: &[(&str, &str)]) -> String {
        let objects: Vec<_> = objects
            .iter()
            .map(|(name, text)| format!(r#""{name}": {text}"#))
            .collect();
        format!(
            r#"{{"fixed": true, "objects": {{"filters": {{{}}}}}}}"#,
            objects.join(", ")
        )
    }

    fn workspace(widgets: &[(&str, String)]) -> WorkspaceDefinition {
        let mut page = page("main", "Main");
        for (id, configuration) in widgets {
            page.widgets.push(WidgetInstance {
                id: (*id).into(),
                kind: "builtin.trace".into(),
                title: (*id).to_uppercase(),
                configuration_version: 1,
                configuration: configuration.clone(),
            });
        }
        let places = page
            .widgets
            .iter()
            .map(|widget| {
                let lead = page.widgets[0].id.clone();
                let beside = (lead != widget.id).then_some(lead);
                let place = Place {
                    beside,
                    side: Side::Tab,
                    ..first()
                };
                (widget.id.clone(), place)
            })
            .collect();
        places::decode(&mut page, &places);
        WorkspaceDefinition::new("main".into(), vec![page]).unwrap()
    }

    fn names(workspace: &WorkspaceDefinition, widget: usize) -> Vec<String> {
        let widget = &workspace.pages()[0].widgets[widget];
        let split = widget_objects::split(&widget.configuration).unwrap();
        split.map_or_else(Vec::new, |(_, objects)| objects.into_keys().collect())
    }

    fn problems(project: &Path) -> Vec<Diagnostic> {
        PageStore::read(project).unwrap().open().unwrap().1
    }

    #[test]
    fn a_file_with_conflict_markers_is_named() {
        let (dir, project) = project();
        let mut store = PageStore::read(&project).unwrap();
        let start = workspace(&[("a", configuration(&[("engine-1", ENGINE)]))]);
        store.save(&project, Some(&start)).unwrap();
        let file = dir
            .path()
            .join("canexus/pages/main/trace-a/filters/engine-1.toml");
        let text = fs::read_to_string(&file).unwrap();
        let text = text.replace("pass", "<<<<<<< HEAD\npass");
        fs::write(&file, &text).unwrap();
        let error = PageStore::read(&project).err().unwrap().to_string();
        assert!(error.contains("engine-1.toml"), "{error}");
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn an_object_is_a_file_that_only_its_own_change_touches() {
        let (dir, project) = project();
        let folder = dir.path().join("canexus/pages/main");
        let mut store = PageStore::read(&project).unwrap();
        let start = workspace(&[
            ("a", configuration(&[("engine-1", ENGINE)])),
            ("b", "{}".into()),
        ]);
        store.save(&project, Some(&start)).unwrap();
        assert!(same_content(&sound(&project), &start));
        let engine = folder.join("trace-a/filters/engine-1.toml");
        let text = fs::read_to_string(&engine).unwrap();
        assert!(text.contains("name = \"Engine\"\n\npass = [\n  { id = \"0x100\" },\n"));
        assert!(!fs::read_to_string(folder.join("trace-a.toml"))
            .unwrap()
            .contains("Engine"));
        assert_eq!(
            store.save(&project, Some(&start)).unwrap(),
            WorkspaceSaveOutcome::Unchanged
        );

        // A comment stays when a neighbouring line is added.
        let commented = text.replace(
            "  { id = \"0x200\" },",
            "  # Gearbox\n  { id = \"0x200\" },",
        );
        fs::write(&engine, &commented).unwrap();
        let mut store = PageStore::read(&project).unwrap();
        let more = ENGINE.replace(r#"{"id": "0x200"}"#, r#"{"id": "0x150"}, {"id": "0x200"}"#);
        let before = store.clone();
        let next = workspace(&[
            ("a", configuration(&[("engine-1", &more)])),
            ("b", "{}".into()),
        ]);
        store.save(&project, Some(&next)).unwrap();
        assert_eq!(changed(&before, &store), 1);
        assert_eq!(
            fs::read_to_string(&engine).unwrap(),
            commented.replace("  # Gearbox", "  { id = \"0x150\" },\n  # Gearbox")
        );

        // Without its last object the widget has no folder, without the
        // widget there are no objects.
        let none = workspace(&[("a", configuration(&[])), ("b", "{}".into())]);
        store.save(&project, Some(&none)).unwrap();
        assert!(!folder.join("trace-a").exists());
        store.save(&project, Some(&start)).unwrap();
        store
            .save(&project, Some(&workspace(&[("b", "{}".into())])))
            .unwrap();
        assert!(!folder.join("trace-a").exists() && folder.join("trace-b.toml").exists());
        assert!(problems(&project).is_empty());
    }

    #[test]
    fn a_copied_file_belongs_to_the_widget_of_its_folder() {
        let (dir, project) = project();
        let folder = dir.path().join("canexus/pages/main");
        let mut store = PageStore::read(&project).unwrap();
        let start = workspace(&[
            ("a", configuration(&[("engine-1", ENGINE)])),
            ("b", "{\"fixed\": true}".into()),
        ]);
        store.save(&project, Some(&start)).unwrap();
        fs::create_dir_all(folder.join("trace-b/filters")).unwrap();
        let engine = folder.join("trace-a/filters/engine-1.toml");
        for copy in [
            "trace-b/filters/engine-1.toml",
            "trace-a/filters/Kopie (2).toml",
        ] {
            fs::copy(&engine, folder.join(copy)).unwrap();
        }
        let opened = sound(&project);
        assert_eq!(names(&opened, 0), ["filters/Kopie (2)", "filters/engine-1"]);
        assert_eq!(names(&opened, 1), ["filters/engine-1"]);
        // Opening and saving again changes no file.
        let mut store = PageStore::read(&project).unwrap();
        assert_eq!(
            store.save(&project, Some(&opened)).unwrap(),
            WorkspaceSaveOutcome::Unchanged
        );
    }

    #[test]
    fn files_without_a_widget_are_reported_and_kept() {
        let (dir, project) = project();
        let folder = dir.path().join("canexus/pages/main");
        let mut store = PageStore::read(&project).unwrap();
        let start = workspace(&[
            ("a", configuration(&[("engine-1", ENGINE)])),
            ("b", "{}".into()),
        ]);
        store.save(&project, Some(&start)).unwrap();
        // The widget was deleted on one branch, its object changed on another.
        fs::remove_file(folder.join("trace-a.toml")).unwrap();
        // A colon is no file name on Windows.
        if cfg!(unix) {
            fs::create_dir_all(folder.join("trace-b/filters")).unwrap();
            fs::write(folder.join("trace-b/filters/a:b.toml"), "x").unwrap();
        }
        let found = problems(&project);
        // The place of the other widget was beside the deleted one.
        assert_eq!(found.len(), if cfg!(unix) { 3 } else { 2 }, "{found:?}");
        let mut store = PageStore::read(&project).unwrap();
        let mut draft = model(&store);
        let mut pages = draft.pages().to_vec();
        pages[0].name = "New".into();
        draft = draft.replace_layout("main".into(), pages).unwrap();
        store.save(&project, Some(&draft)).unwrap();
        assert!(folder.join("trace-a/filters/engine-1.toml").exists());
        // Only leftovers of a page.
        fs::remove_file(folder.join("trace-b.toml")).unwrap();
        fs::remove_file(folder.join("page.toml")).unwrap();
        assert!(PageStore::read(&project)
            .unwrap()
            .model()
            .unwrap()
            .is_none());
        assert!(!problems(&project).is_empty());
    }

    #[test]
    fn two_sessions_change_different_objects() {
        let (_dir, project) = project();
        let mut one = PageStore::read(&project).unwrap();
        let start = |a: &[(&str, &str)]| workspace(&[("a", configuration(a)), ("b", "{}".into())]);
        one.save(&project, Some(&start(&[("engine-1", ENGINE)])))
            .unwrap();
        let mut two = one.clone();
        let renamed = ENGINE.replace("Engine", "Motor");
        one.save(&project, Some(&start(&[("engine-1", &renamed)])))
            .unwrap();
        two.save(
            &project,
            Some(&start(&[("engine-1", ENGINE), ("brake-2", ENGINE)])),
        )
        .unwrap();
        let both = sound(&project);
        assert_eq!(names(&both, 0), ["filters/brake-2", "filters/engine-1"]);
        assert!(both.pages()[0].widgets[0].configuration.contains("Motor"));
        // One deletes the widget, the other adds an object to it.
        let mut three = two.clone();
        two.save(&project, Some(&workspace(&[("b", "{}".into())])))
            .unwrap();
        // The widget is kept or dropped with all its objects.
        let draft = start(&[("engine-1", &renamed), ("brake-2", ENGINE), ("c", ENGINE)]);
        let Err(WorkspaceSaveError::Conflicts(found)) = three.save(&project, Some(&draft)) else {
            panic!("no conflict");
        };
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, "canexus/pages/main/trace-a.toml");
        assert_eq!(found[0].disk, None);
        for (keep, widgets) in [(Keep::Disk, 1), (Keep::Mine, 2)] {
            let mut choices = ConflictChoices::default();
            choices.choose(found[0].clone(), keep);
            let mut session = three.clone();
            session.resolve(choices);
            session.save(&project, Some(&draft)).unwrap();
            // The other widget has taken the place in the meantime.
            let saved = model(&PageStore::read(&project).unwrap());
            assert_eq!(saved.pages()[0].widgets.len(), widgets);
            if keep == Keep::Mine {
                assert_eq!(names(&saved, 0).len(), 3);
            }
        }
    }

    #[test]
    fn an_interrupted_save_is_a_valid_project() {
        let (_dir, project) = project();
        let empty = PageStore::read(&project).unwrap();
        let full = workspace(&[
            (
                "a",
                configuration(&[("engine-1", ENGINE), ("brake-2", ENGINE)]),
            ),
            ("b", "{}".into()),
        ]);
        let less = workspace(&[("b", "{}".into())]);
        let steps = |from: &PageStore, to: &WorkspaceDefinition| {
            for stop in 0.. {
                // Saving the old state again may write a place differently.
                let mut store = PageStore::read(&project).unwrap();
                let mut count = 0;
                let result = store.save_with(
                    &project,
                    Some(to),
                    &mut Vec::new(),
                    |project, folder, path, old, next| {
                        count += 1;
                        if count > stop {
                            return Err(WorkspaceSaveError::Conflict);
                        }
                        publish_text(project, folder, path, old, next)
                    },
                );
                assert!(problems(&project).is_empty(), "stop after {stop}");
                if result.is_ok() {
                    return store;
                }
                store
                    .save(&project, Some(to))
                    .unwrap_or_else(|error| panic!("retry after {stop}: {error}"));
                assert!(same_content(&sound(&project), to));
                store
                    .save(&project, from.model().unwrap().as_ref())
                    .unwrap();
            }
            unreachable!()
        };
        let store = steps(&empty, &full);
        steps(&store, &less);
    }
}

fn events(events: &[(i64, &str)]) -> String {
    let entry =
        |(id, name): &(i64, &str)| format!("\n[[daq.events]]\nid = {id}\nname = \"{name}\"\n");
    events.iter().map(entry).collect()
}

/// The text after the event channels of `[daq]` were replaced.
fn with_events(text: &str, list: &[(i64, &str)]) -> String {
    let before: Table = text.parse().unwrap();
    let mut after = before.clone();
    let list: Table = events(list).parse().unwrap();
    let list = list["daq"]["events"].clone();
    let daq = after["daq"].as_table_mut().unwrap();
    daq.insert("events".into(), list);
    let generated = parse_edit(&toml::to_string(&after).unwrap()).unwrap();
    let mut document = parse_edit(text).unwrap();
    patch_table(document.as_table_mut(), &generated, &before, &after);
    let edited = document.to_string();
    assert_eq!(edited.parse::<Table>().unwrap(), after, "{edited}");
    edited
}

#[test]
fn new_and_replaced_tables_stand_together_at_their_place() {
    let head = "id = \"ecu\"\n\n[transport]\nchannel = \"a\"\n\n\
                # Measuring.\n[daq]\nstart = \"manual\"\n";
    let ranges = "\n# Writing.\n[[daq.ranges]]\nlength = 1\n";
    let rates = "\n[daq.rates]\nspeed = 1\n";
    let (fast, slow) = ((2, "1 ms"), (1, "10 ms"));

    // The first ones come behind the other DAQ settings.
    let plain = format!("{head}{ranges}");
    assert_eq!(
        with_events(&plain, &[fast, slow]),
        format!("{plain}{}", events(&[fast, slow]))
    );
    // Later ones stand where the old ones did; known ones keep comments.
    let slow = format!("\n# The slow one.{}", events(&[slow]));
    let old = format!("{head}{}{slow}{ranges}{rates}", events(&[(0, "a")]));
    assert_eq!(
        with_events(&old, &[fast, (1, "10 ms")]),
        format!("{head}{}{slow}{ranges}{rates}", events(&[fast]))
    );
}
