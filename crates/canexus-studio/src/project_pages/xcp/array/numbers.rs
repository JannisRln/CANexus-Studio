//! How the XCP Array shows and takes its values: as stored, or converted to
//! the unit of the parameter (REQ-CAL-011).
//!
//! New values, saved limits, the comparison with a set and the transfer always have
//! stored values. Only text that is shown or typed is converted.

use canexus_core::xcp::scalar::{RawValue, ScalarType};
use canexus_project::{xcp_conversions::Conversion, xcp_limits::Limits};
use canexus_studio::design_system::components::StatusKind;

use super::{
    limits,
    values::{self, Operation},
};

#[derive(Clone, Debug)]
pub(super) struct Numbers {
    kind: ScalarType,
    hex: bool,
    /// Calculation from the stored values, also if they are shown as stored.
    conversion: Option<Conversion>,
    converts: bool,
    /// Decimals of all whole stored values in the unit, if they are few.
    decimals: Option<usize>,
    /// Unit of the shown values.
    unit: String,
    /// Why the values are not shown in their unit.
    pub(super) note: Option<(StatusKind, &'static str)>,
}

impl Numbers {
    /// Values as they are stored.
    pub(super) fn stored(kind: ScalarType, hex: bool) -> Self {
        Self {
            kind,
            hex,
            conversion: None,
            converts: false,
            decimals: None,
            unit: String::new(),
            note: None,
        }
    }

    /// Values of the parameter `path`, in its unit unless `stored` or `hex`.
    pub(super) fn of(
        ecu: Option<&str>,
        path: &str,
        kind: ScalarType,
        stored: bool,
        hex: bool,
    ) -> Self {
        let mut numbers = Self::stored(kind, hex);
        let Some(ecu) = ecu else {
            return numbers;
        };
        if limits::converted_inside(ecu, path) {
            numbers.note = Some((
                StatusKind::Neutral,
                "Stored values: single elements have their own conversion",
            ));
            return numbers;
        }
        let conversion = match limits::conversion_of_path(ecu, path) {
            None => return numbers,
            Some(Err(_)) => {
                numbers.note = Some((
                    StatusKind::Warning,
                    "Stored values: the conversion in the project cannot be used",
                ));
                return numbers;
            }
            Some(Ok(conversion)) => conversion,
        };
        if conversion.is_identity() {
            numbers.unit = conversion.unit;
        } else if kind == ScalarType::Bool {
            // True and false have no unit.
        } else if kind.integer_range().is_some() && kind.bytes() == 8 {
            numbers.note = Some((
                StatusKind::Neutral,
                "Stored values: a conversion of 64 bit values is not exact",
            ));
        } else {
            numbers.converts = !stored && !hex;
            if numbers.converts {
                numbers.unit.clone_from(&conversion.unit);
            }
            if kind.integer_range().is_some() {
                numbers.decimals = decimals(&conversion);
            }
            numbers.conversion = Some(conversion);
        }
        numbers
    }

    /// Whether the stored values can be shown in another way.
    pub(super) fn convertible(&self) -> bool {
        self.conversion.is_some()
    }

    /// The conversion that the shown values have.
    pub(super) fn conversion(&self) -> Option<&Conversion> {
        self.conversion.as_ref().filter(|_| self.converts)
    }

    pub(super) fn unit(&self) -> &str {
        &self.unit
    }

    /// The conversion of limits that are shown or typed. Between two limits of
    /// a reciprocal can be 0, and limits can be outside a table, so both keep
    /// stored values.
    fn limit_conversion(&self) -> Option<&Conversion> {
        self.conversion()
            .filter(|conversion| conversion.is_linear())
    }

    /// What typed limits are in, in words.
    pub(super) fn describe_limits(&self) -> Option<String> {
        if self.conversion().is_some() && self.limit_conversion().is_none() {
            return Some("In stored values".to_owned());
        }
        (!self.unit.is_empty()).then(|| format!("In {}", self.unit))
    }

    /// The lowest and the highest shown value that `limits` allow.
    pub(super) fn shown_limits(&self, limits: Limits) -> [String; 2] {
        let text = |limit: Option<f64>| match (limit, self.limit_conversion()) {
            (None, _) => String::new(),
            (Some(limit), None) => limit.to_string(),
            (Some(limit), Some(conversion)) => {
                limits::physical_number(conversion, RawValue::Float64Bits(limit.to_bits()))
            }
        };
        let mut shown = [text(limits.min), text(limits.max)];
        if self.limits_turn() {
            shown.reverse();
        }
        shown
    }

    /// `limits` with another lowest or highest shown value. The other side
    /// stays exactly as it is.
    pub(super) fn with_limit(&self, limits: Limits, highest: bool, shown: Option<f64>) -> Limits {
        let stored = shown.and_then(|shown| match self.limit_conversion() {
            None => Some(shown),
            Some(conversion) => limits::stored_text(conversion, ScalarType::Float64, shown)
                .parse()
                .ok(),
        });
        if highest == self.limits_turn() {
            Limits {
                min: stored,
                ..limits
            }
        } else {
            Limits {
                max: stored,
                ..limits
            }
        }
    }

    fn limits_turn(&self) -> bool {
        self.limit_conversion().is_some_and(Conversion::falls)
    }

    /// What the values are, in words.
    pub(super) fn describe(&self) -> Option<String> {
        match &self.conversion {
            Some(conversion) if self.converts => Some(limits::formula(conversion)),
            Some(conversion) => Some(format!(
                "stored values; physical is {}",
                limits::formula(conversion)
            )),
            None => (!self.unit.is_empty()).then(|| format!("in {}", self.unit)),
        }
    }

    /// Text without the unit.
    pub(super) fn text(&self, value: RawValue) -> String {
        let Some(conversion) = self.conversion() else {
            return values::text(value, self.kind, self.hex);
        };
        let mut text = limits::physical_number(conversion, value);
        // The same decimals in every cell are easier to compare.
        if let Some(decimals) = self.decimals.filter(|decimals| *decimals > 0) {
            let known = match text.split_once('.') {
                Some((_, known)) => known.len(),
                None => {
                    text.push('.');
                    0
                }
            };
            text.extend(std::iter::repeat_n('0', decimals.saturating_sub(known)));
        }
        text
    }

    pub(super) fn with_unit(&self, value: RawValue) -> String {
        let text = self.text(value);
        let conversion = self.conversion().filter(|_| text == limits::OUTSIDE);
        if let Some(conversion) = conversion {
            limits::no_value(conversion).to_owned()
        } else if self.unit.is_empty() {
            text
        } else {
            format!("{text} {}", self.unit)
        }
    }

    /// Text that gives the same stored value if it is typed again, unless
    /// others of a table share it. Empty outside a table.
    pub(super) fn exact(&self, value: RawValue) -> String {
        let text = self.text(value);
        if text == limits::OUTSIDE {
            return String::new();
        }
        match self.conversion() {
            Some(conversion) if self.parse(&text) != Ok(value) => {
                conversion.to_physical(values::number(value)).to_string()
            }
            _ => text,
        }
    }

    /// [`Self::text`], rounded if it is longer than `width`.
    pub(super) fn fitted(&self, value: RawValue, width: usize) -> String {
        if self.conversion().is_none() {
            return values::fitted(value, self.kind, self.hex, width);
        }
        let text = self.text(value);
        match text.parse::<f64>() {
            Ok(shown) if text.len() > width => values::fitted(
                RawValue::Float64Bits(shown.to_bits()),
                ScalarType::Float64,
                false,
                width,
            ),
            _ => text,
        }
    }

    /// Characters a cell has room for.
    pub(super) fn width(&self) -> usize {
        const MAX: usize = 11;
        if self.conversion().is_some_and(|c| c.table.is_some()) {
            return limits::OUTSIDE.len() + 1;
        }
        let Some((min, max)) = self.kind.integer_range().filter(|_| self.converts) else {
            return values::width(self.kind, self.hex);
        };
        [min, min + 1, 1, 3, max - 1, max]
            .iter()
            .filter_map(|value| self.kind.parse(&value.to_string()).ok())
            .map(|value| self.text(value).chars().count())
            .max()
            .unwrap_or(MAX)
            .clamp(5, MAX)
    }

    /// The shown value as a number for charts and colors.
    pub(super) fn number(&self, value: RawValue) -> Option<f64> {
        let stored = values::finite(value)?;
        let shown = self
            .conversion()
            .map_or(stored, |conversion| conversion.to_physical(stored));
        shown.is_finite().then_some(shown)
    }

    /// The stored value of a typed text; in a unit it is the nearest one.
    pub(super) fn parse(&self, text: &str) -> Result<RawValue, String> {
        match self.conversion() {
            Some(conversion) => self.nearest(conversion, decimal(text)?),
            None => self
                .kind
                .parse(text)
                .map_err(|error| values::parse_problem(error, self.kind)),
        }
    }

    /// Calculates one new value, or says why there is none.
    pub(super) fn calculate(
        &self,
        operation: Operation,
        operand: &str,
        current: Option<RawValue>,
    ) -> Result<RawValue, String> {
        let Some(conversion) = self.conversion() else {
            return values::calculate(self.kind, operation, operand, current);
        };
        if operation == Operation::Set {
            return self.parse(operand);
        }
        let stored = current.ok_or("read the values first")?;
        let operand = decimal(operand)?;
        let now = conversion.to_physical(values::number(stored));
        if now.is_nan() {
            return Err(format!("the value is {}", limits::no_value(conversion)));
        }
        if operation == Operation::Multiply {
            return self.nearest(conversion, now * operand);
        }
        let new = self.nearest(conversion, now + operand)?;
        if new == stored && operand != 0.0 {
            if !conversion.is_linear() {
                return Err("less than half a step of the stored value".into());
            }
            return Err(format!(
                "less than half a step; one step is {}{}",
                conversion.factor.abs(),
                self.suffix()
            ));
        }
        Ok(new)
    }

    fn nearest(&self, conversion: &Conversion, physical: f64) -> Result<RawValue, String> {
        if !physical.is_finite() {
            return Err("too large for this type".into());
        }
        let text = limits::stored_text(conversion, self.kind, physical);
        self.kind.parse(&text).map_err(|error| {
            if let Some(table) = &conversion.table {
                if table.is_single() {
                    return "the table has no single stored value for it".into();
                }
                let mut ends = table.ends().map(|end| end[1]);
                ends.sort_by(f64::total_cmp);
                let [min, max] = ends;
                return if (min..=max).contains(&physical) {
                    "no single stored value of this type has it".into()
                } else {
                    format!("the table goes from {min} to {max}{}", self.suffix())
                };
            }
            let Some((min, max)) = self.kind.integer_range() else {
                return values::parse_problem(error, self.kind);
            };
            if conversion.reciprocal {
                return "no stored value of this type is near it".into();
            }
            let mut ends = [min, max].map(|end| {
                let end = self.kind.parse(&end.to_string());
                end.map_or_else(|_| String::new(), |end| self.text(end))
            });
            if conversion.falls() {
                ends.reverse();
            }
            let [min, max] = ends;
            format!("this type holds {min} to {max}{}", self.suffix())
        })
    }

    fn suffix(&self) -> String {
        if self.unit.is_empty() {
            String::new()
        } else {
            format!(" {}", self.unit)
        }
    }
}

/// Decimals of the step and the offset; `None` for more than 4 and without a
/// step.
fn decimals(conversion: &Conversion) -> Option<usize> {
    if !conversion.is_linear() {
        return None;
    }
    [conversion.factor, conversion.offset]
        .iter()
        .map(|number| {
            let text = number.to_string();
            text.split_once('.')
                .map_or(0, |(_, decimals)| decimals.len())
        })
        .max()
        .filter(|decimals| *decimals <= 4)
}

fn decimal(text: &str) -> Result<f64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("a value is missing".into());
    }
    text.parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .ok_or_else(|| "not a number; use a point for decimals".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::scalar::Width;

    const I16: ScalarType = ScalarType::Signed(Width::Two);
    const PATH: &str = "map";

    fn numbers(kind: ScalarType, entries: &str) -> Numbers {
        limits::set_for_test(entries, "ecu");
        Numbers::of(Some("ecu"), PATH, kind, false, false)
    }

    const DEGREE: &str = "[metadata.map]\nfactor = 0.1\nunit = \"°\"\n";

    #[test]
    fn values_are_shown_and_typed_in_their_unit() {
        let shown = numbers(I16, DEGREE);
        let value = RawValue::Signed;
        assert_eq!(shown.text(value(123)), "12.3");
        assert_eq!(shown.with_unit(value(-3)), "-0.3 °");
        assert_eq!(shown.with_unit(value(120)), "12.0 °");
        assert_eq!(shown.parse(" 12.34 "), Ok(value(123)));
        assert_eq!(shown.width(), "-3276.8".len());
        assert_eq!(shown.number(value(-20)), Some(-2.0));
        for refused in ["", "0x10", "12,3", "nan", "inf"] {
            assert!(shown.parse(refused).is_err(), "{refused}");
        }
        let error = shown.parse("4000").unwrap_err();
        assert_eq!(error, "this type holds -3276.8 to 3276.7 °");
        for stored in [-32768, -1, 0, 7, 32767] {
            let text = shown.exact(value(stored));
            assert_eq!(shown.parse(&text), Ok(value(stored)), "{text}");
        }
    }

    #[test]
    fn limits_are_shown_and_typed_in_the_unit() {
        let range = |min, max| Limits { min, max };
        let shown = numbers(
            I16,
            "[metadata.map]\nfactor = 0.1\noffset = -40\nunit = \"°C\"\n",
        );
        assert_eq!(shown.describe_limits().as_deref(), Some("In °C"));
        let limits = range(Some(100.0), Some(1300.0));
        assert_eq!(shown.shown_limits(limits), ["-30", "90"]);
        assert_eq!(
            shown.with_limit(limits, true, Some(89.9)),
            range(Some(100.0), Some(1299.0))
        );
        assert_eq!(
            shown.with_limit(limits, false, Some(-40.0)),
            range(Some(0.0), Some(1300.0))
        );
        assert_eq!(
            shown.with_limit(limits, false, None),
            range(None, Some(1300.0))
        );
        assert_eq!(shown.shown_limits(range(None, Some(400.0))), ["", "0"]);

        // The highest value is the lowest stored one.
        let falling = numbers(I16, "[metadata.map]\nfactor = -2\n");
        let limits = range(Some(5.0), None);
        assert_eq!(falling.shown_limits(limits), ["", "-10"]);
        assert_eq!(
            falling.with_limit(limits, false, Some(-20.0)),
            range(Some(5.0), Some(10.0))
        );
        assert_eq!(
            falling.with_limit(limits, true, Some(-8.0)),
            range(Some(4.0), None)
        );

        // As stored: chosen by the user, without a calculation, or a reciprocal.
        for (entry, text) in [
            ("unit = \"rpm\"", Some("In rpm")),
            ("min = 1", None),
            ("reciprocal = true\nfactor = 60", Some("In stored values")),
        ] {
            let stored = numbers(I16, &format!("[metadata.map]\n{entry}\n"));
            assert_eq!(stored.describe_limits().as_deref(), text);
            let limits = range(Some(1.0), Some(300.0));
            assert_eq!(stored.shown_limits(limits), ["1", "300"]);
            assert_eq!(
                stored.with_limit(limits, true, Some(20.0)),
                range(Some(1.0), Some(20.0))
            );
        }
    }

    #[test]
    fn a_calculation_works_in_the_unit() {
        use Operation::{Add, Multiply, Set};
        let shown = numbers(I16, "[metadata.map]\nfactor = 0.5\noffset = -40\n");
        let value = RawValue::Signed;
        let run = |operation, operand| shown.calculate(operation, operand, Some(value(100)));
        // 100 is 10.
        assert_eq!(run(Set, "20"), Ok(value(120)));
        assert_eq!(run(Add, "1.5"), Ok(value(103)));
        assert_eq!(run(Multiply, "2"), Ok(value(120)));
        assert_eq!(run(Add, "0"), Ok(value(100)));
        assert!(run(Add, "0.1").unwrap_err().contains("one step is 0.5"));
        assert!(run(Multiply, "1e9").is_err());
        assert!(shown.calculate(Add, "1", None).is_err());
    }

    #[test]
    fn a_falling_conversion_turns_the_range() {
        let shown = numbers(
            ScalarType::Unsigned(Width::One),
            "[metadata.map]\nfactor = -1\noffset = 10\n",
        );
        let error = shown.parse("11").unwrap_err();
        assert_eq!(error, "this type holds -245 to 10");
    }

    #[test]
    fn a_reciprocal_has_no_steps_and_no_value_for_0() {
        use Operation::{Add, Multiply};
        let shown = numbers(
            ScalarType::Unsigned(Width::Two),
            "[metadata.map]\nreciprocal = true\nfactor = 60000\nunit = \"rpm\"\n",
        );
        let value = RawValue::Unsigned;
        assert_eq!(shown.with_unit(value(20)), "3000 rpm");
        assert_eq!(shown.parse("1500"), Ok(value(40)));
        assert_eq!(shown.number(value(0)), None);
        let run = |operation, operand| shown.calculate(operation, operand, Some(value(20)));
        assert_eq!(run(Multiply, "2"), Ok(value(10)));
        assert_eq!(
            run(Add, "1"),
            Err("less than half a step of the stored value".into())
        );
        let near = Err("no stored value of this type is near it".to_owned());
        for text in ["0", "0.1", "1e9", "-5"] {
            assert_eq!(shown.parse(text), near, "{text}");
        }
        for stored in [1, 7, 999, 65_535] {
            assert_eq!(shown.parse(&shown.exact(value(stored))), Ok(value(stored)));
        }
        assert_eq!(shown.width(), "0.915541".len());
    }

    #[test]
    fn a_table_has_an_end_and_flat_parts() {
        use Operation::{Add, Multiply};
        let shown = numbers(
            ScalarType::Unsigned(Width::Two),
            "[metadata.map]\ntable = [[10, 150], [110, 50], [200, 50]]\nunit = \"°C\"\n",
        );
        let value = RawValue::Unsigned;
        assert_eq!(shown.with_unit(value(20)), "140 °C");
        assert_eq!(shown.with_unit(value(9)), "outside the table");
        assert_eq!(shown.text(value(9)), "outside");
        assert_eq!(shown.number(value(9)), None);
        assert_eq!(shown.exact(value(9)), "");
        assert_eq!(shown.fitted(value(201), shown.width()), "outside");
        assert_eq!(shown.parse("140.4"), Ok(value(20)));
        let outside = Err("the table goes from 50 to 150 °C".to_owned());
        assert_eq!(shown.parse("151"), outside);
        assert_eq!(shown.parse("0"), outside);
        let shared = Err("no single stored value of this type has it".to_owned());
        assert_eq!(shown.parse("50"), shared);
        let run =
            |stored, operation, operand| shown.calculate(operation, operand, Some(value(stored)));
        assert_eq!(run(20, Multiply, "0.5"), Ok(value(90)));
        assert_eq!(run(20, Add, "10"), Ok(value(10)));
        assert_eq!(run(20, Add, "11"), outside);
        let none = Err("the value is outside the table".to_owned());
        assert_eq!(run(9, Add, "1"), none);
        assert_eq!(shown.describe_limits().as_deref(), Some("In stored values"));
    }

    #[test]
    fn a_table_of_single_values_takes_only_these() {
        use Operation::Add;
        let shown = numbers(
            ScalarType::Unsigned(Width::One),
            "[metadata.map]\ntable = [[1, 3.52], [2, 2.1], [4, 1]]\ninterpolate = false\n",
        );
        let value = RawValue::Unsigned;
        assert_eq!(shown.text(value(1)), "3.52");
        assert_eq!(shown.with_unit(value(3)), "not in the table");
        assert_eq!(shown.parse("2.1"), Ok(value(2)));
        let none = Err("the table has no single stored value for it".to_owned());
        assert_eq!(shown.parse("1.5"), none);
        let run = |stored, operand| shown.calculate(Add, operand, Some(value(stored)));
        assert_eq!(run(2, "-1.1"), Ok(value(4)));
        assert_eq!(run(2, "0.1"), none);
        assert_eq!(run(3, "1"), Err("the value is not in the table".to_owned()));
    }

    #[test]
    fn whole_values_have_the_decimals_of_their_step() {
        for (entry, text) in [
            ("factor = 0.25\noffset = 0.5", "1.75"),
            ("factor = 0.02", "0.10"),
            ("factor = 10", "50"),
            ("factor = 0.0078125", "0.0390625"),
        ] {
            let shown = numbers(I16, &format!("[metadata.map]\n{entry}\n"));
            assert_eq!(shown.text(RawValue::Signed(5)), text);
            assert_eq!(shown.fitted(RawValue::Signed(5), 11), text);
        }
    }

    #[test]
    fn exact_text_of_a_float_gives_the_same_value() {
        let shown = numbers(ScalarType::Float32, "[metadata.map]\nfactor = 3.6\n");
        for number in [0.123_456_79_f32, 1.0 / 3.0, 16_777_215.0, -1.5e-20] {
            let value = RawValue::Float32Bits(number.to_bits());
            assert_eq!(shown.parse(&shown.exact(value)), Ok(value), "{number}");
        }
    }

    #[test]
    fn values_stay_as_stored_where_a_conversion_would_mislead() {
        let value = RawValue::Unsigned(5);
        let u16 = ScalarType::Unsigned(Width::Two);
        let own = numbers(u16, &format!("{DEGREE}[metadata.\"map[1]\"]\nfactor = 2\n"));
        assert!(own.note.is_some() && !own.convertible());
        assert_eq!(own.with_unit(value), "5");
        let broken = numbers(u16, "[metadata.map]\nfactor = 0\n");
        assert_eq!(broken.note.unwrap().0, StatusKind::Warning);
        let wide = numbers(ScalarType::Unsigned(Width::Eight), DEGREE);
        assert!(wide.note.is_some() && !wide.convertible());
        // Limits of an element are no conversion.
        let limited = numbers(u16, &format!("{DEGREE}[metadata.\"map[1]\"]\nmax = 2\n"));
        assert_eq!(limited.with_unit(value), "0.5 °");
        // Only a unit.
        let unit = numbers(u16, "[metadata.map]\nunit = \"rpm\"\n");
        assert_eq!(unit.with_unit(value), "5 rpm");
        assert_eq!(unit.parse("0x10"), Ok(RawValue::Unsigned(16)));
        // Chosen by the user.
        limits::set_for_test(DEGREE, "ecu");
        for (stored, hex, text) in [(true, false, "5"), (false, true, "0x0005")] {
            let chosen = Numbers::of(Some("ecu"), PATH, u16, stored, hex);
            assert!(chosen.convertible() && chosen.conversion().is_none());
            assert_eq!(chosen.with_unit(value), text);
        }
    }
}
