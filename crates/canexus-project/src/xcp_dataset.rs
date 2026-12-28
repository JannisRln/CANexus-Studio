//! Parameter sets of an ECU (`canexus/calibration/*.toml`, REQ-CAL-007,
//! REQ-XCP-UX-009).
//!
//! A set holds raw values by qualified path, like the limits in the project
//! metadata, and the type each value was read as. It is offline data: reading
//! or comparing it never sends anything. Fields of other tools are kept.
//!
//! Single values are in `[values]` with their type in `[contracts]`. A whole
//! array is one entry of `[arrays]`, nested like its dimensions. A cell has
//! one place only: in its array if the set has that, else in `[values]`.

use std::collections::{BTreeMap, BTreeSet};

use toml::{Table, Value};

use crate::{
    discovery::Kind,
    objects::{Catalog, ObjectId},
    valid_page_name,
};

/// Longest display name of a set in bytes.
pub const MAX_NAME_BYTES: usize = 128;

/// A stored number, exactly as the file has it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Number {
    Integer(i64),
    Float(f64),
    Bool(bool),
}

impl std::fmt::Display for Number {
    /// Shortest text that reads back unchanged.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Integer(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
            Self::Bool(value) => write!(f, "{}", u8::from(*value)),
        }
    }
}

/// One value of a set.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub number: Number,
    /// Type the value was read as, for example `uint16`; `None` if the file
    /// does not say.
    pub expected_type: Option<String>,
    /// The file declares a conversion or another meaning than the raw value,
    /// so the number must not be used as one.
    pub converted: bool,
}

/// The cells of one array in the order of the memory.
#[derive(Clone, Debug, PartialEq)]
pub struct Array {
    pub dimensions: Vec<u32>,
    pub numbers: Vec<Number>,
    pub expected_type: Option<String>,
    /// As in [`Entry`]; also set if the file has another form than expected,
    /// and then there are no numbers.
    pub converted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParameterSet {
    /// Name of its file without the extension.
    pub id: String,
    pub name: String,
    pub ecu: String,
    pub values: BTreeMap<String, Entry>,
    pub arrays: BTreeMap<String, Array>,
}

impl ParameterSet {
    /// Value of a parameter, which may be a cell of an array.
    #[must_use]
    pub fn value(&self, path: &str) -> Option<Entry> {
        if let Some(entry) = self.values.get(path) {
            return Some(entry.clone());
        }
        let (array, position) = split(path)?;
        let array = self.arrays.get(array)?;
        let number = *array.numbers.get(offset(&position, &array.dimensions)?)?;
        Some(Entry {
            number,
            expected_type: array.expected_type.clone(),
            converted: array.converted,
        })
    }
}

/// `map[1][2]` as the path of the array and the position of the cell.
#[must_use]
pub fn split(path: &str) -> Option<(&str, Vec<u32>)> {
    let mut rest = path;
    let mut position = Vec::new();
    while let Some((before, index)) = rest
        .strip_suffix(']')
        .and_then(|inside| inside.rsplit_once('['))
    {
        position.push(index.parse().ok()?);
        rest = before;
    }
    position.reverse();
    (!position.is_empty() && !rest.is_empty()).then_some((rest, position))
}

/// Place of a cell in the order of the memory.
#[must_use]
pub fn offset(position: &[u32], dimensions: &[u32]) -> Option<usize> {
    if position.len() != dimensions.len() {
        return None;
    }
    position
        .iter()
        .zip(dimensions)
        .try_fold(0usize, |offset, (&at, &length)| {
            (at < length).then_some(())?;
            offset
                .checked_mul(length as usize)?
                .checked_add(at as usize)
        })
}

/// Every parameter set of a project, by name.
#[must_use]
pub fn read(catalog: &Catalog) -> Vec<ParameterSet> {
    let mut sets: Vec<_> = catalog
        .files()
        .iter()
        .filter(|(id, _)| id.0 == Kind::Calibration)
        .filter_map(|(id, file)| {
            let table = parse(&file.text)?;
            let contracts = table.get("contracts");
            let arrays: BTreeMap<_, _> = table
                .get("arrays")
                .and_then(Value::as_table)
                .into_iter()
                .flatten()
                .map(|(path, value)| (path.clone(), array(value)))
                .collect();
            let values = table
                .get("values")?
                .as_table()?
                .iter()
                .filter(|(path, _)| {
                    split(path).is_none_or(|(array, _)| !arrays.contains_key(array))
                })
                .filter_map(|(path, value)| {
                    let contract = contracts.and_then(|contracts| contracts.get(path));
                    Some((path.clone(), entry(value, contract)?))
                })
                .collect();
            Some(ParameterSet {
                id: id.1.clone(),
                name: table
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&id.1)
                    .to_owned(),
                ecu: table.get("ecu")?.as_str()?.to_owned(),
                values,
                arrays,
            })
        })
        .collect();
    sets.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
    sets
}

fn parse(text: &str) -> Option<Table> {
    text.trim_start_matches('\u{feff}').parse().ok()
}

fn number(value: &Value) -> Option<Number> {
    Some(match value {
        Value::Integer(value) => Number::Integer(*value),
        Value::Float(value) if value.is_finite() => Number::Float(*value),
        Value::Boolean(value) => Number::Bool(*value),
        _ => return None,
    })
}

fn toml_number(number: Number) -> Value {
    match number {
        Number::Integer(value) => Value::Integer(value),
        Number::Float(value) => Value::Float(value),
        Number::Bool(value) => Value::Boolean(value),
    }
}

fn array(value: &Value) -> Array {
    // The entry of an array has the fields of a contract beside its values.
    let facts = entry(&Value::Integer(0), Some(value));
    let mut dimensions = Vec::new();
    let mut numbers = Vec::new();
    let read = value
        .get("values")
        .is_some_and(|values| flatten(values, 0, &mut dimensions, &mut numbers));
    if !read {
        dimensions.clear();
        numbers.clear();
    }
    Array {
        dimensions,
        numbers,
        converted: !read || facts.as_ref().is_none_or(|facts| facts.converted),
        expected_type: facts.and_then(|facts| facts.expected_type),
    }
}

/// Collects the cells of nested lists; `false` unless all lists of a level
/// are equally long.
fn flatten(
    value: &Value,
    level: usize,
    dimensions: &mut Vec<u32>,
    numbers: &mut Vec<Number>,
) -> bool {
    let Value::Array(items) = value else {
        // Only below at least one list, and not beside further lists.
        let Some(number) = number(value).filter(|_| level > 0 && dimensions.len() == level) else {
            return false;
        };
        numbers.push(number);
        return true;
    };
    let Ok(length) = u32::try_from(items.len()) else {
        return false;
    };
    match dimensions.get(level) {
        Some(known) if *known != length => return false,
        Some(_) => {}
        // A list where an earlier one had numbers.
        None if !numbers.is_empty() => return false,
        None => dimensions.push(length),
    }
    length > 0
        && items
            .iter()
            .all(|item| flatten(item, level + 1, dimensions, numbers))
}

/// Nested lists of the given lengths.
fn nested(numbers: &[Number], dimensions: &[u32]) -> Value {
    match dimensions {
        [] | [_] => Value::Array(numbers.iter().copied().map(toml_number).collect()),
        [_, inner @ ..] => {
            let size = inner.iter().map(|&length| length as usize).product();
            Value::Array(
                numbers
                    .chunks(size)
                    .map(|part| nested(part, inner))
                    .collect(),
            )
        }
    }
}

fn entry(value: &Value, contract: Option<&Value>) -> Option<Entry> {
    let number = number(value)?;
    let field = |key: &str| contract.and_then(|contract| contract.get(key));
    let raw = field("representation").is_none_or(|value| value.as_str() == Some("raw"));
    // A contract or type that is no text of the expected form says something
    // this version cannot check.
    let readable =
        contract.is_none_or(Value::is_table) && field("expected_type").is_none_or(Value::is_str);
    Some(Entry {
        number,
        expected_type: field("expected_type")
            .and_then(Value::as_str)
            .map(str::to_owned),
        converted: !raw || !readable || field("conversion").is_some(),
    })
}

/// A raw value to store and the name of its type.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NewValue {
    pub number: Number,
    pub type_name: &'static str,
}

/// The raw cells of an array to store, in the order of the memory.
#[derive(Clone, Debug, PartialEq)]
pub struct NewArray {
    pub dimensions: Vec<u32>,
    pub numbers: Vec<Number>,
    pub type_name: &'static str,
}

/// What to store in a set, by qualified path.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewValues {
    pub values: BTreeMap<String, NewValue>,
    pub arrays: BTreeMap<String, NewArray>,
}

/// Content of a new set. Refuses an ID that is already used.
pub fn create(
    catalog: &Catalog,
    id: &str,
    name: &str,
    ecu: &str,
    values: &NewValues,
) -> Result<(ObjectId, Table), &'static str> {
    let (key, name) = new_key(catalog, id, name)?;
    let mut table = Table::new();
    table.insert("schema_version".into(), Value::Integer(1));
    table.insert("id".into(), Value::String(id.to_owned()));
    table.insert("name".into(), Value::String(name));
    table.insert("ecu".into(), Value::String(ecu.to_owned()));
    table.insert("values".into(), Value::Table(Table::new()));
    put(&mut table, values)?;
    Ok((key, table))
}

/// Key and trimmed name of a set that does not exist yet.
fn new_key(catalog: &Catalog, id: &str, name: &str) -> Result<(ObjectId, String), &'static str> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
        return Err("Enter a name of at most 128 characters");
    }
    if !valid_page_name(id) {
        return Err("The name needs at least one letter from A to Z");
    }
    let key = ObjectId(Kind::Calibration, id.to_owned());
    if catalog.files().contains_key(&key) {
        return Err("A parameter set with this name already exists");
    }
    Ok((key, name.to_owned()))
}

fn stored(catalog: &Catalog, id: &str) -> Result<(ObjectId, Table), &'static str> {
    let key = ObjectId(Kind::Calibration, id.to_owned());
    let table = catalog.files().get(&key).and_then(|file| parse(&file.text));
    Ok((
        key,
        table.ok_or("The parameter set does not exist any more")?,
    ))
}

/// A second set with the content of `id`, also the fields of other tools.
pub fn duplicate(
    catalog: &Catalog,
    id: &str,
    new_id: &str,
    name: &str,
) -> Result<(ObjectId, Table), &'static str> {
    let (key, name) = new_key(catalog, new_id, name)?;
    let (_, mut table) = stored(catalog, id)?;
    table.insert("id".into(), Value::String(new_id.to_owned()));
    table.insert("name".into(), Value::String(name));
    Ok((key, table))
}

/// Content of the set `to` after it took the parameters and cells `paths` of
/// `from` with their meaning. Everything else in it stays.
pub fn copy(
    catalog: &Catalog,
    from: &str,
    to: &str,
    paths: &BTreeSet<String>,
) -> Result<(ObjectId, Table), &'static str> {
    const GONE: &str = "The other set does not have this value any more";
    let (_, source) = stored(catalog, from)?;
    let (key, mut target) = stored(catalog, to)?;
    if source.get("ecu").and_then(Value::as_str) != target.get("ecu").and_then(Value::as_str) {
        return Err("The parameter sets belong to different ECUs");
    }
    let within = |section: &str, path: &str| source.get(section).and_then(|table| table.get(path));
    let mut cells: BTreeMap<&str, Vec<Vec<u32>>> = BTreeMap::new();
    for path in paths {
        let part = split(path);
        if let Some((array, position)) = part.filter(|(array, _)| within("arrays", array).is_some())
        {
            cells.entry(array).or_default().push(position);
            continue;
        }
        let value = within("values", path).ok_or(GONE)?;
        let contract = within("contracts", path);
        copy_value(&mut target, path, value, contract)?;
    }
    for (path, positions) in cells {
        let entry = within("arrays", path).ok_or(GONE)?;
        copy_cells(&mut target, path, entry, &positions)?;
    }
    Ok((key, target))
}

const UNREADABLE: &str = "The parameter set is unreadable";
const DIFFERENT: &str =
    "The set has the whole array in another form. Update it in the XCP Array widget";

fn copy_value(
    target: &mut Table,
    path: &str,
    value: &Value,
    contract: Option<&Value>,
) -> Result<(), &'static str> {
    if let Some((array, position)) = split(path).filter(|(array, _)| has_array(target, array)) {
        let facts = entry(value, contract).filter(|facts| !facts.converted);
        let facts = facts.ok_or(DIFFERENT)?;
        let cells = [(position, facts.number)];
        return set_cells(target, array, &cells, facts.expected_type.as_deref());
    }
    section(target, "values")?.insert(path.to_owned(), value.clone());
    let contracts = section(target, "contracts")?;
    match contract {
        Some(contract) => contracts.insert(path.to_owned(), contract.clone()),
        None => contracts.remove(path),
    };
    Ok(())
}

fn copy_cells(
    target: &mut Table,
    path: &str,
    entry: &Value,
    positions: &[Vec<u32>],
) -> Result<(), &'static str> {
    let known = array(entry);
    let whole = !known.numbers.is_empty() && positions.len() == known.numbers.len();
    let present = target.get("arrays").and_then(|arrays| arrays.get(path));
    let same_size = present.is_none_or(|present| array(present).dimensions == known.dimensions);
    if whole && same_size {
        remove_cells(target, path);
        section(target, "arrays")?.insert(path.to_owned(), entry.clone());
        return Ok(());
    }
    if known.converted {
        return Err("Single values of an array with converted values cannot be copied");
    }
    let cells = positions
        .iter()
        .map(|position| {
            let number = offset(position, &known.dimensions).and_then(|at| known.numbers.get(at));
            Some((position.clone(), *number?))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or("The other set does not have this value any more")?;
    let kind = known.expected_type.as_deref();
    if present.is_some() {
        return set_cells(target, path, &cells, kind);
    }
    let mut contract = Table::new();
    contract.insert("representation".into(), Value::String("raw".into()));
    if let Some(kind) = kind {
        contract.insert("expected_type".into(), Value::String(kind.to_owned()));
    }
    let contract = Value::Table(contract);
    for (position, number) in cells {
        let subscript: String = position.iter().map(|at| format!("[{at}]")).collect();
        let path = format!("{path}{subscript}");
        copy_value(target, &path, &toml_number(number), Some(&contract))?;
    }
    Ok(())
}

fn has_array(table: &Table, path: &str) -> bool {
    let arrays = table.get("arrays");
    arrays.is_some_and(|arrays| arrays.get(path).is_some())
}

/// Removes the single cells of an array that gets one entry.
fn remove_cells(table: &mut Table, path: &str) {
    for section in ["values", "contracts"] {
        if let Some(entries) = table.get_mut(section).and_then(Value::as_table_mut) {
            entries.retain(|key, _| split(key).is_none_or(|(array, _)| array != path));
        }
    }
}

fn section<'a>(table: &'a mut Table, name: &str) -> Result<&'a mut Table, &'static str> {
    table
        .entry(name)
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or(UNREADABLE)
}

/// Content of a set after `values` were replaced or added. Its other
/// parameters and fields stay.
pub fn update(
    catalog: &Catalog,
    id: &str,
    ecu: &str,
    values: &NewValues,
) -> Result<(ObjectId, Table), &'static str> {
    let (key, mut table) = stored(catalog, id)?;
    if table.get("ecu").and_then(Value::as_str) != Some(ecu) {
        return Err("The parameter set belongs to another ECU");
    }
    put(&mut table, values)?;
    Ok((key, table))
}

/// Content of a set after `values` were changed and the single values
/// `removed` were left out. Everything else in it stays.
pub fn edit(
    catalog: &Catalog,
    id: &str,
    ecu: &str,
    values: &NewValues,
    removed: &BTreeSet<String>,
) -> Result<(ObjectId, Table), &'static str> {
    let (key, mut table) = stored(catalog, id)?;
    if table.get("ecu").and_then(Value::as_str) != Some(ecu) {
        return Err("The parameter set belongs to another ECU");
    }
    if *values != NewValues::default() {
        put(&mut table, values)?;
    }
    for path in removed {
        for section in ["values", "contracts"] {
            if let Some(entries) = table.get_mut(section).and_then(Value::as_table_mut) {
                entries.remove(path);
            }
        }
    }
    Ok((key, table))
}

fn put(table: &mut Table, new: &NewValues) -> Result<(), &'static str> {
    if new.values.is_empty() && new.arrays.is_empty() {
        return Err("There is no current ECU value to save");
    }
    let mut numbers = new
        .values
        .values()
        .map(|value| &value.number)
        .chain(new.arrays.values().flat_map(|array| &array.numbers));
    if numbers.any(|number| matches!(number, Number::Float(number) if !number.is_finite())) {
        return Err("Only finite values can be saved");
    }
    for (path, array) in &new.arrays {
        let cells = array
            .dimensions
            .iter()
            .try_fold(1usize, |cells, &length| cells.checked_mul(length as usize));
        if array.dimensions.is_empty() || cells != Some(array.numbers.len()) || cells == Some(0) {
            return Err("The array has another size than its values");
        }
        // Its cells have no second place in the set.
        remove_cells(table, path);
        let contract = subtable(table, "arrays", path).ok_or(UNREADABLE)?;
        describe(contract, array.type_name);
        contract.insert("values".into(), nested(&array.numbers, &array.dimensions));
    }
    for (path, value) in &new.values {
        if let Some((array, position)) = split(path).filter(|(array, _)| has_array(table, array)) {
            let cells = [(position, value.number)];
            set_cells(table, array, &cells, Some(value.type_name))?;
            continue;
        }
        table
            .get_mut("values")
            .and_then(Value::as_table_mut)
            .ok_or(UNREADABLE)?
            .insert(path.clone(), toml_number(value.number));
        let contract = subtable(table, "contracts", path).ok_or(UNREADABLE)?;
        describe(contract, value.type_name);
    }
    Ok(())
}

fn subtable<'a>(table: &'a mut Table, section: &str, path: &str) -> Option<&'a mut Table> {
    table
        .entry(section)
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()?
        .entry(path)
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
}

/// Marks new numbers as raw values, whatever the old ones were.
fn describe(contract: &mut Table, type_name: &str) {
    contract.remove("conversion");
    contract.insert("expected_type".into(), Value::String(type_name.to_owned()));
    contract.insert("representation".into(), Value::String("raw".into()));
}

/// Changes cells of a stored array. The other cells keep their meaning, so
/// the type must be the same.
fn set_cells(
    table: &mut Table,
    path: &str,
    cells: &[(Vec<u32>, Number)],
    expected_type: Option<&str>,
) -> Result<(), &'static str> {
    let stored = table
        .get_mut("arrays")
        .and_then(|arrays| arrays.get_mut(path))
        .ok_or(DIFFERENT)?;
    let known = array(stored);
    if known.converted || known.expected_type.as_deref() != expected_type {
        return Err(DIFFERENT);
    }
    for (position, number) in cells {
        offset(position, &known.dimensions).ok_or(DIFFERENT)?;
        let mut cell = stored.get_mut("values").ok_or(DIFFERENT)?;
        for &at in position {
            cell = cell.get_mut(at as usize).ok_or(DIFFERENT)?;
        }
        *cell = toml_number(*number);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::Fragment;

    fn catalog(files: &[(&str, &str)]) -> Catalog {
        Catalog::from_files(files.iter().map(|(name, text)| {
            (
                ObjectId(Kind::Calibration, (*name).into()),
                Fragment {
                    root: "canexus/calibration".into(),
                    text: (*text).into(),
                },
            )
        }))
    }

    fn new(number: Number, type_name: &'static str) -> NewValue {
        NewValue { number, type_name }
    }

    fn scalars(values: &[(String, NewValue)]) -> NewValues {
        NewValues {
            values: values.iter().cloned().collect(),
            ..NewValues::default()
        }
    }

    const BASE: &str = "schema_version = 1\nid = \"base\"\necu = \"motor\"\nauthor = \"x\"\n\
        [values]\n\"pid.kp\" = 1.25\n\"limit\" = 3\n\"on\" = true\n\"scaled\" = 90.0\n\
        [contracts.\"limit\"]\nexpected_type = \"uint16\"\nrepresentation = \"raw\"\nnote = \"n\"\n\
        [contracts.\"scaled\"]\nrepresentation = \"physical\"\n";

    #[test]
    fn a_minimal_set_is_read_and_converted_values_are_marked() {
        let sets = read(&catalog(&[("base", BASE)]));
        let [set] = &sets[..] else { panic!("one set") };
        assert_eq!((set.name.as_str(), set.ecu.as_str()), ("base", "motor"));
        assert_eq!(set.values["pid.kp"].number, Number::Float(1.25));
        assert_eq!(set.values["pid.kp"].expected_type, None);
        assert_eq!(set.values["limit"].expected_type.as_deref(), Some("uint16"));
        assert_eq!(set.values["on"].number.to_string(), "1");
        assert!(set.values["scaled"].converted && !set.values["limit"].converted);
    }

    #[test]
    fn an_update_keeps_other_parameters_and_fields() {
        let files = catalog(&[("base", BASE)]);
        let values = [
            ("limit".to_owned(), new(Number::Integer(7), "int32")),
            ("scaled".to_owned(), new(Number::Integer(900), "int16")),
            ("new".to_owned(), new(Number::Float(0.1), "float32")),
        ];
        let values = scalars(&values);
        let (id, table) = update(&files, "base", "motor", &values).unwrap();
        assert_eq!(id.1, "base");
        assert_eq!(table["author"].as_str(), Some("x"));
        assert_eq!(table["contracts"]["limit"]["note"].as_str(), Some("n"));
        let text = toml::to_string(&table).unwrap();
        let sets = read(&catalog(&[("base", &text)]));
        assert_eq!(sets[0].values["pid.kp"].number, Number::Float(1.25));
        assert_eq!(sets[0].values["limit"].number, Number::Integer(7));
        assert_eq!(
            sets[0].values["limit"].expected_type.as_deref(),
            Some("int32")
        );
        assert!(!sets[0].values["scaled"].converted, "now a raw value");
        assert_eq!(sets[0].values["new"].number, Number::Float(0.1));
        assert!(update(&files, "base", "other", &values).is_err());
        assert!(update(&files, "gone", "motor", &values).is_err());
        assert!(update(&files, "base", "motor", &NewValues::default()).is_err());
    }

    #[test]
    fn a_new_set_never_replaces_another_one() {
        let files = catalog(&[("base", BASE)]);
        let values = scalars(&[("limit".to_owned(), new(Number::Integer(7), "uint16"))]);
        let (id, table) = create(&files, "winter", " Winter ", "motor", &values).unwrap();
        assert_eq!(id, ObjectId(Kind::Calibration, "winter".into()));
        let sets = read(&catalog(&[("winter", &toml::to_string(&table).unwrap())]));
        assert_eq!(sets[0].name, "Winter");
        for (id, name) in [("base", "Base"), ("", "…"), ("con", "con"), ("x", " ")] {
            assert!(create(&files, id, name, "motor", &values).is_err(), "{id}");
        }
        let nan = scalars(&[("a".to_owned(), new(Number::Float(f64::NAN), "float32"))]);
        assert!(create(&files, "nan", "nan", "motor", &nan).is_err());
    }

    fn grid(dimensions: &[u32], numbers: &[i64]) -> NewValues {
        let array = NewArray {
            dimensions: dimensions.to_vec(),
            numbers: numbers.iter().copied().map(Number::Integer).collect(),
            type_name: "int16",
        };
        NewValues {
            arrays: [("map".to_owned(), array)].into(),
            ..NewValues::default()
        }
    }

    #[test]
    fn an_array_is_stored_once_and_its_cells_are_found() {
        let cell =
            |value| scalars(&[("map[1][2]".to_owned(), new(Number::Integer(value), "int16"))]);
        let files = catalog(&[("base", BASE)]);
        let next = |files: &Catalog, new: &NewValues| {
            let (_, table) = update(files, "base", "motor", new).unwrap();
            catalog(&[("base", &toml::to_string(&table).unwrap())])
        };
        let files = next(&files, &cell(9));
        assert_eq!(
            read(&files)[0].value("map[1][2]").unwrap().number,
            Number::Integer(9)
        );
        // The whole array replaces the single cell.
        let files = next(&files, &grid(&[2, 3], &[1, 2, 3, 4, 5, 6]));
        let set = &read(&files)[0];
        assert!(!set.values.contains_key("map[1][2]"));
        assert_eq!(set.arrays["map"].dimensions, [2, 3]);
        assert_eq!(set.value("map[1][2]").unwrap().number, Number::Integer(6));
        assert_eq!(set.value("map[1][3]"), None);
        assert_eq!(set.value("map[1]"), None);
        assert!(set.value("limit").is_some());
        // A single cell changes the array.
        let files = next(&files, &cell(-7));
        let set = &read(&files)[0];
        assert_eq!(set.arrays["map"].numbers[5], Number::Integer(-7));
        assert_eq!(set.arrays["map"].numbers[4], Number::Integer(5));
        assert!(!set.values.contains_key("map[1][2]"));
        for (path, type_name) in [("map[1][2]", "uint16"), ("map[9][0]", "int16")] {
            let new = scalars(&[(path.to_owned(), new(Number::Integer(1), type_name))]);
            assert!(update(&files, "base", "motor", &new).is_err(), "{path}");
        }
        assert!(update(&files, "base", "motor", &grid(&[2, 3], &[1])).is_err());
        assert!(update(&files, "base", "motor", &grid(&[], &[1])).is_err());
    }

    fn copied(from: &str, to: &str, paths: &[&str]) -> Result<ParameterSet, &'static str> {
        let files = catalog(&[("from", from), ("to", to)]);
        let paths = paths.iter().map(|path| (*path).to_owned()).collect();
        let (id, table) = copy(&files, "from", "to", &paths)?;
        assert_eq!(id.1, "to");
        let text = toml::to_string(&table).unwrap();
        Ok(read(&catalog(&[("to", &text)])).remove(0))
    }

    #[test]
    fn copied_values_keep_their_meaning_and_the_rest_stays() {
        let to = "ecu = \"motor\"\n[values]\nlimit = 9\nown = 5\n\
            [contracts.\"pid.kp\"]\nconversion = \"c\"\n";
        let set = copied(BASE, to, &["limit", "scaled", "pid.kp"]).unwrap();
        assert_eq!(set.values["limit"].number, Number::Integer(3));
        assert_eq!(set.values["limit"].expected_type.as_deref(), Some("uint16"));
        assert!(set.values["scaled"].converted, "still a converted value");
        assert!(!set.values["pid.kp"].converted, "no old conversion");
        assert_eq!(set.values["own"].number, Number::Integer(5));
        assert!(!set.values.contains_key("on"));
        assert!(copied(BASE, to, &["gone"]).is_err());
        assert!(copied(BASE, "ecu = \"other\"\n[values]\n", &["limit"]).is_err());
    }

    #[test]
    fn cells_are_copied_into_the_form_the_other_set_has() {
        let all = ["map[0][0]", "map[0][1]", "map[1][0]", "map[1][1]"];
        let with = |kind: &str, values: &str| {
            format!("{BASE}[arrays.map]\nexpected_type = \"{kind}\"\nvalues = {values}\n")
        };
        let numbers = |set: &ParameterSet| set.arrays["map"].numbers.clone();
        let from = with("int16", "[[1, 2], [3, 4]]");
        // One cell into an array, into a set without it, and all of them.
        let set = copied(&from, &with("int16", "[[5, 6], [7, 8]]"), &all[1..2]).unwrap();
        assert_eq!(numbers(&set), [5, 2, 7, 8].map(Number::Integer));
        let set = copied(&from, BASE, &all[1..3]).unwrap();
        assert!(set.arrays.is_empty());
        let cell = &set.values["map[1][0]"];
        assert_eq!(cell.number, Number::Integer(3));
        assert_eq!(cell.expected_type.as_deref(), Some("int16"));
        let cells = format!("{BASE}[contracts]\n\"map[0][1]\" = {{}}\n");
        let cells = cells.replace("[values]\n", "[values]\n\"map[0][1]\" = 9\n");
        let cells = cells.replace("[contracts]\n\"map", "[contracts.\"map");
        let cells = cells.replace("\" = {}\n", "\"]\nexpected_type = \"int16\"\n");
        let set = copied(&from, &cells, &all).unwrap();
        assert_eq!(numbers(&set), [1, 2, 3, 4].map(Number::Integer));
        assert!(!set.values.contains_key("map[0][1]"), "one place only");
        // A single cell into an array.
        let set = copied(&cells, &from, &all[1..2]).unwrap();
        assert_eq!(numbers(&set), [1, 9, 3, 4].map(Number::Integer));
        // Another type only as a whole, another size not at all.
        let other = with("uint8", "[[5, 6], [7, 8]]");
        assert!(copied(&from, &other, &all[..1]).is_err());
        let set = copied(&from, &other, &all).unwrap();
        assert_eq!(set.arrays["map"].expected_type.as_deref(), Some("int16"));
        assert!(copied(&from, &with("int16", "[[1, 2]]"), &all).is_err());
    }

    #[test]
    fn values_are_changed_and_left_out_together() {
        let files = catalog(&[("base", BASE)]);
        let values = scalars(&[("limit".to_owned(), new(Number::Integer(7), "uint16"))]);
        let removed = BTreeSet::from(["scaled".to_owned(), "gone".to_owned()]);
        let (_, table) = edit(&files, "base", "motor", &values, &removed).unwrap();
        assert_eq!(table["contracts"]["limit"]["note"].as_str(), Some("n"));
        assert!(table["contracts"].get("scaled").is_none());
        let set = &read(&catalog(&[("base", &toml::to_string(&table).unwrap())]))[0];
        assert_eq!(set.values["limit"].number, Number::Integer(7));
        assert_eq!(
            set.values.keys().collect::<Vec<_>>(),
            ["limit", "on", "pid.kp"]
        );
        let none = NewValues::default();
        assert!(edit(&files, "base", "motor", &none, &removed).is_ok());
        assert!(edit(&files, "base", "other", &none, &removed).is_err());
    }

    #[test]
    fn a_duplicate_has_its_own_name_and_the_same_content() {
        let files = catalog(&[("base", BASE)]);
        let (id, table) = duplicate(&files, "base", "winter", " Winter ").unwrap();
        assert_eq!(id.1, "winter");
        assert_eq!(table["author"].as_str(), Some("x"));
        assert_eq!(table["id"].as_str(), Some("winter"));
        let copy = &read(&catalog(&[("winter", &toml::to_string(&table).unwrap())]))[0];
        assert_eq!(copy.name, "Winter");
        assert_eq!(copy.values, read(&files)[0].values);
        assert!(duplicate(&files, "base", "base", "Base").is_err());
        assert!(duplicate(&files, "gone", "winter", "Winter").is_err());
    }

    #[test]
    fn an_irregular_array_is_kept_but_not_used() {
        for values in [
            "[[1, 2], [3]]",
            "[1, [2]]",
            "[[1], 2]",
            "[[], []]",
            "[\"1\"]",
            "[nan]",
            "3",
        ] {
            let text = format!("{BASE}[arrays.map]\nvalues = {values}\n");
            let array = &read(&catalog(&[("base", &text)]))[0].arrays["map"];
            assert!(array.converted && array.numbers.is_empty(), "{values}");
        }
        let text = format!("{BASE}[arrays.map]\nvalues = [[[1], [2]], [[3], [4]]]\n");
        let array = &read(&catalog(&[("base", &text)]))[0].arrays["map"];
        assert_eq!(
            (&array.dimensions[..], array.numbers.len()),
            (&[2, 2, 1][..], 4)
        );
        assert!(!array.converted);
    }

    #[test]
    fn only_trailing_indices_name_a_cell() {
        assert_eq!(split("a[1].b[2][3]"), Some(("a[1].b", vec![2, 3])));
        for path in ["a", "a[1].b", "a[x]", "a[-1]", "[1]", "a]"] {
            assert_eq!(split(path), None, "{path}");
        }
    }
}
