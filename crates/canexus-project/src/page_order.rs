//! Node names and entry order of a saved page, chosen so that independent
//! changes touch different lines for version control.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use crate::{DockNode, WorkspacePage};

/// One bit per widget; a workspace has at most 256 widgets.
type Widgets = [u64; crate::MAX_WORKSPACE_WIDGETS.div_ceil(64)];

fn common(a: &Widgets, b: &Widgets) -> u32 {
    a.iter().zip(b).map(|(a, b)| (a & b).count_ones()).sum()
}

fn different(a: &Widgets, b: &Widgets) -> u32 {
    a.iter().zip(b).map(|(a, b)| (a ^ b).count_ones()).sum()
}

/// Position names of the desktop. They say nothing about a node, because it
/// numbers all nodes anew on every capture.
fn numbered(id: &str) -> bool {
    id.strip_prefix("node-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// What a node holds: the widgets of a group, or those of both split sides.
struct Content<'a> {
    id: &'a str,
    split: bool,
    first: Widgets,
    second: Widgets,
    /// First widget of the group or of the second side. No other node of the
    /// same kind has the same one.
    key: &'a str,
    /// Position of the node in the docked trees.
    position: usize,
}

/// Lists the nodes in tree order; `None` if the page is not a proper tree.
fn contents<'a>(page: &'a WorkspacePage, bits: &BTreeMap<&str, usize>) -> Option<Vec<Content<'a>>> {
    /// Returns the widgets below `id` and the first one of them.
    fn visit<'a>(
        page: &'a WorkspacePage,
        id: &str,
        bits: &BTreeMap<&str, usize>,
        found: &mut Vec<Content<'a>>,
    ) -> Option<(Widgets, &'a str)> {
        if found.iter().any(|content| content.id == id) {
            return None;
        }
        let node = page.nodes.iter().find(|node| node.id() == id)?;
        let index = found.len();
        found.push(Content {
            id: node.id(),
            split: false,
            first: Widgets::default(),
            second: Widgets::default(),
            key: "",
            position: index,
        });
        match node {
            DockNode::Tabs { widgets, .. } => {
                let mut held = Widgets::default();
                for widget in widgets {
                    let bit = *bits.get(widget.as_str())?;
                    *held.get_mut(bit / 64)? |= 1 << (bit % 64);
                }
                let key = widgets.first()?.as_str();
                found[index].first = held;
                found[index].key = key;
                Some((held, key))
            }
            DockNode::Split { first, second, .. } => {
                let (first, start) = visit(page, first, bits, found)?;
                let (second, key) = visit(page, second, bits, found)?;
                found[index].split = true;
                found[index].first = first;
                found[index].second = second;
                found[index].key = key;
                let mut all = first;
                all.iter_mut().zip(second).for_each(|(a, b)| *a |= b);
                Some((all, start))
            }
        }
    }
    let mut found = Vec::with_capacity(page.nodes.len());
    let roots = page.floating_groups.iter().map(|group| &group.root);
    for root in page.root.iter().chain(roots) {
        visit(page, root, bits, &mut found)?;
    }
    (found.len() == page.nodes.len()).then_some(found)
}

/// Pairs each node with the most similar saved one: `(new, old)` positions.
fn pairs(new: &[Content<'_>], old: &[Content<'_>]) -> BTreeMap<usize, usize> {
    let mut candidates = Vec::new();
    for a in new {
        for b in old.iter().filter(|b| b.split == a.split) {
            let (first, second) = (common(&a.first, &b.first), common(&a.second, &b.second));
            if first == 0 || (a.split && second == 0) {
                continue;
            }
            let rest = different(&a.first, &b.first) + different(&a.second, &b.second);
            candidates.push((Reverse(first + second), rest, a.position, b.position));
        }
    }
    candidates.sort_unstable();
    let mut result = BTreeMap::new();
    let mut taken = BTreeSet::new();
    for (_, _, a, b) in candidates {
        if !result.contains_key(&a) && taken.insert(b) {
            result.insert(a, b);
        }
    }
    result
}

/// Gives the nodes and widgets of `page` their saved names and order. What
/// is already in `saved` keeps both; anything new is named after a widget and
/// inserted by name, so that two people rarely add at the same place.
pub(crate) fn arrange(page: &mut WorkspacePage, saved: Option<&WorkspacePage>) {
    let widgets: BTreeSet<&str> = page
        .widgets
        .iter()
        .chain(saved.iter().flat_map(|page| &page.widgets))
        .map(|widget| widget.id.as_str())
        .collect();
    let bits: BTreeMap<_, _> = widgets.into_iter().zip(0..).collect();
    let names = contents(page, &bits).map(|new| {
        let old = saved
            .and_then(|page| contents(page, &bits))
            .unwrap_or_default();
        names(&new, &old)
    });
    if let Some(names) = names {
        rename(page, &names);
    }
    let old = |ids: Vec<&str>| ids.into_iter().map(str::to_owned).collect::<Vec<_>>();
    let nodes = saved.map_or(Vec::new(), |page| {
        old(page.nodes.iter().map(DockNode::id).collect())
    });
    let widgets = saved.map_or(Vec::new(), |page| {
        old(page.widgets.iter().map(|w| w.id.as_str()).collect())
    });
    order(&mut page.nodes, &nodes, DockNode::id);
    order(&mut page.widgets, &widgets, |widget| &widget.id);
}

fn names(new: &[Content<'_>], old: &[Content<'_>]) -> BTreeMap<String, String> {
    let pairs = pairs(new, old);
    // The same tree keeps numbered names too: moving a splitter must not
    // rename anything.
    let same = new.len() == old.len() && (0..new.len()).all(|i| pairs.get(&i) == Some(&i));
    let mut names = BTreeMap::new();
    let mut used: BTreeSet<String> = new
        .iter()
        .filter(|node| !numbered(node.id))
        .map(|node| node.id.to_owned())
        .collect();
    let mut open = Vec::new();
    for node in new {
        if !numbered(node.id) {
            names.insert(node.id.to_owned(), node.id.to_owned());
            continue;
        }
        let kept = pairs
            .get(&node.position)
            .map(|index| old[*index].id)
            .filter(|id| (same || !numbered(id)) && !used.contains(*id));
        if let Some(id) = kept {
            used.insert(id.to_owned());
            names.insert(node.id.to_owned(), id.to_owned());
        } else {
            open.push(node);
        }
    }
    for node in open {
        let kind = if node.split { "split" } else { "tabs" };
        let short: String = node.key.chars().take(8).collect();
        let base = format!("{kind}-{short}");
        let mut name = base.clone();
        let mut suffix = 2;
        while !used.insert(name.clone()) {
            name = format!("{base}-{suffix}");
            suffix += 1;
        }
        names.insert(node.id.to_owned(), name);
    }
    names
}

fn rename(page: &mut WorkspacePage, names: &BTreeMap<String, String>) {
    let set = |id: &mut String| {
        if let Some(name) = names.get(id) {
            id.clone_from(name);
        }
    };
    for node in &mut page.nodes {
        match node {
            DockNode::Tabs { id, .. } => set(id),
            DockNode::Split {
                id, first, second, ..
            } => [id, first, second].into_iter().for_each(set),
        }
    }
    let roots = page.floating_groups.iter_mut().map(|group| &mut group.root);
    page.root.iter_mut().chain(roots).for_each(set);
}

/// Keeps the saved order and puts each new entry before the first greater one.
fn order<T>(entries: &mut Vec<T>, saved: &[String], id: impl Fn(&T) -> &str) {
    let place: BTreeMap<&str, usize> = saved.iter().map(String::as_str).zip(0..).collect();
    let (mut kept, mut added): (Vec<T>, Vec<T>) = entries
        .drain(..)
        .partition(|entry| place.contains_key(id(entry)));
    kept.sort_by_key(|entry| place[id(entry)]);
    added.sort_by(|a, b| id(a).cmp(id(b)));
    for entry in added {
        let index = kept
            .iter()
            .position(|other| id(other) > id(&entry))
            .unwrap_or(kept.len());
        kept.insert(index, entry);
    }
    *entries = kept;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DockAxis, WidgetInstance};

    fn page(widgets: &[&str], nodes: Vec<DockNode>, root: &str) -> WorkspacePage {
        WorkspacePage {
            id: "main".into(),
            name: "Main".into(),
            floating: false,
            root: Some(root.into()),
            widgets: widgets
                .iter()
                .map(|id| WidgetInstance {
                    id: (*id).into(),
                    kind: "vendor.view".into(),
                    title: "View".into(),
                    configuration_version: 1,
                    configuration: String::new(),
                })
                .collect(),
            nodes,
            floating_groups: vec![],
            minimized: vec![],
            anchors: vec![],
        }
    }
    fn tabs(id: &str, widgets: &[&str]) -> DockNode {
        DockNode::Tabs {
            id: id.into(),
            widgets: widgets.iter().map(|w| (*w).into()).collect(),
            active: 0,
        }
    }
    fn split(id: &str, ratio: u16, first: &str, second: &str) -> DockNode {
        DockNode::Split {
            id: id.into(),
            axis: DockAxis::Horizontal,
            ratio_per_mille: ratio,
            first: first.into(),
            second: second.into(),
        }
    }
    fn ids(page: &WorkspacePage) -> Vec<&str> {
        page.nodes.iter().map(DockNode::id).collect()
    }

    fn saved() -> WorkspacePage {
        let nodes = vec![
            split("node-0", 300, "node-1", "node-2"),
            tabs("node-1", &["bbbb"]),
            tabs("node-2", &["dddd"]),
        ];
        let mut page = page(&["dddd", "bbbb"], nodes, "node-0");
        arrange(&mut page, None);
        page
    }

    #[test]
    fn new_names_come_from_the_widgets_and_are_sorted() {
        let page = saved();
        assert_eq!(ids(&page), ["split-dddd", "tabs-bbbb", "tabs-dddd"]);
        assert_eq!(page.root.as_deref(), Some("split-dddd"));
        let widgets: Vec<_> = page.widgets.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(widgets, ["bbbb", "dddd"]);
    }

    #[test]
    fn docking_in_front_keeps_all_other_nodes() {
        let old = saved();
        // The desktop numbers every node anew.
        let nodes = vec![
            split("node-0", 300, "node-1", "node-4"),
            split("node-1", 500, "node-2", "node-3"),
            tabs("node-2", &["cccc"]),
            tabs("node-3", &["bbbb"]),
            tabs("node-4", &["dddd"]),
        ];
        let mut new = page(&["bbbb", "dddd", "cccc"], nodes, "node-0");
        arrange(&mut new, Some(&old));
        for node in &old.nodes {
            let kept = new.nodes.iter().find(|n| n.id() == node.id()).unwrap();
            if let DockNode::Tabs { .. } = node {
                assert_eq!(kept, node);
            }
        }
        assert_eq!(
            ids(&new),
            [
                "split-bbbb",
                "split-dddd",
                "tabs-bbbb",
                "tabs-cccc",
                "tabs-dddd"
            ]
        );
        let widgets: Vec<_> = new.widgets.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(widgets, ["bbbb", "cccc", "dddd"]);
    }

    #[test]
    fn a_moved_splitter_renames_nothing_even_in_a_numbered_file() {
        let nodes = |ratio| {
            vec![
                split("node-0", ratio, "node-1", "node-2"),
                tabs("node-1", &["bbbb"]),
                tabs("node-2", &["dddd"]),
            ]
        };
        let old = page(&["dddd", "bbbb"], nodes(300), "node-0");
        let mut new = page(&["bbbb", "dddd"], nodes(400), "node-0");
        arrange(&mut new, Some(&old));
        assert_eq!(new, page(&["dddd", "bbbb"], nodes(400), "node-0"));
    }

    #[test]
    fn chosen_names_stay_and_derived_names_are_unique() {
        let nodes = vec![
            split("node-0", 300, "tabs-same-lon", "node-2"),
            tabs("tabs-same-lon", &["x"]),
            tabs("node-2", &["same-long-name"]),
        ];
        let mut page = page(&["x", "same-long-name"], nodes, "node-0");
        arrange(&mut page, None);
        assert_eq!(
            ids(&page),
            ["split-same-lon", "tabs-same-lon", "tabs-same-lon-2"]
        );
    }
}
