//! Validated projection between portable CANexus pages and the next Craft dock model.
//!
//! The project model remains authoritative. Never serialize Craft's native placement into a page.

use std::collections::{HashMap, HashSet};

use canexus_project::{DockAxis, DockNode, FloatingGroup, WorkspaceDefinition, WorkspacePage};
use craft_behavior::{
    dock::{Floating, Layout, Node, SplitSize, Workspace},
    Axis,
};
use eframe::egui;

/// Projects one validated page; unsupported floating split trees are reported without data loss.
pub(crate) fn import_page(page: &WorkspacePage) -> Result<Workspace<String>, String> {
    validate(page)?;
    let nodes: HashMap<_, _> = page.nodes.iter().map(|node| (node.id(), node)).collect();
    let root = page
        .root
        .as_deref()
        .map(|id| import_node(id, &nodes))
        .transpose()?;
    let mut floating = Vec::with_capacity(page.floating_groups.len());
    for (index, group) in page.floating_groups.iter().enumerate() {
        let Node::Tabs { panels, active, .. } = import_node(&group.root, &nodes)? else {
            return Err("Floating split trees require a lossless column adapter".into());
        };
        let rect = egui::Rect::from_min_size(
            egui::pos2(32.0, 32.0),
            egui::vec2(group.width as f32, group.height as f32),
        );
        floating.push(Floating::single(index as u64 + 1, panels, active, rect));
    }
    let workspace = Workspace::new(Layout::new(root, floating));
    workspace.validate().map_err(|error| error.to_string())?;
    Ok(workspace)
}

fn validate(page: &WorkspacePage) -> Result<(), String> {
    WorkspaceDefinition::new(page.id.clone(), vec![page.clone()])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn import_node(id: &str, nodes: &HashMap<&str, &DockNode>) -> Result<Node<String>, String> {
    match nodes.get(id).ok_or("Unknown dock node")? {
        DockNode::Tabs {
            widgets, active, ..
        } => Ok(Node::tabs(widgets.clone(), *active)),
        DockNode::Split {
            axis,
            ratio_per_mille,
            first,
            second,
            ..
        } => Ok(Node::split(
            match axis {
                DockAxis::Horizontal => Axis::X,
                DockAxis::Vertical => Axis::Y,
            },
            SplitSize::Ratio(f32::from(*ratio_per_mille) / 1000.0),
            import_node(first, nodes)?,
            import_node(second, nodes)?,
        )),
    }
}

/// Creates a validated draft, preserving provider configuration and stable widget identities.
/// Unsupported topology is an error, never a partial save or a silently flattened layout.
pub(crate) fn export_page(
    previous: &WorkspacePage,
    workspace: &Workspace<String>,
) -> Result<WorkspacePage, String> {
    workspace.validate().map_err(|error| error.to_string())?;
    if !workspace.hidden().is_empty() {
        return Err("Close widgets through the project catalog, not the dock model".into());
    }
    let mut builder = NodeBuilder::new(&previous.nodes);
    let layout = workspace.layout();
    let root = layout
        .root
        .as_ref()
        .map(|node| builder.add(node))
        .transpose()?;
    let mut floating_groups = Vec::with_capacity(layout.floating.len());
    for window in &layout.floating {
        let [group] = window.groups() else {
            return Err("Multiple groups in a floating column are not yet portable".into());
        };
        if window.column.iconic || group.minimized {
            return Err("Collapsed floating columns are not yet portable".into());
        }
        let root = builder.add_tabs(&group.panels, group.active);
        floating_groups.push(FloatingGroup {
            root,
            width: logical_dimension(window.rect.width())?,
            height: logical_dimension(window.rect.height())?,
        });
    }
    let mut draft = previous.clone();
    draft.root = root;
    draft.floating_groups = floating_groups;
    // Keep existing node order to avoid no-op changes and unnecessary Git diffs.
    let mut nodes = builder.nodes;
    nodes.sort_by_key(|node| {
        previous
            .nodes
            .iter()
            .position(|old| old.id() == node.id())
            .unwrap_or(usize::MAX)
    });
    draft.nodes = nodes;
    validate(&draft)?;
    Ok(draft)
}

fn logical_dimension(value: f32) -> Result<u32, String> {
    if !value.is_finite() || !(64.0..=16_384.0).contains(&value) {
        return Err("Invalid portable floating dimension".into());
    }
    Ok(value.round() as u32)
}

struct NodeBuilder<'a> {
    previous: &'a [DockNode],
    used: HashSet<String>,
    nodes: Vec<DockNode>,
    next: usize,
}

impl<'a> NodeBuilder<'a> {
    fn new(previous: &'a [DockNode]) -> Self {
        Self {
            previous,
            used: HashSet::new(),
            nodes: Vec::new(),
            next: 0,
        }
    }

    fn id(&mut self, matches: impl Fn(&DockNode) -> bool) -> String {
        if let Some(node) = self
            .previous
            .iter()
            .find(|node| !self.used.contains(node.id()) && matches(node))
        {
            let id = node.id().to_owned();
            self.used.insert(id.clone());
            return id;
        }
        loop {
            let id = format!("craft-node-{}", self.next);
            self.next += 1;
            if !self.previous.iter().any(|node| node.id() == id) && self.used.insert(id.clone()) {
                return id;
            }
        }
    }

    fn add_tabs(&mut self, panels: &[String], active: usize) -> String {
        let id = self.id(|node| {
            matches!(node, DockNode::Tabs { widgets, .. }
                if widgets.len() == panels.len() && widgets.iter().all(|widget| panels.contains(widget)))
        });
        self.nodes.push(DockNode::Tabs {
            id: id.clone(),
            widgets: panels.to_vec(),
            active,
        });
        id
    }

    fn add(&mut self, node: &Node<String>) -> Result<String, String> {
        match node {
            Node::Tabs { panels, active, .. } => Ok(self.add_tabs(panels, *active)),
            Node::Split {
                axis,
                size,
                first,
                second,
                ..
            } => {
                let axis = match axis {
                    Axis::X => DockAxis::Horizontal,
                    Axis::Y => DockAxis::Vertical,
                    _ => return Err("Unknown split axis".into()),
                };
                let SplitSize::Ratio(ratio) = size else {
                    return Err("Fixed-point split sizes need a portable ratio projection".into());
                };
                if !ratio.is_finite() || !(0.001..=0.999).contains(ratio) {
                    return Err("Invalid portable split ratio".into());
                }
                let first = self.add(first)?;
                let second = self.add(second)?;
                let id = self.id(|node| {
                    matches!(node, DockNode::Split { axis: old_axis, first: a, second: b, .. }
                        if *old_axis == axis && a == &first && b == &second)
                });
                self.nodes.push(DockNode::Split {
                    id: id.clone(),
                    axis,
                    ratio_per_mille: (ratio * 1000.0).round() as u16,
                    first,
                    second,
                });
                Ok(id)
            }
            _ => Err("Dock columns and accordion nodes require portable schema support".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_project::WidgetInstance;
    use craft_behavior::dock::{Action, DockPlacement, Permissions};

    fn page() -> WorkspacePage {
        WorkspacePage {
            id: "analysis".into(),
            name: "Analysis".into(),
            floating: false,
            root: Some("split".into()),
            widgets: ["trace", "plot", "missing"]
                .into_iter()
                .map(|id| WidgetInstance {
                    id: id.into(),
                    kind: "plugin.example".into(),
                    title: id.into(),
                    configuration_version: 1,
                    configuration: "provider-owned".into(),
                })
                .collect(),
            nodes: vec![
                DockNode::Split {
                    id: "split".into(),
                    axis: DockAxis::Horizontal,
                    ratio_per_mille: 650,
                    first: "left".into(),
                    second: "right".into(),
                },
                DockNode::Tabs {
                    id: "left".into(),
                    widgets: vec!["trace".into()],
                    active: 0,
                },
                DockNode::Tabs {
                    id: "right".into(),
                    widgets: vec!["plot".into()],
                    active: 0,
                },
                DockNode::Tabs {
                    id: "detached".into(),
                    widgets: vec!["missing".into()],
                    active: 0,
                },
            ],
            floating_groups: vec![FloatingGroup {
                root: "detached".into(),
                width: 400,
                height: 300,
            }],
            minimized: Vec::new(),
            anchors: Vec::new(),
        }
    }

    #[test]
    fn unchanged_page_round_trips_without_rewriting_ids_or_provider_data() {
        let page = page();
        let workspace = import_page(&page).unwrap();
        assert_eq!(export_page(&page, &workspace).unwrap(), page);
    }

    #[test]
    fn docking_action_preserves_widget_payloads_and_exactly_once_placement() {
        let page = page();
        let mut workspace = import_page(&page).unwrap();
        workspace
            .apply(
                Action::move_beside("plot".into(), "trace".into(), DockPlacement::tab(None)),
                false,
                |_| Permissions::ALL,
            )
            .unwrap();
        let updated = export_page(&page, &workspace).unwrap();
        assert_eq!(updated.widgets, page.widgets);
        assert_eq!(updated.floating_groups, page.floating_groups);
        assert!(updated.nodes.iter().any(|node| {
            matches!(node, DockNode::Tabs { widgets, .. } if widgets == &["trace", "plot"])
        }));
        let reloaded = import_page(&updated).unwrap();
        assert_eq!(export_page(&updated, &reloaded).unwrap(), updated);
    }

    #[test]
    fn float_and_redock_keep_widget_identity_and_configuration() {
        let page = page();
        let mut workspace = import_page(&page).unwrap();
        workspace
            .apply(
                Action::float(
                    "trace".into(),
                    egui::Rect::from_min_size(egui::pos2(40.0, 40.0), egui::vec2(400.0, 300.0)),
                ),
                false,
                |_| Permissions::ALL,
            )
            .unwrap();
        let detached = export_page(&page, &workspace).unwrap();
        assert_eq!(detached.floating_groups.len(), 2);
        assert_eq!(detached.widgets, page.widgets);
        workspace
            .apply(
                Action::move_beside("trace".into(), "plot".into(), DockPlacement::tab(None)),
                false,
                |_| Permissions::ALL,
            )
            .unwrap();
        let redocked = export_page(&detached, &workspace).unwrap();
        assert_eq!(redocked.floating_groups.len(), 1);
        assert_eq!(redocked.widgets, page.widgets);
    }

    #[test]
    fn invalid_project_layout_is_rejected_before_projection() {
        let mut page = page();
        page.root = Some("unknown".into());
        assert!(import_page(&page).is_err());
    }

    #[test]
    fn floating_split_tree_is_not_silently_flattened() {
        let mut page = page();
        page.root = None;
        page.floating_groups[0].root = "split".into();
        page.floating_groups.push(FloatingGroup {
            root: "detached".into(),
            width: 400,
            height: 300,
        });
        assert!(import_page(&page).is_err());
    }

    #[test]
    fn fixed_split_is_not_silently_converted() {
        let page = page();
        let original = import_page(&page).unwrap();
        let layout = original.layout();
        let root = Node::split(
            Axis::X,
            SplitSize::FixedFirst(200.0),
            Node::tabs(vec!["trace".to_owned()], 0),
            Node::tabs(vec!["plot".to_owned()], 0),
        );
        let changed = Workspace::new(Layout::new(Some(root), layout.floating.clone()));
        assert!(export_page(&page, &changed).is_err());
    }

    #[test]
    fn local_float_position_does_not_change_portable_page() {
        let page = page();
        let original = import_page(&page).unwrap();
        let mut layout = original.layout().clone();
        layout.floating[0].rect = layout.floating[0].rect.translate(egui::vec2(80.0, 30.0));
        assert_eq!(export_page(&page, &Workspace::new(layout)).unwrap(), page);
    }
}
