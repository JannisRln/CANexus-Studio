//! Texts for the values of a variable in the project metadata
//! (`canexus/metadata/*.toml`), such as `0 = "Off"`.
//!
//! They belong to the stored value and only change what is shown. The texts
//! of an array apply to its elements, like limits and conversions.

use std::collections::BTreeMap;

use toml::{Table, Value};

use crate::{
    discovery::Kind,
    objects::{Catalog, ObjectId},
    xcp_limits::{parse, with_entry, Unreadable},
};

/// Most texts of one variable.
pub const MAX_LABELS: usize = 256;
/// Longest text.
pub const MAX_LABEL_BYTES: usize = 128;

/// Text by stored value.
pub type Labels = BTreeMap<i64, String>;

/// Whether all texts can be stored and shown.
#[must_use]
pub fn valid(labels: &Labels) -> bool {
    labels.len() <= MAX_LABELS
        && labels.values().all(|text| {
            !text.trim().is_empty()
                && text.len() <= MAX_LABEL_BYTES
                && !text.chars().any(char::is_control)
        })
}

/// Texts of every variable of a project, by ECU and qualified path.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LabelTable(BTreeMap<String, BTreeMap<String, Result<Labels, Unreadable>>>);

impl LabelTable {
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
            let entries = table.get("metadata").and_then(Value::as_table);
            for (path, entry) in entries.into_iter().flatten() {
                if let Some(value) = entry.get("labels") {
                    result
                        .0
                        .entry(ecu.clone())
                        .or_default()
                        .insert(path.clone(), labels(value));
                }
            }
        }
        result
    }

    /// Path of the entry that applies to `path`: its own or that of the array
    /// it is in.
    #[must_use]
    pub fn place<'a>(&self, ecu: &str, path: &'a str) -> Option<&'a str> {
        let paths = self.0.get(ecu)?;
        let mut path = path;
        while !paths.contains_key(path) {
            path = path.strip_suffix(']')?.rsplit_once('[')?.0;
        }
        Some(path)
    }

    /// Texts that apply to `path`.
    #[must_use]
    pub fn of(&self, ecu: &str, path: &str) -> Option<Result<&Labels, Unreadable>> {
        let place = self.place(ecu, path)?;
        let labels = self.0.get(ecu)?.get(place)?;
        Some(labels.as_ref().map_err(|error| *error))
    }
}

fn labels(value: &Value) -> Result<Labels, Unreadable> {
    let labels = value
        .as_table()
        .ok_or(Unreadable)?
        .iter()
        .map(|(key, text)| Some((key.parse().ok()?, text.as_str()?.to_owned())))
        .collect::<Option<Labels>>()
        .ok_or(Unreadable)?;
    valid(&labels).then_some(labels).ok_or(Unreadable)
}

/// The metadata file and content that store `labels` for `path`; empty ones
/// remove them. `None` if nothing has to change.
pub fn with_labels(
    catalog: &Catalog,
    ecu: &str,
    path: &str,
    labels: &Labels,
) -> Result<Option<(ObjectId, Table)>, &'static str> {
    if !valid(labels) {
        return Err("Up to 256 texts of 1 to 128 bytes are possible");
    }
    with_entry(catalog, ecu, path, labels.is_empty(), |entry| {
        if labels.is_empty() {
            entry.remove("labels");
        } else {
            let texts = labels
                .iter()
                .map(|(value, text)| (value.to_string(), Value::String(text.clone())))
                .collect();
            entry.insert("labels".into(), Value::Table(texts));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::Fragment;

    fn catalog(text: &str) -> Catalog {
        Catalog::from_files([(
            ObjectId(Kind::Metadata, "motor".into()),
            Fragment {
                root: "canexus/metadata".into(),
                text: text.into(),
            },
        )])
    }

    const MOTOR: &str = "schema_version = 1\nid = \"motor\"\necu = \"motor\"\n\
        [metadata.\"state\"]\nmax = 3\n\
        [metadata.\"state\".labels]\n0 = \"Off\"\n1 = \"On\"\n-1 = \"Fault\"\n\
        [metadata.\"wrong\"]\nlabels = { a = \"Off\" }\n\
        [metadata.\"number\"]\nlabels = { 1 = 2 }\n";

    #[test]
    fn texts_apply_to_the_elements_of_their_array() {
        let table = LabelTable::read(&catalog(MOTOR));
        let found = table.of("motor", "state[2][1]").unwrap().unwrap();
        assert_eq!(found.keys().copied().collect::<Vec<_>>(), [-1, 0, 1]);
        assert_eq!(found[&1], "On");
        assert_eq!(table.place("motor", "state[2]"), Some("state"));
        for wrong in ["wrong", "number"] {
            assert_eq!(table.of("motor", wrong), Some(Err(Unreadable)));
        }
        assert_eq!(table.of("motor", "other"), None);
        assert_eq!(table.of("other", "state"), None);
    }

    #[test]
    fn texts_are_stored_beside_the_limits() {
        let files = catalog(MOTOR);
        let new = Labels::from([(7, "Limp home".to_owned())]);
        let (id, table) = with_labels(&files, "motor", "state", &new)
            .unwrap()
            .unwrap();
        let entry = &table["metadata"]["state"];
        assert_eq!(entry["max"].as_integer(), Some(3));
        let saved = catalog(&toml::to_string(&table).unwrap());
        assert_eq!(id.1, "motor");
        assert_eq!(
            LabelTable::read(&saved).of("motor", "state"),
            Some(Ok(&new))
        );
        let (_, table) = with_labels(&files, "motor", "state", &Labels::new())
            .unwrap()
            .unwrap();
        assert!(table["metadata"]["state"].get("labels").is_none());
        for wrong in ["", " ", "a\nb", &"x".repeat(MAX_LABEL_BYTES + 1)] {
            let labels = Labels::from([(0, wrong.to_owned())]);
            assert!(with_labels(&files, "motor", "state", &labels).is_err());
        }
    }
}
