//! Saved values of calibration parameters: compare them with the ECU and
//! enter them as new values (REQ-CAL-007, REQ-XCP-UX-009).
//!
//! Sets belong to the project (`canexus/calibration`); Save Project publishes
//! changes. A set never writes by itself: its values only become new values
//! of the Calibration Table (REQ-CAL-010). Like [`super::limits`], this module
//! reads the sets once per frame and stages what the widgets ask for.

use std::{cell::RefCell, collections::BTreeMap, sync::Arc};

use canexus_core::xcp::scalar::{ParseError, RawValue, ScalarType, Width};
use canexus_project::{
    discovery::Kind,
    objects::ObjectId,
    xcp_dataset::{self, Entry, NewValue, Number, ParameterSet},
};

use crate::project_ui::ProjectUi;

/// ECU values to save, by qualified path.
pub(crate) type Values = BTreeMap<String, (ScalarType, RawValue)>;

/// A change a widget asked for.
#[derive(Clone, Debug)]
pub(crate) enum Request {
    Create {
        id: String,
        name: String,
        ecu: String,
        values: Values,
    },
    /// Replaces the values given and keeps the other parameters of the set.
    Update {
        id: String,
        ecu: String,
        values: Values,
    },
    Delete {
        id: String,
    },
}

#[derive(Default)]
struct State {
    /// Files `sets` was read from.
    source: Vec<(ObjectId, String)>,
    sets: Vec<Arc<ParameterSet>>,
    requests: Vec<Request>,
    problem: Option<String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// Reads the sets of the open project, unsaved ones included.
pub(super) fn update(project: &ProjectUi) {
    let files = || {
        project
            .symbol_catalog()
            .into_iter()
            .flat_map(|catalog| catalog.files())
            .filter(|(id, _)| id.0 == Kind::Calibration)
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
            state.sets = project
                .symbol_catalog()
                .map(xcp_dataset::read)
                .unwrap_or_default()
                .into_iter()
                .map(Arc::new)
                .collect();
        }
    });
}

/// Every set of the project, by name.
pub(crate) fn all() -> Vec<Arc<ParameterSet>> {
    STATE.with_borrow(|state| state.sets.clone())
}

pub(crate) fn request(request: Request) {
    STATE.with_borrow_mut(|state| {
        state.problem = None;
        state.requests.push(request);
    });
}

/// Why the last change was refused, until the next one.
pub(crate) fn problem() -> Option<String> {
    STATE.with_borrow(|state| state.problem.clone())
}

/// Stages the requested changes in the project draft.
pub(crate) fn apply(project: &mut ProjectUi) {
    let requests = STATE.with_borrow_mut(|state| std::mem::take(&mut state.requests));
    for request in requests {
        if let Err(reason) = carry_out(project, request) {
            STATE.with_borrow_mut(|state| state.problem = Some(reason));
        }
    }
}

fn carry_out(project: &mut ProjectUi, request: Request) -> Result<(), String> {
    let catalog = project.symbol_catalog().ok_or("No project is open")?;
    let (id, table) = match request {
        Request::Create {
            id,
            name,
            ecu,
            values,
        } => {
            let (id, table) = xcp_dataset::create(catalog, &id, &name, &ecu, &stored(&values)?)?;
            (id, Some(table))
        }
        Request::Update { id, ecu, values } => {
            let (id, table) = xcp_dataset::update(catalog, &id, &ecu, &stored(&values)?)?;
            (id, Some(table))
        }
        Request::Delete { id } => (ObjectId(Kind::Calibration, id), None),
    };
    project.stage_parameter_set(id, table)
}

fn stored(values: &Values) -> Result<BTreeMap<String, NewValue>, String> {
    values
        .iter()
        .map(|(path, (kind, value))| {
            let number =
                number(*value).ok_or_else(|| format!("{path}: {value} cannot be saved"))?;
            let type_name = type_name(*kind);
            Ok((path.clone(), NewValue { number, type_name }))
        })
        .collect()
}

/// The value as the file stores it; `None` if it has no exact form there.
fn number(value: RawValue) -> Option<Number> {
    Some(match value {
        RawValue::Unsigned(value) => Number::Integer(i64::try_from(value).ok()?),
        RawValue::Signed(value) => Number::Integer(value),
        // The shortest decimal of the 32-bit value, not its 64-bit expansion.
        RawValue::Float32Bits(_) | RawValue::Float64Bits(_) => Number::Float(
            value
                .to_string()
                .parse()
                .ok()
                .filter(|v: &f64| v.is_finite())?,
        ),
        RawValue::Bool(value) => Number::Bool(value),
    })
}

fn type_name(kind: ScalarType) -> &'static str {
    match kind {
        ScalarType::Unsigned(Width::One) => "uint8",
        ScalarType::Unsigned(Width::Two) => "uint16",
        ScalarType::Unsigned(Width::Four) => "uint32",
        ScalarType::Unsigned(Width::Eight) => "uint64",
        ScalarType::Signed(Width::One) => "int8",
        ScalarType::Signed(Width::Two) => "int16",
        ScalarType::Signed(Width::Four) => "int32",
        ScalarType::Signed(Width::Eight) => "int64",
        ScalarType::Float32 => "float32",
        ScalarType::Float64 => "float64",
        ScalarType::Bool => "bool",
    }
}

/// Integers, floats and booleans never stand for each other: 800 as a scaled
/// integer is another quantity than 800.0.
fn family(type_name: &str) -> Option<u8> {
    match type_name {
        "uint8" | "uint16" | "uint32" | "uint64" | "int8" | "int16" | "int32" | "int64" => Some(0),
        "float32" | "float64" => Some(1),
        "bool" => Some(2),
        _ => None,
    }
}

/// The stored value in the type the parameter has now, or why it cannot be
/// used. Nothing is rounded to an integer or clipped.
pub(crate) fn usable(entry: &Entry, kind: ScalarType) -> Result<RawValue, String> {
    let now = type_name(kind);
    if entry.converted {
        return Err("The set holds a converted value, not the raw one".into());
    }
    if let Some(saved) = &entry.expected_type {
        if family(saved) != family(now) {
            return Err(format!("Saved as {saved}, but the parameter is {now} now"));
        }
    }
    kind.parse(&entry.number.to_string())
        .map_err(|error| match error {
            ParseError::OutOfRange => format!("Does not fit into {now}"),
            _ => format!("Is no {now} value"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const U16: ScalarType = ScalarType::Unsigned(Width::Two);

    fn entry(number: Number, expected_type: Option<&str>) -> Entry {
        Entry {
            number,
            expected_type: expected_type.map(str::to_owned),
            converted: false,
        }
    }

    #[test]
    fn values_survive_saving_exactly() {
        for (kind, text) in [
            (U16, "65535"),
            (ScalarType::Signed(Width::Eight), "-9223372036854775808"),
            (ScalarType::Float32, "0.1"),
            (
                ScalarType::Float32,
                "340282350000000000000000000000000000000",
            ),
            (ScalarType::Float64, "0.1"),
            (ScalarType::Float64, "-0"),
            (ScalarType::Bool, "1"),
        ] {
            let value = kind.parse(text).unwrap();
            let saved = entry(number(value).unwrap(), Some(type_name(kind)));
            assert_eq!(usable(&saved, kind), Ok(value), "{text}");
        }
        assert_eq!(number(RawValue::Unsigned(u64::MAX)), None);
        assert_eq!(number(RawValue::Float32Bits(f32::NAN.to_bits())), None);
    }

    #[test]
    fn a_value_of_another_kind_is_refused() {
        let integer = entry(Number::Integer(800), Some("uint16"));
        assert_eq!(
            usable(&integer, ScalarType::Signed(Width::Four)),
            Ok(RawValue::Signed(800))
        );
        assert_eq!(
            usable(&integer, ScalarType::Float32).unwrap_err(),
            "Saved as uint16, but the parameter is float32 now"
        );
        assert_eq!(
            usable(&integer, ScalarType::Unsigned(Width::One)).unwrap_err(),
            "Does not fit into uint8"
        );
        assert!(usable(&entry(Number::Integer(1), Some("fixed")), U16).is_err());
        assert!(usable(&entry(Number::Float(1.5), None), U16).is_err());
        // A file written by hand need not name the type.
        assert!(usable(&entry(Number::Integer(2), None), ScalarType::Float32).is_ok());
        let converted = Entry {
            converted: true,
            ..integer
        };
        assert!(usable(&converted, U16).is_err());
    }
}
