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
    /// Human-readable project name.
    pub name: String,
    /// Resource expressions per kind; empty kinds are absent.
    pub resources: BTreeMap<ResourceKind, Vec<String>>,
    /// Logical channels keyed by name.
    pub channels: BTreeMap<String, ChannelDefinition>,
    /// Portable external plugin dependencies, without paths or permissions.
    pub plugins: PluginRequirements,
    /// Portable project pages and widgets; absent in legacy project files.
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
            resources,
            channels,
            plugins: PluginRequirements::default(),
            workspace: None,
        }
    }

    /// Serializes to canonical TOML: fixed key order, LF line endings, no
    /// timestamps and no instance-specific data (REQ-PATH-005/010). Output
    /// parsed again and re-serialized is byte-identical.
    ///
    /// This writes only the validated v1 model. Unknown keys, rejected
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
        }
        self.plugins.write_toml(&mut out);
        if let Some(workspace) = &self.workspace {
            workspace.write_toml(&mut out);
        }
        out
    }
}
