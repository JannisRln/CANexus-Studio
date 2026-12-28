use super::*;
use crate::contract::{Setting, Shape};
use crate::{DockAxis, DockSplit, WorkspaceCommand};

const SETTINGS: &[Setting<'static>] = &[
    Setting::project("signal", Shape::Value, "Signal"),
    Setting::personal("width", "Column width"),
    Setting::personal("sort", "Sorting"),
];

struct Kinds;

impl Provider for Kinds {
    fn contract(&self, kind: &str) -> Contract<'_> {
        Contract::new(if kind == "test" { SETTINGS } else { &[] })
    }

    /// The width is 90 unless saved.
    fn complete(&self, widget: &WidgetInstance) -> Option<String> {
        let text = match widget.configuration.as_str() {
            "" => "{}",
            text => text,
        };
        let mut value: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(text).ok()?;
        value.entry("width").or_insert(90.into());
        value["width"]
            .is_number()
            .then(|| widget_payload::encode(&value).unwrap())
    }
}

fn widget(id: &str) -> WidgetInstance {
    WidgetInstance {
        id: id.into(),
        kind: "test".into(),
        title: id.into(),
        configuration_version: 1,
        configuration: String::new(),
    }
}

fn empty(id: &str) -> WorkspacePage {
    WorkspacePage {
        id: id.into(),
        name: id.into(),
        floating: false,
        root: None,
        widgets: vec![],
        nodes: vec![],
        floating_groups: vec![],
        minimized: vec![],
        anchors: vec![],
    }
}

/// Small deterministic generator (SplitMix64).
pub(crate) struct Random(pub(crate) u64);

impl Random {
    pub(crate) fn next(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % limit as u64) as usize
    }

    fn split(&mut self) -> Option<DockSplit> {
        (self.next(3) != 0).then(|| DockSplit {
            axis: [DockAxis::Horizontal, DockAxis::Vertical][self.next(2)],
            ratio_per_mille: 1 + self.next(999) as u16,
            first: self.next(2) == 0,
        })
    }
}

pub(crate) fn add(model: &mut WorkspaceDefinition, id: &str, random: &mut Random) {
    let page = &model.pages()[0];
    let docked: Vec<String> = page
        .widgets
        .iter()
        .map(|widget| widget.id.clone())
        .filter(|id| !page.minimized.contains(id))
        .collect();
    let page = page.id.clone();
    let command = if docked.is_empty() {
        WorkspaceCommand::AddWidget {
            page,
            tabs: "tabs".into(),
            widget: widget(id),
        }
    } else {
        WorkspaceCommand::AddWidgetBeside {
            page,
            peer: docked[random.next(docked.len())].clone(),
            split: random.split(),
            widget: widget(id),
        }
    };
    model.apply(command).unwrap();
}

/// Moves, resizes, floats, minimizes or restores a widget, or changes a view.
pub(crate) fn personal_edit(model: &mut WorkspaceDefinition, random: &mut Random) {
    let count = model.pages()[0].widgets.len();
    let id = model.pages()[0].widgets[random.next(count)].id.clone();
    let minimized = model.pages()[0].minimized.clone();
    match random.next(6) {
        0 if minimized.len() + 1 < count && !minimized.contains(&id) => model
            .apply(WorkspaceCommand::MinimizeWidget { widget: id })
            .unwrap(),
        1 if !minimized.is_empty() => model
            .apply(WorkspaceCommand::RestoreWidget {
                widget: minimized[random.next(minimized.len())].clone(),
            })
            .unwrap(),
        2 => {
            let (active, mut pages) = model.clone().into_parts();
            for node in &mut pages[0].nodes {
                if let DockNode::Split {
                    ratio_per_mille, ..
                } = node
                {
                    *ratio_per_mille = 1 + random.next(999) as u16;
                    break;
                }
            }
            *model = model.replace_layout(active, pages).unwrap();
        }
        3 if count - minimized.len() > 1 && !minimized.contains(&id) => {
            // A window of its own.
            let (active, mut pages) = model.clone().into_parts();
            let page = &mut pages[0];
            let index = page.widgets.iter().position(|w| w.id == id).unwrap();
            let instance = detach_widget(page, index).unwrap();
            page.widgets.insert(index, instance);
            page.nodes.push(DockNode::Tabs {
                id: format!("window-{id}"),
                widgets: vec![id.clone()],
                active: 0,
            });
            page.floating_groups.push(crate::FloatingGroup {
                root: format!("window-{id}"),
                width: 64 + random.next(900) as u32,
                height: 200,
            });
            if let Ok(next) = model.replace_layout(active, pages) {
                *model = next;
            }
        }
        4 => configure(model, &id, "width", &random.next(400).to_string()),
        _ if count - minimized.len() > 1 && !minimized.contains(&id) => {
            let peers: Vec<String> = model.pages()[0]
                .widgets
                .iter()
                .map(|widget| widget.id.clone())
                .filter(|peer| *peer != id && !minimized.contains(peer))
                .collect();
            let (_, mut pages) = model.clone().into_parts();
            let page = &mut pages[0];
            let index = page.widgets.iter().position(|w| w.id == id).unwrap();
            let instance = detach_widget(page, index).unwrap();
            let mut next = model.replace_layout("main".into(), pages).unwrap();
            next.apply(WorkspaceCommand::AddWidgetBeside {
                page: "main".into(),
                peer: peers[random.next(peers.len())].clone(),
                split: random.split(),
                widget: instance,
            })
            .unwrap();
            *model = next;
        }
        _ => {}
    }
}

fn configure(model: &mut WorkspaceDefinition, id: &str, name: &str, value: &str) {
    let (active, mut pages) = model.clone().into_parts();
    let target = pages[0].widgets.iter_mut().find(|w| w.id == id).unwrap();
    let mut settings: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&Kinds.complete(target).unwrap()).unwrap();
    settings.insert(name.into(), serde_json::from_str(value).unwrap());
    target.configuration = widget_payload::encode(&settings).unwrap();
    *model = model.replace_layout(active, pages).unwrap();
}

/// Compares what is shown, with all settings.
fn same_view(a: &WorkspaceDefinition, b: &WorkspaceDefinition) -> bool {
    let complete = |model: &WorkspaceDefinition| {
        let (active, mut pages) = model.clone().into_parts();
        for widget in pages.iter_mut().flat_map(|page| &mut page.widgets) {
            widget.configuration = Kinds.complete(widget).unwrap();
        }
        WorkspaceDefinition::new(active, pages).unwrap()
    };
    complete(a).same_portable_layout(&complete(b))
}

pub(crate) fn start(random: &mut Random) -> WorkspaceDefinition {
    let mut model = WorkspaceDefinition::new("main".into(), vec![empty("main")]).unwrap();
    for _ in 0..1 + random.next(7) {
        let id = format!("w{:04}", random.next(10_000));
        if model.pages()[0].widgets.iter().all(|w| w.id != id) {
            add(&mut model, &id, random);
        }
    }
    model
}

#[test]
fn project_and_personal_part_always_show_the_same_again() {
    let mut random = Random(15);
    let mut personal_edits = 0;
    for _ in 0..1500 {
        let mut default = start(&mut random);
        for _ in 0..random.next(4) {
            personal_edit(&mut default, &mut random);
        }
        let mut shown = default.clone();
        for _ in 0..random.next(6) {
            personal_edit(&mut shown, &mut random);
        }
        let divide = |shown: &WorkspaceDefinition| {
            PersonalView::divide(Some(&default), shown, &PersonalView::default(), &Kinds).unwrap()
        };
        let (project, personal) = divide(&shown);
        // Personal changes never change the project.
        assert!(project.same_portable_layout(&default));
        assert!(same_view(&personal.apply(&project, &Kinds), &shown));
        personal_edits += usize::from(!personal.is_empty());

        // Added and removed widgets and their content are the project's.
        if random.next(2) == 0 {
            add(&mut shown, "new", &mut random);
        }
        if random.next(2) == 0 && shown.pages()[0].widgets.len() > 1 {
            let index = random.next(shown.pages()[0].widgets.len());
            let widget = shown.pages()[0].widgets[index].id.clone();
            shown
                .apply(WorkspaceCommand::RemoveWidget { widget })
                .unwrap();
        }
        let id = shown.pages()[0].widgets[0].id.clone();
        configure(&mut shown, &id, "signal", "\"speed\"");
        let (project, personal) = divide(&shown);
        assert!(!project.same_portable_layout(&default));
        assert!(same_view(&personal.apply(&project, &Kinds), &shown));
        // Saving the project does not change the personal view.
        let (again, same) =
            PersonalView::divide(Some(&project), &shown, &personal, &Kinds).unwrap();
        assert!(again.same_portable_layout(&project));
        assert_eq!(same, personal);
    }
    assert!(personal_edits > 900, "{personal_edits}");
}

#[test]
fn a_personal_view_survives_changes_of_the_default() {
    let mut random = Random(77);
    for _ in 0..1000 {
        let mut default = start(&mut random);
        let mut shown = default.clone();
        for _ in 0..4 {
            personal_edit(&mut shown, &mut random);
        }
        let (_, personal) =
            PersonalView::divide(Some(&default), &shown, &PersonalView::default(), &Kinds).unwrap();
        // The team moves, adds and removes widgets meanwhile.
        for index in 0..3 {
            add(&mut default, &format!("t{index}"), &mut random);
            personal_edit(&mut default, &mut random);
        }
        let widget = default.pages()[0].widgets[0].id.clone();
        default
            .apply(WorkspaceCommand::RemoveWidget { widget })
            .unwrap();
        let seen = personal.apply(&default, &Kinds);
        assert_eq!(
            seen.pages()[0].widgets.len(),
            default.pages()[0].widgets.len()
        );
        // The default is used for a page that cannot be shown; no page may
        // depend on that here.
        let shown_page = personal.apply_page(&default.pages()[0], &Kinds);
        WorkspaceDefinition::new("main".into(), vec![shown_page]).unwrap();
    }
}

fn pair() -> WorkspaceDefinition {
    let mut model = WorkspaceDefinition::new("main".into(), vec![empty("main")]).unwrap();
    let mut random = Random(1);
    add(&mut model, "a", &mut random);
    model
        .apply(WorkspaceCommand::AddWidgetBeside {
            page: "main".into(),
            peer: "a".into(),
            split: Some(DockSplit {
                axis: DockAxis::Horizontal,
                ratio_per_mille: 500,
                first: false,
            }),
            widget: widget("b"),
        })
        .unwrap();
    model
}

fn personal_of(default: &WorkspaceDefinition, shown: &WorkspaceDefinition) -> PersonalView {
    PersonalView::divide(Some(default), shown, &PersonalView::default(), &Kinds)
        .unwrap()
        .1
}

#[test]
fn changes_are_named_and_can_be_given_up() {
    let default = pair();
    let mut shown = default.clone();
    configure(&mut shown, "a", "width", "120");
    configure(&mut shown, "a", "sort", "\"id\"");
    shown
        .apply(WorkspaceCommand::MinimizeWidget { widget: "b".into() })
        .unwrap();
    let mut personal = personal_of(&default, &shown);
    assert_eq!(
        personal.changes(&shown.pages()[0], &Kinds),
        [
            ("a", vec!["Sorting", "Column width"]),
            ("b", vec!["Position"])
        ]
        .map(|(widget, settings)| PersonalChange {
            widget: widget.into(),
            settings: settings.into_iter().map(str::to_owned).collect(),
        })
    );
    personal.reset_widget("b");
    assert!(personal.changes_widget("a") && !personal.changes_widget("b"));
    personal.reset_page("main");
    assert!(personal.is_empty());
    assert!(personal
        .apply(&default, &Kinds)
        .same_portable_layout(&default));
}

#[test]
fn a_foreign_file_cannot_change_the_project_or_break_a_page() {
    let default = pair();
    let mut personal = PersonalView::default();
    let settings = [
        ("a", [("signal", "\"other\""), ("width", "\"wide\"")]),
        ("b", [("signal", "1"), ("sort", "[")]),
    ];
    personal.pages.insert(
        "main".into(),
        PersonalPage {
            window: None,
            places: [
                ("a", Some("b"), 0),
                ("b", Some("a"), 5000),
                ("ghost", None, 0),
            ]
            .map(|(id, beside, share)| {
                let place = Place {
                    beside: beside.map(str::to_owned),
                    side: Side::Left,
                    share,
                    order: i64::MIN,
                    window: Some([0, u32::MAX]),
                    minimized: false,
                };
                (id.to_owned(), place)
            })
            .into(),
            settings: settings
                .map(|(id, settings)| {
                    let settings = settings.map(|(k, v)| (k.to_owned(), Some(v.to_owned())));
                    (id.to_owned(), Differences::from(settings))
                })
                .into(),
        },
    );
    let seen = personal.apply(&default, &Kinds);
    assert_eq!(seen.pages()[0].widgets, default.pages()[0].widgets);
}

#[test]
fn what_another_branch_has_is_kept_and_what_was_deleted_is_not() {
    let default = pair();
    let mut shown = default.clone();
    configure(&mut shown, "a", "width", "120");
    configure(&mut shown, "b", "width", "130");
    let personal = personal_of(&default, &shown);
    // On another branch the project has no widget `b`.
    let mut other = default.clone();
    other
        .apply(WorkspaceCommand::RemoveWidget { widget: "b".into() })
        .unwrap();
    let seen = personal.apply(&other, &Kinds);
    let (_, kept) = PersonalView::divide(Some(&other), &seen, &personal, &Kinds).unwrap();
    assert_eq!(kept, personal);
    // Deleting the widget here deletes its personal settings.
    shown
        .apply(WorkspaceCommand::RemoveWidget { widget: "b".into() })
        .unwrap();
    let (_, kept) = PersonalView::divide(Some(&default), &shown, &personal, &Kinds).unwrap();
    assert!(kept.changes_widget("a") && !kept.changes_widget("b"));
}
