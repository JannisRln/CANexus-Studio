//! Physical value of parameters in the project metadata
//! (`canexus/metadata/*.toml`, REQ-CAL-011).
//!
//! `physical = stored * factor + offset`, in `unit`. With `reciprocal = true`
//! it is `factor / stored + offset`, for example a speed of a stored period.
//! With `table = [[stored, physical], ...]` it lies on the lines between the
//! points, for example the temperature of a sensor; outside the table is no
//! physical value. With `interpolate = false` there is none between the points
//! either. An ECU has the stored value, and limits and parameter sets hold it
//! too. A conversion therefore only changes what is shown and typed, never what
//! a stored value means.
//! Like limits, the conversion of an array applies to its elements.

use std::collections::BTreeMap;

use canexus_core::xcp::metadata::Points;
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
    /// Replaces factor and offset, which have their defaults then.
    pub table: Option<Points>,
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
            table: None,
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
            && (self.table.is_none()
                || !self.reciprocal && self.factor == 1.0 && self.offset == 0.0)
    }

    /// Whether the physical value is the stored one.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.is_linear() && self.factor == 1.0 && self.offset == 0.0
    }

    /// Whether equal stored steps are equal physical ones. Every stored value
    /// has a physical one then, and the other way round.
    #[must_use]
    pub fn is_linear(&self) -> bool {
        !self.reciprocal && self.table.is_none()
    }

    /// Not finite for a stored 0 of a reciprocal and outside a table.
    #[must_use]
    pub fn to_physical(&self, stored: f64) -> f64 {
        if let Some(table) = &self.table {
            table.physical(stored)
        } else if self.reciprocal {
            self.factor / stored + self.offset
        } else {
            stored * self.factor + self.offset
        }
    }

    /// Not finite if no single stored value has this physical one.
    #[must_use]
    pub fn to_stored(&self, physical: f64) -> f64 {
        if let Some(table) = &self.table {
            table.stored(physical)
        } else if self.reciprocal {
            self.factor / (physical - self.offset)
        } else {
            (physical - self.offset) / self.factor
        }
    }

    /// Whether a higher stored value is a lower physical one. For a
    /// reciprocal this is so on each side of 0.
    #[must_use]
    pub fn falls(&self) -> bool {
        match &self.table {
            Some(table) => table.falls(),
            None => (self.factor < 0.0) != self.reciprocal,
        }
    }

    /// Physical value of one stored step near `stored`.
    #[must_use]
    pub fn step(&self, stored: f64) -> f64 {
        match &self.table {
            Some(table) => table.step(stored),
            None if self.reciprocal => self.factor.abs() / (stored * stored),
            None => self.factor.abs(),
        }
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
    let real = |value: &Value| match value {
        #[allow(clippy::cast_precision_loss)]
        Value::Integer(value) => Ok(*value as f64),
        Value::Float(value) => Ok(*value),
        _ => Err(Unreadable),
    };
    let number = |key: &str, default: f64| entry.get(key).map_or(Ok(default), real);
    let point = |point: &Value| match point.as_array().map(Vec::as_slice) {
        Some([stored, physical]) => Ok([real(stored)?, real(physical)?]),
        _ => Err(Unreadable),
    };
    if [
        "table",
        "interpolate",
        "reciprocal",
        "factor",
        "offset",
        "unit",
    ]
    .iter()
    .all(|key| entry.get(key).is_none())
    {
        return None;
    }
    let flag = |key: &str| {
        let flag = entry
            .get(key)
            .map(|value| value.as_bool().ok_or(Unreadable));
        flag.transpose()
    };
    let read = || {
        let interpolate = flag("interpolate")?;
        if interpolate.is_some() && entry.get("table").is_none() {
            return Err(Unreadable);
        }
        let conversion = Conversion {
            table: match entry.get("table") {
                None => None,
                Some(table) => {
                    let points = table.as_array().ok_or(Unreadable)?.iter().map(point);
                    let points: Vec<_> = points.collect::<Result<_, _>>()?;
                    let points = Points::try_from(points).map_err(|_| Unreadable)?;
                    Some(points.single(interpolate == Some(false)))
                }
            },
            reciprocal: flag("reciprocal")?.unwrap_or(false),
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
        if let Some(table) = &conversion.table {
            let points = table.as_slice().iter();
            let points = points.map(|point| point.map(Value::Float).to_vec().into());
            entry.insert("table".into(), Value::Array(points.collect()));
        } else {
            entry.remove("table");
        }
        if conversion.table.as_ref().is_some_and(Points::is_single) {
            entry.insert("interpolate".into(), Value::Boolean(false));
        } else {
            entry.remove("interpolate");
        }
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
        // A sensor.
        let sensor = Conversion {
            table: Some(vec![[0.0, 150.0], [1023.0, -40.0]].try_into().unwrap()),
            unit: "°C".into(),
            ..Conversion::default()
        };
        assert!(sensor.falls() && !sensor.is_identity() && !sensor.is_linear());
        assert!(sensor.to_physical(1024.0).is_nan() && sensor.to_stored(151.0).is_nan());
        let (_, table) = set("map", &sensor).unwrap().unwrap();
        let entry = &table["metadata"]["map"];
        assert!(entry.get("factor").is_none() && entry.get("offset").is_none());
        assert!(entry
            .to_string()
            .contains("[[0.0, 150.0], [1023.0, -40.0]]"));
        assert_eq!(conversion(entry), Some(Ok(sensor.clone())));
        assert!(entry.get("interpolate").is_none());
        let single = Conversion {
            table: sensor.table.clone().map(|table| table.single(true)),
            ..sensor.clone()
        };
        let (_, table) = set("map", &single).unwrap().unwrap();
        let entry = &table["metadata"]["map"];
        assert_eq!(entry["interpolate"].as_bool(), Some(false));
        assert_eq!(conversion(entry), Some(Ok(single)));
        let both = Conversion {
            factor: 2.0,
            ..sensor
        };
        assert!(set("map", &both).is_err());
        for wrong in [
            "reciprocal = 1",
            "table = 1",
            "interpolate = false",
            "table = [[0, 1], [1, 2]]\ninterpolate = 0",
            "table = [[0, 1]]",
            "table = [[0, 1], [1, 2, 3]]",
            "table = [[0, 1], [1, \"2\"]]",
            "table = [[0, 1], [1, 2]]\nfactor = 2",
        ] {
            let wrong: Value = toml::from_str(wrong).unwrap();
            assert_eq!(conversion(&wrong), Some(Err(Unreadable)), "{wrong}");
        }
        let whole: Value = toml::from_str("table = [[0, 1], [1, 2.5]]").unwrap();
        let lines = conversion(&whole).unwrap().unwrap();
        assert!(!lines.table.unwrap().is_single());
        for wrong in [0.0, f64::NAN, f64::INFINITY] {
            let factor = Conversion {
                factor: wrong,
                ..Conversion::default()
            };
            assert!(set("limit", &factor).is_err());
        }
    }
}
