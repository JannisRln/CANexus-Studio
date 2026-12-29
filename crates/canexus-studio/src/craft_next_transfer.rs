//! Cross-DockArea moves within one owning page's complete layout forest.
//!
//! Craft owns drag arbitration, pointer mapping, targets and drop marks. The
//! application executes the accepted move once against the complete forest.

use std::collections::HashSet;

use craft_behavior::{dock::DockSide, DropOperation};
use craft_ui::docking::{Action, Layout, Node, Placement, Target, Zone};
use craft_ui_next::{
    docking::{DockSpot, DockTargets, DragUnit, GroupDrag, PanelDrag, PanelKey},
    runtime::drag::{self, DropMark, DropTarget, DropZone},
};
use eframe::egui;

use crate::{panel_permissions, Panel};

#[derive(Clone, Debug)]
enum Destination {
    Group {
        anchor: Panel,
        placement: Placement<Panel>,
    },
    EmptyRoot,
}

#[derive(Clone, Debug)]
pub(super) struct Transfer {
    source: Panel,
    whole_group: bool,
    destination: Destination,
}

fn tabs(node: &Node<Panel>, panel: Panel) -> Option<(&[Panel], usize)> {
    match node {
        Node::Tabs { panels, active } if panels.contains(&panel) => Some((panels, *active)),
        Node::Split { first, second, .. } => tabs(first, panel).or_else(|| tabs(second, panel)),
        _ => None,
    }
}

fn group(layout: &Layout<Panel>, panel: Panel) -> Option<(&[Panel], usize)> {
    layout
        .root
        .as_ref()
        .and_then(|root| tabs(root, panel))
        .or_else(|| {
            layout
                .floating
                .iter()
                .find_map(|window| tabs(&window.root, panel))
        })
}

fn keys(layout: &Layout<Panel>) -> HashSet<Panel> {
    layout.panels().into_iter().copied().collect()
}

impl Transfer {
    /// Apply to a candidate copy and require exact instance conservation.
    pub(super) fn apply(self, layout: &mut Layout<Panel>) -> Result<(), String> {
        let expected = keys(layout);
        let mut candidate = layout.clone();
        let action = match self.destination {
            Destination::Group { anchor, placement } => {
                if self.whole_group {
                    Action::MoveGroup {
                        panel: self.source,
                        to: Target::At { anchor, placement },
                    }
                } else {
                    Action::Move {
                        panel: self.source,
                        anchor,
                        placement,
                    }
                }
            }
            Destination::EmptyRoot => {
                if candidate.root.is_some() {
                    return Err("The target workspace is no longer empty".into());
                }
                let (panels, active) = if self.whole_group {
                    let (panels, active) =
                        group(&candidate, self.source).ok_or("Dragged group no longer exists")?;
                    (panels.to_vec(), active)
                } else {
                    (vec![self.source], 0)
                };
                // This is a layout-only edit, not a widget deletion.
                let remove = if self.whole_group {
                    Action::CloseGroup { panel: self.source }
                } else {
                    Action::Close { panel: self.source }
                };
                candidate
                    .apply_with_permissions(remove, panel_permissions)
                    .map_err(|error| error.to_string())?;
                candidate.root = Some(Node::Tabs { panels, active });
                candidate.validate().map_err(|error| error.to_string())?;
                if keys(&candidate) != expected {
                    return Err("Cross-window move changed widget identities".into());
                }
                *layout = candidate;
                return Ok(());
            }
        };
        candidate
            .apply_with_permissions(action, panel_permissions)
            .map_err(|error| error.to_string())?;
        if keys(&candidate) != expected {
            return Err("Cross-window move changed widget identities".into());
        }
        *layout = candidate;
        Ok(())
    }
}

struct Accepted {
    transfer: Transfer,
    mark: DropMark,
}

struct CrossTarget<'a> {
    ctx: &'a egui::Context,
    dock: egui::Id,
    area: egui::Rect,
    local: &'a Layout<Panel>,
    forest: &'a Layout<Panel>,
}

impl CrossTarget<'_> {
    fn accept_unit(
        &self,
        source: Panel,
        whole_group: bool,
        at: egui::Pos2,
        op: DropOperation,
    ) -> Option<Accepted> {
        // No local drag, copy, foreign page or unknown source is intercepted.
        if op != DropOperation::Move
            || self.local.contains(&source)
            || !self.forest.contains(&source)
        {
            return None;
        }
        let (destination, mark) = if self.local.root.is_none() {
            (Destination::EmptyRoot, DropMark::region(self.area))
        } else {
            let (spot, rect) = DockTargets::<Panel>::resolve(self.ctx, self.dock, at)?;
            let mark = spot.mark(rect, false)?;
            let destination = match spot {
                DockSpot::Tab { anchor, index, .. } => {
                    let (panels, _) = group(self.local, anchor)?;
                    // The group shown may hold neighbours as tabs that are
                    // elsewhere in the full layout.
                    let (own, _) = group(self.forest, anchor)?;
                    let before = panels.get(index).copied();
                    Destination::Group {
                        anchor,
                        placement: Placement::Tab {
                            before: before.filter(|panel| own.contains(panel)),
                        },
                    }
                }
                DockSpot::Group { anchor, side, .. } => {
                    let zone = match side {
                        DockSide::Start => Zone::Left,
                        DockSide::End => Zone::Right,
                        DockSide::Top => Zone::Top,
                        DockSide::Bottom => Zone::Bottom,
                        DockSide::Center => Zone::Center,
                        _ => return None,
                    };
                    Destination::Group {
                        anchor,
                        placement: Placement::Split(zone),
                    }
                }
                // Root-edge and column-specific drops need their own topology
                // semantics; do not present a misleading drop mark for them.
                _ => return None,
            };
            (destination, mark)
        };
        let transfer = Transfer {
            source,
            whole_group,
            destination,
        };
        let mut candidate = self.forest.clone();
        transfer.clone().apply(&mut candidate).ok()?;
        Some(Accepted { transfer, mark })
    }
}

impl DropTarget<PanelDrag> for CrossTarget<'_> {
    type Drop = Accepted;

    fn accept(&self, payload: &PanelDrag, at: egui::Pos2, op: DropOperation) -> Option<Accepted> {
        let source = self
            .forest
            .panels()
            .into_iter()
            .find(|panel| PanelKey::of(*panel) == payload.panel)?;
        self.accept_unit(*source, false, at, op)
    }

    fn mark(&self, accepted: &Accepted) -> DropMark {
        accepted.mark
    }
}

impl DropTarget<GroupDrag<Panel>> for CrossTarget<'_> {
    type Drop = Accepted;

    fn accept(
        &self,
        payload: &GroupDrag<Panel>,
        at: egui::Pos2,
        op: DropOperation,
    ) -> Option<Accepted> {
        match &payload.unit {
            DragUnit::Panel(panel) => self.accept_unit(*panel, false, at, op),
            DragUnit::Group(panel) => self.accept_unit(*panel, true, at, op),
            _ => None,
        }
    }

    fn mark(&self, accepted: &Accepted) -> DropMark {
        accepted.mark
    }
}

/// Register an additional foreign-area target over Craft's actual dock spots.
pub(super) fn receive(
    ui: &egui::Ui,
    response: &egui::Response,
    local: &Layout<Panel>,
    forest: &Layout<Panel>,
) -> Option<Transfer> {
    let target = CrossTarget {
        ctx: ui.ctx(),
        dock: response.id,
        area: response.rect,
        local,
        forest,
    };
    let owner = response.id.with("canexus-cross-area");
    let zone = DropZone::new(ui.layer_id(), response.rect);
    let accepted = drag::zone_target::<PanelDrag, _>(ui, owner, zone, &target)
        .or_else(|| drag::zone_target::<GroupDrag<Panel>, _>(ui, owner, zone, &target))?;
    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
    Some(accepted.transfer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::craft_next_host::smoke_layout;

    #[test]
    fn move_root_panel_to_floating_split_without_losing_any_widget() {
        let mut layout = smoke_layout();
        let original = keys(&layout);
        Transfer {
            source: Panel::Trace,
            whole_group: false,
            destination: Destination::Group {
                anchor: Panel::Inspector,
                placement: Placement::Split(Zone::Left),
            },
        }
        .apply(&mut layout)
        .unwrap();
        assert!(layout.root.is_none());
        assert_eq!(layout.floating.len(), 1);
        assert!(layout.floating[0].contains(&Panel::Trace));
        assert_eq!(keys(&layout), original);
        assert!(layout.validate().is_ok());
    }

    #[test]
    fn transfer_back_to_empty_root_preserves_remaining_floating_tree() {
        let mut layout = smoke_layout();
        let original = keys(&layout);
        Transfer {
            source: Panel::Trace,
            whole_group: false,
            destination: Destination::Group {
                anchor: Panel::Plot,
                placement: Placement::Tab { before: None },
            },
        }
        .apply(&mut layout)
        .unwrap();
        Transfer {
            source: Panel::Trace,
            whole_group: true,
            destination: Destination::EmptyRoot,
        }
        .apply(&mut layout)
        .unwrap();
        assert_eq!(keys(&layout), original);
        assert_eq!(layout.floating.len(), 1);
        assert_eq!(
            layout.root,
            Some(Node::Tabs {
                panels: vec![Panel::Plot, Panel::Trace],
                active: 1,
            })
        );
        assert!(layout.validate().is_ok());
    }

    #[test]
    fn stale_target_fails_atomically() {
        let mut layout = smoke_layout();
        let before = layout.clone();
        assert!(Transfer {
            source: Panel::Trace,
            whole_group: false,
            destination: Destination::Group {
                anchor: Panel::Canopen,
                placement: Placement::Split(Zone::Right),
            },
        }
        .apply(&mut layout)
        .is_err());
        assert_eq!(layout, before);
    }
}
