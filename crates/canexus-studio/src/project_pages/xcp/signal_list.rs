//! Measured signals of an ECU, shown and configured in the Symbol Explorer.
//!
//! A signal is measured because a plot or value display shows it
//! (DEV-DEC-056), at the rate stored centrally in the ECU definition
//! (DEV-DEC-059). This module joins both facts for the Symbol Explorer: where
//! each signal is shown and which rate it has. Rate changes are staged in the
//! same ECU draft that the ECU setup edits; Save Project publishes them.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use canexus_core::{measurement::xcp::XcpSignalKey, xcp::metadata::SymbolKey};
use canexus_project::xcp_ecu::{self, DaqSettings, EcuDefinition};
use canexus_studio::design_system::components::{self, StatusKind};
use eframe::egui;
use toml::{Table, Value};

use super::{
    measurement_lists::{self, Choice, Size},
    symbol_index::Page,
};
use crate::{
    project_ui::ProjectUi,
    toolbar_icons::{icon_button, ToolbarIcon},
    Panel,
};

/// A plot or value display showing signals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Place {
    pub(crate) title: String,
    /// Page name when the widget is on a page that is not open now.
    pub(crate) page: Option<String>,
    /// Panel of an open widget; signals can be removed only there.
    pub(crate) panel: Option<Panel>,
    pub(crate) by: By,
}

/// Why a signal is measured.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum By {
    /// A plot or value display shows it: measured while the list "Shown
    /// signals" is on.
    Display,
    /// A calibration widget, an operating point or a trigger does not work
    /// without its value.
    Function,
    /// An active measurement list has it.
    List,
}

impl Place {
    fn label(&self) -> String {
        match &self.page {
            _ if self.by == By::List => format!("list “{}”", self.title),
            Some(page) => format!("{page} › {}", self.title),
            None => self.title.clone(),
        }
    }
}

/// One signal and every widget and active list that has it.
#[derive(Clone, Debug)]
pub(super) struct Measured {
    pub(super) key: XcpSignalKey,
    pub(super) places: Vec<Place>,
    /// Whether one of the places makes the ECU measure it.
    pub(super) active: bool,
}

impl Measured {
    pub(super) fn places_label(&self) -> String {
        self.places
            .iter()
            .filter(|place| !place.title.is_empty())
            .map(Place::label)
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn has(&self, by: By) -> bool {
        self.places.iter().any(|place| place.by == by)
    }

    fn belongs_to(&self, ecu: &str) -> bool {
        self.key.ecu().is_some_and(|key| key.as_str() == ecu)
    }
}

thread_local! {
    /// Signals shown on all pages, published by the host before widgets render.
    static MEASURED: RefCell<Vec<Rc<Measured>>> = const { RefCell::new(Vec::new()) };
    /// Signals to take out of open widgets; drained by the host.
    static REMOVE: RefCell<Vec<(Panel, XcpSignalKey)>> = const { RefCell::new(Vec::new()) };
    /// ECU whose setup the user asked to open; drained by the host.
    static SETUP: RefCell<Option<String>> = const { RefCell::new(None) };
    /// ECU whose connection the user asked to test; drained by the controller.
    static TEST: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Measurement and connection test state per ECU, for this frame.
    static CAPTURING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STATES: RefCell<Vec<EcuState>> = const { RefCell::new(Vec::new()) };
    /// Shown variables that the measurement leaves out.
    static NOT_MEASURED: RefCell<HashMap<XcpSignalKey, NotMeasured>> = RefCell::default();
}

/// Why the measurement leaves a shown variable out.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum NotMeasured {
    /// Outside the RAM of the firmware or the entered address ranges.
    OutsideRanges,
    /// Larger than an XCP packet on Classic CAN.
    TooLarge,
    /// The firmware has no such variable.
    NotInFirmware,
    /// The shown signals are switched off and no active list has it.
    NotListed,
}

impl NotMeasured {
    /// Short state for a table cell.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::OutsideRanges => "Outside readable ranges",
            Self::TooLarge => "Too large for XCP on CAN",
            Self::NotInFirmware => "Not in this firmware",
            Self::NotListed => "Not in an active list",
        }
    }

    /// The user chose it, so it is no problem.
    pub(crate) fn chosen(self) -> bool {
        self == Self::NotListed
    }

    /// The reason, and what helps.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::OutsideRanges => "outside the RAM of the firmware or the address ranges entered in the ECU setup. Enter its range there.",
            Self::TooLarge => "an XCP packet on Classic CAN carries at most 7 bytes of data. Measure a smaller variable, for example a copy as float.",
            Self::NotInFirmware => "the firmware has no variable with this name and type. The Symbol Explorer offers a replacement under Reference check.",
            Self::NotListed => "it is in no active measurement list, and “Shown signals” is off. Switch a list on in the Symbol Explorer under Measured, or add the signal to one.",
        }
    }
}

/// What the measurement controller currently says about one ECU.
#[derive(Clone, Debug)]
pub(super) struct EcuState {
    pub(super) id: String,
    /// Measurement state with its reason, as in the status bar.
    pub(super) measurement: (StatusKind, String),
    /// Last connection test, if any.
    pub(super) test: Option<(StatusKind, String)>,
    pub(super) testing: bool,
}

pub(super) fn set_states(capturing: bool, states: Vec<EcuState>) {
    CAPTURING.set(capturing);
    STATES.set(states);
}

pub(super) fn set_not_measured(signals: HashMap<XcpSignalKey, NotMeasured>) {
    NOT_MEASURED.set(signals);
}

/// Why the measurement leaves this variable out, if it does.
pub(crate) fn not_measured(key: &XcpSignalKey) -> Option<NotMeasured> {
    NOT_MEASURED.with_borrow(|signals| signals.get(key).copied())
}

/// The ECU whose connection test was requested since the last call.
pub(super) fn take_test_request() -> Option<String> {
    TEST.take()
}

fn state(ecu: &str) -> Option<EcuState> {
    STATES.with_borrow(|states| states.iter().find(|state| state.id == ecu).cloned())
}

/// Button that tests the XCP connection of the saved ECU route, with its
/// result. `blocked` says why it is not available now.
pub(super) fn connection_test(ui: &mut egui::Ui, ecu: &str, blocked: Option<&str>) {
    let state = state(ecu);
    let testing = state.as_ref().is_some_and(|state| state.testing);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                blocked.is_none() && !testing,
                icon_button(ToolbarIcon::Connect, "Connection test"),
            )
            .on_hover_text(
                "Sends XCP CONNECT to the ECU, then DISCONNECT. Needs no firmware, signals or DAQ.",
            )
            .clicked()
        {
            TEST.set(Some(ecu.to_owned()));
            ui.ctx().request_repaint();
        }
        if testing {
            ui.spinner();
        }
        if let Some(blocked) = blocked {
            ui.weak(blocked);
        }
    });
    if let Some((kind, text)) = state.and_then(|state| state.test) {
        components::status(ui, kind, &text);
    }
}

/// `measured` says whether the shown signals of an ECU are measured.
fn group(shown: Vec<(Place, Vec<XcpSignalKey>)>, measured: impl Fn(&str) -> bool) -> Vec<Measured> {
    let mut result: Vec<Measured> = Vec::new();
    let mut known: HashMap<XcpSignalKey, usize> = HashMap::new();
    for (place, keys) in shown {
        for key in keys {
            let active =
                place.by != By::Display || key.ecu().is_none_or(|ecu| measured(ecu.as_str()));
            let index = *known.entry(key).or_insert_with_key(|key| {
                result.push(Measured {
                    key: key.clone(),
                    places: Vec::new(),
                    active: false,
                });
                result.len() - 1
            });
            result[index].active |= active;
            let places = &mut result[index].places;
            if !places.contains(&place) {
                places.push(place.clone());
            }
        }
    }
    result.sort_by(|a, b| a.key.name().cmp(b.key.name()));
    result
}

/// The signals of a project, by whether they are measured.
#[derive(Debug, Default)]
pub(crate) struct Signals {
    pub(crate) measured: Vec<XcpSignalKey>,
    /// Shown, but switched off by the user.
    pub(crate) unlisted: Vec<XcpSignalKey>,
}

/// Publishes the signals of every plot, value display and active list for
/// this frame and returns what to measure.
pub(crate) fn set_measured_signals(shown: Vec<(Place, Vec<XcpSignalKey>)>) -> Signals {
    let signals = group(shown, measurement_lists::shown_is_on);
    let (measured, unlisted): (Vec<_>, Vec<_>) = signals.iter().partition(|signal| signal.active);
    let keys = |signals: Vec<&Measured>| signals.iter().map(|s| s.key.clone()).collect();
    let result = Signals {
        measured: keys(measured),
        unlisted: keys(unlisted),
    };
    MEASURED.set(signals.into_iter().map(Rc::new).collect());
    result
}

/// Signals to remove from open widgets since the last call.
pub(crate) fn take_signal_removals() -> Vec<(Panel, XcpSignalKey)> {
    REMOVE.take()
}

/// The ECU whose setup was requested since the last call.
pub(crate) fn take_setup_request() -> Option<String> {
    SETUP.take()
}

/// Signals of `ecu` that are shown or in an active list, sorted by path.
pub(super) fn of_ecu(ecu: &str) -> Vec<Rc<Measured>> {
    MEASURED.with_borrow(|signals| {
        signals
            .iter()
            .filter(|signal| signal.belongs_to(ecu))
            .cloned()
            .collect()
    })
}

/// `1 signal`, `2 signals`.
pub(super) fn count(number: usize, noun: &str) -> String {
    format!("{number} {noun}{}", if number == 1 { "" } else { "s" })
}

/// Takes a signal out of one open widget.
pub(super) fn remove(panel: Panel, key: &XcpSignalKey) {
    REMOVE.with_borrow_mut(|queue| queue.push((panel, key.clone())));
}

/// The ECU definition including unsaved edits.
pub(super) fn staged(project: &ProjectUi, ecu: &str) -> Option<EcuDefinition> {
    find(project.symbol_catalog()?, ecu)
}

/// The ECU definition as saved.
pub(super) fn saved(project: &ProjectUi, ecu: &str) -> Option<EcuDefinition> {
    find(&project.open_project()?.objects, ecu)
}

fn find(catalog: &canexus_project::objects::Catalog, ecu: &str) -> Option<EcuDefinition> {
    xcp_ecu::ecu_definitions(catalog)
        .into_iter()
        .filter_map(Result::ok)
        .find(|definition| definition.id == ecu)
}

/// `table` with the rates of `paths` replaced; `None` means the default rate.
fn with_rates(mut table: Table, paths: &[String], event: Option<u16>) -> Result<Table, String> {
    let daq = table
        .entry("daq")
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or("The DAQ settings of this ECU are unreadable")?;
    let rates = daq
        .entry("rates")
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or("The rates of this ECU are unreadable")?;
    for path in paths {
        match event {
            Some(event) => {
                rates.insert(path.clone(), Value::Integer(event.into()));
            }
            None => {
                rates.remove(path);
            }
        }
    }
    if rates.is_empty() {
        daq.remove("rates");
    }
    if daq.is_empty() {
        table.remove("daq");
    }
    Ok(table)
}

/// Stages one rate for `paths` in the ECU definition.
pub(super) fn stage_rate(
    project: &mut ProjectUi,
    ecu: &str,
    paths: &[String],
    event: Option<u16>,
) -> Result<(), String> {
    let table = project
        .xcp_ecu_tables()
        .into_iter()
        .find(|(id, _)| id == ecu)
        .ok_or("This ECU is not in the project")?
        .1?;
    project.stage_xcp_ecu_edit(ecu.to_owned(), with_rates(table, paths, event)?)
}

/// Rate entries of a menu; returns the chosen rate (`None`: the default).
fn rate_entries(
    ui: &mut egui::Ui,
    ecu: &str,
    daq: &DaqSettings,
    current: Option<Option<u16>>,
) -> Option<Option<u16>> {
    let mut chosen = None;
    let default = daq.event.map_or_else(
        || "No rate · polling".to_owned(),
        |event| format!("Default · {}", daq.event_name(event)),
    );
    if ui
        .selectable_label(current == Some(None), default)
        .clicked()
    {
        chosen = Some(None);
    }
    for event in &daq.events {
        if ui
            .selectable_label(current == Some(Some(event.id)), &event.name)
            .on_hover_text(format!("ECU event channel {}", event.id))
            .clicked()
        {
            chosen = Some(Some(event.id));
        }
    }
    ui.separator();
    if ui
        .button("Edit rates in ECU setup…")
        .on_hover_text("Name the event channels of the ECU or take them from its A2L")
        .clicked()
    {
        SETUP.set(Some(ecu.to_owned()));
    }
    if chosen.is_some() {
        ui.close();
    }
    chosen.filter(|chosen| Some(*chosen) != current)
}

/// Shows the rate of one signal as a menu; returns a changed rate.
pub(super) fn rate_menu(
    ui: &mut egui::Ui,
    ecu: &str,
    path: &str,
    daq: &DaqSettings,
) -> Option<Option<u16>> {
    let own = daq.rates.get(path).copied();
    let text = daq
        .event_of(path)
        .map_or_else(|| "Polling".to_owned(), |event| daq.event_name(event));
    let text = egui::RichText::new(text);
    let text = if own.is_none() { text.weak() } else { text };
    let button = ui
        .add(egui::Button::new(text).truncate())
        .accessible_name(format!("Rate of {path}"))
        .on_hover_text(if own.is_some() {
            "Rate of this signal · click to change"
        } else if daq.event_of(path).is_none() {
            "Read by polling, at most ten times per second · click to set a DAQ rate"
        } else {
            "Default rate of the ECU · click to set a rate for this signal"
        });
    egui::Popup::menu(&button)
        .show(|ui| rate_entries(ui, ecu, daq, Some(own)))
        .and_then(|shown| shown.inner)
}

/// One line of the view "Measured".
struct Entry<'a> {
    /// Path or alias, as the list names it.
    path: &'a str,
    variable: &'a SymbolKey,
    /// The signal, if it is shown or in an active list.
    signal: Option<&'a Measured>,
}

/// The "Measured" view: the measurement lists of the ECU and the signals of
/// the chosen one with their rates. Returns a problem to show, if a change
/// was refused.
pub(super) fn show(
    ui: &mut egui::Ui,
    project: &mut ProjectUi,
    ecu: &str,
    page: Option<&Page>,
) -> Option<String> {
    let definition = staged(project, ecu)?;
    let signals = of_ecu(ecu);
    let lists = measurement_lists::of_ecu(ecu);
    if let Some(page) = page {
        let variables = signals.iter().map(|signal| signal.key.symbol());
        let listed = lists.iter().flat_map(|list| list.signals.values());
        if measurement_lists::measure_sizes(&page.index, ecu, variables.chain(listed)) {
            ui.ctx().request_repaint();
        }
    }
    let daq = &definition.daq;
    let bus = measurement_lists::bus(project, ecu);
    let choice = measurement_lists::table(ui, ecu, daq, bus, &signals);
    ui.separator();
    let load = measurement_lists::total(ecu, daq, bus, &[]);
    let list = lists
        .iter()
        .find(|list| choice == Choice::List(list.id.clone()));
    let entries: Vec<Entry<'_>> = match list {
        Some(list) => {
            let known: HashMap<_, _> = signals
                .iter()
                .map(|signal| (signal.key.symbol(), &**signal))
                .collect();
            let variables = list.signals.iter();
            variables
                .map(|(path, variable)| Entry {
                    path,
                    variable,
                    signal: known.get(variable).copied(),
                })
                .collect()
        }
        None => signals
            .iter()
            .filter(|signal| choice == Choice::All || signal.has(By::Display))
            .map(|signal| Entry {
                path: signal.key.name(),
                variable: signal.key.symbol(),
                signal: Some(signal),
            })
            .collect(),
    };
    let mut change: Option<(Vec<String>, Option<u16>)> = None;
    ui.horizontal_wrapped(|ui| {
        let mut text = format!(
            "{} · {}",
            count(load.signals, "signal"),
            count(load.rates, "rate")
        );
        if load.polled > 0 {
            text += &format!(" · {} polled", load.polled);
        }
        let percent = load.percent_text();
        if !percent.is_empty() {
            text += &format!(" · about {percent} of the CAN bus");
        }
        ui.label(text).on_hover_text(
            "Everything that is measured now, each signal once. Each rate in use is one DAQ list on the ECU. Signals without a rate are read by polling, and so are those for which the ECU has no DAQ memory left. The bus share is an estimate from the names of the rates, the sizes and the bit rate of the project.",
        );
        if !entries.is_empty() {
            ui.menu_button("Set all rates", |ui| {
                if let Some(event) = rate_entries(ui, ecu, daq, None) {
                    let paths = entries.iter().map(|entry| entry.variable.path()).collect();
                    change = Some((paths, event));
                }
            })
            .response
            .on_hover_text("Rate of all signals listed below");
        }
    });
    if load.high() {
        components::status(
            ui,
            StatusKind::Warning,
            "XCP needs most of the CAN bus. Frames can be late or lost: switch a list off or choose slower rates.",
        );
    }
    let saved = saved(project, ecu);
    let mut other = definition.clone();
    if let Some(saved) = &saved {
        other.daq.rates.clone_from(&saved.daq.rates);
        other.daq.events.clone_from(&saved.daq.events);
        other.daq.measure_shown = saved.daq.measure_shown;
    }
    let setup_changed = saved.as_ref() != Some(&other);
    if setup_changed {
        components::status(
            ui,
            StatusKind::Warning,
            "The ECU setup has unsaved changes. Stop the measurement and use Save Project to measure with them.",
        );
    } else if saved.as_ref().is_some_and(|saved| saved.daq != *daq) {
        components::status(
            ui,
            StatusKind::Info,
            "Changed rates are not saved yet: use Save Project to keep them.",
        );
    }
    let state = state(ecu);
    if let Some((kind, text)) = state.as_ref().map(|state| &state.measurement) {
        components::status(ui, *kind, text);
    }
    let measuring = CAPTURING.get();
    connection_test(
        ui,
        ecu,
        (!measuring).then_some("Start the measurement first."),
    );
    ui.separator();
    if entries.is_empty() {
        if let Some(list) = list {
            components::empty_state_with_icon(
                ui,
                ToolbarIcon::Plot,
                &format!("“{}” is empty", list.name),
                "Choose a variable under Browse and use Add to.",
            );
        } else {
            components::empty_state_with_icon(
                ui,
                ToolbarIcon::Plot,
                "No measured signals",
                "Drag a variable under Browse onto a plot or value display, or add it to a measurement list.",
            );
        }
    }
    // Only visible lines are drawn: a list can have hundreds of signals.
    let height = ui.spacing().interact_size.y;
    let small = ui.text_style_height(&egui::TextStyle::Small);
    let line = height + small + ui.spacing().item_spacing.y;
    for entry in &entries {
        let size = egui::vec2(ui.available_width(), line);
        if !ui.is_rect_visible(egui::Rect::from_min_size(ui.cursor().min, size)) {
            ui.allocate_space(size);
        } else {
            ui.push_id((entry.path, &entry.variable.unit), |ui| {
                ui.allocate_ui(size, |ui| {
                    ui.set_min_size(size);
                    let rate = entry_line(ui, ecu, daq, entry, list.map(|list| list.id.as_str()));
                    if let Some(event) = rate {
                        change = Some((vec![entry.variable.path()], event));
                    }
                });
            });
        }
        ui.separator();
    }
    let (paths, event) = change?;
    stage_rate(project, ecu, &paths, event).err()
}

/// A signal with its rate, where it is used and the action to take it out.
/// Returns a changed rate.
fn entry_line(
    ui: &mut egui::Ui,
    ecu: &str,
    daq: &DaqSettings,
    entry: &Entry<'_>,
    list: Option<&str>,
) -> Option<Option<u16>> {
    let path = entry.path;
    let gap = ui.spacing().item_spacing.x;
    let height = ui.spacing().interact_size.y;
    let mut rate = None;
    ui.horizontal(|ui| {
        let names = (ui.available_width() - RATE_WIDTH - height - 2.0 * gap).max(60.0);
        cell(ui, names, height, |ui| {
            let name = ui
                .add(
                    egui::Label::new(egui::RichText::new(path).monospace())
                        .truncate()
                        .selectable(false)
                        .sense(egui::Sense::click()),
                )
                .on_hover_text(path);
            components::context_menu(&name, |ui| {
                measurement_lists::add_menu(ui, ecu, entry.variable);
            });
        });
        cell(ui, RATE_WIDTH, height, |ui| {
            rate = rate_menu(ui, ecu, &entry.variable.path(), daq);
        });
        let button = egui::Button::new("×")
            .frame_when_inactive(false)
            .min_size(egui::Vec2::splat(height));
        if let Some(list) = list {
            let button = ui
                .add(button)
                .accessible_name(format!("Remove {path} from the list"))
                .on_hover_text("Remove from this list. Plots and value displays keep it.");
            if button.clicked() {
                measurement_lists::request(measurement_lists::Request::Remove {
                    id: list.to_owned(),
                    paths: [path.to_owned()].into(),
                });
                ui.ctx().request_repaint();
            }
            return;
        }
        let Some(signal) = entry.signal else { return };
        let displays = signal.places.iter().filter(|place| place.by != By::List);
        let (mut shown, mut open) = (0, Vec::new());
        for place in displays {
            shown += 1;
            open.extend(place.panel);
        }
        let button = ui
            .add_enabled(!open.is_empty(), button)
            .accessible_name(format!("Stop measuring {path}"))
            .on_hover_text(if signal.has(By::List) {
                "Remove from the plots and value displays of open pages; a measurement list keeps measuring it"
            } else if open.len() == shown {
                "Remove from every plot and value display; it is no longer measured"
            } else {
                "Remove from the widgets of open pages; it stays measured for the other pages"
            })
            .on_disabled_hover_text(if shown == 0 {
                "Measured by a list. Click the list above to change what it has."
            } else {
                "Shown only on pages that are not open. Open the page to remove it."
            });
        if button.clicked() {
            for panel in open {
                remove(panel, &signal.key);
            }
            ui.ctx().request_repaint();
        }
    });
    let missing = measurement_lists::size(ecu, entry.variable) == Size::Missing;
    let places = entry.signal.map(Measured::places_label);
    let mut text = match entry.signal {
        _ if missing => NotMeasured::NotInFirmware.label().to_owned(),
        Some(signal) if !signal.active => NotMeasured::NotListed.label().to_owned(),
        Some(signal) => not_measured(&signal.key)
            .map(|reason| reason.label().to_owned())
            .unwrap_or_default(),
        None => "Not measured: the list is off".to_owned(),
    };
    let problem = missing || (!text.is_empty() && entry.signal.is_some_and(|s| s.active));
    if let Some(places) = places.filter(|places| !places.is_empty()) {
        if !text.is_empty() {
            text += " · ";
        }
        text += &places;
    }
    let mut styled = egui::RichText::new(&text).small();
    styled = if problem {
        styled.color(StatusKind::Warning.foreground(ui.visuals()))
    } else {
        styled.weak()
    };
    ui.add(egui::Label::new(styled).truncate())
        .on_hover_text(text);
    rate
}

/// Width of the rate column in both Symbol Explorer views.
pub(super) const RATE_WIDTH: f32 = 84.0;

/// A fixed-width table cell, content left-aligned and vertically centered.
pub(super) fn cell<R>(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            contents(ui)
        },
    )
    .inner
}

/// Small text action that opens the ECU setup.
pub(super) fn setup_button(ui: &mut egui::Ui, ecu: &str) {
    if ui
        .add(icon_button(ToolbarIcon::Settings, "ECU setup…"))
        .clicked()
    {
        SETUP.set(Some(ecu.to_owned()));
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{can::CanId, event::ChannelId, xcp::metadata::SymbolKey};

    const DEMO: &str = include_str!("../../../assets/demo-project/canexus/ecus/demo_ecu.toml");

    fn key(name: &str) -> XcpSignalKey {
        XcpSignalKey::new(
            "firmware.elf".into(),
            Some(canexus_core::xcp::sessions::EcuKey::new("demo_ecu").unwrap()),
            ChannelId::new(0),
            CanId::standard(0x7f0).unwrap(),
            CanId::standard(0x7f1).unwrap(),
            SymbolKey {
                root: name.into(),
                unit: Some("main.c".into()),
                scope: Some(Vec::new()),
                steps: Vec::new(),
            },
        )
        .unwrap()
    }

    fn place(title: &str, page: Option<&str>, panel: Option<u16>) -> Place {
        Place {
            title: title.into(),
            page: page.map(str::to_owned),
            panel: panel.map(Panel::ProjectWidget),
            by: By::Display,
        }
    }

    #[test]
    fn signals_are_listed_once_with_every_widget_that_shows_them() {
        let signals = group(
            vec![
                (place("Plot", None, Some(1)), vec![key("b"), key("a")]),
                (
                    place("Values", Some("Main"), None),
                    vec![key("a"), key("a")],
                ),
            ],
            |_| true,
        );
        assert_eq!(signals.len(), 2);
        assert_eq!(signals[0].key.name(), "a");
        assert_eq!(signals[0].places_label(), "Plot, Main › Values");
        assert_eq!(signals[1].places.len(), 1);
    }

    #[test]
    fn a_rate_change_touches_only_the_named_signals() {
        let original: Table = DEMO.parse().unwrap();
        let edited = with_rates(
            original.clone(),
            &["vehicle_speed_kmh".into(), "battery_voltage_v".into()],
            Some(2),
        )
        .unwrap();
        let ecu = xcp_ecu::parse_ecu("demo_ecu", &toml::to_string(&edited).unwrap()).unwrap();
        assert_eq!(ecu.daq.event_of("vehicle_speed_kmh"), Some(2));
        assert_eq!(ecu.daq.event_of("battery_voltage_v"), Some(2));
        assert_eq!(ecu.daq.event_of("engine.coolant_temp_dc"), Some(1));
        // Back to the saved rates: the table is the original one again, so
        // the project has no pending change.
        let edited = with_rates(edited, &["vehicle_speed_kmh".into()], None).unwrap();
        let edited = with_rates(edited, &["battery_voltage_v".into()], Some(1)).unwrap();
        assert_eq!(edited, original);
    }

    #[test]
    fn removing_the_last_rate_leaves_no_empty_tables() {
        let bare: Table = "schema_version = 1\nid = \"m\"".parse().unwrap();
        let set = with_rates(bare.clone(), &["x".into()], Some(1)).unwrap();
        assert_ne!(set, bare);
        assert_eq!(with_rates(set, &["x".into()], None).unwrap(), bare);
    }
}
