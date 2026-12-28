//! Layout of a page as one place per widget (ADR-015): beside whom it is, on
//! which side and with which share. Unlike a tree, places of different
//! widgets can be changed independently, and any set of places is a layout.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    DockAxis, DockNode, DockSplit, FloatingGroup, RestoreAnchor, WorkspacePage,
    MAX_WORKSPACE_WIDGETS,
};

/// Distance of new order keys, so that others fit between them.
const STEP: i64 = 1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Side {
    Left,
    Right,
    Top,
    Bottom,
    /// A tab of the neighbour's group.
    Tab,
}

impl Side {
    pub(crate) const ALL: [(Self, &'static str); 5] = [
        (Self::Left, "left"),
        (Self::Right, "right"),
        (Self::Top, "top"),
        (Self::Bottom, "bottom"),
        (Self::Tab, "tab"),
    ];

    pub(crate) fn name(self) -> &'static str {
        let mut all = Self::ALL.iter();
        all.find(|(side, _)| *side == self)
            .map_or("tab", |(_, name)| name)
    }

    fn new(axis: DockAxis, first: bool) -> Self {
        match (axis, first) {
            (DockAxis::Horizontal, true) => Self::Left,
            (DockAxis::Horizontal, false) => Self::Right,
            (DockAxis::Vertical, true) => Self::Top,
            (DockAxis::Vertical, false) => Self::Bottom,
        }
    }

    /// Axis of the split and whether this side is its first one.
    fn split(self) -> Option<(DockAxis, bool)> {
        match self {
            Self::Left => Some((DockAxis::Horizontal, true)),
            Self::Right => Some((DockAxis::Horizontal, false)),
            Self::Top => Some((DockAxis::Vertical, true)),
            Self::Bottom => Some((DockAxis::Vertical, false)),
            Self::Tab => None,
        }
    }
}

/// Where a widget is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Place {
    /// The neighbour; `None` for the first widget of the page or a window.
    pub(crate) beside: Option<String>,
    pub(crate) side: Side,
    /// Thousandths of the first (left or top) side of the split; 0 for a tab.
    pub(crate) share: u16,
    /// Order of the widgets at one neighbour, the outermost first.
    pub(crate) order: i64,
    /// Size of a window of its own.
    pub(crate) window: Option<[u32; 2]>,
    /// In the page toolbar; the other fields say where it goes back to.
    pub(crate) minimized: bool,
}

pub(crate) type Places = BTreeMap<String, Place>;

/// A place in a project file or a personal one.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredPlace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    beside: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    side: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    share: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    minimized: bool,
}

impl StoredPlace {
    pub(crate) fn new(place: &Place) -> Self {
        Self {
            beside: place.beside.clone(),
            side: place.beside.is_some().then(|| place.side.name().to_owned()),
            share: Some(place.share).filter(|share| *share != 0),
            order: Some(place.order).filter(|order| *order != 0),
            window: place.window,
            minimized: place.minimized,
        }
    }

    pub(crate) fn into_place(self) -> Result<Place, &'static str> {
        let side = match (&self.beside, &self.side) {
            (Some(_), Some(name)) => {
                let mut all = Side::ALL.iter();
                all.find(|(_, known)| known == name)
                    .map(|(side, _)| *side)
                    .ok_or("unknown side of a place")?
            }
            (Some(_), None) => return Err("a place beside a widget needs a side"),
            (None, _) => Side::Tab,
        };
        Ok(Place {
            beside: self.beside,
            side,
            share: match side {
                Side::Tab => 0,
                _ => self.share.unwrap_or(500).clamp(1, 999),
            },
            order: self.order.unwrap_or(0),
            window: self.window.map(|size| size.map(|n| n.clamp(64, 16_384))),
            minimized: self.minimized,
        })
    }
}

/// The place of the first widget of a page.
pub(crate) const fn first() -> Place {
    Place {
        beside: None,
        side: Side::Tab,
        share: 0,
        order: 0,
        window: None,
        minimized: false,
    }
}

enum Tree<'a> {
    Group(Vec<&'a str>),
    Split {
        axis: DockAxis,
        share: u16,
        first: Box<Tree<'a>>,
        second: Box<Tree<'a>>,
    },
}

fn tree<'a>(page: &'a WorkspacePage, id: &str, left: &mut usize) -> Option<Tree<'a>> {
    // A repeated node would make the walk endless.
    *left = left.checked_sub(1)?;
    Some(match page.nodes.iter().find(|node| node.id() == id)? {
        DockNode::Tabs { widgets, .. } => {
            if widgets.is_empty() {
                return None;
            }
            Tree::Group(widgets.iter().map(String::as_str).collect())
        }
        DockNode::Split {
            axis,
            ratio_per_mille,
            first,
            second,
            ..
        } => Tree::Split {
            axis: *axis,
            share: *ratio_per_mille,
            first: Box::new(tree(page, first, left)?),
            second: Box::new(tree(page, second, left)?),
        },
    })
}

/// Writes the layout of a page as places. Places in `saved` that still hold
/// are kept, so that a change touches few of them. `None` if the page is not
/// a proper layout.
pub(crate) fn encode(page: &WorkspacePage, saved: &Places) -> Option<Places> {
    let mut left = page.nodes.len();
    let root = match &page.root {
        Some(root) => Some(tree(page, root, &mut left)?),
        None => None,
    };
    let windows: Vec<_> = page
        .floating_groups
        .iter()
        .map(|group| {
            tree(page, &group.root, &mut left).map(|tree| (tree, [group.width, group.height]))
        })
        .collect::<Option<_>>()?;
    let changes = |places: &Places| {
        places
            .iter()
            .filter(|(id, place)| saved.get(*id) != Some(place))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>()
    };
    let mut fresh = BTreeSet::new();
    let mut best = write(page, root.as_ref(), &windows, saved, &fresh);
    // A widget that was moved must not stay the neighbour the others refer
    // to. Try which one explains the change with the fewest places.
    while !saved.is_empty() {
        let changed = changes(&best);
        if changed.len() < 2 || fresh.len() == 4 {
            break;
        }
        let better = changed
            .iter()
            .filter(|id| saved.contains_key(*id) && !fresh.contains(*id))
            .take(16)
            .map(|id| {
                let mut moved = fresh.clone();
                moved.insert(id.clone());
                (write(page, root.as_ref(), &windows, saved, &moved), moved)
            })
            .min_by_key(|(places, _)| changes(places).len());
        match better {
            Some((places, moved)) if changes(&places).len() < changed.len() => {
                (best, fresh) = (places, moved);
            }
            _ => break,
        }
    }
    Some(best)
}

fn write(
    page: &WorkspacePage,
    root: Option<&Tree<'_>>,
    windows: &[(Tree<'_>, [u32; 2])],
    saved: &Places,
    fresh: &BTreeSet<String>,
) -> Places {
    let mut writer = Writer {
        saved,
        fresh,
        rank: ranks(saved),
        places: Places::new(),
    };
    if let Some(root) = root {
        writer.root(root, first());
    }
    let window = |index: usize| i64::try_from(index + 1).unwrap_or(i64::MAX);
    for (index, (tree, size)) in windows.iter().enumerate() {
        let place = Place {
            window: Some(*size),
            order: window(index),
            ..first()
        };
        writer.root(tree, place);
    }
    let mut places = writer.places;
    for (index, id) in page.minimized.iter().enumerate() {
        let anchor = page.anchors.iter().find(|anchor| anchor.widget == *id);
        let split = anchor.and_then(|anchor| anchor.split);
        places.insert(
            id.clone(),
            Place {
                beside: anchor.map(|anchor| anchor.peer.clone()),
                side: split.map_or(Side::Tab, |split| Side::new(split.axis, split.first)),
                share: split.map_or(0, |split| split.ratio_per_mille),
                order: window(index),
                window: None,
                minimized: true,
            },
        );
    }
    places
}

/// Position of each saved widget such that a neighbour comes before the
/// widgets beside it.
fn ranks(saved: &Places) -> BTreeMap<&str, usize> {
    let mut beside: BTreeMap<Option<&str>, Vec<(i64, &str)>> = BTreeMap::new();
    for (id, place) in saved.iter().filter(|(_, place)| !place.minimized) {
        beside
            .entry(place.beside.as_deref())
            .or_default()
            .push((place.order, id));
    }
    for list in beside.values_mut() {
        list.sort_unstable();
    }
    let mut ranks = BTreeMap::new();
    let mut queue: Vec<&str> = beside
        .get(&None)
        .into_iter()
        .flatten()
        .map(|(_, id)| *id)
        .collect();
    let mut next = 0;
    while let Some(id) = queue.get(next).copied() {
        next += 1;
        if ranks.insert(id, next).is_none() {
            queue.extend(
                beside
                    .get(&Some(id))
                    .into_iter()
                    .flatten()
                    .map(|(_, id)| id),
            );
        }
    }
    ranks
}

struct Writer<'s> {
    saved: &'s Places,
    fresh: &'s BTreeSet<String>,
    rank: BTreeMap<&'s str, usize>,
    places: Places,
}

/// A widget with those docked at it: side and share, the outermost first.
type Docked<'a> = (&'a str, Vec<(&'a str, Side, u16)>);

impl Writer<'_> {
    fn rank<'a>(&self, id: &'a str) -> (usize, &'a str) {
        let rank = (!self.fresh.contains(id))
            .then(|| self.rank.get(id))
            .flatten();
        (rank.copied().unwrap_or(usize::MAX), id)
    }

    fn root(&mut self, tree: &Tree<'_>, place: Place) {
        let docked = self.visit(tree);
        let id = docked.0.to_owned();
        self.close(docked);
        self.places.insert(id, place);
    }

    fn visit<'a>(&mut self, tree: &Tree<'a>) -> Docked<'a> {
        match tree {
            Tree::Group(widgets) => {
                let lead = widgets
                    .iter()
                    .copied()
                    .min_by_key(|id| self.rank(id))
                    .unwrap_or_default();
                // Tabs before the neighbour have negative order keys.
                let at = widgets.iter().position(|id| *id == lead).unwrap_or(0);
                let mut before: Vec<&str> = widgets[..at].to_vec();
                before.reverse();
                self.tabs(lead, &before, -1);
                self.tabs(lead, &widgets[at + 1..], 1);
                (lead, Vec::new())
            }
            Tree::Split {
                axis,
                share,
                first,
                second,
            } => {
                let (first, second) = (self.visit(first), self.visit(second));
                let first_stays = self.rank(first.0) <= self.rank(second.0);
                let (mut host, guest) = if first_stays {
                    (first, second)
                } else {
                    (second, first)
                };
                host.1
                    .insert(0, (guest.0, Side::new(*axis, !first_stays), *share));
                self.close(guest);
                host
            }
        }
    }

    fn close(&mut self, (host, docked): Docked<'_>) {
        let ids: Vec<&str> = docked.iter().map(|(id, _, _)| *id).collect();
        let orders = self.orders(host, &ids, false, 1);
        for ((id, side, share), order) in docked.into_iter().zip(orders) {
            self.put(host, id, side, share, order);
        }
    }

    fn tabs(&mut self, lead: &str, ids: &[&str], sign: i64) {
        let orders = self.orders(lead, ids, true, sign);
        for (id, order) in ids.iter().zip(orders) {
            self.put(lead, id, Side::Tab, 0, order * sign);
        }
    }

    fn put(&mut self, host: &str, id: &str, side: Side, share: u16, order: i64) {
        self.places.insert(
            id.to_owned(),
            Place {
                beside: Some(host.to_owned()),
                side,
                share,
                order,
                window: None,
                minimized: false,
            },
        );
    }

    /// Increasing positive keys that keep saved ones where possible.
    fn orders(&self, host: &str, ids: &[&str], tab: bool, sign: i64) -> Vec<i64> {
        let mut last = 0;
        let kept: Vec<Option<i64>> = ids
            .iter()
            .map(|id| {
                let place = self.saved.get(*id).filter(|place| {
                    !self.fresh.contains(*id)
                        && !place.minimized
                        && place.beside.as_deref() == Some(host)
                        && (place.side == Side::Tab) == tab
                })?;
                let order = place.order.checked_mul(sign)?;
                (order > last).then(|| {
                    last = order;
                    order
                })
            })
            .collect();
        let mut result = Vec::with_capacity(ids.len());
        let mut low = 0i64;
        for (index, kept_order) in kept.iter().enumerate() {
            low = match kept_order {
                Some(order) => *order,
                None => {
                    let gap = kept[index..].iter().take_while(|k| k.is_none()).count() as i64 + 1;
                    match kept[index..].iter().flatten().next() {
                        Some(high) if (high - low) / gap > 0 => low + (high - low) / gap,
                        // No room is left: number all of them again.
                        Some(_) => return (1..=ids.len() as i64).map(|i| i * STEP).collect(),
                        None if low > i64::MAX - STEP => {
                            return (1..=ids.len() as i64).map(|i| i * STEP).collect()
                        }
                        None => low + STEP,
                    }
                }
            };
            result.push(low);
        }
        result
    }
}

/// Makes one layout of any set of places. A missing neighbour, a second
/// first widget or a circle puts the widget beside the first one, in the same
/// way on every computer. Returns the widgets with a replaced place as well.
fn repair(places: &Places) -> (BTreeMap<&str, Place>, Option<String>, BTreeSet<String>) {
    let mut moved = BTreeSet::new();
    let mut docked: BTreeMap<&str, Place> = places
        .iter()
        .filter(|(_, place)| !place.minimized)
        .map(|(id, place)| (id.as_str(), place.clone()))
        .collect();
    // Whoever is beside a minimized widget takes the neighbour of that one.
    for place in docked.values_mut() {
        for _ in 0..places.len() {
            let Some(host) = place.beside.as_ref().and_then(|id| places.get(id)) else {
                break;
            };
            if !host.minimized {
                break;
            }
            place.beside.clone_from(&host.beside);
        }
    }
    let main = |(id, place): (&&str, &Place)| {
        (place.beside.is_none() && place.window.is_none()).then(|| (*id).to_owned())
    };
    let ids: Vec<&str> = docked.keys().copied().collect();
    let mut root = docked.iter().find_map(main);
    if root.is_none() {
        let lost = |place: &Place| {
            place
                .beside
                .as_ref()
                .is_some_and(|id| !ids.contains(&id.as_str()))
        };
        // Without a first widget, one that has no neighbour becomes it.
        root = docked
            .iter()
            .find(|(_, place)| lost(place))
            .map(|(id, _)| (*id).to_owned());
        if let Some(place) = root.as_deref().and_then(|id| docked.get_mut(id)) {
            *place = first();
        }
        moved.extend(root.clone());
    }
    let beside_first = |root: &Option<String>| match root {
        Some(root) => Place {
            beside: Some(root.clone()),
            side: Side::Right,
            share: 500,
            order: i64::MAX,
            ..first()
        },
        None => first(),
    };
    for id in &ids {
        let place = &docked[id];
        let alone = match &place.beside {
            None => place.window.is_none() && root.as_deref() != Some(*id),
            Some(host) => !docked.contains_key(host.as_str()),
        };
        if alone {
            docked.insert(id, beside_first(&root));
            moved.insert((*id).to_owned());
        }
    }
    for id in &ids {
        let mut seen = BTreeSet::new();
        let mut at = Some(*id);
        while let Some(current) = at.filter(|current| seen.insert(*current)) {
            at = docked[current]
                .beside
                .as_deref()
                .and_then(|host| docked.get_key_value(host).map(|(key, _)| *key));
        }
        if at.is_some() {
            let cut = seen.iter().next().copied().unwrap_or(id);
            docked.insert(cut, beside_first(&root));
            moved.insert(cut.to_owned());
            root.get_or_insert_with(|| cut.to_owned());
        }
    }
    (docked, root, moved)
}

/// The widget whose tab group holds `id`.
fn group_lead(docked: &BTreeMap<&str, Place>, id: &str) -> String {
    let mut lead = id;
    for _ in 0..docked.len() {
        match docked.get(lead) {
            Some(Place {
                beside: Some(host),
                side: Side::Tab,
                ..
            }) => lead = host,
            _ => break,
        }
    }
    lead.to_owned()
}

/// Puts the layout of `places` into the page, which holds the same widgets.
/// Returns the widgets whose place had to be replaced.
pub(crate) fn decode(page: &mut WorkspacePage, places: &Places) -> Vec<String> {
    let (docked, root, moved) = repair(places);
    let mut beside: BTreeMap<String, Vec<(i64, &str, &Place)>> = BTreeMap::new();
    for (id, place) in &docked {
        if let Some(host) = &place.beside {
            beside
                .entry(group_lead(&docked, host))
                .or_default()
                .push((place.order, id, place));
        }
    }
    for list in beside.values_mut() {
        list.sort_unstable_by_key(|(order, id, _)| (*order, *id));
    }
    let mut nodes = Vec::new();
    page.root = root.map(|root| build(&root, &beside, &mut nodes));
    let mut windows: Vec<_> = docked
        .iter()
        .filter_map(|(id, place)| {
            let size = place.window.filter(|_| place.beside.is_none())?;
            Some((place.order, *id, size))
        })
        .collect();
    windows.sort_unstable();
    page.floating_groups = windows
        .into_iter()
        .map(|(_, id, [width, height])| FloatingGroup {
            root: build(id, &beside, &mut nodes),
            width,
            height,
        })
        .collect();
    page.nodes = nodes;
    let mut minimized: Vec<_> = places.iter().filter(|(_, place)| place.minimized).collect();
    minimized.sort_by_key(|(id, place)| (place.order, *id));
    page.minimized = minimized.iter().map(|(id, _)| (*id).clone()).collect();
    page.anchors = minimized
        .into_iter()
        .filter_map(|(id, place)| {
            let peer = place.beside.clone().filter(|peer| {
                peer != id && page.widgets.iter().any(|widget| widget.id == *peer)
            })?;
            Some(RestoreAnchor {
                widget: id.clone(),
                peer,
                split: place.side.split().map(|(axis, first)| DockSplit {
                    axis,
                    ratio_per_mille: place.share.clamp(1, 999),
                    first,
                }),
            })
        })
        .collect();
    moved.into_iter().collect()
}

/// Adds the nodes of a widget and of all beside it; returns the top one.
fn build(
    lead: &str,
    beside: &BTreeMap<String, Vec<(i64, &str, &Place)>>,
    nodes: &mut Vec<DockNode>,
) -> String {
    let near = beside.get(lead).map_or(&[][..], Vec::as_slice);
    let (tabs, splits): (Vec<_>, Vec<_>) = near
        .iter()
        .partition::<Vec<_>, _>(|(_, _, place)| place.side == Side::Tab);
    let (before, after): (Vec<_>, Vec<_>) = tabs.into_iter().partition(|(order, _, _)| *order < 0);
    let widgets = before
        .into_iter()
        .map(|(_, id, _)| id.to_owned())
        .chain([lead.to_owned()])
        .chain(after.into_iter().map(|(_, id, _)| id.to_owned()))
        .collect();
    let mut top = format!("node-{}", nodes.len());
    nodes.push(DockNode::Tabs {
        id: top.clone(),
        widgets,
        active: 0,
    });
    for (_, id, place) in splits.into_iter().rev() {
        let Some((axis, is_first)) = place.side.split() else {
            continue;
        };
        let other = build(id, beside, nodes);
        let name = format!("node-{}", nodes.len());
        let (first, second) = if is_first { (other, top) } else { (top, other) };
        nodes.push(DockNode::Split {
            id: name.clone(),
            axis,
            ratio_per_mille: place.share.clamp(1, 999),
            first,
            second,
        });
        top = name;
    }
    top
}

const _: () = assert!(MAX_WORKSPACE_WIDGETS <= 256, "encode compares all widgets");
