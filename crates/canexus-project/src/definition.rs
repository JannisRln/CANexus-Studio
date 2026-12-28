//! The portable, instance-independent project schema (version 1).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::{PluginRequirements, WorkspaceDefinition};

/// Newest (and only) schema version this build understands.
pub const SCHEMA_VERSION: u32 = 1;

/// Maximum number of entries accepted per resource kind.
pub const MAX_RESOURCES_PER_KIND: usize = 256;
/// Maximum number of logical channels accepted.
pub const MAX_CHANNELS: usize = 32;
/// Maximum length in bytes of one resource expression.
pub const MAX_RESOURCE_LEN: usize = 1024;
/// Maximum length in bytes of the project name.
pub const MAX_NAME_LEN: usize = 256;
/// Maximum length in bytes of a channel name.
pub const MAX_CHANNEL_NAME_LEN: usize = 64;

/// Kind of project resource listed under `[resources]`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ResourceKind {
    /// CAN database files.
    Dbc,
    /// ASAM A2L calibration descriptions.
    A2l,
    /// CANopen electronic data sheets.
    Eds,
    /// Diagnostic descriptions.
    Diagnostics,
    /// User test scripts.
    Scripts,
    /// ELF images.
    Elf,
}

impl ResourceKind {
    /// All kinds in canonical (serialization) order.
    pub const ALL: [Self; 6] = [
        Self::Dbc,
        Self::A2l,
        Self::Eds,
        Self::Diagnostics,
        Self::Scripts,
        Self::Elf,
    ];

    /// The key used under `[resources]`.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Dbc => "dbc",
            Self::A2l => "a2l",
            Self::Eds => "eds",
            Self::Diagnostics => "diagnostics",
            Self::Scripts => "scripts",
            Self::Elf => "elf",
        }
    }
}

/// Shared DBC resources and independent, ordered channel assignments.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectDbcConfiguration {
    /// Portable resource expressions, listed once in `resources.dbc`.
    pub library: Vec<String>,
    /// Nonempty priority lists indexed by logical channel name.
    pub assignments: BTreeMap<String, Vec<String>>,
}

/// Adds a reference to a list without own order, such as the DBC library or
/// the scripts: before the first greater one, so that two people rarely add
/// at the same place of the file. Existing entries keep their order.
pub fn insert_reference(list: &mut Vec<String>, reference: String) {
    let index = list
        .iter()
        .position(|entry| *entry > reference)
        .unwrap_or(list.len());
    list.insert(index, reference);
}

impl ProjectDbcConfiguration {
    /// Assigns a known resource at the lowest channel priority.
    pub fn assign(&mut self, channel: &str, path: &str) {
        if self.library.iter().any(|entry| entry == path) {
            let entries = self.assignments.entry(channel.to_owned()).or_default();
            if !entries.iter().any(|entry| entry == path) {
                entries.push(path.to_owned());
            }
        }
    }

    /// Removes only the named channel's assignment.
    pub fn unassign(&mut self, channel: &str, path: &str) {
        if let Some(entries) = self.assignments.get_mut(channel) {
            entries.retain(|entry| entry != path);
            if entries.is_empty() {
                self.assignments.remove(channel);
            }
        }
    }

    /// Removes the resource reference and assignments, never the source file.
    pub fn remove(&mut self, path: &str) {
        self.library.retain(|entry| entry != path);
        self.assignments.retain(|_, entries| {
            entries.retain(|entry| entry != path);
            !entries.is_empty()
        });
    }

    /// Reorders only the specified channel.
    pub fn move_priority(&mut self, channel: &str, from: usize, to: usize) {
        if let Some(entries) = self.assignments.get_mut(channel) {
            if from < entries.len() && to < entries.len() && from != to {
                let entry = entries.remove(from);
                entries.insert(to, entry);
            }
        }
    }

    /// Validates portable reference identities and bounds before saving.
    pub fn validate(&self, channels: &BTreeMap<String, ChannelDefinition>) -> Result<(), String> {
        if self.library.len() > MAX_RESOURCES_PER_KIND {
            return Err("too many DBC references".into());
        }
        let mut library = std::collections::BTreeSet::new();
        for path in &self.library {
            if path.is_empty() || path.len() > MAX_RESOURCE_LEN || !library.insert(path) {
                return Err(format!("invalid or duplicate DBC reference {path}"));
            }
        }
        for (channel, entries) in &self.assignments {
            if !channels.contains_key(channel) {
                return Err(format!("DBC channel {channel} is not declared"));
            }
            if entries.is_empty() || entries.len() > MAX_RESOURCES_PER_KIND {
                return Err(format!("invalid DBC assignment list for {channel}"));
            }
            let mut seen = std::collections::BTreeSet::new();
            for path in entries {
                if !library.contains(path) || !seen.insert(path) {
                    return Err(format!("{channel}: unknown or duplicate DBC {path}"));
                }
            }
        }
        Ok(())
    }
}

/// Transport flavour of a logical channel. Other transports are future work
/// and are reported as diagnostics rather than silently accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelKind {
    /// Classical CAN.
    Can,
    /// CAN FD.
    CanFd,
}

impl ChannelKind {
    /// The `type` string used in the file.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Can => "can",
            Self::CanFd => "canfd",
        }
    }
}

/// One logical channel. Adapter mappings are machine-local, not stored here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelDefinition {
    /// Channel flavour.
    pub kind: ChannelKind,
    /// Nominal bitrate in bit/s.
    pub bitrate: u32,
    /// Data-phase bitrate in bit/s; only valid for CAN FD.
    pub data_bitrate: Option<u32>,
}

/// Parsed `canexus.toml` schema v1.
///
/// Holds only the validated v1 model: unknown keys and rejected channels are
/// not retained. See [`ProjectDefinition::to_toml_string`] for the saving
/// consequences. Resource entries are kept exactly as
/// written (the portable form); it never contains absolute instance paths.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ProjectDefinition {
    pub discovery: crate::discovery::Discovery,
    /// Human-readable project name.
    pub name: String,
    /// Resource expressions per kind; empty kinds are absent.
    pub resources: BTreeMap<ResourceKind, Vec<String>>,
    /// Logical channels keyed by name.
    pub channels: BTreeMap<String, ChannelDefinition>,
    /// Ordered database references per logical channel.
    pub dbc_assignments: BTreeMap<String, Vec<String>>,
    /// Portable external plugin dependencies, without paths or permissions.
    pub plugins: PluginRequirements,
    /// Pages discovered beside the root manifest; not serialized into it.
    pub workspace: Option<WorkspaceDefinition>,
}

pub(crate) fn quote(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl ProjectDefinition {
    /// Creates a definition from validated parts.
    #[must_use]
    pub fn new(
        name: String,
        resources: BTreeMap<ResourceKind, Vec<String>>,
        channels: BTreeMap<String, ChannelDefinition>,
    ) -> Self {
        Self {
            name,
            discovery: Default::default(),
            resources,
            channels,
            dbc_assignments: BTreeMap::new(),
            plugins: PluginRequirements::default(),
            workspace: None,
        }
    }

    /// Serializes to canonical TOML: fixed key order, LF line endings, no
    /// timestamps and no instance-specific data (REQ-PATH-005/010). Output
    /// parsed again and re-serialized is byte-identical.
    ///
    /// Workspace pages are saved separately by [`crate::WorkspaceEdit`].
    /// This writes only the validated v1 root model. Unknown keys, rejected
    /// channels and skipped resource entries are NOT written, and comments and
    /// hand formatting are lost. Never use it to overwrite a loaded file
    /// unless [`crate::LoadedProject::can_save_without_dropping_data`] is true.
    #[must_use]
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "schema_version = {SCHEMA_VERSION}\n\n[project]");
        out.push_str("name = ");
        quote(&mut out, &self.name);
        out.push('\n');
        self.discovery.write(&mut out);
        if self.resources.values().any(|v| !v.is_empty()) {
            out.push_str("\n[resources]\n");
            for kind in ResourceKind::ALL {
                let Some(list) = self.resources.get(&kind).filter(|v| !v.is_empty()) else {
                    continue;
                };
                let _ = write!(out, "{} = [", kind.key());
                for (index, entry) in list.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    quote(&mut out, entry);
                }
                out.push_str("]\n");
            }
        }
        for (name, channel) in &self.channels {
            out.push_str("\n[channels.");
            if !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                out.push_str(name);
            } else {
                quote(&mut out, name);
            }
            let _ = writeln!(
                out,
                "]\ntype = \"{}\"\nbitrate = {}",
                channel.kind.key(),
                channel.bitrate
            );
            if let Some(data) = channel.data_bitrate {
                let _ = writeln!(out, "data_bitrate = {data}");
            }
            if let Some(entries) = self.dbc_assignments.get(name) {
                out.push_str("dbc = [");
                for (index, path) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    quote(&mut out, path);
                }
                out.push_str("]\n");
            }
        }
        self.plugins.write_toml(&mut out);
        out
    }

    /// Returns the shared DBC configuration independently of widget state.
    #[must_use]
    pub fn dbcs(&self) -> ProjectDbcConfiguration {
        ProjectDbcConfiguration {
            library: self
                .resources
                .get(&ResourceKind::Dbc)
                .cloned()
                .unwrap_or_default(),
            assignments: self.dbc_assignments.clone(),
        }
    }
}
