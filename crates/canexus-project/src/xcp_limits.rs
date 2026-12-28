//! Allowed range of calibration parameters in the project metadata
//! (`canexus/metadata/*.toml`, REQ-CAL-011).
//!
//! A parameter is named by its qualified path, like the measurement rates of
//! an ECU. The limits of an array apply to each of its elements, unless an
//! element has limits of its own. Other fields of an entry (unit,
//! description, ...) belong to other parts of the metadata and are kept.

use std::collections::BTreeMap;

use toml::{Table, Value};

use crate::{
    discovery::Kind,
    objects::{Catalog, ObjectId},
};

/// Inclusive physical limits; at least one side is set in a stored entry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limits {
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl Limits {
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.min.is_none() && self.max.is_none()
    }

    /// Finite numbers in order.
    #[must_use]
    pub fn valid(self) -> bool {
        let finite = |value: Option<f64>| value.is_none_or(f64::is_finite);
        finite(self.min)
            && finite(self.max)
            && !matches!((self.min, self.max), (Some(min), Some(max)) if min > max)
    }
}

/// Limits that are stored, but are no numbers or not in order. Such an entry
/// must block writing: ignoring it would drop a protection the user set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Unreadable;

/// Limits of every parameter of a project, by ECU and qualified path.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LimitTable(BTreeMap<String, BTreeMap<String, Result<Limits, Unreadable>>>);

impl LimitTable {
    #[must_use]
    pub fn read(catalog: &Catalog) -> Self {
        let mut result = Self::default();
        for (id, file) in catalog.files() {
            if id.0 != Kind::Metadata {
                continue;
            }
            let Some((ecu, table)) = parse(&file.text) else {
                continue;
            };
            let Some(entries) = table.get("metadata").and_then(Value::as_table) else {
                continue;
            };
            for (path, entry) in entries {
                let limits = limits(entry);
                if limits != Ok(Limits::default()) {
                    result
                        .0
                        .entry(ecu.clone())
                        .or_default()
                        .insert(path.clone(), limits);
                }
            }
        }
        result
    }

    /// Whether an element or member inside `path` has limits of its own.
    #[must_use]
    pub fn inside(&self, ecu: &str, path: &str) -> bool {
        let prefix = format!("{path}[");
        self.0.get(ecu).is_some_and(|paths| {
            paths
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(key, _)| key.starts_with(&prefix))
        })
    }

    /// Limits that apply to `path`: its own or those of the array it is in.
    #[must_use]
    pub fn of(&self, ecu: &str, path: &str) -> Option<Result<Limits, Unreadable>> {
        let paths = self.0.get(ecu)?;
        let mut path = path;
        loop {
            if let Some(limits) = paths.get(path) {
                return Some(*limits);
            }
            path = path.strip_suffix(']')?.rsplit_once('[')?.0;
        }
    }
}

pub(crate) fn parse(text: &str) -> Option<(String, Table)> {
    let table: Table = text.trim_start_matches('\u{feff}').parse().ok()?;
    Some((table.get("ecu")?.as_str()?.to_owned(), table))
}

fn limits(entry: &Value) -> Result<Limits, Unreadable> {
    let side = |key: &str| match entry.get(key) {
        None => Ok(None),
        #[allow(clippy::cast_precision_loss)]
        Some(Value::Integer(value)) => Ok(Some(*value as f64)),
        Some(Value::Float(value)) => Ok(Some(*value)),
        Some(_) => Err(Unreadable),
    };
    let limits = Limits {
        min: side("min")?,
        max: side("max")?,
    };
    limits.valid().then_some(limits).ok_or(Unreadable)
}

/// The metadata file and content that store `limits` for `path`; empty limits
/// remove them. `None` if nothing has to change. The entry stays in the file
/// that already owns it.
pub fn with_limits(
    catalog: &Catalog,
    ecu: &str,
    path: &str,
    limits: Limits,
) -> Result<Option<(ObjectId, Table)>, &'static str> {
    if !limits.valid() {
        return Err("The minimum must not be greater than the maximum");
    }
    with_entry(catalog, ecu, path, limits.is_empty(), |entry| {
        for (key, value) in [("min", limits.min), ("max", limits.max)] {
            match value {
                Some(value) => entry.insert(key.into(), Value::Float(value)),
                None => entry.remove(key),
            };
        }
    })
}

/// The metadata file of `ecu` that owns `path`, or the one for new entries,
/// with the entry of `path` changed by `change`. `removes`: `change` only
/// takes fields away, so no file is made for it.
pub(crate) fn with_entry(
    catalog: &Catalog,
    ecu: &str,
    path: &str,
    removes: bool,
    change: impl FnOnce(&mut Table),
) -> Result<Option<(ObjectId, Table)>, &'static str> {
    let mut files = catalog
        .files()
        .iter()
        .filter(|(id, _)| id.0 == Kind::Metadata)
        .filter_map(|(id, file)| {
            let (owner, table) = parse(&file.text)?;
            (owner == ecu).then_some((id, table))
        });
    let owns = |table: &Table| {
        table
            .get("metadata")
            .and_then(|entries| entries.get(path))
            .is_some()
    };
    let first = files.next();
    let owner = match first {
        Some((id, table)) if !owns(&table) => {
            files.find(|(_, table)| owns(table)).or(Some((id, table)))
        }
        first => first,
    };
    let (id, mut table) = match owner {
        Some((id, table)) => (id.clone(), table),
        None if removes => return Ok(None),
        None => {
            // The file name is free unless another ECU's metadata uses it.
            let name = [ecu.to_owned(), format!("{ecu}-limits")]
                .into_iter()
                .find(|name| {
                    !catalog
                        .files()
                        .contains_key(&ObjectId(Kind::Metadata, name.clone()))
                })
                .ok_or("The metadata files of this project belong to other ECUs")?;
            let mut table = Table::new();
            table.insert("schema_version".into(), Value::Integer(1));
            table.insert("id".into(), Value::String(name.clone()));
            table.insert("ecu".into(), Value::String(ecu.to_owned()));
            table.insert("metadata".into(), Value::Table(Table::new()));
            (ObjectId(Kind::Metadata, name), table)
        }
    };
    let before = table.clone();
    let entries = table
        .get_mut("metadata")
        .and_then(Value::as_table_mut)
        .ok_or("The metadata of this ECU is unreadable")?;
    let entry = entries
        .entry(path)
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or("The metadata of this parameter is unreadable")?;
    change(entry);
    if entry.is_empty() {
        entries.remove(path);
    }
    Ok((table != before).then_some((id, table)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::Fragment;

    fn catalog(files: &[(&str, &str)]) -> Catalog {
        Catalog::from_files(files.iter().map(|(name, text)| {
            (
                ObjectId(Kind::Metadata, (*name).into()),
                Fragment {
                    root: "canexus/metadata".into(),
                    text: (*text).into(),
                },
            )
        }))
    }

    const MOTOR: &str = "schema_version = 1\nid = \"motor\"\necu = \"motor\"\n\
        [metadata.\"map\"]\nmin = 0\nmax = 10.5\nunit = \"bar\"\n\
        [metadata.\"map[2]\"]\nmax = 5\n\
        [metadata.\"bad\"]\nmin = 3\nmax = 1\n\
        [metadata.\"text\"]\nmin = \"low\"\n\
        [metadata.\"speed\"]\nunit = \"rpm\"\n";

    const fn range(min: Option<f64>, max: Option<f64>) -> Limits {
        Limits { min, max }
    }

    #[test]
    fn an_array_gives_its_limits_to_elements_without_their_own() {
        let table = LimitTable::read(&catalog(&[("motor", MOTOR)]));
        let whole = Some(Ok(range(Some(0.0), Some(10.5))));
        assert_eq!(table.of("motor", "map"), whole);
        assert_eq!(table.of("motor", "map[1][3]"), whole);
        assert_eq!(
            table.of("motor", "map[2][3]"),
            Some(Ok(range(None, Some(5.0))))
        );
        assert_eq!(table.of("motor", "map2"), None);
        assert!(table.inside("motor", "map") && !table.inside("motor", "speed"));
        assert_eq!(table.of("motor", "map.x"), None);
        assert_eq!(table.of("other", "map"), None);
        assert_eq!(table.of("motor", "speed"), None);
        for unreadable in ["bad", "text"] {
            assert_eq!(table.of("motor", unreadable), Some(Err(Unreadable)));
        }
    }

    #[test]
    fn limits_are_stored_beside_the_other_fields_of_their_entry() {
        let files = catalog(&[("motor", MOTOR)]);
        let set = |path: &str, limits| with_limits(&files, "motor", path, limits).unwrap();
        let entry = |table: &Table, path: &str| {
            table["metadata"].get(path).map(|entry| {
                (
                    entry.get("min").and_then(Value::as_float),
                    entry.get("unit").and_then(Value::as_str).map(str::to_owned),
                )
            })
        };
        let (id, table) = set("speed", range(Some(100.0), None)).unwrap();
        assert_eq!(id.1, "motor");
        assert_eq!(
            entry(&table, "speed"),
            Some((Some(100.0), Some("rpm".into())))
        );
        // Removing the limits keeps the unit; an empty entry disappears.
        let (_, table) = set("map", Limits::default()).unwrap();
        assert_eq!(entry(&table, "map"), Some((None, Some("bar".into()))));
        let (_, table) = set("map[2]", Limits::default()).unwrap();
        assert_eq!(entry(&table, "map[2]"), None);
        assert!(set("unknown", Limits::default()).is_none(), "no change");
        assert!(with_limits(&files, "motor", "x", range(Some(2.0), Some(1.0))).is_err());
        assert!(with_limits(&files, "motor", "x", range(Some(f64::NAN), None)).is_err());
    }

    #[test]
    fn a_new_file_never_takes_the_name_of_another_ecus_metadata() {
        let limits = range(None, Some(1.0));
        let (id, table) = with_limits(&Catalog::default(), "ecu", "x", limits)
            .unwrap()
            .unwrap();
        assert_eq!(id, ObjectId(Kind::Metadata, "ecu".into()));
        assert_eq!(table["ecu"].as_str(), Some("ecu"));
        let files = catalog(&[("ecu", MOTOR)]);
        let (id, _) = with_limits(&files, "ecu", "x", limits).unwrap().unwrap();
        assert_eq!(id.1, "ecu-limits");
        assert!(with_limits(&files, "ecu", "x", Limits::default())
            .unwrap()
            .is_none());
    }
}
