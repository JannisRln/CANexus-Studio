//! Parameter sets in the XCP Array: the values last read as the content of a
//! set, and the comparison of every cell with the chosen set.

use std::{rc::Rc, sync::Arc};

use canexus_core::xcp::{calibration::PreparedBlock, scalar::RawValue};
use canexus_project::xcp_dataset::ParameterSet;
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use super::{
    super::parameter_sets::{self, ArrayValues, Cells, Values},
    grid::Grid,
    Block, Selection,
};
use crate::parameter_set_menu::Current;

/// What a set can take from the array now: nothing unless the ECU is measured
/// and all values were read.
pub(super) fn current_values(key: &Selection, info: &PreparedBlock, block: &Block) -> Current {
    let mut current = Current::default();
    let (Some(ecu), Some(values)) = (&key.ecu, &block.values) else {
        return current;
    };
    if !block.online || block.busy() || values.len() != info.len() {
        return current;
    }
    let mut new = Values::default();
    let path = key.label();
    if info.dimensions().is_empty() {
        new.scalars.insert(path, (info.kind(), values[0]));
    } else {
        let array = ArrayValues {
            kind: info.kind(),
            dimensions: Arc::clone(info.dimensions()),
            values: Arc::clone(values),
        };
        new.arrays.insert(path, array);
    }
    current.values.insert(ecu.clone(), new);
    if let Some(at) = block.read_at {
        current.note = format!(" They were read {} ago.", super::duration(at.elapsed()));
    }
    current
}

/// The cells of the chosen set. They are looked up again only when the set or
/// the array changed.
#[derive(Debug, Default)]
pub(super) struct Lookup(Option<(Arc<ParameterSet>, Selection, PreparedBlock, Rc<Cells>)>);

impl Lookup {
    pub(super) fn cells(
        &mut self,
        set: &Arc<ParameterSet>,
        key: &Selection,
        info: &PreparedBlock,
    ) -> Rc<Cells> {
        if let Some((known, of, facts, cells)) = &self.0 {
            if Arc::ptr_eq(known, set)
                && of == key
                && facts.kind() == info.kind()
                && facts.dimensions() == info.dimensions()
            {
                return Rc::clone(cells);
            }
        }
        let cells = Rc::new(Cells::new(
            set,
            &key.label(),
            info.kind(),
            info.dimensions(),
            info.len(),
        ));
        self.0 = Some((
            Arc::clone(set),
            key.clone(),
            info.clone(),
            Rc::clone(&cells),
        ));
        cells
    }
}

/// How the array relates to the set.
#[derive(Debug, Default, PartialEq)]
struct Counts {
    same: usize,
    differ: usize,
    /// The set has a value, but the ECU value is not known.
    unknown: usize,
    missing: usize,
}

fn count(cells: &Cells, block: &Block) -> Counts {
    let mut counts = Counts::default();
    for (index, stored) in cells.values.iter().enumerate() {
        *match (stored, block.value(index as u32)) {
            (None, _) => &mut counts.missing,
            (Some(_), None) => &mut counts.unknown,
            (Some(stored), Some(value)) if *stored == value => &mut counts.same,
            _ => &mut counts.differ,
        } += 1;
    }
    counts.missing = counts.missing.saturating_sub(cells.unusable);
    counts
}

/// Cells that do not show the value of the set yet.
fn offered(cells: &Cells, block: &Block) -> Vec<(u32, RawValue)> {
    (0..)
        .zip(&cells.values)
        .filter_map(|(index, stored)| Some((index, (*stored)?)))
        .filter(|(index, stored)| block.shown(*index) != Some(*stored))
        .collect()
}

/// Result of the comparison and entering the values of the set.
pub(super) fn summary(ui: &mut egui::Ui, cells: &Cells, grid: &mut Grid, block: &mut Block) {
    if let Some(problem) = &cells.problem {
        ds::status(ui, StatusKind::Warning, problem);
        return;
    }
    let counts = count(cells, block);
    let offered = offered(cells, block);
    let with = if block.online {
        "the ECU"
    } else {
        "the values read last"
    };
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
            grid.apply(block, Ok(offered));
        }
        let (kind, text) = match &counts {
            Counts { differ: 1, .. } => (StatusKind::Info, format!("1 differs from {with}")),
            Counts { differ, .. } if *differ > 0 => {
                (StatusKind::Info, format!("{differ} differ from {with}"))
            }
            Counts {
                unknown: 0, same, ..
            } if *same > 0 => (StatusKind::Success, format!("Same as {with}")),
            Counts { unknown: 0, .. } => (
                StatusKind::Neutral,
                "The set has no value of this array".to_owned(),
            ),
            _ => (StatusKind::Neutral, "Not compared yet".to_owned()),
        };
        ds::status(ui, kind, &text);
        let known = counts.same + counts.differ + counts.unknown > 0;
        for (count, text, hover) in [
            (
                cells.unusable,
                "unusable",
                "These values do not fit the array as it is now",
            ),
            (
                if known { counts.missing } else { 0 },
                "not in the set",
                "Update the set to add the whole array",
            ),
        ] {
            if count > 0 {
                ui.weak(format!("{count} {text}")).on_hover_text(hover);
            }
        }
    });
}

/// Value of the set for a cell, if neither the ECU nor the new value is that.
pub(super) fn different(cells: Option<&Cells>, index: u32, block: &Block) -> Option<RawValue> {
    let stored = (*cells?.values.get(index as usize)?)?;
    (block.value(index)? != stored && block.shown(index) != Some(stored)).then_some(stored)
}

/// Problem of the last change to a set.
pub(super) fn problem(ui: &mut egui::Ui) {
    if let Some(problem) = parameter_sets::problem() {
        ds::status(ui, StatusKind::Error, &problem);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use canexus_project::xcp_dataset::{Array, Number};

    use super::*;
    use crate::project_pages::xcp::blocks::tests::{block, key, prepared};

    const NAME: &str = "cal_boost_curve_hpa";

    fn set(numbers: Vec<i64>) -> Arc<ParameterSet> {
        let array = Array {
            dimensions: vec![numbers.len() as u32],
            numbers: numbers.into_iter().map(Number::Integer).collect(),
            expected_type: Some("uint16".into()),
            converted: false,
        };
        Arc::new(ParameterSet {
            id: "s".into(),
            name: "S".into(),
            ecu: "ecu".into(),
            values: BTreeMap::new(),
            arrays: [(key(NAME).label(), array)].into(),
        })
    }

    #[test]
    fn differing_cells_are_offered_and_entered_as_one_step() {
        let info = prepared(NAME);
        let len = info.len();
        let mut block = block(Some(info.clone()), vec![RawValue::Unsigned(5); len]);
        let mut numbers = vec![5; len];
        numbers[1] = 6;
        numbers[2] = 70_000;
        let mut lookup = Lookup::default();
        let stored = set(numbers);
        let cells = lookup.cells(&stored, &key(NAME), &info);
        assert!(Rc::ptr_eq(
            &cells,
            &lookup.cells(&stored, &key(NAME), &info)
        ));
        let counts = count(&cells, &block);
        assert_eq!((counts.same, counts.differ), (len - 2, 1));
        assert_eq!((counts.missing, cells.unusable), (0, 1));
        let six = RawValue::Unsigned(6);
        assert_eq!(different(Some(&cells), 1, &block), Some(six));
        assert_eq!(different(Some(&cells), 0, &block), None);
        let new = offered(&cells, &block);
        assert_eq!(new, [(1, six)]);
        Grid::default().apply(&mut block, Ok(new));
        assert_eq!(block.drafts[&1], six);
        assert_eq!(different(Some(&cells), 1, &block), None);
        assert!(offered(&cells, &block).is_empty());
        block.step_history(false);
        assert!(block.drafts.is_empty());
        // Another length: nothing is guessed.
        let cells = lookup.cells(&set(vec![6; len + 1]), &key(NAME), &info);
        assert!(cells.problem.is_some() && offered(&cells, &block).is_empty());
    }

    #[test]
    fn only_values_of_a_measured_ecu_are_saved() {
        let info = prepared(NAME);
        let len = info.len();
        let mut block = block(Some(info.clone()), vec![RawValue::Unsigned(5); len]);
        assert!(current_values(&key(NAME), &info, &block).values.is_empty());
        block.online = true;
        let current = current_values(&key(NAME), &info, &block);
        let array = &current.values["ecu"].arrays[&key(NAME).label()];
        assert_eq!(array.values.len(), len);
        assert_eq!(array.dimensions, *info.dimensions());
        block.values = None;
        assert!(current_values(&key(NAME), &info, &block).values.is_empty());
    }
}
