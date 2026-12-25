//! Parameter sets of an ECU (`canexus/calibration/*.toml`, REQ-CAL-007,
//! REQ-XCP-UX-009).
//!
//! A set holds raw values by qualified path, like the limits in the project
//! metadata, and the type each value was read as. It is offline data: reading
//! or comparing it never sends anything. Fields of other tools are kept.

use std::collections::BTreeMap;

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

#[derive(Clone, Debug, PartialEq)]
pub struct ParameterSet {
    /// Name of its file without the extension.
    pub id: String,
    pub name: String,
    pub ecu: String,
    pub values: BTreeMap<String, Entry>,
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
            let values = table
                .get("values")?
                .as_table()?
                .iter()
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
            })
        })
        .collect();
    sets.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
    sets
}

fn parse(text: &str) -> Option<Table> {
    text.trim_start_matches('\u{feff}').parse().ok()
}

fn entry(value: &Value, contract: Option<&Value>) -> Option<Entry> {
    let number = match value {
        Value::Integer(value) => Number::Integer(*value),
        Value::Float(value) if value.is_finite() => Number::Float(*value),
        Value::Boolean(value) => Number::Bool(*value),
        _ => return None,
    };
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

/// Content of a new set. Refuses an ID that is already used.
pub fn create(
    catalog: &Catalog,
    id: &str,
    name: &str,
    ecu: &str,
    values: &BTreeMap<String, NewValue>,
) -> Result<(ObjectId, Table), &'static str> {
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
    let mut table = Table::new();
    table.insert("schema_version".into(), Value::Integer(1));
    table.insert("id".into(), Value::String(id.to_owned()));
    table.insert("name".into(), Value::String(name.to_owned()));
    table.insert("ecu".into(), Value::String(ecu.to_owned()));
    table.insert("values".into(), Value::Table(Table::new()));
    put(&mut table, values)?;
    Ok((key, table))
}

/// Content of a set after `values` were replaced or added. Its other
/// parameters and fields stay.
pub fn update(
    catalog: &Catalog,
    id: &str,
    ecu: &str,
    values: &BTreeMap<String, NewValue>,
) -> Result<(ObjectId, Table), &'static str> {
    let key = ObjectId(Kind::Calibration, id.to_owned());
    let mut table = catalog
        .files()
        .get(&key)
        .and_then(|file| parse(&file.text))
        .ok_or("The parameter set does not exist any more")?;
    if table.get("ecu").and_then(Value::as_str) != Some(ecu) {
        return Err("The parameter set belongs to another ECU");
    }
    put(&mut table, values)?;
    Ok((key, table))
}

fn put(table: &mut Table, values: &BTreeMap<String, NewValue>) -> Result<(), &'static str> {
    const UNREADABLE: &str = "The parameter set is unreadable";
    if values.is_empty() {
        return Err("There is no current ECU value to save");
    }
    if values
        .values()
        .any(|value| matches!(value.number, Number::Float(number) if !number.is_finite()))
    {
        return Err("Only finite values can be saved");
    }
    let stored = table
        .get_mut("values")
        .and_then(Value::as_table_mut)
        .ok_or(UNREADABLE)?;
    for (path, value) in values {
        let number = match value.number {
            Number::Integer(value) => Value::Integer(value),
            Number::Float(value) => Value::Float(value),
            Number::Bool(value) => Value::Boolean(value),
        };
        stored.insert(path.clone(), number);
    }
    let contracts = table
        .entry("contracts")
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or(UNREADABLE)?;
    for (path, value) in values {
        let contract = contracts
            .entry(path)
            .or_insert_with(|| Value::Table(Table::new()))
            .as_table_mut()
            .ok_or(UNREADABLE)?;
        // The new number is a raw value, whatever the old one was.
        contract.remove("conversion");
        contract.insert(
            "expected_type".into(),
            Value::String(value.type_name.to_owned()),
        );
        contract.insert("representation".into(), Value::String("raw".into()));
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
        ]
        .into();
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
        assert!(update(&files, "base", "motor", &BTreeMap::new()).is_err());
    }

    #[test]
    fn a_new_set_never_replaces_another_one() {
        let files = catalog(&[("base", BASE)]);
        let values: BTreeMap<_, _> =
            [("limit".to_owned(), new(Number::Integer(7), "uint16"))].into();
        let (id, table) = create(&files, "winter", " Winter ", "motor", &values).unwrap();
        assert_eq!(id, ObjectId(Kind::Calibration, "winter".into()));
        let sets = read(&catalog(&[("winter", &toml::to_string(&table).unwrap())]));
        assert_eq!(sets[0].name, "Winter");
        for (id, name) in [("base", "Base"), ("", "…"), ("con", "con"), ("x", " ")] {
            assert!(create(&files, id, name, "motor", &values).is_err(), "{id}");
        }
        let nan = [("a".to_owned(), new(Number::Float(f64::NAN), "float32"))].into();
        assert!(create(&files, "nan", "nan", "motor", &nan).is_err());
    }
}
