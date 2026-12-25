//! Parameter sets in the Calibration Table: choose one to compare with, enter
//! its values as new values, or save the current ECU values as a set.

use std::{collections::BTreeMap, sync::Arc};

use canexus_core::xcp::scalar::RawValue;
use canexus_project::xcp_dataset::{ParameterSet, MAX_NAME_BYTES};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use crate::{
    project_pages::{
        calibration, page_file_name,
        parameter_sets::{self, Request, Values},
    },
    signal_store::Freshness,
    toolbar_icons::{icon_button, ToolbarIcon},
};

use super::NumericRow;

/// Longest set name shown on the toolbar button.
const SHOWN_NAME_CHARS: usize = 24;

#[derive(Clone)]
struct Form {
    name: String,
    ecu: String,
    focused: bool,
}

#[derive(Clone)]
enum Dialog {
    Save(Form),
    Update(String),
    Delete(String),
}

/// What one table compares with; not saved.
#[derive(Clone, Default)]
struct Memory {
    chosen: Option<String>,
    only_differences: bool,
    dialog: Option<Dialog>,
}

/// A row of the table compared with the chosen set.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Compared {
    /// The set has no value for this parameter, or belongs to another ECU.
    Missing,
    /// The value cannot be used for the parameter as it is now, and why.
    Unusable(String, String),
    /// The ECU value or the type of the parameter is not known.
    Unknown(String, Option<RawValue>),
    Same(RawValue),
    Differs(RawValue),
}

impl Compared {
    fn new(set: &ParameterSet, row: &NumericRow) -> Self {
        let Some((entry, key)) = row.key.as_xcp().and_then(|key| {
            let same_ecu = key.ecu().is_some_and(|ecu| ecu.as_str() == set.ecu);
            let entry = set.values.get(key.name()).filter(|_| same_ecu)?;
            Some((entry, key))
        }) else {
            return Self::Missing;
        };
        let text = entry.number.to_string();
        let Some(kind) = calibration::entry(key).kind else {
            return Self::Unknown(text, None);
        };
        match (parameter_sets::usable(entry, kind), row.exact) {
            (Err(reason), _) => Self::Unusable(text, reason),
            (Ok(value), None) => Self::Unknown(value.to_string(), Some(value)),
            (Ok(value), Some(now)) if now == value => Self::Same(value),
            (Ok(value), Some(_)) => Self::Differs(value),
        }
    }

    /// Text of the Set column with its meaning; not by color alone.
    pub(super) fn text(&self) -> (String, StatusKind, String) {
        match self {
            Self::Missing => (
                String::new(),
                StatusKind::Neutral,
                "Not in this parameter set".into(),
            ),
            Self::Unusable(text, reason) => {
                (format!("! {text}"), StatusKind::Warning, reason.clone())
            }
            Self::Unknown(text, _) => (
                text.clone(),
                StatusKind::Neutral,
                "Not compared: the ECU value is not known".into(),
            ),
            Self::Same(value) => (
                value.to_string(),
                StatusKind::Neutral,
                "Same as the ECU value".into(),
            ),
            Self::Differs(value) => (
                format!("≠ {value}"),
                StatusKind::Info,
                "Differs from the ECU value".into(),
            ),
        }
    }

    pub(super) fn differs(&self) -> bool {
        matches!(self, Self::Differs(_) | Self::Unusable(..))
    }

    /// Value to enter as new value, unless the ECU has it already.
    fn offered(&self) -> Option<RawValue> {
        match self {
            Self::Differs(value) | Self::Unknown(_, Some(value)) => Some(*value),
            _ => None,
        }
    }
}

/// Current ECU values of the table's parameters, by ECU, and how many
/// parameters have none that can be saved.
#[derive(Default)]
struct Current {
    values: BTreeMap<String, Values>,
    left_out: BTreeMap<String, usize>,
}

impl Current {
    fn new(rows: &[NumericRow], measuring: bool) -> Self {
        let mut current = Self::default();
        let mut seen: Vec<&canexus_core::measurement::xcp::XcpSignalKey> = Vec::new();
        for row in rows {
            let Some((key, ecu)) = row.key.as_xcp().and_then(|key| Some((key, key.ecu()?))) else {
                continue;
            };
            if seen.contains(&key) {
                continue;
            }
            let ecu = ecu.as_str();
            let twin = seen.iter().any(|known| {
                known.name() == key.name() && known.ecu().is_some_and(|known| known.as_str() == ecu)
            });
            seen.push(key);
            let left_out = current.left_out.entry(ecu.to_owned()).or_default();
            let values = current.values.entry(ecu.to_owned()).or_default();
            if twin {
                // Two variables of different files with the same path: the
                // set could not tell them apart.
                *left_out += 1 + usize::from(values.remove(key.name()).is_some());
                continue;
            }
            let entry = calibration::entry(key);
            let value = row
                .exact
                .filter(|_| measuring && row.freshness == Freshness::Fresh);
            match entry.kind.zip(value).filter(|_| entry.blocked.is_none()) {
                Some(value) => {
                    values.insert(key.name().to_owned(), value);
                }
                None => *left_out += 1,
            }
        }
        current.values.retain(|_, values| !values.is_empty());
        current
    }
}

/// The parameter set part of one table while it is drawn.
pub(super) struct Sets {
    id: egui::Id,
    memory: Memory,
    all: Vec<Arc<ParameterSet>>,
    current: Current,
    /// Comparison of each row; empty without a chosen set.
    pub(super) compared: Vec<Compared>,
}

impl Sets {
    pub(super) fn new(ui: &egui::Ui, rows: &[NumericRow], measuring: bool) -> Self {
        let id = ui.scope_id().with("parameter-sets");
        let mut sets = Self {
            id,
            memory: ui
                .data(|data| data.get_temp::<Memory>(id))
                .unwrap_or_default(),
            all: parameter_sets::all(),
            current: Current::new(rows, measuring),
            compared: Vec::new(),
        };
        if let Some(set) = sets.chosen() {
            sets.compared = rows.iter().map(|row| Compared::new(&set, row)).collect();
        }
        sets
    }

    fn chosen(&self) -> Option<Arc<ParameterSet>> {
        let id = self.memory.chosen.as_ref()?;
        self.all.iter().find(|set| set.id == *id).cloned()
    }

    /// Whether the row at `index` is shown.
    pub(super) fn shows(&self, index: usize) -> bool {
        !self.memory.only_differences || self.compared.get(index).is_none_or(Compared::differs)
    }

    /// The menu in the toolbar of the table.
    pub(super) fn menu(&mut self, ui: &mut egui::Ui) {
        let chosen = self.chosen();
        let label = chosen.as_ref().map_or_else(
            || "Parameter sets".to_owned(),
            |set| format!("Set: {}", shortened(&set.name)),
        );
        let several_ecus = self.all.iter().any(|set| set.ecu != self.all[0].ecu);
        let menu = ds::menu(ui, &label, |ui| {
            if self.all.is_empty() {
                ui.weak("No parameter sets yet");
            } else {
                if ui
                    .selectable_label(chosen.is_none(), "No comparison")
                    .clicked()
                {
                    self.memory.chosen = None;
                    ui.close();
                }
                egui::ScrollArea::vertical()
                    .max_height(280.0)
                    .show(ui, |ui| {
                        for set in &self.all {
                            let name = if several_ecus {
                                format!("{} · {}", set.name, set.ecu)
                            } else {
                                set.name.clone()
                            };
                            let selected = chosen.as_ref().is_some_and(|c| c.id == set.id);
                            if ui
                                .selectable_label(selected, name)
                                .on_hover_text(format!(
                                    "{} {}\nCompare with the ECU",
                                    counted(set.values.len(), "of", "of"),
                                    set.ecu
                                ))
                                .clicked()
                            {
                                self.memory.chosen = Some(set.id.clone());
                                ui.close();
                            }
                        }
                    });
            }
            ui.separator();
            let first = self.current.values.keys().next();
            if ui
                .add_enabled(
                    first.is_some(),
                    icon_button(ToolbarIcon::Save, "Save ECU values as set…"),
                )
                .on_disabled_hover_text(
                    "Start the measurement first: a set is made of current ECU values",
                )
                .clicked()
            {
                self.memory.dialog = first.map(|ecu| {
                    Dialog::Save(Form {
                        name: String::new(),
                        ecu: ecu.clone(),
                        focused: false,
                    })
                });
                ui.close();
            }
            let Some(set) = &chosen else {
                return;
            };
            if ui
                .add_enabled(
                    self.current.values.contains_key(&set.ecu),
                    icon_button(
                        ToolbarIcon::Refresh,
                        format!("Update “{}”…", shortened(&set.name)),
                    ),
                )
                .on_hover_text("Replace the values of this set by the current ECU values")
                .on_disabled_hover_text(
                    "Start the measurement first: a set is made of current ECU values",
                )
                .clicked()
            {
                self.memory.dialog = Some(Dialog::Update(set.id.clone()));
                ui.close();
            }
            if ui
                .add(icon_button(
                    ToolbarIcon::Delete,
                    format!("Delete “{}”…", shortened(&set.name)),
                ))
                .clicked()
            {
                self.memory.dialog = Some(Dialog::Delete(set.id.clone()));
                ui.close();
            }
        });
        menu.response.on_hover_text(match &chosen {
            Some(set) => format!("{} is compared with the ECU", set.name),
            None => "Save the ECU values of this table, or compare them with saved ones".into(),
        });
    }

    /// Result of the comparison and what can be done with it.
    pub(super) fn summary(&mut self, ui: &mut egui::Ui, rows: &[NumericRow]) {
        if let Some(problem) = parameter_sets::problem() {
            ds::status(ui, StatusKind::Error, &problem);
        }
        let Some(set) = self.chosen() else {
            return;
        };
        let count =
            |wanted: fn(&Compared) -> bool| self.compared.iter().filter(|c| wanted(c)).count();
        let differ = count(|c| matches!(c, Compared::Differs(_)));
        let same = count(|c| matches!(c, Compared::Same(_)));
        let unusable = count(|c| matches!(c, Compared::Unusable(..)));
        let unknown = count(|c| matches!(c, Compared::Unknown(..)));
        let missing = count(|c| *c == Compared::Missing);
        let absent: Vec<_> = set
            .values
            .keys()
            .filter(|path| {
                !rows.iter().filter_map(|row| row.key.as_xcp()).any(|key| {
                    key.name() == path.as_str()
                        && key.ecu().is_some_and(|ecu| ecu.as_str() == set.ecu)
                })
            })
            .map(String::as_str)
            .collect();
        let offered: Vec<_> = rows
            .iter()
            .zip(&self.compared)
            .filter_map(|(row, compared)| {
                let key = row.key.as_xcp()?;
                let text = compared.offered()?.to_string();
                (calibration::entry(key).draft != text).then(|| (key.clone(), text))
            })
            .collect();
        ui.horizontal_wrapped(|ui| {
            // Before the texts, so their changing width moves no control.
            if ds::button(
                ui,
                ButtonKind::Secondary,
                &format!("Enter as new values ({})", offered.len()),
                !offered.is_empty(),
            )
            .on_hover_text(
                "Take the differing values of the set as new values; nothing is written before Write",
            )
            .on_disabled_hover_text("Every usable value of the set is in the ECU or entered already")
            .clicked()
            {
                calibration::set_drafts(offered);
            }
            ds::checkbox(ui, &mut self.memory.only_differences, "Only differences");
            let (kind, text) = if differ + unusable > 0 {
                let verb = if differ == 1 { "differs" } else { "differ" };
                (StatusKind::Info, format!("{differ} {verb} from the ECU"))
            } else if same > 0 && unknown == 0 {
                (StatusKind::Success, "Same as the ECU".to_owned())
            } else {
                (StatusKind::Neutral, "Not compared yet".to_owned())
            };
            ds::status(ui, kind, &text);
            for (count, text, hover) in [
                (
                    if differ + unusable + unknown > 0 { same } else { 0 },
                    "same",
                    "These parameters have the value of the set",
                ),
                (
                    unusable,
                    "unusable",
                    "The parameter has another type now, or the value does not fit",
                ),
                (unknown, "not compared", "The ECU value is not known"),
                (
                    missing,
                    "not in the set",
                    "Update the set to add these parameters",
                ),
            ] {
                if count > 0 {
                    ui.weak(format!("{count} {text}")).on_hover_text(hover);
                }
            }
            if !absent.is_empty() {
                ui.weak(format!("{} not in this table", absent.len()))
                    .on_hover_text(listed(&absent));
            }
        });
    }

    /// Draws an open dialog and keeps the choices of the table.
    pub(super) fn finish(mut self, ui: &egui::Ui) {
        if let Some(dialog) = self.memory.dialog.take() {
            self.memory.dialog = self.dialog(ui, dialog);
        }
        ui.data_mut(|data| data.insert_temp(self.id, self.memory));
    }

    /// Returns the dialog while it stays open.
    fn dialog(&mut self, ui: &egui::Ui, dialog: Dialog) -> Option<Dialog> {
        let id = self.id.with("dialog");
        match dialog {
            Dialog::Save(form) => self.save_dialog(ui, id, form),
            Dialog::Update(set) => {
                let known = self.all.iter().find(|known| known.id == set)?.clone();
                let values = self.current.values.get(&known.ecu).cloned();
                let left_out = self.current.left_out.get(&known.ecu).copied().unwrap_or(0);
                let text = match &values {
                    Some(values) => {
                        let kept = known.values.keys().filter(|p| !values.contains_key(*p));
                        let kept = match kept.count() {
                            0 => String::new(),
                            kept => {
                                format!(
                                    " {} the value of the set.",
                                    counted_verb(kept, "keeps", "keep")
                                )
                            }
                        };
                        format!(
                            "{} their current ECU value.{kept}{}",
                            counted(values.len(), "gets", "get"),
                            left_out_text(left_out)
                        )
                    }
                    None => "There is no current ECU value any more.".to_owned(),
                };
                let title = format!("Update “{}”?", known.name);
                let answer = confirm(ui, id, &title, &text, "Update set", false, values.is_some());
                match (answer, values) {
                    (None, _) => return Some(Dialog::Update(set)),
                    (Some(true), Some(values)) => parameter_sets::request(Request::Update {
                        id: set,
                        ecu: known.ecu.clone(),
                        values,
                    }),
                    _ => {}
                }
                None
            }
            Dialog::Delete(set) => {
                let known = self.all.iter().find(|known| known.id == set)?.clone();
                let title = format!("Delete “{}”?", known.name);
                let text = format!(
                    "The set ({}) is removed from the project. The ECU keeps its values.",
                    counted(known.values.len(), "", "").trim_end()
                );
                match confirm(ui, id, &title, &text, "Delete set", true, true) {
                    None => return Some(Dialog::Delete(set)),
                    Some(true) => {
                        self.memory.chosen = None;
                        parameter_sets::request(Request::Delete { id: set });
                    }
                    Some(false) => {}
                }
                None
            }
        }
    }

    fn save_dialog(&mut self, ui: &egui::Ui, id: egui::Id, mut form: Form) -> Option<Dialog> {
        let mut open = true;
        let modal = ds::dialog(ui.ctx(), id, "Save ECU values as parameter set", |ui| {
            ui.set_max_width(420.0);
            let field = ds::text_field(
                ui,
                "Name",
                egui::TextEdit::singleline(&mut form.name)
                    .char_limit(MAX_NAME_BYTES / 2)
                    .hint_text("Winter test"),
                false,
            );
            if !form.focused {
                field.request_focus();
                form.focused = true;
            }
            if self.current.values.len() > 1 {
                ds::combo(ui, "ecu", "ECU", &form.ecu.clone(), |ui| {
                    for ecu in self.current.values.keys() {
                        ui.selectable_value(&mut form.ecu, ecu.clone(), ecu);
                    }
                });
            }
            let file = page_file_name(&form.name);
            let problem = if form.name.trim().is_empty() {
                None
            } else if !canexus_project::valid_page_name(&file) {
                Some("The name needs at least one letter from A to Z")
            } else if self.all.iter().any(|set| set.id == file) {
                Some("A parameter set with this name already exists")
            } else {
                None
            };
            let values = self.current.values.get(&form.ecu);
            let left_out = self.current.left_out.get(&form.ecu).copied().unwrap_or(0);
            match values {
                Some(values) => ui.weak(format!(
                    "{} the current ECU value.{}\nSave Project writes the set to the project folder.",
                    counted(values.len(), "is saved with", "are saved with"),
                    left_out_text(left_out)
                )),
                None => ui.weak("There is no current ECU value. Start the measurement first."),
            };
            if let Some(problem) = problem {
                ds::status(ui, StatusKind::Error, problem);
            }
            let ready = problem.is_none() && !form.name.trim().is_empty() && values.is_some();
            let entered =
                field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                    open = false;
                }
                let save = ds::button(ui, ButtonKind::Primary, "Save set", ready).clicked();
                if let Some(values) = values.filter(|_| ready && (save || entered)) {
                    parameter_sets::request(Request::Create {
                        id: file.clone(),
                        name: form.name.trim().to_owned(),
                        ecu: form.ecu.clone(),
                        values: values.clone(),
                    });
                    self.memory.chosen = Some(file);
                    open = false;
                }
            });
        });
        (open && !modal.should_close()).then_some(Dialog::Save(form))
    }
}

/// Asks before a change; `None` while the dialog stays open.
fn confirm(
    ui: &egui::Ui,
    id: egui::Id,
    title: &str,
    text: &str,
    action: &str,
    destructive: bool,
    possible: bool,
) -> Option<bool> {
    let mut answer = None;
    let modal = ds::dialog(ui.ctx(), id, title, |ui| {
        ui.set_max_width(420.0);
        ui.label(text);
        ui.weak("Save Project applies the change to the project folder.");
        ui.horizontal(|ui| {
            if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                answer = Some(false);
            }
            let kind = if destructive {
                ButtonKind::Destructive
            } else {
                ButtonKind::Primary
            };
            if ds::button(ui, kind, action, possible).clicked() {
                answer = Some(true);
            }
        });
    });
    answer.or_else(|| modal.should_close().then_some(false))
}

/// `1 parameter gets`, `3 parameters get`.
fn counted(count: usize, one: &str, many: &str) -> String {
    match count {
        1 => format!("1 parameter {one}"),
        _ => format!("{count} parameters {many}"),
    }
}

fn counted_verb(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn left_out_text(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => " 1 is left out: read-only, ambiguous or without a current value.".to_owned(),
        _ => format!(" {count} are left out: read-only, ambiguous or without a current value."),
    }
}

fn shortened(name: &str) -> String {
    if name.chars().count() <= SHOWN_NAME_CHARS {
        return name.to_owned();
    }
    let start: String = name.chars().take(SHOWN_NAME_CHARS - 1).collect();
    format!("{}…", start.trim_end())
}

/// The first names, one per line.
fn listed(names: &[&str]) -> String {
    const SHOWN: usize = 12;
    let mut text = names[..names.len().min(SHOWN)].join("\n");
    if names.len() > SHOWN {
        text.push_str(&format!("\n… and {} more", names.len() - SHOWN));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::CanId,
        event::ChannelId,
        measurement::{xcp::XcpSignalKey, MeasurementObjectKey},
        xcp::{metadata::SymbolKey, sessions::EcuKey},
    };
    use canexus_project::xcp_dataset::{Entry, Number};

    fn row(ecu: &str, unit: &str, name: &str, exact: Option<RawValue>) -> NumericRow {
        let key = XcpSignalKey::new(
            "firmware.elf".into(),
            EcuKey::new(ecu).ok(),
            ChannelId::new(0),
            CanId::standard(0x7f0).unwrap(),
            CanId::standard(0x7f1).unwrap(),
            SymbolKey {
                root: name.into(),
                unit: Some(unit.into()),
                scope: Some(Vec::new()),
                steps: Vec::new(),
            },
        )
        .unwrap();
        NumericRow {
            key: MeasurementObjectKey::Xcp(key),
            exact,
            ..super::super::tests::sample_row()
        }
    }

    fn set(values: &[(&str, Number)]) -> ParameterSet {
        ParameterSet {
            id: "s".into(),
            name: "S".into(),
            ecu: "ecu".into(),
            values: values
                .iter()
                .map(|(path, number)| {
                    let entry = Entry {
                        number: *number,
                        expected_type: Some("uint16".into()),
                        converted: false,
                    };
                    ((*path).to_owned(), entry)
                })
                .collect(),
        }
    }

    #[test]
    fn rows_are_compared_only_with_their_own_ecu_and_type() {
        let set = set(&[("a", Number::Integer(5)), ("wide", Number::Integer(70_000))]);
        let of =
            |ecu: &str, name: &str, value| Compared::new(&set, &row(ecu, "main.c", name, value));
        let five = RawValue::Unsigned(5);
        // Without a known type there is nothing to compare or enter.
        let unknown = of("ecu", "a", Some(five));
        assert_eq!(unknown, Compared::Unknown("5".into(), None));
        assert_eq!(unknown.offered(), None);
        calibration::set_kinds_for_test(&[
            row("ecu", "main.c", "a", None).key.as_xcp().unwrap(),
            row("ecu", "main.c", "wide", None).key.as_xcp().unwrap(),
            row("other", "main.c", "a", None).key.as_xcp().unwrap(),
        ]);
        assert_eq!(of("ecu", "a", Some(five)), Compared::Same(five));
        let differs = of("ecu", "a", Some(RawValue::Unsigned(6)));
        assert_eq!(differs, Compared::Differs(five));
        assert_eq!(differs.offered(), Some(five));
        assert_eq!(differs.text().0, "≠ 5");
        assert_eq!(of("ecu", "a", None).offered(), Some(five), "offline");
        assert_eq!(of("other", "a", Some(five)), Compared::Missing);
        assert_eq!(of("ecu", "b", Some(five)), Compared::Missing);
        let wide = of("ecu", "wide", Some(five));
        assert!(matches!(wide, Compared::Unusable(..)) && wide.offered().is_none());
    }

    #[test]
    fn only_current_and_distinct_values_are_saved() {
        let value = Some(RawValue::Unsigned(5));
        let mut stale = row("ecu", "main.c", "stale", value);
        stale.freshness = Freshness::Stale;
        let rows = [
            row("ecu", "main.c", "a", value),
            row("ecu", "main.c", "twin", value),
            row("ecu", "other.c", "twin", value),
            row("ecu", "third.c", "twin", value),
            row("ecu", "main.c", "empty", None),
            stale,
        ];
        let keys: Vec<_> = rows.iter().filter_map(|row| row.key.as_xcp()).collect();
        calibration::set_measured_for_test(&keys);
        let current = Current::new(&rows, true);
        let saved: Vec<_> = current.values["ecu"].keys().map(String::as_str).collect();
        assert_eq!(saved, ["a"]);
        assert_eq!(current.left_out["ecu"], 5);
        assert!(Current::new(&rows, false).values.is_empty());
    }

    #[test]
    fn long_names_are_shortened() {
        assert_eq!(shortened("Winter"), "Winter");
        assert_eq!(shortened(&"ä".repeat(40)).chars().count(), 24);
        assert_eq!(listed(&["a"; 14]).lines().last(), Some("… and 2 more"));
    }
}
