//! Independent next-generation Craft dock proof; no hardware or project writes.

extern crate craft_ui_next as craft_ui;

#[path = "../src/craft_next_layout.rs"]
mod craft_next_layout;
#[path = "../src/native_renderer.rs"]
mod native_renderer;

use std::{
    cell::Cell,
    collections::HashSet,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use canexus_project::{DockAxis, DockNode, WidgetInstance, WorkspacePage};
use craft_behavior::dock::{Permissions, Workspace};
use craft_host::target::{Backend, ShellInfo};
use craft_ui::{
    contract::{Bind, BodyCx, Tracked},
    docking::{DockConfig, DockPanels, PanelSpec, PanelSpecs},
    fonts::{I18nScripts, UiFonts},
    patterns::dock::DockArea,
    runtime::{env::RootEnv, frame::FrameInput, InstallSpec},
    shell::embed,
};
use craft_window::system::SystemWindows;
use eframe::egui;

#[derive(Clone, Debug, Default, PartialEq, craft_ui::contract::PlainData)]
struct Specs;

fn permissions() -> Permissions {
    Permissions::ALL.closable(false).collapses(false)
}

impl PanelSpecs<String> for Specs {
    fn spec(&self, panel: &String) -> PanelSpec {
        PanelSpec::new(panel.clone()).host_body()
    }

    fn permissions(&self, _: &String) -> Permissions {
        permissions()
    }
}

struct Panels<'a> {
    seen: &'a mut HashSet<String>,
}

impl DockPanels<String> for Panels<'_> {
    fn body(&mut self, panel: &String, ui: &mut egui::Ui, _: &mut BodyCx<'_>) {
        let heading = ui.heading(panel);
        if panel == "Trace" {
            egui::Grid::new("trace-fixture").show(ui, |ui| {
                ui.label("Time");
                ui.label("CAN ID");
                ui.label("Data");
                ui.end_row();
                ui.label("0.010");
                ui.monospace("123");
                ui.monospace("12 34");
                ui.end_row();
            });
        } else {
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width().max(1.0), 120.0),
                egui::Sense::hover(),
            );
            let points = [0.1, 0.6, 0.3, 0.85, 0.45]
                .into_iter()
                .enumerate()
                .map(|(index, value)| {
                    egui::pos2(
                        rect.left() + rect.width() * index as f32 / 4.0,
                        rect.bottom() - rect.height() * value,
                    )
                })
                .collect();
            let stroke = egui::Stroke::new(2.0, ui.visuals().selection.stroke.color);
            ui.painter().add(egui::Shape::line(points, stroke));
        }
        if ui.is_rect_visible(heading.rect) {
            self.seen.insert(panel.clone());
        }
    }
}

struct App {
    page: WorkspacePage,
    workspace: Arc<Workspace<String>>,
    specs: Tracked<Specs>,
    seen: HashSet<String>,
    error: Option<String>,
    smoke: bool,
    complete: Rc<Cell<bool>>,
    started: Instant,
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, _: &mut egui::RawInput) {
        embed::before_input(ctx, |_| FrameInput::new(RootEnv::default()));
    }

    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        embed::logic(ctx, || embed::CloseDecision::Close);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        embed::before_ui(ui.ctx(), frame);
        ui.heading("CANexus Studio | Craft next docking proof");
        if let Some(error) = &self.error {
            ui.label(error);
        }
        let config = DockConfig::default()
            .new_dock_zones(false)
            .close_menu_items(false)
            .close_button(false);
        let mut panels = Panels {
            seen: &mut self.seen,
        };
        let output = DockArea::new(
            "CANexus workspace",
            Bind::given(Arc::clone(&self.workspace)),
            &self.specs,
            &mut panels,
            config,
        )
        .show(ui);
        let mut actions = output.actions;
        actions.extend(output.requested);
        if !actions.is_empty() {
            let mut candidate = (*self.workspace).clone();
            let result = candidate
                .apply_all(actions, false, |_| permissions())
                .map_err(|error| error.to_string())
                .and_then(|_| craft_next_layout::export_page(&self.page, &candidate));
            match result {
                Ok(page) => {
                    self.workspace = Arc::new(candidate);
                    self.page = page;
                    self.error = None;
                }
                Err(error) => self.error = Some(error),
            }
        }
        if self.smoke {
            if self.complete.get() || self.started.elapsed() > Duration::from_secs(8) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.complete
                    .set(self.seen.contains("Trace") && self.seen.contains("Plot"));
                ui.ctx().request_repaint();
            }
        }
    }
}

fn fixture_page() -> WorkspacePage {
    WorkspacePage {
        id: "analysis".into(),
        name: "Analysis".into(),
        floating: false,
        root: Some("split".into()),
        widgets: ["Trace", "Plot"]
            .into_iter()
            .map(|id| WidgetInstance {
                id: id.into(),
                kind: "builtin.fixture".into(),
                title: id.into(),
                configuration_version: 1,
                configuration: String::new(),
            })
            .collect(),
        nodes: vec![
            DockNode::Split {
                id: "split".into(),
                axis: DockAxis::Horizontal,
                ratio_per_mille: 650,
                first: "trace".into(),
                second: "plot".into(),
            },
            DockNode::Tabs {
                id: "trace".into(),
                widgets: vec!["Trace".into()],
                active: 0,
            },
            DockNode::Tabs {
                id: "plot".into(),
                widgets: vec!["Plot".into()],
                active: 0,
            },
        ],
        floating_groups: Vec::new(),
        minimized: Vec::new(),
        anchors: Vec::new(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let smoke = std::env::args().any(|arg| arg == "--smoke");
    let complete = Rc::new(Cell::new(false));
    let finished = Rc::clone(&complete);
    let page = fixture_page();
    let workspace = Arc::new(craft_next_layout::import_page(&page).map_err(std::io::Error::other)?);
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1000.0, 680.0]),
        ..Default::default()
    };
    native_renderer::configure_renderer(&mut options);
    eframe::run_native(
        "CANexus Studio | Craft next docking proof",
        options,
        Box::new(move |cc| {
            let shell = ShellInfo::current().backend(Backend::from_env());
            let spec = InstallSpec::new(shell, Arc::new(SystemWindows));
            embed::install(&cc.egui_ctx, spec, &UiFonts::new(&I18nScripts))?;
            Ok(Box::new(App {
                page,
                workspace,
                specs: Tracked::new(Specs),
                seen: HashSet::new(),
                error: None,
                smoke,
                complete,
                started: Instant::now(),
            }))
        }),
    )?;
    if smoke && !finished.get() {
        return Err("Craft next did not render both fixture bodies".into());
    }
    Ok(())
}
