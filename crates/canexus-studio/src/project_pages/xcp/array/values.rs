//! Text, arithmetic and clipboard format of the values in the XCP Array
//! widget. Nothing is rounded into range or clipped silently.

use canexus_core::xcp::scalar::{ParseError, RawValue, ScalarType};

use super::super::blocks::Block;
use super::{
    grid::{Marked, Shape},
    numbers::Numbers,
};

/// Change of all selected values at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operation {
    Set,
    Add,
    Multiply,
}

pub(super) fn parse_problem(error: ParseError, kind: ScalarType) -> String {
    match (error, kind.integer_range()) {
        (ParseError::Empty, _) => "a value is missing".into(),
        (ParseError::OutOfRange, Some((min, max))) => {
            format!("this type holds {min} to {max}")
        }
        (ParseError::OutOfRange, None) => "too large for this type".into(),
        (ParseError::Syntax, Some(_)) => "not a whole number".into(),
        (ParseError::Syntax, None) if kind == ScalarType::Bool => "use 0 or 1".into(),
        (ParseError::Syntax, None) => "not a number; use a point for decimals".into(),
    }
}

pub(super) fn number(value: RawValue) -> f64 {
    match value {
        RawValue::Unsigned(value) => value as f64,
        RawValue::Signed(value) => value as f64,
        RawValue::Float32Bits(bits) => f64::from(f32::from_bits(bits)),
        RawValue::Float64Bits(bits) => f64::from_bits(bits),
        RawValue::Bool(value) => f64::from(u8::from(value)),
    }
}

/// `value` as a number for charts and colors.
pub(super) fn finite(value: RawValue) -> Option<f64> {
    Some(number(value)).filter(|value| value.is_finite())
}

/// Calculates one new value, or says why there is none.
pub(super) fn calculate(
    kind: ScalarType,
    operation: Operation,
    operand: &str,
    current: Option<RawValue>,
) -> Result<RawValue, String> {
    let problem = |error| parse_problem(error, kind);
    if operation == Operation::Set {
        return kind.parse(operand).map_err(problem);
    }
    let current = current.ok_or("read the values first")?;
    if kind == ScalarType::Bool {
        return Err("true and false can only be set".into());
    }
    let operand = operand.trim();
    let factor: f64 = operand
        .parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .ok_or("not a number; use a point for decimals")?;
    let text = if kind.integer_range().is_some() {
        let exact = match current {
            RawValue::Unsigned(value) => i128::from(value),
            RawValue::Signed(value) => i128::from(value),
            _ => return Err("unexpected type".into()),
        };
        let whole: Option<i128> = operand.parse().ok();
        match (operation, whole) {
            (Operation::Add, Some(add)) => exact.checked_add(add),
            (Operation::Multiply, Some(by)) => exact.checked_mul(by),
            // Beyond 2^53 a fraction can no longer be calculated exactly.
            _ if exact.unsigned_abs() > 1 << 53 => {
                return Err("too large to calculate with a fraction".into());
            }
            (Operation::Add, None) => Some((exact as f64 + factor).round() as i128),
            _ => Some((exact as f64 * factor).round() as i128),
        }
        .ok_or_else(|| problem(ParseError::OutOfRange))?
        .to_string()
    } else {
        let current = number(current);
        let result = if operation == Operation::Add {
            current + factor
        } else {
            current * factor
        };
        if !result.is_finite() {
            return Err(problem(ParseError::OutOfRange));
        }
        result.to_string()
    };
    kind.parse(&text).map_err(problem)
}

/// Exact text, decimal or hexadecimal for integers.
pub(super) fn text(value: RawValue, kind: ScalarType, hex: bool) -> String {
    let digits = kind.bytes() * 2;
    match value {
        RawValue::Unsigned(value) if hex => format!("0x{value:0digits$X}"),
        // A minus sign and the magnitude, so the text can be typed again.
        RawValue::Signed(value) if hex => {
            let sign = if value < 0 { "-" } else { "" };
            format!("{sign}0x{:0digits$X}", value.unsigned_abs())
        }
        value => value.to_string(),
    }
}

/// Characters a cell has room for.
pub(super) fn width(kind: ScalarType, hex: bool) -> usize {
    match kind {
        ScalarType::Unsigned(width) if hex => width.bytes() * 2 + 2,
        ScalarType::Signed(width) if hex => width.bytes() * 2 + 3,
        ScalarType::Unsigned(_) | ScalarType::Signed(_) => kind
            .integer_range()
            .map_or(10, |(min, max)| {
                min.to_string().len().max(max.to_string().len())
            })
            .max(5),
        ScalarType::Float32 | ScalarType::Float64 => 11,
        ScalarType::Bool => 5,
    }
}

/// [`text`], or a rounded scientific notation if it does not fit. A number is
/// never cut off: that would show another value.
pub(super) fn fitted(value: RawValue, kind: ScalarType, hex: bool, width: usize) -> String {
    let exact = text(value, kind, hex);
    if exact.chars().count() <= width {
        return exact;
    }
    let value = number(value);
    let plain = (0.01..1e9).contains(&value.abs());
    (0..width)
        .rev()
        .map(|digits| {
            if plain {
                format!("{value:.digits$}")
            } else {
                format!("{value:.digits$e}")
            }
        })
        .find(|text| text.len() <= width)
        .unwrap_or(exact)
}

/// Smallest and largest shown value.
pub(super) fn range(block: &Block, numbers: &Numbers) -> Option<(f64, f64)> {
    let values = block.values.as_ref()?;
    (0..values.len() as u32)
        .filter_map(|index| numbers.number(block.shown(index)?))
        .fold(None, |range, value| {
            let (min, max) = range.unwrap_or((value, value));
            Some((min.min(value), max.max(value)))
        })
}

/// Position of a value in the range, 0 to 1; none if all values are equal.
pub(super) fn share(value: f64, (min, max): (f64, f64)) -> Option<f32> {
    // Halved, because the range of two large values may not be finite.
    let span = max / 2.0 - min / 2.0;
    (span > 0.0).then(|| (((value / 2.0 - min / 2.0) / span) as f32).clamp(0.0, 1.0))
}

/// The selected values as tab-separated text, new values included.
pub(super) fn copy(block: &Block, numbers: &Numbers, shape: Shape, marked: Marked) -> String {
    let (rows, columns) = marked.bounds(shape);
    (rows[0]..=rows[1])
        .map(|row| {
            (columns[0]..=columns[1])
                .filter_map(|column| shape.at(row, column))
                .map(|index| {
                    block
                        .shown(index)
                        .map(|value| numbers.exact(value))
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// New values from tab-separated text, starting at the first selected cell.
/// A single value fills the selection. One unusable cell refuses all.
pub(super) fn paste(
    numbers: &Numbers,
    text: &str,
    shape: Shape,
    marked: Marked,
) -> Result<Vec<(u32, RawValue)>, String> {
    let text = text.trim_end_matches(['\r', '\n']);
    if text.trim().is_empty() {
        return Err("The clipboard holds no values".into());
    }
    let mut rows = Vec::new();
    let mut cells = 0;
    for (row, line) in text.lines().enumerate() {
        let mut values = Vec::new();
        for (column, cell) in line.split('\t').enumerate() {
            cells += 1;
            if cells > shape.len {
                return Err("The pasted text has more values than the array".into());
            }
            values.push(numbers.parse(cell).map_err(|reason| {
                format!(
                    "Nothing pasted: row {}, column {} ({}): {}",
                    row + 1,
                    column + 1,
                    cell.trim().chars().take(24).collect::<String>(),
                    reason
                )
            })?);
        }
        rows.push(values);
    }
    if let [row] = &rows[..] {
        if let [value] = row[..] {
            return Ok(marked
                .indices(shape)
                .into_iter()
                .map(|index| (index, value))
                .collect());
        }
    }
    let ([first_row, _], [first_column, _]) = marked.bounds(shape);
    let mut result = Vec::new();
    for (row, values) in (first_row..).zip(rows) {
        for (column, value) in (first_column..).zip(values) {
            let index = shape
                .at(row, column)
                .ok_or("Nothing pasted: the values do not fit from the selected cell")?;
            result.push((index, value));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::scalar::Width;

    const U16: ScalarType = ScalarType::Unsigned(Width::Two);
    const I16: ScalarType = ScalarType::Signed(Width::Two);

    fn u16() -> Numbers {
        Numbers::stored(U16, false)
    }

    fn float(value: f32) -> RawValue {
        RawValue::Float32Bits(value.to_bits())
    }

    #[test]
    fn calculations_never_clip_or_wrap() {
        use Operation::{Add, Multiply, Set};
        let run = |kind, op, text, value| calculate(kind, op, text, Some(value));
        let u = RawValue::Unsigned;
        assert_eq!(run(U16, Add, "10", u(5)), Ok(u(15)));
        assert_eq!(run(U16, Multiply, "1.1", u(1000)), Ok(u(1100)));
        assert!(run(U16, Add, "-6", u(5)).is_err());
        assert!(run(U16, Multiply, "2", u(40_000)).is_err());
        assert_eq!(
            run(I16, Multiply, "-0.5", RawValue::Signed(5)),
            Ok(RawValue::Signed(-3))
        );
        assert_eq!(
            run(ScalarType::Float32, Add, "0.5", float(1.0)),
            Ok(float(1.5))
        );
        assert!(run(ScalarType::Float32, Multiply, "1e30", float(1e30)).is_err());
        assert!(run(U16, Add, "nan", u(5)).is_err());
        assert_eq!(calculate(U16, Set, "0x10", None), Ok(u(16)));
        assert!(calculate(U16, Add, "1", None).is_err());
        let wide = ScalarType::Unsigned(Width::Eight);
        assert_eq!(run(wide, Add, "-1", u(u64::MAX)), Ok(u(u64::MAX - 1)));
        assert!(run(wide, Multiply, "0.5", u(u64::MAX)).is_err());
    }

    #[test]
    fn hexadecimal_text_can_be_typed_again() {
        for (kind, value, shown) in [
            (U16, RawValue::Unsigned(0x2A), "0x002A"),
            (I16, RawValue::Signed(-2), "-0x0002"),
            (I16, RawValue::Signed(-32768), "-0x8000"),
        ] {
            assert_eq!(text(value, kind, true), shown);
            assert_eq!(kind.parse(shown), Ok(value));
            assert!(shown.len() <= width(kind, true));
        }
    }

    #[test]
    fn a_long_number_is_rounded_not_cut_off() {
        let kind = ScalarType::Float64;
        let show = |value: f64| fitted(RawValue::Float64Bits(value.to_bits()), kind, false, 11);
        assert_eq!(show(0.5), "0.5");
        assert_eq!(show(1.0 / 3.0), "0.333333333");
        for value in [
            1.0 / 3.0,
            -2.0 / 3.0,
            123_456_789_012_345.0,
            -1.234_567_8e-100,
        ] {
            let text = show(value);
            assert!(text.len() <= 11, "{text}");
            let back: f64 = text.parse().unwrap();
            assert!((back / value - 1.0).abs() < 1e-3, "{text} for {value}");
        }
    }

    #[test]
    fn pasting_is_all_or_nothing() {
        let shape = Shape::new(6, &[2, 3], false, 0);
        let at = |index| Marked::cell(index);
        let u = RawValue::Unsigned;
        assert_eq!(
            paste(&u16(), "1\t2\r\n3\t4\r\n", shape, at(1)),
            Ok(vec![(1, u(1)), (2, u(2)), (4, u(3)), (5, u(4))])
        );
        assert!(paste(&u16(), "1\t2\n3\t4", shape, at(2)).is_err());
        assert!(paste(&u16(), "1\t2\t3\n4\t5\t6\n7", shape, at(0)).is_err());
        let error = paste(&u16(), "1\t2,5", shape, at(0)).unwrap_err();
        assert!(error.contains("row 1, column 2"), "{error}");
        assert_eq!(
            paste(&u16(), "7", shape, Marked::all(shape)).unwrap().len(),
            6
        );
    }

    #[test]
    fn copied_text_pastes_back_unchanged() {
        let shape = Shape::new(4, &[2, 2], false, 0);
        let values = vec![float(0.1), float(-1.5), float(3e20), float(7.0)];
        let block = super::super::super::blocks::tests::block(None, values.clone());
        let numbers = Numbers::stored(ScalarType::Float32, false);
        let text = copy(&block, &numbers, shape, Marked::all(shape));
        let back = paste(&numbers, &text, shape, Marked::cell(0)).unwrap();
        assert_eq!(back.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), values);
    }
}
