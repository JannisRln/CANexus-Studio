//! Typed, non-recursive discovery relative to the project manifest.
use crate::{workspace::portable_stem, LoadError};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Kind {
    Pages,
    Ecus,
    Symbols,
    Metadata,
    Calibration,
    Measurements,
    Triggers,
    Computed,
    Diagnostics,
    TracePresets,
    Macros,
}

impl Kind {
    pub const ALL: [Self; 11] = [
        Self::Pages,
        Self::Ecus,
        Self::Symbols,
        Self::Metadata,
        Self::Calibration,
        Self::Measurements,
        Self::Triggers,
        Self::Computed,
        Self::Diagnostics,
        Self::TracePresets,
        Self::Macros,
    ];
    pub fn key(self) -> &'static str {
        match self {
            Self::Pages => "pages",
            Self::Ecus => "ecus",
            Self::Symbols => "symbols",
            Self::Metadata => "metadata",
            Self::Calibration => "calibration",
            Self::Measurements => "measurements",
            Self::Triggers => "triggers",
            Self::Computed => "computed",
            Self::Diagnostics => "diagnostics",
            Self::TracePresets => "trace-presets",
            Self::Macros => "macros",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Discovery(BTreeMap<Kind, Vec<String>>);

impl Discovery {
    pub fn roots(&self, kind: Kind) -> Vec<String> {
        self.0
            .get(&kind)
            .cloned()
            .unwrap_or_else(|| vec![format!("canexus/{}", kind.key())])
    }
    pub(crate) fn parse(root: &toml::Table) -> Result<Self, LoadError> {
        let mut result = Self::default();
        let Some(value) = root.get("discovery") else {
            return Ok(result);
        };
        let invalid = || LoadError::Schema {
            key_path: "discovery".into(),
            message:
                "expected unique portable project-relative directory lists for known object types"
                    .into(),
        };
        for (key, value) in value.as_table().ok_or_else(invalid)? {
            let kind = Kind::ALL
                .into_iter()
                .find(|k| k.key() == key)
                .ok_or_else(invalid)?;
            let paths = value
                .as_array()
                .filter(|v| (1..=16).contains(&v.len()))
                .ok_or_else(invalid)?;
            for path in paths {
                let path = path
                    .as_str()
                    .filter(|s| s.len() <= 240)
                    .ok_or_else(invalid)?;
                for part in path.split('/') {
                    if part.is_empty()
                        || part.eq_ignore_ascii_case(".git")
                        || part.len() > 64
                        || part.ends_with(['.', ' '])
                        || !part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_- .".contains(&b))
                    {
                        return Err(invalid());
                    }
                    let stem = part
                        .split('.')
                        .next()
                        .unwrap_or_default()
                        .trim_end()
                        .to_ascii_lowercase();
                    if !portable_stem(&stem) {
                        return Err(invalid());
                    }
                }
                result.0.entry(kind).or_default().push(path.into());
            }
        }
        let mut seen = BTreeSet::new();
        for path in Kind::ALL.into_iter().flat_map(|k| result.roots(k)) {
            if !seen.insert(path.to_ascii_lowercase()) {
                return Err(invalid());
            }
        }
        Ok(result)
    }
    pub(crate) fn write(&self, out: &mut String) {
        if !self.0.is_empty() {
            out.push_str("\n[discovery]\n");
            for (kind, paths) in &self.0 {
                out.push_str(&format!(
                    "{} = [\"{}\"]\n",
                    kind.key(),
                    paths.join("\", \"")
                ));
            }
        }
    }

    pub(crate) fn personal(prefix: &str) -> Self {
        Self(
            Kind::ALL
                .into_iter()
                .map(|kind| (kind, vec![format!("{prefix}/{}", kind.key())]))
                .collect(),
        )
    }
}
