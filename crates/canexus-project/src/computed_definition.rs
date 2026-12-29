//! A computed signal as one project file, `canexus/computed/<id>.toml`
//! (REQ-SIG-013).
//!
//! The formula names its inputs, and the file says which signal each name
//! stands for, in the form in which plots save their signals. Whether the
//! formula can be read and the signals exist is decided when it is used: a
//! problem disables that signal and never blocks opening the project.

use std::collections::BTreeMap;

use canexus_core::measurement::{
    formula::{valid_input_name, Formula, MAX_FORMULA_BYTES, MAX_FORMULA_INPUTS},
    frame_source::CanopenSignalKey,
    xcp::XcpSignalReference,
};
use serde::{Deserialize, Serialize};

use crate::{
    channel_ref::{CanopenReference, ChannelRef},
    generator_sequence::typed_id,
    interactive_generator::{portable_path, valid_name},
    valid_page_name,
};

/// Most computed signals of a project.
pub const MAX_COMPUTED: usize = canexus_core::measurement::runtime::computed::MAX_COMPUTED;
/// Longest name shown to the user.
pub const MAX_NAME_CHARS: usize = 64;
/// Longest unit.
pub const MAX_UNIT_CHARS: usize = 32;
const SCHEMA_VERSION: u32 = 1;

/// One saved computed signal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputedDefinition {
    pub schema_version: u32,
    /// Name of the file without its extension.
    pub id: String,
    pub name: String,
    /// Unit of the result.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unit: String,
    /// See [`Formula::parse`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub formula: String,
    /// A script sets the value with `canexus.set_signal`; there is no formula.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub script: bool,
    /// Signals by their name in the formula.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, ComputedInput>,
}

/// A signal a formula or a trigger uses.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ComputedInput {
    Dbc(DbcInput),
    Xcp(XcpSignalReference),
    Canopen(CanopenReference),
    /// Another computed signal of the project.
    Computed {
        id: String,
    },
}

/// A signal of a DBC file of the project.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbcInput {
    /// Slash-separated path of the DBC relative to the root manifest.
    pub path: String,
    /// Channel the DBC is assigned to; absent if it applies to all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<ChannelRef>,
    pub can_id: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub extended: bool,
    pub signal: String,
}

impl ComputedInput {
    pub(crate) fn is_valid(&self) -> bool {
        match self {
            Self::Dbc(dbc) => {
                portable_path(&dbc.path)
                    && valid_name(&dbc.signal)
                    && typed_id(dbc.can_id, dbc.extended).is_some()
            }
            Self::Xcp(_) => true,
            Self::Canopen(signal) => CanopenSignalKey::new(signal.on(0)).is_some(),
            Self::Computed { id } => valid_page_name(id),
        }
    }
}

/// Whether `text` can be the name of a computed signal.
#[must_use]
pub fn valid_signal_name(text: &str) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= MAX_NAME_CHARS
        && !text.chars().any(char::is_control)
}

/// Whether `text` can be a unit. It may be empty.
#[must_use]
pub fn valid_unit(text: &str) -> bool {
    text.trim() == text
        && text.chars().count() <= MAX_UNIT_CHARS
        && !text.chars().any(char::is_control)
}

impl ComputedDefinition {
    /// A signal without a formula, which is no usable signal yet.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            id: id.into(),
            name: name.into(),
            unit: String::new(),
            formula: String::new(),
            script: false,
            inputs: BTreeMap::new(),
        }
    }

    /// Reads the file of the signal `id`.
    pub fn decode(id: &str, text: &str) -> Result<Self, String> {
        let text = text.trim_start_matches('\u{feff}');
        let value: Self = toml::from_str(text).map_err(|error| error.message().to_owned())?;
        if value.id != id {
            return Err("the ID differs from the file name".into());
        }
        value.validate()?;
        Ok(value)
    }

    /// The content of the file.
    pub fn table(&self) -> Result<toml::Table, String> {
        self.validate()?;
        toml::Table::try_from(self).map_err(|error| error.to_string())
    }

    /// Checks everything but the formula and the existence of the signals.
    pub fn validate(&self) -> Result<(), String> {
        let ensure = |valid: bool, problem: &str| valid.then_some(()).ok_or(problem.to_owned());
        ensure(
            self.schema_version == SCHEMA_VERSION,
            "unsupported schema version",
        )?;
        ensure(valid_page_name(&self.id), "invalid ID")?;
        ensure(valid_signal_name(&self.name), "invalid name")?;
        ensure(valid_unit(&self.unit), "invalid unit")?;
        ensure(
            self.formula.len() <= MAX_FORMULA_BYTES,
            "the formula is too long",
        )?;
        ensure(
            !self.script || (self.formula.is_empty() && self.inputs.is_empty()),
            "a signal set by a script has no formula",
        )?;
        ensure(self.inputs.len() <= MAX_FORMULA_INPUTS, "too many inputs")?;
        for (name, input) in &self.inputs {
            ensure(
                valid_input_name(name) && input.is_valid(),
                &format!("invalid input {name:?}"),
            )?;
        }
        Ok(())
    }

    /// The formula, if it can be read and every name in it is an input.
    pub fn parsed(&self) -> Result<Formula, String> {
        let formula = Formula::parse(&self.formula).map_err(|error| error.to_string())?;
        if formula.inputs().is_empty() {
            return Err("The formula uses no signal".into());
        }
        let mut names = formula.inputs().iter();
        match names.find(|name| !self.inputs.contains_key(*name)) {
            Some(name) => Err(format!("{name} is not one of the inputs")),
            None => Ok(formula),
        }
    }
}
