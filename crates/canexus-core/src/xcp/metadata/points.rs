//! Conversion table: physical values between points of stored ones.

use std::{cmp::Ordering, sync::Arc};

use serde::{Deserialize, Serialize};

/// Most points of one table.
pub const MAX_POINTS: usize = 1024;

/// Points `[stored, physical]` of a table, with a straight line between
/// neighbours and no value outside. With [`Self::single`] there is no value
/// between them either.
///
/// The stored values rise. The physical ones rise or fall over the whole
/// table, and may stay the same between some points. Checked once, so that
/// converting a sample stays cheap. A copy shares the points. The serialized
/// form does not tell whether they are single.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "Vec<[f64; 2]>", into = "Vec<[f64; 2]>")]
pub struct Points {
    points: Arc<[[f64; 2]]>,
    single: bool,
}

/// Why points are no usable table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointsError {
    /// Fewer than 2 or more than [`MAX_POINTS`].
    Count,
    /// A number is not finite or too large to calculate with.
    Number,
    /// The stored values do not rise.
    Stored,
    /// The physical values rise and fall, or are all the same.
    Physical,
}

impl std::fmt::Display for PointsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Count => write!(f, "a table needs 2 to {MAX_POINTS} points"),
            Self::Number => f.write_str("a number of the table is too large"),
            Self::Stored => f.write_str("the stored values of the table must rise"),
            Self::Physical => {
                f.write_str("the physical values of the table must only rise or only fall")
            }
        }
    }
}

impl TryFrom<Vec<[f64; 2]>> for Points {
    type Error = PointsError;

    fn try_from(points: Vec<[f64; 2]>) -> Result<Self, PointsError> {
        if !(2..=MAX_POINTS).contains(&points.len()) {
            return Err(PointsError::Count);
        }
        let ([first, last], steps) = (
            [points[0], points[points.len() - 1]],
            points.windows(2).map(|pair| {
                let [a, b] = [pair[0], pair[1]];
                [b[0] - a[0], b[1] - a[1]]
            }),
        );
        let finite = |pair: &[f64; 2]| pair.iter().all(|number| number.is_finite());
        if !points.iter().all(finite) || !steps.clone().all(|step| finite(&step)) {
            return Err(PointsError::Number);
        }
        if !steps.clone().all(|step| step[0] > 0.0) {
            return Err(PointsError::Stored);
        }
        let falls = last[1] < first[1];
        let turns = |step: [f64; 2]| if falls { step[1] > 0.0 } else { step[1] < 0.0 };
        if first[1] == last[1] || steps.clone().any(turns) {
            return Err(PointsError::Physical);
        }
        Ok(Self {
            points: points.into(),
            single: false,
        })
    }
}

impl From<Points> for Vec<[f64; 2]> {
    fn from(points: Points) -> Self {
        points.points.to_vec()
    }
}

impl Points {
    /// The same table where only the stored values of the points have a
    /// physical one if `single`, and also those between them if not.
    #[must_use]
    pub fn single(self, single: bool) -> Self {
        Self { single, ..self }
    }

    /// Whether there is no value between the points.
    #[must_use]
    pub fn is_single(&self) -> bool {
        self.single
    }

    #[must_use]
    pub fn as_slice(&self) -> &[[f64; 2]] {
        &self.points
    }

    /// The first and the last point.
    #[must_use]
    pub fn ends(&self) -> [[f64; 2]; 2] {
        [self.points[0], self.points[self.points.len() - 1]]
    }

    /// Whether a higher stored value is a lower physical one.
    #[must_use]
    pub fn falls(&self) -> bool {
        let [first, last] = self.ends();
        last[1] < first[1]
    }

    /// The points before and after `stored`; `None` outside the table.
    fn around(&self, stored: f64) -> Option<([f64; 2], [f64; 2])> {
        let [first, last] = self.ends();
        if !(first[0]..=last[0]).contains(&stored) {
            return None;
        }
        let after = self.points.partition_point(|point| point[0] <= stored);
        let after = after.min(self.points.len() - 1);
        Some((self.points[after - 1], self.points[after]))
    }

    /// Not a number outside the table, and between single points.
    #[must_use]
    pub fn physical(&self, stored: f64) -> f64 {
        if self.single {
            let found = self
                .points
                .binary_search_by(|point| point[0].partial_cmp(&stored).unwrap_or(Ordering::Less));
            return found.map_or(f64::NAN, |index| self.points[index][1]);
        }
        self.around(stored)
            .map_or(f64::NAN, |(a, b)| between(stored, a, b))
    }

    /// Not a number outside the table and where several stored values have
    /// the same physical one.
    #[must_use]
    pub fn stored(&self, physical: f64) -> f64 {
        let Some([lowest, highest]) = self.stored_range(physical, physical) else {
            return f64::NAN;
        };
        if lowest == highest {
            lowest
        } else {
            f64::NAN
        }
    }

    /// The lowest and the highest stored value with a physical one from
    /// `lower` to `upper`.
    #[must_use]
    pub fn stored_range(&self, lower: f64, upper: f64) -> Option<[f64; 2]> {
        // As if the table rises.
        let sign = if self.falls() { -1.0 } else { 1.0 };
        let (low, high) = if self.falls() {
            (-upper, -lower)
        } else {
            (lower, upper)
        };
        let height = |point: &[f64; 2]| point[1] * sign;
        let [first, last] = self.ends();
        let valid = low <= high && low <= height(&last) && high >= height(&first);
        if !valid {
            return None;
        }
        let turned = |point: [f64; 2]| [height(&point), point[0]];
        // The first point that is high enough, and the last that is not too
        // high.
        let from = self.points.partition_point(|point| height(point) < low);
        let to = self.points.partition_point(|point| height(point) <= high);
        if self.single {
            return (from < to).then(|| [self.points[from][0], self.points[to - 1][0]]);
        }
        let lowest = match from.checked_sub(1) {
            None => first[0],
            Some(before) => between(low, turned(self.points[before]), turned(self.points[from])),
        };
        let highest = match self.points.get(to) {
            None => last[0],
            Some(after) => between(high, turned(self.points[to - 1]), turned(*after)),
        };
        Some([lowest, highest])
    }

    /// Physical value of one stored step near `stored`: the smaller one at a
    /// point, 0 where the table is flat or ends and for single points.
    #[must_use]
    pub fn step(&self, stored: f64) -> f64 {
        if self.single {
            return 0.0;
        }
        let slope = |a: [f64; 2], b: [f64; 2]| ((b[1] - a[1]) / (b[0] - a[0])).abs();
        let Some((a, b)) = self.around(stored) else {
            return 0.0;
        };
        let before = self.points.partition_point(|point| point[0] < a[0]);
        match before.checked_sub(1) {
            Some(before) if stored == a[0] => slope(a, b).min(slope(self.points[before], a)),
            _ => slope(a, b),
        }
    }
}

/// The line through `a` and `b`; exact at both.
fn between(x: f64, a: [f64; 2], b: [f64; 2]) -> f64 {
    if x == b[0] {
        return b[1];
    }
    a[1] + (b[1] - a[1]) * ((x - a[0]) / (b[0] - a[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(points: &[[f64; 2]]) -> Result<Points, PointsError> {
        points.to_vec().try_into()
    }

    #[test]
    fn values_lie_on_the_lines_between_the_points() {
        // A sensor whose voltage falls with the temperature.
        let sensor = points(&[[0.0, 150.0], [100.0, 50.0], [200.0, 0.0], [400.0, -40.0]]).unwrap();
        assert!(sensor.falls());
        for (stored, physical) in [
            (0.0, 150.0),
            (50.0, 100.0),
            (100.0, 50.0),
            (150.0, 25.0),
            (400.0, -40.0),
        ] {
            assert_eq!(sensor.physical(stored), physical);
            assert_eq!(sensor.stored(physical), stored);
        }
        for outside in [-0.1, 400.1, f64::NAN, f64::INFINITY] {
            assert!(sensor.physical(outside).is_nan(), "{outside}");
        }
        for outside in [150.1, -40.1, f64::NAN, f64::NEG_INFINITY] {
            assert!(sensor.stored(outside).is_nan(), "{outside}");
        }
        assert_eq!(sensor.step(50.0), 1.0);
        assert_eq!(sensor.step(100.0), 0.5);
        assert_eq!(sensor.step(0.0), 1.0);
        assert_eq!(sensor.step(400.0), 0.2);
        assert_eq!(sensor.step(401.0), 0.0);
        assert_eq!(sensor.stored_range(0.0, 100.0), Some([50.0, 200.0]));
        assert_eq!(sensor.stored_range(-100.0, 0.0), Some([200.0, 400.0]));
        assert_eq!(sensor.stored_range(151.0, 200.0), None);
        assert_eq!(sensor.stored_range(1.0, 0.0), None);
    }

    #[test]
    fn a_flat_part_has_no_single_stored_value() {
        let clamped = points(&[[0.0, -40.0], [10.0, -40.0], [20.0, 60.0], [30.0, 60.0]]).unwrap();
        assert_eq!(clamped.physical(5.0), -40.0);
        assert_eq!(clamped.step(5.0), 0.0);
        assert!(clamped.stored(-40.0).is_nan());
        assert!(clamped.stored(60.0).is_nan());
        assert_eq!(clamped.stored(10.0), 15.0);
        // All stored values with an allowed physical one.
        assert_eq!(clamped.stored_range(-40.0, 60.0), Some([0.0, 30.0]));
        assert_eq!(clamped.stored_range(10.0, 60.0), Some([15.0, 30.0]));
        assert_eq!(clamped.stored_range(-40.0, -40.0), Some([0.0, 10.0]));
    }

    #[test]
    fn single_points_have_nothing_between_them() {
        // Ratio of a gear; two positions of the lever mean the same one.
        let gears = points(&[[1.0, 3.5], [2.0, 2.0], [3.0, 2.0], [5.0, 0.8]]).unwrap();
        let single = gears.clone().single(true);
        assert!(single != gears && single.clone().single(false) == gears);
        for (stored, physical) in [(1.0, 3.5), (2.0, 2.0), (3.0, 2.0), (5.0, 0.8)] {
            assert_eq!(single.physical(stored), physical);
        }
        for none in [0.0, 1.5, 4.0, 6.0, f64::NAN, f64::INFINITY] {
            assert!(single.physical(none).is_nan(), "{none}");
        }
        assert_eq!((single.stored(3.5), single.stored(0.8)), (1.0, 5.0));
        for none in [2.0, 1.0, 0.0, 4.0, f64::NAN] {
            assert!(single.stored(none).is_nan(), "{none}");
        }
        assert_eq!(single.stored_range(1.0, 3.0), Some([2.0, 3.0]));
        assert_eq!(single.stored_range(0.0, 9.0), Some([1.0, 5.0]));
        assert_eq!(single.stored_range(2.5, 3.0), None);
        assert_eq!(single.step(1.0), 0.0);
    }

    #[test]
    fn unclear_tables_are_refused() {
        for (wrong, error) in [
            (&[[0.0, 1.0]][..], PointsError::Count),
            (&[[0.0, 1.0]; MAX_POINTS + 1], PointsError::Count),
            (&[[0.0, 1.0], [0.0, 2.0]], PointsError::Stored),
            (&[[1.0, 1.0], [0.0, 2.0]], PointsError::Stored),
            (&[[0.0, 1.0], [1.0, 1.0]], PointsError::Physical),
            (&[[0.0, 1.0], [1.0, 3.0], [2.0, 2.0]], PointsError::Physical),
            (&[[0.0, 3.0], [1.0, 1.0], [2.0, 2.0]], PointsError::Physical),
            (&[[0.0, 1.0], [f64::NAN, 2.0]], PointsError::Number),
            (&[[0.0, f64::MIN], [1.0, f64::MAX]], PointsError::Number),
        ] {
            assert_eq!(points(wrong), Err(error), "{wrong:?}");
        }
        let text = serde_json::to_string(&points(&[[0.0, 1.5], [1.0, 2.0]]).unwrap()).unwrap();
        assert_eq!(text, "[[0.0,1.5],[1.0,2.0]]");
        assert!(serde_json::from_str::<Points>(&text).is_ok());
        assert!(serde_json::from_str::<Points>("[[0,1]]").is_err());
    }
}
