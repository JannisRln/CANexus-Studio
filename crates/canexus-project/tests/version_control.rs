//! Two people change the same project file on separate branches and merge
//! them with Git (REQ-GIT-003, REQ-GIT-008).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use canexus_core::xcp::metadata::SymbolKey;
use canexus_project::{
    load, measurement_lists,
    objects::{Catalog, ObjectEdit, ObjectId},
    widget_payload, ChannelDefinition, ChannelKind, DockAxis, DockNode, ProjectSaveDraft,
    WidgetInstance, WorkspaceCommand, WorkspaceDefinition, WorkspaceEdit, WorkspacePage,
};
use toml::Table;

const ROOT: &str = concat!(
    "schema_version = 1\n[project]\nname = \"ECU\" # keep\n",
    "[resources]\ndbc = [\n    \"base.dbc\", # vehicle\n] # library\n",
    "scripts = [\n    \"base.py\",\n]\n",
    "[channels.can1]\ntype = \"can\"\nbitrate = 500000\ndbc = [\n    \"base.dbc\",\n]\n",
    "[channels.can2]\ntype = \"can\"\nbitrate = 500000\n",
);
/// The file of the only widget.
const PAGE: &str = "canexus/pages/main/trace-trace-1.toml";
const VIEW: &str = concat!(
    r#"{"fixed":false,"columns":{"time":true,"width":90.5,"order":["id","data"]},"base":"hex","#,
    r#""note":"it's \"quoted\" \\ ü","list":[{"root":"a","steps":[{"name":"x"}]},{"root":"b"},{"root":"c"}]}"#
);

fn view(text: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    widget_payload::encode(&value).unwrap()
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap()
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = run(root, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        Self::with_line_ends("\n")
    }

    fn with_line_ends(end: &str) -> Self {
        let project = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let root = project.dir.path();
        fs::write(project.manifest(), ROOT).unwrap();
        for file in [
            "base.dbc",
            "left.dbc",
            "right.dbc",
            "base.py",
            "left.py",
            "right.py",
        ] {
            fs::write(root.join(file), "").unwrap();
        }
        let widget = WidgetInstance {
            id: "trace-1".into(),
            kind: "builtin.trace".into(),
            title: "Trace".into(),
            configuration_version: 1,
            configuration: view(VIEW),
        };
        let page = WorkspacePage {
            id: "main".into(),
            name: "Main".into(),
            floating: false,
            root: Some("root".into()),
            nodes: vec![DockNode::Tabs {
                id: "root".into(),
                widgets: vec![widget.id.clone()],
                active: 0,
            }],
            widgets: vec![widget],
            floating_groups: vec![],
            minimized: vec![],
            anchors: vec![],
        };
        WorkspaceEdit::open(&project.manifest())
            .unwrap()
            .save(Some(
                &WorkspaceDefinition::new("main".into(), vec![page]).unwrap(),
            ))
            .unwrap();
        for file in ["canexus.toml", PAGE] {
            let text = fs::read_to_string(root.join(file)).unwrap();
            fs::write(root.join(file), text.replace('\n', end)).unwrap();
        }
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "core.autocrlf", "false"]);
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "base"]);
        project
    }

    fn manifest(&self) -> PathBuf {
        self.dir.path().join("canexus.toml")
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.dir.path().join(file)).unwrap()
    }

    /// Text of the widget configuration as opened by the application.
    fn configuration(&self) -> String {
        let workspace = load(&self.manifest())
            .unwrap()
            .definition
            .workspace
            .unwrap();
        workspace.pages()[0].widgets[0].configuration.clone()
    }

    fn configure(&self, editor: &mut WorkspaceEdit, from: &str, to: &str) -> Result<(), String> {
        let (active, mut pages) = editor.workspace().unwrap().clone().into_parts();
        let text = &mut pages[0].widgets[0].configuration;
        assert!(text.contains(from), "{text}");
        *text = text.replacen(from, to, 1);
        editor
            .save(Some(&WorkspaceDefinition::new(active, pages).unwrap()))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn edit(&self, change: impl FnOnce(&mut ProjectSaveDraft)) {
        let mut editor = WorkspaceEdit::open(&self.manifest()).unwrap();
        let mut draft = editor.saved_draft().unwrap();
        change(&mut draft);
        editor.save_project(&draft).unwrap().pages.unwrap();
    }

    /// Applies each change on its own branch and merges them.
    fn merge(&self, left: impl FnOnce(&Self), right: impl FnOnce(&Self)) -> Output {
        let root = self.dir.path();
        git(root, &["checkout", "-b", "left"]);
        left(self);
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "left"]);
        git(root, &["checkout", "-b", "right", "main"]);
        right(self);
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "right"]);
        run(root, &["merge", "--no-edit", "left"])
    }

    /// Added and removed lines of the working tree.
    fn changed_lines(&self) -> Vec<String> {
        git(self.dir.path(), &["diff", "-U0"])
            .lines()
            .filter(|line| line.starts_with(['+', '-']))
            .filter(|line| !line.starts_with("+++") && !line.starts_with("---"))
            .map(|line| line.trim_end_matches('\r').to_owned())
            .collect()
    }
}

fn set(from: &'static str, to: &'static str) -> impl FnOnce(&Project) {
    move |project| {
        let mut editor = WorkspaceEdit::open(&project.manifest()).unwrap();
        project.configure(&mut editor, from, to).unwrap();
    }
}

#[test]
fn independent_settings_of_one_widget_merge() {
    let project = Project::new();
    let output = project.merge(
        set("\"width\": 90.5", "\"width\": 120.0"),
        set("\"base\": \"hex\"", "\"base\": \"dec\""),
    );
    assert!(output.status.success(), "{}", project.read(PAGE));
    let text = project.configuration();
    assert!(text.contains("\"width\": 120.0"), "{text}");
    assert!(text.contains("\"base\": \"dec\""), "{text}");
}

#[test]
fn a_changed_setting_is_one_changed_line_without_escapes() {
    for end in ["\n", "\r\n"] {
        let project = Project::with_line_ends(end);
        assert!(project.read(PAGE).contains(r#""it's \"quoted\" \\ ü""#));
        assert_eq!(project.configuration(), view(VIEW));
        set("\"width\": 90.5", "\"width\": 120.0")(&project);
        let changed = project.changed_lines();
        assert_eq!(changed.len(), 2, "{end:?}: {changed:?}");
        assert!(changed[1].contains("\"width\": 120.0"), "{changed:?}");
        let text = project.read(PAGE);
        assert_eq!(text.matches('\n').count(), text.matches(end).count());
    }
}

#[test]
fn a_removed_list_entry_is_one_removed_line() {
    let project = Project::new();
    let entry = "    {\"root\": \"b\"},\n";
    set(entry, "")(&project);
    assert_eq!(project.changed_lines(), ["-    {\"root\": \"b\"},"]);
}

#[test]
fn two_sessions_on_one_checkout_combine_independent_settings_only() {
    let project = Project::new();
    let open = || WorkspaceEdit::open(&project.manifest()).unwrap();
    let (mut left, mut right, mut late) = (open(), open(), open());
    project
        .configure(&mut left, "\"width\": 90.5", "\"width\": 120.0")
        .unwrap();
    project
        .configure(&mut right, "\"base\": \"hex\"", "\"base\": \"dec\"")
        .unwrap();
    let text = project.configuration();
    assert!(text.contains("\"width\": 120.0") && text.contains("\"base\": \"dec\""));
    let error = project
        .configure(&mut late, "\"width\": 90.5", "\"width\": 60.0")
        .unwrap_err();
    assert!(error.contains("columns.width"), "{error}");
    assert_eq!(project.configuration(), text);
}

#[test]
fn a_channel_edit_keeps_windows_line_endings_of_the_manifest() {
    let project = Project::with_line_ends("\r\n");
    project.edit(|draft| {
        let channels = draft.channels.as_mut().unwrap();
        channels.get_mut("can1").unwrap().bitrate = 250_000;
    });
    assert_eq!(
        project.changed_lines(),
        ["-bitrate = 500000", "+bitrate = 250000"]
    );
    project.edit(|draft| {
        let dbcs = draft.dbcs.as_mut().unwrap();
        dbcs.library.push("left.dbc".into());
        dbcs.assign("can2", "left.dbc");
        draft.scripts = Some(vec!["base.py".into(), "left.py".into()]);
    });
    let text = project.read("canexus.toml");
    assert_eq!(text.matches('\n').count(), text.matches("\r\n").count());
}

#[test]
fn added_files_are_lines_of_their_own() {
    let add = |name: &'static str| {
        move |project: &Project| {
            project.edit(|draft| {
                let dbcs = draft.dbcs.as_mut().unwrap();
                dbcs.library.push(format!("{name}.dbc"));
                dbcs.assign("can1", &format!("{name}.dbc"));
            });
        }
    };
    let project = Project::new();
    let output = project.merge(add("left"), add("right"));
    // Both add at the same place: Git asks, and keeping both sides is valid.
    assert!(!output.status.success());
    let text = project.read("canexus.toml");
    let resolved: String = text
        .lines()
        .filter(|line| {
            !["<<<<<<<", "=======", ">>>>>>>"]
                .iter()
                .any(|marker| line.starts_with(marker))
        })
        .map(|line| format!("{line}\n"))
        .collect();
    assert!(resolved.contains("    \"base.dbc\", # vehicle\n    \"right.dbc\",\n"));
    assert!(resolved.contains("] # library\n"), "{resolved}");
    fs::write(project.manifest(), resolved).unwrap();
    let loaded = load(&project.manifest()).unwrap();
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    let dbcs = loaded.definition.dbcs();
    let all = ["base.dbc", "right.dbc", "left.dbc"];
    assert_eq!(dbcs.library, all);
    assert_eq!(dbcs.assignments["can1"], all);
}

#[test]
fn an_added_script_is_one_added_line() {
    let project = Project::new();
    project.edit(|draft| draft.scripts.as_mut().unwrap().push("left.py".into()));
    assert_eq!(project.changed_lines(), ["+    \"left.py\","]);
}

#[test]
fn an_unchanged_list_keeps_its_form() {
    let project = Project::new();
    project.edit(|draft| draft.dbcs.as_mut().unwrap().assign("can2", "base.dbc"));
    assert_eq!(
        project.changed_lines(),
        ["+dbc = [", "+    \"base.dbc\",", "+]"]
    );
}

/// Docks a widget beside the group of `peer`. All nodes are numbered anew,
/// as the desktop does on every capture.
fn dock(project: &Project, id: &str, peer: &str) {
    project.edit(|draft| {
        let (active, mut pages) = draft.workspace.take().unwrap().into_parts();
        let page = &mut pages[0];
        let mut widget = page.widgets[0].clone();
        widget.id = id.into();
        page.widgets.push(widget);
        let group = page
            .nodes
            .iter()
            .position(|node| matches!(node, DockNode::Tabs { widgets, .. } if widgets[0] == peer))
            .unwrap();
        let mut old = page.nodes[group].clone();
        let DockNode::Tabs { id: name, .. } = &mut old else {
            unreachable!()
        };
        let place = std::mem::replace(name, "old".into());
        page.nodes[group] = DockNode::Split {
            id: place,
            axis: DockAxis::Vertical,
            ratio_per_mille: 500,
            first: "old".into(),
            second: "new".into(),
        };
        page.nodes.push(old);
        page.nodes.push(DockNode::Tabs {
            id: "new".into(),
            widgets: vec![id.into()],
            active: 0,
        });
        let names: Vec<String> = page.nodes.iter().map(|node| node.id().into()).collect();
        let rename = |id: &mut String| {
            let index = names.iter().position(|name| name == id).unwrap();
            *id = format!("node-{index}");
        };
        for node in &mut page.nodes {
            match node {
                DockNode::Tabs { id, .. } => rename(id),
                DockNode::Split {
                    id, first, second, ..
                } => [id, first, second].into_iter().for_each(rename),
            }
        }
        page.root.iter_mut().for_each(rename);
        draft.workspace = Some(WorkspaceDefinition::new(active, pages).unwrap());
    });
}

/// The page as opened, without any reported problem.
fn page(project: &Project) -> WorkspacePage {
    let loaded = load(&project.manifest()).unwrap();
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    loaded.definition.workspace.unwrap().pages()[0].clone()
}

#[test]
fn a_docked_widget_is_one_new_file() {
    let project = Project::new();
    dock(&project, "f-plot", "trace-1");
    assert!(project.changed_lines().is_empty());
    let status = git(project.dir.path(), &["status", "--short"]);
    assert_eq!(status, "?? canexus/pages/main/trace-f-plot.toml\n");
}

#[test]
fn widgets_docked_by_two_people_merge() {
    for (left, right) in [("trace-1", "p-values"), ("trace-1", "trace-1")] {
        let project = Project::new();
        dock(&project, "f-plot", "trace-1");
        dock(&project, "p-values", "f-plot");
        git(project.dir.path(), &["add", "-A"]);
        git(project.dir.path(), &["commit", "-m", "layout"]);
        let output = project.merge(
            |project| dock(project, "a-left", left),
            |project| dock(project, "k-right", right),
        );
        assert!(output.status.success(), "{output:?}");
        let page = page(&project);
        assert_eq!(page.widgets.len(), 5);
        if left == right {
            continue;
        }
        // Each new widget is beside the one it was docked to.
        let group = |widget: &str| {
            let holds = |node: &&DockNode| matches!(node, DockNode::Tabs { widgets, .. } if widgets[0] == widget);
            page.nodes.iter().find(holds).unwrap().id().to_owned()
        };
        for (peer, added) in [("trace-1", "a-left"), ("p-values", "k-right")] {
            let (peer, added) = (group(peer), group(added));
            assert!(page.nodes.iter().any(|node| matches!(
                node,
                DockNode::Split { first, second, .. } if *first == peer && *second == added
            )));
        }
    }
}

fn change_page(project: &Project, change: impl FnOnce(&mut WorkspaceDefinition)) {
    project.edit(|draft| change(draft.workspace.as_mut().unwrap()));
}

/// REQ-GIT-017.
#[test]
fn contradictions_after_a_merge_are_shown_and_reported() {
    let project = Project::new();
    dock(&project, "f-plot", "trace-1");
    for id in ["b", "c"] {
        change_page(&project, |model| {
            let command = WorkspaceCommand::AddPage {
                id: id.into(),
                name: id.into(),
            };
            model.apply(command).unwrap();
        });
    }
    let root = project.dir.path();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "pages"]);
    let send = |page: &'static str| {
        move |project: &Project| {
            change_page(project, |model| {
                let command = WorkspaceCommand::MoveWidget {
                    widget: "f-plot".into(),
                    page: page.into(),
                    tabs: "tabs".into(),
                };
                model.apply(command).unwrap();
            });
        }
    };
    // Both move the widget, each to another page. Git asks where a renamed
    // file belongs and keeps both.
    let output = project.merge(send("b"), send("c"));
    assert!(!output.status.success());
    let loaded = load(&project.manifest()).unwrap();
    let text: Vec<String> = loaded.diagnostics.iter().map(ToString::to_string).collect();
    assert_eq!(text.len(), 1, "{text:?}");
    assert!(text[0].contains("is not shown: the same widget is on page b"));
    // Deleting it removes both files.
    change_page(&project, |model| {
        let widget = "f-plot".into();
        model
            .apply(WorkspaceCommand::RemoveWidget { widget })
            .unwrap();
    });
    assert!(load(&project.manifest()).unwrap().diagnostics.is_empty());
    assert!(!root.join("canexus/pages/c/trace-f-plot.toml").exists());
}

#[test]
fn a_widget_beside_a_deleted_one_stays() {
    let project = Project::new();
    dock(&project, "f-plot", "trace-1");
    git(project.dir.path(), &["add", "-A"]);
    git(project.dir.path(), &["commit", "-m", "plot"]);
    let output = project.merge(
        |project| {
            change_page(project, |model| {
                let widget = "f-plot".into();
                model
                    .apply(WorkspaceCommand::RemoveWidget { widget })
                    .unwrap();
            });
        },
        |project| dock(project, "k-values", "f-plot"),
    );
    assert!(output.status.success(), "{output:?}");
    let loaded = load(&project.manifest()).unwrap();
    assert_eq!(loaded.diagnostics.len(), 1, "{:?}", loaded.diagnostics);
    let mut model = loaded.definition.workspace.unwrap();
    assert_eq!(model.pages()[0].widgets.len(), 2);
    // The next layout change of the page repairs the file.
    model
        .apply(WorkspaceCommand::MinimizeWidget {
            widget: "trace-1".into(),
        })
        .unwrap();
    project.edit(|draft| draft.workspace = Some(model));
    page(&project);
}

#[test]
fn channels_added_at_different_places_merge() {
    let add = |name: &'static str| {
        move |project: &Project| {
            project.edit(|draft| {
                let channel = ChannelDefinition {
                    kind: ChannelKind::Can,
                    bitrate: 250_000,
                    data_bitrate: None,
                };
                draft
                    .channels
                    .as_mut()
                    .unwrap()
                    .insert(name.into(), channel);
            });
        }
    };
    let project = Project::new();
    let output = project.merge(add("body"), add("powertrain"));
    let text = project.read("canexus.toml");
    assert!(output.status.success(), "{text}");
    let loaded = load(&project.manifest()).unwrap();
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    let names: Vec<_> = loaded.definition.channels.keys().collect();
    assert_eq!(names, ["body", "can1", "can2", "powertrain"]);
    assert!(text.find("[channels.body]").unwrap() < text.find("[channels.can1]").unwrap());
}

const LIST: &str = "canexus/measurements/idle.toml";

/// Changes the measurement lists like the desktop does.
fn lists(project: &Project, change: impl FnOnce(&Catalog) -> (ObjectId, Table)) {
    let mut edit = ObjectEdit::shared(&project.manifest()).unwrap();
    let (id, table) = change(edit.baseline());
    edit.stage(id, Some(table)).unwrap();
    edit.save().unwrap();
}

fn variable(path: &str) -> SymbolKey {
    measurement_lists::variable(path, &toml::Value::Boolean(true)).unwrap()
}

fn listed(project: &Project) -> Vec<(String, Vec<String>)> {
    let loaded = load(&project.manifest()).unwrap();
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    measurement_lists::read(&loaded.objects)
        .into_iter()
        .map(|list| (list.name, list.signals.into_keys().collect()))
        .collect()
}

#[test]
fn measurement_lists_of_two_people_merge() {
    let project = Project::new();
    let root = project.dir.path();
    fs::create_dir_all(root.join("canexus/ecus")).unwrap();
    fs::write(
        root.join("canexus/ecus/engine.toml"),
        "schema_version = 1\nid = \"engine\"\n",
    )
    .unwrap();
    lists(&project, |catalog| {
        let (id, mut table) = measurement_lists::create(catalog, "Idle", "engine").unwrap();
        let base = ["b_speed", "m_load", "t_oil"].map(variable);
        measurement_lists::add(&mut table, &base).unwrap();
        (id, table)
    });
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "list"]);
    let add = |path: &'static str, own: &'static str| {
        move |project: &Project| {
            lists(project, |catalog| {
                let (id, mut table) = measurement_lists::stored(catalog, "idle").unwrap();
                measurement_lists::add(&mut table, &[variable(path)]).unwrap();
                (id, table)
            });
            assert_eq!(project.changed_lines(), [format!("+{path} = true")]);
            lists(project, |catalog| {
                let (id, mut table) = measurement_lists::create(catalog, own, "engine").unwrap();
                measurement_lists::add(&mut table, &[variable(path)]).unwrap();
                (id, table)
            });
        }
    };
    let output = project.merge(add("a_first", "Boost"), add("p_rail", "Cold start"));
    assert!(output.status.success(), "{}", project.read(LIST));
    let names = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
    assert_eq!(
        listed(&project),
        [
            ("Boost".to_owned(), names(&["a_first"])),
            ("Cold start".to_owned(), names(&["p_rail"])),
            (
                "Idle".to_owned(),
                names(&["a_first", "b_speed", "m_load", "p_rail", "t_oil"])
            ),
        ]
    );
}
