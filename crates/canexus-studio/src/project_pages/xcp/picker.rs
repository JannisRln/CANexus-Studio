//! Window to choose the array or pointer a widget shows.

use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
};
use eframe::egui;

use super::{
    symbol_index::Access,
    variable_search::{searchable_ecus, VariableSearch},
    Selection,
};
use crate::project_ui::ProjectUi;

/// The kind of variable to choose and how the window calls it.
#[derive(Debug)]
pub(super) struct What {
    pub(super) access: Access,
    pub(super) title: &'static str,
    pub(super) hint: &'static str,
    /// Accessible name of the search field.
    pub(super) search: &'static str,
    /// Shown without a match.
    pub(super) none: &'static str,
}

/// Search for the variable to show.
#[derive(Debug)]
pub(super) struct Picker {
    what: &'static What,
    query: String,
    search: VariableSearch,
    focus: bool,
}

impl Picker {
    pub(super) fn new(project: &ProjectUi, what: &'static What, ecu: Option<String>) -> Self {
        let ecus = searchable_ecus(project);
        let mut search = VariableSearch::for_whole(what.access);
        search.set_ecu(
            ecu.filter(|id| ecus.iter().any(|known| known.id == *id))
                .or_else(|| Some(ecus.first()?.id.clone())),
        );
        Self {
            what,
            query: String::new(),
            search,
            focus: true,
        }
    }

    /// Whether the window stays open, and the chosen variable.
    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        id: egui::Id,
        project: &ProjectUi,
    ) -> (bool, Option<Selection>) {
        self.search.update(project, ctx, &self.query);
        let mut open = true;
        let mut close = false;
        let mut chosen = None;
        egui::Window::new(self.what.title)
            .id(id)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_size([520.0, 440.0])
            .min_height(280.0)
            .show(ctx, |ui| {
                design_system::native_scope(ui, |ui| {
                    chosen = self.contents(ui, project);
                    ui.separator();
                    close = ds::button(ui, ButtonKind::Secondary, "Close", true).clicked()
                        || ui.input(|input| input.key_pressed(egui::Key::Escape));
                });
            });
        (open && !close, chosen)
    }

    fn contents(&mut self, ui: &mut egui::Ui, project: &ProjectUi) -> Option<Selection> {
        let ecus = searchable_ecus(project);
        if ecus.is_empty() {
            ds::empty_state(
                ui,
                "Add an ECU with an ELF file in Measurement setup › ECUs first.",
            );
            return None;
        }
        if ecus.len() > 1 {
            let mut chosen = self.search.ecu().map(str::to_owned);
            let current = ecus
                .iter()
                .find(|ecu| Some(&ecu.id) == chosen.as_ref())
                .map(|ecu| ecu.label.clone())
                .unwrap_or_default();
            ds::combo(ui, "picker-ecu", "ECU", &current, |ui| {
                for ecu in &ecus {
                    ui.selectable_value(&mut chosen, Some(ecu.id.clone()), &ecu.label);
                }
            });
            self.search.set_ecu(chosen);
        }
        let response = ui.add(
            ds::line_edit(&mut self.query)
                .hint_text(self.what.hint)
                .desired_width(f32::INFINITY),
        );
        response.clone().accessible_name(self.what.search);
        if std::mem::take(&mut self.focus) {
            response.request_focus();
        }
        if let Some(message) = &self.search.message {
            ds::status(ui, StatusKind::Error, message);
        }
        if self.search.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Searching the firmware…");
            });
        }
        let found = self.search.whole();
        if found.is_empty() {
            if !self.search.busy() && self.search.message.is_none() {
                ds::empty_state(ui, self.what.none);
            }
            return None;
        }
        if self.search.total() > found.len() {
            ui.weak(format!(
                "Showing {} of {} matches. Refine the search for more.",
                found.len(),
                self.search.total()
            ));
        }
        let mut chosen = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .max_height((ui.available_height() - 44.0).max(80.0))
            .show(ui, |ui| {
                for (path, ty, selection) in found {
                    ui.horizontal(|ui| {
                        let button =
                            ds::button(ui, ButtonKind::Secondary, "Show", selection.is_ok());
                        button.clone().accessible_name(format!("Show {path}"));
                        match selection {
                            Ok(selection) => {
                                if button.clicked() {
                                    chosen = Some(selection);
                                }
                            }
                            Err(reason) => {
                                button.on_disabled_hover_text(reason);
                            }
                        }
                        ui.vertical(|ui| {
                            ui.label(&path);
                            ui.small(&ty);
                        });
                    });
                }
            });
        chosen
    }
}
