//! Where a new widget goes on its page, and the optional page templates.
//!
//! Everything here only reads the portable page model and builds the ordinary
//! workspace commands; it never changes a page itself.

use canexus_project::{
    interactive_generator::WIDGET_KIND as GENERATOR_KIND, DockAxis, DockNode, DockSplit,
    WidgetInstance, WorkspaceCommand, WorkspacePage,
};

use super::{builtin, empty_page, fresh_id, widget, DIFFERENCE_KIND, NETWORK_KIND};

/// The user's choice in the Widgets menu.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Placement {
    /// A place that suits the kind of widget.
    #[default]
    Automatic,
    Right,
    Below,
    Tab,
}

impl Placement {
    pub(super) const ALL: [Self; 4] = [Self::Automatic, Self::Right, Self::Below, Self::Tab];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic",
            Self::Right => "Right",
            Self::Below => "Below",
            Self::Tab => "As tab",
        }
    }

    pub(super) fn help(self) -> &'static str {
        match self {
            Self::Automatic => {
                "Explorers go to the left, the Inspector to the right and tools below the main view."
            }
            Self::Right => "To the right of the main view",
            Self::Below => "Below the main view",
            Self::Tab => "As a tab of the main view",
        }
    }
}

/// What a widget is for on a page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Role {
    /// Trees that signals or parameters are picked from.
    Explorer,
    /// Details of what is selected elsewhere.
    Detail,
    /// Traces, plots and values: what the page is looked at for.
    Main,
    /// Everything that is operated beside the main view.
    Tool,
}

fn role(kind: &str) -> Role {
    match kind {
        "builtin.signals"
        | "builtin.odx"
        | "builtin.xcp.symbols"
        | "builtin.canopen"
        | NETWORK_KIND => Role::Explorer,
        "builtin.inspector" | DIFFERENCE_KIND => Role::Detail,
        "builtin.send"
        | GENERATOR_KIND
        | "builtin.trigger"
        | "builtin.bus_statistics"
        | "builtin.access_audit"
        | "builtin.scripts"
        | "builtin.write_console"
        | "builtin.xcp.session"
        | "builtin.xcp.daq"
        | "builtin.xcp.virtual_ecu" => Role::Tool,
        _ => Role::Main,
    }
}

/// A docked tabs group with its share of the page.
struct Group<'a> {
    widgets: &'a [String],
    width: f32,
    height: f32,
}

impl Group<'_> {
    fn area(&self) -> f32 {
        self.width * self.height
    }

    fn holds(&self, page: &WorkspacePage, wanted: Role) -> bool {
        self.widgets.iter().any(|id| {
            page.widgets
                .iter()
                .any(|widget| &widget.id == id && role(&widget.kind) == wanted)
        })
    }
}

fn docked_groups(page: &WorkspacePage) -> Vec<Group<'_>> {
    fn collect<'a>(
        page: &'a WorkspacePage,
        id: &str,
        (width, height): (f32, f32),
        groups: &mut Vec<Group<'a>>,
    ) {
        match page.nodes.iter().find(|node| node.id() == id) {
            Some(DockNode::Tabs { widgets, .. }) => groups.push(Group {
                widgets,
                width,
                height,
            }),
            Some(DockNode::Split {
                axis,
                ratio_per_mille,
                first,
                second,
                ..
            }) => {
                let share = f32::from(*ratio_per_mille) / 1000.0;
                let part = |share: f32| match axis {
                    DockAxis::Horizontal => (width * share, height),
                    DockAxis::Vertical => (width, height * share),
                };
                collect(page, first, part(share), groups);
                collect(page, second, part(1.0 - share), groups);
            }
            None => {}
        }
    }
    let mut groups = Vec::new();
    if let Some(root) = &page.root {
        collect(page, root, (1.0, 1.0), &mut groups);
    }
    groups
}

/// The largest group with a main view, else the largest group.
fn main_group<'a, 'b>(page: &WorkspacePage, groups: &'b [Group<'a>]) -> Option<&'b Group<'a>> {
    let largest = |main: bool| {
        groups
            .iter()
            .filter(|group| !main || group.holds(page, Role::Main))
            // The first of equally large groups, so that the choice is stable.
            .reduce(|best, group| {
                if group.area() > best.area() + f32::EPSILON {
                    group
                } else {
                    best
                }
            })
    };
    largest(true).or_else(|| largest(false))
}

/// A split leaves both parts at least this share of the page.
const MIN_SHARE: f32 = 0.18;

/// The docked neighbour of a new widget of `kind`, and the split beside the
/// neighbour's group if the widget gets a group of its own. `None` on a page
/// without docked widgets.
fn spot(
    page: &WorkspacePage,
    kind: &str,
    placement: Placement,
) -> Option<(String, Option<DockSplit>)> {
    let groups = docked_groups(page);
    let main = main_group(page, &groups)?;
    let split = |axis, ratio_per_mille, first| DockSplit {
        axis,
        ratio_per_mille,
        first,
    };
    let wanted = role(kind);
    let split = match placement {
        Placement::Tab => None,
        Placement::Right => Some(split(DockAxis::Horizontal, 600, false)),
        Placement::Below => Some(split(DockAxis::Vertical, 600, false)),
        Placement::Automatic => {
            if wanted != Role::Main {
                if let Some(group) = groups.iter().find(|group| group.holds(page, wanted)) {
                    return Some((group.widgets.first()?.clone(), None));
                }
            }
            Some(match wanted {
                Role::Explorer => split(DockAxis::Horizontal, 260, true),
                Role::Detail => split(DockAxis::Horizontal, 720, false),
                Role::Tool => split(DockAxis::Vertical, 640, false),
                Role::Main if main.holds(page, Role::Main) => split(DockAxis::Vertical, 500, false),
                // Beside an explorer, or above tools: the larger part.
                Role::Main if main.holds(page, Role::Tool) => split(DockAxis::Vertical, 640, true),
                Role::Main if main.holds(page, Role::Detail) => {
                    split(DockAxis::Horizontal, 720, true)
                }
                Role::Main => split(DockAxis::Horizontal, 260, false),
            })
        }
    };
    // Too small to be useful: a tab instead. An explicit choice is kept.
    let split = split.filter(|split| {
        let size = match split.axis {
            DockAxis::Horizontal => main.width,
            DockAxis::Vertical => main.height,
        };
        let share = f32::from(split.ratio_per_mille.min(1000 - split.ratio_per_mille)) / 1000.0;
        placement != Placement::Automatic || size * share >= MIN_SHARE
    });
    Some((main.widgets.first()?.clone(), split))
}

/// The command that puts `instance` on `page`.
pub(super) fn add_command(
    page: &WorkspacePage,
    instance: WidgetInstance,
    placement: Placement,
) -> WorkspaceCommand {
    let id = page.id.clone();
    if let Some((peer, split)) = spot(page, &instance.kind, placement) {
        return WorkspaceCommand::AddWidgetBeside {
            page: id,
            peer,
            split,
            widget: instance,
        };
    }
    // The first docked widget opens the root group, which must not take the
    // name of a group in a floating window.
    let tabs = (0..=page.nodes.len())
        .map(|index| match index {
            0 => "root".to_owned(),
            _ => format!("root-{index}"),
        })
        .find(|name| page.nodes.iter().all(|node| node.id() != name))
        .unwrap_or_else(|| "root".into());
    WorkspaceCommand::AddWidget {
        page: id,
        tabs,
        widget: instance,
    }
}

/// What a new page starts with. Empty is the default (REQ-UX-015).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum PageTemplate {
    #[default]
    Empty,
    Analysis,
    Measurement,
    Transmit,
}

impl PageTemplate {
    pub(super) const ALL: [Self; 4] = [
        Self::Empty,
        Self::Analysis,
        Self::Measurement,
        Self::Transmit,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Empty => "Empty page",
            Self::Analysis => "Analysis",
            Self::Measurement => "Measurement",
            Self::Transmit => "Transmit",
        }
    }

    pub(super) fn contents(self) -> &'static str {
        match self {
            Self::Empty => "Add widgets yourself",
            Self::Analysis => "Signal Explorer, Trace, Inspector",
            Self::Measurement => "Signal Explorer, Graphics, Numeric Display",
            Self::Transmit => "Transmit, Trace",
        }
    }

    /// Title proposed for the page.
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Empty => "",
            _ => self.label(),
        }
    }

    /// Builds the page. The widgets are ordinary catalog instances with fresh
    /// IDs; nothing connects, starts or transmits.
    pub(super) fn page(self, id: &str, name: &str) -> Result<WorkspacePage, String> {
        // Kinds from left to right or top to bottom, and the splits between them.
        let (kinds, splits): (&[&str], &[(DockAxis, u16)]) = match self {
            Self::Empty => (&[], &[]),
            Self::Analysis => (
                &["builtin.signals", "builtin.trace", "builtin.inspector"],
                &[(DockAxis::Horizontal, 220), (DockAxis::Horizontal, 700)],
            ),
            Self::Measurement => (
                &["builtin.signals", "builtin.graphics", "builtin.numeric"],
                &[(DockAxis::Horizontal, 240), (DockAxis::Vertical, 680)],
            ),
            Self::Transmit => (
                &["builtin.send", "builtin.trace"],
                &[(DockAxis::Vertical, 500)],
            ),
        };
        let mut page = empty_page(id, name);
        for (index, kind) in kinds.iter().enumerate() {
            let entry = builtin(kind).ok_or("Unknown widget kind")?;
            let mut instance = widget("", kind, entry.label);
            instance.id = fresh_id()?;
            let group = format!("group-{index}");
            if let Some((axis, ratio_per_mille)) = splits.get(index) {
                let next = index + 1;
                page.nodes.push(DockNode::Split {
                    id: format!("split-{index}"),
                    axis: *axis,
                    ratio_per_mille: *ratio_per_mille,
                    first: group.clone(),
                    second: if next < splits.len() {
                        format!("split-{next}")
                    } else {
                        format!("group-{next}")
                    },
                });
            }
            page.nodes.push(DockNode::Tabs {
                id: group,
                widgets: vec![instance.id.clone()],
                active: 0,
            });
            page.widgets.push(instance);
        }
        page.root = (!kinds.is_empty()).then(|| "split-0".to_owned());
        Ok(page)
    }
}

/// Input of the "New page" form.
#[derive(Clone, Debug, Default)]
pub(super) struct NewPage {
    pub(super) name: String,
    pub(super) title: String,
    pub(super) template: PageTemplate,
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_project::WorkspaceDefinition;

    fn add(model: &mut WorkspaceDefinition, kind: &str, placement: Placement) -> String {
        let mut instance = widget("", kind, kind);
        instance.id = fresh_id().unwrap();
        let id = instance.id.clone();
        let command = add_command(&model.pages()[0], instance, placement);
        model.apply(command).unwrap();
        id
    }

    fn group_of<'a>(groups: &'a [Group<'a>], id: &str) -> &'a Group<'a> {
        groups
            .iter()
            .find(|group| group.widgets.iter().any(|widget| widget == id))
            .unwrap()
    }

    fn empty() -> WorkspaceDefinition {
        WorkspaceDefinition::new("main".into(), vec![empty_page("main", "Main")]).unwrap()
    }

    #[test]
    fn automatic_placement_keeps_the_main_view_visible() {
        let mut model = empty();
        let trace = add(&mut model, "builtin.trace", Placement::Automatic);
        let inspector = add(&mut model, "builtin.inspector", Placement::Automatic);
        let explorer = add(&mut model, "builtin.signals", Placement::Automatic);
        let statistics = add(&mut model, "builtin.bus_statistics", Placement::Automatic);
        let page = &model.pages()[0];
        let groups = docked_groups(page);
        assert_eq!(groups.len(), 4, "no widget hides another one");
        let main = group_of(&groups, &trace);
        assert!(main.width > group_of(&groups, &inspector).width);
        assert!(main.width > group_of(&groups, &explorer).width);
        assert!(main.height > group_of(&groups, &statistics).height);
        // A second tool shares the group of the first one.
        let transmit = add(&mut model, "builtin.send", Placement::Automatic);
        let groups = docked_groups(&model.pages()[0]);
        assert_eq!(groups.len(), 4);
        assert!(group_of(&groups, &statistics).widgets.contains(&transmit));
        // Many main views end in tabs instead of unusable strips.
        for _ in 0..8 {
            add(&mut model, "builtin.graphics", Placement::Automatic);
        }
        let groups = docked_groups(&model.pages()[0]);
        assert!(groups
            .iter()
            .all(|group| group.width > MIN_SHARE - 0.01 && group.height > MIN_SHARE - 0.01));
    }

    #[test]
    fn the_first_main_view_takes_the_larger_part_beside_an_explorer() {
        let mut model = empty();
        let explorer = add(&mut model, "builtin.signals", Placement::Automatic);
        let trace = add(&mut model, "builtin.trace", Placement::Automatic);
        let groups = docked_groups(&model.pages()[0]);
        assert!(group_of(&groups, &trace).width > group_of(&groups, &explorer).width);
        assert_eq!(groups[0].widgets, [explorer], "the explorer stays left");
    }

    #[test]
    fn odx_browser_docks_beside_the_plot_for_dragging_parameters() {
        let mut model = empty();
        let plot = add(&mut model, "builtin.graphics", Placement::Automatic);
        let browser = add(&mut model, "builtin.odx", Placement::Automatic);
        let groups = docked_groups(&model.pages()[0]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].widgets, [browser]);
        assert_eq!(groups[1].widgets, [plot]);
    }

    #[test]
    fn an_explicit_placement_is_followed() {
        for (placement, axis) in [
            (Placement::Right, Some(DockAxis::Horizontal)),
            (Placement::Below, Some(DockAxis::Vertical)),
            (Placement::Tab, None),
        ] {
            let mut model = empty();
            let trace = add(&mut model, "builtin.trace", placement);
            let inspector = add(&mut model, "builtin.inspector", placement);
            let page = &model.pages()[0];
            let found = page.nodes.iter().find_map(|node| match node {
                DockNode::Split { axis, .. } => Some(*axis),
                DockNode::Tabs { .. } => None,
            });
            assert_eq!(found, axis);
            let groups = docked_groups(page);
            assert!(groups[0].widgets.contains(&trace));
            assert!(groups.last().unwrap().widgets.contains(&inspector));
        }
    }

    #[test]
    fn templates_are_valid_pages_and_empty_is_the_default() {
        assert_eq!(PageTemplate::default(), PageTemplate::Empty);
        for template in PageTemplate::ALL {
            let page = template.page("new", "New").unwrap();
            let count = page.widgets.len();
            let model = WorkspaceDefinition::new("new".into(), vec![page]).unwrap();
            assert_eq!(docked_groups(&model.pages()[0]).len(), count);
            assert_eq!(count == 0, template == PageTemplate::Empty);
        }
    }
}
