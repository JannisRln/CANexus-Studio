//! Measured signals of an ECU, shown and configured in the Symbol Explorer.
//!
//! A signal is measured because a plot or value display shows it
//! (DEV-DEC-056), at the rate stored centrally in the ECU definition
//! (DEV-DEC-059). This module joins both facts for the Symbol Explorer: where
//! each signal is shown and which rate it has. Rate changes are staged in the
//! same ECU draft that the ECU setup edits; Save Project publishes them.

use std::cell::RefCell;

use canexus_core::{measurement::xcp::XcpSignalKey, xcp::dynamic_daq::MAX_LISTS};
use canexus_project::xcp_ecu::{self, DaqSettings, EcuDefinition};
use canexus_studio::design_system::components::{self, StatusKind};
use eframe::egui;
use toml::{Table, Value};

use super::{routes, MAX_SELECTIONS};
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
}

impl Place {
    fn label(&self) -> String {
        match &self.page {
            Some(page) => format!("{page} › {}", self.title),
            None => self.title.clone(),
        }
    }
}

/// One measured signal and every widget that shows it.
#[derive(Clone, Debug)]
pub(super) struct Measured {
    pub(super) key: XcpSignalKey,
    pub(super) places: Vec<Place>,
}

impl Measured {
    pub(super) fn places_label(&self) -> String {
        self.places
            .iter()
            .map(Place::label)
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn belongs_to(&self, ecu: &str) -> bool {
        self.key.ecu().is_some_and(|key| key.as_str() == ecu)
    }
}

thread_local! {
    /// Signals shown on all pages, published by the host before widgets render.
    static MEASURED: RefCell<Vec<Measured>> = const { RefCell::new(Vec::new()) };
    /// Signals to take out of open widgets; drained by the host.
    static REMOVE: RefCell<Vec<(Panel, XcpSignalKey)>> = const { RefCell::new(Vec::new()) };
    /// ECU whose setup the user asked to open; drained by the host.
    static SETUP: RefCell<Option<String>> = const { RefCell::new(None) };
    /// ECU whose connection the user asked to test; drained by the controller.
    static TEST: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Measurement and connection test state per ECU, for this frame.
    static CAPTURING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STATES: RefCell<Vec<EcuState>> = const { RefCell::new(Vec::new()) };
    /// Shown variables outside the readable address ranges of their ECU.
    static UNREADABLE: RefCell<Vec<XcpSignalKey>> = const { RefCell::new(Vec::new()) };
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

pub(super) fn set_unreadable(signals: Vec<XcpSignalKey>) {
    UNREADABLE.set(signals);
}

/// Whether the measurement leaves this variable out, because it is outside
/// the readable address ranges of its ECU.
pub(crate) fn is_unreadable(key: &XcpSignalKey) -> bool {
    UNREADABLE.with_borrow(|signals| signals.contains(key))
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

fn group(shown: Vec<(Place, Vec<XcpSignalKey>)>) -> Vec<Measured> {
    let mut result: Vec<Measured> = Vec::new();
    for (place, keys) in shown {
        for key in keys {
            match result.iter_mut().find(|signal| signal.key == key) {
                Some(signal) if signal.places.contains(&place) => {}
                Some(signal) => signal.places.push(place.clone()),
                None => result.push(Measured {
                    key,
                    places: vec![place.clone()],
                }),
            }
        }
    }
    result.sort_by(|a, b| a.key.name().cmp(b.key.name()));
    result
}

/// Publishes the signals of every plot and value display for this frame.
pub(crate) fn set_measured_signals(shown: Vec<(Place, Vec<XcpSignalKey>)>) {
    MEASURED.set(group(shown));
}

/// Signals to remove from open widgets since the last call.
pub(crate) fn take_signal_removals() -> Vec<(Panel, XcpSignalKey)> {
    REMOVE.take()
}

/// The ECU whose setup was requested since the last call.
pub(crate) fn take_setup_request() -> Option<String> {
    SETUP.take()
}

/// Signals of `ecu` shown anywhere in the project, sorted by path.
pub(super) fn of_ecu(ecu: &str) -> Vec<Measured> {
    MEASURED.with_borrow(|signals| {
        signals
            .iter()
            .filter(|signal| signal.belongs_to(ecu))
            .cloned()
            .collect()
    })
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

/// The "Measured" view: every signal of the ECU with its rate and widgets.
/// Returns a problem to show, if a change was refused.
pub(super) fn show(ui: &mut egui::Ui, project: &mut ProjectUi, ecu: &str) -> Option<String> {
    let definition = staged(project, ecu)?;
    let signals = of_ecu(ecu);
    if signals.is_empty() {
        components::empty_state_with_icon(
            ui,
            ToolbarIcon::Plot,
            "No measured signals",
            "Tick a variable under Browse, or drag it onto a plot or value display.",
        );
        return None;
    }
    let daq = &definition.daq;
    let mut change: Option<(Vec<String>, Option<u16>)> = None;
    let mut rates: Vec<_> = signals
        .iter()
        .map(|signal| daq.event_of(signal.key.name()))
        .collect();
    let polled = rates.iter().filter(|rate| rate.is_none()).count();
    rates.sort_unstable();
    rates.dedup();
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "{} of {MAX_SELECTIONS} signals · {} of {MAX_LISTS} rates{}",
            signals.len(),
            rates.iter().flatten().count(),
            if polled > 0 {
                format!(" · {polled} polled")
            } else {
                String::new()
            },
        ))
        .on_hover_text(
            "Signals shown in plots and value displays on any page are measured. Each rate in use is one DAQ list on the ECU. Signals without a rate are read by polling.",
        );
        ui.menu_button("Set all rates", |ui| {
            if let Some(event) = rate_entries(ui, ecu, daq, None) {
                let paths = signals.iter().map(|s| s.key.name().to_owned()).collect();
                change = Some((paths, event));
            }
        });
    });
    for (problem, text) in [
        (
            signals.len() > MAX_SELECTIONS,
            "Too many signals: remove some to measure this ECU.",
        ),
        (
            rates.iter().flatten().count() > MAX_LISTS,
            "Too many different rates: use fewer to measure this ECU.",
        ),
    ] {
        if problem {
            components::status(ui, StatusKind::Warning, text);
        }
    }
    let saved = saved(project, ecu);
    let mut other = definition.clone();
    if let Some(saved) = &saved {
        other.daq.rates.clone_from(&saved.daq.rates);
        other.daq.events.clone_from(&saved.daq.events);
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
    let firmware = saved.as_ref().and_then(|saved| saved.elf.as_deref());
    let outdated = |signal: &Measured| Some(signal.key.artifact()) != firmware;
    if signals.iter().any(outdated)
        && ui
            .add(icon_button(ToolbarIcon::Refresh, "Use current firmware"))
            .on_hover_text(
                "Take over the firmware of the ECU setup for the signals of open pages, by exact name",
            )
            .clicked()
    {
        routes::use_current_firmware(ecu);
        ui.ctx().request_repaint();
    }
    ui.separator();
    let gap = ui.spacing().item_spacing.x;
    let height = ui.spacing().interact_size.y;
    for signal in &signals {
        let path = signal.key.name();
        ui.push_id(path, |ui| {
            ui.horizontal(|ui| {
                let names = (ui.available_width() - RATE_WIDTH - height - 2.0 * gap).max(60.0);
                cell(ui, names, height, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(path).monospace()).truncate())
                        .on_hover_text(path);
                });
                cell(ui, RATE_WIDTH, height, |ui| {
                    if let Some(event) = rate_menu(ui, ecu, path, daq) {
                        change = Some((vec![path.to_owned()], event));
                    }
                });
                let open: Vec<Panel> = signal.places.iter().filter_map(|p| p.panel).collect();
                let button = ui
                    .add_enabled(
                        !open.is_empty(),
                        egui::Button::new("×")
                            .frame_when_inactive(false)
                            .min_size(egui::Vec2::splat(height)),
                    )
                    .accessible_name(format!("Stop measuring {path}"))
                    .on_hover_text(if open.len() == signal.places.len() {
                        "Remove from every plot and value display; it is no longer measured"
                    } else {
                        "Remove from the widgets of open pages; it stays measured for the other pages"
                    })
                    .on_disabled_hover_text(
                        "Shown only on pages that are not open. Open the page to remove it.",
                    );
                if button.clicked() {
                    for panel in open {
                        remove(panel, &signal.key);
                    }
                    ui.ctx().request_repaint();
                }
            });
            let places = signal.places_label();
            ui.add(
                egui::Label::new(egui::RichText::new(&places).small().weak()).truncate(),
            )
            .on_hover_text(places);
            if outdated(signal) {
                components::status(ui, StatusKind::Warning, "Not measured: other firmware")
                    .on_hover_text(format!(
                        "Added for {}. Choose Use current firmware, or remove it.",
                        signal.key.artifact()
                    ));
            }
        });
        ui.separator();
    }
    let (paths, event) = change?;
    stage_rate(project, ecu, &paths, event).err()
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
        }
    }

    #[test]
    fn signals_are_listed_once_with_every_widget_that_shows_them() {
        let signals = group(vec![
            (place("Plot", None, Some(1)), vec![key("b"), key("a")]),
            (
                place("Values", Some("Main"), None),
                vec![key("a"), key("a")],
            ),
        ]);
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
