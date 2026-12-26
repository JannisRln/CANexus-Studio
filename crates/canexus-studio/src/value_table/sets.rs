//! Parameter sets in the Calibration Table: the current ECU values of its
//! rows, their comparison with the chosen set, and entering its values as new
//! values.

use canexus_core::xcp::scalar::RawValue;
use canexus_project::xcp_dataset::{split, ParameterSet};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use crate::{
    parameter_set_menu::{Chooser, Current},
    project_pages::{calibration, parameter_sets},
    signal_store::Freshness,
};

use super::NumericRow;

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
            let entry = same_ecu.then(|| set.value(key.name())).flatten()?;
            Some((entry, key))
        }) else {
            return Self::Missing;
        };
        let text = entry.number.to_string();
        let Some(kind) = calibration::entry(key).kind else {
            return Self::Unknown(text, None);
        };
        match (parameter_sets::usable(&entry, kind), row.exact) {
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

/// Current ECU values of the table's parameters.
fn current_values(rows: &[NumericRow], measuring: bool) -> Current {
    let mut current = Current::default();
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
        let values = &mut current.values.entry(ecu.to_owned()).or_default().scalars;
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

/// The parameter set part of one table while it is drawn.
pub(super) struct Sets {
    chooser: Chooser,
    only_differences: bool,
    /// Comparison of each row; empty without a chosen set.
    pub(super) compared: Vec<Compared>,
}

impl Sets {
    pub(super) fn new(ui: &egui::Ui, rows: &[NumericRow], measuring: bool) -> Self {
        let chooser = Chooser::new(ui, current_values(rows, measuring), None);
        let compared = chooser.chosen().map_or_else(Vec::new, |set| {
            rows.iter().map(|row| Compared::new(&set, row)).collect()
        });
        let id = chooser.id().with("only-differences");
        Self {
            chooser,
            only_differences: ui.data(|data| data.get_temp(id)) == Some(true),
            compared,
        }
    }

    pub(super) fn menu(&mut self, ui: &mut egui::Ui) {
        self.chooser.menu(ui);
    }

    /// Draws an open dialog and keeps the choices of the table.
    pub(super) fn finish(self, ui: &egui::Ui) {
        let id = self.chooser.id().with("only-differences");
        ui.data_mut(|data| data.insert_temp(id, self.only_differences));
        self.chooser.finish(ui);
    }

    /// Whether the row at `index` is shown.
    pub(super) fn shows(&self, index: usize) -> bool {
        !self.only_differences || self.compared.get(index).is_none_or(Compared::differs)
    }

    /// Result of the comparison and what can be done with it.
    pub(super) fn summary(&mut self, ui: &mut egui::Ui, rows: &[NumericRow]) {
        if let Some(problem) = parameter_sets::problem() {
            ds::status(ui, StatusKind::Error, &problem);
        }
        let Some(set) = self.chooser.chosen() else {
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
            .chain(set.arrays.keys())
            .filter(|path| {
                !rows.iter().filter_map(|row| row.key.as_xcp()).any(|key| {
                    // A row may be a cell of a stored array.
                    let array = split(key.name()).map(|(array, _)| array);
                    (key.name() == path.as_str() || array == Some(path.as_str()))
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
            ds::checkbox(ui, &mut self.only_differences, "Only differences");
            let (kind, text) = if differ + unusable > 0 {
                let verb = if differ == 1 { "differs" } else { "differ" };
                (StatusKind::Info, format!("{differ} {verb} from the ECU"))
            } else if same > 0 && unknown == 0 {
                (StatusKind::Success, "Same as the ECU".to_owned())
            } else if same + unknown == 0 {
                let text = "The set has none of these parameters";
                (StatusKind::Neutral, text.to_owned())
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
    use std::collections::BTreeMap;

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
            arrays: BTreeMap::new(),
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
        let current = current_values(&rows, true);
        let saved: Vec<_> = current.values["ecu"]
            .scalars
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(saved, ["a"]);
        assert_eq!(current.left_out["ecu"], 5);
        assert!(current_values(&rows, false).values.is_empty());
    }

    #[test]
    fn a_long_list_is_cut() {
        assert_eq!(listed(&["a"; 14]).lines().last(), Some("… and 2 more"));
    }
}
