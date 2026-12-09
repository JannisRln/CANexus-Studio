//! Portable Interactive Generator definitions. No scheduler or session handles
//! are reachable through this module; decoding and resource inspection are inert.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{new_workspace_id, valid_channel_name, ProjectInstance, ResourceStatus, WidgetInstance};

pub const WIDGET_KIND: &str = "builtin.interactive_generator";
pub const CONFIG_VERSION: u32 = 1;
pub const MAX_CONFIG_BYTES: usize = 16_384;
pub const MAX_MESSAGES: usize = 64;
pub const MAX_GROUPS: usize = 64;
const FORMAT: &str = "canexus-interactive-generator";
const MAX_TIME_MS: u64 = 3_600_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratorConfig {
    format: String,
    schema_version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<MessageGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<MessageConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageGroup {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SendMode {
    OneShot,
    Cyclic,
    OnChange,
    Waveform,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageConfig {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    /// Inclusion in an explicitly requested group operation, not a running flag.
    pub enabled: bool,
    pub channel: String,
    pub can_id: u32,
    pub extended: bool,
    pub fd: bool,
    pub brs: bool,
    pub payload: Vec<u8>,
    pub mode: SendMode,
    pub period_ms: u64,
    pub delay_ms: u64,
    /// Zero means indefinite, never an instruction to start.
    pub repetitions: u32,
    pub dbc: Option<DbcReference>,
    pub waveform: Option<WaveformConfig>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbcReference {
    /// Slash-separated path relative to the root manifest.
    pub path: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub signals: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaveformConfig {
    pub slots: u32,
    pub signals: BTreeMap<String, SignalWaveform>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalWaveform {
    pub phase_slots: u32,
    pub shape: Waveform,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Waveform {
    Constant {
        value: f64,
    },
    Step {
        before: f64,
        after: f64,
        at_slot: u32,
    },
    Ramp {
        start: f64,
        end: f64,
    },
    Sine {
        offset: f64,
        amplitude: f64,
    },
    Triangle {
        low: f64,
        high: f64,
    },
    Square {
        low: f64,
        high: f64,
        high_slots: u32,
    },
    Samples {
        values: Vec<f64>,
    },
}

/// A missing or unreadable DBC does not invalidate the saved definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceIssue {
    pub message_id: String,
    pub path: String,
    pub status: ResourceStatus,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}

fn portable_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= crate::MAX_RESOURCE_LEN
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.ends_with(['.', ' '])
                && !part.chars().any(|c| {
                    c.is_control()
                        || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '
        })
}

fn dlc(len: usize, fd: bool) -> Option<u8> {
    if len <= 8 {
        return Some(len as u8);
    }
    if !fd {
        return None;
    }
    [12, 16, 20, 24, 32, 48, 64]
        .iter()
        .position(|&n| n == len)
        .map(|index| 9 + index as u8)
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            format: FORMAT.into(),
            schema_version: CONFIG_VERSION,
            groups: Vec::new(),
            messages: Vec::new(),
        }
    }
}

impl GeneratorConfig {
    /// Decode a standalone reusable definition or a widget's opaque payload.
    pub fn decode(text: &str) -> Result<Self, String> {
        if text.len() > MAX_CONFIG_BYTES {
            return Err("generator configuration exceeds byte limit".into());
        }
        let config: Self = toml::from_str(text).map_err(|error| error.to_string())?;
        config.validate()?;
        Ok(config)
    }

    /// Canonical LF output; ordered lists remain ordered, signal maps sort by name.
    pub fn encode(&self) -> Result<String, String> {
        self.validate()?;
        let text = toml::to_string(self).map_err(|error| error.to_string())?;
        if text.len() > MAX_CONFIG_BYTES {
            return Err("generator configuration exceeds byte limit".into());
        }
        Ok(text)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.format != FORMAT || self.schema_version != CONFIG_VERSION {
            return Err("unsupported generator format or schema version".into());
        }
        if self.groups.len() > MAX_GROUPS || self.messages.len() > MAX_MESSAGES {
            return Err("too many generator groups or messages".into());
        }
        let mut groups = BTreeSet::new();
        for group in &self.groups {
            if !valid_id(&group.id) || !valid_name(&group.name) || !groups.insert(&group.id) {
                return Err("invalid or duplicate generator group".into());
            }
        }
        let mut ids = BTreeSet::new();
        for message in &self.messages {
            if !valid_id(&message.id) || !ids.insert(&message.id) {
                return Err("invalid or duplicate generator message ID".into());
            }
            if message
                .group
                .as_ref()
                .is_some_and(|id| !groups.contains(id))
            {
                return Err(format!("{}: unknown group", message.id));
            }
            message
                .validate()
                .map_err(|error| format!("{}: {error}", message.id))?;
        }
        Ok(())
    }

    /// Decode without altering unknown or damaged provider data.
    pub fn from_widget(widget: &WidgetInstance) -> Result<Self, String> {
        if widget.kind != WIDGET_KIND || widget.configuration_version != CONFIG_VERSION {
            return Err("unsupported generator widget kind or version".into());
        }
        Self::decode(&widget.configuration)
    }

    /// Update the portable payload only. The caller must explicitly save the
    /// workspace through WorkspaceEdit (baseline checks and atomic page writes).
    /// A semantically unchanged payload keeps its original bytes and comments.
    pub fn update_widget(&self, widget: &mut WidgetInstance) -> Result<bool, String> {
        let old = Self::from_widget(widget)?;
        if &old == self {
            return Ok(false);
        }
        let text = self.encode()?;
        widget.configuration = patch_payload(&widget.configuration, &text)?;
        Ok(true)
    }

    /// Construct a new, inactive widget with a freshly allocated stable ID.
    pub fn new_widget(&self, title: String) -> Result<WidgetInstance, String> {
        if !valid_name(&title) {
            return Err("invalid widget title".into());
        }
        Ok(WidgetInstance {
            id: new_workspace_id()?,
            kind: WIDGET_KIND.into(),
            title,
            configuration_version: CONFIG_VERSION,
            configuration: self.encode()?,
        })
    }

    /// Message identity is scoped by widget ID; duplication copies definitions
    /// but creates a new widget namespace. No runtime is copied.
    pub fn duplicate_widget(widget: &WidgetInstance) -> Result<WidgetInstance, String> {
        Self::from_widget(widget)?.new_widget(widget.title.clone())
    }

    /// Read-only inspection using the current project/worktree, not the CWD.
    pub fn resource_issues(&self, instance: &ProjectInstance) -> Vec<ResourceIssue> {
        self.messages
            .iter()
            .filter_map(|message| {
                let dbc = message.dbc.as_ref()?;
                let status = instance
                    .input(&dbc.path)
                    .map_or(ResourceStatus::Unreadable, |input| input.status());
                (status != ResourceStatus::Present).then(|| ResourceIssue {
                    message_id: message.id.clone(),
                    path: dbc.path.clone(),
                    status,
                })
            })
            .collect()
    }

    /// Message IDs whose logical channel is absent from the opened project.
    /// No default channel or machine-local device is substituted.
    pub fn missing_channels(&self, project: &crate::ProjectDefinition) -> Vec<String> {
        self.messages
            .iter()
            .filter(|message| !project.channels.contains_key(&message.channel))
            .map(|message| message.id.clone())
            .collect()
    }

    /// Import compatible v1 Send panel rows. Numeric legacy channels require
    /// explicit caller mappings. Sequences and remote frames are refused.
    /// The legacy format stores DBC rows as literal payloads, not bindings.
    pub fn import_send_list(text: &str, channels: &BTreeMap<u32, String>) -> Result<Self, String> {
        if text.len() > 4 * 1024 * 1024 {
            return Err("send list exceeds byte limit".into());
        }
        let list: LegacyList = toml::from_str(text).map_err(|error| error.to_string())?;
        if list.format != "canexus-send-list" || list.version != 1 || !list.sequence.is_empty() {
            return Err("unsupported send list version or sequences".into());
        }
        if list.row.len() > MAX_MESSAGES {
            return Err("too many send list rows".into());
        }
        let mut config = Self::default();
        for row in list.row {
            let channel = channels
                .get(&row.channel)
                .ok_or("unmapped legacy channel")?;
            let payload = row
                .data
                .split_whitespace()
                .map(|byte| {
                    if byte.len() != 2 {
                        return Err("invalid hex byte");
                    }
                    u8::from_str_radix(byte, 16).map_err(|_| "invalid hex byte")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if !matches!(row.mode, SendMode::OneShot | SendMode::Cyclic)
                || row.remote
                || row
                    .dlc
                    .is_some_and(|value| dlc(payload.len(), row.fd) != Some(value))
            {
                return Err("unsupported send mode, remote frame or inconsistent DLC".into());
            }
            let can_id = u32::from_str_radix(&row.id, 16).map_err(|_| "invalid CAN ID")?;
            let message = MessageConfig {
                id: new_workspace_id()?,
                name: row.name,
                group: None,
                enabled: row.enabled,
                channel: channel.clone(),
                can_id,
                extended: row.ext,
                fd: row.fd,
                brs: row.brs,
                payload,
                mode: row.mode,
                period_ms: row.period_ms,
                delay_ms: row.delay_ms,
                repetitions: row.repetitions,
                dbc: None,
                waveform: None,
            };
            config.messages.push(message);
        }
        config.encode()?;
        Ok(config)
    }

    /// Export only losslessly representable legacy rows. A caller must supply
    /// the explicit mapping from logical channels to legacy numeric indices.
    pub fn export_send_list(&self, channels: &BTreeMap<String, u32>) -> Result<String, String> {
        self.validate()?;
        if !self.groups.is_empty() {
            return Err("legacy send lists do not support groups".into());
        }
        let mut names = BTreeSet::new();
        let mut rows = Vec::new();
        for message in &self.messages {
            if message.dbc.is_some()
                || message.waveform.is_some()
                || !matches!(message.mode, SendMode::OneShot | SendMode::Cyclic)
                || message.name.chars().count() > 64
                || !names.insert(&message.name)
            {
                return Err("message cannot be represented in a legacy send list".into());
            }
            let channel = channels
                .get(&message.channel)
                .ok_or("unmapped logical channel")?;
            rows.push(LegacyRow {
                name: message.name.clone(),
                enabled: message.enabled,
                channel: *channel,
                id: format!("{:X}", message.can_id),
                ext: message.extended,
                fd: message.fd,
                brs: message.brs,
                remote: false,
                dlc: dlc(message.payload.len(), message.fd),
                data: message
                    .payload
                    .iter()
                    .map(|byte| format!("{byte:02X}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                mode: message.mode,
                period_ms: message.period_ms,
                delay_ms: message.delay_ms,
                repetitions: message.repetitions,
            });
        }
        toml::to_string(&LegacyList {
            format: "canexus-send-list".into(),
            version: 1,
            row: rows,
            sequence: Vec::new(),
        })
        .map_err(|error| error.to_string())
    }
}

/// Preserve comments and unrelated fields inside a recognized provider payload.
fn patch_payload(original: &str, desired: &str) -> Result<String, String> {
    let before: toml::Table = toml::from_str(original).map_err(|error| error.to_string())?;
    let after: toml::Table = toml::from_str(desired).map_err(|error| error.to_string())?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|error: toml_edit::TomlError| error.to_string())?;
    let replacement: toml_edit::DocumentMut = desired
        .parse()
        .map_err(|error: toml_edit::TomlError| error.to_string())?;
    crate::page_storage::patch_table(
        document.as_table_mut(),
        replacement.as_table(),
        &before,
        &after,
    );
    let edited = document.to_string();
    if GeneratorConfig::decode(&edited)? != GeneratorConfig::decode(desired)? {
        return Err("generator edit did not round-trip".into());
    }
    Ok(edited)
}

/// Three-way merge for supported provider payloads. Unknown schemas remain opaque.
pub(crate) fn merge_payload(
    original: &str,
    desired: &str,
    external: &str,
) -> Result<String, String> {
    for text in [original, desired, external] {
        GeneratorConfig::decode(text)?;
    }
    let parse = |text| toml::from_str::<toml::Value>(text).map_err(|error| error.to_string());
    let original = parse(original)?;
    let desired = parse(desired)?;
    let current = parse(external)?;
    let merged = crate::page_storage::merge_value(
        Some(&original),
        Some(&desired),
        Some(&current),
        "generator",
    )?
    .ok_or("missing merged generator")?;
    let text = toml::to_string(&merged).map_err(|error| error.to_string())?;
    GeneratorConfig::decode(&text)?;
    patch_payload(external, &text)
}

impl MessageConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.name) || !valid_channel_name(&self.channel) {
            return Err("invalid message name or logical channel".into());
        }
        let max_id = if self.extended { 0x1fff_ffff } else { 0x7ff };
        if self.can_id > max_id
            || (self.brs && !self.fd)
            || dlc(self.payload.len(), self.fd).is_none()
        {
            return Err("invalid CAN identifier, flags or payload length".into());
        }
        if !(1..=MAX_TIME_MS).contains(&self.period_ms) || self.delay_ms > MAX_TIME_MS {
            return Err("invalid cycle period or initial delay".into());
        }
        if let Some(dbc) = &self.dbc {
            if !portable_path(&dbc.path)
                || !valid_name(&dbc.message)
                || dbc.signals.len() > 64
                || dbc
                    .signals
                    .iter()
                    .any(|(name, value)| !valid_name(name) || !value.is_finite())
            {
                return Err("invalid DBC reference or signal values".into());
            }
        }
        if self.mode == SendMode::Waveform && self.waveform.is_none() {
            return Err("waveform mode requires a waveform".into());
        }
        if let Some(waveform) = &self.waveform {
            if self.dbc.is_none() {
                return Err("waveform requires a DBC reference".into());
            }
            waveform.validate()?;
        }
        Ok(())
    }
}

impl WaveformConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=4096).contains(&self.slots) || self.signals.is_empty() || self.signals.len() > 64 {
            return Err("invalid waveform slots or signal count".into());
        }
        for (name, signal) in &self.signals {
            if !valid_name(name)
                || signal.phase_slots >= self.slots
                || !signal.shape.valid(self.slots)
            {
                return Err(format!("invalid waveform for {name}"));
            }
        }
        Ok(())
    }
}

impl Waveform {
    fn valid(&self, slots: u32) -> bool {
        match self {
            Self::Constant { value } => value.is_finite(),
            Self::Step {
                before,
                after,
                at_slot,
            } => before.is_finite() && after.is_finite() && *at_slot < slots,
            Self::Ramp { start, end } => slots >= 2 && start.is_finite() && end.is_finite(),
            Self::Sine { offset, amplitude } => {
                offset.is_finite()
                    && amplitude.is_finite()
                    && *amplitude >= 0.0
                    && (offset.abs() + amplitude).is_finite()
            }
            Self::Triangle { low, high } => low.is_finite() && high.is_finite() && low <= high,
            Self::Square {
                low,
                high,
                high_slots,
            } => low.is_finite() && high.is_finite() && low <= high && *high_slots <= slots,
            Self::Samples { values } => {
                values.len() == slots as usize && values.iter().all(|value| value.is_finite())
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LegacyList {
    format: String,
    version: u32,
    #[serde(default)]
    row: Vec<LegacyRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sequence: Vec<toml::Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LegacyRow {
    name: String,
    enabled: bool,
    channel: u32,
    id: String,
    ext: bool,
    fd: bool,
    brs: bool,
    remote: bool,
    dlc: Option<u8>,
    data: String,
    mode: SendMode,
    period_ms: u64,
    delay_ms: u64,
    repetitions: u32,
}
)
                })
        })
}

fn dlc(len: usize, fd: bool) -> Option<u8> {
    if len <= 8 {
        return Some(len as u8);
    }
    if !fd {
        return None;
    }
    [12, 16, 20, 24, 32, 48, 64]
        .iter()
        .position(|&n| n == len)
        .map(|index| 9 + index as u8)
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            format: FORMAT.into(),
            schema_version: CONFIG_VERSION,
            groups: Vec::new(),
            messages: Vec::new(),
        }
    }
}

impl GeneratorConfig {
    /// Decode a standalone reusable definition or a widget's opaque payload.
    pub fn decode(text: &str) -> Result<Self, String> {
        if text.len() > MAX_CONFIG_BYTES {
            return Err("generator configuration exceeds byte limit".into());
        }
        let config: Self = toml::from_str(text).map_err(|error| error.to_string())?;
        config.validate()?;
        Ok(config)
    }

    /// Canonical LF output; ordered lists remain ordered, signal maps sort by name.
    pub fn encode(&self) -> Result<String, String> {
        self.validate()?;
        let text = toml::to_string(self).map_err(|error| error.to_string())?;
        if text.len() > MAX_CONFIG_BYTES {
            return Err("generator configuration exceeds byte limit".into());
        }
        Ok(text)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.format != FORMAT || self.schema_version != CONFIG_VERSION {
            return Err("unsupported generator format or schema version".into());
        }
        if self.groups.len() > MAX_GROUPS || self.messages.len() > MAX_MESSAGES {
            return Err("too many generator groups or messages".into());
        }
        let mut groups = BTreeSet::new();
        for group in &self.groups {
            if !valid_id(&group.id) || !valid_name(&group.name) || !groups.insert(&group.id) {
                return Err("invalid or duplicate generator group".into());
            }
        }
        let mut ids = BTreeSet::new();
        for message in &self.messages {
            if !valid_id(&message.id) || !ids.insert(&message.id) {
                return Err("invalid or duplicate generator message ID".into());
            }
            if message.group.as_ref().is_some_and(|id| !groups.contains(id)) {
                return Err(format!("{}: unknown group", message.id));
            }
            message.validate().map_err(|error| format!("{}: {error}", message.id))?;
        }
        Ok(())
    }

    /// Decode without altering unknown or damaged provider data.
    pub fn from_widget(widget: &WidgetInstance) -> Result<Self, String> {
        if widget.kind != WIDGET_KIND || widget.configuration_version != CONFIG_VERSION {
            return Err("unsupported generator widget kind or version".into());
        }
        Self::decode(&widget.configuration)
    }

    /// Update the portable payload only. The caller must explicitly save the
    /// workspace through WorkspaceEdit (baseline checks and atomic page writes).
    /// A semantically unchanged payload keeps its original bytes and comments.
    pub fn update_widget(&self, widget: &mut WidgetInstance) -> Result<bool, String> {
        let old = Self::from_widget(widget)?;
        if &old == self {
            return Ok(false);
        }
        let text = self.encode()?;
        widget.configuration = text;
        Ok(true)
    }

    /// Construct a new, inactive widget with a freshly allocated stable ID.
    pub fn new_widget(&self, title: String) -> Result<WidgetInstance, String> {
        if !valid_name(&title) {
            return Err("invalid widget title".into());
        }
        Ok(WidgetInstance {
            id: new_workspace_id()?,
            kind: WIDGET_KIND.into(),
            title,
            configuration_version: CONFIG_VERSION,
            configuration: self.encode()?,
        })
    }

    /// Message identity is scoped by widget ID; duplication copies definitions
    /// but creates a new widget namespace. No runtime is copied.
    pub fn duplicate_widget(widget: &WidgetInstance) -> Result<WidgetInstance, String> {
        Self::from_widget(widget)?.new_widget(widget.title.clone())
    }

    /// Read-only inspection using the current project/worktree, not the CWD.
    pub fn resource_issues(&self, instance: &ProjectInstance) -> Vec<ResourceIssue> {
        self.messages
            .iter()
            .filter_map(|message| {
                let dbc = message.dbc.as_ref()?;
                let status = instance.input(&dbc.path).map_or(ResourceStatus::Unreadable, |input| input.status());
                (status != ResourceStatus::Present).then(|| ResourceIssue {
                    message_id: message.id.clone(),
                    path: dbc.path.clone(),
                    status,
                })
            })
            .collect()
    }

    /// Import compatible v1 Send panel rows. Numeric legacy channels require
    /// explicit caller mappings. Sequences and remote frames are refused.
    /// The legacy format stores DBC rows as literal payloads, not bindings.
    pub fn import_send_list(
        text: &str,
        channels: &BTreeMap<u32, String>,
    ) -> Result<Self, String> {
        if text.len() > 4 * 1024 * 1024 {
            return Err("send list exceeds byte limit".into());
        }
        let list: LegacyList = toml::from_str(text).map_err(|error| error.to_string())?;
        if list.format != "canexus-send-list" || list.version != 1 || !list.sequence.is_empty() {
            return Err("unsupported send list version or sequences".into());
        }
        if list.row.len() > MAX_MESSAGES {
            return Err("too many send list rows".into());
        }
        let mut config = Self::default();
        for row in list.row {
            let channel = channels.get(&row.channel).ok_or("unmapped legacy channel")?;
            let payload = row.data.split_whitespace().map(|byte| {
                if byte.len() != 2 {
                    return Err("invalid hex byte");
                }
                u8::from_str_radix(byte, 16).map_err(|_| "invalid hex byte")
            }).collect::<Result<Vec<_>, _>>()?;
            if row.remote || row.dlc.is_some_and(|value| dlc(payload.len(), row.fd) != Some(value)) {
                return Err("remote frame or inconsistent DLC".into());
            }
            let can_id = u32::from_str_radix(&row.id, 16).map_err(|_| "invalid CAN ID")?;
            let message = MessageConfig {
                id: new_workspace_id()?,
                name: row.name,
                group: None,
                enabled: row.enabled,
                channel: channel.clone(),
                can_id,
                extended: row.ext,
                fd: row.fd,
                brs: row.brs,
                payload,
                mode: row.mode,
                period_ms: row.period_ms,
                delay_ms: row.delay_ms,
                repetitions: row.repetitions,
                dbc: None,
                waveform: None,
            };
            config.messages.push(message);
        }
        config.encode()?;
        Ok(config)
    }
}

impl MessageConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.name) || !valid_channel_name(&self.channel) {
            return Err("invalid message name or logical channel".into());
        }
        let max_id = if self.extended { 0x1fff_ffff } else { 0x7ff };
        if self.can_id > max_id || (self.brs && !self.fd) || dlc(self.payload.len(), self.fd).is_none() {
            return Err("invalid CAN identifier, flags or payload length".into());
        }
        if !(1..=MAX_TIME_MS).contains(&self.period_ms) || self.delay_ms > MAX_TIME_MS {
            return Err("invalid cycle period or initial delay".into());
        }
        if let Some(dbc) = &self.dbc {
            if !portable_path(&dbc.path) || !valid_name(&dbc.message)
                || dbc.signals.len() > 64
                || dbc.signals.iter().any(|(name, value)| !valid_name(name) || !value.is_finite())
            {
                return Err("invalid DBC reference or signal values".into());
            }
        }
        if self.mode == SendMode::Waveform && self.waveform.is_none() {
            return Err("waveform mode requires a waveform".into());
        }
        if let Some(waveform) = &self.waveform {
            if self.dbc.is_none() {
                return Err("waveform requires a DBC reference".into());
            }
            waveform.validate()?;
        }
        Ok(())
    }
}

impl WaveformConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=4096).contains(&self.slots) || self.signals.is_empty() || self.signals.len() > 64 {
            return Err("invalid waveform slots or signal count".into());
        }
        for (name, signal) in &self.signals {
            if !valid_name(name) || signal.phase_slots >= self.slots || !signal.shape.valid(self.slots) {
                return Err(format!("invalid waveform for {name}"));
            }
        }
        Ok(())
    }
}

impl Waveform {
    fn valid(&self, slots: u32) -> bool {
        match self {
            Self::Constant { value } => value.is_finite(),
            Self::Step { before, after, at_slot } => before.is_finite() && after.is_finite() && *at_slot < slots,
            Self::Ramp { start, end } => slots >= 2 && start.is_finite() && end.is_finite(),
            Self::Sine { offset, amplitude } => offset.is_finite() && amplitude.is_finite() && *amplitude >= 0.0 && (offset.abs() + amplitude).is_finite(),
            Self::Triangle { low, high } => low.is_finite() && high.is_finite() && low <= high,
            Self::Square { low, high, high_slots } => low.is_finite() && high.is_finite() && low <= high && *high_slots <= slots,
            Self::Samples { values } => values.len() == slots as usize && values.iter().all(|value| value.is_finite()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyList {
    format: String,
    version: u32,
    #[serde(default)]
    row: Vec<LegacyRow>,
    #[serde(default)]
    sequence: Vec<toml::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRow {
    name: String,
    enabled: bool,
    channel: u32,
    id: String,
    ext: bool,
    fd: bool,
    brs: bool,
    remote: bool,
    dlc: Option<u8>,
    data: String,
    mode: SendMode,
    period_ms: u64,
    delay_ms: u64,
    repetitions: u32,
}
