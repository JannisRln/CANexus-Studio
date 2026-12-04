//! Standalone eframe native-viewport lifecycle probe for DEV-024/DEV-022.
//!
//! This deliberately keeps the panel model outside the viewport callback so closing or
//! recreating a viewport cannot own or discard the panel's data.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use eframe::egui;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PanelModel {
    observations: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ViewportLifecycle {
    floating: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleAction {
    Float,
    Redock,
    ViewportClosed,
}

impl ViewportLifecycle {
    fn apply(&mut self, action: LifecycleAction) {
        self.floating = match action {
            LifecycleAction::Float => true,
            LifecycleAction::Redock | LifecycleAction::ViewportClosed => false,
        };
    }
}

struct App {
    lifecycle: ViewportLifecycle,
    panel: Arc<Mutex<PanelModel>>,
    close_requested: Arc<AtomicBool>,
    embedded: Arc<AtomicBool>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            lifecycle: ViewportLifecycle::default(),
            panel: Arc::new(Mutex::new(PanelModel::default())),
            close_requested: Arc::new(AtomicBool::new(false)),
            embedded: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl App {
    fn panel_contents(
        ui: &mut egui::Ui,
        panel: &Arc<Mutex<PanelModel>>,
        show_redock: bool,
    ) -> bool {
        let mut model = panel.lock().expect("panel model mutex poisoned");
        ui.heading("Trace panel state");
        ui.label("This model is shared across inline and viewport presentation.");
        ui.monospace(format!("Observation count: {}", model.observations));
        if ui.button("Add observation").clicked() {
            model.observations += 1;
        }
        show_redock && ui.button("Redock panel").clicked()
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ui.heading("CANexus native viewport proof");
        ui.label("Standalone probe; not production docking or saved-layout behavior.");

        let close_requested = self.close_requested.swap(false, Ordering::AcqRel);
        if self.lifecycle.floating && close_requested {
            self.lifecycle.apply(LifecycleAction::ViewportClosed);
            self.embedded.store(false, Ordering::Release);
        }

        if self.lifecycle.floating {
            ui.label("The panel model is currently presented in a viewport.");
            let embedded = self.embedded.load(Ordering::Acquire);
            ui.label(if embedded {
                "Backend reports an embedded viewport; native floating is unavailable here."
            } else {
                "Backend reports a deferred viewport; verify the OS window manually."
            });
            if ui.button("Redock panel here").clicked() {
                self.lifecycle.apply(LifecycleAction::Redock);
                self.embedded.store(false, Ordering::Release);
                ctx.request_repaint();
                return;
            }

            let panel = Arc::clone(&self.panel);
            let close_requested = Arc::clone(&self.close_requested);
            let embedded = Arc::clone(&self.embedded);
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("canexus-trace-proof"),
                egui::ViewportBuilder::default()
                    .with_title("CANexus Trace panel proof")
                    .with_inner_size([420.0, 260.0]),
                move |viewport_ui, class| {
                    let is_embedded = class == egui::ViewportClass::EmbeddedWindow;
                    if embedded.swap(is_embedded, Ordering::AcqRel) != is_embedded {
                        viewport_ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
                    }
                    if viewport_ui.input(|input| input.viewport().close_requested()) {
                        close_requested.store(true, Ordering::Release);
                        viewport_ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
                        return;
                    }
                    viewport_ui.label(match class {
                        egui::ViewportClass::Deferred => {
                            "Viewport class: Deferred (native candidate)"
                        }
                        egui::ViewportClass::EmbeddedWindow => {
                            "Viewport class: EmbeddedWindow (fallback)"
                        }
                        _ => "Viewport class: other",
                    });
                    if App::panel_contents(viewport_ui, &panel, true) {
                        close_requested.store(true, Ordering::Release);
                        viewport_ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
                    }
                },
            );
        } else {
            ui.label("The panel is presented inline in the root window.");
            if ui.button("Float Trace panel").clicked() {
                self.lifecycle.apply(LifecycleAction::Float);
                self.embedded.store(false, Ordering::Release);
                ctx.request_repaint();
            }
            egui::Frame::group(ui.style()).show(ui, |ui| {
                let _ = App::panel_contents(ui, &self.panel, false);
            });
        }
    }
}

fn main() -> eframe::Result {
    let embed_viewports = std::env::args().any(|arg| arg == "--embed-viewports");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CANexus native viewport proof")
            .with_inner_size([720.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "CANexus native viewport proof",
        options,
        Box::new(move |creation_context| {
            if embed_viewports {
                creation_context.egui_ctx.set_embed_viewports(true);
            }
            Ok(Box::<App>::default())
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_and_redock_preserve_panel_model() {
        let mut lifecycle = ViewportLifecycle::default();
        let panel = Arc::new(Mutex::new(PanelModel { observations: 42 }));
        let viewport_panel = Arc::clone(&panel);

        lifecycle.apply(LifecycleAction::Float);
        assert!(lifecycle.floating);
        viewport_panel.lock().unwrap().observations += 1;
        lifecycle.apply(LifecycleAction::Redock);
        assert!(!lifecycle.floating);
        assert_eq!(panel.lock().unwrap().observations, 43);
    }

    #[test]
    fn closing_viewport_falls_back_to_inline_panel() {
        let mut lifecycle = ViewportLifecycle { floating: true };

        lifecycle.apply(LifecycleAction::ViewportClosed);

        assert!(!lifecycle.floating);
    }
}
