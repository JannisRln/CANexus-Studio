//! Transitional production host for the next Craft DockArea.
//!
//! The existing application layout stays authoritative until native parity and
//! the richer portable schema are qualified. No incompatible layout is flattened.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use craft_behavior::{
    dock::{Floating, Layout, Node, Permissions, SplitSize, Workspace},
    Axis,
};
use craft_host::target::ShellInfo;
use craft_ui::{
    docking::{
        DockContent, Floating as LegacyFloating, Layout as LegacyLayout, Node as LegacyNode,
    },
    layout::{SplitAxis, SplitSize as LegacySize},
};
use craft_ui_next::{
    contract::{Bind, BodyCx, PlainData, Tracked},
    docking::{DockConfig, DockPanels, PanelSpec, PanelSpecs},
    fonts::{I18nScripts, UiFonts},
    patterns::dock::DockArea,
    runtime::{env::RootEnv, frame::FrameInput, InstallError, InstallSpec},
    shell::embed,
};
use craft_window::system::SystemWindows;
use eframe::egui;

use crate::Panel;

#[derive(Clone, Debug, PartialEq)]
struct Specs {
    labels: Vec<(Panel, String)>,
}

// All fields are owned immutable values; Panel is a Copy enum of unit/u16 variants.
impl PlainData for Specs {}

fn permissions(_: &Panel) -> Permissions {
    // Widget deletion belongs to the project catalog, not the docking renderer.
    Permissions::ALL.closable(false).collapses(false)
}

impl PanelSpecs<Panel> for Specs {
    fn spec(&self, panel: &Panel) -> PanelSpec {
        let label = self
            .labels
            .iter()
            .find(|(key, _)| key == panel)
            .map_or_else(
                || crate::panel_label(panel).to_owned(),
                |(_, label)| label.clone(),
            );
        PanelSpec::new(label).host_body()
    }

    fn permissions(&self, panel: &Panel) -> Permissions {
        permissions(panel)
    }
}

struct Bodies<'a, C>(&'a mut C);

impl<C: DockContent<Panel>> DockPanels<Panel> for Bodies<'_, C> {
    fn body(&mut self, panel: &Panel, ui: &mut egui::Ui, _: &mut BodyCx<'_>) {
        self.0.body(ui, panel);
    }
}

struct Cached {
    baseline: LegacyLayout<Panel>,
    workspace: Arc<Workspace<Panel>>,
    specs: Tracked<Specs>,
}

pub(crate) struct Drawn {
    pub(crate) replacement: Option<LegacyLayout<Panel>>,
    pub(crate) error: Option<String>,
}

#[derive(Default)]
pub(crate) struct Host {
    cache: HashMap<egui::Id, Cached>,
    seen: HashSet<egui::Id>,
}

impl Host {
    pub(crate) fn install(ctx: &egui::Context) -> Result<Self, InstallError> {
        let spec = InstallSpec::new(ShellInfo::current(), Arc::new(SystemWindows));
        embed::install(ctx, spec, &UiFonts::new(&I18nScripts))?;
        Ok(Self::default())
    }

    pub(crate) fn begin_pass(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        self.cache.retain(|id, _| self.seen.contains(id));
        self.seen.clear();
        embed::before_ui(ctx, frame);
    }

    pub(crate) fn show<C: DockContent<Panel>>(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        layout: &LegacyLayout<Panel>,
        content: &mut C,
    ) -> Result<Drawn, String> {
        self.seen.insert(id);
        let specs = Specs {
            labels: layout
                .panels()
                .into_iter()
                .map(|panel| (*panel, content.logical_label(panel)))
                .collect(),
        };
        let cache = match self.cache.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(Cached {
                baseline: layout.clone(),
                workspace: Arc::new(import(layout)?),
                specs: Tracked::new(specs.clone()),
            }),
        };
        if cache.baseline != *layout {
            Arc::make_mut(&mut cache.workspace).replace(import(layout)?);
            cache.baseline = layout.clone();
        }
        if *cache.specs != specs {
            *cache.specs = specs;
        }
        let config = DockConfig::default()
            .native_windows(false)
            .new_dock_zones(false)
            .close_menu_items(false)
            .close_button(false);
        let mut bodies = Bodies(content);
        let output = ui
            .push_id(id, |ui| {
                DockArea::new(
                    "CANexus workspace",
                    Bind::given(Arc::clone(&cache.workspace)),
                    &cache.specs,
                    &mut bodies,
                    config,
                )
                .show(ui)
            })
            .inner;
        if output.error.is_some() {
            return Ok(Drawn {
                replacement: None,
                error: Some("Next Craft rejected the dock geometry".into()),
            });
        }
        let mut actions = output.actions;
        actions.extend(output.requested);
        if actions.is_empty() {
            return Ok(Drawn {
                replacement: None,
                error: None,
            });
        }
        let mut candidate = (*cache.workspace).clone();
        let result = candidate
            .apply_all(actions, false, permissions)
            .map_err(|error| error.to_string())
            .and_then(|_| export(&candidate));
        match result {
            Ok(replacement) => {
                cache.workspace = Arc::new(candidate);
                cache.baseline = replacement.clone();
                Ok(Drawn {
                    replacement: Some(replacement),
                    error: None,
                })
            }
            Err(error) => Ok(Drawn {
                replacement: None,
                error: Some(format!("Next Craft layout edit refused: {error}")),
            }),
        }
    }
}

pub(crate) fn before_input(ctx: &egui::Context) {
    let mode = if ctx.style().visuals.dark_mode {
        craft_theme::ModeChoice::Dark
    } else {
        craft_theme::ModeChoice::Light
    };
    embed::before_input(ctx, |_| FrameInput::new(RootEnv::default().mode(mode)));
}

pub(crate) fn close_guard(ctx: &egui::Context, allow: bool) -> bool {
    let mut pending = false;
    embed::logic(ctx, || {
        if allow {
            embed::CloseDecision::Close
        } else {
            pending = true;
            embed::CloseDecision::Hold
        }
    });
    pending
}

fn import(layout: &LegacyLayout<Panel>) -> Result<Workspace<Panel>, String> {
    layout.validate().map_err(|error| error.to_string())?;
    let root = layout.root.as_ref().map(import_node).transpose()?;
    let mut floating = Vec::with_capacity(layout.floating.len());
    for window in &layout.floating {
        let LegacyNode::Tabs { panels, active } = &window.root else {
            return Err(
                "Next Craft preview retains legacy rendering for floating split trees".into(),
            );
        };
        if window.native.is_some()
            || window.monitor.is_some()
            || window.monitor_size.is_some()
            || window.minimized
        {
            return Err("Next Craft preview retains legacy native window placement".into());
        }
        let [x, y, width, height] = window.rect;
        floating.push(Floating::single(
            window.id,
            panels.clone(),
            *active,
            egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(width, height)),
        ));
    }
    let workspace = Workspace::new(Layout::new(root, floating));
    workspace.validate().map_err(|error| error.to_string())?;
    Ok(workspace)
}

fn import_node(node: &LegacyNode<Panel>) -> Result<Node<Panel>, String> {
    match node {
        LegacyNode::Tabs { panels, active } => Ok(Node::tabs(panels.clone(), *active)),
        LegacyNode::Split {
            axis,
            size,
            first,
            second,
        } => {
            let LegacySize::Ratio(ratio) = size else {
                return Err("Fixed splits require a portable ratio".into());
            };
            Ok(Node::split(
                match axis {
                    SplitAxis::Horizontal => Axis::X,
                    SplitAxis::Vertical => Axis::Y,
                },
                SplitSize::Ratio(*ratio),
                import_node(first)?,
                import_node(second)?,
            ))
        }
        _ => Err("Next Craft preview retains legacy rendering for unsupported dock nodes".into()),
    }
}

fn export(workspace: &Workspace<Panel>) -> Result<LegacyLayout<Panel>, String> {
    workspace.validate().map_err(|error| error.to_string())?;
    if !workspace.hidden().is_empty() {
        return Err("Close project widgets through the catalog".into());
    }
    let layout = workspace.layout();
    let root = layout.root.as_ref().map(export_node).transpose()?;
    let mut floating = Vec::with_capacity(layout.floating.len());
    for window in &layout.floating {
        let [group] = window.groups() else {
            return Err("Multiple groups in one floating column require a portable adapter".into());
        };
        if window.native.is_some() || window.column.iconic || group.minimized {
            return Err("Native placement or collapsed windows require a portable adapter".into());
        }
        let rect = window.rect;
        floating.push(
            LegacyFloating::single(
                group.panels.clone(),
                group.active,
                [rect.left(), rect.top(), rect.width(), rect.height()],
            )
            .with_id(window.id),
        );
    }
    let result = LegacyLayout { root, floating };
    result.validate().map_err(|error| error.to_string())?;
    Ok(result)
}

fn export_node(node: &Node<Panel>) -> Result<LegacyNode<Panel>, String> {
    match node {
        Node::Tabs { panels, active, .. } => Ok(LegacyNode::Tabs {
            panels: panels.clone(),
            active: *active,
        }),
        Node::Split {
            axis,
            size,
            first,
            second,
            ..
        } => {
            let SplitSize::Ratio(ratio) = size else {
                return Err("Fixed splits require a portable ratio".into());
            };
            Ok(LegacyNode::Split {
                axis: match axis {
                    Axis::X => SplitAxis::Horizontal,
                    Axis::Y => SplitAxis::Vertical,
                    _ => return Err("Unsupported split axis".into()),
                },
                size: LegacySize::Ratio(*ratio),
                first: Box::new(export_node(first)?),
                second: Box::new(export_node(second)?),
            })
        }
        _ => Err("Dock columns and accordions require a portable adapter".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_behavior::dock::{Action, DockPlacement};

    #[test]
    fn production_layout_round_trips() {
        let layout = crate::default_layout();
        assert_eq!(export(&import(&layout).unwrap()).unwrap(), layout);
    }

    #[test]
    fn project_widget_keys_survive_next_craft_tab_move() {
        let first = Panel::ProjectWidget(3);
        let second = Panel::ProjectWidget(5);
        let layout = LegacyLayout {
            root: Some(LegacyNode::Split {
                axis: SplitAxis::Horizontal,
                size: LegacySize::Ratio(0.5),
                first: Box::new(LegacyNode::Tabs {
                    panels: vec![first],
                    active: 0,
                }),
                second: Box::new(LegacyNode::Tabs {
                    panels: vec![second],
                    active: 0,
                }),
            }),
            floating: Vec::new(),
        };
        let mut workspace = import(&layout).unwrap();
        workspace
            .apply(
                Action::move_beside(second, first, DockPlacement::tab(None)),
                false,
                permissions,
            )
            .unwrap();
        let result = export(&workspace).unwrap();
        assert!(result.contains(&first));
        assert!(result.contains(&second));
        assert!(matches!(result.root, Some(LegacyNode::Tabs { .. })));
    }
}
