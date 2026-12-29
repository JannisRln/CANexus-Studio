//! Allowed range, conversion and texts of ECU variables (REQ-CAL-011).
//!
//! They belong to the project (`canexus/metadata`) and apply as soon as
//! they are entered; Save Project publishes them. [`super::measure`] reads
//! them once per frame, the widgets ask for changes, and the host stages
//! those. Whoever writes a value asks [`refusal`] right before sending.

use std::cell::RefCell;

use canexus_core::{
    measurement::xcp::XcpSignalKey,
    xcp::{
        metadata::Points,
        scalar::{RawValue, ScalarType},
    },
};
use canexus_project::{
    discovery::Kind,
    objects::ObjectId,
    xcp_conversions::{self, Conversion, ConversionTable},
    xcp_labels::{self, LabelTable, Labels},
    xcp_limits::{self, LimitTable, Limits, Unreadable},
};

use crate::project_ui::ProjectUi;

enum Change {
    Limits(Limits),
    Conversion(Conversion),
    Texts(Labels),
}

/// How the stored value of a variable is shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Meaning {
    pub(super) conversion: Option<Conversion>,
    /// Texts of the project; they replace the names of the firmware.
    pub(super) texts: Option<Labels>,
}

#[derive(Default)]
struct State {
    /// Metadata files the tables were read from.
    source: Vec<(ObjectId, String)>,
    table: LimitTable,
    conversions: ConversionTable,
    texts: LabelTable,
    /// ECU, qualified path and the new state.
    requests: Vec<(String, String, Change)>,
    /// Parameter whose last change was refused, and why.
    problem: Option<(String, String)>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// Reads the limits of the open project, unsaved ones included.
pub(super) fn update(project: &ProjectUi) {
    let files = || {
        project
            .symbol_catalog()
            .into_iter()
            .flat_map(|catalog| catalog.files())
            .filter(|(id, _)| id.0 == Kind::Metadata)
    };
    STATE.with_borrow_mut(|state| {
        let same = files().count() == state.source.len()
            && files()
                .zip(&state.source)
                .all(|((id, file), known)| *id == known.0 && file.text == known.1);
        if !same {
            state.source = files()
                .map(|(id, file)| (id.clone(), file.text.clone()))
                .collect();
            state.table = project
                .symbol_catalog()
                .map(LimitTable::read)
                .unwrap_or_default();
            state.conversions = project
                .symbol_catalog()
                .map(ConversionTable::read)
                .unwrap_or_default();
            state.texts = project
                .symbol_catalog()
                .map(LabelTable::read)
                .unwrap_or_default();
        }
    });
}

/// Whether an element of an array has limits of its own.
pub(super) fn inside(ecu: &str, path: &str) -> bool {
    STATE.with_borrow(|state| state.table.inside(ecu, path))
}

/// Limits of a parameter; `Err` if the stored ones cannot be used.
pub(crate) fn of_path(ecu: &str, path: &str) -> Option<Result<Limits, Unreadable>> {
    STATE.with_borrow(|state| state.table.of(ecu, path))
}

pub(crate) fn of(key: &XcpSignalKey) -> Option<Result<Limits, Unreadable>> {
    of_path(key.ecu()?.as_str(), key.name())
}

/// Whether an element of an array has a conversion of its own.
pub(super) fn converted_inside(ecu: &str, path: &str) -> bool {
    STATE.with_borrow(|state| state.conversions.inside(ecu, path))
}

/// Path of the entry with the conversion or texts of `path`, or where new ones
/// go.
pub(super) fn meaning_place(ecu: &str, path: &str) -> String {
    STATE.with_borrow(|state| {
        let place = state.conversions.place(ecu, path);
        let texts = state.texts.place(ecu, path).unwrap_or_default();
        // Both contain `path` or arrays it is in: the longer is the nearer.
        let nearest = if texts.len() > place.len() {
            texts
        } else {
            place
        };
        nearest.to_owned()
    })
}

/// Texts of the values of a variable; `Err` if the stored ones cannot be used.
pub(super) fn texts_of_path(ecu: &str, path: &str) -> Option<Result<Labels, Unreadable>> {
    STATE.with_borrow(|state| Some(state.texts.of(ecu, path)?.cloned()))
}

/// Usable conversion and texts of a variable.
pub(super) fn meaning_of_path(ecu: &str, path: &str) -> Meaning {
    Meaning {
        conversion: conversion_of_path(ecu, path).and_then(Result::ok),
        texts: texts_of_path(ecu, path).and_then(Result::ok),
    }
}

/// Conversion of a parameter; `Err` if the stored one cannot be used.
pub(crate) fn conversion_of_path(ecu: &str, path: &str) -> Option<Result<Conversion, Unreadable>> {
    STATE.with_borrow(|state| {
        let conversion = state.conversions.of(ecu, path)?;
        Some(conversion.cloned())
    })
}

pub(crate) fn conversion_of(key: &XcpSignalKey) -> Option<Result<Conversion, Unreadable>> {
    conversion_of_path(key.ecu()?.as_str(), key.name())
}

/// Asks the host to change the limits of a parameter.
pub(crate) fn request(ecu: &str, path: &str, limits: Limits) {
    push(ecu, path, Change::Limits(limits));
}

/// Asks the host to change the conversion of a parameter.
pub(crate) fn request_conversion(ecu: &str, path: &str, conversion: Conversion) {
    push(ecu, path, Change::Conversion(conversion));
}

/// Asks the host to change the texts of a variable.
pub(super) fn request_texts(ecu: &str, path: &str, texts: Labels) {
    push(ecu, path, Change::Texts(texts));
}

fn push(ecu: &str, path: &str, change: Change) {
    STATE.with_borrow_mut(|state| {
        state.problem = None;
        state
            .requests
            .push((ecu.to_owned(), path.to_owned(), change));
    });
}

/// Parameter whose last change was refused and why, until the next change.
pub(crate) fn problem() -> Option<(String, String)> {
    STATE.with_borrow(|state| state.problem.clone())
}

/// Stages the requested changes in the project draft.
pub(crate) fn apply(project: &mut ProjectUi) {
    let requests = STATE.with_borrow_mut(|state| std::mem::take(&mut state.requests));
    for (ecu, path, change) in requests {
        let result = match project.symbol_catalog() {
            Some(catalog) => match change {
                Change::Limits(limits) => xcp_limits::with_limits(catalog, &ecu, &path, limits),
                Change::Conversion(conversion) => {
                    xcp_conversions::with_conversion(catalog, &ecu, &path, &conversion)
                }
                Change::Texts(texts) => xcp_labels::with_labels(catalog, &ecu, &path, &texts),
            }
            .map_err(str::to_owned)
            .and_then(|change| {
                change.map_or(Ok(()), |(id, table)| project.stage_xcp_metadata(id, table))
            }),
            None => Err("No project is open".to_owned()),
        };
        if let Err(reason) = result {
            STATE.with_borrow_mut(|state| state.problem = Some((path, reason)));
        }
    }
}

/// Why `value` must not be written, if so.
pub(crate) fn refusal(
    limits: Option<Result<Limits, Unreadable>>,
    value: RawValue,
) -> Option<String> {
    refusal_in(limits, value, None)
}

/// [`refusal`], which names the limit in the unit of `conversion`.
pub(super) fn refusal_in(
    limits: Option<Result<Limits, Unreadable>>,
    value: RawValue,
    conversion: Option<&Conversion>,
) -> Option<String> {
    let limits = match limits? {
        Ok(limits) => limits,
        Err(Unreadable) => return Some("The limits in the project metadata are unreadable".into()),
    };
    // A limit typed as 0.1 is meant as the nearest value of the type.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let (number, single) = match value {
        RawValue::Unsigned(value) => (value as f64, false),
        RawValue::Signed(value) => (value as f64, false),
        RawValue::Float32Bits(bits) => (f64::from(f32::from_bits(bits)), true),
        RawValue::Float64Bits(bits) => (f64::from_bits(bits), false),
        RawValue::Bool(value) => (f64::from(u8::from(value)), false),
    };
    #[allow(clippy::cast_possible_truncation)]
    let bound = |limit: f64| {
        if single {
            f64::from(limit as f32)
        } else {
            limit
        }
    };
    let below = limits.min.filter(|&min| number < bound(min));
    let limit = below.or_else(|| limits.max.filter(|&max| number > bound(max)))?;
    // A negative factor, a reciprocal or a falling table turns the order. A
    // reciprocal has none across 0.
    let turned = conversion.is_some_and(Conversion::falls);
    let across =
        conversion.is_some_and(|conversion| conversion.reciprocal && limit * number <= 0.0);
    let side = if across {
        "Beyond"
    } else if below.is_some() == turned {
        "Above"
    } else {
        "Below"
    };
    let limit = match conversion {
        // 0 has no reciprocal, and a table ends.
        Some(conversion) if !conversion.to_physical(limit).is_finite() => {
            format!("{limit} of the stored value")
        }
        Some(conversion) => physical_text(conversion, RawValue::Float64Bits(limit.to_bits())),
        None => limit.to_string(),
    };
    Some(format!("{side} the limit {limit}"))
}

/// The limits in words, for hints.
pub(crate) fn text(limits: Limits) -> String {
    match (limits.min, limits.max) {
        (Some(min), Some(max)) => format!("Allowed: {min} to {max}"),
        (Some(min), None) => format!("Allowed: {min} or more"),
        (None, Some(max)) => format!("Allowed: {max} or less"),
        (None, None) => "No limits".to_owned(),
    }
}

/// The conversion in words, for hints.
pub(crate) fn formula(conversion: &Conversion) -> String {
    let mut text = "stored value".to_owned();
    if let Some(table) = &conversion.table {
        let [first, last] = table.ends();
        let points = if table.is_single() {
            "single values"
        } else {
            "points"
        };
        text = format!(
            "table of {} {points} from {} to {}",
            table.as_slice().len(),
            first[1],
            last[1]
        );
    } else if conversion.reciprocal {
        text = format!("{} / stored value", conversion.factor);
    } else if conversion.factor != 1.0 {
        text.push_str(&format!(" × {}", conversion.factor));
    }
    if conversion.offset != 0.0 {
        let sign = if conversion.offset < 0.0 { '-' } else { '+' };
        text.push_str(&format!(" {sign} {}", conversion.offset.abs()));
    }
    if !conversion.unit.is_empty() {
        text.push_str(&format!(" in {}", conversion.unit));
    }
    text
}

/// Entered for a physical value without a stored one; no type takes it.
const NO_STORED: &str = "inf";

/// Shown instead of a physical value outside the table.
pub(super) const OUTSIDE: &str = "outside";

/// Why a stored value has no physical one in the table.
pub(super) fn no_value(conversion: &Conversion) -> &'static str {
    if conversion.table.as_ref().is_some_and(Points::is_single) {
        "not in the table"
    } else {
        "outside the table"
    }
}

/// The physical value with its unit.
pub(crate) fn physical_text(conversion: &Conversion, stored: RawValue) -> String {
    let text = physical_number(conversion, stored);
    if text == OUTSIDE {
        return no_value(conversion).to_owned();
    }
    if conversion.unit.is_empty() {
        text
    } else {
        format!("{text} {}", conversion.unit)
    }
}

/// The physical value. Digits that only come from the calculation are cut, so
/// that 903 with a factor of 0.1 is 90.3. [`OUTSIDE`] a table is none.
pub(crate) fn physical_number(conversion: &Conversion, stored: RawValue) -> String {
    if conversion.is_identity() {
        return stored.to_string();
    }
    let number = match stored {
        RawValue::Bool(value) => f64::from(u8::from(value)),
        #[allow(clippy::cast_precision_loss)]
        RawValue::Unsigned(value) => value as f64,
        #[allow(clippy::cast_precision_loss)]
        RawValue::Signed(value) => value as f64,
        RawValue::Float32Bits(bits) => f64::from(f32::from_bits(bits)),
        RawValue::Float64Bits(bits) => f64::from_bits(bits),
    };
    let digits = match stored {
        RawValue::Float32Bits(_) => 6.0,
        // A quotient never ends.
        _ if !conversion.is_linear() => 9.0,
        _ => 13.0,
    };
    let physical = conversion.to_physical(number);
    let whole = !matches!(stored, RawValue::Float32Bits(_) | RawValue::Float64Bits(_));
    if physical.is_nan() && conversion.table.is_some() {
        return OUTSIDE.to_owned();
    }
    if !conversion.is_linear() && whole {
        // Enough to tell the value from its neighbours.
        return cut(physical, conversion.step(number), 1.0).to_string();
    }
    let summand = physical - conversion.offset;
    cut(physical, conversion.offset.abs().max(summand.abs()), digits).to_string()
}

/// The nearest stored value of `kind`, as text for a new value. It can be
/// outside the type, which the parser of the type refuses.
pub(crate) fn stored_text(conversion: &Conversion, kind: ScalarType, physical: f64) -> String {
    let stored = conversion.to_stored(physical);
    let size = if conversion.is_linear() {
        physical.abs().max(conversion.offset.abs()) / conversion.factor.abs()
    } else {
        stored.abs()
    };
    let text = match kind {
        #[allow(clippy::cast_possible_truncation)]
        ScalarType::Float32 => (stored as f32).to_string(),
        ScalarType::Float64 => cut(stored, size, 13.0).to_string(),
        // First cut, so that 0.49999999999999994 is not less than a half.
        _ => format!("{:.0}", cut(stored, size, 13.0).round() + 0.0),
    };
    // A stored 0 has no reciprocal, and a table ends; no type takes this text.
    let possible = |stored| conversion.to_physical(stored).is_finite();
    if conversion.is_linear() || text.parse().is_ok_and(possible) {
        text
    } else {
        NO_STORED.to_owned()
    }
}

/// Why a new value cannot be used that is no stored one because its physical
/// value has none.
pub(crate) fn no_stored(conversion: &Conversion, draft: &str) -> Option<&'static str> {
    let none = draft == NO_STORED && !conversion.is_linear();
    none.then_some(if conversion.table.is_some() {
        "The table has no such value"
    } else {
        "No stored value has this physical one"
    })
}

/// Cuts `value` to the digits it can have as a sum with a summand of `size`.
fn cut(value: f64, size: f64, digits: f64) -> f64 {
    if !value.is_finite() || !size.is_finite() || size <= 0.0 {
        return value;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let decimals = (digits - size.log10().floor()).clamp(0.0, 330.0) as usize;
    let cut: f64 = format!("{value:.decimals$}").parse().unwrap_or(value);
    // No negative zero.
    cut + 0.0
}

/// A limit as typed; empty text is no limit.
pub(crate) fn parse(text: &str) -> Result<Option<f64>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .map(Some)
        .ok_or(())
}

#[cfg(test)]
pub(crate) fn set_for_test(entries: &str, ecu: &str) {
    use canexus_project::objects::Catalog;
    let text = format!("schema_version = 1\nid = \"{ecu}\"\necu = \"{ecu}\"\n{entries}");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("canexus/metadata")).unwrap();
    std::fs::create_dir_all(dir.path().join("canexus/ecus")).unwrap();
    std::fs::write(
        dir.path().join("canexus.toml"),
        "schema_version = 1\n[project]\nname = \"p\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(format!("canexus/ecus/{ecu}.toml")),
        format!("schema_version = 1\nid = \"{ecu}\"\n"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(format!("canexus/metadata/{ecu}.toml")),
        text,
    )
    .unwrap();
    let project = canexus_project::load(&dir.path().join("canexus.toml")).unwrap();
    let catalog: &Catalog = &project.objects;
    STATE.with_borrow_mut(|state| {
        state.table = LimitTable::read(catalog);
        state.conversions = ConversionTable::read(catalog);
        state.texts = LabelTable::read(catalog);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_physical_value_has_no_digits_of_the_calculation() {
        let scale = |factor, offset, unit: &str| Conversion {
            factor,
            offset,
            unit: unit.into(),
            ..Conversion::default()
        };
        let tenth = scale(0.1, 0.0, "V");
        assert_eq!(physical_text(&tenth, RawValue::Unsigned(903)), "90.3 V");
        assert_eq!(physical_text(&tenth, RawValue::Signed(-3)), "-0.3 V");
        assert_eq!(
            physical_text(&scale(0.5, -40.0, ""), RawValue::Unsigned(80)),
            "0"
        );
        assert_eq!(
            physical_text(&scale(0.1, -40.0, ""), RawValue::Unsigned(403)),
            "0.3"
        );
        assert_eq!(
            physical_text(&scale(1e-9, 0.0, "s"), RawValue::Unsigned(3)),
            "0.000000003 s"
        );
        let float = RawValue::Float32Bits(0.1_f32.to_bits());
        assert_eq!(physical_text(&scale(10.0, 0.0, "bar"), float), "1 bar");
        // Without a calculation every digit of the stored value stays.
        assert_eq!(
            physical_text(&scale(1.0, 0.0, "ns"), RawValue::Unsigned(u64::MAX)),
            "18446744073709551615 ns"
        );
    }

    #[test]
    fn a_refusal_names_the_limit_in_the_unit() {
        let limits = Some(Ok(Limits {
            min: Some(10.0),
            max: Some(400.0),
        }));
        let refused = |value, factor| {
            let conversion = Conversion {
                factor,
                offset: 0.0,
                unit: "°".into(),
                ..Conversion::default()
            };
            refusal_in(limits, RawValue::Unsigned(value), Some(&conversion))
        };
        assert_eq!(refused(401, 0.1).as_deref(), Some("Above the limit 40 °"));
        assert_eq!(refused(9, 0.1).as_deref(), Some("Below the limit 1 °"));
        assert_eq!(refused(9, -1.0).as_deref(), Some("Above the limit -10 °"));
        assert_eq!(refused(400, 0.1), None);
    }

    #[test]
    fn a_physical_input_becomes_the_nearest_stored_value() {
        use canexus_core::xcp::scalar::Width;
        let scale = |factor, offset| Conversion {
            factor,
            offset,
            ..Conversion::default()
        };
        let word = ScalarType::Unsigned(Width::Two);
        let tenth = scale(0.1, 0.0);
        assert_eq!(stored_text(&tenth, word, 90.3), "903");
        assert_eq!(stored_text(&tenth, word, 90.34), "903");
        assert_eq!(stored_text(&tenth, ScalarType::Float64, 90.3), "903");
        assert_eq!(stored_text(&scale(0.5, -40.0), word, 852.0), "1784");
        assert_eq!(stored_text(&scale(-2.0, 0.0), word, 0.0), "0");
        // Never clipped: the type refuses it.
        let below = stored_text(&tenth, word, -1.0);
        assert_eq!(below, "-10");
        assert!(word.parse(&below).is_err());
        assert!(word.parse(&stored_text(&tenth, word, 1e300)).is_err());
        // Every stored value survives the way through its physical one.
        for (factor, offset) in [(0.1, -40.0), (0.007_812_5, 0.0), (1.0 / 3.0, 273.15)] {
            let conversion = scale(factor, offset);
            for stored in (0..=65_535).step_by(7) {
                let shown = physical_number(&conversion, RawValue::Unsigned(stored));
                let typed = stored_text(&conversion, word, shown.parse().unwrap());
                assert_eq!(typed, stored.to_string(), "{shown}");
            }
        }
    }

    #[test]
    fn a_reciprocal_is_shown_typed_and_limited() {
        use canexus_core::xcp::scalar::Width;
        // Speed of a period in µs.
        let speed = Conversion {
            reciprocal: true,
            factor: 6e7,
            offset: 0.0,
            unit: "rpm".into(),
            ..Conversion::default()
        };
        let long = ScalarType::Unsigned(Width::Four);
        assert_eq!(formula(&speed), "60000000 / stored value in rpm");
        let shown = |stored| physical_text(&speed, RawValue::Unsigned(stored));
        assert_eq!(shown(20_000), "3000 rpm");
        assert_eq!(shown(18_181), "3300.15 rpm");
        assert_eq!(stored_text(&speed, long, 3300.0), "18182");
        assert_eq!(stored_text(&speed, ScalarType::Float64, 3000.0), "20000");
        // No stored value has these.
        for physical in [0.0, 1e9] {
            assert!(long.parse(&stored_text(&speed, long, physical)).is_err());
        }
        for (kind, physical) in [
            (ScalarType::Float32, 0.0),
            (ScalarType::Float32, 1e300),
            (ScalarType::Float64, 0.0),
        ] {
            assert!(kind.parse(&stored_text(&speed, kind, physical)).is_err());
        }
        for stored in (1..=65_535).step_by(7) {
            let number = physical_number(&speed, RawValue::Unsigned(stored));
            let typed = stored_text(&speed, long, number.parse().unwrap());
            assert_eq!(typed, stored.to_string(), "{number}");
        }
        let limits = Some(Ok(Limits {
            min: Some(10_000.0),
            max: Some(100_000.0),
        }));
        let refused = |stored| refusal_in(limits, RawValue::Unsigned(stored), Some(&speed));
        assert_eq!(refused(9_000).as_deref(), Some("Above the limit 6000 rpm"));
        assert_eq!(refused(200_000).as_deref(), Some("Below the limit 600 rpm"));
        assert_eq!(refused(0).as_deref(), Some("Beyond the limit 6000 rpm"));
        let positive = Some(Ok(Limits {
            min: Some(0.0),
            max: None,
        }));
        let refused = refusal_in(positive, RawValue::Signed(-1), Some(&speed));
        assert_eq!(
            refused.as_deref(),
            Some("Beyond the limit 0 of the stored value")
        );
    }

    #[test]
    fn a_table_is_shown_typed_and_limited() {
        use canexus_core::xcp::scalar::Width;
        // A sensor, which ends with a flat part.
        let points = [
            [100.0, 150.0],
            [300.0, 20.0],
            [900.0, -40.0],
            [950.0, -40.0],
        ];
        let sensor = Conversion {
            table: Some(points.to_vec().try_into().unwrap()),
            unit: "°C".into(),
            ..Conversion::default()
        };
        let word = ScalarType::Unsigned(Width::Two);
        assert_eq!(formula(&sensor), "table of 4 points from 150 to -40 in °C");
        let shown = |stored| physical_text(&sensor, RawValue::Unsigned(stored));
        assert_eq!(shown(300), "20 °C");
        assert_eq!(shown(301), "19.9 °C");
        assert_eq!(shown(920), "-40 °C");
        assert_eq!(shown(99), "outside the table");
        assert_eq!(stored_text(&sensor, word, 20.03), "300");
        // Outside, and more than one stored value.
        for physical in [150.1, -40.0, -41.0] {
            for kind in [word, ScalarType::Float32, ScalarType::Float64] {
                assert!(kind.parse(&stored_text(&sensor, kind, physical)).is_err());
            }
        }
        for stored in 100..900 {
            let number = physical_number(&sensor, RawValue::Unsigned(stored));
            let typed = stored_text(&sensor, word, number.parse().unwrap());
            assert_eq!(typed, stored.to_string(), "{number}");
        }
        let limits = Some(Ok(Limits {
            min: Some(300.0),
            max: Some(1000.0),
        }));
        let refused = |stored| refusal_in(limits, RawValue::Unsigned(stored), Some(&sensor));
        assert_eq!(refused(299).as_deref(), Some("Above the limit 20 °C"));
        assert_eq!(
            refused(1001).as_deref(),
            Some("Below the limit 1000 of the stored value")
        );
    }

    #[test]
    fn values_are_compared_in_their_own_type() {
        let limits = |min, max| Some(Ok(Limits { min, max }));
        let float = |value: f32| RawValue::Float32Bits(value.to_bits());
        // 0.1 as a 32-bit float is slightly more than the decimal 0.1.
        assert_eq!(refusal(limits(None, Some(0.1)), float(0.1)), None);
        assert_eq!(
            refusal(limits(None, Some(0.1)), float(0.11)).as_deref(),
            Some("Above the limit 0.1")
        );
        assert_eq!(
            refusal(limits(Some(-5.0), None), RawValue::Signed(-6)).as_deref(),
            Some("Below the limit -5")
        );
        assert_eq!(
            refusal(limits(Some(-5.0), None), RawValue::Signed(-5)),
            None
        );
        assert_eq!(refusal(None, RawValue::Unsigned(u64::MAX)), None);
        assert!(refusal(Some(Err(Unreadable)), RawValue::Unsigned(1)).is_some());
        assert_eq!(parse(" 1.5 "), Ok(Some(1.5)));
        assert_eq!(parse(""), Ok(None));
        assert!(parse("inf").is_err() && parse("x").is_err());
    }
}
