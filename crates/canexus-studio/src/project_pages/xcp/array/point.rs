//! Operating point: where the ECU works in a curve or map now
//! (REQ-CAL-003, REQ-CAL-004).
//!
//! The user chooses a measured variable for each axis, or takes the input
//! quantities of the A2L file. They are measured like the signals of a
//! display. The point is a picture of measured inputs: the ECU may filter
//! them or calculate in another way.

use std::{cell::RefCell, collections::HashMap};

use canexus_core::{
    measurement::xcp::XcpSignalKey,
    xcp::scalar::{RawValue, ScalarType},
};

use super::{
    super::{blocks::Block, Selection, SignalPlace},
    axes::Axis,
    grid::Content,
    values,
};
use crate::Panel;

/// An input of a widget on any page.
#[derive(Clone, Debug)]
pub(crate) struct ArrayInput {
    pub(crate) place: SignalPlace,
    /// Panel of the widget if it is open.
    pub(crate) panel: Option<Panel>,
    pub(crate) key: XcpSignalKey,
    pub(in super::super) selection: Selection,
}

/// Latest value of an input in the unit of the project.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InputValue {
    pub(crate) value: f64,
    pub(crate) unit: String,
    /// It belongs to a running measurement or replay.
    pub(crate) current: bool,
}

thread_local! {
    static VALUES: RefCell<HashMap<Selection, InputValue>> = RefCell::default();
}

/// Gives the open widgets the values of this frame.
pub(crate) fn set_input_values(values: impl Iterator<Item = (ArrayInput, InputValue)>) {
    VALUES.set(
        values
            .map(|(input, value)| (input.selection, value))
            .collect(),
    );
}

/// One input at its axis.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Input {
    /// Name and value, or what is wrong.
    pub(super) text: String,
    pub(super) problem: bool,
    /// Column or row, with a share of the way to the next one.
    pub(super) at: Option<f32>,
}

/// The operating point of the shown array.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Point {
    pub(super) columns: Option<Input>,
    pub(super) rows: Option<Input>,
    /// All shown values are from a running measurement.
    pub(super) current: bool,
}

impl Point {
    /// Axes that are not shown have no input.
    pub(super) fn load(axes: [(Option<&Axis>, Option<&Selection>); 2]) -> Option<Self> {
        let mut current = true;
        let [columns, rows] = axes.map(|(axis, input)| {
            let (axis, input) = (axis?, input?);
            let value = VALUES.with_borrow(|values| values.get(input).cloned());
            current &= value.as_ref().is_none_or(|value| value.current);
            Some(locate(axis, &input.label(), value))
        });
        (columns.is_some() || rows.is_some()).then_some(Self {
            columns,
            rows,
            current,
        })
    }

    /// Column and row, once both are known. A curve has one row.
    pub(super) fn position(&self, rows: u32) -> Option<(f32, f32)> {
        let column = self.columns.as_ref()?.at?;
        let row = match &self.rows {
            Some(row) => row.at?,
            None if rows == 1 => 0.0,
            None => return None,
        };
        Some((column, row))
    }

    /// Value of the ECU at the point, linear between the nearest values.
    pub(super) fn value(&self, content: &Content<'_>, block: &Block) -> Option<String> {
        let shape = content.shape;
        let (column, row) = self.position(shape.rows())?;
        let number = |row: u32, column: u32| {
            let index = shape.at(row.min(shape.rows() - 1), column.min(shape.columns - 1))?;
            content.numbers.number(block.value(index)?)
        };
        let along = |row: u32| {
            let at = column as u32;
            between(number(row, at)?, number(row, at + 1)?, column.fract())
        };
        let value = between(along(row as u32)?, along(row as u32 + 1)?, row.fract())?;
        let text = values::fitted(
            RawValue::Float64Bits(value.to_bits()),
            ScalarType::Float64,
            false,
            5,
        );
        Some(match content.numbers.unit() {
            "" => text,
            unit => format!("{text} {unit}"),
        })
    }
}

fn between(from: f64, to: f64, share: f32) -> Option<f64> {
    let share = f64::from(share);
    let value = from * (1.0 - share) + to * share;
    value.is_finite().then_some(value)
}

fn locate(axis: &Axis, name: &str, value: Option<InputValue>) -> Input {
    let Some(InputValue { value, unit, .. }) = value else {
        return Input {
            text: format!("{name}: no value"),
            problem: false,
            at: None,
        };
    };
    if !unit.is_empty() && !axis.unit.is_empty() && unit != axis.unit {
        return Input {
            text: format!("{name} is in {unit}, the axis in {}", axis.unit),
            problem: true,
            at: None,
        };
    }
    let shown = values::fitted(
        RawValue::Float64Bits(value.to_bits()),
        ScalarType::Float64,
        false,
        7,
    );
    let unit = if unit.is_empty() { &axis.unit } else { &unit };
    let mut text = match unit.as_str() {
        "" => format!("{name} {shown}"),
        unit => format!("{name} {shown} {unit}"),
    };
    let place = axis.locate(value);
    if let Some((_, true)) = place {
        text.push_str(" (outside the axis)");
    }
    Input {
        text,
        problem: false,
        at: place.map(|(at, _)| at),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pages::xcp::array::axes::tests::axis;

    fn value(value: f64, unit: &str) -> Option<InputValue> {
        Some(InputValue {
            value,
            unit: unit.into(),
            current: true,
        })
    }

    #[test]
    fn an_input_is_placed_between_the_points_of_its_axis() {
        let axis = axis(&[500, 1000, 1500, 2000, 3000, 4000, 5000, 6500], 8);
        let of = |number| {
            let input = locate(&axis, "speed", value(number, "rpm"));
            assert!(!input.problem);
            (input.at.unwrap(), input.text)
        };
        assert_eq!(of(1000.0), (1.0, "speed 1000 rpm".into()));
        assert_eq!(of(2250.0).0, 3.25);
        assert_eq!(of(6500.0).0, 7.0);
        assert_eq!(of(100.0), (0.0, "speed 100 rpm (outside the axis)".into()));
        assert_eq!(of(9000.0).0, 7.0);
        let none = locate(&axis, "speed", None);
        assert_eq!((none.text.as_str(), none.at), ("speed: no value", None));
        assert_eq!(locate(&axis, "speed", value(f64::NAN, "")).at, None);
    }

    #[test]
    fn an_input_in_another_unit_is_not_placed() {
        let mut axis = axis(&[1, 2, 3, 4, 5, 6, 7, 8], 8);
        axis.unit = "rpm".into();
        let input = locate(&axis, "speed", value(3.0, "1/s"));
        assert!(input.problem && input.at.is_none());
        assert_eq!(input.text, "speed is in 1/s, the axis in rpm");
        assert_eq!(locate(&axis, "speed", value(3.0, "")).at, Some(2.0));
    }

    #[test]
    fn a_map_needs_both_inputs_and_a_curve_only_one() {
        let input = |at| {
            Some(Input {
                text: String::new(),
                problem: false,
                at,
            })
        };
        let mut point = Point {
            columns: input(Some(1.5)),
            rows: None,
            current: true,
        };
        assert_eq!(point.position(1), Some((1.5, 0.0)));
        assert_eq!(point.position(6), None);
        point.rows = input(None);
        assert_eq!(point.position(6), None);
        point.rows = input(Some(2.0));
        assert_eq!(point.position(6), Some((1.5, 2.0)));
    }
}
