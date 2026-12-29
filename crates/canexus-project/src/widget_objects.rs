//! Named objects of a widget in files of their own (ADR-015, stage 5).
//!
//! A widget hands over its objects in the field `objects` of its JSON
//! configuration: `{"objects": {"filters": {"engine-5c1e0b7a": {...}}}}`. In
//! the project each of them is `<widget file>/filters/engine-5c1e0b7a.toml`.
//! The folder says which widget an object belongs to and the file name which
//! object it is, so that a copied file is a complete new object.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value as Json;
use toml::{Table, Value};
use toml_edit::{Array, DocumentMut, InlineTable, Item};

use crate::widget_payload::{self, Node};
use crate::workspace::portable_stem;

/// Field of the configuration that holds the objects.
const FIELD: &str = "\"objects\"";
const VERSION: i64 = 1;

/// Objects by collection and name, joined by a slash.
pub(crate) type Objects = BTreeMap<String, Table>;

/// Whether a name can be a file or folder on every system.
pub(crate) fn valid_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(['.', ' '])
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        && portable_stem(&stem.trim_end().to_ascii_lowercase())
}

/// Separates the objects from a configuration. `None` if it has none.
///
/// # Errors
/// Returns why the objects cannot be saved as files.
pub(crate) fn split(configuration: &str) -> Result<Option<(String, Objects)>, String> {
    let Some(Node::Object(mut fields)) = widget_payload::object(configuration) else {
        return Ok(None);
    };
    let Some(index) = fields.iter().position(|(name, _)| *name == FIELD) else {
        return Ok(None);
    };
    let (_, node) = fields.remove(index);
    let text = widget_payload::write(&node);
    let all: BTreeMap<String, BTreeMap<String, serde_json::Map<String, Json>>> =
        serde_json::from_str(&text).map_err(|error| format!("objects of a widget: {error}"))?;
    let mut objects = Objects::new();
    let mut portable = BTreeSet::new();
    for (collection, entries) in all {
        for (name, fields) in entries {
            let path = format!("{collection}/{name}");
            if !valid_name(&collection) || !valid_name(&name) {
                return Err(format!("{path} is no valid file name"));
            }
            if !portable.insert(path.to_lowercase()) {
                return Err(format!("{path} exists in upper and lower case"));
            }
            let table = table(fields).map_err(|error| format!("{path}: {error}"))?;
            objects.insert(path, table);
        }
    }
    Ok(Some((
        widget_payload::write(&Node::Object(fields)),
        objects,
    )))
}

/// Adds objects to a configuration. `None` if it cannot have any.
pub(crate) fn join<'t>(
    configuration: &str,
    objects: impl IntoIterator<Item = (&'t str, &'t Table)>,
) -> Option<String> {
    let mut all: BTreeMap<&str, BTreeMap<&str, &Table>> = BTreeMap::new();
    for (path, table) in objects {
        let (collection, name) = path.split_once('/')?;
        all.entry(collection).or_default().insert(name, table);
    }
    let Node::Object(mut fields) = widget_payload::object(configuration)? else {
        return None;
    };
    if all.is_empty() {
        return Some(configuration.to_owned());
    }
    if fields.iter().any(|(name, _)| *name == FIELD) {
        return None;
    }
    let text = serde_json::to_string(&all).ok()?;
    fields.push((FIELD, Node::parse(&text).ok()?));
    Some(widget_payload::write(&Node::Object(fields)))
}

/// JSON has no value for an absent setting in TOML; such a field is left out.
fn table(fields: serde_json::Map<String, Json>) -> Result<Table, String> {
    let mut table = Table::new();
    for (name, value) in fields {
        if value.is_null() {
            continue;
        }
        if name == "schema_version" {
            return Err("the name schema_version is reserved".into());
        }
        let value = toml_value(value).map_err(|error| format!("{name}: {error}"))?;
        table.insert(name, value);
    }
    Ok(table)
}

fn toml_value(value: Json) -> Result<Value, String> {
    Ok(match value {
        Json::Null => return Err("an entry of a list has no value".into()),
        Json::Bool(value) => Value::Boolean(value),
        Json::String(value) => Value::String(value),
        Json::Number(value) => match (value.as_i64(), value.as_f64()) {
            (Some(value), _) => Value::Integer(value),
            (None, Some(number)) if !value.is_u64() => Value::Float(number),
            _ => return Err("the number is too large".into()),
        },
        Json::Array(entries) => Value::Array(
            entries
                .into_iter()
                .map(toml_value)
                .collect::<Result<_, _>>()?,
        ),
        Json::Object(fields) => Value::Table(table(fields)?),
    })
}

/// Reads the fields of an object file.
pub(crate) fn parse(table: &Table) -> Result<Table, String> {
    /// JSON has neither dates nor infinite numbers.
    fn plain(value: &Value) -> bool {
        match value {
            Value::Datetime(_) => false,
            Value::Float(number) => number.is_finite(),
            Value::Array(entries) => entries.iter().all(plain),
            Value::Table(table) => table.values().all(plain),
            _ => true,
        }
    }
    let mut table = table.clone();
    if table.remove("schema_version") != Some(Value::Integer(VERSION)) {
        return Err("unsupported schema version".into());
    }
    match table.iter().find(|(_, value)| !plain(value)) {
        Some((name, _)) => Err(format!(
            "{name}: a date or an infinite number is not supported"
        )),
        None => Ok(table),
    }
}

/// `id` and `name` say what a reader looks at and come first.
fn sorted(table: &Table) -> Vec<(&String, &Value)> {
    let mut fields: Vec<_> = table.iter().collect();
    fields.sort_by_key(|(name, _)| match name.as_str() {
        "id" => (0, name.as_str()),
        "name" => (1, name.as_str()),
        other => (2, other),
    });
    fields
}

/// Writes an object with one line for each entry of a list. Empty lines keep
/// changes of different fields apart for Git, which combines two changes only
/// with an unchanged line between them.
pub(crate) fn text(object: &Table) -> String {
    let mut document = DocumentMut::new();
    let root = document.as_table_mut();
    root.insert("schema_version", toml_edit::value(VERSION));
    fill(root, object);
    let mut spaced = false;
    for (mut key, item) in root.iter_mut() {
        let list = item.is_array();
        // Tables have an empty line already.
        if !item.is_table() && (list || spaced) {
            key.leaf_decor_mut().set_prefix("\n");
        }
        spaced = list || matches!(key.get(), "schema_version" | "name");
    }
    document.to_string()
}

fn fill(target: &mut toml_edit::Table, source: &Table) {
    let (tables, values): (Vec<_>, Vec<_>) = sorted(source)
        .into_iter()
        .partition(|(_, value)| value.is_table());
    for (name, value) in values {
        let mut value = inline(value);
        if let toml_edit::Value::Array(array) = &mut value {
            for entry in array.iter_mut() {
                entry.decor_mut().set_prefix("\n  ");
            }
            array.set_trailing_comma(!array.is_empty());
            array.set_trailing("\n");
        }
        target.insert(name, Item::Value(value));
    }
    for (name, value) in tables {
        if let Value::Table(source) = value {
            let mut table = toml_edit::Table::new();
            fill(&mut table, source);
            target.insert(name, Item::Table(table));
        }
    }
}

fn inline(value: &Value) -> toml_edit::Value {
    match value {
        Value::String(value) => value.as_str().into(),
        Value::Integer(value) => (*value).into(),
        Value::Float(value) => (*value).into(),
        Value::Boolean(value) => (*value).into(),
        Value::Datetime(value) => value.to_string().into(),
        Value::Array(entries) => entries.iter().map(inline).collect::<Array>().into(),
        Value::Table(table) => {
            let mut fields = InlineTable::new();
            for (name, value) in sorted(table) {
                fields.insert(name, inline(value));
            }
            fields.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILTERS: &str = r#"{
  "fixed": true,
  "objects": {"filters": {"engine-1": {
    "stop": [], "limit": 2.5, "gone": null, "name": "Engine \"A\"",
    "pass": [{"message": "M", "id": "0x100"}, {"id": "0x200", "on": true}],
    "view": {"colors": ["red"], "id": 3}
  }}}
}"#;

    #[test]
    fn objects_are_readable_files_and_come_back() {
        let (base, objects) = split(FILTERS).unwrap().unwrap();
        assert_eq!(base, "{\n  \"fixed\": true\n}\n");
        let table = &objects["filters/engine-1"];
        let file = text(table);
        assert_eq!(
            file,
            r#"schema_version = 1

name = 'Engine "A"'

limit = 2.5

pass = [
  { id = "0x100", message = "M" },
  { id = "0x200", on = true },
]

stop = [
]

[view]
id = 3
colors = [
  "red",
]
"#
        );
        assert_eq!(parse(&file.parse().unwrap()).as_ref(), Ok(table));
        let joined = join(&base, [("filters/engine-1", table)]).unwrap();
        assert_eq!(split(&joined).unwrap().unwrap(), (base, objects));
    }

    #[test]
    fn a_configuration_without_objects_is_not_touched() {
        for text in ["", "{}", "{\"a\":1}", "a = 1", "[1]"] {
            assert_eq!(split(text), Ok(None), "{text}");
        }
        assert_eq!(join("a = 1", []), None, "not a JSON configuration");
        let (_, objects) = split(FILTERS).unwrap().unwrap();
        let entry = || objects.iter().map(|(path, table)| (path.as_str(), table));
        assert_eq!(join("a = 1", entry()), None);
        assert!(join("", entry()).is_some());
    }

    #[test]
    fn what_no_file_can_hold_is_refused() {
        let object = |collection: &str, name: &str, value: &str| {
            split(&format!(
                r#"{{"objects": {{"{collection}": {{"{name}": {value}}}}}}}"#
            ))
        };
        assert!(object("filters", "Motor kopie (2)", "{}").is_ok());
        assert!(object("filters", "motör.v2", "{}").is_ok());
        for name in ["", "../a", "a/b", "nul", "NUL.x", "a:b", ".a", "a.", "a "] {
            assert!(object("filters", name, "{}").is_err(), "{name}");
            assert!(object(name, "a", "{}").is_err(), "{name}");
        }
        for value in [
            "1",
            r#"{"a": [null]}"#,
            r#"{"a": 18446744073709551615}"#,
            r#"{"schema_version": 1}"#,
        ] {
            assert!(object("filters", "a", value).is_err(), "{value}");
        }
        assert!(split(r#"{"objects": {"f": {"a": {}, "A": {}}}}"#).is_err());
        for file in ["", "schema_version = 2", "schema_version = 1\na = nan"] {
            assert!(parse(&file.parse().unwrap()).is_err(), "{file}");
        }
    }
}
