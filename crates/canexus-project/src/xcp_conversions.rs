//! Physical value of parameters in the project metadata
//! (`canexus/metadata/*.toml`, REQ-CAL-011).
//!
//! `physical = stored * factor + offset`, in `unit`. With `reciprocal = true`
//! it is `factor / stored + offset`, for example a speed of a stored period. An ECU has the stored
//! value, and limits and parameter sets hold it too. A conversion therefore
//! only changes what is shown and typed, never what a stored value means.
//! Like limits, the conversion of an array applies to its elements.

use std::collections::BTreeMap;

use toml::{Table, Value};

use crate::{
    discovery::Kind,
    objects::{Catalog, ObjectId},
    xcp_limits::{parse, with_entry, Unreadable},
};

/// Longest unit that is used.
pub const MAX_UNIT_BYTES: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub struct Conversion {
    /// The stored value divides the factor.
    pub reciprocal: bool,
    pub factor: f64,
    pub offset: f64,
    /// Empty if there is none.
    pub unit: String,
}

impl Default for Conversion {
    fn default() -> Self {
        Self {
            reciprocal: false,
            factor: 1.0,
            offset: 0.0,
            unit: String::new(),
        }
    }
}

impl Conversion {
    /// Finite numbers, a factor other than 0 and a printable unit.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.factor.is_finite()
            && self.factor != 0.0
            && self.offset.is_finite()
            && self.unit.len() <= MAX_UNIT_BYTES
            && !self.unit.chars().any(char::is_control)
    }

    /// Whether the physical value is the stored one.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        !self.reciprocal && self.factor == 1.0 && self.offset == 0.0
    }

    /// Not finite for a stored 0 of a reciprocal.
    #[must_use]
    pub fn to_physical(&self, stored: f64) -> f64 {
        if self.reciprocal {
            self.factor / stored + self.offset
        } else {
            stored * self.factor + self.offset
        }
    }

    #[must_use]
    pub fn to_stored(&self, physical: f64) -> f64 {
        if self.reciprocal {
            self.factor / (physical - self.offset)
        } else {
            (physical - self.offset) / self.factor
        }
    }

    /// Whether a higher stored value is a lower physical one. For a
    /// reciprocal this is so on each side of 0.
    #[must_use]
    pub fn falls(&self) -> bool {
        (self.factor < 0.0) != self.reciprocal
    }
}

/// Conversions of every parameter of a project, by ECU and qualified path.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConversionTable(BTreeMap<String, BTreeMap<String, Result<Conversion, Unreadable>>>);

impl ConversionTable {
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
                if let Some(conversion) = conversion(entry) {
                    result
                        .0
                        .entry(ecu.clone())
                        .or_default()
                        .insert(path.clone(), conversion);
                }
            }
        }
        result
    }

    /// Whether an element or member inside `path` has a conversion of its own.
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

    /// Path of the entry that applies to `path`. Without one it is the whole
    /// array, whose elements normally share a conversion.
    #[must_use]
    pub fn place<'a>(&self, ecu: &str, path: &'a str) -> &'a str {
        let paths = self.0.get(ecu);
        let mut place = path;
        while !paths.is_some_and(|paths| paths.contains_key(place)) {
            match place
                .strip_suffix(']')
                .and_then(|open| open.rsplit_once('['))
            {
                Some((array, _)) => place = array,
                None => break,
            }
        }
        place
    }

    /// Conversion that applies to `path`: its own or that of the array it is
    /// in.
    #[must_use]
    pub fn of(&self, ecu: &str, path: &str) -> Option<Result<&Conversion, Unreadable>> {
        let paths = self.0.get(ecu)?;
        let mut path = path;
        loop {
            if let Some(conversion) = paths.get(path) {
                return Some(conversion.as_ref().map_err(|error| *error));
            }
            path = path.strip_suffix(']')?.rsplit_once('[')?.0;
        }
    }
}

/// `None` if the entry has no field of a conversion.
fn conversion(entry: &Value) -> Option<Result<Conversion, Unreadable>> {
    let number = |key: &str, default: f64| match entry.get(key) {
        None => Ok(default),
        #[allow(clippy::cast_precision_loss)]
        Some(Value::Integer(value)) => Ok(*value as f64),
        Some(Value::Float(value)) => Ok(*value),
        Some(_) => Err(Unreadable),
    };
    if ["reciprocal", "factor", "offset", "unit"]
        .iter()
        .all(|key| entry.get(key).is_none())
    {
        return None;
    }
    let read = || {
        let conversion = Conversion {
            reciprocal: match entry.get("reciprocal") {
                None => false,
                Some(reciprocal) => reciprocal.as_bool().ok_or(Unreadable)?,
            },
            factor: number("factor", 1.0)?,
            offset: number("offset", 0.0)?,
            unit: match entry.get("unit") {
                None => String::new(),
                Some(unit) => unit.as_str().ok_or(Unreadable)?.to_owned(),
            },
        };
        conversion.valid().then_some(conversion).ok_or(Unreadable)
    };
    Some(read())
}

/// The metadata file and content that store `conversion` for `path`; the
/// default one removes it. `None` if nothing has to change.
pub fn with_conversion(
    catalog: &Catalog,
    ecu: &str,
    path: &str,
    conversion: &Conversion,
) -> Result<Option<(ObjectId, Table)>, &'static str> {
    if !conversion.valid() {
        return Err("The factor must be a number other than 0 and the offset a number");
    }
    let removes = *conversion == Conversion::default();
    with_entry(catalog, ecu, path, removes, |entry| {
        if conversion.reciprocal {
            entry.insert("reciprocal".into(), Value::Boolean(true));
        } else {
            entry.remove("reciprocal");
        }
        for (key, value, default) in [
            ("factor", conversion.factor, 1.0),
            ("offset", conversion.offset, 0.0),
        ] {
            if value == default {
                entry.remove(key);
            } else {
                entry.insert(key.into(), Value::Float(value));
            }
        }
        if conversion.unit.is_empty() {
            entry.remove("unit");
        } else {
            entry.insert("unit".into(), Value::String(conversion.unit.clone()));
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
        [metadata.\"map\"]\nfactor = 0.5\noffset = -40\nunit = \"°C\"\nmax = 9\n\
        [metadata.\"map[2]\"]\nmax = 5\n\
        [metadata.\"map[3]\"]\nunit = \"K\"\n\
        [metadata.\"zero\"]\nfactor = 0\n\
        [metadata.\"text\"]\noffset = \"low\"\n\
        [metadata.\"limit\"]\nmin = 1\n";

    #[test]
    fn a_conversion_applies_to_the_elements_of_its_array() {
        let table = ConversionTable::read(&catalog(MOTOR));
        let of = |path| table.of("motor", path);
        let whole = Conversion {
            factor: 0.5,
            offset: -40.0,
            unit: "°C".into(),
            ..Conversion::default()
        };
        assert_eq!(of("map"), Some(Ok(&whole)));
        // Limits of an element do not hide the conversion of the array.
        assert_eq!(of("map[2]"), Some(Ok(&whole)));
        assert_eq!(whole.to_physical(100.0), 10.0);
        let own = of("map[3][1]").unwrap().unwrap();
        assert!(own.is_identity() && own.unit == "K");
        // The limits of an element are no conversion.
        assert!(table.inside("motor", "map") && !table.inside("motor", "map[2]"));
        assert!(!table.inside("motor", "zero"));
        assert_eq!(of("zero"), Some(Err(Unreadable)));
        assert_eq!(of("text"), Some(Err(Unreadable)));
        assert_eq!(of("limit"), None);
        assert_eq!(table.of("other", "map"), None);
        for (path, place) in [
            ("map[2]", "map"),
            ("map[3][1]", "map[3]"),
            ("new[3][1]", "new"),
            ("list[1].code", "list[1].code"),
        ] {
            assert_eq!(table.place("motor", path), place);
        }
    }

    #[test]
    fn a_conversion_is_stored_beside_the_limits() {
        let files = catalog(MOTOR);
        let set = |path: &str, new: &Conversion| with_conversion(&files, "motor", path, new);
        let volt = Conversion {
            factor: 0.1,
            offset: 0.0,
            unit: "V".into(),
            ..Conversion::default()
        };
        let (_, table) = set("limit", &volt).unwrap().unwrap();
        let entry = table["metadata"]["limit"].as_table().unwrap();
        assert_eq!(entry["factor"].as_float(), Some(0.1));
        assert_eq!(entry["unit"].as_str(), Some("V"));
        assert_eq!(entry["min"].as_integer(), Some(1));
        assert!(!entry.contains_key("offset"));
        let (_, table) = set("map", &Conversion::default()).unwrap().unwrap();
        let entry = table["metadata"]["map"].as_table().unwrap();
        assert_eq!(entry.keys().collect::<Vec<_>>(), ["max"]);
        assert!(set("unknown", &Conversion::default()).unwrap().is_none());
        // A speed of 60,000,000 / period in µs.
        let speed = Conversion {
            reciprocal: true,
            factor: 6e7,
            ..volt
        };
        assert_eq!(speed.to_physical(20_000.0), 3000.0);
        assert_eq!(speed.to_stored(3000.0), 20_000.0);
        assert!(speed.falls() && !speed.is_identity());
        let (_, table) = set("map", &speed).unwrap().unwrap();
        let entry = &table["metadata"]["map"];
        assert_eq!(conversion(entry), Some(Ok(speed)));
        let wrong: Value = toml::from_str("reciprocal = 1").unwrap();
        assert_eq!(conversion(&wrong), Some(Err(Unreadable)));
        for wrong in [0.0, f64::NAN, f64::INFINITY] {
            let factor = Conversion {
                factor: wrong,
                ..Conversion::default()
            };
            assert!(set("limit", &factor).is_err());
        }
    }
}
