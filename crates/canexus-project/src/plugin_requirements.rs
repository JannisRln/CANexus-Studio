//! Portable plugin dependencies and non-executing resolution.
//!
//! The project declares versions only. Installation roots and approvals are
//! supplied independently by the application owner. Loading a project never
//! discovers packages, reads executable images or grants capabilities.

use std::{collections::BTreeMap, fmt::Write as _};

use canexus_core::{
    plugin_host::{Requirement, Version},
    plugin_package::{
        self,
        trust::{ArtifactImage, Pin, Store, TrustError},
        Catalog, Target,
    },
};
use toml::Value;

use crate::{Diagnostic, DiagnosticCode, LoadError, Severity};

/// Maximum portable dependencies, matching the default plugin-host capacity.
pub const MAX_PROJECT_PLUGINS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginRequirementError {
    InvalidId,
    InvalidRange,
    Duplicate,
    Limit,
}

/// One validated version range. Both bounds compare three numeric
/// components lexicographically; the maximum, when present, is exclusive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginRequirement {
    id: String,
    minimum: Version,
    maximum_exclusive: Option<Version>,
}

impl PluginRequirement {
    pub fn new(
        id: &str,
        minimum: Version,
        maximum_exclusive: Option<Version>,
    ) -> Result<Self, PluginRequirementError> {
        if !plugin_package::valid_id(id) {
            return Err(PluginRequirementError::InvalidId);
        }
        if maximum_exclusive.is_some_and(|maximum| maximum <= minimum) {
            return Err(PluginRequirementError::InvalidRange);
        }
        Ok(Self {
            id: id.to_owned(),
            minimum,
            maximum_exclusive,
        })
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn requirement(&self) -> Requirement<'_> {
        Requirement {
            id: &self.id,
            minimum: self.minimum,
            maximum_exclusive: self.maximum_exclusive,
        }
    }
}

/// A bounded, sorted collection. Mutation cannot introduce invalid IDs,
/// invalid ranges, or duplicate entries. No local policy is persisted.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PluginRequirements {
    entries: BTreeMap<String, PluginRequirement>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginState {
    /// Metadata is incompatible, missing, duplicated or invalid.
    Unavailable(TrustError),
    /// Matching catalog metadata, not proof of executable integrity or ABI.
    Available {
        pin: Pin,
        /// Whether this exact metadata pin appears in the supplied local store.
        approved: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginResolution<'a> {
    pub requirement: &'a PluginRequirement,
    pub state: PluginState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreparePluginError {
    NotDeclared,
    Trust(TrustError),
}

impl PluginRequirements {
    pub fn insert(&mut self, requirement: PluginRequirement) -> Result<(), PluginRequirementError> {
        if self.entries.contains_key(requirement.id()) {
            return Err(PluginRequirementError::Duplicate);
        }
        if self.entries.len() >= MAX_PROJECT_PLUGINS {
            return Err(PluginRequirementError::Limit);
        }
        self.entries.insert(requirement.id.clone(), requirement);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Option<PluginRequirement> {
        self.entries.remove(id)
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&PluginRequirement> {
        self.entries.get(id)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &PluginRequirement> {
        self.entries.values()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resolve each declaration independently against an owner-supplied
    /// catalog snapshot. This does not read or execute artifact contents.
    #[must_use]
    pub fn resolve(
        &self,
        catalog: &Catalog,
        target: Target,
        trust: &Store,
    ) -> Vec<PluginResolution<'_>> {
        self.iter()
            .map(|requirement| {
                let state = match catalog
                    .resolve(requirement.requirement(), target)
                    .map_err(TrustError::Resolve)
                    .and_then(|package| Pin::candidate(package, target))
                {
                    Ok(pin) => PluginState::Available {
                        approved: trust.is_approved(&pin),
                        pin,
                    },
                    Err(error) => PluginState::Unavailable(error),
                };
                PluginResolution { requirement, state }
            })
            .collect()
    }

    /// Explicitly prepare one declared dependency. Re-resolve the exact
    /// version and revalidate the pin, manifest and artifact bytes using the
    /// supplied local store. No library is loaded; no runtime grant is made.
    /// The caller owns aggregate image-memory limits and activation policy.
    pub fn prepare(
        &self,
        id: &str,
        catalog: &Catalog,
        target: Target,
        trust: &Store,
    ) -> Result<ArtifactImage, PreparePluginError> {
        let requirement = self
            .get(id)
            .ok_or(PreparePluginError::NotDeclared)?
            .requirement();
        let package = catalog
            .resolve(requirement, target)
            .map_err(|error| PreparePluginError::Trust(TrustError::Resolve(error)))?;
        trust
            .prepare(package, requirement, target)
            .map_err(PreparePluginError::Trust)
    }

    pub(crate) fn write_toml(&self, out: &mut String) {
        for entry in self.iter() {
            // Validated ASCII ID cannot contain a quote or backslash.
            let _ = writeln!(
                out,
                "\n[plugins.\"{}\"]\nminimum = [{}, {}, {}]",
                entry.id, entry.minimum[0], entry.minimum[1], entry.minimum[2]
            );
            if let Some([major, minor, patch]) = entry.maximum_exclusive {
                let _ = writeln!(out, "maximum_exclusive = [{major}, {minor}, {patch}]");
            }
        }
    }
}

fn version(value: Option<&Value>) -> Option<Version> {
    let Value::Array(values) = value? else {
        return None;
    };
    let [Value::Integer(major), Value::Integer(minor), Value::Integer(patch)] = values.as_slice()
    else {
        return None;
    };
    Some([
        u16::try_from(*major).ok()?,
        u16::try_from(*minor).ok()?,
        u16::try_from(*patch).ok()?,
    ])
}

pub(crate) fn parse(
    value: Option<&Value>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<PluginRequirements, LoadError> {
    let mut requirements = PluginRequirements::default();
    let Some(value) = value else {
        return Ok(requirements);
    };
    let Value::Table(table) = value else {
        return Err(LoadError::Schema {
            key_path: "plugins".to_owned(),
            message: "must be a table of plugin requirements".to_owned(),
        });
    };
    if table.len() > MAX_PROJECT_PLUGINS {
        return Err(LoadError::Schema {
            key_path: "plugins".to_owned(),
            message: format!("too many plugin requirements (maximum {MAX_PROJECT_PLUGINS})"),
        });
    }
    for (id, value) in table {
        let path = format!("plugins.{id:?}");
        let mut reject = |key: &str, message: &str| {
            diagnostics.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidValue,
                format!("{path}{key}"),
                message,
            ));
        };
        let Value::Table(fields) = value else {
            reject("", "plugin requirement must be a table");
            continue;
        };
        if !plugin_package::valid_id(id) {
            reject("", "invalid portable plugin ID");
            continue;
        }
        // Reject the whole declaration on unknown fields. In particular,
        // paths, trust, permissions, and auto-start are never interpreted.
        let mut unknown = false;
        for key in fields.keys() {
            if !matches!(key.as_str(), "minimum" | "maximum_exclusive") {
                reject(&format!(".{key}"), "unsupported plugin requirement field");
                unknown = true;
            }
        }
        if unknown {
            continue;
        }
        let Some(minimum) = version(fields.get("minimum")) else {
            reject(".minimum", "expected three integers in 0..=65535");
            continue;
        };
        let maximum_exclusive = if let Some(value) = fields.get("maximum_exclusive") {
            let Some(maximum) = version(Some(value)) else {
                reject(".maximum_exclusive", "expected three integers in 0..=65535");
                continue;
            };
            Some(maximum)
        } else {
            None
        };
        match PluginRequirement::new(id, minimum, maximum_exclusive) {
            Ok(requirement) => {
                // TOML rejects duplicate keys; the table length is checked.
                requirements.insert(requirement).expect("validated table");
            }
            Err(_) => reject(".maximum_exclusive", "maximum must be greater than minimum"),
        }
    }
    Ok(requirements)
}
