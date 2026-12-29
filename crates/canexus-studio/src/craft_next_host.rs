//! Production host for Craft DockArea.
//!
//! Every floating workspace has a complete root tree. Existing portable and
//! machine-local persistence formats remain authoritative during model migration.

use crate::toolbar_icons::{icon_button, paint_icon, ToolbarIcon};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use craft_behavior::{
    dock::{Floating, Layout, Node, Permissions, SplitSize, Workspace},
    Axis,
};
use craft_host::target::{Backend, ShellInfo};
use craft_ui::{
    docking::{
        DockContent, Floating as LegacyFloating, Layout as LegacyLayout, Monitor,
        Node as LegacyNode,
    },
    layout::{SplitAxis, SplitSize as LegacySize},
};
use craft_ui_next::{
    contract::{Bind, BodyCx, PlainData, SizeLimits, Tracked},
    docking::{DockConfig, DockPanels, DockSource, HeaderPlace, PanelSpec, PanelSpecs, SourceKind},
    fonts::{I18nScripts, UiFonts},
    patterns::dock::DockArea,
    runtime::{
        env::{Env, RootEnv, Scale},
        frame::FrameInput,
        InstallError, InstallSpec,
    },
    shell::embed,
    style::UiTokens,
    tabs::PanelTabLook,
};
use craft_window::system::SystemWindows;
use eframe::egui;

#[path = "craft_next_transfer.rs"]
mod transfer;

use crate::area_fit::{self, Fitted, Measure};
use crate::{native_monitors, Panel};
use canexus_studio::design_system::craft_next::root_appearance;

/// What the dock has to know about each panel besides its body.
pub(crate) trait PanelFacts {
    fn tab_icon(&self, panel: &Panel) -> ToolbarIcon;
    /// The smallest useful size in characters and lines.
    fn least_text(&self, panel: &Panel) -> [u16; 2];
}

/// The shown tab is a raised block, and a title that does not fit ends in an
/// ellipsis; Craft shows the whole title as its tooltip.
const TAB_LOOK: PanelTabLook = PanelTabLook::Block;

/// The icon slot of a tab drawn at `tab`, matching Craft's own tab layout.
fn tab_icon_slot(tab: egui::Rect, tokens: &UiTokens) -> egui::Rect {
    let side = tokens.size.icon.sm;
    let left = tab.left() + 2.0 * tokens.space.pad.control;
    egui::Rect::from_center_size(
        egui::pos2(left + side * 0.5, tab.center().y),
        egui::Vec2::splat(side),
    )
}

/// Paints each widget's icon into the icon slot of its tab. Craft only draws
/// data-colour swatches there, so the swatch is covered in the tab's own fill,
/// that of [`TAB_LOOK`].
fn paint_tab_icons(
    ui: &egui::Ui,
    sources: &[DockSource<Panel>],
    layout: &LegacyLayout<Panel>,
    icons: &impl PanelFacts,
) {
    let tokens = &Env::of(ui).tokens;
    let colors = &tokens.color;
    for source in sources {
        let SourceKind::Tab(panel) = &source.kind else {
            continue;
        };
        let shown = layout
            .root
            .as_ref()
            .is_some_and(|root| is_shown(root, panel));
        let hovered = ui
            .ctx()
            .read_response(source.id)
            .is_some_and(|response| response.hovered());
        let ink = if shown {
            colors.text.normal
        } else {
            colors.text.muted
        };
        let slot = tab_icon_slot(source.rect, tokens);
        let painter = ui.painter().with_clip_rect(source.rect);
        let covered = slot.expand(1.0);
        if shown {
            painter.rect_filled(covered, 0.0, color32(colors.surface.control));
        } else {
            painter.rect_filled(covered, 0.0, color32(colors.surface.canvas));
            if hovered {
                painter.rect_filled(covered, 0.0, color32(colors.state.hover));
            }
        }
        paint_icon(
            &painter,
            icons.tab_icon(panel),
            slot.center(),
            slot.width() / 16.0,
            egui::Stroke::new(1.25, color32(ink)),
        );
    }
}

fn color32(color: craft_theme::Rgba) -> egui::Color32 {
    let [r, g, b, a] = color.0;
    egui::Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// Whether `panel` is the front tab of its group.
fn is_shown(node: &LegacyNode<Panel>, panel: &Panel) -> bool {
    match node {
        LegacyNode::Tabs { panels, active } => panels.get(*active) == Some(panel),
        LegacyNode::Split { first, second, .. } => {
            is_shown(first, panel) || is_shown(second, panel)
        }
        // `import` refuses every other node before anything is drawn.
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Specs {
    /// Name and smallest size in points.
    panels: Vec<(Panel, String, egui::Vec2)>,
}

impl Specs {
    fn least(&self, panel: &Panel) -> egui::Vec2 {
        self.panels
            .iter()
            .find(|(key, _, _)| key == panel)
            .map_or(egui::Vec2::ZERO, |(_, _, least)| *least)
    }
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
            .panels
            .iter()
            .find(|(key, _, _)| key == panel)
            .map_or_else(
                || crate::panel_label(panel).to_owned(),
                |(_, label, _)| label.clone(),
            );
        // The swatch reserves the tab's icon slot; `paint_tab_icons` fills it.
        PanelSpec::new(label)
            .swatch(None)
            .host_body()
            .limits(SizeLimits::at_least(self.least(panel)))
    }

    fn permissions(&self, panel: &Panel) -> Permissions {
        permissions(panel)
    }
}

struct Bodies<'a, C>(&'a mut C, HashSet<Panel>);

impl<C: DockContent<Panel>> DockPanels<Panel> for Bodies<'_, C> {
    fn body(&mut self, panel: &Panel, ui: &mut egui::Ui, _: &mut BodyCx<'_>) {
        self.0.body(ui, panel);
        if ui.is_rect_visible(ui.min_rect()) {
            self.1.insert(*panel);
        }
    }

    fn group_header(
        &mut self,
        panels: &[Panel],
        active: usize,
        ui: &mut egui::Ui,
        _: &mut BodyCx<'_>,
    ) {
        if let Some(panel) = panels.get(active) {
            self.0.group_header(ui, panels, panel, false);
        }
    }

    fn header_place(&self, _: &[Panel], _: usize) -> HeaderPlace {
        // Widget actions follow the tabs, like window controls.
        HeaderPlace::end(0.4)
    }
}

struct Cached {
    baseline: LegacyLayout<Panel>,
    /// The baseline adapted to the room, and what that depends on.
    fitted: Option<Fitted<Panel>>,
    size: egui::Vec2,
    chosen: Vec<Panel>,
    /// The user changed the layout since it was adapted.
    stale: bool,
    /// The layout in `workspace`.
    shown: LegacyLayout<Panel>,
    workspace: Arc<Workspace<Panel>>,
    specs: Tracked<Specs>,
}

pub(crate) struct Drawn {
    pub(crate) replacement: Option<LegacyLayout<Panel>>,
    pub(crate) error: Option<String>,
    visible: usize,
    transfer: Option<transfer::Transfer>,
}

#[derive(Default)]
pub(crate) struct Host {
    cache: HashMap<egui::Id, Cached>,
    seen: HashSet<egui::Id>,
    next_window: u64,
    native_split_rendered: bool,
    /// Panels in the order the user brought them to the front, the last one
    /// at the end. Only for areas that show neighbours as tabs.
    chosen: Vec<Panel>,
}

impl Host {
    /// Shows `panel` in front where its neighbours became tabs.
    pub(crate) fn reveal(&mut self, panel: Panel) {
        to_end(&mut self.chosen, panel);
    }

    pub(crate) fn install(ctx: &egui::Context) -> Result<Self, InstallError> {
        // ShellInfo::current defaults to X11. Match winit's native backend
        // selection so Wayland does not advertise desktop window positions.
        let shell = ShellInfo::current().backend(Backend::from_env());
        let spec = InstallSpec::new(shell, Arc::new(SystemWindows));
        embed::install(ctx, spec, &UiFonts::new(&I18nScripts))?;
        Ok(Self::default())
    }

    pub(crate) fn begin_pass(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        self.cache.retain(|id, _| self.seen.contains(id));
        self.seen.clear();
        embed::before_ui(ctx, frame);
    }

    pub(crate) fn native_split_rendered(&self) -> bool {
        self.native_split_rendered
    }

    /// Each floating group is a real workspace root, not a Craft floating column.
    /// The portable graph and widget registry still belong to the owning page.
    pub(crate) fn show<C: DockContent<Panel> + PanelFacts>(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        layout: &LegacyLayout<Panel>,
        content: &mut C,
        monitor_update: &native_monitors::MonitorUpdate,
    ) -> Result<Drawn, String> {
        let monitors = &monitor_update.monitors;
        // Preflight every tree before painting anything. Falling back after
        // rendering a widget would run its body twice in one pass.
        layout.validate().map_err(|error| error.to_string())?;
        let root = LegacyLayout {
            root: layout.root.clone(),
            floating: Vec::new(),
        };
        import(&root)?;
        for window in &layout.floating {
            import(&window_layout(window))?;
        }
        let floor = layout
            .floating
            .iter()
            .map(|window| window.id)
            .max()
            .unwrap_or(0);
        self.next_window = self.next_window.max(floor.saturating_add(1));
        let mut candidate = layout.clone();
        let drawn = self.show_area(ui, id, &root, layout, content)?;
        let visible = drawn.visible;
        let mut cross_transfer = drawn.transfer;
        let mut error = drawn.error;
        let mut additions = Vec::new();
        if let Some(replacement) = drawn.replacement {
            candidate.root = replacement.root;
            additions.extend(replacement.floating);
        }
        let context = ui.ctx().clone();
        let mut windows = Vec::with_capacity(layout.floating.len());
        let mut redock = Vec::new();
        for window in &layout.floating {
            if monitor_update.waiting {
                windows.push(window.clone());
                continue;
            }
            let area = id.with(("floating-dock-root", window.id));
            let viewport = egui::ViewportId::from_hash_of((id, "floating-dock-root", window.id));
            let [_, _, width, height] = window.rect;
            let size = [width.round() as u32, height.round() as u32];
            let title = crate::first_docked_panel(&window.root).map_or_else(
                || "Engineering workspace".to_owned(),
                |panel| content.logical_label(&panel),
            );
            let mut builder =
                canexus_studio::app_icon::detached_window(egui::ViewportBuilder::default())
                    .with_title(title.clone())
                    .with_inner_size([width, height])
                    .with_min_inner_size([160.0, 100.0]);
            if let Some([x, y, _, _]) = window.native {
                let position = [x.round() as i32, y.round() as i32];
                let reachable = native_monitors::page_position_reachable(position, size, monitors);
                let position = if reachable {
                    Some(position)
                } else {
                    native_monitors::recover_page_position(size, monitors)
                };
                if let Some([x, y]) = position {
                    builder = builder.with_position([x as f32, y as f32]);
                }
            }
            let local = window_layout(window);
            let mut draw = |ui: &mut egui::Ui, class: egui::ViewportClass| {
                crate::measurement_keys::note(ui.ctx());
                let close = class != egui::ViewportClass::EmbeddedWindow
                    && ui.input(|input| input.viewport().close_requested());
                if close {
                    // The page owns this tree. Closing a window docks its tree;
                    // it must never destroy the widget instances.
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
                let dock = close
                    || ui
                        .add(icon_button(ToolbarIcon::Dock, "Dock workspace"))
                        .clicked();
                if dock {
                    return (
                        true,
                        Ok(Drawn {
                            replacement: None,
                            error: None,
                            visible: 0,
                            transfer: None,
                        }),
                        None,
                    );
                }
                let drawn = self.show_area(ui, area, &local, layout, content);
                if class != egui::ViewportClass::EmbeddedWindow
                    && drawn
                        .as_ref()
                        .is_ok_and(|drawn| drawn.visible >= 3 && drawn.error.is_none())
                    && has_axis(&window.root, SplitAxis::Horizontal)
                    && has_axis(&window.root, SplitAxis::Vertical)
                {
                    self.native_split_rendered = true;
                }
                let geometry = if class == egui::ViewportClass::EmbeddedWindow {
                    None
                } else {
                    native_monitors::ViewportGeometry::read(ui.ctx())
                };
                (false, drawn, geometry)
            };
            let host = craft_ui_next::runtime::windows::WindowHost::of(&context);
            let native = host.opens_windows() && host.positions_reported();
            let result = if native {
                context.try_show_viewport_immediate(viewport, builder, &mut draw)
            } else {
                // Wayland and embedded hosts do not offer reliable desktop
                // positioning; the same full DockArea is used in-app.
                egui::Window::new(title)
                    .id(area)
                    .default_pos(egui::pos2(window.rect[0], window.rect[1]))
                    .default_size([width, height])
                    .show(&context, |ui| draw(ui, egui::ViewportClass::EmbeddedWindow))
                    .and_then(|response| response.inner)
            };
            let Some((dock, drawn, geometry)) = result else {
                if native {
                    error = Some(
                        "Unable to create native workspace window; the layout is retained".into(),
                    );
                }
                windows.push(window.clone());
                continue;
            };
            if dock {
                context.send_viewport_cmd(egui::ViewportCommand::Focus);
                redock.push(window.clone());
                continue;
            }
            let mut updated = window.clone();
            // An old title-only minimized float reopens as a full workspace.
            updated.minimized = false;
            match drawn {
                Ok(drawn) => {
                    if drawn.transfer.is_some() {
                        cross_transfer = drawn.transfer;
                    }
                    if drawn.error.is_some() {
                        error = drawn.error;
                    }
                    if let Some(replacement) = drawn.replacement {
                        additions.extend(replacement.floating);
                        let Some(root) = replacement.root else {
                            // The last group floated into a new workspace.
                            continue;
                        };
                        updated.root = root;
                    }
                }
                Err(problem) => error = Some(problem),
            }
            if let Some(geometry) = geometry {
                let [_, _, width, height] = geometry.logical_rect();
                updated.rect[2] = width.round();
                updated.rect[3] = height.round();
                let monitors = monitor_update.viewport_monitors(geometry);
                if geometry.reachable(&monitors) {
                    let relative = native_monitors::ViewportGeometry::read(&context)
                        .and_then(|parent| geometry.relative_to(parent));
                    record_native_geometry(
                        &mut updated,
                        geometry.logical_rect(),
                        relative,
                        &monitors,
                    );
                } else if let Some([x, y]) =
                    native_monitors::recover_page_position(geometry.size(), &monitors)
                {
                    // OuterPosition consumes the receiving viewport's points.
                    // Persist the actual observation, not the requested move.
                    context.send_viewport_cmd_to(
                        viewport,
                        egui::ViewportCommand::OuterPosition(egui::pos2(x as f32, y as f32)),
                    );
                }
            }
            windows.push(updated);
        }
        for window in redock {
            candidate.root = join_roots(candidate.root.take(), window.root);
        }
        for window in additions {
            let id = self.next_window;
            self.next_window = self
                .next_window
                .checked_add(1)
                .ok_or("Floating workspace identity exhausted")?;
            windows.push(window.with_id(id));
        }
        candidate.floating = windows;
        let checked = cross_transfer
            .map_or(Ok(()), |transfer| transfer.apply(&mut candidate))
            .and_then(|_| candidate.validate().map_err(|error| error.to_string()));
        if let Err(problem) = checked {
            // Keep the entire old forest on error; never publish only one
            // side of a move between workspaces.
            return Ok(Drawn {
                replacement: None,
                error: Some(format!("Workspace transaction refused: {problem}")),
                visible,
                transfer: None,
            });
        }
        Ok(Drawn {
            replacement: (candidate != *layout).then_some(candidate),
            error,
            visible,
            transfer: None,
        })
    }

    fn show_area<C: DockContent<Panel> + PanelFacts>(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        layout: &LegacyLayout<Panel>,
        forest: &LegacyLayout<Panel>,
        content: &mut C,
    ) -> Result<Drawn, String> {
        self.seen.insert(id);
        let tokens = &Env::of(ui).tokens.size;
        let (tabs, gap, pane) = (tokens.panel_header, tokens.pane.gap, tokens.pane.least);
        let cell = text_cell(ui);
        let specs = Specs {
            panels: layout
                .panels()
                .into_iter()
                .map(|panel| {
                    let least = egui::Vec2::from(content.least_text(panel).map(f32::from)) * cell;
                    let least = least.max(egui::Vec2::splat(pane));
                    (*panel, content.logical_label(panel), least)
                })
                .collect(),
        };
        let size = ui.available_size_before_wrap();
        let fit = |chosen: &[Panel]| {
            let measure = Measure {
                least: &|panel: &Panel| specs.least(panel),
                tabs,
                gap,
            };
            layout
                .root
                .as_ref()
                .map(|root| measure.fit(root, size, chosen))
        };
        let cache = match self.cache.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let cache = entry.into_mut();
                if cache.stale
                    || cache.baseline != *layout
                    || cache.size != size
                    || cache.chosen != self.chosen
                    || *cache.specs != specs
                {
                    // A new panel is shown in front.
                    for panel in layout.panels() {
                        if !cache.baseline.contains(panel) {
                            to_end(&mut self.chosen, *panel);
                        }
                    }
                    let fitted = fit(&self.chosen);
                    let shown = shown_layout(layout, fitted.as_ref());
                    if cache.shown != shown {
                        Arc::make_mut(&mut cache.workspace).replace(import(&shown)?);
                        cache.shown = shown;
                    }
                    cache.fitted = fitted;
                    cache.size = size;
                    cache.stale = false;
                    cache.chosen.clone_from(&self.chosen);
                    cache.baseline = layout.clone();
                }
                if *cache.specs != specs {
                    *cache.specs = specs;
                }
                cache
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let fitted = fit(&self.chosen);
                let shown = shown_layout(layout, fitted.as_ref());
                entry.insert(Cached {
                    baseline: layout.clone(),
                    fitted,
                    size,
                    stale: false,
                    chosen: self.chosen.clone(),
                    workspace: Arc::new(import(&shown)?),
                    shown,
                    specs: Tracked::new(specs),
                })
            }
        };
        let shown = cache.shown.clone();
        let config = DockConfig::default()
            .native_windows(false)
            .new_dock_zones(false)
            .close_menu_items(false)
            .tab_look(TAB_LOOK)
            .close_button(false);
        let mut bodies = Bodies(content, HashSet::new());
        let (output, transfer) = ui
            .push_id(id, |ui| {
                let output = DockArea::new(
                    "CANexus workspace",
                    Bind::given(Arc::clone(&cache.workspace)),
                    &cache.specs,
                    &mut bodies,
                    config,
                )
                .show(ui);
                paint_tab_icons(ui, &output.sources, &shown, &*bodies.0);
                let transfer = if output.error.is_none() {
                    transfer::receive(ui, &output.response, &shown, forest)
                } else {
                    None
                };
                (output, transfer)
            })
            .inner;
        let visible = bodies.1.len();
        if output.error.is_some() {
            return Ok(Drawn {
                replacement: None,
                error: Some("Next Craft rejected the dock geometry".into()),
                visible,
                transfer: None,
            });
        }
        let mut actions = output.actions;
        actions.extend(output.requested);
        if actions.is_empty() {
            return Ok(Drawn {
                replacement: None,
                error: None,
                visible,
                transfer,
            });
        }
        let mut candidate = (*cache.workspace).clone();
        let result = candidate
            .apply_all(actions, false, permissions)
            .map_err(|error| error.to_string())
            .and_then(|_| export(&candidate));
        match result {
            Ok(changed) => {
                let replacement = match (&cache.fitted, &changed.root) {
                    (Some(fitted), Some(root)) if fitted.is_folded() => {
                        // Only the user's own change reaches the page. The
                        // front tab of an adapted group is no such change.
                        let before = area_fit::fronts(&fitted.root);
                        for panel in area_fit::fronts(root) {
                            if !before.contains(&panel) {
                                to_end(&mut self.chosen, panel);
                            }
                        }
                        ui.ctx().request_repaint();
                        LegacyLayout {
                            root: Some(fitted.unfold(root)),
                            floating: changed.floating,
                        }
                    }
                    _ => {
                        cache.workspace = Arc::new(candidate);
                        cache.shown = changed.clone();
                        cache.baseline = changed.clone();
                        changed
                    }
                };
                // Adapt again with the layout the page has after this change,
                // which is the former one if the change is refused.
                cache.stale = true;
                Ok(Drawn {
                    replacement: (replacement != *layout).then_some(replacement),
                    error: None,
                    visible,
                    transfer,
                })
            }
            Err(error) => Ok(Drawn {
                replacement: None,
                error: Some(format!("Next Craft layout edit refused: {error}")),
                visible,
                transfer,
            }),
        }
    }
}

pub(crate) fn before_input(ctx: &egui::Context) {
    let theme = ctx.theme();
    embed::before_input(ctx, |_| {
        let scale = canexus_studio::design_system::text_scale(ctx);
        FrameInput::new(root_appearance(
            RootEnv::new().scale(Scale::new(scale)),
            theme,
            canexus_studio::design_system::current_density(ctx),
        ))
    });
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

fn has_axis(node: &LegacyNode<Panel>, wanted: SplitAxis) -> bool {
    match node {
        LegacyNode::Split {
            axis,
            first,
            second,
            ..
        } => *axis == wanted || has_axis(first, wanted) || has_axis(second, wanted),
        _ => false,
    }
}

/// Synthetic mixed-split window for native CI; no project writes or physical hardware.
pub(crate) fn smoke_layout() -> LegacyLayout<Panel> {
    let tabs = |panel| LegacyNode::Tabs {
        panels: vec![panel],
        active: 0,
    };
    let detached = LegacyNode::Split {
        axis: SplitAxis::Horizontal,
        size: LegacySize::Ratio(0.6),
        first: Box::new(tabs(Panel::Plot)),
        second: Box::new(LegacyNode::Split {
            axis: SplitAxis::Vertical,
            size: LegacySize::Ratio(0.5),
            first: Box::new(tabs(Panel::Inspector)),
            second: Box::new(tabs(Panel::Signals)),
        }),
    };
    LegacyLayout {
        root: Some(tabs(Panel::Trace)),
        floating: vec![LegacyFloating::new(detached, [20.0, 30.0, 900.0, 650.0]).with_id(42)],
    }
}

/// Record the current monitor, not the stale display from a loaded layout.
/// The monitor rectangles are projected into the reporting viewport's points.
fn record_native_geometry(
    window: &mut LegacyFloating<Panel>,
    native: [f32; 4],
    parent_relative: Option<[f32; 2]>,
    monitors: &[Monitor],
) {
    let [x, y, width, height] = native;
    let center = egui::pos2(x + width * 0.5, y + height * 0.5);
    let distance = |monitor: &Monitor| {
        let [left, top, width, height] = monitor.rect;
        egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(width, height))
            .distance_sq_to_pos(center)
    };
    window.native = Some(native);
    window.monitor = monitors
        .iter()
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
        .cloned();
    window.monitor_size = None;
    if let Some([x, y]) = parent_relative {
        window.rect[0] = x;
        window.rect[1] = y;
    }
}

fn to_end(chosen: &mut Vec<Panel>, panel: Panel) {
    chosen.retain(|other| *other != panel);
    chosen.push(panel);
}

/// The layout with its root as adapted to the room.
fn shown_layout(
    layout: &LegacyLayout<Panel>,
    fitted: Option<&Fitted<Panel>>,
) -> LegacyLayout<Panel> {
    LegacyLayout {
        root: fitted.map(|fitted| fitted.root.clone()),
        floating: layout.floating.clone(),
    }
}

/// Points of one character and one table line, in the text size and density
/// of this window.
fn text_cell(ui: &egui::Ui) -> egui::Vec2 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, '0'));
    let row = canexus_studio::design_system::current_density(ui.ctx())
        .metrics()
        .table_row;
    egui::vec2(width, row)
}

fn window_layout(window: &LegacyFloating<Panel>) -> LegacyLayout<Panel> {
    LegacyLayout {
        root: Some(window.root.clone()),
        floating: Vec::new(),
    }
}

/// Redocking preserves both complete subtrees and their active tabs.
fn join_roots(
    root: Option<LegacyNode<Panel>>,
    incoming: LegacyNode<Panel>,
) -> Option<LegacyNode<Panel>> {
    Some(match root {
        Some(root) => LegacyNode::Split {
            axis: SplitAxis::Horizontal,
            size: LegacySize::Ratio(0.5),
            first: Box::new(root),
            second: Box::new(incoming),
        },
        None => incoming,
    })
}

fn import(layout: &LegacyLayout<Panel>) -> Result<Workspace<Panel>, String> {
    layout.validate().map_err(|error| error.to_string())?;
    let root = layout.root.as_ref().map(import_node).transpose()?;
    let mut floating = Vec::with_capacity(layout.floating.len());
    for window in &layout.floating {
        let LegacyNode::Tabs { panels, active } = &window.root else {
            return Err("Floating trees must be projected as independent workspaces".into());
        };
        if window.native.is_some()
            || window.monitor.is_some()
            || window.monitor_size.is_some()
            || window.minimized
        {
            return Err("Native placement belongs to the application window host".into());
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
            let size = match size {
                LegacySize::Ratio(value) => SplitSize::Ratio(*value),
                LegacySize::FixedFirst(value) => SplitSize::FixedFirst(*value),
                LegacySize::FixedSecond(value) => SplitSize::FixedSecond(*value),
            };
            Ok(Node::split(
                match axis {
                    SplitAxis::Horizontal => Axis::X,
                    SplitAxis::Vertical => Axis::Y,
                },
                size,
                import_node(first)?,
                import_node(second)?,
            ))
        }
        _ => Err("Unsupported saved dock node; layout retained".into()),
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
            let size = match size {
                SplitSize::Ratio(value) => LegacySize::Ratio(*value),
                SplitSize::FixedFirst(value) => LegacySize::FixedFirst(*value),
                SplitSize::FixedSecond(value) => LegacySize::FixedSecond(*value),
                _ => return Err("Unsupported split size".into()),
            };
            Ok(LegacyNode::Split {
                axis: match axis {
                    Axis::X => SplitAxis::Horizontal,
                    Axis::Y => SplitAxis::Vertical,
                    _ => return Err("Unsupported split axis".into()),
                },
                size,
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
    fn only_the_front_tab_of_each_group_counts_as_shown() {
        let group = |panels: &[Panel], active| {
            Box::new(LegacyNode::Tabs {
                panels: panels.to_vec(),
                active,
            })
        };
        let root = LegacyNode::Split {
            axis: SplitAxis::Horizontal,
            size: LegacySize::Ratio(0.5),
            first: group(&[Panel::Trace, Panel::Plot], 1),
            second: group(&[Panel::Inspector], 0),
        };
        assert!(is_shown(&root, &Panel::Plot));
        assert!(is_shown(&root, &Panel::Inspector));
        assert!(!is_shown(&root, &Panel::Trace));
        assert!(!is_shown(&root, &Panel::Signals));
    }

    #[test]
    fn tab_icon_slot_stays_inside_the_tab_in_both_densities() {
        use canexus_studio::design_system::{craft_next::resolved_tokens, Density};
        for density in [Density::Compact, Density::Comfortable] {
            let tokens = resolved_tokens(egui::Theme::Dark, density);
            let tab = egui::Rect::from_min_size(
                egui::pos2(40.0, 10.0),
                egui::vec2(120.0, tokens.size.panel_header),
            );
            let slot = tab_icon_slot(tab, &tokens);
            assert!(tab.contains_rect(slot.expand(1.0)));
            assert_eq!(slot.center().y, tab.center().y);
        }
    }

    #[test]
    fn floating_workspace_keeps_mixed_split_tree_and_identity() {
        let tree = LegacyNode::Split {
            axis: SplitAxis::Horizontal,
            size: LegacySize::Ratio(0.6),
            first: Box::new(LegacyNode::Tabs {
                panels: vec![Panel::Trace],
                active: 0,
            }),
            second: Box::new(LegacyNode::Split {
                axis: SplitAxis::Vertical,
                size: LegacySize::Ratio(0.4),
                first: Box::new(LegacyNode::Tabs {
                    panels: vec![Panel::Plot],
                    active: 0,
                }),
                second: Box::new(LegacyNode::Tabs {
                    panels: vec![Panel::Inspector, Panel::Signals],
                    active: 1,
                }),
            }),
        };
        let window = LegacyFloating::new(tree.clone(), [20.0, 30.0, 800.0, 600.0]).with_id(42);
        let projected = window_layout(&window);
        let restored = export(&import(&projected).unwrap()).unwrap();
        assert_eq!(restored.root, Some(tree.clone()));
        assert_eq!(window.id, 42);
        assert!(restored.floating.is_empty());
        assert_eq!(join_roots(None, tree.clone()), Some(tree.clone()));
        let docked = LegacyLayout {
            root: join_roots(
                Some(LegacyNode::Tabs {
                    panels: vec![Panel::Canopen],
                    active: 0,
                }),
                tree,
            ),
            floating: Vec::new(),
        };
        assert!(docked.validate().is_ok());
        assert_eq!(docked.panels().len(), 5);
        assert_eq!(export(&import(&docked).unwrap()).unwrap(), docked);
    }

    #[test]
    fn native_geometry_replaces_stale_monitor_metadata() {
        let mut layout = smoke_layout();
        let window = &mut layout.floating[0];
        let stale = Monitor {
            name: Some("removed-display".into()),
            rect: [90_000.0, 0.0, 1920.0, 1080.0],
            scale: 1.0,
            work_area: None,
        };
        let current = Monitor {
            name: Some("current-display".into()),
            rect: [0.0, 0.0, 1280.0, 720.0],
            scale: 1.5,
            work_area: None,
        };
        window.monitor = Some(stale);
        window.native = Some([90_080.0, 100.0, 480.0, 360.0]);
        let root = window.root.clone();
        record_native_geometry(
            window,
            [100.0, 120.0, 480.0, 360.0],
            Some([90.0, 100.0]),
            std::slice::from_ref(&current),
        );
        assert_eq!(window.monitor, Some(current));
        assert_eq!(window.native, Some([100.0, 120.0, 480.0, 360.0]));
        assert_eq!(&window.rect[..2], &[90.0, 100.0]);
        assert_eq!(window.root, root);
        assert_eq!(window.id, 42);
    }

    #[test]
    fn fixed_split_sizes_round_trip_from_saved_workspaces() {
        for size in [
            LegacySize::FixedFirst(220.0),
            LegacySize::FixedSecond(180.0),
        ] {
            let layout = LegacyLayout {
                root: Some(LegacyNode::Split {
                    axis: SplitAxis::Horizontal,
                    size,
                    first: Box::new(LegacyNode::Tabs {
                        panels: vec![Panel::Trace],
                        active: 0,
                    }),
                    second: Box::new(LegacyNode::Tabs {
                        panels: vec![Panel::Inspector],
                        active: 0,
                    }),
                }),
                floating: Vec::new(),
            };
            assert_eq!(export(&import(&layout).unwrap()).unwrap(), layout);
        }
    }

    #[test]
    fn resize_nested_split_in_independent_workspace() {
        let layout = smoke_layout();
        let local = window_layout(&layout.floating[0]);
        let mut workspace = import(&local).unwrap();
        workspace
            .apply(
                Action::resize_split(vec![true], SplitSize::Ratio(0.7)),
                false,
                permissions,
            )
            .unwrap();
        let updated = export(&workspace).unwrap();
        assert_ne!(updated, local);
        let root = updated.root.as_ref().unwrap();
        assert!(has_axis(root, SplitAxis::Horizontal));
        assert!(has_axis(root, SplitAxis::Vertical));
        assert_eq!(updated.panels().len(), 3);
        assert!(updated.contains(&Panel::Plot));
        assert!(updated.contains(&Panel::Inspector));
        assert!(updated.contains(&Panel::Signals));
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
