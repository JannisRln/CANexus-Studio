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

/// One project DBC reference with its optional logical channel scope.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ProjectDbc {
    /// Portable resource expression as written in `resources.dbc`.
    pub path: String,
    /// Logical channel the DBC decodes; `None` applies it to all channels.
    pub channel: Option<String>,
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
    /// Optional logical channel per DBC expression of `resources.dbc`
    /// (`[dbc_channels]`). A DBC without an entry applies to all channels.
    /// Priority is the order of `resources.dbc`; the first match wins.
    pub dbc_channels: BTreeMap<String, String>,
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
            dbc_channels: BTreeMap::new(),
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
        }
        if !self.dbc_channels.is_empty() {
            out.push_str("\n[dbc_channels]\n");
            for (dbc, channel) in &self.dbc_channels {
                quote(&mut out, dbc);
                out.push_str(" = ");
                quote(&mut out, channel);
                out.push('\n');
            }
        }
        self.plugins.write_toml(&mut out);
        out
    }

    /// DBC references in priority order with their optional logical channel.
    #[must_use]
    pub fn dbcs(&self) -> Vec<ProjectDbc> {
        self.resources
            .get(&ResourceKind::Dbc)
            .into_iter()
            .flatten()
            .map(|path| ProjectDbc {
                path: path.clone(),
                channel: self.dbc_channels.get(path).cloned(),
            })
            .collect()
    }
}
