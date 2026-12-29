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
    signals::{dbc_candidates, PickerTarget, SignalWorkspace},
};

/// Where the picker searches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
    Dbc,
    Ecu,
    Computed,
    Canopen,
}

/// One result row, independent of its source.
struct Choice {
    name: String,
    detail: String,
    binding: Result<SignalBinding, String>,
}

/// Open picker for one plot, value display or formula.
pub(crate) struct SignalPicker {
    target: PickerTarget,
    query: String,
    source: Source,
    variables: VariableSearch,
    notice: Option<(StatusKind, String)>,
    focus: bool,
    /// Only ECU variables make sense in a Calibration Table.
    ecu_only: bool,
    /// Row that Enter adds; the arrow keys move it.
    row: usize,
}

impl SignalPicker {
    /// A picker for `target`; it searches ECU variables first when the
    /// project has firmware but no DBC signals.
    pub(crate) fn new(
        target: PickerTarget,
        workspace: &SignalWorkspace,
        project: &ProjectUi,
    ) -> Self {
        let ecus = project_pages::searchable_ecus(project);
        let mut variables = VariableSearch::default();
        variables.set_ecu(ecus.first().map(|ecu| ecu.id.clone()));
        let has_dbc = !workspace.dbc_library().slots().is_empty();
        let ecu_only =
            matches!(target, PickerTarget::Panel(panel) if workspace.is_calibration(panel));
        Self {
            target,
            query: String::new(),
            source: if ecu_only || (!has_dbc && !ecus.is_empty()) {
                Source::Ecu
            } else {
                Source::Dbc
            },
            variables,
            notice: None,
            focus: true,
            ecu_only,
            row: 0,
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
        let Some((title, bound)) = workspace.picker_target(self.target) else {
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
            .id(egui::Id::unique("signal-picker"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_size([520.0, 480.0])
            .min_height(320.0)
            .show(ctx, |ui| {
                design_system::native_scope(ui, |ui| {
                    let field = ui.scope_id().with("search");
                    // Before the text field moves its cursor with them.
                    let keys = ListKeys::take(ui, field);
                    self.controls(ui, workspace, project, field);
                    if let Some((kind, text)) = &self.notice {
                        ds::status(ui, *kind, text);
                    }
                    ui.separator();
                    let (choices, total, busy) = self.choices(workspace, project);
                    self.row = keys.step(self.row, choices.len());
                    add = results(ui, &choices, &bound, total, busy, &self.query, self.row, keys);
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ds::button(ui, ButtonKind::Secondary, "Close", true).clicked() {
                            close = true;
                        }
                        ui.weak(match self.target {
                            PickerTarget::Panel(_) => "↑ ↓ choose, Enter adds. Added signals are measured while the measurement runs.",
                            PickerTarget::Formula | PickerTarget::Trigger => "↑ ↓ choose, Enter adds.",
                        });
                    });
                    let escape = (egui::Modifiers::NONE, egui::Key::Escape);
                    if ui.input_mut(|input| input.consume_key(escape.0, escape.1)) {
                        close = true;
                    }
                });
            });
        if before != (self.source, self.query.clone()) {
            self.notice = None;
            self.row = 0;
        }
        if let Some((name, binding)) = add {
            let result = binding.and_then(|binding| workspace.picker_add(self.target, binding));
            // The next thing to do in a formula is to write an operator, and a
            // condition has one signal.
            let one = matches!(self.target, PickerTarget::Formula | PickerTarget::Trigger);
            close |= result.is_ok() && one;
            self.notice = Some(match result {
                Ok(()) => (StatusKind::Success, format!("Added {name}")),
                Err(error) => (StatusKind::Error, format!("{name} not added: {error}")),
            });
        }
        open && !close
    }

    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        workspace: &SignalWorkspace,
        project: &ProjectUi,
        field: egui::Id,
    ) {
        let ecus = project_pages::searchable_ecus(project);
        if self.ecu_only && ecus.is_empty() {
            ds::note(
                ui,
                "Add an ECU with an ELF file in Measurement setup › ECUs",
            );
        }
        let sources = |ui: &mut egui::Ui| {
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
            let enabled = !workspace.computed_candidates("").is_empty();
            let selected = self.source == Source::Computed;
            if ds::toggle_button(ui, selected, "Computed signals", enabled)
                .on_disabled_hover_text("Create one in the Signal Explorer")
                .clicked()
            {
                self.source = Source::Computed;
                self.focus = true;
            }
            let enabled = !workspace.canopen_candidates("").is_empty();
            let selected = self.source == Source::Canopen;
            if ds::toggle_button(ui, selected, "CANopen", enabled)
                .on_disabled_hover_text("Assign a device description in Measurement setup")
                .clicked()
            {
                self.source = Source::Canopen;
                self.focus = true;
            }
        };
        if !self.ecu_only {
            ui.horizontal_wrapped(sources);
        }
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
            Source::Computed => "Name, unit or formula",
            Source::Canopen => "Object, node, PDO or unit",
        };
        let response = ui.add(
            ds::line_edit(&mut self.query)
                .id(field)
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
            Source::Computed => {
                // A signal cannot be calculated from itself.
                let own = match self.target {
                    PickerTarget::Formula => workspace.edited_formula(),
                    PickerTarget::Panel(_) | PickerTarget::Trigger => None,
                };
                let choices: Vec<_> = workspace
                    .computed_candidates(&self.query)
                    .into_iter()
                    .filter(|entry| Some(entry.definition.id.as_str()) != own)
                    .map(|entry| Choice {
                        name: entry.definition.name.clone(),
                        detail: match entry.definition.unit.as_str() {
                            "" => entry.origin(),
                            unit => format!("{} · {unit}", entry.origin()),
                        },
                        binding: Ok(entry.binding()),
                    })
                    .collect();
                let total = choices.len();
                (choices, total, false)
            }
            Source::Canopen => {
                let found = workspace.canopen_candidates(&self.query);
                let total = found.len();
                let choices = found
                    .into_iter()
                    .take(MAX_VARIABLE_RESULTS)
                    .map(|meta| Choice {
                        name: meta.key.name().to_owned(),
                        detail: match meta.unit.as_str() {
                            "" => meta.message_name.clone(),
                            unit => format!("{} · {unit}", meta.message_name),
                        },
                        binding: match meta.key.as_canopen() {
                            Some(key) => Ok(SignalBinding::Canopen(key.signal().clone())),
                            None => Err("Not a CANopen signal".to_owned()),
                        },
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

/// Keys that work on the list while the search field has the focus.
#[derive(Clone, Copy, Default)]
struct ListKeys {
    by: isize,
    enter: bool,
}

impl ListKeys {
    fn take(ui: &mut egui::Ui, field: egui::Id) -> Self {
        use egui::{Key, Modifiers};
        if !ui.memory(|memory| memory.has_focus(field)) {
            return Self::default();
        }
        ui.input_mut(|input| {
            let mut by = 0;
            for (key, step) in [
                (Key::ArrowDown, 1),
                (Key::ArrowUp, -1),
                (Key::PageDown, 10),
                (Key::PageUp, -10),
            ] {
                by += step * input.count_and_consume_key(Modifiers::NONE, key) as isize;
            }
            Self {
                by,
                enter: input.consume_key(Modifiers::NONE, Key::Enter),
            }
        })
    }

    /// The row after the keys, inside a list of `len` rows.
    fn step(self, row: usize, len: usize) -> usize {
        row.saturating_add_signed(self.by)
            .min(len.saturating_sub(1))
    }
}

/// Result list; returns the row the user chose to add.
#[allow(clippy::too_many_arguments)]
fn results(
    ui: &mut egui::Ui,
    choices: &[Choice],
    bound: &[SignalBinding],
    total: usize,
    busy: bool,
    query: &str,
    row: usize,
    keys: ListKeys,
) -> Option<(String, Result<SignalBinding, String>)> {
    if busy {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Searching the firmware…");
        });
    }
    if query.trim().is_empty() && choices.is_empty() {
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
    let height_id = ui.scope_id().with("picker-row-height");
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .max_height(ui.available_height() - 40.0)
        .show(ui, |ui| {
            for (index, choice) in choices.iter().enumerate() {
                let current = index == row;
                let line = ui.push_id(index, |ui| {
                    if current {
                        let fill = ui.visuals().widgets.hovered.weak_bg_fill;
                        let height = ui.data(|data| data.get_temp(height_id)).unwrap_or(0.0);
                        let size = egui::vec2(ui.available_width(), height);
                        let rect = egui::Rect::from_min_size(ui.cursor().min, size);
                        ui.painter().rect_filled(rect, 3.0, fill);
                    }
                    ui.horizontal(|ui| {
                        match &choice.binding {
                            Ok(binding) if bound.contains(binding) => {
                                ds::button(ui, ButtonKind::Quiet, "Added", false);
                            }
                            Ok(binding) => {
                                let button = ds::button(ui, ButtonKind::Secondary, "Add", true)
                                    .on_hover_text("Add this signal");
                                if button.clicked() || (current && keys.enter) {
                                    chosen = Some((choice.name.clone(), Ok(binding.clone())));
                                }
                            }
                            Err(reason) if !reason.is_empty() => {
                                ds::button(ui, ButtonKind::Quiet, "Add", false)
                                    .on_disabled_hover_text(reason);
                                if current && keys.enter {
                                    chosen = Some((choice.name.clone(), Err(reason.clone())));
                                }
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
                if current {
                    let rect = line.response.rect;
                    ui.data_mut(|data| data.insert_temp(height_id, rect.height()));
                    if keys.by != 0 {
                        ui.scroll_to_rect(rect, None);
                    }
                }
            }
        });
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrow_keys_stay_inside_the_list() {
        let keys = |by| ListKeys { by, enter: false };
        assert_eq!(keys(1).step(0, 3), 1);
        assert_eq!(keys(10).step(1, 3), 2);
        assert_eq!(keys(-1).step(0, 3), 0);
        assert_eq!(keys(0).step(5, 3), 2, "a shorter list");
        assert_eq!(keys(1).step(0, 0), 0);
    }
}
