//! Axes of an array: other arrays of the same ECU that hold the points of its
//! columns and rows (REQ-CAL-003, REQ-CAL-004).
//!
//! The user chooses them. The firmware does not say which array belongs to
//! which axis, so nothing is guessed, and an axis is used only if it has one
//! number for each column or row.

use canexus_core::xcp::scalar::{RawValue, ScalarType};

use super::{
    super::{
        blocks::{self, Block},
        limits, Selection,
    },
    points::{FixedPoints, Source},
    values,
};

/// Characters a point has room for in the row headers and in the chart.
pub(super) const POINT: usize = 9;

/// One axis as the widget shows it.
#[derive(Debug, Default)]
pub(super) struct Axis {
    pub(super) name: String,
    pub(super) unit: String,
    /// Points in the unit of the axis; empty until they are read.
    points: Vec<f64>,
    /// Why the axis is not used, or not to scale.
    pub(super) problem: Option<String>,
}

impl Axis {
    /// `count` is the number of columns or rows of `array`.
    pub(super) fn load(axis: &Source, array: &Selection, count: u32, read: bool) -> Self {
        let axis = match axis {
            Source::Fixed(fixed) => return Self::fixed(fixed, count),
            Source::Array(axis) => axis,
        };
        let mut loaded = Self {
            name: axis.label(),
            ..Self::default()
        };
        if axis == array {
            // Its state is in use for the array.
            loaded.problem = Some("The array cannot be its own axis".into());
            return loaded;
        }
        let mut block = blocks::checkout(axis);
        if read {
            block.read();
        }
        loaded.take(axis, &block, count);
        blocks::checkin(axis.clone(), block);
        loaded
    }

    fn fixed(fixed: &FixedPoints, count: u32) -> Self {
        let problem = fixed.problem(count);
        let fits = fixed.points.len() == count as usize;
        Self {
            // Its points say what it is.
            name: String::new(),
            unit: fixed.unit.clone(),
            points: fixed.points.iter().copied().filter(|_| fits).collect(),
            problem,
        }
    }

    fn take(&mut self, key: &Selection, block: &Block, count: u32) {
        let info = match &block.facts {
            None => return,
            Some(Err(reason)) => {
                self.problem = Some(reason.clone());
                return;
            }
            Some(Ok(info)) => info,
        };
        if info.raw() {
            self.problem = Some("It is no array of numbers".into());
            return;
        }
        if info.len() != count as usize {
            self.problem = Some(format!("It has {} values instead of {count}", info.len()));
            return;
        }
        let conversion = key
            .ecu
            .as_deref()
            .and_then(|ecu| limits::conversion_of_path(ecu, &self.name));
        let conversion = match conversion {
            Some(Err(_)) => {
                self.problem = Some("Its conversion in the project cannot be used".into());
                return;
            }
            Some(Ok(conversion)) => conversion,
            None => Default::default(),
        };
        // The values the ECU works with, not new ones of another widget.
        let Some(stored) = &block.values else {
            self.problem.clone_from(&block.problem);
            return;
        };
        let points: Option<Vec<f64>> = stored
            .iter()
            .map(|value| {
                values::finite(*value)?;
                let point: f64 = limits::physical_number(&conversion, *value).parse().ok()?;
                point.is_finite().then_some(point)
            })
            .collect();
        let Some(points) = points else {
            self.problem = Some("Not all of its values are numbers".into());
            return;
        };
        self.unit = conversion.unit;
        self.points = points;
        if !self.rising() {
            self.problem = Some("Its values do not rise".into());
        }
    }

    fn rising(&self) -> bool {
        self.points.windows(2).all(|pair| pair[0] < pair[1])
    }

    /// The point of a column or row, rounded to `width` characters.
    pub(super) fn point(&self, at: u32, width: usize) -> Option<String> {
        let value = RawValue::Float64Bits(self.points.get(at as usize)?.to_bits());
        Some(values::fitted(value, ScalarType::Float64, false, width))
    }

    /// `name 2000 rpm`, for the active cell.
    pub(super) fn describe(&self, at: u32) -> Option<String> {
        let value = self.points.get(at as usize)?;
        Some(format!("{}{value}{}", self.prefix(), self.suffix()))
    }

    /// First and last point with the unit.
    pub(super) fn ends(&self) -> Option<String> {
        let (first, last) = (self.points.first()?, self.points.last()?);
        Some(format!(
            "{}{first} to {last}{}",
            self.prefix(),
            self.suffix()
        ))
    }

    fn prefix(&self) -> String {
        if self.name.is_empty() {
            String::new()
        } else {
            format!("{} ", self.name)
        }
    }

    fn suffix(&self) -> String {
        if self.unit.is_empty() {
            String::new()
        } else {
            format!(" {}", self.unit)
        }
    }

    /// Longest point of the headers.
    pub(super) fn width(&self) -> usize {
        (0..self.points.len() as u32)
            .filter_map(|at| self.point(at, POINT))
            .map(|text| text.chars().count())
            .max()
            .unwrap_or(0)
    }

    /// Where `value` is: the point before it and the share of the way to the
    /// next one. Beyond the ends it is at the end, and the second is `true`.
    pub(super) fn locate(&self, value: f64) -> Option<(f32, bool)> {
        let (first, last) = (*self.points.first()?, *self.points.last()?);
        if !self.rising() || !value.is_finite() {
            return None;
        }
        if value <= first {
            return Some((0.0, value < first));
        }
        if value >= last {
            return Some(((self.points.len() - 1) as f32, value > last));
        }
        let next = self.points.partition_point(|point| *point <= value);
        let (from, to) = (self.points[next - 1], self.points[next]);
        let share = (value / 2.0 - from / 2.0) / (to / 2.0 - from / 2.0);
        Some(((next - 1) as f32 + share as f32, false))
    }

    /// Place of each point, 0 to 1. `None` if the points do not rise.
    pub(super) fn places(&self) -> Option<Vec<f32>> {
        let (first, last) = (*self.points.first()?, *self.points.last()?);
        // Halved, because the range of two large values may not be finite.
        let span = last / 2.0 - first / 2.0;
        (self.rising() && span > 0.0).then(|| {
            self.points
                .iter()
                .map(|point| ((point / 2.0 - first / 2.0) / span) as f32)
                .collect()
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::project_pages::xcp::blocks::tests::{block, key, prepared};

    pub(in super::super) fn axis(values: &[i64], count: u32) -> Axis {
        let key = key("cal_boost_curve_hpa");
        let block = block(
            Some(prepared("cal_boost_curve_hpa")),
            values
                .iter()
                .map(|value| RawValue::Unsigned(*value as u64))
                .collect(),
        );
        let mut axis = Axis {
            name: key.label(),
            ..Axis::default()
        };
        axis.take(&key, &block, count);
        axis
    }

    #[test]
    fn an_axis_needs_one_number_for_each_column() {
        let points = [500, 1000, 1500, 2000, 3000, 4000, 5000, 6500];
        let rising = axis(&points, 8);
        assert_eq!(rising.problem, None);
        assert_eq!(rising.point(3, POINT).as_deref(), Some("2000"));
        assert_eq!(
            rising.describe(7).as_deref(),
            Some("cal_boost_curve_hpa 6500")
        );
        assert_eq!(rising.width(), 4);
        // To scale: 1500 is a sixth of the way.
        let places = rising.places().unwrap();
        assert!((places[2] - 1.0 / 6.0).abs() < 1e-6 && places[7] == 1.0);

        let other = axis(&points, 6);
        assert_eq!(
            other.problem.as_deref(),
            Some("It has 8 values instead of 6")
        );
        assert_eq!(other.point(0, POINT), None);
    }

    #[test]
    fn points_that_do_not_rise_are_shown_but_not_to_scale() {
        let falling = axis(&[1, 2, 3, 4, 4, 5, 6, 7], 8);
        assert!(falling.problem.is_some());
        assert_eq!(falling.places(), None);
        assert_eq!(falling.point(4, POINT).as_deref(), Some("4"));
    }

    #[test]
    fn points_are_shown_in_the_unit_of_the_project() {
        limits::set_for_test(
            "[metadata.cal_boost_curve_hpa]\nfactor = 0.1\noffset = -40\nunit = \"°C\"\n",
            &key("cal_boost_curve_hpa").ecu.unwrap(),
        );
        let warm = axis(&[403, 500, 600, 700, 800, 900, 1000, 1100], 8);
        assert_eq!(
            warm.ends().as_deref(),
            Some("cal_boost_curve_hpa 0.3 to 70 °C")
        );
    }
}
