//! Explicit curve and map semantics for calibration arrays (REQ-XCP-UX-009).
//!
//! An ordinary DWARF array is never interpreted as a curve or map. Only a
//! project metadata record that declares the characteristic, its axes and
//! (for maps) the storage order turns an array into one. The declaration is
//! checked against the selected artifact's actual array extents each time it
//! is resolved; nothing is cached across builds and no target memory is read.

use serde::Deserialize;

/// Explicit, verified application of a complete value set.
pub mod apply;
pub mod compare;

use super::{
    dwarf::Catalog,
    metadata::{Definitions, ResolutionError, SymbolRef},
};

/// Inclusive upper bound of points per axis.
pub const MAX_AXIS_POINTS: usize = 1024;
/// Upper bound of map cells (`x * y`), keeping editors and checks bounded.
pub const MAX_MAP_CELLS: u64 = 65_536;
const MAX_NAME: usize = 256;

/// Which axis varies slowest in the stored array. It is a declared fact,
/// never guessed from DWARF extents or names.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MapOrder {
    /// `values[x][y]`: the first DWARF dimension is the x axis.
    XMajor,
    /// `values[y][x]`: the first DWARF dimension is the y axis.
    YMajor,
}

/// Axis breakpoints, either fixed in the project or read from another
/// one-dimensional array symbol of the same artifact.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Axis {
    /// Finite, strictly increasing breakpoints in physical units.
    Fixed {
        points: Vec<f64>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        unit: Option<String>,
    },
    /// Breakpoints stored in the ECU; their conversion and unit come from
    /// the axis symbol's own metadata.
    Symbol { symbol: SymbolRef },
}

/// Declared characteristic of one calibration array.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Characteristic {
    /// One value per x breakpoint.
    Curve { x: Axis },
    /// One value per (x, y) breakpoint pair, stored in the declared order.
    Map { x: Axis, y: Axis, order: MapOrder },
}

/// Resolved shape of a characteristic against one artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shape {
    pub x: u64,
    /// `None` for a curve.
    pub y: Option<u64>,
    /// `None` for a curve.
    pub order: Option<MapOrder>,
}

impl Shape {
    /// Values in the characteristic.
    #[must_use]
    pub fn cells(self) -> u64 {
        self.x * self.y.unwrap_or(1)
    }

    /// Zero-based DWARF ordinals of the value at breakpoint `(x, y)`.
    /// Returns `None` outside the shape. A curve ignores `y` only if it is 0.
    #[must_use]
    pub fn ordinals(self, x: u64, y: u64) -> Option<Vec<u64>> {
        if x >= self.x {
            return None;
        }
        match (self.y, self.order) {
            (None, _) => (y == 0).then(|| vec![x]),
            (Some(rows), Some(MapOrder::XMajor)) if y < rows => Some(vec![x, y]),
            (Some(rows), Some(MapOrder::YMajor)) if y < rows => Some(vec![y, x]),
            _ => None,
        }
    }
}

/// Why a declared characteristic does not fit the selected artifact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShapeError {
    /// The characteristic symbol itself does not resolve.
    Values(ResolutionError),
    /// An axis symbol does not resolve.
    AxisSymbol {
        axis: AxisName,
        error: ResolutionError,
    },
    /// The value symbol is not an array of the declared rank.
    ValueRank { expected: usize, actual: usize },
    /// An axis symbol is not a one-dimensional array.
    AxisRank { axis: AxisName, actual: usize },
    /// Axis length and the matching value dimension differ.
    LengthMismatch {
        axis: AxisName,
        axis_points: u64,
        dimension: u64,
    },
    /// The map has more cells than [`MAX_MAP_CELLS`] or an axis exceeds
    /// [`MAX_AXIS_POINTS`].
    TooLarge,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AxisName {
    X,
    Y,
}

impl Axis {
    /// Static validity: bounded, finite, strictly increasing fixed points
    /// and valid names; symbol axes are checked when resolved.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Fixed { points, name, unit } => {
                (2..=MAX_AXIS_POINTS).contains(&points.len())
                    && points.iter().all(|value| value.is_finite())
                    && points.windows(2).all(|pair| pair[0] < pair[1])
                    && name.as_deref().is_none_or(text_valid)
                    && unit.as_deref().is_none_or(text_valid)
            }
            Self::Symbol { symbol } => symbol.is_valid(),
        }
    }

    fn symbol(&self) -> Option<&SymbolRef> {
        match self {
            Self::Symbol { symbol } => Some(symbol),
            Self::Fixed { .. } => None,
        }
    }
}

fn text_valid(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_NAME && !value.chars().any(char::is_control)
}

impl Characteristic {
    /// Static validity. `owner` is the symbol the declaration belongs to; an
    /// axis may not refer to it, and the two map axes may not share a symbol.
    #[must_use]
    pub fn is_valid_for(&self, owner: &SymbolRef) -> bool {
        let axes = self.axes();
        axes.iter().all(|(_, axis)| axis.is_valid())
            && axes.iter().all(|(_, axis)| axis.symbol() != Some(owner))
            && match axes[..] {
                [(_, x), (_, y)] => x.symbol().is_none() || x.symbol() != y.symbol(),
                _ => true,
            }
            && self
                .fixed_cells()
                .is_none_or(|cells| cells <= MAX_MAP_CELLS)
    }

    fn axes(&self) -> Vec<(AxisName, &Axis)> {
        match self {
            Self::Curve { x } => vec![(AxisName::X, x)],
            Self::Map { x, y, .. } => vec![(AxisName::X, x), (AxisName::Y, y)],
        }
    }

    fn fixed_cells(&self) -> Option<u64> {
        let fixed = |axis: &Axis| match axis {
            Axis::Fixed { points, .. } => Some(points.len() as u64),
            Axis::Symbol { .. } => None,
        };
        match self {
            Self::Curve { x } => fixed(x),
            Self::Map { x, y, .. } => fixed(x).zip(fixed(y)).map(|(x, y)| x * y),
        }
    }

    /// Checks the declaration against the artifact's actual array extents.
    /// Rank, axis lengths and the declared map order must all agree; nothing
    /// is padded, truncated or transposed to make a mismatch fit.
    pub fn resolve_shape(
        &self,
        definitions: &Definitions,
        catalog: &Catalog<'_>,
        symbol: &SymbolRef,
    ) -> Result<Shape, ShapeError> {
        let values = definitions
            .resolve(catalog, symbol)
            .map_err(ShapeError::Values)?;
        let extents = catalog
            .array_extents(values.ty().id)
            .map_err(|error| ShapeError::Values(ResolutionError::Layout(error)))?;
        let axis_points = |name: AxisName, axis: &Axis| -> Result<u64, ShapeError> {
            match axis {
                Axis::Fixed { points, .. } => Ok(points.len() as u64),
                Axis::Symbol { symbol } => {
                    let resolved = definitions
                        .resolve(catalog, symbol)
                        .map_err(|error| ShapeError::AxisSymbol { axis: name, error })?;
                    let extents = catalog.array_extents(resolved.ty().id).map_err(|error| {
                        ShapeError::AxisSymbol {
                            axis: name,
                            error: ResolutionError::Layout(error),
                        }
                    })?;
                    match extents[..] {
                        [points] => Ok(points),
                        _ => Err(ShapeError::AxisRank {
                            axis: name,
                            actual: extents.len(),
                        }),
                    }
                }
            }
        };
        let check = |axis: AxisName, axis_points: u64, dimension: u64| {
            if axis_points == dimension {
                Ok(())
            } else {
                Err(ShapeError::LengthMismatch {
                    axis,
                    axis_points,
                    dimension,
                })
            }
        };
        let rank = |expected: usize| ShapeError::ValueRank {
            expected,
            actual: extents.len(),
        };
        let bounded = |points: u64| points as usize <= MAX_AXIS_POINTS && points >= 2;
        let shape = match self {
            Self::Curve { x } => {
                let [dimension] = extents[..] else {
                    return Err(rank(1));
                };
                let points = axis_points(AxisName::X, x)?;
                check(AxisName::X, points, dimension)?;
                Shape {
                    x: points,
                    y: None,
                    order: None,
                }
            }
            Self::Map { x, y, order } => {
                let [first, second] = extents[..] else {
                    return Err(rank(2));
                };
                let (x_dim, y_dim) = match order {
                    MapOrder::XMajor => (first, second),
                    MapOrder::YMajor => (second, first),
                };
                let x_points = axis_points(AxisName::X, x)?;
                let y_points = axis_points(AxisName::Y, y)?;
                check(AxisName::X, x_points, x_dim)?;
                check(AxisName::Y, y_points, y_dim)?;
                Shape {
                    x: x_points,
                    y: Some(y_points),
                    order: Some(*order),
                }
            }
        };
        if !bounded(shape.x)
            || shape.y.is_some_and(|y| !bounded(y))
            || shape.cells() > MAX_MAP_CELLS
        {
            return Err(ShapeError::TooLarge);
        }
        Ok(shape)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xcp::metadata::SymbolKey;

    fn symbol(root: &str) -> SymbolRef {
        SymbolRef::Direct {
            selector: SymbolKey {
                root: root.into(),
                unit: None,
                scope: None,
                steps: Vec::new(),
            },
        }
    }

    fn fixed(points: &[f64]) -> Axis {
        Axis::Fixed {
            points: points.to_vec(),
            name: None,
            unit: Some("rpm".into()),
        }
    }

    #[test]
    fn fixed_axes_must_be_bounded_finite_and_strictly_increasing() {
        assert!(fixed(&[0.0, 1.0]).is_valid());
        assert!(!fixed(&[0.0]).is_valid(), "at least two breakpoints");
        assert!(!fixed(&[1.0, 1.0]).is_valid(), "strictly increasing");
        assert!(!fixed(&[2.0, 1.0]).is_valid());
        assert!(!fixed(&[0.0, f64::NAN]).is_valid());
        assert!(!fixed(&[0.0, f64::INFINITY]).is_valid());
        let too_many: Vec<f64> = (0..=MAX_AXIS_POINTS).map(|i| i as f64).collect();
        assert!(!fixed(&too_many).is_valid());
        assert!(!Axis::Fixed {
            points: vec![0.0, 1.0],
            name: Some(String::new()),
            unit: None
        }
        .is_valid());
    }

    #[test]
    fn axes_never_refer_to_their_own_values_or_share_a_symbol() {
        let owner = symbol("table");
        let curve = Characteristic::Curve {
            x: Axis::Symbol {
                symbol: owner.clone(),
            },
        };
        assert!(!curve.is_valid_for(&owner));
        let shared = Characteristic::Map {
            x: Axis::Symbol {
                symbol: symbol("axis"),
            },
            y: Axis::Symbol {
                symbol: symbol("axis"),
            },
            order: MapOrder::YMajor,
        };
        assert!(!shared.is_valid_for(&owner));
        let ok = Characteristic::Map {
            x: Axis::Symbol {
                symbol: symbol("axis_x"),
            },
            y: fixed(&[0.0, 1.0, 2.0]),
            order: MapOrder::XMajor,
        };
        assert!(ok.is_valid_for(&owner));
    }

    #[test]
    fn oversized_fixed_maps_are_refused() {
        let points: Vec<f64> = (0..300).map(f64::from).collect();
        let map = Characteristic::Map {
            x: fixed(&points),
            y: fixed(&points),
            order: MapOrder::YMajor,
        };
        assert!(!map.is_valid_for(&symbol("table")));
    }

    #[test]
    fn ordinals_follow_the_declared_storage_order() {
        let curve = Shape {
            x: 4,
            y: None,
            order: None,
        };
        assert_eq!(curve.ordinals(3, 0), Some(vec![3]));
        assert_eq!(curve.ordinals(4, 0), None);
        assert_eq!(curve.ordinals(0, 1), None);
        let y_major = Shape {
            x: 3,
            y: Some(2),
            order: Some(MapOrder::YMajor),
        };
        assert_eq!(y_major.ordinals(2, 1), Some(vec![1, 2]));
        assert_eq!(y_major.cells(), 6);
        let x_major = Shape {
            order: Some(MapOrder::XMajor),
            ..y_major
        };
        assert_eq!(x_major.ordinals(2, 1), Some(vec![2, 1]));
        assert_eq!(x_major.ordinals(1, 2), None);
    }
}
