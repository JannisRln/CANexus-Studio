//! Table, menus and dialogs of the measurement lists.

use std::{rc::Rc, sync::Arc};

use canexus_core::xcp::metadata::SymbolKey;
use canexus_project::{
    measurement_lists::{MeasurementList, MAX_LIST_NAME_BYTES},
    xcp_ecu::DaqSettings,
};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use super::{of_ecu, request, total, Bus, Load, Request, STATE};
use crate::{
    parameter_set_menu::{confirm, entered, safe_button},
    project_pages::xcp::signal_list::{cell, count, By, Measured},
    toolbar_icons::{icon_button, ToolbarIcon},
};

/// Which signals the view "Measured" lists.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(in super::super) enum Choice {
    /// Everything that is measured or shown.
    #[default]
    All,
    /// What plots and value displays show.
    Shown,
    /// One measurement list.
    List(String),
}

#[derive(Clone, Debug)]
pub(super) enum Dialog {
    Name {
        purpose: Purpose,
        name: String,
        focused: bool,
    },
    Delete(String),
    /// The measurement would need most of the bus.
    High {
        name: String,
        load: Load,
        request: Request,
    },
}

#[derive(Clone, Debug)]
pub(super) enum Purpose {
    New {
        ecu: String,
        variables: Vec<SymbolKey>,
    },
    Rename(String),
    Duplicate(String),
}

fn open(dialog: Dialog) {
    STATE.with_borrow_mut(|state| {
        state.problem = None;
        state.dialog = Some(dialog);
    });
}

fn ask_name(purpose: Purpose, name: &str) {
    open(Dialog::Name {
        purpose,
        name: name.to_owned(),
        focused: false,
    });
}

/// Asks for the name of a new list with these variables.
pub(in super::super) fn new_list(ecu: &str, variables: Vec<SymbolKey>) {
    ask_name(
        Purpose::New {
            ecu: ecu.to_owned(),
            variables,
        },
        "",
    );
}

/// Lists to add something to. `has` marks those that have it already.
/// Returns the chosen list; `None` inside stands for a new one.
pub(in super::super) fn choose(
    ui: &mut egui::Ui,
    ecu: &str,
    has: impl Fn(&MeasurementList) -> bool,
) -> Option<Option<String>> {
    let mut chosen = None;
    for list in of_ecu(ecu) {
        let known = has(&list);
        let button = ui
            .add_enabled(!known, egui::Button::new(format!("{} · list", list.name)))
            .on_hover_text("Measure it with this list, shown or not")
            .on_disabled_hover_text("The list has it already");
        if button.clicked() {
            chosen = Some(Some(list.id.clone()));
        }
    }
    if ui
        .add(icon_button(ToolbarIcon::Add, "New measurement list…"))
        .clicked()
    {
        chosen = Some(None);
    }
    if chosen.is_some() {
        ui.close();
    }
    chosen
}

/// Menu entry of one signal to put it into a list.
pub(crate) fn add_menu(ui: &mut egui::Ui, ecu: &str, variable: &SymbolKey) {
    ui.menu_button("Add to measurement list", |ui| {
        match choose(ui, ecu, |list| {
            list.signals.values().any(|known| known == variable)
        }) {
            Some(Some(id)) => request(Request::Add {
                id,
                variables: vec![variable.clone()],
            }),
            Some(None) => new_list(ecu, vec![variable.clone()]),
            None => {}
        }
    });
}

/// Switches something on, after a question if the bus gets full.
fn switch(
    ecu: &str,
    daq: &DaqSettings,
    bus: Option<Bus>,
    name: &str,
    variables: &[SymbolKey],
    change: Request,
) {
    let load = total(ecu, daq, bus, variables);
    if load.high() {
        open(Dialog::High {
            name: name.to_owned(),
            load,
            request: change,
        });
    } else {
        request(change);
    }
}

/// Columns next to the name.
const COUNT_WIDTH: f32 = 52.0;
const LOAD_WIDTH: f32 = 46.0;

/// One line of the table.
struct Line<'a> {
    name: &'a str,
    on: bool,
    chosen: bool,
    load: Load,
    hover: String,
}

/// What was done with a line.
#[derive(Default)]
struct Done {
    switched: Option<bool>,
    chosen: bool,
}

fn line(ui: &mut egui::Ui, line: &Line<'_>, menu: impl FnOnce(&mut egui::Ui)) -> Done {
    let mut done = Done::default();
    ui.horizontal(|ui| {
        let height = ui.spacing().interact_size.y;
        let gap = ui.spacing().item_spacing.x;
        let mut on = line.on;
        let tick = ui
            .add(egui::Checkbox::without_text(&mut on))
            .accessible_name(format!("Measure {}", line.name))
            .on_hover_text(if line.on {
                "Measured on this computer · click to switch off"
            } else {
                "Not measured on this computer · click to switch on"
            });
        if tick.changed() {
            done.switched = Some(on);
        }
        let names =
            (ui.available_width() - COUNT_WIDTH - LOAD_WIDTH - height - 3.0 * gap).max(60.0);
        cell(ui, names, height, |ui| {
            let name = egui::Button::selectable(line.chosen, line.name).truncate();
            done.chosen = ui.add(name).on_hover_text(&line.hover).clicked();
        });
        cell(ui, COUNT_WIDTH, height, |ui| {
            let signals = ui.weak(line.load.signals.to_string());
            if line.load.missing > 0 {
                let text = format!("{} not in this firmware", line.load.missing);
                signals.on_hover_text(&text);
                ui.colored_label(StatusKind::Warning.foreground(ui.visuals()), "!")
                    .on_hover_text(text);
            }
        });
        cell(ui, LOAD_WIDTH, height, |ui| {
            ui.weak(line.load.percent_text())
                .on_hover_text("Estimated share of the CAN bus if only this list is measured");
        });
        let button = ds::form_menu(ui, egui::RichText::new("…").small(), menu).response;
        button.accessible_name(format!("Actions for {}", line.name));
    });
    done
}

/// The lists of an ECU with their switches. Returns which signals to list.
pub(in super::super) fn table(
    ui: &mut egui::Ui,
    ecu: &str,
    daq: &DaqSettings,
    bus: Option<Bus>,
    signals: &[Rc<Measured>],
) -> Choice {
    let id = egui::Id::unique(("measurement-list-choice", ecu));
    let mut choice: Choice = ui.data(|data| data.get_temp(id)).unwrap_or_default();
    let lists = of_ecu(ecu);
    if matches!(&choice, Choice::List(id) if !lists.iter().any(|list| list.id == *id)) {
        choice = Choice::All;
    }
    let shown: Vec<SymbolKey> = signals
        .iter()
        .filter(|signal| signal.places.iter().any(|place| place.by == By::Display))
        .map(|signal| signal.key.symbol().clone())
        .collect();
    ui.horizontal(|ui| {
        ds::table_header(ui, "Measurement lists");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(icon_button(ToolbarIcon::Add, "New list"))
                .on_hover_text("Measure chosen variables together, shown or not")
                .clicked()
            {
                new_list(ecu, Vec::new());
            }
        });
    });
    let mut next = None;
    let on = super::shown_is_on(ecu);
    let built_in = Line {
        name: "Shown signals",
        on,
        chosen: choice == Choice::Shown,
        load: super::load(ecu, daq, bus, &shown),
        hover: "Built in: the signals that plots and value displays show. Calibration widgets, operating points and triggers get their values also when it is off."
            .into(),
    };
    let done = line(ui, &built_in, |ui| {
        let mut default = STATE.with_borrow(|state| super::shown_default(state, ecu));
        if ds::checkbox(ui, &mut default, "On by default for everyone").changed() {
            request(Request::DefaultShown {
                ecu: ecu.to_owned(),
                on: default,
            });
        }
        if ds::button(ui, ButtonKind::Quiet, "Save as list…", !shown.is_empty()).clicked() {
            new_list(ecu, shown.clone());
            ui.close();
        }
    });
    if done.chosen {
        next = Some(Choice::Shown);
    }
    match done.switched {
        Some(true) => {
            let change = Request::SwitchShown {
                ecu: ecu.to_owned(),
                on: true,
            };
            switch(ecu, daq, bus, built_in.name, &shown, change);
        }
        Some(false) => request(Request::SwitchShown {
            ecu: ecu.to_owned(),
            on: false,
        }),
        None => {}
    }
    for list in &lists {
        let on = super::is_on(list);
        let content = Line {
            name: &list.name,
            on,
            chosen: choice == Choice::List(list.id.clone()),
            load: super::load(ecu, daq, bus, list.signals.values()),
            hover: format!("canexus/measurements/{}.toml", list.id),
        };
        let done = ui
            .push_id(&list.id, |ui| {
                line(ui, &content, |ui| list_menu(ui, list, &shown))
            })
            .inner;
        if done.chosen {
            next = Some(Choice::List(list.id.clone()));
        }
        if let Some(on) = done.switched {
            let change = Request::Switch {
                id: list.id.clone(),
                on,
            };
            if on {
                let variables: Vec<_> = list.signals.values().cloned().collect();
                switch(ecu, daq, bus, &list.name, &variables, change);
            } else {
                request(change);
            }
        }
    }
    if let Some(next) = next {
        // A second click returns to everything.
        choice = if next == choice { Choice::All } else { next };
    }
    ui.data_mut(|data| data.insert_temp(id, choice.clone()));
    if let Some(problem) = super::problem() {
        ds::status(ui, StatusKind::Warning, &problem);
    }
    choice
}

fn list_menu(ui: &mut egui::Ui, list: &Arc<MeasurementList>, shown: &[SymbolKey]) {
    let mut default = list.active;
    if ds::checkbox(ui, &mut default, "On by default for everyone").changed() {
        request(Request::Default {
            id: list.id.clone(),
            on: default,
        });
    }
    let new: Vec<_> = shown
        .iter()
        .filter(|variable| !list.signals.values().any(|known| known == *variable))
        .cloned()
        .collect();
    let entry = |ui: &mut egui::Ui, label: &str, enabled: bool| {
        let clicked = ds::button(ui, ButtonKind::Quiet, label, enabled).clicked();
        if clicked {
            ui.close();
        }
        clicked
    };
    if entry(ui, "Add all shown signals", !new.is_empty()) {
        request(Request::Add {
            id: list.id.clone(),
            variables: new,
        });
    }
    if entry(ui, "Rename…", true) {
        ask_name(Purpose::Rename(list.id.clone()), &list.name);
    }
    if entry(ui, "Duplicate…", true) {
        ask_name(
            Purpose::Duplicate(list.id.clone()),
            &format!("{} copy", list.name),
        );
    }
    if entry(ui, "Delete…", true) {
        open(Dialog::Delete(list.id.clone()));
    }
}

/// Draws the open dialog.
pub(crate) fn dialogs(ctx: &egui::Context) {
    let Some(dialog) = STATE.with_borrow_mut(|state| state.dialog.take()) else {
        return;
    };
    let id = egui::Id::unique("measurement-list-dialog");
    let next = match dialog {
        Dialog::Name {
            purpose,
            name,
            focused,
        } => name_dialog(ctx, id, purpose, name, focused),
        Dialog::Delete(list) => delete_dialog(ctx, id, list),
        Dialog::High {
            name,
            load,
            request,
        } => high_dialog(ctx, id, name, load, request),
    };
    if next.is_some() {
        STATE.with_borrow_mut(|state| state.dialog = next);
    }
}

fn name_dialog(
    ctx: &egui::Context,
    id: egui::Id,
    purpose: Purpose,
    mut name: String,
    mut focused: bool,
) -> Option<Dialog> {
    let (title, action) = match &purpose {
        Purpose::New { .. } => ("New measurement list", "Create"),
        Purpose::Rename(_) => ("Rename measurement list", "Rename"),
        Purpose::Duplicate(_) => ("Duplicate measurement list", "Duplicate"),
    };
    let mut open = true;
    let modal = ds::dialog(ctx, id, title, |ui| {
        ui.set_max_width(420.0);
        let edit = egui::TextEdit::singleline(&mut name)
            .char_limit(MAX_LIST_NAME_BYTES / 2)
            .hint_text("Boost pressure");
        let field = ds::text_field(ui, "Name", edit, false);
        if !focused {
            field.request_focus();
            focused = true;
        }
        match &purpose {
            Purpose::New { variables, .. } if variables.is_empty() => {
                ui.weak("Add variables under Browse with Add to, or from a plot or value display.");
            }
            Purpose::New { variables, .. } => {
                ui.weak(format!(
                    "The list starts with {} and is switched on.",
                    count(variables.len(), "signal")
                ));
            }
            _ => {}
        }
        ui.weak("Save Project writes it to the project folder, for everyone.");
        let ready = !name.trim().is_empty();
        let entered = entered(ui, &field);
        ui.horizontal(|ui| {
            if safe_button(ui, "Cancel") {
                open = false;
            }
            let clicked = ds::button(ui, ButtonKind::Primary, action, ready).clicked();
            if ready && (clicked || entered) {
                let name = name.trim().to_owned();
                request(match purpose.clone() {
                    Purpose::New { ecu, variables } => Request::Create {
                        ecu,
                        name,
                        variables,
                    },
                    Purpose::Rename(id) => Request::Rename { id, name },
                    Purpose::Duplicate(id) => Request::Duplicate { id, name },
                });
                open = false;
            }
        });
    });
    (open && !modal.should_close()).then_some(Dialog::Name {
        purpose,
        name,
        focused,
    })
}

fn delete_dialog(ctx: &egui::Context, id: egui::Id, list: String) -> Option<Dialog> {
    let known = STATE.with_borrow(|state| super::known(state, &list))?;
    let title = format!("Delete “{}”?", known.name);
    let text = format!(
        "The list ({}) is removed from the project, for everyone. Signals that a plot or value display shows stay there.",
        count(known.signals.len(), "signal")
    );
    match confirm(ctx, id, &title, &text, "Delete list", true, true) {
        None => return Some(Dialog::Delete(list)),
        Some(true) => request(Request::Delete { id: list }),
        Some(false) => {}
    }
    None
}

fn high_dialog(
    ctx: &egui::Context,
    id: egui::Id,
    name: String,
    load: Load,
    change: Request,
) -> Option<Dialog> {
    let mut answer = None;
    let title = format!("Switch “{name}” on?");
    let modal = ds::dialog(ctx, id, &title, |ui| {
        ui.set_max_width(420.0);
        ui.label(format!(
            "XCP would then need about {} of the CAN bus ({}). Frames of other ECUs can be late, and measured values can get lost.",
            load.percent_text(),
            count(load.signals, "signal"),
        ));
        ui.weak("Slower rates or fewer lists reduce it.");
        ui.horizontal(|ui| {
            if safe_button(ui, "Cancel") {
                answer = Some(false);
            }
            if ds::button(ui, ButtonKind::Primary, "Switch on", true).clicked() {
                answer = Some(true);
            }
        });
    });
    match answer.or_else(|| modal.should_close().then_some(false)) {
        None => Some(Dialog::High {
            name,
            load,
            request: change,
        }),
        Some(true) => {
            request(change);
            None
        }
        Some(false) => None,
    }
}
