//! Saved values of calibration parameters: compare them with the ECU and
//! enter them as new values (REQ-CAL-007, REQ-XCP-UX-009).
//!
//! Sets belong to the project (`canexus/calibration`); Save Project publishes
//! changes. A set never writes by itself: its values only become new values
//! of the Calibration Table or an XCP Array (REQ-CAL-010). Like [`super::limits`], this module
//! reads the sets once per frame and stages what the widgets ask for.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use canexus_core::xcp::scalar::{ParseError, RawValue, ScalarType, Width};
use canexus_project::{
    discovery::Kind,
    objects::ObjectId,
    xcp_dataset::{self, Array, Entry, NewArray, NewValue, NewValues, Number, ParameterSet},
};

use super::blocks;
use crate::project_ui::ProjectUi;

/// ECU values to save, by qualified path.
#[derive(Clone, Debug, Default)]
pub(crate) struct Values {
    pub(crate) scalars: BTreeMap<String, (ScalarType, RawValue)>,
    pub(crate) arrays: BTreeMap<String, ArrayValues>,
}

/// All cells of one array in the order of the memory.
#[derive(Clone, Debug)]
pub(crate) struct ArrayValues {
    pub(crate) kind: ScalarType,
    pub(crate) dimensions: Arc<[u32]>,
    pub(crate) values: Arc<[RawValue]>,
}

impl Values {
    pub(crate) fn is_empty(&self) -> bool {
        self.scalars.is_empty() && self.arrays.is_empty()
    }

    /// `3 parameters` or `map (96 values)`.
    pub(crate) fn describe(&self) -> String {
        let arrays = self
            .arrays
            .iter()
            .map(|(path, array)| format!("{path} ({} values)", array.values.len()));
        match self.scalars.len() {
            0 => None,
            1 => Some("1 parameter".to_owned()),
            count => Some(format!("{count} parameters")),
        }
        .into_iter()
        .chain(arrays)
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// Parameters and arrays of a set that an update with these leaves alone.
    pub(crate) fn kept(&self, set: &ParameterSet) -> usize {
        let replaced = |path: &str| {
            self.scalars.contains_key(path)
                || xcp_dataset::split(path)
                    .is_some_and(|(array, _)| self.arrays.contains_key(array))
        };
        set.values.keys().filter(|path| !replaced(path)).count()
            + set
                .arrays
                .keys()
                .filter(|path| !self.arrays.contains_key(*path))
                .count()
    }
}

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
    /// Changes values of the set and removes others.
    Edit {
        id: String,
        ecu: String,
        values: Values,
        removed: BTreeSet<String>,
    },
    Delete {
        id: String,
    },
    Duplicate {
        id: String,
        new_id: String,
        name: String,
    },
    /// Takes parameters and cells of another set.
    Copy {
        from: String,
        to: String,
        paths: BTreeSet<String>,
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
        Request::Edit {
            id,
            ecu,
            values,
            removed,
        } => {
            let (id, table) = xcp_dataset::edit(catalog, &id, &ecu, &stored(&values)?, &removed)?;
            (id, Some(table))
        }
        Request::Delete { id } => (ObjectId(Kind::Calibration, id), None),
        Request::Duplicate { id, new_id, name } => {
            let (id, table) = xcp_dataset::duplicate(catalog, &id, &new_id, &name)?;
            (id, Some(table))
        }
        Request::Copy { from, to, paths } => {
            let (id, table) = xcp_dataset::copy(catalog, &from, &to, &paths)?;
            (id, Some(table))
        }
    };
    project.stage_parameter_set(id, table)
}

fn stored(values: &Values) -> Result<NewValues, String> {
    let exact = |path: &str, value: RawValue| {
        number(value).ok_or_else(|| format!("{path}: {value} cannot be saved"))
    };
    let scalars = values.scalars.iter().map(|(path, (kind, value))| {
        let value = NewValue {
            number: exact(path, *value)?,
            type_name: type_name(*kind),
        };
        Ok((path.clone(), value))
    });
    let arrays = values.arrays.iter().map(|(path, array)| {
        let value = NewArray {
            dimensions: array.dimensions.to_vec(),
            numbers: array
                .values
                .iter()
                .map(|value| exact(path, *value))
                .collect::<Result<_, _>>()?,
            type_name: type_name(array.kind),
        };
        Ok((path.clone(), value))
    });
    Ok(NewValues {
        values: scalars.collect::<Result<_, String>>()?,
        arrays: arrays.collect::<Result<_, String>>()?,
    })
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

/// The type a stored value can be edited in, or why it cannot be.
pub(crate) fn editable(entry: &Entry) -> Result<ScalarType, String> {
    if entry.converted {
        return Err("The set holds a converted value, not the raw one".into());
    }
    let kinds = [Width::One, Width::Two, Width::Four, Width::Eight]
        .into_iter()
        .flat_map(|width| [ScalarType::Unsigned(width), ScalarType::Signed(width)])
        .chain([ScalarType::Float32, ScalarType::Float64, ScalarType::Bool]);
    let saved = entry.expected_type.as_deref();
    kinds
        .into_iter()
        .find(|kind| Some(type_name(*kind)) == saved)
        .ok_or_else(|| "The set does not say which type the value has".into())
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
    check_type(entry.converted, entry.expected_type.as_deref(), kind)?;
    in_type(entry.number, kind)
}

fn check_type(converted: bool, saved: Option<&str>, kind: ScalarType) -> Result<(), String> {
    let now = type_name(kind);
    if converted {
        return Err("The set holds a converted value, not the raw one".into());
    }
    match saved {
        Some(saved) if family(saved) != family(now) => {
            Err(format!("Saved as {saved}, but the parameter is {now} now"))
        }
        _ => Ok(()),
    }
}

fn in_type(number: Number, kind: ScalarType) -> Result<RawValue, String> {
    parse(&number.to_string(), kind)
}

pub(crate) fn parse(text: &str, kind: ScalarType) -> Result<RawValue, String> {
    let now = type_name(kind);
    kind.parse(text).map_err(|error| match error {
        ParseError::OutOfRange => format!("Does not fit into {now}"),
        _ => format!("Is no {now} value"),
    })
}

/// The cells of an array as a set has them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Cells {
    /// One per element of the array; `None` if the set has no usable value.
    pub(crate) values: Vec<Option<RawValue>>,
    /// Stored cells that do not fit the type of the array.
    pub(crate) unusable: usize,
    /// Why nothing can be used although the set has the array.
    pub(crate) problem: Option<String>,
}

impl Cells {
    pub(crate) fn new(
        set: &ParameterSet,
        path: &str,
        kind: ScalarType,
        dimensions: &[u32],
        len: usize,
    ) -> Self {
        let mut cells = Self {
            values: vec![None; len],
            ..Self::default()
        };
        if let Some(array) = set.arrays.get(path) {
            if let Err(problem) = check_array(array, kind, dimensions) {
                cells.problem = Some(problem);
                return cells;
            }
            for (slot, number) in cells.values.iter_mut().zip(&array.numbers) {
                *slot = in_type(*number, kind).ok();
                cells.unusable += usize::from(slot.is_none());
            }
            return cells;
        }
        // A Calibration Table saves single cells.
        for (stored, entry) in &set.values {
            let index = match xcp_dataset::split(stored) {
                Some((array, position)) if array == path => {
                    xcp_dataset::offset(&position, dimensions)
                }
                _ if stored == path && dimensions.is_empty() => Some(0),
                _ => continue,
            };
            let value = usable(entry, kind).ok();
            match index.and_then(|index| cells.values.get_mut(index)) {
                Some(slot) if value.is_some() => *slot = value,
                _ => cells.unusable += 1,
            }
        }
        cells
    }
}

fn check_array(array: &Array, kind: ScalarType, dimensions: &[u32]) -> Result<(), String> {
    if array.numbers.is_empty() {
        return Err("The set holds this array in a form that cannot be read".into());
    }
    check_type(array.converted, array.expected_type.as_deref(), kind)?;
    if array.dimensions != dimensions {
        let text = |dimensions: &[u32]| {
            let sizes: Vec<_> = dimensions.iter().map(u32::to_string).collect();
            sizes.join(" × ")
        };
        return Err(format!(
            "Saved with {} values, but the array has {} now",
            text(&array.dimensions),
            text(dimensions)
        ));
    }
    Ok(())
}

/// How the values of a parameter in two sets relate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Relation {
    Same,
    Differs,
    OnlyFirst,
    OnlySecond,
}

/// One parameter or cell of two sets.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Line {
    pub(crate) path: String,
    /// Stored values; empty where a set has none.
    pub(crate) values: [String; 2],
    pub(crate) relation: Relation,
}

impl Line {
    /// Whether this value can be copied from the set `from` (0 or 1) into the
    /// other one. An array that cannot be read has no value.
    pub(crate) fn copyable(&self, from: usize) -> bool {
        let has = match self.relation {
            Relation::Same => false,
            Relation::Differs => true,
            Relation::OnlyFirst => from == 0,
            Relation::OnlySecond => from == 1,
        };
        has && self.values[from].starts_with(|c: char| c.is_ascii_digit() || c == '-')
    }
}

/// Compares two sets of one ECU, cell by cell. Values of different kinds of
/// type are different even if the numbers are equal.
pub(crate) fn compare(first: &ParameterSet, second: &ParameterSet) -> Vec<Line> {
    // Cells in the order of the memory, not of their text.
    let mut paths = BTreeSet::new();
    for set in [first, second] {
        for path in set.values.keys() {
            let (name, position) = xcp_dataset::split(path).unwrap_or((path.as_str(), Vec::new()));
            paths.insert((name, position));
        }
        for (path, array) in &set.arrays {
            if array.numbers.is_empty() {
                paths.insert((path.as_str(), Vec::new()));
            }
            for index in 0..array.numbers.len() {
                let position = blocks::position(index as u32, &array.dimensions);
                paths.insert((path.as_str(), position));
            }
        }
    }
    paths
        .into_iter()
        .map(|(name, position)| {
            let subscript: String = position.iter().map(|at| format!("[{at}]")).collect();
            let path = format!("{name}{subscript}");
            let [a, b] = [first, second].map(|set| set.value(&path));
            // An array without readable values has only its name.
            let odd = |set: &ParameterSet| position.is_empty() && set.arrays.contains_key(name);
            let text = |set: &ParameterSet, entry: &Option<Entry>| match entry {
                Some(entry) if entry.converted => format!("{} (converted)", entry.number),
                Some(entry) => entry.number.to_string(),
                None if odd(set) => "not readable".to_owned(),
                None => String::new(),
            };
            let kind = |entry: &Entry| entry.expected_type.as_deref().map(family);
            let relation = match (&a, &b) {
                (Some(a), Some(b)) => {
                    let kinds = kind(a).zip(kind(b)).is_none_or(|(a, b)| a == b);
                    if a.number == b.number && a.converted == b.converted && kinds {
                        Relation::Same
                    } else {
                        Relation::Differs
                    }
                }
                (None, None) if odd(first) && odd(second) => Relation::Differs,
                (Some(_), None) => Relation::OnlyFirst,
                (None, Some(_)) => Relation::OnlySecond,
                (None, None) if odd(first) => Relation::OnlyFirst,
                (None, None) => Relation::OnlySecond,
            };
            Line {
                values: [text(first, &a), text(second, &b)],
                path,
                relation,
            }
        })
        .collect()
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

    fn set(entries: &[(&str, Number, &str)], array: Option<(&[u32], &[i64])>) -> ParameterSet {
        ParameterSet {
            id: "s".into(),
            name: "S".into(),
            ecu: "ecu".into(),
            values: entries
                .iter()
                .map(|(path, number, kind)| ((*path).to_owned(), entry(*number, Some(kind))))
                .collect(),
            arrays: array
                .map(|(dimensions, numbers)| {
                    let array = Array {
                        dimensions: dimensions.to_vec(),
                        numbers: numbers.iter().copied().map(Number::Integer).collect(),
                        expected_type: Some("uint16".into()),
                        converted: false,
                    };
                    ("map".to_owned(), array)
                })
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn cells_are_used_only_if_type_and_size_fit() {
        let some = |value| Some(RawValue::Unsigned(value));
        let whole = set(&[], Some((&[2, 2], &[1, 2, 300, 4])));
        let cells = |set: &ParameterSet, kind, dimensions: &[u32]| {
            let len = dimensions.iter().product::<u32>() as usize;
            Cells::new(set, "map", kind, dimensions, len)
        };
        let fits = cells(&whole, U16, &[2, 2]);
        assert_eq!(fits.values, [some(1), some(2), some(300), some(4)]);
        let narrow = cells(&whole, ScalarType::Unsigned(Width::One), &[2, 2]);
        assert_eq!(narrow.values, [some(1), some(2), None, some(4)]);
        assert_eq!((narrow.unusable, narrow.problem), (1, None));
        for (kind, dimensions) in [(ScalarType::Float32, [2, 2]), (U16, [4, 1])] {
            let other = cells(&whole, kind, &dimensions);
            assert!(other.problem.is_some() && other.values.iter().all(Option::is_none));
        }
        // Single cells of a Calibration Table; one is outside the array.
        let single = set(
            &[
                ("map[1][0]", Number::Integer(9), "uint16"),
                ("map[7][0]", Number::Integer(9), "uint16"),
                ("mapped[0][0]", Number::Integer(9), "uint16"),
            ],
            None,
        );
        let single = cells(&single, U16, &[2, 2]);
        assert_eq!(single.values, [None, None, some(9), None]);
        assert_eq!(single.unusable, 1);
    }

    #[test]
    fn two_sets_are_compared_cell_by_cell() {
        let numbers: Vec<i64> = (0..12).collect();
        let first = set(
            &[
                ("a", Number::Integer(1), "uint16"),
                ("kind", Number::Integer(1), "uint16"),
                ("wide", Number::Integer(1), "uint16"),
            ],
            Some((&[12], &numbers)),
        );
        let second = set(
            &[
                ("b", Number::Integer(1), "uint16"),
                ("kind", Number::Integer(1), "float32"),
                ("wide", Number::Integer(1), "uint32"),
                ("map[2]", Number::Integer(2), "uint16"),
                ("map[10]", Number::Integer(5), "uint16"),
            ],
            None,
        );
        let lines = compare(&first, &second);
        let of = |path: &str| lines.iter().find(|line| line.path == path).unwrap();
        assert_eq!(of("a").relation, Relation::OnlyFirst);
        assert_eq!(of("b").relation, Relation::OnlySecond);
        assert_eq!(of("kind").relation, Relation::Differs);
        assert_eq!(of("wide").relation, Relation::Same);
        assert_eq!(of("map[2]").relation, Relation::Same);
        assert_eq!(of("map[10]").values, ["10", "5"]);
        assert_eq!(of("map[3]").relation, Relation::OnlyFirst);
        let place = |path: &str| lines.iter().position(|line| line.path == path);
        assert!(place("map[2]") < place("map[10]"));
        assert_eq!(lines.len(), 4 + 12);
        assert_eq!(
            ["a", "b", "kind", "wide"].map(|path| of(path).copyable(0)),
            [true, false, true, false]
        );
        assert_eq!(
            ["a", "b", "kind", "wide"].map(|path| of(path).copyable(1)),
            [false, true, true, false]
        );
        let unreadable = Line {
            path: "map".into(),
            values: ["not readable".into(), "-1".into()],
            relation: Relation::Differs,
        };
        assert_eq!([0, 1].map(|from| unreadable.copyable(from)), [false, true]);
    }

    #[test]
    fn an_update_says_what_it_leaves_alone() {
        let stored = set(
            &[
                ("a", Number::Integer(1), "uint16"),
                ("map2[0]", Number::Integer(1), "uint16"),
            ],
            Some((&[2], &[1, 2])),
        );
        let array = ArrayValues {
            kind: U16,
            dimensions: vec![2].into(),
            values: vec![RawValue::Unsigned(1); 2].into(),
        };
        let mut new = Values::default();
        assert_eq!(new.kept(&stored), 3);
        new.arrays.insert("map2".into(), array);
        assert_eq!(new.kept(&stored), 2);
        assert_eq!(new.describe(), "map2 (2 values)");
        new.scalars.insert("a".into(), (U16, RawValue::Unsigned(1)));
        assert_eq!(new.kept(&stored), 1);
        assert_eq!(new.describe(), "1 parameter, map2 (2 values)");
    }
}
