//! "+ Signal" picker of project plots and value displays: search DBC
//! signals or the variables of an ECU's firmware and add them to exactly
//! the display whose button was pressed.

use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
};
use eframe::egui;

use crate::{
    plot::SignalBinding,
    project_pages::{self, VariableSearch, MAX_VARIABLE_RESULTS},
    project_ui::ProjectUi,
    signals::{dbc_candidates, SignalWorkspace},
    Panel,
};

/// Where the picker searches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
    Dbc,
    Ecu,
}

/// One result row, independent of its source.
struct Choice {
    name: String,
    detail: String,
    binding: Result<SignalBinding, String>,
}

/// Open picker for one plot or value display.
pub(crate) struct SignalPicker {
    panel: Panel,
    query: String,
    source: Source,
    variables: VariableSearch,
    notice: Option<(StatusKind, String)>,
    focus: bool,
}

impl SignalPicker {
    /// A picker for `panel`; it searches ECU variables first when the
    /// project has firmware but no DBC signals.
    pub(crate) fn new(panel: Panel, workspace: &SignalWorkspace, project: &ProjectUi) -> Self {
        let ecus = project_pages::searchable_ecus(project);
        let mut variables = VariableSearch::default();
        variables.set_ecu(ecus.first().map(|ecu| ecu.id.clone()));
        let has_dbc = !workspace.dbc_library().slots().is_empty();
        Self {
            panel,
            query: String::new(),
            source: if !has_dbc && !ecus.is_empty() {
                Source::Ecu
            } else {
                Source::Dbc
            },
            variables,
            notice: None,
            focus: true,
        }
    }

    /// Draws the picker window; returns false once it is closed or its
    /// display no longer exists.
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        workspace: &mut SignalWorkspace,
        project: &ProjectUi,
    ) -> bool {
        let Some((title, bound)) = workspace.graphics_bindings(self.panel) else {
            return false;
        };
        if self.source == Source::Ecu {
            self.variables.update(project, ctx, &self.query);
        }
        let mut open = true;
        let mut close = false;
        let mut add = None;
        let before = (self.source, self.query.clone());
        egui::Window::new(format!("Add signal to {title}"))
            .id(egui::Id::unique(("signal-picker", self.panel)))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_size([520.0, 480.0])
            .min_height(320.0)
            .show(ctx, |ui| {
                design_system::native_scope(ui, |ui| {
                    self.controls(ui, project);
                    if let Some((kind, text)) = &self.notice {
                        ds::status(ui, *kind, text);
                    }
                    ui.separator();
                    let (choices, total, busy) = self.choices(workspace, project);
                    add = results(ui, &choices, &bound, total, busy, &self.query);
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ds::button(ui, ButtonKind::Secondary, "Close", true).clicked() {
                            close = true;
                        }
                        ui.weak("Added signals are measured while the measurement runs.");
                    });
                    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                        close = true;
                    }
                });
            });
        if before != (self.source, self.query.clone()) {
            self.notice = None;
        }
        if let Some((name, binding)) = add {
            self.notice = Some(
                match workspace.add_project_bindings(self.panel, std::slice::from_ref(&binding)) {
                    Ok(()) => (StatusKind::Success, format!("Added {name}")),
                    Err(error) => (StatusKind::Error, format!("{name} not added: {error}")),
                },
            );
        }
        open && !close
    }

    fn controls(&mut self, ui: &mut egui::Ui, project: &ProjectUi) {
        let ecus = project_pages::searchable_ecus(project);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if ds::toggle_button(ui, self.source == Source::Dbc, "DBC signals", true).clicked() {
                self.source = Source::Dbc;
                self.focus = true;
            }
            let enabled = !ecus.is_empty();
            if ds::toggle_button(ui, self.source == Source::Ecu, "ECU variables", enabled)
                .on_disabled_hover_text("Add an ECU with an ELF file in Measurement setup › ECUs")
                .clicked()
            {
                self.source = Source::Ecu;
                self.focus = true;
            }
        });
        if self.source == Source::Ecu && ecus.len() > 1 {
            let current = ecus
                .iter()
                .find(|ecu| Some(ecu.id.as_str()) == self.variables.ecu())
                .map(|ecu| ecu.label.clone())
                .unwrap_or_default();
            let mut chosen = self.variables.ecu().map(str::to_owned);
            egui::ComboBox::from_label("ECU")
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for ecu in &ecus {
                        ui.selectable_value(&mut chosen, Some(ecu.id.clone()), &ecu.label);
                    }
                });
            self.variables.set_ecu(chosen);
        }
        let hint = match self.source {
            Source::Dbc => "Signal, message, ID or unit",
            Source::Ecu => "Variable name or path, e.g. speed or engine.rpm",
        };
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .hint_text(hint)
                .desired_width(f32::INFINITY),
        );
        if std::mem::take(&mut self.focus) {
            response.request_focus();
        }
    }

    fn choices(
        &self,
        workspace: &SignalWorkspace,
        project: &ProjectUi,
    ) -> (Vec<Choice>, usize, bool) {
        match self.source {
            Source::Dbc => {
                let (found, total) = dbc_candidates(
                    workspace.dbc_library().slots(),
                    &self.query,
                    MAX_VARIABLE_RESULTS,
                );
                let choices = found
                    .into_iter()
                    .map(|candidate| Choice {
                        detail: [candidate.message, candidate.unit, candidate.source]
                            .into_iter()
                            .filter(|part| !part.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · "),
                        name: candidate.signal,
                        binding: Ok(candidate.binding),
                    })
                    .collect();
                (choices, total, false)
            }
            Source::Ecu => {
                let choices = self
                    .variables
                    .results(project)
                    .into_iter()
                    .map(|variable| Choice {
                        name: variable.path,
                        detail: variable.ty,
                        binding: variable.binding,
                    })
                    .collect();
                let message = self.variables.message.clone();
                let busy = self.variables.busy();
                if let Some(message) = message {
                    return (
                        vec![Choice {
                            name: message,
                            detail: String::new(),
                            binding: Err(String::new()),
                        }],
                        0,
                        busy,
                    );
                }
                (choices, self.variables.total(), busy)
            }
        }
    }
}

/// Result list; returns the row the user chose to add.
fn results(
    ui: &mut egui::Ui,
    choices: &[Choice],
    bound: &[SignalBinding],
    total: usize,
    busy: bool,
    query: &str,
) -> Option<(String, SignalBinding)> {
    if busy {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Searching the firmware…");
        });
    }
    if query.trim().is_empty() {
        ds::empty_state(ui, "Type to search.");
        return None;
    }
    if choices.is_empty() && !busy {
        ds::empty_state(ui, "No matches.");
        return None;
    }
    if total > choices.len() {
        ui.weak(format!(
            "Showing {} of {total} matches. Refine the search for more.",
            choices.len()
        ));
    }
    let mut chosen = None;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .max_height(ui.available_height() - 40.0)
        .show(ui, |ui| {
            for (index, choice) in choices.iter().enumerate() {
                ui.push_id(index, |ui| {
                    ui.horizontal(|ui| {
                        match &choice.binding {
                            Ok(binding) if bound.contains(binding) => {
                                ds::button(ui, ButtonKind::Quiet, "Added", false);
                            }
                            Ok(binding) => {
                                if ds::button(ui, ButtonKind::Secondary, "Add", true)
                                    .on_hover_text("Add to this display")
                                    .clicked()
                                {
                                    chosen = Some((choice.name.clone(), binding.clone()));
                                }
                            }
                            Err(reason) if !reason.is_empty() => {
                                ds::button(ui, ButtonKind::Quiet, "Add", false)
                                    .on_disabled_hover_text(reason);
                            }
                            Err(_) => {}
                        }
                        ui.vertical(|ui| {
                            ui.label(&choice.name);
                            if !choice.detail.is_empty() {
                                ui.small(&choice.detail);
                            }
                        });
                    });
                });
            }
        });
    chosen
}
