//! Native docking fixture with synthetic data for DEV-024.

#[path = "../src/native_renderer.rs"]
mod native_renderer;

use std::{cell::Cell, rc::Rc};

use craft_ui::{
    docking::{DockArea, DockContent, DockStyle, Layout, Node},
    layout::{SplitAxis, SplitSize},
};
use eframe::egui;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Panel {
    Trace,
    Plot,
}

#[derive(Default)]
struct Panels {
    trace_visible: bool,
    plot_visible: bool,
}

impl DockContent<Panel> for Panels {
    fn body(&mut self, ui: &mut egui::Ui, panel: &Panel) {
        match panel {
            Panel::Trace => {
                let grid = egui::Grid::new("trace").show(ui, |ui| {
                    ui.strong("Time");
                    ui.strong("Channel");
                    ui.strong("ID");
                    ui.strong("Data");
                    ui.end_row();
                    for (time, channel, id, data) in [
                        ("0.000", "CAN 1", "123", "12 34"),
                        ("0.010", "CAN 2", "1ABCDE", "A5 A5 A5 A5"),
                        ("0.025", "CAN 2", "000", ""),
                    ] {
                        ui.label(time);
                        ui.label(channel);
                        ui.monospace(id);
                        ui.monospace(data);
                        ui.end_row();
                    }
                });
                self.trace_visible = ui.is_rect_visible(grid.response.rect);
            }
            Panel::Plot => {
                let size = egui::vec2(ui.available_width().max(1.0), 120.0);
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let points = [0.1, 0.2, 0.65, 0.38, 0.85, 0.45]
                    .into_iter()
                    .enumerate()
                    .map(|(i, value)| {
                        egui::pos2(
                            rect.left() + rect.width() * i as f32 / 5.0,
                            rect.bottom() - rect.height() * value,
                        )
                    })
                    .collect();
                let stroke = egui::Stroke::new(2.0, ui.visuals().selection.stroke.color);
                ui.painter().add(egui::Shape::line(points, stroke));
                self.plot_visible = ui.is_rect_visible(rect);
            }
        }
    }

    fn logical_label(&self, panel: &Panel) -> String {
        match panel {
            Panel::Trace => "Trace",
            Panel::Plot => "Plot",
        }
        .into()
    }
}

struct App {
    layout: Layout<Panel>,
    smoke_complete: Option<Rc<Cell<bool>>>,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.heading("CANexus Studio docking proof");
        let style = DockStyle::from_ui(ui);
        let mut panels = Panels::default();
        let actions = DockArea::new(egui::Id::unique("proof-workspace"))
            .show_content(ui, &self.layout, &style, &mut panels)
            .actions;
        self.layout
            .apply_all(actions, |_| Default::default())
            .expect("dock layout actions should apply");

        if let Some(complete) = &self.smoke_complete {
            if complete.get() {
                // Close on the next frame, after the fixture was submitted for rendering.
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                complete.set(panels.trace_visible && panels.plot_visible);
                ui.ctx().request_repaint();
            }
        }
    }
}

fn fixture_layout() -> Layout<Panel> {
    let tabs = |panel| Node::Tabs {
        panels: vec![panel],
        active: 0,
    };
    Layout {
        root: Some(Node::Split {
            axis: SplitAxis::Horizontal,
            size: SplitSize::Ratio(0.65),
            first: Box::new(tabs(Panel::Trace)),
            second: Box::new(tabs(Panel::Plot)),
        }),
        floating: Vec::new(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let smoke = std::env::args().any(|arg| arg == "--smoke");
    let complete = Rc::new(Cell::new(false));
    let smoke_complete = smoke.then(|| Rc::clone(&complete));
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1000.0, 680.0]),
        ..Default::default()
    };
    native_renderer::configure_renderer(&mut options);
    eframe::run_native(
        "CANexus Studio | Desktop docking proof",
        options,
        Box::new(move |_| {
            Ok(Box::new(App {
                layout: fixture_layout(),
                smoke_complete,
            }))
        }),
    )?;
    if smoke {
        if !complete.get() {
            return Err("The Trace and Plot bodies were not both visible".into());
        }
        println!("Rendered visible Trace and Plot dock bodies");
    }
    Ok(())
}
