//! Adapts a dock tree to the room it is shown in (ADR-015, "Other screens and
//! larger text"). Where there is not enough room, the smaller of two
//! neighbours becomes a tab of the other one. The result is only shown:
//! [`Fitted::unfold`] takes what the user does in it back to the full tree.

use craft_ui::{
    docking::Node,
    layout::{SplitAxis, SplitSize},
};
use eframe::egui::Vec2;

/// Rounding of the renderer must not decide whether a widget has room.
const TOLERANCE: f32 = 1.0;

/// Sizes in points that say how much room a tree needs.
pub(crate) struct Measure<'a, P> {
    /// The smallest useful size of a widget without its tabs.
    pub(crate) least: &'a dyn Fn(&P) -> Vec2,
    pub(crate) tabs: f32,
    pub(crate) gap: f32,
}

/// One neighbour that was made a tab, with what is needed to put it back.
#[derive(Clone, Debug, PartialEq)]
struct Fold<P> {
    moved: Node<P>,
    /// The widgets on the other side of the removed split.
    peers: Vec<P>,
    axis: SplitAxis,
    size: SplitSize,
    first: bool,
}

/// A tree as it is shown.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fitted<P> {
    pub(crate) root: Node<P>,
    folds: Vec<Fold<P>>,
    /// Front tabs of the full tree.
    fronts: Vec<P>,
}

fn along(size: Vec2, axis: SplitAxis) -> f32 {
    match axis {
        SplitAxis::Horizontal => size.x,
        SplitAxis::Vertical => size.y,
    }
}

fn with(mut size: Vec2, axis: SplitAxis, value: f32) -> Vec2 {
    match axis {
        SplitAxis::Horizontal => size.x = value,
        SplitAxis::Vertical => size.y = value,
    }
    size
}

/// Every tab group, from left to right and top to bottom.
pub(crate) fn groups<P>(root: &Node<P>) -> Vec<(&[P], usize)> {
    fn collect<'a, P>(node: &'a Node<P>, all: &mut Vec<(&'a [P], usize)>) {
        match node {
            Node::Tabs { panels, active } => all.push((panels, *active)),
            Node::Split { first, second, .. } => {
                collect(first, all);
                collect(second, all);
            }
            _ => {}
        }
    }
    let mut all = Vec::new();
    collect(root, &mut all);
    all
}

/// The widget in front of every tab group.
pub(crate) fn fronts<P: Copy>(root: &Node<P>) -> Vec<P> {
    groups(root)
        .into_iter()
        .filter_map(|(panels, active)| panels.get(active).copied())
        .collect()
}

fn panels<P: Copy>(node: &Node<P>) -> Vec<P> {
    groups(node)
        .into_iter()
        .flat_map(|(panels, _)| panels.iter().copied())
        .collect()
}

fn each_group<P>(node: &mut Node<P>, change: &mut impl FnMut(&mut Vec<P>, &mut usize)) {
    match node {
        Node::Tabs { panels, active } => change(panels, active),
        Node::Split { first, second, .. } => {
            each_group(first, change);
            each_group(second, change);
        }
        _ => {}
    }
}

fn node_at<'a, P>(mut node: &'a Node<P>, path: &[bool]) -> &'a Node<P> {
    for second_child in path {
        if let Node::Split { first, second, .. } = node {
            node = if *second_child { second } else { first };
        }
    }
    node
}

fn node_at_mut<'a, P>(node: &'a mut Node<P>, path: &[bool]) -> &'a mut Node<P> {
    match (path.split_first(), node) {
        (Some((second_child, rest)), Node::Split { first, second, .. }) => {
            node_at_mut(if *second_child { second } else { first }, rest)
        }
        (_, node) => node,
    }
}

fn empty<P>() -> Node<P> {
    Node::Tabs {
        panels: Vec::new(),
        active: 0,
    }
}

/// Part of the room the first side of a split gets.
fn share(size: SplitSize) -> f32 {
    match size {
        SplitSize::Ratio(ratio) => ratio.clamp(0.0, 1.0),
        // Without the measured room a fixed size says nothing about its part.
        SplitSize::FixedFirst(_) | SplitSize::FixedSecond(_) => 0.5,
    }
}

/// The group of `node` that borders the other side of a split and has the
/// largest area: its path and that area.
fn border<P>(node: &Node<P>, axis: SplitAxis, start: bool) -> (Vec<bool>, f32) {
    let Node::Split {
        axis: own,
        size,
        first,
        second,
    } = node
    else {
        return (Vec::new(), 1.0);
    };
    let part = share(*size);
    let side = |second_child: bool| {
        let (child, part) = if second_child {
            (second, 1.0 - part)
        } else {
            (first, part)
        };
        let (mut path, area) = border(child, axis, start);
        path.insert(0, second_child);
        (path, area * part)
    };
    if *own == axis {
        return side(!start);
    }
    let (above, below) = (side(false), side(true));
    if below.1 > above.1 {
        below
    } else {
        above
    }
}

/// Area of the largest group and of all others.
fn areas<P>(node: &Node<P>) -> (f32, f32) {
    let Node::Split {
        size,
        first,
        second,
        ..
    } = node
    else {
        return (1.0, 0.0);
    };
    let part = share(*size);
    let (a, b) = (areas(first), areas(second));
    let (a, b) = (
        (a.0 * part, a.1 * part),
        (b.0 * (1.0 - part), b.1 * (1.0 - part)),
    );
    (a.0.max(b.0), a.1 + b.1 + a.0.min(b.0))
}

fn largest_front<P: Copy>(node: &Node<P>) -> Option<P> {
    match node {
        Node::Tabs { panels, active } => panels.get(*active).copied(),
        Node::Split {
            size,
            first,
            second,
            ..
        } => {
            let part = share(*size);
            let more_first = areas(first).0 * part >= areas(second).0 * (1.0 - part);
            largest_front(if more_first { first } else { second })
        }
        _ => None,
    }
}

/// One side of a split that could become tabs of the group beside it.
struct Candidate {
    path: Vec<bool>,
    first: bool,
    /// Path of the group in the side that stays.
    target: Vec<bool>,
    /// The moved side has a larger group than the one it goes to.
    in_front: bool,
    /// Area of the groups that are no longer visible.
    hidden: f32,
}

/// Both sides of every split.
fn candidates<P>(node: &Node<P>) -> Vec<Candidate> {
    fn collect<P>(node: &Node<P>, area: f32, path: &mut Vec<bool>, all: &mut Vec<Candidate>) {
        let Node::Split {
            axis,
            size,
            first,
            second,
        } = node
        else {
            return;
        };
        let part = share(*size);
        for move_first in [true, false] {
            let (moved, stays, part) = if move_first {
                (first, second, part)
            } else {
                (second, first, 1.0 - part)
            };
            let (target, target_area) = border(stays, *axis, move_first);
            let target_area = target_area * (1.0 - part);
            let (most, rest) = areas(moved);
            all.push(Candidate {
                path: path.clone(),
                first: move_first,
                target,
                in_front: most * part > target_area,
                hidden: area * (rest * part + (most * part).min(target_area)),
            });
        }
        for (second_child, child, part) in [(false, first, part), (true, second, 1.0 - part)] {
            path.push(second_child);
            collect(child, area * part, path, all);
            path.pop();
        }
    }
    let mut all = Vec::new();
    collect(node, 1.0, &mut Vec::new(), &mut all);
    all
}

/// The tree after a fold and the record to undo it.
fn fold<P: Copy + Eq>(root: &Node<P>, candidate: &Candidate) -> Option<(Node<P>, Fold<P>)> {
    let mut tree = root.clone();
    let place = node_at_mut(&mut tree, &candidate.path);
    let Node::Split {
        axis,
        size,
        first,
        second,
    } = std::mem::replace(place, empty())
    else {
        return None;
    };
    let (moved, mut stays) = if candidate.first {
        (*first, *second)
    } else {
        (*second, *first)
    };
    let peers = panels(&stays);
    if let Node::Tabs {
        panels: tabs,
        active,
    } = node_at_mut(&mut stays, &candidate.target)
    {
        let own = tabs.get(*active).copied();
        let front = largest_front(&moved).filter(|_| candidate.in_front);
        let at = if candidate.first { 0 } else { tabs.len() };
        tabs.splice(at..at, panels(&moved));
        *active = position(tabs, front.or(own));
    }
    *place = stays;
    let record = Fold {
        moved,
        peers,
        axis,
        size,
        first: candidate.first,
    };
    Some((tree, record))
}

fn position<P: Eq>(panels: &[P], front: Option<P>) -> usize {
    front
        .and_then(|front| panels.iter().position(|panel| *panel == front))
        .unwrap_or(0)
}

impl<P: Copy + Eq> Measure<'_, P> {
    /// The smallest size in which every group of the tree has room.
    fn need(&self, node: &Node<P>) -> Vec2 {
        match node {
            Node::Tabs { panels, .. } => {
                let body = panels
                    .iter()
                    .fold(Vec2::ZERO, |size, panel| size.max((self.least)(panel)));
                body + Vec2::new(0.0, self.tabs)
            }
            Node::Split {
                axis,
                first,
                second,
                ..
            } => {
                let (a, b) = (self.need(first), self.need(second));
                with(
                    a.max(b),
                    *axis,
                    along(a, *axis) + along(b, *axis) + self.gap,
                )
            }
            _ => Vec2::ZERO,
        }
    }

    /// Folds neighbours until the tree has room in `size`. A window that is
    /// too small for a single widget ends with one group.
    ///
    /// `chosen` lists widgets by the last time the user brought them to the
    /// front; the last one of a group is shown.
    pub(crate) fn fit(&self, tree: &Node<P>, size: Vec2, chosen: &[P]) -> Fitted<P> {
        let mut fitted = Fitted {
            root: tree.clone(),
            folds: Vec::new(),
            fronts: fronts(tree),
        };
        self.fit_node(&mut fitted.root, size, &mut fitted.folds);
        let folded: Vec<P> = fitted
            .folds
            .iter()
            .flat_map(|fold| panels(&fold.moved))
            .collect();
        let fronts = &fitted.fronts;
        each_group(&mut fitted.root, &mut |panels, active| {
            if !panels.iter().any(|panel| folded.contains(panel)) {
                return;
            }
            let last = chosen
                .iter()
                .rev()
                .find(|panel| panels.contains(panel) && fronts.contains(panel));
            if last.is_some() {
                *active = position(panels, last.copied());
            }
        });
        fitted
    }

    fn fit_node(&self, node: &mut Node<P>, size: Vec2, folds: &mut Vec<Fold<P>>) {
        // Every fold removes a group, so this ends.
        loop {
            let Node::Split {
                axis,
                size: split,
                first,
                second,
            } = node
            else {
                return;
            };
            let axis = *axis;
            let room = (along(size, axis) - self.gap).max(0.0);
            let least = (
                along(self.need(first), axis),
                along(self.need(second), axis),
            );
            if least.0 + least.1 > room + TOLERANCE {
                if self.fold_least(node, axis, folds) {
                    continue;
                }
                return;
            }
            let wanted = match *split {
                SplitSize::Ratio(ratio) => ratio * room,
                SplitSize::FixedFirst(size) => size,
                SplitSize::FixedSecond(size) => room - size,
            };
            let part = wanted.min(room - least.1).max(least.0);
            let before = folds.len();
            self.fit_node(first, with(size, axis, part), folds);
            self.fit_node(second, with(size, axis, room - part), folds);
            if folds.len() == before {
                return;
            }
        }
    }

    /// The fold that hides the least area of those that make the tree
    /// smaller along `axis`.
    fn fold_least(&self, node: &mut Node<P>, axis: SplitAxis, folds: &mut Vec<Fold<P>>) -> bool {
        let needed = along(self.need(node), axis);
        let mut candidates = candidates(node);
        candidates.sort_by(|a, b| a.hidden.total_cmp(&b.hidden));
        // Folding the outer split always helps, so one is found.
        let best = candidates
            .iter()
            .filter_map(|candidate| fold(node, candidate))
            .find(|(tree, _)| along(self.need(tree), axis) < needed);
        match best {
            Some((tree, record)) => {
                *node = tree;
                folds.push(record);
                true
            }
            None => false,
        }
    }
}

impl<P: Copy + Eq> Fitted<P> {
    pub(crate) fn is_folded(&self) -> bool {
        !self.folds.is_empty()
    }

    /// The full tree after the user changed the shown one to `shown`.
    pub(crate) fn unfold(&self, shown: &Node<P>) -> Node<P> {
        let fronts = fronts(shown);
        let mut tree = shown.clone();
        for fold in self.folds.iter().rev() {
            fold.undo(&mut tree);
        }
        each_group(&mut tree, &mut |panels, active| {
            let front = fronts
                .iter()
                .chain(&self.fronts)
                .find(|panel| panels.contains(panel));
            *active = position(panels, front.copied());
        });
        tree
    }
}

/// The part of `node` with the widgets in `keep`.
fn pruned<P: Copy + Eq>(node: &Node<P>, keep: &[P]) -> Option<Node<P>> {
    match node {
        Node::Tabs { panels, active } => {
            let front = panels.get(*active).copied();
            let panels: Vec<P> = panels
                .iter()
                .copied()
                .filter(|panel| keep.contains(panel))
                .collect();
            (!panels.is_empty()).then(|| Node::Tabs {
                active: position(&panels, front),
                panels,
            })
        }
        Node::Split {
            axis,
            size,
            first,
            second,
        } => match (pruned(first, keep), pruned(second, keep)) {
            (Some(first), Some(second)) => Some(Node::Split {
                axis: *axis,
                size: *size,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (one, other) => one.or(other),
        },
        _ => None,
    }
}

impl<P: Copy + Eq> Fold<P> {
    fn undo(&self, tree: &mut Node<P>) {
        let moved = panels(&self.moved);
        // Only what still is a tab of the neighbour goes back. The user put
        // everything else where it is now.
        let Some((mut path, group)) = group_path(tree, &|group: &[P]| {
            group.iter().any(|panel| moved.contains(panel))
                && group.iter().any(|panel| self.peers.contains(panel))
        }) else {
            return;
        };
        let back: Vec<P> = group
            .iter()
            .copied()
            .filter(|panel| moved.contains(panel))
            .collect();
        let Some(part) = pruned(&self.moved, &back) else {
            return;
        };
        if let Node::Tabs { panels, .. } = node_at_mut(tree, &path) {
            panels.retain(|panel| !back.contains(panel));
        }
        // Beside all peers, unless the user took them apart: then other
        // widgets would come between, and only the neighbour counts.
        let group = path.clone();
        let count = |node: &Node<P>| {
            let all = panels(node);
            let peers = all.iter().filter(|panel| self.peers.contains(panel));
            (peers.count(), all.len())
        };
        let present = count(tree).0;
        while count(node_at(tree, &path)).0 < present && path.pop().is_some() {}
        let (peers, all) = count(node_at(tree, &path));
        if all - peers >= peers {
            path = group;
        }
        let place = node_at_mut(tree, &path);
        let stays = Box::new(std::mem::replace(place, empty()));
        let part = Box::new(part);
        let (first, second) = if self.first {
            (part, stays)
        } else {
            (stays, part)
        };
        *place = Node::Split {
            axis: self.axis,
            size: self.size,
            first,
            second,
        };
    }
}

/// Path and widgets of the first group that `wanted` accepts.
fn group_path<P: Copy>(
    node: &Node<P>,
    wanted: &impl Fn(&[P]) -> bool,
) -> Option<(Vec<bool>, Vec<P>)> {
    match node {
        Node::Tabs { panels, .. } => wanted(panels).then(|| (Vec::new(), panels.clone())),
        Node::Split { first, second, .. } => {
            [(false, first), (true, second)]
                .into_iter()
                .find_map(|(second_child, child)| {
                    let (mut path, panels) = group_path(child, wanted)?;
                    path.insert(0, second_child);
                    Some((path, panels))
                })
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "area_fit_tests.rs"]
mod tests;
