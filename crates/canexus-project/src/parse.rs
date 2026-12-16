//! Pure text-to-definition parsing with structured diagnostics.

use std::collections::BTreeMap;

use toml::{Table, Value};

use crate::definition::{
    ChannelDefinition, ChannelKind, ProjectDefinition, ResourceKind, MAX_CHANNELS,
    MAX_CHANNEL_NAME_LEN, MAX_NAME_LEN, MAX_RESOURCES_PER_KIND, MAX_RESOURCE_LEN, SCHEMA_VERSION,
};
use crate::diagnostic::{Diagnostic, DiagnosticCode, Severity};
use crate::LoadError;

/// Accepted nominal bitrate range in bit/s.
pub const NOMINAL_BITRATE_RANGE: std::ops::RangeInclusive<u32> = 10_000..=1_000_000;
/// Accepted CAN FD data-phase bitrate range in bit/s.
pub const DATA_BITRATE_RANGE: std::ops::RangeInclusive<u32> = 10_000..=12_000_000;

/// Whether a logical channel name is representable by schema v1.
#[must_use]
pub fn valid_channel_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CHANNEL_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Checks typed channel settings without serialization or filesystem access.
///
/// Returns the first invalid field, in logical channel name order. A CAN FD
/// channel may omit its data bitrate in the portable schema; individual
/// hardware backends can impose stricter readiness checks.
pub fn validate_channel_definitions(
    channels: &BTreeMap<String, ChannelDefinition>,
) -> Result<(), String> {
    if channels.len() > MAX_CHANNELS {
        return Err(format!(
            "channels: too many channels (maximum {MAX_CHANNELS})"
        ));
    }
    for (name, channel) in channels {
        if !valid_channel_name(name) {
            return Err("channel names use 1-64 ASCII letters, digits, `_` or `-`".into());
        }
        if !NOMINAL_BITRATE_RANGE.contains(&channel.bitrate) {
            return Err(format!(
                "channels.{name}.bitrate: bitrate must be within 10000..=1000000 bit/s"
            ));
        }
        if let Some(message) =
            data_bitrate_problem(channel.kind, channel.bitrate, channel.data_bitrate)
        {
            return Err(format!("channels.{name}.data_bitrate: {message}"));
        }
    }
    Ok(())
}

fn data_bitrate_problem(
    kind: ChannelKind,
    bitrate: u32,
    data: Option<u32>,
) -> Option<&'static str> {
    let data = data?;
    if kind == ChannelKind::Can {
        Some("data_bitrate is only valid for type `canfd`")
    } else if !DATA_BITRATE_RANGE.contains(&data) {
        Some("data_bitrate must be within 10000..=12000000 bit/s")
    } else if data < bitrate {
        Some("data_bitrate must not be lower than bitrate")
    } else {
        None
    }
}

fn schema_error(key_path: &str, message: &str) -> LoadError {
    LoadError::Schema {
        key_path: key_path.to_owned(),
        message: message.to_owned(),
    }
}

fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = text.get(..offset).unwrap_or("");
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |tail| tail.chars().count())
        + 1;
    (line, column)
}

fn warn_unknown(table: &Table, known: &[&str], prefix: &str, out: &mut Vec<Diagnostic>) {
    for key in table.keys().filter(|key| !known.contains(&key.as_str())) {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        out.push(Diagnostic::new(
            Severity::Warning,
            DiagnosticCode::UnknownKey,
            path,
            "unknown key ignored",
        ));
    }
}

/// Parses `text` into a [`ProjectDefinition`] plus parse-stage diagnostics.
///
/// Performs no filesystem access. Structurally invalid documents fail;
/// unknown keys and invalid channels are reported as diagnostics.
pub fn parse_definition(text: &str) -> Result<(ProjectDefinition, Vec<Diagnostic>), LoadError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let root: Table = text.parse().map_err(|error: toml::de::Error| {
        let (line, column) = error
            .span()
            .map_or((1, 1), |span| line_column(text, span.start));
        LoadError::Parse {
            line,
            column,
            message: error.message().to_owned(),
        }
    })?;

    let version = match root.get("schema_version") {
        None => return Err(schema_error("schema_version", "required key is missing")),
        Some(Value::Integer(value)) => *value,
        Some(_) => return Err(schema_error("schema_version", "must be an integer")),
    };
    if version < 1 {
        return Err(schema_error("schema_version", "must be at least 1"));
    }
    if version > i64::from(SCHEMA_VERSION) {
        return Err(LoadError::NewerSchema {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    // Obsolete prototype scopes must never silently become all-channel decoding.
    if root.contains_key("dbc_channels") {
        return Err(schema_error(
            "dbc_channels",
            "obsolete DBC scope table; use ordered dbc lists in logical channels",
        ));
    }
    // Schema 1 is the oldest version: there is nothing to migrate yet.

    let mut diagnostics = Vec::new();
    warn_unknown(
        &root,
        &[
            "schema_version",
            "project",
            "resources",
            "discovery",
            "channels",
            "plugins",
            "workspace",
        ],
        "",
        &mut diagnostics,
    );

    let project = match root.get("project") {
        Some(Value::Table(table)) => table,
        Some(_) => return Err(schema_error("project", "must be a table")),
        None => return Err(schema_error("project", "required table is missing")),
    };
    warn_unknown(project, &["name"], "project", &mut diagnostics);
    let name = match project.get("name") {
        Some(Value::String(name))
            if !name.trim().is_empty()
                && name.len() <= MAX_NAME_LEN
                && !name.chars().any(char::is_control) =>
        {
            name.clone()
        }
        Some(_) => {
            return Err(schema_error(
                "project.name",
                "must be a non-empty string of at most 256 bytes without control characters",
            ))
        }
        None => return Err(schema_error("project.name", "required key is missing")),
    };

    let mut resources: BTreeMap<ResourceKind, Vec<String>> = BTreeMap::new();
    match root.get("resources") {
        None => {}
        Some(Value::Table(table)) => {
            let known: Vec<&str> = ResourceKind::ALL.iter().map(|kind| kind.key()).collect();
            warn_unknown(table, &known, "resources", &mut diagnostics);
            for kind in ResourceKind::ALL {
                let path = format!("resources.{}", kind.key());
                let Some(value) = table.get(kind.key()) else {
                    continue;
                };
                let Value::Array(items) = value else {
                    diagnostics.push(Diagnostic::new(
                        Severity::Error,
                        DiagnosticCode::InvalidValue,
                        path,
                        "must be an array of strings; ignored",
                    ));
                    continue;
                };
                if items.len() > MAX_RESOURCES_PER_KIND {
                    diagnostics.push(Diagnostic::new(
                        Severity::Error,
                        DiagnosticCode::InvalidValue,
                        path.clone(),
                        "too many entries (maximum 256); the excess is ignored",
                    ));
                }
                let mut list = Vec::with_capacity(items.len().min(MAX_RESOURCES_PER_KIND));
                for (index, item) in items.iter().take(MAX_RESOURCES_PER_KIND).enumerate() {
                    match item {
                        Value::String(entry) if entry.len() <= MAX_RESOURCE_LEN => {
                            list.push(entry.clone());
                        }
                        _ => diagnostics.push(Diagnostic::new(
                            Severity::Error,
                            DiagnosticCode::InvalidValue,
                            format!("{path}[{index}]"),
                            "must be a string of at most 1024 bytes; entry ignored",
                        )),
                    }
                }
                if !list.is_empty() {
                    resources.insert(kind, list);
                }
            }
        }
        Some(_) => return Err(schema_error("resources", "must be a table")),
    }

    let mut channels = BTreeMap::new();
    match root.get("channels") {
        None => {}
        Some(Value::Table(table)) => {
            if table.len() > MAX_CHANNELS {
                return Err(schema_error("channels", "too many channels (maximum 32)"));
            }
            for (name, value) in table {
                let path = format!("channels.{name}");
                if !valid_channel_name(name) {
                    diagnostics.push(Diagnostic::new(
                        Severity::Error,
                        DiagnosticCode::InvalidValue,
                        path,
                        "channel names use 1-64 ASCII letters, digits, `_` or `-`",
                    ));
                    continue;
                }
                let Value::Table(fields) = value else {
                    diagnostics.push(Diagnostic::new(
                        Severity::Error,
                        DiagnosticCode::InvalidValue,
                        path,
                        "channel must be a table",
                    ));
                    continue;
                };
                warn_unknown(
                    fields,
                    &["type", "bitrate", "data_bitrate", "dbc"],
                    &path,
                    &mut diagnostics,
                );
                if let Some(channel) = parse_channel(fields, &path, &mut diagnostics) {
                    channels.insert(name.clone(), channel);
                }
            }
        }
        Some(_) => return Err(schema_error("channels", "must be a table")),
    }

    let dbc_assignments = parse_dbc_assignments(
        root.get("channels"),
        resources
            .get(&ResourceKind::Dbc)
            .map_or(&[][..], Vec::as_slice),
        &channels,
        &mut diagnostics,
    );
    let plugins = crate::plugin_requirements::parse(root.get("plugins"), &mut diagnostics)?;
    if root.contains_key("workspace") {
        return Err(schema_error(
            "workspace",
            "obsolete inline prototype layout; recreate it as separate page files",
        ));
    }
    let workspace = None;
    Ok((
        ProjectDefinition {
            discovery: crate::discovery::Discovery::parse(&root)?,
            name,
            resources,
            channels,
            dbc_assignments,
            plugins,
            workspace,
        },
        diagnostics,
    ))
}

/// Parses explicit per-channel priority lists. Invalid entries are
/// diagnosed and never interpreted as an implicit all-channel assignment.
fn parse_dbc_assignments(
    value: Option<&Value>,
    dbcs: &[String],
    channels: &BTreeMap<String, ChannelDefinition>,
    out: &mut Vec<Diagnostic>,
) -> BTreeMap<String, Vec<String>> {
    let mut assignments = BTreeMap::new();
    let Some(table) = value.and_then(Value::as_table) else {
        return assignments;
    };
    for name in channels.keys() {
        let Some(value) = table.get(name).and_then(|fields| fields.get("dbc")) else {
            continue;
        };
        let path = format!("channels.{name}.dbc");
        let Some(items) = value.as_array() else {
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidValue,
                path,
                "must be an ordered array of DBC references",
            ));
            continue;
        };
        if items.len() > MAX_RESOURCES_PER_KIND {
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidValue,
                path,
                "too many DBC assignments",
            ));
            continue;
        }
        let mut entries = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if let Some(entry) = item.as_str() {
                if dbcs.iter().any(|dbc| dbc == entry) && !entries.iter().any(|old| old == entry) {
                    entries.push(entry.to_owned());
                    continue;
                }
            }
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidValue,
                format!("{path}[{index}]"),
                "unknown, duplicate or invalid DBC reference; entry ignored",
            ));
        }
        if !entries.is_empty() {
            assignments.insert(name.clone(), entries);
        }
    }
    assignments
}

fn rate(fields: &Table, key: &str, path: &str, out: &mut Vec<Diagnostic>) -> Option<Option<u32>> {
    let field_path = format!("{path}.{key}");
    match fields.get(key) {
        None => Some(None),
        Some(Value::Integer(value)) => match u32::try_from(*value) {
            Ok(value) => Some(Some(value)),
            Err(_) => {
                out.push(Diagnostic::new(
                    Severity::Error,
                    DiagnosticCode::InvalidBitrate,
                    field_path,
                    "bitrate is out of range",
                ));
                None
            }
        },
        Some(_) => {
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidValue,
                field_path,
                "must be an integer (bit/s)",
            ));
            None
        }
    }
}

fn parse_channel(
    fields: &Table,
    path: &str,
    out: &mut Vec<Diagnostic>,
) -> Option<ChannelDefinition> {
    let kind = match fields.get("type") {
        Some(Value::String(kind)) if kind == "can" => ChannelKind::Can,
        Some(Value::String(kind)) if kind == "canfd" => ChannelKind::CanFd,
        Some(Value::String(kind)) => {
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::UnsupportedChannelType,
                format!("{path}.type"),
                format!("channel type `{kind}` is not supported (use `can` or `canfd`)"),
            ));
            return None;
        }
        _ => {
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidValue,
                format!("{path}.type"),
                "required string key is missing or not a string",
            ));
            return None;
        }
    };
    let bitrate_path = format!("{path}.bitrate");
    let bitrate = match rate(fields, "bitrate", path, out)? {
        Some(bitrate) if NOMINAL_BITRATE_RANGE.contains(&bitrate) => bitrate,
        Some(_) => {
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidBitrate,
                bitrate_path,
                "bitrate must be within 10000..=1000000 bit/s",
            ));
            return None;
        }
        None => {
            out.push(Diagnostic::new(
                Severity::Error,
                DiagnosticCode::InvalidValue,
                bitrate_path,
                "required key is missing",
            ));
            return None;
        }
    };
    let data_path = format!("{path}.data_bitrate");
    let data_bitrate = rate(fields, "data_bitrate", path, out)?;
    if let Some(message) = data_bitrate_problem(kind, bitrate, data_bitrate) {
        out.push(Diagnostic::new(
            Severity::Error,
            DiagnosticCode::InvalidBitrate,
            data_path,
            message,
        ));
        return None;
    }
    Some(ChannelDefinition {
        kind,
        bitrate,
        data_bitrate,
    })
}

#[cfg(test)]
mod channel_validation_tests {
    use super::*;

    #[test]
    fn typed_validation_matches_portable_parser() {
        for kind in [ChannelKind::Can, ChannelKind::CanFd] {
            for bitrate in [0, 10_000, 500_000, 1_000_000, 1_000_001] {
                for data_bitrate in [
                    None,
                    Some(0),
                    Some(10_000),
                    Some(2_000_000),
                    Some(12_000_001),
                ] {
                    let channels = BTreeMap::from([(
                        "Bus".into(),
                        ChannelDefinition {
                            kind,
                            bitrate,
                            data_bitrate,
                        },
                    )]);
                    let text =
                        ProjectDefinition::new("ecu".into(), BTreeMap::new(), channels.clone())
                            .to_toml_string();
                    let (parsed, diagnostics) = parse_definition(&text).unwrap();
                    assert_eq!(
                        validate_channel_definitions(&channels).is_ok(),
                        diagnostics.is_empty() && parsed.channels == channels
                    );
                }
            }
        }
        assert!(!valid_channel_name(""));
        assert!(!valid_channel_name("bad name"));
        assert!(!valid_channel_name(&"a".repeat(MAX_CHANNEL_NAME_LEN + 1)));
        assert!(valid_channel_name("CAN_FD-2"));
    }
}
