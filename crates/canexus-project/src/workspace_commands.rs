//! Transactional mutations of the portable workspace graph.

use crate::{
    DockNode, DockSplit, LoadError, RestoreAnchor, WidgetInstance, WorkspaceDefinition,
    WorkspacePage,
};

/// One portable workspace edit. No command starts an acquisition or a protocol.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceCommand {
    SelectPage {
        page: String,
    },
    AddPage {
        id: String,
        name: String,
    },
    /// Adds a prepared page, for example from a template, and selects it.
    InsertPage {
        page: Box<WorkspacePage>,
    },
    /// Duplicates portable layout and settings, remapping every dock widget reference.
    DuplicatePage {
        page: String,
        id: String,
        name: String,
        /// Old and fresh widget IDs supplied by the caller.
        widget_ids: Vec<(String, String)>,
    },
    RenamePage {
        page: String,
        name: String,
    },
    /// Explicitly changes the portable file name, not just the display title.
    RenamePageFile {
        page: String,
        new_id: String,
    },
    ReorderPage {
        page: String,
        index: usize,
    },
    RemovePage {
        page: String,
        /// Nonempty pages require explicit confirmation by the caller.
        discard_widgets: bool,
    },
    AddWidget {
        page: String,
        tabs: String,
        widget: WidgetInstance,
    },
    /// Adds a widget next to the docked widget `peer`: in a group of its own
    /// that is split beside the peer's group, or without `split` as a tab of
    /// that group. The desktop regenerates dock node IDs, so the widget ID is
    /// the stable reference.
    AddWidgetBeside {
        page: String,
        peer: String,
        split: Option<DockSplit>,
        widget: WidgetInstance,
    },
    RenameWidget {
        widget: String,
        title: String,
    },
    DuplicateWidget {
        widget: String,
        new_id: String,
        title: String,
        page: String,
        tabs: String,
    },
    MoveWidget {
        widget: String,
        page: String,
        tabs: String,
    },
    /// Parks a docked widget in its page toolbar, keeping identity and
    /// configuration.
    MinimizeWidget {
        widget: String,
    },
    /// Docks a minimized widget again on its own page, beside its recorded
    /// former neighbour when that is still docked, else in the first group.
    RestoreWidget {
        widget: String,
    },
    /// Permanently deletes a docked or minimized widget instance.
    RemoveWidget {
        widget: String,
    },
}

fn invalid(message: impl Into<String>) -> LoadError {
    LoadError::Schema {
        key_path: "workspace".to_owned(),
        message: message.into(),
    }
}

impl WorkspaceDefinition {
    /// Applies an edit to a bounded copy, validates the result and commits
    /// only on success. A failed operation leaves the workspace unchanged.
    ///
    /// Add/move/duplicate target an existing tabs node, or a fresh root tabs
    /// node when the target page has no docked root.
    pub fn apply(&mut self, command: WorkspaceCommand) -> Result<(), LoadError> {
        let mut pages = self.pages.clone();
        let mut active = self.active_page.clone();
        let mut renames = self.page_renames.clone();
        match command {
            WorkspaceCommand::SelectPage { page } => active = page,
            WorkspaceCommand::AddPage { id, name } => {
                active.clone_from(&id);
                renames.remove(&id);
                pages.push(WorkspacePage {
                    id,
                    name,
                    floating: false,
                    root: None,
                    widgets: Vec::new(),
                    nodes: Vec::new(),
                    floating_groups: Vec::new(),
                    minimized: Vec::new(),
                    anchors: Vec::new(),
                });
            }
            WorkspaceCommand::InsertPage { page } => {
                active.clone_from(&page.id);
                renames.remove(&page.id);
                pages.push(*page);
            }
            WorkspaceCommand::DuplicatePage {
                page,
                id,
                name,
                widget_ids,
            } => {
                if !crate::valid_page_name(&id) || pages.iter().any(|page| page.id == id) {
                    return Err(invalid("invalid or duplicate page file name"));
                }
                let index = page_index(&pages, &page)?;
                let mut copy = pages[index].clone();
                let count = widget_ids.len();
                let ids: std::collections::BTreeMap<_, _> = widget_ids.into_iter().collect();
                if count != ids.len() || ids.len() != copy.widgets.len() {
                    return Err(invalid(
                        "page duplication requires a complete widget ID mapping",
                    ));
                }
                for widget in &mut copy.widgets {
                    widget.id = ids
                        .get(&widget.id)
                        .ok_or_else(|| invalid("missing widget ID mapping"))?
                        .clone();
                }
                for node in &mut copy.nodes {
                    if let DockNode::Tabs {
                        widgets, active, ..
                    } = node
                    {
                        for widget in widgets {
                            *widget = ids
                                .get(widget)
                                .ok_or_else(|| invalid("missing dock widget ID mapping"))?
                                .clone();
                        }
                        *active = 0;
                    }
                }
                for anchor in &mut copy.anchors {
                    for id in [&mut anchor.widget, &mut anchor.peer] {
                        *id = ids
                            .get(id)
                            .ok_or_else(|| invalid("missing anchor widget ID mapping"))?
                            .clone();
                    }
                }
                for widget in &mut copy.minimized {
                    *widget = ids
                        .get(widget)
                        .ok_or_else(|| invalid("missing minimized widget ID mapping"))?
                        .clone();
                }
                copy.id.clone_from(&id);
                copy.name = name;
                // Opening a copy in a separate native page window is a separate action.
                copy.floating = false;
                active.clone_from(&id);
                renames.remove(&id);
                pages.insert(index + 1, copy);
            }
            WorkspaceCommand::RenamePage { page, name } => {
                find_page(&mut pages, &page)?.name = name;
            }
            WorkspaceCommand::RenamePageFile { page, new_id } => {
                if page == new_id {
                    return Ok(());
                }
                if !crate::valid_page_name(&new_id)
                    || pages.iter().any(|existing| existing.id == new_id)
                {
                    return Err(invalid("invalid or duplicate page file name"));
                }
                let renamed = find_page(&mut pages, &page)?;
                if renamed.name == page {
                    renamed.name.clone_from(&new_id);
                }
                renamed.id.clone_from(&new_id);
                if active == page {
                    active.clone_from(&new_id);
                }
                let mut sources = renames.remove(&page).unwrap_or_default();
                sources.retain(|source| source != &page && source != &new_id);
                if sources.len() >= 64 {
                    return Err(invalid(
                        "too many pending page renames; save and reopen first",
                    ));
                }
                sources.insert(0, page);
                renames.insert(new_id, sources);
            }
            WorkspaceCommand::ReorderPage { page, index } => {
                if index >= pages.len() {
                    return Err(invalid("page destination index is out of range"));
                }
                let old = page_index(&pages, &page)?;
                let page = pages.remove(old);
                pages.insert(index, page);
            }
            WorkspaceCommand::RemovePage {
                page,
                discard_widgets,
            } => {
                let index = page_index(&pages, &page)?;
                if pages.len() == 1 {
                    return Err(invalid("cannot remove the last page"));
                }
                if !discard_widgets && !pages[index].widgets.is_empty() {
                    return Err(invalid(
                        "nonempty page requires explicit removal confirmation",
                    ));
                }
                pages.remove(index);
                renames.remove(&page);
                if active == page {
                    active.clone_from(&pages[index.min(pages.len() - 1)].id);
                }
            }
            WorkspaceCommand::AddWidget { page, tabs, widget } => {
                insert_widget(find_page(&mut pages, &page)?, tabs, widget)?;
            }
            WorkspaceCommand::AddWidgetBeside {
                page,
                peer,
                split,
                widget,
            } => {
                let page = find_page(&mut pages, &page)?;
                let (tabs, _) =
                    tabs_of(page, &peer).ok_or_else(|| invalid("neighbour is not docked"))?;
                let tabs = tabs.to_owned();
                match split {
                    Some(split) => split_beside(page, &tabs, split, widget)?,
                    None => insert_widget(page, tabs, widget)?,
                }
            }
            WorkspaceCommand::RenameWidget { widget, title } => {
                let (page, index) = widget_index(&pages, &widget)?;
                pages[page].widgets[index].title = title;
            }
            WorkspaceCommand::DuplicateWidget {
                widget,
                new_id,
                title,
                page,
                tabs,
            } => {
                let (source, index) = widget_index(&pages, &widget)?;
                let mut copy = pages[source].widgets[index].clone();
                copy.id = new_id;
                copy.title = title;
                insert_widget(find_page(&mut pages, &page)?, tabs, copy)?;
            }
            WorkspaceCommand::MoveWidget { widget, page, tabs } => {
                let (source, index) = widget_index(&pages, &widget)?;
                let target = page_index(&pages, &page)?;
                if source == target
                    && pages[source].nodes.iter().any(|node| {
                        matches!(node, DockNode::Tabs { id, widgets, .. }
                            if id == &tabs && widgets.contains(&widget))
                    })
                {
                    return Ok(());
                }
                let instance = detach_widget(&mut pages[source], index)?;
                insert_widget(&mut pages[target], tabs, instance)?;
            }
            WorkspaceCommand::MinimizeWidget { widget } => {
                let (page, _) = widget_index(&pages, &widget)?;
                let page = &mut pages[page];
                if page.minimized.contains(&widget) {
                    return Ok(());
                }
                let anchor = restore_anchor(page, &widget);
                undock(page, &widget)?;
                page.anchors.retain(|anchor| anchor.widget != widget);
                page.anchors.extend(anchor);
                page.minimized.push(widget);
            }
            WorkspaceCommand::RestoreWidget { widget } => {
                let (page, index) = widget_index(&pages, &widget)?;
                let page = &mut pages[page];
                let Some(slot) = page.minimized.iter().position(|id| id == &widget) else {
                    return Ok(());
                };
                page.minimized.remove(slot);
                let anchor = page
                    .anchors
                    .iter()
                    .position(|anchor| anchor.widget == widget)
                    .map(|index| page.anchors.remove(index));
                let (tabs, split) = anchor
                    .and_then(|anchor| {
                        tabs_of(page, &anchor.peer).map(|(tabs, _)| (tabs.to_owned(), anchor.split))
                    })
                    .unwrap_or_else(|| (first_tabs(page), None));
                // Re-dock in place: the instance keeps its position in the
                // page's widget order.
                let instance = page.widgets.remove(index);
                match split {
                    Some(split) => split_beside(page, &tabs, split, instance)?,
                    None => insert_widget(page, tabs, instance)?,
                }
                if let Some(restored) = page.widgets.pop() {
                    page.widgets.insert(index, restored);
                }
            }
            WorkspaceCommand::RemoveWidget { widget } => {
                let (page, index) = widget_index(&pages, &widget)?;
                detach_widget(&mut pages[page], index)?;
            }
        }
        let mut updated = Self::new(active, pages)?;
        updated.page_renames = renames;
        *self = updated;
        Ok(())
    }
}

fn page_index(pages: &[WorkspacePage], id: &str) -> Result<usize, LoadError> {
    pages
        .iter()
        .position(|page| page.id == id)
        .ok_or_else(|| invalid("unknown page"))
}

fn find_page<'a>(
    pages: &'a mut [WorkspacePage],
    id: &str,
) -> Result<&'a mut WorkspacePage, LoadError> {
    let index = page_index(pages, id)?;
    Ok(&mut pages[index])
}

fn widget_index(pages: &[WorkspacePage], id: &str) -> Result<(usize, usize), LoadError> {
    pages
        .iter()
        .enumerate()
        .find_map(|(page, definition)| {
            definition
                .widgets
                .iter()
                .position(|widget| widget.id == id)
                .map(|index| (page, index))
        })
        .ok_or_else(|| invalid("unknown widget"))
}

fn insert_widget(
    page: &mut WorkspacePage,
    tabs: String,
    widget: WidgetInstance,
) -> Result<(), LoadError> {
    if let Some(node) = page.nodes.iter_mut().find(|node| node.id() == tabs) {
        let DockNode::Tabs {
            widgets, active, ..
        } = node
        else {
            return Err(invalid("widget destination must be a tabs node"));
        };
        *active = widgets.len();
        widgets.push(widget.id.clone());
    } else if page.root.is_none() {
        page.root = Some(tabs.clone());
        page.nodes.push(DockNode::Tabs {
            id: tabs,
            widgets: vec![widget.id.clone()],
            active: 0,
        });
    } else {
        return Err(invalid("unknown widget destination tabs"));
    }
    page.widgets.push(widget);
    Ok(())
}

fn tabs_of<'a>(page: &'a WorkspacePage, widget: &str) -> Option<(&'a str, &'a [String])> {
    page.nodes.iter().find_map(|node| match node {
        DockNode::Tabs { id, widgets, .. } if widgets.iter().any(|w| w == widget) => {
            Some((id.as_str(), widgets.as_slice()))
        }
        _ => None,
    })
}

/// The first tabs group of the page, or a fresh root group name.
fn first_tabs(page: &WorkspacePage) -> String {
    page.nodes
        .iter()
        .find_map(|node| match node {
            DockNode::Tabs { id, .. } => Some(id.clone()),
            DockNode::Split { .. } => None,
        })
        .unwrap_or_else(|| "root".into())
}

/// A widget of the subtree `node`, nearest to its first or second edge.
fn edge_widget(page: &WorkspacePage, node: &str, first: bool) -> Option<String> {
    match page.nodes.iter().find(|candidate| candidate.id() == node)? {
        DockNode::Tabs { widgets, .. } => widgets.first().cloned(),
        DockNode::Split {
            first: a,
            second: b,
            ..
        } => edge_widget(page, if first { a } else { b }, first),
    }
}

/// Records a docked widget's neighbour: a tab peer, or the adjacent group of
/// its parent split with axis, ratio and side.
fn restore_anchor(page: &WorkspacePage, widget: &str) -> Option<RestoreAnchor> {
    let (tabs, members) = tabs_of(page, widget)?;
    if let Some(peer) = members.iter().find(|member| *member != widget) {
        return Some(RestoreAnchor {
            widget: widget.to_owned(),
            peer: peer.clone(),
            split: None,
        });
    }
    let (axis, ratio_per_mille, first, sibling) =
        page.nodes.iter().find_map(|node| match node {
            DockNode::Split {
                axis,
                ratio_per_mille,
                first,
                second,
                ..
            } if first == tabs => Some((*axis, *ratio_per_mille, true, second)),
            DockNode::Split {
                axis,
                ratio_per_mille,
                first,
                second,
                ..
            } if second == tabs => Some((*axis, *ratio_per_mille, false, first)),
            _ => None,
        })?;
    // The neighbour touching the widget's side of the split.
    let peer = edge_widget(page, sibling, first)?;
    Some(RestoreAnchor {
        widget: widget.to_owned(),
        peer,
        split: Some(DockSplit {
            axis,
            ratio_per_mille,
            first,
        }),
    })
}

/// Replaces the `tabs` group with a split of itself and a new group holding
/// `widget`, keeping the group's position in its parent or window.
fn split_beside(
    page: &mut WorkspacePage,
    tabs: &str,
    split: DockSplit,
    widget: WidgetInstance,
) -> Result<(), LoadError> {
    if !page
        .nodes
        .iter()
        .any(|node| matches!(node, DockNode::Tabs { id, .. } if id == tabs))
    {
        return Err(invalid("split target must be a tabs node"));
    }
    if !(1..=999).contains(&split.ratio_per_mille) {
        return Err(invalid("split ratio must be 1..=999 per mille"));
    }
    let fresh = |stem: &str| {
        (0..=page.nodes.len())
            .map(|n| format!("{stem}-{n}"))
            .find(|id| page.nodes.iter().all(|node| node.id() != id))
            .unwrap_or_else(|| stem.to_owned())
    };
    let group = fresh("group");
    let parent = fresh("split");
    for node in &mut page.nodes {
        if let DockNode::Split { first, second, .. } = node {
            for child in [first, second] {
                if child == tabs {
                    child.clone_from(&parent);
                }
            }
        }
    }
    if page.root.as_deref() == Some(tabs) {
        page.root = Some(parent.clone());
    }
    for floating in &mut page.floating_groups {
        if floating.root == tabs {
            floating.root.clone_from(&parent);
        }
    }
    let (first, second) = if split.first {
        (group.clone(), tabs.to_owned())
    } else {
        (tabs.to_owned(), group.clone())
    };
    page.nodes.push(DockNode::Split {
        id: parent,
        axis: split.axis,
        ratio_per_mille: split.ratio_per_mille,
        first,
        second,
    });
    page.nodes.push(DockNode::Tabs {
        id: group,
        widgets: vec![widget.id.clone()],
        active: 0,
    });
    page.widgets.push(widget);
    Ok(())
}

pub(crate) fn detach_widget(
    page: &mut WorkspacePage,
    index: usize,
) -> Result<WidgetInstance, LoadError> {
    let instance = page.widgets.remove(index);
    page.anchors
        .retain(|anchor| anchor.widget != instance.id && anchor.peer != instance.id);
    if let Some(slot) = page.minimized.iter().position(|id| id == &instance.id) {
        page.minimized.remove(slot);
    } else {
        undock(page, &instance.id)?;
    }
    Ok(instance)
}

/// Removes a widget's dock placement and prunes the emptied tabs node,
/// leaving the instance itself on the page.
fn undock(page: &mut WorkspacePage, widget: &str) -> Result<(), LoadError> {
    let mut empty_tabs = None;
    let mut found = false;
    for node in &mut page.nodes {
        let DockNode::Tabs {
            id,
            widgets,
            active,
        } = node
        else {
            continue;
        };
        if let Some(index) = widgets.iter().position(|id| id == widget) {
            found = true;
            widgets.remove(index);
            if widgets.is_empty() {
                empty_tabs = Some(id.clone());
            } else if *active > index {
                *active -= 1;
            } else if *active == index {
                *active = index.min(widgets.len() - 1);
            }
            break;
        }
    }
    if !found {
        return Err(invalid("widget has no dock placement"));
    }
    if let Some(id) = empty_tabs {
        prune_empty_tabs(page, &id)?;
    }
    Ok(())
}

fn prune_empty_tabs(page: &mut WorkspacePage, id: &str) -> Result<(), LoadError> {
    page.nodes.retain(|node| node.id() != id);
    if page.root.as_deref() == Some(id) {
        page.root = None;
        return Ok(());
    }
    if let Some(index) = page
        .floating_groups
        .iter()
        .position(|group| group.root == id)
    {
        page.floating_groups.remove(index);
        return Ok(());
    }
    let (parent, sibling) = page
        .nodes
        .iter()
        .find_map(|node| match node {
            DockNode::Split {
                id: parent,
                first,
                second,
                ..
            } if first == id => Some((parent.clone(), second.clone())),
            DockNode::Split {
                id: parent,
                first,
                second,
                ..
            } if second == id => Some((parent.clone(), first.clone())),
            _ => None,
        })
        .ok_or_else(|| invalid("empty tabs have no parent"))?;
    page.nodes.retain(|node| node.id() != parent);
    if page.root.as_ref() == Some(&parent) {
        page.root = Some(sibling);
    } else if let Some(group) = page
        .floating_groups
        .iter_mut()
        .find(|group| group.root == parent)
    {
        group.root = sibling;
    } else {
        for node in &mut page.nodes {
            if let DockNode::Split { first, second, .. } = node {
                if *first == parent {
                    *first = sibling;
                    return Ok(());
                }
                if *second == parent {
                    *second = sibling;
                    return Ok(());
                }
            }
        }
        return Err(invalid("split has no parent"));
    }
    Ok(())
}
