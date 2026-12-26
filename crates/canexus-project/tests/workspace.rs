use canexus_project::{
    parse_definition, DockAxis, DockNode, FloatingGroup, WidgetInstance, WorkspaceDefinition,
    WorkspacePage,
};

const PROJECT: &str = "schema_version = 1\n[project]\nname = \"ECU\"\n";

const PAGE_A: &str = "engine";
const PAGE_B: &str = "diagnostics";

fn portable_page(mut page: WorkspacePage, id: &str) -> WorkspacePage {
    page.id = id.into();
    page
}

fn widget(id: &str, kind: &str, configuration: &str) -> WidgetInstance {
    WidgetInstance {
        id: id.into(),
        kind: kind.into(),
        title: id.into(),
        configuration_version: 1,
        configuration: configuration.into(),
    }
}

fn page() -> WorkspacePage {
    WorkspacePage {
        id: "analysis".into(),
        name: "Analysis".into(),
        floating: false,
        root: Some("split".into()),
        widgets: vec![
            widget("trace-a", "builtin.trace", "channel = \"CAN1\""),
            widget("trace-b", "builtin.trace", "channel = \"CAN2\""),
            widget("monitor", "builtin.canopen", ""),
            widget("custom", "vendor.unknown", "value = \"ä\""),
        ],
        nodes: vec![
            DockNode::Split {
                id: "split".into(),
                axis: DockAxis::Horizontal,
                ratio_per_mille: 600,
                first: "left".into(),
                second: "right".into(),
            },
            DockNode::Tabs {
                id: "left".into(),
                widgets: vec!["trace-a".into(), "trace-b".into()],
                active: 1,
            },
            DockNode::Tabs {
                id: "right".into(),
                widgets: vec!["monitor".into()],
                active: 0,
            },
            DockNode::Tabs {
                id: "detached".into(),
                widgets: vec!["custom".into()],
                active: 0,
            },
        ],
        floating_groups: vec![FloatingGroup {
            root: "detached".into(),
            width: 800,
            height: 600,
        }],
        minimized: Vec::new(),
        anchors: Vec::new(),
    }
}

fn calibration() -> WorkspacePage {
    WorkspacePage {
        id: "calibration".into(),
        name: "XCP calibration".into(),
        floating: true,
        root: Some("tabs".into()),
        widgets: vec![widget("xcp-a", "builtin.xcp.calibration", "")],
        nodes: vec![DockNode::Tabs {
            id: "tabs".into(),
            widgets: vec!["xcp-a".into()],
            active: 0,
        }],
        floating_groups: Vec::new(),
        minimized: Vec::new(),
        anchors: Vec::new(),
    }
}

#[test]
fn legacy_project_has_no_workspace() {
    let (definition, diagnostics) = parse_definition(PROJECT).unwrap();
    assert!(diagnostics.is_empty());
    assert!(definition.workspace.is_none());
}

#[test]
fn multi_page_round_trip_preserves_instances_and_unknown_providers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canexus.toml");
    std::fs::write(&path, PROJECT).unwrap();
    let workspace = WorkspaceDefinition::new(
        PAGE_B.into(),
        vec![
            portable_page(page(), PAGE_A),
            portable_page(calibration(), PAGE_B),
        ],
    )
    .unwrap();
    let mut editor = canexus_project::WorkspaceEdit::open(&path).unwrap();
    editor.save(Some(&workspace)).unwrap();
    let loaded = canexus_project::load(&path)
        .unwrap()
        .definition
        .workspace
        .unwrap();
    assert!(loaded.same_portable_layout(&workspace));
    assert_eq!(loaded.active_page(), PAGE_A);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), PROJECT);
    assert_eq!(
        std::fs::read_dir(dir.path().join("canexus/pages"))
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn invalid_topology_is_rejected() {
    let mut invalid = page();
    invalid.nodes[0] = DockNode::Split {
        id: "split".into(),
        axis: DockAxis::Vertical,
        ratio_per_mille: 500,
        first: "split".into(),
        second: "right".into(),
    };
    assert!(WorkspaceDefinition::new("analysis".into(), vec![invalid]).is_err());

    let mut invalid = page();
    invalid.floating_groups.clear();
    assert!(WorkspaceDefinition::new("analysis".into(), vec![invalid]).is_err());

    let mut invalid = page();
    invalid.nodes[2] = DockNode::Tabs {
        id: "right".into(),
        widgets: vec!["trace-a".into(), "monitor".into()],
        active: 0,
    };
    assert!(WorkspaceDefinition::new("analysis".into(), vec![invalid]).is_err());

    let mut invalid = page();
    invalid.nodes[1] = DockNode::Tabs {
        id: "left".into(),
        widgets: vec!["trace-a".into(), "trace-b".into()],
        active: 2,
    };
    assert!(WorkspaceDefinition::new("analysis".into(), vec![invalid]).is_err());
}

#[test]
fn duplicate_instances_across_pages_and_unknown_active_page_are_rejected() {
    let mut duplicate = calibration();
    duplicate.widgets[0].id = "trace-a".into();
    if let DockNode::Tabs { widgets, .. } = &mut duplicate.nodes[0] {
        widgets[0] = "trace-a".into();
    }
    assert!(WorkspaceDefinition::new("analysis".into(), vec![page(), duplicate]).is_err());
    assert!(WorkspaceDefinition::new("missing".into(), vec![page()]).is_err());
}

#[test]
fn newer_schema_and_unknown_fields_are_refused() {
    let newer = format!("{PROJECT}\n[workspace]\nschema_version = 2\n");
    assert!(parse_definition(&newer).is_err());
    let unknown = format!("{PROJECT}\n[workspace]\nschema_version = 1\nunknown = true\n");
    assert!(parse_definition(&unknown).is_err());
}

#[test]
fn independent_project_files_load_their_own_layouts() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let a = a.join("canexus.toml");
    let b = b.join("canexus.toml");
    std::fs::write(&a, PROJECT).unwrap();
    std::fs::write(&b, PROJECT).unwrap();
    let first =
        WorkspaceDefinition::new(PAGE_A.into(), vec![portable_page(page(), PAGE_A)]).unwrap();
    let second =
        WorkspaceDefinition::new(PAGE_B.into(), vec![portable_page(calibration(), PAGE_B)])
            .unwrap();
    canexus_project::WorkspaceEdit::open(&a)
        .unwrap()
        .save(Some(&first))
        .unwrap();
    canexus_project::WorkspaceEdit::open(&b)
        .unwrap()
        .save(Some(&second))
        .unwrap();
    let one = canexus_project::load(&a)
        .unwrap()
        .definition
        .workspace
        .unwrap();
    let two = canexus_project::load(&b)
        .unwrap()
        .definition
        .workspace
        .unwrap();
    assert_eq!(one.active_page(), PAGE_A);
    assert_eq!(two.active_page(), PAGE_B);
    assert_eq!(std::fs::read_to_string(a).unwrap(), PROJECT);
    assert_eq!(std::fs::read_to_string(b).unwrap(), PROJECT);
}

#[test]
fn explicit_workspace_save_preserves_unrelated_data_and_noop_bytes() {
    use canexus_project::{WorkspaceEdit, WorkspaceSaveOutcome};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canexus.toml");
    let original = "\u{feff}# Project comment\nschema_version = 1\nextra = \"kept\"\n[project]\nname = 'ECU' # name comment\n";
    std::fs::write(&path, original).unwrap();
    let mut edit = WorkspaceEdit::open(&path).unwrap();
    assert_eq!(edit.save(None).unwrap(), WorkspaceSaveOutcome::Unchanged);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    let model =
        WorkspaceDefinition::new(PAGE_A.into(), vec![portable_page(page(), PAGE_A)]).unwrap();
    assert_eq!(
        edit.save(Some(&model)).unwrap(),
        WorkspaceSaveOutcome::Updated
    );
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with('\u{feff}'));
    assert!(saved.contains("# Project comment"));
    assert!(saved.contains("extra = \"kept\""));
    assert!(saved.contains("name = 'ECU' # name comment"));
    assert!(WorkspaceEdit::open(&path)
        .unwrap()
        .workspace()
        .unwrap()
        .same_portable_layout(&model));
    assert_eq!(
        edit.save(Some(&model)).unwrap(),
        WorkspaceSaveOutcome::Unchanged
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);

    assert_eq!(edit.save(None).unwrap(), WorkspaceSaveOutcome::Updated);
    assert!(WorkspaceEdit::open(&path).unwrap().workspace().is_none());
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("# name comment"));
    assert_eq!(
        std::fs::read_dir(dir.path().join("canexus/pages"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn explicit_save_refuses_stale_or_unsupported_manifests() {
    use canexus_project::{WorkspaceEdit, WorkspaceSaveError};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canexus.toml");
    std::fs::write(&path, PROJECT).unwrap();
    let mut edit = WorkspaceEdit::open(&path).unwrap();
    let changed = format!("{PROJECT}# external edit\n");
    std::fs::write(&path, &changed).unwrap();
    let model =
        WorkspaceDefinition::new(PAGE_A.into(), vec![portable_page(page(), PAGE_A)]).unwrap();
    assert!(matches!(
        edit.save(Some(&model)),
        Err(WorkspaceSaveError::Conflict)
    ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);

    let unsupported = format!("{PROJECT}\n[workspace]\nschema_version = 2\n");
    std::fs::write(&path, &unsupported).unwrap();
    assert!(WorkspaceEdit::open(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), unsupported);
}

#[test]
fn page_and_widget_commands_preserve_independent_identity_and_prune_dock_trees() {
    use canexus_project::WorkspaceCommand as Command;

    let mut workspace = WorkspaceDefinition::new("analysis".into(), vec![page()]).unwrap();
    workspace
        .apply(Command::AddPage {
            id: "calibration".into(),
            name: "Calibration".into(),
        })
        .unwrap();
    assert_eq!(workspace.active_page(), "calibration");
    workspace
        .apply(Command::DuplicateWidget {
            widget: "trace-a".into(),
            new_id: "trace-c".into(),
            title: "Third trace".into(),
            page: "calibration".into(),
            tabs: "root".into(),
        })
        .unwrap();
    workspace
        .apply(Command::MoveWidget {
            widget: "monitor".into(),
            page: "calibration".into(),
            tabs: "root".into(),
        })
        .unwrap();
    let source = &workspace.pages()[0];
    assert_eq!(source.root.as_deref(), Some("left"));
    assert_eq!(source.nodes.len(), 2);
    let target = &workspace.pages()[1];
    assert_eq!(target.widgets[0].id, "trace-c");
    assert_eq!(
        target.widgets[0].configuration,
        source.widgets[0].configuration
    );
    assert_eq!(target.widgets[1].id, "monitor");

    workspace
        .apply(Command::RemoveWidget {
            widget: "custom".into(),
        })
        .unwrap();
    assert!(workspace.pages()[0].floating_groups.is_empty());
    workspace
        .apply(Command::RenamePage {
            page: "calibration".into(),
            name: "Measurement".into(),
        })
        .unwrap();
    workspace
        .apply(Command::ReorderPage {
            page: "calibration".into(),
            index: 0,
        })
        .unwrap();
    assert_eq!(workspace.pages()[0].name, "Measurement");
    assert_eq!(workspace.active_page(), "calibration");
}

#[test]
fn a_widget_is_added_next_to_its_neighbour() {
    use canexus_project::{DockSplit, WorkspaceCommand as Command};

    let beside = |peer: &str, split, id: &str| Command::AddWidgetBeside {
        page: "analysis".into(),
        peer: peer.into(),
        split,
        widget: widget(id, "builtin.numeric", ""),
    };
    let tabs_of = |workspace: &WorkspaceDefinition, id: &str| {
        workspace.pages()[0]
            .nodes
            .iter()
            .find_map(|node| match node {
                DockNode::Tabs { widgets, .. } if widgets.iter().any(|w| w == id) => {
                    Some(widgets.clone())
                }
                _ => None,
            })
            .unwrap()
    };
    let mut workspace = WorkspaceDefinition::new("analysis".into(), vec![page()]).unwrap();
    workspace.apply(beside("monitor", None, "tab")).unwrap();
    assert_eq!(tabs_of(&workspace, "tab"), ["monitor", "tab"]);

    let below = DockSplit {
        axis: DockAxis::Vertical,
        ratio_per_mille: 650,
        first: false,
    };
    // Twice, so that the generated node names must differ.
    workspace
        .apply(beside("monitor", Some(below), "below"))
        .unwrap();
    workspace
        .apply(beside("monitor", Some(below), "between"))
        .unwrap();
    assert_eq!(tabs_of(&workspace, "below"), ["below"]);
    assert_eq!(tabs_of(&workspace, "between"), ["between"]);
    assert_eq!(tabs_of(&workspace, "monitor"), ["monitor", "tab"]);

    let before = workspace.clone();
    assert!(workspace
        .apply(beside("missing", Some(below), "lost"))
        .is_err());
    assert_eq!(workspace, before);
}

#[test]
fn a_prepared_page_is_inserted_and_selected() {
    use canexus_project::WorkspaceCommand as Command;

    let mut workspace = WorkspaceDefinition::new("analysis".into(), vec![page()]).unwrap();
    workspace
        .apply(Command::InsertPage {
            page: Box::new(calibration()),
        })
        .unwrap();
    assert_eq!(workspace.active_page(), "calibration");
    assert_eq!(workspace.pages().len(), 2);
    let before = workspace.clone();
    assert!(workspace
        .apply(Command::InsertPage {
            page: Box::new(calibration()),
        })
        .is_err());
    assert_eq!(workspace, before);
}

#[test]
fn failed_widget_transactions_leave_workspace_unchanged() {
    use canexus_project::WorkspaceCommand as Command;

    let mut workspace =
        WorkspaceDefinition::new("analysis".into(), vec![page(), calibration()]).unwrap();
    let before = workspace.clone();
    assert!(workspace
        .apply(Command::MoveWidget {
            widget: "trace-a".into(),
            page: "calibration".into(),
            tabs: "missing".into(),
        })
        .is_err());
    assert_eq!(workspace, before);
    assert!(workspace
        .apply(Command::DuplicateWidget {
            widget: "trace-a".into(),
            new_id: "trace-b".into(),
            title: "Duplicate ID".into(),
            page: "analysis".into(),
            tabs: "left".into(),
        })
        .is_err());
    assert_eq!(workspace, before);
    assert!(workspace
        .apply(Command::RemovePage {
            page: "analysis".into(),
            discard_widgets: false,
        })
        .is_err());
    assert_eq!(workspace, before);
}

#[test]
fn duplicate_page_remaps_every_widget_and_is_transactional() {
    use canexus_project::WorkspaceCommand;

    let source = page();
    let mut model = WorkspaceDefinition::new(source.id.clone(), vec![source.clone()]).unwrap();
    let mapping: Vec<_> = source
        .widgets
        .iter()
        .map(|widget| (widget.id.clone(), format!("copy-{}", widget.id)))
        .collect();
    let duplicate = |ids| WorkspaceCommand::DuplicatePage {
        page: source.id.clone(),
        id: "analysis-copy".into(),
        name: "Analysis copy".into(),
        widget_ids: ids,
    };
    assert!(model.apply(duplicate(Vec::new())).is_err());
    assert_eq!(model.pages(), std::slice::from_ref(&source));
    let mut colliding = mapping.clone();
    colliding[0].1 = source.widgets[0].id.clone();
    assert!(model.apply(duplicate(colliding)).is_err());
    assert_eq!(model.pages(), std::slice::from_ref(&source));
    model.apply(duplicate(mapping.clone())).unwrap();
    assert_eq!(model.active_page(), "analysis-copy");
    assert_eq!(model.pages()[0], source);
    let copy = &model.pages()[1];
    assert_eq!(copy.root, source.root);
    assert_eq!(copy.floating_groups, source.floating_groups);
    assert!(!copy.floating);
    for (original, copied) in source.widgets.iter().zip(&copy.widgets) {
        assert_eq!(copied.id, format!("copy-{}", original.id));
        assert_eq!(copied.configuration, original.configuration);
    }
    for node in &copy.nodes {
        if let DockNode::Tabs {
            widgets, active, ..
        } = node
        {
            assert_eq!(*active, 0);
            assert!(widgets.iter().all(|id| id.starts_with("copy-")));
        }
    }
    let before = model.clone();
    assert!(model.apply(duplicate(mapping)).is_err());
    assert_eq!(model, before);
}

#[test]
fn minimized_widgets_keep_identity_and_settings_until_explicit_removal() {
    use canexus_project::WorkspaceCommand as Command;

    let mut workspace = WorkspaceDefinition::new("analysis".into(), vec![page()]).unwrap();
    workspace
        .apply(Command::MinimizeWidget {
            widget: "monitor".into(),
        })
        .unwrap();
    let page = &workspace.pages()[0];
    assert_eq!(page.minimized, ["monitor"]);
    assert!(page.widgets.iter().any(|widget| widget.id == "monitor"));
    // The emptied "right" tabs node and its split are pruned.
    assert_eq!(page.root.as_deref(), Some("left"));
    // Minimizing twice is a no-op; restoring docks it again in place.
    workspace
        .apply(Command::MinimizeWidget {
            widget: "monitor".into(),
        })
        .unwrap();
    assert_eq!(workspace.pages()[0].anchors.len(), 1);
    workspace
        .apply(Command::RestoreWidget {
            widget: "monitor".into(),
        })
        .unwrap();
    let page = &workspace.pages()[0];
    assert!(page.minimized.is_empty());
    assert!(page.anchors.is_empty());
    assert_eq!(page.widgets[2].id, "monitor");
    assert!(page.nodes.iter().any(|node| matches!(node,
        DockNode::Tabs { widgets, .. } if widgets == &["monitor".to_string()])));

    // A minimized widget can be removed explicitly.
    workspace
        .apply(Command::MinimizeWidget {
            widget: "trace-b".into(),
        })
        .unwrap();
    workspace
        .apply(Command::RemoveWidget {
            widget: "trace-b".into(),
        })
        .unwrap();
    let page = &workspace.pages()[0];
    assert!(page.minimized.is_empty());
    assert!(!page.widgets.iter().any(|widget| widget.id == "trace-b"));
}

#[test]
fn minimized_widgets_persist_and_invalid_placement_is_rejected() {
    use canexus_project::WorkspaceCommand as Command;

    let mut workspace =
        WorkspaceDefinition::new(PAGE_A.into(), vec![portable_page(page(), PAGE_A)]).unwrap();
    workspace
        .apply(Command::MinimizeWidget {
            widget: "trace-a".into(),
        })
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canexus.toml");
    std::fs::write(&path, PROJECT).unwrap();
    canexus_project::WorkspaceEdit::open(&path)
        .unwrap()
        .save(Some(&workspace))
        .unwrap();
    let loaded = canexus_project::load(&path)
        .unwrap()
        .definition
        .workspace
        .unwrap();
    assert!(loaded.same_portable_layout(&workspace));
    assert_eq!(loaded.pages()[0].minimized, ["trace-a"]);

    // Docked and minimized at once, or unknown, is invalid.
    let mut both = page();
    both.minimized = vec!["monitor".into()];
    assert!(WorkspaceDefinition::new("analysis".into(), vec![both]).is_err());
    let mut unknown = page();
    unknown.minimized = vec!["missing".into()];
    assert!(WorkspaceDefinition::new("analysis".into(), vec![unknown]).is_err());
    // An unplaced widget is still invalid: every widget is visible somewhere.
    let mut orphan = page();
    orphan.widgets.push(widget("orphan", "builtin.trace", ""));
    assert!(WorkspaceDefinition::new("analysis".into(), vec![orphan]).is_err());
}

#[test]
fn restore_anchors_return_widgets_to_their_former_place_and_persist() {
    use canexus_project::{DockSplit, RestoreAnchor, WorkspaceCommand as Command};

    let mut workspace =
        WorkspaceDefinition::new(PAGE_A.into(), vec![portable_page(page(), PAGE_A)]).unwrap();
    // "monitor" is alone right of "left"; "trace-b" shares "left" with "trace-a".
    for widget in ["monitor", "trace-b"] {
        workspace
            .apply(Command::MinimizeWidget {
                widget: widget.into(),
            })
            .unwrap();
    }
    let page = &workspace.pages()[0];
    assert_eq!(
        page.anchors,
        [
            RestoreAnchor {
                widget: "monitor".into(),
                peer: "trace-a".into(),
                split: Some(DockSplit {
                    axis: DockAxis::Horizontal,
                    ratio_per_mille: 600,
                    first: false,
                }),
            },
            RestoreAnchor {
                widget: "trace-b".into(),
                peer: "trace-a".into(),
                split: None,
            },
        ]
    );

    // The anchors survive save and reload.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canexus.toml");
    std::fs::write(&path, PROJECT).unwrap();
    canexus_project::WorkspaceEdit::open(&path)
        .unwrap()
        .save(Some(&workspace))
        .unwrap();
    let mut workspace = canexus_project::load(&path)
        .unwrap()
        .definition
        .workspace
        .unwrap();
    assert_eq!(workspace.pages()[0].anchors.len(), 2);

    for widget in ["monitor", "trace-b"] {
        workspace
            .apply(Command::RestoreWidget {
                widget: widget.into(),
            })
            .unwrap();
    }
    let page = &workspace.pages()[0];
    let tabs = |widget: &str| {
        page.nodes
            .iter()
            .find_map(|node| match node {
                DockNode::Tabs { id, widgets, .. } if widgets.iter().any(|w| w == widget) => {
                    Some(id.clone())
                }
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(tabs("trace-b"), tabs("trace-a"));
    let root = page.root.as_deref().unwrap();
    let Some(DockNode::Split {
        axis,
        ratio_per_mille,
        first,
        second,
        ..
    }) = page.nodes.iter().find(|node| node.id() == root)
    else {
        panic!("root must be the restored split");
    };
    assert_eq!((*axis, *ratio_per_mille), (DockAxis::Horizontal, 600));
    assert_eq!(first, &tabs("trace-a"));
    assert_eq!(second, &tabs("monitor"));
    assert!(page.anchors.is_empty());
}

#[test]
fn stale_or_invalid_anchors_fall_back_or_are_rejected() {
    use canexus_project::{RestoreAnchor, WorkspaceCommand as Command};

    let mut workspace = WorkspaceDefinition::new("analysis".into(), vec![page()]).unwrap();
    workspace
        .apply(Command::MinimizeWidget {
            widget: "trace-b".into(),
        })
        .unwrap();
    // Deleting the peer drops the anchor; restore falls back to the first group.
    workspace
        .apply(Command::RemoveWidget {
            widget: "trace-a".into(),
        })
        .unwrap();
    assert!(workspace.pages()[0].anchors.is_empty());
    workspace
        .apply(Command::RestoreWidget {
            widget: "trace-b".into(),
        })
        .unwrap();
    assert!(workspace.pages()[0].minimized.is_empty());

    // An anchor must belong to a minimized widget and name another widget.
    let mut docked = page();
    docked.anchors = vec![RestoreAnchor {
        widget: "monitor".into(),
        peer: "trace-a".into(),
        split: None,
    }];
    assert!(WorkspaceDefinition::new("analysis".into(), vec![docked]).is_err());
    let mut unknown = page();
    unknown.minimized = vec!["monitor".into()];
    unknown
        .nodes
        .retain(|node| node.id() != "right" && node.id() != "split");
    unknown.root = Some("left".into());
    unknown.anchors = vec![RestoreAnchor {
        widget: "monitor".into(),
        peer: "missing".into(),
        split: None,
    }];
    assert!(WorkspaceDefinition::new("analysis".into(), vec![unknown]).is_err());
}

#[test]
fn renamed_and_reordered_dock_nodes_are_the_same_layout() {
    let original = WorkspaceDefinition::new("analysis".into(), vec![page()]).unwrap();
    let mut renamed = page();
    renamed.root = Some("node-0".into());
    renamed.floating_groups[0].root = "node-3".into();
    let names = [
        ("split", "node-0"),
        ("left", "node-1"),
        ("right", "node-2"),
        ("detached", "node-3"),
    ];
    let rename = |id: &mut String| {
        *id = names.iter().find(|(old, _)| old == id).unwrap().1.into();
    };
    for node in &mut renamed.nodes {
        match node {
            DockNode::Tabs { id, active, .. } => {
                rename(id);
                *active = 0;
            }
            DockNode::Split {
                id, first, second, ..
            } => {
                rename(id);
                rename(first);
                rename(second);
            }
        }
    }
    renamed.nodes.reverse();
    let same = WorkspaceDefinition::new("analysis".into(), vec![renamed.clone()]).unwrap();
    assert!(same.same_portable_layout(&original));

    // Swapped sides are another layout, whatever the names are.
    for node in &mut renamed.nodes {
        if let DockNode::Split { first, second, .. } = node {
            std::mem::swap(first, second);
        }
    }
    let swapped = WorkspaceDefinition::new("analysis".into(), vec![renamed]).unwrap();
    assert!(!swapped.same_portable_layout(&original));
}
