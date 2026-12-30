//! Value tables of the Numeric Display and the Calibration Table.
//!
//! Both show one compact row per signal and bus with the latest value. The
//! Calibration Table adds a new value, an explicit write and its result; the
//! drafts and writes live in [`crate::project_pages::calibration`].

mod sets;

use std::collections::HashMap;

use canexus_core::{
    dbc::import::DbcValueEntry,
    event::RawEventId,
    measurement::{
        xcp::XcpSignalKey, MeasurementObjectKey as SignalKey, MeasurementReading, MeasurementScalar,
    },
    time::{EventTimestamp, TimestampQuality},
    xcp::scalar::{ParseError, RawValue, ScalarType},
};
use canexus_project::{
    xcp_conversions::Conversion,
    xcp_limits::{Limits, Unreadable},
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
    heartbeat::{self, Pulse},
    TypographyRole,
};
use eframe::egui;

use crate::{
    dbc_library::DbcSlot,
    plot::{clock_text, reading_text, telling_end},
    project_pages::{
        calibration::{self, Entry},
        conversion_dialog, from_a2l, limits, measurement_lists, not_measured,
    },
    send_engine::xcp::WriteState,
    signal_store::{Freshness, SignalHub, StoreState},
    signals::{add_signal_button, DisplayKind},
    toolbar_icons::{compact_icon, compact_icon_width, icon_button, ToolbarIcon},
    value_scale::{self, declared, Step, ValueScale},
};

use sets::{Compared, Sets};

/// Most parameters listed in the hint of an A2L transfer.
const MAX_DETAILS: usize = 20;

/// A latest-value projection contains no historical sample copies.
pub(crate) struct NumericRow {
    pub(crate) key: SignalKey,
    pub(crate) name: String,
    pub(crate) bus: String,
    /// Value with its label, or why there is none.
    pub(crate) value: String,
    /// Some values have a label, so the value needs more room.
    named: bool,
    /// The labels, only in a Calibration Table; see [`add_texts`].
    texts: Vec<DbcValueEntry>,
    pub(crate) unit: String,
    /// The value for a bar and thresholds, if it is a usable number.
    number: Option<f64>,
    pub(crate) raw: String,
    /// Exact target value, for writing.
    exact: Option<RawValue>,
    pub(crate) freshness: Freshness,
    pub(crate) valid: bool,
    pub(crate) age_s: Option<f64>,
    pub(crate) sample: Option<(RawEventId, f64)>,
    pub(crate) timestamp: Option<(EventTimestamp, f64)>,
}

fn exact(raw: MeasurementScalar) -> Option<RawValue> {
    Some(match raw {
        MeasurementScalar::Signed(value) => RawValue::Signed(value),
        MeasurementScalar::Unsigned(value) => RawValue::Unsigned(value),
        MeasurementScalar::Float32Bits(bits) => RawValue::Float32Bits(bits),
        MeasurementScalar::Float64Bits(bits) => RawValue::Float64Bits(bits),
        MeasurementScalar::Bool(value) => RawValue::Bool(value),
        MeasurementScalar::Float(_) => return None,
    })
}

fn ecu_name(key: &XcpSignalKey) -> &str {
    key.ecu().map_or("XCP", |ecu| ecu.as_str())
}

/// Text of an integer that was not converted: it has no decimals to show.
fn whole_number(reading: MeasurementReading) -> Option<String> {
    let MeasurementReading::Valid {
        raw: Some(raw),
        physical,
    } = reading
    else {
        return None;
    };
    let text = match raw {
        MeasurementScalar::Signed(value) => value.to_string(),
        MeasurementScalar::Unsigned(value) => value.to_string(),
        _ => return None,
    };
    (raw.as_f64() == physical.as_f64()).then_some(text)
}

/// The rows of `keys`, in that order.
pub(crate) fn numeric_rows(
    state: &StoreState,
    keys: &[SignalKey],
    precision: Option<usize>,
) -> Vec<NumericRow> {
    let mut rows = Vec::new();
    let xcp = state.xcp_catalog();
    let mut ecus = keys.iter().filter_map(SignalKey::as_xcp).map(ecu_name);
    let first = ecus.next();
    let several_ecus = ecus.any(|ecu| Some(ecu) != first);
    let selection = state.selection();
    let known = keys.iter();
    for meta in known.filter_map(|key| selection.iter().find(|meta| meta.key == *key)) {
        let start = rows.len();
        let name = match meta.key.as_xcp() {
            Some(key) if !several_ecus => key.name().to_owned(),
            Some(key) => format!("{} · {}", ecu_name(key), key.name()),
            None if meta.key.as_computed().is_some() => state.signal_name(&meta.key),
            None => format!("{}.{}", meta.message_name, state.signal_name(&meta.key)),
        };
        let unit = xcp
            .iter()
            .find(|entry| entry.key == meta.key)
            .map_or(meta.unit.as_str(), |entry| entry.unit.as_str());
        for series in state
            .series()
            .iter()
            .filter(|series| series.meta.key == meta.key)
        {
            let sample = series.latest().copied();
            let valid = sample.is_some_and(|sample| sample.valid() && sample.value().is_finite());
            let mut value = sample.map_or_else(
                || "no data".to_owned(),
                |sample| {
                    whole_number(sample.observation.reading)
                        .unwrap_or_else(|| reading_text(sample.observation.reading, precision))
                },
            );
            if let Some(label) = sample.as_ref().and_then(|sample| series.label_of(sample)) {
                if valid {
                    value.push_str(&format!(" ({label})"));
                }
            }
            rows.push(NumericRow {
                key: meta.key.clone(),
                name: name.clone(),
                bus: series.bus.label(),
                value,
                named: !series.meta.labels.is_empty(),
                texts: Vec::new(),
                unit: unit.to_owned(),
                number: sample.filter(|_| valid).map(|sample| sample.value()),
                raw: sample.map_or_else(String::new, |sample| sample.raw_display()),
                exact: sample
                    .filter(|_| valid)
                    .and_then(|sample| exact(sample.observation.reading.raw()?)),
                freshness: state.freshness(series),
                valid,
                age_s: state.effective_age(series),
                sample: sample.and_then(|sample| Some((sample.event_id()?, sample.t))),
                timestamp: sample.map(|sample| (sample.observation.timestamp, sample.t)),
            });
        }
        if rows.len() == start {
            let available = state.object_available(&meta.key);
            rows.push(NumericRow {
                key: meta.key.clone(),
                name,
                bus: String::new(),
                value: if available { "no data" } else { "unavailable" }.into(),
                named: !meta.labels.is_empty(),
                texts: Vec::new(),
                unit: unit.to_owned(),
                number: None,
                raw: String::new(),
                exact: None,
                freshness: if available {
                    Freshness::NoData
                } else {
                    Freshness::Unavailable
                },
                valid: false,
                age_s: None,
                sample: None,
                timestamp: None,
            });
        }
    }
    rows
}

/// Gives ECU variables the texts a new value can be chosen from.
fn add_texts(state: &StoreState, rows: &mut [NumericRow]) {
    for row in rows
        .iter_mut()
        .filter(|row| row.named && row.key.as_xcp().is_some())
    {
        let series = state.series().iter();
        let labels = series.map(|series| &series.meta);
        if let Some(meta) = labels.chain(state.selection()).find(|m| m.key == row.key) {
            row.texts.clone_from(&meta.labels);
        }
    }
}

/// Text of a value, if it has one.
fn text_of(texts: &[DbcValueEntry], value: RawValue) -> Option<&str> {
    let value = match value {
        RawValue::Unsigned(value) => i64::try_from(value).ok()?,
        RawValue::Signed(value) => value,
        RawValue::Bool(value) => value.into(),
        RawValue::Float32Bits(_) | RawValue::Float64Bits(_) => return None,
    };
    let entry = texts.iter().find(|entry| entry.raw == value)?;
    Some(&entry.label)
}

/// Removes units that do not belong to the stored values, which a Calibration
/// Table shows. The converted value has its unit in a column of its own.
fn stored_units(rows: &mut [NumericRow]) {
    for row in rows {
        if row
            .key
            .as_xcp()
            .is_some_and(|key| limits::conversion_of(key).is_some())
        {
            row.unit.clear();
        }
    }
}

/// What the user did in a table; applied by the owner of the view.
#[derive(Default)]
struct Actions {
    removed: Vec<SignalKey>,
    inspect: Option<RawEventId>,
    dragged: Option<SignalKey>,
    /// Signal whose scale the user wants to change, and its name.
    scale: Option<(SignalKey, String)>,
}

/// How a Numeric Display shows its values.
pub(crate) struct Look {
    pub(crate) precision: Option<usize>,
    pub(crate) bars: bool,
    /// Signals with a scale of their own.
    pub(crate) scales: HashMap<SignalKey, ValueScale>,
    /// Scale the user changed; `None` in it removes the own one.
    pub(crate) changed: Option<(SignalKey, Option<ValueScale>)>,
}

/// Width of the button that opens the texts, without room for one.
const CHOICE_BUTTON: f32 = 32.0;
/// Left and right of the text in a field, outside its `desired_width`.
const FIELD_MARGIN: f32 = 4.0;

/// A fixed-width table cell; its content is truncated, never wrapped.
fn cell<R>(
    ui: &mut egui::Ui,
    width: f32,
    align_right: bool,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let layout = if align_right {
        egui::Layout::right_to_left(egui::Align::Center)
    } else {
        egui::Layout::left_to_right(egui::Align::Center)
    };
    let size = egui::vec2(width, ds::table_row_content_height(ui));
    ui.allocate_ui_with_layout(size, layout, |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        contents(ui)
    })
    .inner
}

fn text(ui: &mut egui::Ui, text: egui::RichText) -> egui::Response {
    ui.add(egui::Label::new(text).truncate())
}

fn mono(value: &str) -> egui::RichText {
    egui::RichText::new(value).font(TypographyRole::MonoMd.font())
}

/// Shares of the width that is left after the fixed columns.
struct Columns {
    name: f32,
    value: f32,
    /// Heartbeat beside the value; 0 where the State column shows it.
    beat: f32,
    /// Bar of the value; hidden (0) unless asked for.
    bar: f32,
    /// Hidden (0) without any unit or when the table is narrow; the value
    /// then has its unit.
    unit: f32,
    raw: f32,
    edit: f32,
    /// Part of `edit` for choosing a text; 0 if no parameter has texts.
    choice: f32,
    start: f32,
    write: f32,
    /// Value of the chosen parameter set; hidden (0) without one or when
    /// narrow, where a difference is then on a line of its own.
    set: f32,
    /// Value in its unit; hidden (0) without any conversion or when narrow.
    physical: f32,
    /// New value in its unit; hidden (0) without any factor or offset.
    edit_physical: f32,
    /// Width of the Min and of the Max column; hidden (0) unless asked for.
    limit: f32,
    /// Hidden (0) when narrow; the calibration result is then on a line of
    /// its own.
    state: f32,
    menu: f32,
}

impl Columns {
    fn new(
        ui: &egui::Ui,
        calibration: bool,
        units: bool,
        limits: bool,
        set: bool,
        physical: Option<bool>,
    ) -> Self {
        let width = ui.available_width();
        let wide = width >= if calibration { 640.0 } else { 520.0 };
        let (physical, convertible) = (physical.is_some(), physical == Some(true));
        let mut columns = Self {
            name: 0.0,
            value: 90.0,
            beat: if calibration { heartbeat::SIZE.x } else { 0.0 },
            bar: 0.0,
            unit: if wide && units { 48.0 } else { 0.0 },
            raw: if !calibration && width >= 680.0 {
                150.0
            } else {
                0.0
            },
            edit: match (calibration, wide) {
                (true, true) => 100.0,
                (true, false) if !limits => 72.0,
                _ => 0.0,
            },
            choice: 0.0,
            start: if calibration
                && wide
                && (!(limits || set || physical)
                    || width >= if convertible { 920.0 } else { 820.0 })
            {
                70.0
            } else {
                0.0
            },
            // A narrow table shows either the limits or the new values.
            write: if calibration && (wide || !limits) {
                52.0
            } else {
                0.0
            },
            set: if set && wide { 84.0 } else { 0.0 },
            physical: if physical && wide { 100.0 } else { 0.0 },
            edit_physical: if convertible && width >= if limits || set { 900.0 } else { 760.0 } {
                90.0
            } else {
                0.0
            },
            limit: if limits { 64.0 } else { 0.0 },
            state: match (calibration, wide) {
                (true, true) => (width * 0.2).clamp(140.0, 320.0),
                (true, false) => 0.0,
                (false, true) => 130.0,
                (false, false) => 102.0,
            },
            menu: compact_icon_width(ui),
        };
        let fixed = [
            columns.value,
            columns.beat,
            columns.unit,
            columns.raw,
            columns.edit,
            columns.start,
            columns.write,
            columns.set,
            columns.physical,
            columns.edit_physical,
            columns.limit,
            columns.limit,
            columns.state,
            columns.menu,
        ];
        let gaps = fixed.iter().filter(|width| **width > 0.0).count() as f32;
        columns.name =
            (width - fixed.iter().sum::<f32>() - gaps * ui.spacing().item_spacing.x).max(60.0);
        columns
    }

    /// Gives the value room for a label, at the cost of the name.
    fn widen_value(&mut self, width: f32) {
        let more = (width * 0.2 - self.value)
            .min(90.0)
            .min(self.name - 100.0)
            .max(0.0);
        self.value += more;
        self.name -= more;
    }

    /// Makes room for the bars, at the cost of the name and the state.
    fn add_bar(&mut self, ui: &egui::Ui) {
        let gap = ui.spacing().item_spacing.x;
        self.bar = (self.name * 0.5).clamp(48.0, 240.0);
        let name = self.name - self.bar - gap;
        self.name = name.max(60.0);
        // In a narrow table the text of the state is cut, its hint has it all.
        let missing = (self.name - name).min(self.state - 66.0).max(0.0);
        self.state -= missing;
    }

    /// Makes room for choosing a text as new value, at the cost of the name.
    fn add_choice(&mut self) {
        if self.edit == 0.0 {
            return;
        }
        let more = (self.name - 100.0).min(110.0);
        if more >= 80.0 {
            self.choice = more;
            self.edit += more;
            self.name -= more;
        } else {
            // Without room for a text there is only the button. The numbers
            // of texts are short, so the field can give it the room.
            self.choice = CHOICE_BUTTON;
        }
    }

    fn header(&self, ui: &mut egui::Ui, calibration: bool) {
        let names = if calibration {
            ["Parameter", "ECU value"]
        } else {
            ["Signal", "Value"]
        };
        ui.horizontal(|ui| {
            for (width, label, right) in [
                (self.name, names[0], false),
                (self.value, names[1], true),
                (self.beat, "", false),
                (self.physical, "Physical", true),
                (self.bar, "Bar", false),
                (self.unit, "Unit", false),
                (self.set, "Set value", true),
                (self.raw, "Raw", false),
                (self.edit, "New value", false),
                (self.edit_physical, "New physical", false),
                (self.write, "", false),
                (self.limit, "Min", false),
                (self.limit, "Max", false),
                (self.start, "Start value", true),
                (self.state, "State", false),
            ] {
                if width > 0.0 {
                    cell(ui, width, right, |ui| ds::table_header(ui, label));
                }
            }
        });
    }
}

/// Draws the table of a Numeric Display or a Calibration Table. Returns the
/// signals to remove and a sample to inspect.
#[allow(clippy::too_many_arguments)]
pub(crate) fn show(
    ui: &mut egui::Ui,
    kind: DisplayKind,
    hub: &SignalHub,
    keys: &[SignalKey],
    slots: &[DbcSlot],
    measuring: bool,
    look: &mut Look,
    add: &mut bool,
    dragged: &mut Option<SignalKey>,
) -> (Vec<SignalKey>, Option<(u64, RawEventId)>) {
    let calibration = kind == DisplayKind::Calibration;
    design_system::native_scope(ui, |ui| {
        let (generation, mut rows) = hub.with_state(|state| {
            let digits = look.precision.filter(|_| !calibration);
            let mut rows = numeric_rows(state, keys, digits);
            if calibration {
                add_texts(state, &mut rows);
            }
            (state.data_generation(), rows)
        });
        if calibration {
            stored_units(&mut rows);
        }
        let mut sets = calibration.then(|| Sets::new(ui, &rows, measuring));
        let limits_id = ui.scope_id().with("show-limits");
        let mut show_limits = calibration && ui.data(|data| data.get_temp(limits_id) == Some(true));
        let place = ui.scope_id();
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            *add = add_signal_button(ui);
            ui.separator();
            if calibration {
                write_all(ui, &rows);
                ui.separator();
                history_controls(ui);
                ui.separator();
                if let Some(sets) = &mut sets {
                    sets.menu(ui);
                }
                if ds::toggle_button(ui, show_limits, "Limits", true)
                    .on_hover_text("Show and change the allowed range of each parameter")
                    .clicked()
                {
                    show_limits = !show_limits;
                    ui.data_mut(|data| data.insert_temp(limits_id, show_limits));
                }
            } else {
                precision_controls(ui, &mut look.precision);
                ui.separator();
                if ds::toggle_button(ui, look.bars, "Bars", true)
                    .on_hover_text("Show each value on its scale, with its thresholds")
                    .clicked()
                {
                    look.bars = !look.bars;
                }
            }
            let ecu_variables = rows.iter().any(|row| row.key.as_xcp().is_some());
            if calibration || ecu_variables {
                facts_from_a2l(ui, place, &rows, calibration);
            }
        });
        if let Some((path, reason)) = limits::problem().filter(|_| calibration) {
            ds::status(ui, StatusKind::Error, &format!("{path}: {reason}"));
        }
        if let Some(note) = from_a2l::note(place) {
            let line = ui.scope(|ui| ds::status(ui, note.kind, &note.text)).response;
            if !note.details.is_empty() {
                let mut hover = note.details[..note.details.len().min(MAX_DETAILS)].join("\n");
                if note.details.len() > MAX_DETAILS {
                    hover.push_str(&format!("\n… {} more", note.details.len() - MAX_DETAILS));
                }
                line.on_hover_text(hover);
            }
        }
        if let Some(sets) = &mut sets {
            sets.summary(ui, &rows);
        }
        let mut actions = Actions::default();
        if rows.is_empty() {
            ds::empty_state(
                ui,
                if calibration {
                    "No parameters yet. Choose + Signal, or drop ECU variables from the Symbol Explorer here."
                } else {
                    "No signals yet. Choose + Signal, or drop signals from an explorer here."
                },
            );
        } else {
            ui.spacing_mut().item_spacing.x = 12.0;
            let comparing = sets.as_ref().is_some_and(|sets| !sets.compared.is_empty());
            let shown: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(index, _)| sets.as_ref().is_none_or(|sets| sets.shows(*index)))
                .collect();
            let units = rows.iter().any(|row| !row.unit.is_empty());
            // Whether there are conversions, and whether one calculates.
            let physical = rows
                .iter()
                .filter(|_| calibration)
                .filter_map(|row| limits::conversion_of(row.key.as_xcp()?))
                .map(|conversion| conversion.is_ok_and(|conversion| !conversion.is_identity()))
                .reduce(|any, one| any || one);
            let mut columns = Columns::new(ui, calibration, units, show_limits, comparing, physical);
            if rows.iter().any(|row| row.named) {
                columns.widen_value(ui.available_width());
            }
            if rows.iter().any(|row| !row.texts.is_empty()) {
                columns.add_choice();
            }
            if look.bars && !calibration {
                columns.add_bar(ui);
            }
            columns.header(ui, calibration);
            ui.separator();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if shown.is_empty() {
                        ds::empty_state(ui, "No differences from the parameter set.");
                    }
                    let editors: Vec<egui::Id> = shown
                        .iter()
                        .map(|(_, row)| ui.scope_id().with(("new-value", &row.key, &row.bus)))
                        .collect();
                    for (index, (position, row)) in shown.iter().enumerate() {
                        ui.push_id((&row.key, &row.bus), |ui| {
                            let striped = index % 2 == 1;
                            let fill = if striped {
                                ui.visuals().faint_bg_color
                            } else {
                                egui::Color32::TRANSPARENT
                            };
                            egui::Frame::new().fill(fill).show(ui, |ui| {
                                show_row(
                                    ui,
                                    row,
                                    slots,
                                    measuring,
                                    &columns,
                                    (!calibration).then(|| look.scales.get(&row.key).copied()),
                                    sets.as_ref().map(|sets| Editor {
                                        id: editors[index],
                                        next: editors.get(index + 1).copied(),
                                        set: sets.compared.get(*position),
                                    }),
                                    &mut actions,
                                );
                            });
                        });
                    }
                });
        }
        if let Some(sets) = sets {
            sets.finish(ui);
        }
        if !calibration {
            scale_dialog(ui, look, slots, actions.scale.take());
        }
        *dragged = actions.dragged;
        (
            actions.removed,
            actions.inspect.map(|sample| (generation, sample)),
        )
    })
    .inner
}

/// Shows the dialog for the scale of a signal, which `asked` opens.
fn scale_dialog(
    ui: &egui::Ui,
    look: &mut Look,
    slots: &[DbcSlot],
    asked: Option<(SignalKey, String)>,
) {
    let id = ui.scope_id().with("scale-dialog");
    if let Some((key, name)) = asked {
        let own = look.scales.get(&key).copied();
        let dialog = value_scale::Dialog::new(key.clone(), name, own, declared(&key, slots));
        ui.data_mut(|data| data.insert_temp(id, dialog));
    }
    let Some(mut dialog) = ui.data(|data| data.get_temp::<value_scale::Dialog>(id)) else {
        return;
    };
    match dialog.show(ui.ctx()) {
        Step::Open => {
            ui.data_mut(|data| data.insert_temp(id, dialog));
            return;
        }
        Step::Closed => {}
        Step::Changed(scale) => {
            // Nobody sets a scale without wanting to see it.
            look.bars |= scale.is_some();
            look.changed = Some((dialog.key, scale));
        }
    }
    ui.data_mut(|data| data.remove::<value_scale::Dialog>(id));
}

fn precision_controls(ui: &mut egui::Ui, precision: &mut Option<usize>) {
    let mut automatic = precision.is_none();
    ds::checkbox(ui, &mut automatic, "Auto precision");
    if automatic {
        *precision = None;
    } else {
        let mut digits = precision.unwrap_or(3);
        ds::numeric_field(
            ui,
            "Decimals",
            egui::DragValue::new(&mut digits).range(0..=9),
        );
        *precision = Some(digits);
    }
}

/// Commands for every new value of the table.
fn write_all(ui: &mut egui::Ui, rows: &[NumericRow]) {
    let mut drafts = Vec::new();
    for key in rows.iter().filter_map(|row| row.key.as_xcp()) {
        let entry = calibration::entry(key);
        if !entry.draft.is_empty() && !drafts.iter().any(|(k, _)| *k == key) {
            drafts.push((key, entry.ready()));
        }
    }
    let ready = drafts.iter().filter(|(_, value)| value.is_some()).count();
    if ds::button(
        ui,
        ButtonKind::Secondary,
        &format!("Write all ({ready})"),
        ready > 0,
    )
    .on_hover_text("Write every new value of this table to the ECU, one after the other")
    .on_disabled_hover_text("Enter a new value first")
    .clicked()
    {
        for (key, value) in &drafts {
            if let Some(value) = value {
                calibration::write(key, *value);
            }
        }
        ui.ctx().request_repaint();
    }
    if ds::button(ui, ButtonKind::Quiet, "Discard all", !drafts.is_empty())
        .on_hover_text("Drop the new values of this table; the ECU keeps its values")
        .clicked()
    {
        calibration::set_drafts(
            drafts
                .iter()
                .map(|(key, _)| ((*key).clone(), String::new()))
                .collect(),
        );
    }
}

/// Undo and redo of new values, with the usual keys while no text field of
/// another widget uses them.
fn history_controls(ui: &mut egui::Ui) {
    for (redo, icon, label) in [
        (false, ToolbarIcon::Reset, "Undo"),
        (true, ToolbarIcon::Refresh, "Redo"),
    ] {
        let next = calibration::history_text(redo);
        let button = ds::bare_icon_button(ui, icon, label, next.is_some());
        let button = match &next {
            Some(text) => button.on_hover_text(format!(
                "{label}: {text}\nOnly new values change; nothing is written to the ECU"
            )),
            None => button.on_disabled_hover_text(format!("Nothing to {}", label.to_lowercase())),
        };
        if button.clicked() {
            calibration::step_history(redo);
        }
    }
}

/// Takes Undo and Redo keys; `None` if none was pressed.
fn history_key(input: &mut egui::InputState) -> Option<bool> {
    use egui::{Key, Modifiers};
    // Shift first: Ctrl+Z alone also matches Ctrl+Shift+Z.
    if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
        || input.consume_key(Modifiers::COMMAND, Key::Y)
    {
        Some(true)
    } else {
        input
            .consume_key(Modifiers::COMMAND, Key::Z)
            .then_some(false)
    }
}

/// The name, or the end that tells signals apart if it does not fit.
fn fitting_name<'a>(ui: &egui::Ui, name: &'a str) -> &'a str {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let full = ui
        .painter()
        .layout_no_wrap(name.to_owned(), font, egui::Color32::PLACEHOLDER)
        .size()
        .x;
    if full > ui.available_width() {
        telling_end(name)
    } else {
        name
    }
}

/// Source and clock facts of a row that are not needed at a glance.
fn details(row: &NumericRow, slots: &[DbcSlot]) -> String {
    let mut lines = vec![row.name.clone()];
    match slots
        .iter()
        .find(|slot| Some(slot.entry.id) == row.key.dbc_source())
    {
        Some(slot) => lines.push(format!("{} · {}", slot.entry.label, slot.scope.label())),
        None if row.key.dbc_source().is_none() => lines.push(row.key.source_label()),
        None => {}
    }
    if !row.bus.is_empty() {
        lines.push(row.bus.clone());
    }
    if let Some(left_out) = row.key.as_xcp().and_then(not_measured) {
        lines.push(format!("Not measured: {}", left_out.reason()));
    }
    if !row.raw.is_empty() {
        lines.push(format!("Raw {}", row.raw));
    }
    if let (Some(age), Some((timestamp, time))) = (row.age_s, row.timestamp) {
        lines.push(format!("Sample at {time:.6} s · age {age:.3} s"));
        lines.push(clock_text(timestamp));
    }
    lines.push("Drag to another display to move; hold Ctrl to copy".to_owned());
    lines.join("\n")
}

fn measurement_state(row: &NumericRow, slots: &[DbcSlot], measuring: bool) -> (StatusKind, String) {
    let missing = row
        .key
        .dbc_source()
        .is_some_and(|source| !slots.iter().any(|slot| slot.entry.id == source));
    if missing {
        return (StatusKind::Error, "Missing database".into());
    }
    if let Some(left_out) = row.key.as_xcp().and_then(not_measured) {
        if measuring {
            let kind = if left_out.chosen() {
                StatusKind::Info
            } else {
                StatusKind::Warning
            };
            return (kind, left_out.label().into());
        }
    }
    if row
        .timestamp
        .is_some_and(|(timestamp, _)| timestamp.quality == TimestampQuality::Discontinuous)
    {
        return (StatusKind::Warning, "Clock jump".into());
    }
    match row.freshness {
        // The heartbeat shows it, and the value says what is wrong with the
        // reading.
        Freshness::Fresh => (StatusKind::Neutral, String::new()),
        Freshness::Stale => (
            StatusKind::Warning,
            row.age_s.map_or_else(
                || "Stale".into(),
                |age| format!("Stale · {}", age_text(age)),
            ),
        ),
        Freshness::NoData if row.value == "no data" => (StatusKind::Neutral, String::new()),
        Freshness::NoData => (StatusKind::Neutral, "No data".into()),
        // After a stop that is expected; the flat heartbeat says it.
        Freshness::Unavailable if !measuring || row.value == "unavailable" => {
            (StatusKind::Neutral, String::new())
        }
        Freshness::Unavailable => (StatusKind::Warning, "Unavailable".into()),
    }
}

fn age_text(age_s: f64) -> String {
    if age_s < 60.0 {
        format!("{age_s:.0} s")
    } else {
        format!("{:.0} min", age_s / 60.0)
    }
}

fn row_menu(
    ui: &mut egui::Ui,
    row: &NumericRow,
    entry: Option<&Entry>,
    current: Option<RawValue>,
    actions: &mut Actions,
) {
    if let (Some(entry), Some(key)) = (entry, row.key.as_xcp()) {
        let start = entry.start.filter(|start| current != Some(*start));
        if ui
            .add_enabled(
                start.is_some() && entry.kind.is_some(),
                icon_button(ToolbarIcon::Reset, "Take start value"),
            )
            .on_hover_text("Enter the start value as new value; it is written only with Write")
            .clicked()
        {
            if let Some(start) = start {
                calibration::set_draft(key, start.to_string());
            }
            ui.close();
        }
        if ui
            .add_enabled(
                !entry.draft.is_empty(),
                icon_button(ToolbarIcon::Close, "Discard new value"),
            )
            .clicked()
        {
            calibration::set_draft(key, String::new());
            ui.close();
        }
        ui.separator();
    }
    if let Some((key, ecu)) = row.key.as_xcp().and_then(|key| Some((key, key.ecu()?))) {
        if ui
            .add(icon_button(ToolbarIcon::Edit, "Unit, conversion, texts…"))
            .clicked()
        {
            conversion_dialog::open(ecu.as_str(), key.name(), current);
            ui.close();
        }
        measurement_lists::add_menu(ui, ecu.as_str(), key.symbol());
    }
    if entry.is_none()
        && ui
            .add(icon_button(ToolbarIcon::Gauge, "Scale and thresholds…"))
            .on_hover_text("Range of the bar, and values that give a warning or an error")
            .clicked()
    {
        actions.scale = Some((row.key.clone(), row.name.clone()));
        ui.close();
    }
    if ui
        .add_enabled(row.valid, icon_button(ToolbarIcon::Copy, "Copy value"))
        .clicked()
    {
        ui.ctx().copy_text(row.value.clone());
        ui.close();
    }
    if ui
        .add_enabled(
            row.sample.is_some(),
            icon_button(ToolbarIcon::Reveal, "Inspect sample"),
        )
        .on_hover_text("Show the frame of this value in the Trace")
        .clicked()
    {
        actions.inspect = row.sample.map(|(id, _)| id);
        ui.close();
    }
    if ui
        .add(icon_button(ToolbarIcon::Delete, "Remove"))
        .on_hover_text("Remove this signal from the table")
        .clicked()
    {
        actions.removed.push(row.key.clone());
        ui.close();
    }
}

/// What a row of the Calibration Table has besides the measured value.
struct Editor<'a> {
    /// The New value field of this and of the next row.
    id: egui::Id,
    next: Option<egui::Id>,
    set: Option<&'a Compared>,
}

/// `editor` is set in a Calibration Table, `scale` in a Numeric Display: the
/// one the signal has of its own.
#[allow(clippy::too_many_arguments)]
fn show_row(
    ui: &mut egui::Ui,
    row: &NumericRow,
    slots: &[DbcSlot],
    measuring: bool,
    columns: &Columns,
    scale: Option<Option<ValueScale>>,
    editor: Option<Editor<'_>>,
    actions: &mut Actions,
) {
    let entry = editor.as_ref().map(|_| match row.key.as_xcp() {
        Some(key) => {
            if let Some(value) = row.exact.filter(|_| row.freshness == Freshness::Fresh) {
                calibration::observe(key, value);
            }
            calibration::entry(key)
        }
        None => Entry {
            kind: None,
            blocked: Some("Only ECU variables can be written".to_owned()),
            draft: String::new(),
            start: None,
            write: None,
            limits: None,
            conversion: None,
        },
    });
    // Parameters are written as raw values, so the exact one is shown.
    let value = match (editor.is_some(), row.exact) {
        (true, Some(exact)) => match row.value.split_once(" (") {
            Some((_, label)) => format!("{exact} ({label}"),
            None => exact.to_string(),
        },
        _ => row.value.clone(),
    };
    let physical = entry
        .as_ref()
        .and_then(|entry| entry.conversion.as_ref())
        .and_then(|conversion| physical_value(conversion, row.exact));
    let (measured, measured_text) = measurement_state(row, slots, measuring);
    // Why there is no value matters more than what could be written.
    let left_out = measuring && row.key.as_xcp().and_then(not_measured).is_some();
    let state = entry
        .as_ref()
        .filter(|_| !left_out)
        .and_then(|entry| calibration_state(entry, row))
        .unwrap_or_else(|| (measured, measured_text.clone()));
    let written = state.0 == StatusKind::Success;
    let current = row.valid && row.freshness == Freshness::Fresh;
    let passed = scale
        .flatten()
        .zip(row.number)
        .filter(|_| current)
        .and_then(|(scale, value)| scale.passed(value));
    ui.horizontal(|ui| {
        cell(ui, columns.name, false, |ui| {
            let name = ui
                .add(
                    egui::Label::new(fitting_name(ui, &row.name))
                        .truncate()
                        .selectable(false)
                        .sense(egui::Sense::click_and_drag()),
                )
                .on_hover_text(details(row, slots));
            if name.drag_started() {
                actions.dragged = Some(row.key.clone());
            }
            if name.double_clicked() && editor.is_none() {
                actions.inspect = row.sample.map(|(id, _)| id);
            }
            ds::context_menu(&name, |ui| {
                row_menu(ui, row, entry.as_ref(), row.exact, actions);
            });
        });
        cell(ui, columns.value, true, |ui| {
            let changed = entry
                .as_ref()
                .and_then(|entry| entry.start.filter(|_| row.exact.is_some()))
                .filter(|start| row.exact != Some(*start));
            let shown = if columns.unit > 0.0 || row.unit.is_empty() || !row.valid {
                value.clone()
            } else {
                format!("{value} {}", row.unit)
            };
            let mut styled = mono(&shown).strong();
            if !row.valid || row.freshness != Freshness::Fresh {
                styled = mono(&shown).weak();
            } else if changed.is_some() {
                styled = styled.color(StatusKind::Info.foreground(ui.visuals()));
            } else if let Some((kind, _)) = &passed {
                styled = styled.color(kind.foreground(ui.visuals()));
            }
            let mut hover = shown;
            if let Some((physical, _)) = &physical {
                hover.push_str(&format!(" = {physical}"));
            }
            if let Some(start) = changed {
                hover.push_str(&format!("\nChanged; the start value was {start}"));
            }
            text(ui, styled).on_hover_text(hover);
        });
        if columns.beat > 0.0 {
            cell(ui, columns.beat, false, |ui| {
                beat(ui, row, measured, measuring, &measured_text);
            });
        }
        if columns.physical > 0.0 {
            cell(ui, columns.physical, true, |ui| {
                if let Some((value, hover)) = &physical {
                    let mut styled = mono(value);
                    if !row.valid || row.freshness != Freshness::Fresh {
                        styled = styled.weak();
                    }
                    text(ui, styled).on_hover_text(format!("{value}\n{hover}"));
                }
            });
        }
        if columns.bar > 0.0 {
            cell(ui, columns.bar, false, |ui| {
                match scale.flatten().or_else(|| declared(&row.key, slots)) {
                    Some(scale) => {
                        value_scale::bar(ui, columns.bar, scale, row.number, current, &row.unit);
                    }
                    None => {
                        text(ui, egui::RichText::new("–").weak()).on_hover_text(
                            "Neither the database nor the project has a range for this signal. Set one with Scale and thresholds in its menu.",
                        );
                    }
                }
            });
        }
        if columns.unit > 0.0 {
            cell(ui, columns.unit, false, |ui| {
                text(ui, egui::RichText::new(&row.unit).weak())
            });
        }
        let set = editor.as_ref().and_then(|editor| editor.set);
        if let Some(set) = set.filter(|_| columns.set > 0.0) {
            cell(ui, columns.set, true, |ui| set_label(ui, set, ""));
        }
        if columns.raw > 0.0 {
            cell(ui, columns.raw, false, |ui| {
                text(ui, mono(&row.raw).weak()).on_hover_text(&row.raw)
            });
        }
        if let (Some(entry), Some(editor)) = (&entry, &editor) {
            if columns.edit > 0.0 {
                edit_cells(ui, row, entry, columns, editor.id, editor.next);
            }
            if columns.limit > 0.0 {
                limit_cells(ui, row, entry, columns);
            }
        }
        if columns.start > 0.0 {
            cell(ui, columns.start, true, |ui| {
                let start = entry.as_ref().and_then(|entry| entry.start);
                text(
                    ui,
                    mono(&start.map_or_else(String::new, |start| start.to_string())).weak(),
                );
            });
        }
        if columns.state > 0.0 {
            cell(ui, columns.state, false, |ui| {
                if columns.beat == 0.0 {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    beat(ui, row, state.0, measuring, &state.1);
                }
                // The value arrives, but is where it should not be.
                let shown = passed.as_ref().filter(|_| state.0 == StatusKind::Neutral);
                let shown = shown.unwrap_or(&state);
                if !shown.1.is_empty() {
                    state_label(ui, shown, written);
                }
            });
        }
        let menu = compact_icon(
            ui,
            ToolbarIcon::More,
            &format!("Actions for {}", row.name),
            "Actions",
        );
        egui::Popup::menu(&menu).show(|ui| {
            row_menu(ui, row, entry.as_ref(), row.exact, actions);
        });
    });
    if editor.is_some() && columns.state == 0.0 && state.0 != StatusKind::Neutral {
        state_label(ui, &state, written);
    }
    let set = editor.as_ref().and_then(|editor| editor.set);
    if let Some(set) = set.filter(|set| columns.set == 0.0 && set.differs()) {
        ui.horizontal(|ui| set_label(ui, set, "Set value "));
    }
}

/// The value in its unit and how it is calculated.
fn physical_value(
    conversion: &Result<Conversion, Unreadable>,
    stored: Option<RawValue>,
) -> Option<(String, String)> {
    match conversion {
        Ok(conversion) => Some((
            limits::physical_text(conversion, stored?),
            limits::formula(conversion),
        )),
        Err(Unreadable) => Some((
            "unreadable".to_owned(),
            "The conversion in the project metadata cannot be used".to_owned(),
        )),
    }
}

/// Value of the chosen parameter set and how it compares.
fn set_label(ui: &mut egui::Ui, set: &Compared, prefix: &str) {
    let (value, kind, hover) = set.text();
    let color = match kind {
        StatusKind::Neutral => ui.visuals().weak_text_color(),
        kind => kind.foreground(ui.visuals()),
    };
    text(ui, mono(&format!("{prefix}{value}")).color(color)).on_hover_text(hover);
}

/// What the heartbeat of a row says; `state` is the state of its value.
fn pulse(row: &NumericRow, state: StatusKind, measuring: bool) -> Pulse {
    let nothing_yet = row.freshness == Freshness::NoData && state == StatusKind::Neutral;
    if state == StatusKind::Error {
        Pulse::Bad
    } else if !measuring || nothing_yet {
        Pulse::Idle
    } else if row.freshness == Freshness::Fresh && row.valid {
        Pulse::Good
    } else {
        Pulse::Bad
    }
}

/// Shows whether samples arrive, also while the value stays the same.
fn beat(ui: &mut egui::Ui, row: &NumericRow, state: StatusKind, measuring: bool, reason: &str) {
    let id = ui.scope_id().with("heartbeat");
    let arrived = row.timestamp.map(|(_, time)| time.to_bits());
    let pulse = pulse(row, state, measuring);
    let label = match pulse {
        Pulse::Good => "Values arrive",
        Pulse::Bad if !reason.is_empty() => reason,
        Pulse::Bad => "No usable value",
        Pulse::Idle if !measuring => "Not measuring",
        Pulse::Idle => "No value yet",
    };
    let hover = match row.age_s {
        Some(age) if measuring => format!("{label}\nLast value {age:.1} s ago"),
        _ => label.to_owned(),
    };
    heartbeat::heartbeat(ui, id, arrived, pulse, label).on_hover_text(hover);
}

fn state_label(ui: &mut egui::Ui, (kind, label): &(StatusKind, String), written: bool) {
    let color = match kind {
        StatusKind::Neutral => ui.visuals().weak_text_color(),
        kind => kind.foreground(ui.visuals()),
    };
    let shown = text(ui, egui::RichText::new(label).color(color));
    if written {
        // REQ-CAL-015: a verified write is no permanent storage.
        shown.on_hover_text(
            "The ECU returned the written value. It is in the ECU's working memory and is lost on a reset.",
        );
    } else {
        shown.on_hover_text(label);
    }
}

/// What the State column says about writing a parameter; `None` leaves it to
/// the state of the measured value.
fn calibration_state(entry: &Entry, row: &NumericRow) -> Option<(StatusKind, String)> {
    let problem = match (entry.kind, entry.parsed()) {
        (Some(kind), Some(Err(error))) => {
            let conversion = entry.conversion.as_ref().and_then(|own| own.as_ref().ok());
            let reason = conversion.and_then(|own| limits::no_stored(own, &entry.draft));
            Some(reason.map_or_else(|| parse_error_text(kind, error), str::to_owned))
        }
        _ => None,
    };
    if let Some(problem) = problem {
        return Some((StatusKind::Error, problem));
    }
    let limits = entry.limit_problem().or_else(|| {
        let unreadable = entry.limits.filter(Result::is_err)?;
        limits::refusal(Some(unreadable), RawValue::Unsigned(0))
    });
    if let Some(problem) = limits {
        return Some((StatusKind::Error, problem));
    }
    if let Some((value, state)) = entry.write {
        let kind = match state {
            WriteState::Queued | WriteState::Writing => StatusKind::Info,
            WriteState::Verified => StatusKind::Success,
            WriteState::Unread | WriteState::NotSent(_) => StatusKind::Warning,
            WriteState::Differs(_)
            | WriteState::Moved
            | WriteState::Rejected(_)
            | WriteState::Unknown => StatusKind::Error,
        };
        return Some((kind, calibration::state_text(value, state)));
    }
    if let Some(reason) = &entry.blocked {
        return Some((StatusKind::Neutral, reason.clone()));
    }
    if !entry.draft.is_empty() {
        return Some((StatusKind::Info, "Not written yet".to_owned()));
    }
    (row.freshness == Freshness::Fresh && row.valid).then(|| (StatusKind::Neutral, String::new()))
}

/// Why a new value cannot be used, with what is allowed instead.
fn parse_error_text(kind: ScalarType, error: ParseError) -> String {
    match (error, kind.integer_range()) {
        (_, None) if kind == ScalarType::Bool => "Enter 0 or 1".to_owned(),
        (ParseError::OutOfRange, Some((min, max))) => format!("Allowed: {min} to {max}"),
        (ParseError::OutOfRange, None) => "Too large for this variable".to_owned(),
        (_, Some(_)) => "Whole numbers or 0x… only".to_owned(),
        (_, None) => "Not a number".to_owned(),
    }
}

fn edit_cells(
    ui: &mut egui::Ui,
    row: &NumericRow,
    entry: &Entry,
    columns: &Columns,
    id: egui::Id,
    next: Option<egui::Id>,
) {
    let Some((key, kind)) = row.key.as_xcp().zip(entry.kind) else {
        // Before the first measurement it is not known whether it is writable.
        let label = if entry.blocked.as_deref() == Some(calibration::NOT_MEASURED) {
            "No value"
        } else {
            "Read-only"
        };
        cell(ui, columns.edit, false, |ui| {
            let response = text(ui, egui::RichText::new(label).weak());
            if let Some(reason) = &entry.blocked {
                response.on_hover_text(reason);
            }
        });
        if columns.edit_physical > 0.0 {
            cell(ui, columns.edit_physical, false, |_| {});
        }
        cell(ui, columns.write, false, |_| {});
        return;
    };
    let choice = if row.texts.is_empty() {
        0.0
    } else {
        columns.choice
    };
    let mut chosen = None;
    let mut draft = entry.draft.clone();
    let mut write = false;
    let mut history = None;
    let mut left = false;
    cell(ui, columns.edit, false, |ui| {
        if ui.memory(|memory| memory.has_focus(id)) {
            // Take the keys before the text field moves its cursor with them.
            let by = ui.input_mut(|input| {
                write = input.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter);
                history = history_key(input);
                [
                    (egui::Key::ArrowUp, 1),
                    (egui::Key::ArrowDown, -1),
                    (egui::Key::PageUp, 10),
                    (egui::Key::PageDown, -10),
                ]
                .into_iter()
                .find(|(key, _)| input.consume_key(egui::Modifiers::NONE, *key))
                .map(|(_, by)| by)
            });
            if let Some(stepped) = by.and_then(|by| calibration::step(kind, &draft, row.exact, by))
            {
                draft = stepped;
            }
        }
        if matches!(entry.parsed(), Some(Err(_))) || entry.limit_problem().is_some() {
            ds::mark_invalid(ui);
        }
        let hint = row
            .exact
            .map_or_else(String::new, |value| value.to_string());
        let mut help = "Enter keeps the new value and goes to the next row\nCtrl+Enter writes it to the ECU\nArrow and Page keys change it in steps · Esc discards it".to_owned();
        if let Some(Ok(range)) = entry.limits {
            help = format!("{}\n{help}", limits::text(range));
        }
        ui.spacing_mut().item_spacing.x = 4.0;
        let new = entry.parsed().and_then(Result::ok);
        if let Some((value, text)) = new.and_then(|new| Some((new, text_of(&row.texts, new)?))) {
            help = format!("New value: {value} ({text})\n{help}");
        }
        let edit = ui
            .add(
                ds::line_edit(&mut draft)
                    .id(id)
                    .font(TypographyRole::MonoMd.font())
                    .hint_text(hint)
                    .char_limit(calibration::MAX_DRAFT_BYTES)
                    // In line with the others, if there is room for that.
                    .desired_width(if choice > 0.0 || columns.choice > CHOICE_BUTTON {
                        // Without the choice and the gap before it.
                        columns.edit - columns.choice - 4.0 - 2.0 * FIELD_MARGIN
                    } else {
                        f32::INFINITY
                    }),
            )
            .on_hover_text(help);
        if choice > 0.0 {
            chosen = text_choice(ui, row, entry, kind, choice);
        }
        let name = format!("New value of {}", row.name);
        edit.clone().accessible_name(name);
        left = edit.lost_focus();
        if edit.lost_focus() {
            if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                draft.clear();
            } else if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                if let Some(next) = next {
                    ui.memory_mut(|memory| memory.request_focus(next));
                }
            }
        }
    });
    if let Some(redo) = history {
        calibration::step_history(redo);
    } else if draft != entry.draft {
        calibration::type_draft(key, draft);
    }
    if let Some(value) = chosen {
        calibration::set_draft(key, value.to_string());
    }
    if left {
        calibration::typing_ended();
    }
    if columns.edit_physical > 0.0 {
        cell(ui, columns.edit_physical, false, |ui| {
            physical_field(ui, row, entry, key, kind);
        });
    }
    // The value may have changed in this frame.
    let ready = calibration::entry(key).ready();
    cell(ui, columns.write, false, |ui| {
        let button = ui
            .add_enabled(ready.is_some(), egui::Button::new("Write").small())
            .on_hover_text("Write this value to the ECU and read it back")
            .on_disabled_hover_text(match &entry.blocked {
                Some(reason) => reason.as_str(),
                None if entry.writing() => "The last value is still being written",
                None => "Enter a new value first",
            });
        button
            .clone()
            .accessible_name(format!("Write {}", row.name));
        write |= button.clicked();
    });
    if let Some(value) = ready.filter(|_| write) {
        calibration::write(key, value);
        ui.ctx().request_repaint();
    }
}

/// The texts a new value can be chosen from, with their stored values.
fn choices(entry: &Entry, texts: &[DbcValueEntry], kind: ScalarType) -> Vec<Choice> {
    let choice = |text: &DbcValueEntry| {
        // Not every text needs to be a value of this type.
        let value = kind.parse(&text.raw.to_string()).ok()?;
        Some(Choice {
            value,
            text: format!("{} ({})", text.raw, text.label),
            refused: limits::refusal(entry.limits, value),
        })
    };
    texts.iter().filter_map(choice).collect()
}

struct Choice {
    value: RawValue,
    text: String,
    /// Why the limits forbid the value.
    refused: Option<String>,
}

/// Lets the user choose a text; returns the stored value it stands for.
fn text_choice(
    ui: &mut egui::Ui,
    row: &NumericRow,
    entry: &Entry,
    kind: ScalarType,
    width: f32,
) -> Option<RawValue> {
    let new = entry.parsed().and_then(Result::ok);
    let shown = match new {
        _ if width <= CHOICE_BUTTON => String::new(),
        // A typed value need not have a text.
        Some(new) => text_of(&row.texts, new).unwrap_or("Other value").to_owned(),
        None => "Choose".to_owned(),
    };
    let mut chosen = None;
    let button = egui::ComboBox::from_id_salt("text")
        .width(width)
        .selected_text(shown)
        .truncate()
        .show_ui(ui, |ui| {
            for choice in choices(entry, &row.texts, kind) {
                let selected = new == Some(choice.value);
                let item = ui.add_enabled(
                    choice.refused.is_none(),
                    egui::Button::selectable(selected, &choice.text),
                );
                if item
                    .on_disabled_hover_text(choice.refused.unwrap_or_default())
                    .clicked()
                {
                    chosen = Some(choice.value);
                }
            }
        })
        .response
        .on_hover_text("Choose the new value by its text. It is written only with Write.");
    button.accessible_name(format!("Text of the new value of {}", row.name));
    chosen
}

/// Field for a new value in its unit. It becomes the nearest stored value,
/// which the field then shows in its unit again.
fn physical_field(
    ui: &mut egui::Ui,
    row: &NumericRow,
    entry: &Entry,
    key: &XcpSignalKey,
    kind: ScalarType,
) {
    let conversion = match &entry.conversion {
        Some(Ok(conversion)) if !conversion.is_identity() => conversion,
        _ => return,
    };
    let number = |value: RawValue| limits::physical_number(conversion, value);
    let draft = entry.parsed().and_then(Result::ok);
    let draft = draft.map_or_else(String::new, |value| {
        // Not finite outside a table.
        Some(number(value))
            .filter(|text| text.parse::<f64>().is_ok())
            .unwrap_or_default()
    });
    let hint = row.exact.map_or_else(String::new, number);
    let hover = format!(
        "New value{}. The nearest stored value is entered; it is written only with Write.\n{}",
        match conversion.unit.as_str() {
            "" => String::new(),
            unit => format!(" in {unit}"),
        },
        limits::formula(conversion)
    );
    let name = format!("New physical value of {}", row.name);
    if let Some(value) = limit_field(ui, &name, &draft, &hint, &hover) {
        let text = value.map_or_else(String::new, |value| {
            limits::stored_text(conversion, kind, value)
        });
        calibration::set_draft(key, text);
    }
}

/// Fills missing conversions, texts and, in a Calibration Table, limits of the
/// shown variables from the A2L file.
fn facts_from_a2l(ui: &mut egui::Ui, place: egui::Id, rows: &[NumericRow], calibration: bool) {
    if from_a2l::busy() {
        ui.spinner();
        ui.small("Reading A2L…");
        return;
    }
    let targets: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let key = row.key.as_xcp()?;
            Some((key.ecu()?.as_str().to_owned(), key.name().to_owned()))
        })
        .collect();
    let hover = if calibration {
        "Take missing limits, units, conversions and texts from the A2L file of the ECU. Your own entries stay."
    } else {
        "Take missing units, conversions and texts from the A2L file of the ECU. Your own entries stay."
    };
    // Not a second line of buttons in a small display.
    let button = if !calibration && ui.available_size_before_wrap().x < 100.0 {
        compact_icon(ui, ToolbarIcon::Refresh, "From A2L", "From A2L")
    } else {
        ui.add_enabled(
            !targets.is_empty(),
            icon_button(ToolbarIcon::Refresh, "From A2L"),
        )
    };
    if button
        .on_hover_text(hover)
        .on_disabled_hover_text("Add parameters first")
        .clicked()
    {
        from_a2l::request(place, targets, calibration);
    }
}

/// Fields for the allowed range of a parameter. A change is stored in the
/// project when the field is left.
fn limit_cells(ui: &mut egui::Ui, row: &NumericRow, entry: &Entry, columns: &Columns) {
    let ecu = row.key.as_xcp().and_then(|key| Some((key, key.ecu()?)));
    let range = entry.limits.and_then(Result::ok).unwrap_or_default();
    for (label, side) in [("Minimum", range.min), ("Maximum", range.max)] {
        cell(ui, columns.limit, false, |ui| {
            let Some((key, ecu)) = ecu else {
                return;
            };
            let stored = side.map_or_else(String::new, |value| value.to_string());
            let hover = "Values outside the limits are not written. Saved with the project.";
            let name = format!("{label} of {}", row.name);
            if let Some(value) = limit_field(ui, &name, &stored, "none", hover) {
                let changed = if label == "Minimum" {
                    Limits {
                        min: value,
                        ..range
                    }
                } else {
                    Limits {
                        max: value,
                        ..range
                    }
                };
                limits::request(ecu.as_str(), key.name(), changed);
                ui.ctx().request_repaint();
            }
        });
    }
}

/// A number that may be empty. Returns the new value once it is entered; an
/// unusable text or Esc keeps the stored one.
pub(crate) fn limit_field(
    ui: &mut egui::Ui,
    name: &str,
    stored: &str,
    hint: &str,
    hover: &str,
) -> Option<Option<f64>> {
    let id = ui.make_persistent_id(name);
    let mut text = ui
        .data(|data| data.get_temp::<String>(id))
        .unwrap_or_else(|| stored.to_owned());
    let parsed = limits::parse(&text);
    let edit = ui
        .scope(|ui| {
            if parsed.is_err() {
                ds::mark_invalid(ui);
            }
            ui.add(
                ds::line_edit(&mut text)
                    .font(TypographyRole::MonoMd.font())
                    .hint_text(hint)
                    .char_limit(32)
                    .desired_width(f32::INFINITY),
            )
        })
        .inner
        .on_hover_text(hover);
    edit.clone().accessible_name(name.to_owned());
    if edit.has_focus() {
        ui.data_mut(|data| data.insert_temp(id, text));
        return None;
    }
    if !edit.lost_focus() {
        return None;
    }
    ui.data_mut(|data| data.remove_temp::<String>(id));
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) || text.trim() == stored {
        return None;
    }
    limits::parse(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::scalar::Width;

    #[test]
    fn refused_input_says_what_is_allowed() {
        let kind = ScalarType::Unsigned(Width::One);
        let text = |input: &str| parse_error_text(kind, kind.parse(input).unwrap_err());
        assert_eq!(text("256"), "Allowed: 0 to 255");
        assert_eq!(text("1.5"), "Whole numbers or 0x… only");
        assert_eq!(
            parse_error_text(ScalarType::Bool, ParseError::Syntax),
            "Enter 0 or 1"
        );
    }

    #[test]
    fn unconverted_integers_have_no_decimals() {
        let valid = |raw, physical| MeasurementReading::Valid {
            raw: Some(raw),
            physical,
        };
        let raw = MeasurementScalar::Unsigned(800);
        assert_eq!(
            whole_number(valid(raw, MeasurementScalar::Float(800.0))).as_deref(),
            Some("800")
        );
        assert_eq!(
            whole_number(valid(raw, MeasurementScalar::Float(80.0))),
            None
        );
        let float = MeasurementScalar::Float32Bits(1.0_f32.to_bits());
        assert_eq!(
            whole_number(valid(float, MeasurementScalar::Float(1.0))),
            None
        );
    }

    pub(super) fn sample_row() -> NumericRow {
        NumericRow {
            key: canexus_core::measurement::MeasurementObjectKey::dbc(
                canexus_core::dbc::DbcSourceId::new(1),
                canexus_core::can::CanId::standard(1).unwrap(),
                "S".into(),
            ),
            name: "S".into(),
            bus: String::new(),
            value: "1".into(),
            named: false,
            texts: Vec::new(),
            unit: String::new(),
            number: Some(1.0),
            raw: "1".into(),
            exact: Some(RawValue::Unsigned(1)),
            freshness: Freshness::Fresh,
            valid: true,
            age_s: None,
            sample: None,
            timestamp: None,
        }
    }

    #[test]
    fn the_heartbeat_is_red_only_for_trouble_during_a_measurement() {
        let of = |freshness, valid, value: &str, measuring| {
            let row = NumericRow {
                freshness,
                valid,
                value: value.into(),
                ..sample_row()
            };
            pulse(&row, StatusKind::Neutral, measuring)
        };
        assert_eq!(of(Freshness::Fresh, true, "1", true), Pulse::Good);
        assert_eq!(of(Freshness::Fresh, false, "invalid", true), Pulse::Bad);
        assert_eq!(of(Freshness::Stale, true, "1", true), Pulse::Bad);
        assert_eq!(of(Freshness::Unavailable, false, "1", true), Pulse::Bad);
        // Nothing arrived yet, or nothing is expected.
        assert_eq!(of(Freshness::NoData, false, "no data", true), Pulse::Idle);
        for freshness in [Freshness::Fresh, Freshness::Stale, Freshness::Unavailable] {
            assert_eq!(of(freshness, true, "1", false), Pulse::Idle);
        }
        // A missing database is a problem at any time.
        assert_eq!(pulse(&sample_row(), StatusKind::Error, false), Pulse::Bad);
    }

    #[test]
    fn only_possible_values_can_be_chosen_by_text() {
        use canexus_core::xcp::scalar::Width;
        let texts = [(-1, "Fault"), (0, "Off"), (1, "On"), (300, "Test")].map(|(raw, label)| {
            DbcValueEntry {
                raw,
                label: label.into(),
            }
        });
        let entry = Entry {
            kind: Some(ScalarType::Unsigned(Width::One)),
            blocked: None,
            draft: "0x1".into(),
            start: None,
            write: None,
            limits: Some(Ok(Limits {
                min: Some(1.0),
                max: None,
            })),
            conversion: None,
        };
        let found = choices(&entry, &texts, ScalarType::Unsigned(Width::One));
        let found: Vec<_> = found
            .iter()
            .map(|choice| (choice.text.as_str(), choice.refused.is_some()))
            .collect();
        assert_eq!(found, [("0 (Off)", true), ("1 (On)", false)]);
        let new = entry.parsed().unwrap().unwrap();
        assert_eq!(text_of(&texts, new), Some("On"));
        assert_eq!(text_of(&texts, RawValue::Unsigned(u64::MAX)), None);
        assert_eq!(text_of(&texts, RawValue::Bool(false)), Some("Off"));
        let bools = choices(&entry, &texts, ScalarType::Bool);
        assert_eq!(bools.len(), 2);
    }

    #[test]
    fn the_calibration_table_shows_no_unit_beside_a_stored_value() {
        use canexus_core::measurement::xcp::XcpSignalKey;
        let row = |name: &str| {
            let key = XcpSignalKey::new(
                "a.elf".into(),
                Some(canexus_core::xcp::sessions::EcuKey::new("e").unwrap()),
                canexus_core::event::ChannelId::new(0),
                canexus_core::can::CanId::standard(1).unwrap(),
                canexus_core::can::CanId::standard(2).unwrap(),
                canexus_core::xcp::metadata::SymbolKey {
                    root: name.into(),
                    unit: Some("a.c".into()),
                    scope: Some(Vec::new()),
                    steps: Vec::new(),
                },
            );
            NumericRow {
                key: canexus_core::measurement::MeasurementObjectKey::Xcp(key.unwrap()),
                unit: "V".into(),
                ..sample_row()
            }
        };
        limits::set_for_test("[metadata.\"scaled\"]\nfactor = 0.1\nunit = \"V\"\n", "e");
        let mut rows = [row("scaled"), row("other"), sample_row()];
        rows[2].unit = "rpm".into();
        stored_units(&mut rows);
        assert_eq!(
            rows.each_ref().map(|row| row.unit.as_str()),
            ["", "V", "rpm"]
        );
    }

    #[test]
    fn a_draft_error_is_shown_before_an_older_write_result() {
        let row = sample_row();
        let mut entry = Entry {
            kind: Some(ScalarType::Unsigned(Width::One)),
            blocked: None,
            draft: "300".into(),
            start: None,
            write: Some((RawValue::Unsigned(2), WriteState::Rejected(0x22))),
            limits: None,
            conversion: None,
        };
        assert_eq!(
            calibration_state(&entry, &row).unwrap().1,
            "Allowed: 0 to 255"
        );
        entry.draft = "2".into();
        let (kind, text) = calibration_state(&entry, &row).unwrap();
        assert_eq!(kind, StatusKind::Error);
        assert_eq!(text, "ECU refused: value out of range (0x22)");
        entry.write = None;
        assert_eq!(
            calibration_state(&entry, &row).unwrap().1,
            "Not written yet"
        );
        // A physical value that a table does not have.
        let gears = "[metadata.g]\ntable = [[1, 3.5], [2, 2]]\ninterpolate = false\n";
        limits::set_for_test(gears, "e");
        entry.conversion = limits::conversion_of_path("e", "g");
        let conversion = entry.conversion.clone().unwrap().unwrap();
        entry.draft = limits::stored_text(&conversion, entry.kind.unwrap(), 3.0);
        assert_eq!(
            calibration_state(&entry, &row).unwrap().1,
            "The table has no such value"
        );
    }
}
