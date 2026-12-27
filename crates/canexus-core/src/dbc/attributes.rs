//! Typed DBC attributes: `BA_DEF_`, `BA_DEF_DEF_` and `BA_` (DEV-011).
//!
//! Definitions of every object scope are type checked; values are retained
//! for messages (`BO_`) only, apart from the start value of a signal
//! ([`super::import::DbcSignal::start_value`]). Message values hold explicit assignments; a
//! definition's default applies when a message has none (see
//! [`super::import::DbcImport::message_attribute`]), so memory scales with the
//! statements in the file, not with messages times definitions.
//!
//! Attribute statements never abort an import: a malformed, undefined,
//! mistyped or out-of-range attribute is skipped with a warning, because
//! attributes do not change the signal layout. Relation attributes
//! (`BA_DEF_REL_`, `BA_REL_`, `BA_DEF_DEF_REL_`) are ignored.

use std::time::Duration;

use crate::can::CanId;

/// Maximum attribute definitions in one resource; further ones are skipped.
pub const MAX_ATTRIBUTE_DEFINITIONS: usize = 1_024;
/// Maximum values of one `ENUM` definition.
pub const MAX_ENUM_VALUES: usize = 1_024;
/// Maximum bytes of an attribute name, enum label or string value.
pub const MAX_ATTRIBUTE_TEXT_BYTES: usize = 1_024;
/// Longest accepted `GenMsgCycleTime` (one hour), in milliseconds.
pub const MAX_CYCLE_TIME_MS: i64 = 3_600_000;

/// Name of the conventional message cycle-time attribute (milliseconds).
pub const CYCLE_TIME_ATTRIBUTE: &str = "GenMsgCycleTime";
/// Name of the conventional signal start-value attribute (raw value).
pub const START_VALUE_ATTRIBUTE: &str = "GenSigStartValue";
/// Name of the conventional message frame-format attribute.
pub const FRAME_FORMAT_ATTRIBUTE: &str = "VFrameFormat";
/// Name of the conventional network protocol attribute.
pub const PROTOCOL_ATTRIBUTE: &str = "ProtocolType";

/// Object kind an attribute definition applies to.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum DbcAttributeScope {
    /// The whole database (no object keyword).
    Network,
    /// Nodes (`BU_`).
    Node,
    /// Messages (`BO_`).
    Message,
    /// Signals (`SG_`).
    Signal,
    /// Environment variables (`EV_`).
    EnvironmentVariable,
}

/// Value type and bounds of an attribute definition.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum DbcAttributeKind {
    /// `INT min max`; both zero means unbounded.
    Int {
        /// Inclusive minimum.
        min: i64,
        /// Inclusive maximum.
        max: i64,
    },
    /// `HEX min max`; both zero means unbounded.
    Hex {
        /// Inclusive minimum.
        min: i64,
        /// Inclusive maximum.
        max: i64,
    },
    /// `FLOAT min max`; both zero means unbounded.
    Float {
        /// Inclusive minimum.
        min: f64,
        /// Inclusive maximum.
        max: f64,
    },
    /// `STRING`.
    String,
    /// `ENUM "a","b",...`.
    Enum(Vec<String>),
}

/// A type-checked attribute value.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum DbcAttributeValue {
    /// `INT` or `HEX` value.
    Int(i64),
    /// `FLOAT` value (finite).
    Float(f64),
    /// `STRING` value with escapes resolved.
    Text(String),
    /// `ENUM` value.
    Enum {
        /// Zero-based index into the definition's labels.
        index: usize,
        /// The label at `index`.
        label: String,
    },
}

/// One `BA_DEF_` definition with its optional `BA_DEF_DEF_` default.
#[derive(Clone, Debug, PartialEq)]
pub struct DbcAttributeDefinition {
    /// Attribute name.
    pub name: String,
    /// Object kind the attribute applies to.
    pub scope: DbcAttributeScope,
    /// Value type and bounds.
    pub kind: DbcAttributeKind,
    /// Type-checked default, if declared and valid.
    pub default: Option<DbcAttributeValue>,
    /// One-based line of the definition.
    pub line: usize,
}

/// What went wrong with an attribute statement (reported as a warning).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AttributeIssue {
    /// Malformed statement, unknown type or value outside the definition.
    Invalid,
    /// The value names an undefined attribute or one of another scope.
    Undefined,
    /// The assignment targets an undeclared message.
    UnknownTarget,
    /// A definition, default or assignment repeats an earlier one.
    Duplicate,
    /// A bound was exceeded.
    Limit,
}

/// A parsed statement before definitions and messages are resolved.
#[derive(Debug)]
pub(crate) enum AttributeStatement {
    Definition {
        scope: DbcAttributeScope,
        name: String,
        kind: DbcAttributeKind,
    },
    Default {
        name: String,
        value: String,
    },
    /// A message or signal assignment; other scopes are validated by name only.
    Assignment {
        name: String,
        scope: DbcAttributeScope,
        message: Option<CanId>,
        /// Signal name of a signal assignment; its `message` is `None` when
        /// the identifier is not valid.
        signal: Option<String>,
        value: String,
    },
    /// Relation attributes are outside the model.
    Ignored,
}

/// Parses one complete attribute statement (tokens before the semicolon).
pub(crate) fn parse_statement(
    tokens: &[String],
    decode_id: impl Fn(u32) -> Option<CanId>,
) -> Result<AttributeStatement, AttributeIssue> {
    let Some(keyword) = tokens.first() else {
        return Err(AttributeIssue::Invalid);
    };
    match keyword.as_str() {
        "BA_DEF_REL_" | "BA_REL_" | "BA_DEF_DEF_REL_" => Ok(AttributeStatement::Ignored),
        "BA_DEF_" => {
            let (scope, rest) = scope_prefix(&tokens[1..]);
            let (name, rest) = rest.split_first().ok_or(AttributeIssue::Invalid)?;
            let name = text(name)?;
            let kind = parse_kind(rest)?;
            Ok(AttributeStatement::Definition { scope, name, kind })
        }
        "BA_DEF_DEF_" => {
            let [name, value @ ..] = &tokens[1..] else {
                return Err(AttributeIssue::Invalid);
            };
            Ok(AttributeStatement::Default {
                name: text(name)?,
                value: single(value)?,
            })
        }
        "BA_" => {
            let (name, rest) = tokens[1..].split_first().ok_or(AttributeIssue::Invalid)?;
            let name = text(name)?;
            let (scope, rest) = scope_prefix(rest);
            let mut signal = None;
            let (message, rest) = match scope {
                DbcAttributeScope::Network => (None, rest),
                DbcAttributeScope::Message => {
                    let (id, rest) = rest.split_first().ok_or(AttributeIssue::Invalid)?;
                    let packed = id.parse::<u32>().map_err(|_| AttributeIssue::Invalid)?;
                    (
                        Some(decode_id(packed).ok_or(AttributeIssue::Invalid)?),
                        rest,
                    )
                }
                DbcAttributeScope::Signal => {
                    let [id, name, rest @ ..] = rest else {
                        return Err(AttributeIssue::Invalid);
                    };
                    signal = Some(name.clone());
                    (id.parse().ok().and_then(&decode_id), rest)
                }
                _ => (None, rest.get(1..).ok_or(AttributeIssue::Invalid)?),
            };
            Ok(AttributeStatement::Assignment {
                name,
                scope,
                message,
                signal,
                value: single(rest)?,
            })
        }
        _ => Err(AttributeIssue::Invalid),
    }
}

fn scope_prefix(tokens: &[String]) -> (DbcAttributeScope, &[String]) {
    let scope = match tokens.first().map(String::as_str) {
        Some("BU_") => DbcAttributeScope::Node,
        Some("BO_") => DbcAttributeScope::Message,
        Some("SG_") => DbcAttributeScope::Signal,
        Some("EV_") => DbcAttributeScope::EnvironmentVariable,
        _ => return (DbcAttributeScope::Network, tokens),
    };
    (scope, &tokens[1..])
}

fn single(tokens: &[String]) -> Result<String, AttributeIssue> {
    match tokens {
        [value] if value.len() <= MAX_ATTRIBUTE_TEXT_BYTES + 2 => Ok(value.clone()),
        [_] => Err(AttributeIssue::Limit),
        _ => Err(AttributeIssue::Invalid),
    }
}

fn text(token: &str) -> Result<String, AttributeIssue> {
    let value = super::import::unquote(token).ok_or(AttributeIssue::Invalid)?;
    if value.is_empty() {
        return Err(AttributeIssue::Invalid);
    }
    if value.len() > MAX_ATTRIBUTE_TEXT_BYTES {
        return Err(AttributeIssue::Limit);
    }
    Ok(value)
}

fn parse_kind(tokens: &[String]) -> Result<DbcAttributeKind, AttributeIssue> {
    let (kind, rest) = tokens.split_first().ok_or(AttributeIssue::Invalid)?;
    let int_bounds = |rest: &[String]| -> Result<(i64, i64), AttributeIssue> {
        let [min, max] = rest else {
            return Err(AttributeIssue::Invalid);
        };
        let min = parse_int(min).ok_or(AttributeIssue::Invalid)?;
        let max = parse_int(max).ok_or(AttributeIssue::Invalid)?;
        if min > max {
            return Err(AttributeIssue::Invalid);
        }
        Ok((min, max))
    };
    match kind.as_str() {
        "INT" => int_bounds(rest).map(|(min, max)| DbcAttributeKind::Int { min, max }),
        "HEX" => int_bounds(rest).map(|(min, max)| DbcAttributeKind::Hex { min, max }),
        "FLOAT" => {
            let [min, max] = rest else {
                return Err(AttributeIssue::Invalid);
            };
            let min = parse_float(min).ok_or(AttributeIssue::Invalid)?;
            let max = parse_float(max).ok_or(AttributeIssue::Invalid)?;
            if min > max {
                return Err(AttributeIssue::Invalid);
            }
            Ok(DbcAttributeKind::Float { min, max })
        }
        "STRING" if rest.is_empty() => Ok(DbcAttributeKind::String),
        "ENUM" => parse_enum(&rest.concat()).map(DbcAttributeKind::Enum),
        _ => Err(AttributeIssue::Invalid),
    }
}

/// Parses `"a","b",...` (whitespace already removed outside quotes).
fn parse_enum(joined: &str) -> Result<Vec<String>, AttributeIssue> {
    let mut labels = Vec::new();
    let mut rest = joined;
    while !rest.is_empty() {
        let end = closing_quote(rest).ok_or(AttributeIssue::Invalid)?;
        let label = text_allow_empty(&rest[..=end])?;
        if labels.len() >= MAX_ENUM_VALUES {
            return Err(AttributeIssue::Limit);
        }
        labels.push(label);
        rest = &rest[end + 1..];
        if let Some(next) = rest.strip_prefix(',') {
            if next.is_empty() {
                return Err(AttributeIssue::Invalid);
            }
            rest = next;
        } else if !rest.is_empty() {
            return Err(AttributeIssue::Invalid);
        }
    }
    if labels.is_empty() {
        return Err(AttributeIssue::Invalid);
    }
    Ok(labels)
}

/// Index of the quote closing a quoted token that starts at index 0.
fn closing_quote(value: &str) -> Option<usize> {
    if !value.starts_with('"') {
        return None;
    }
    let mut escaped = false;
    for (index, character) in value.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            return Some(index);
        }
    }
    None
}

fn text_allow_empty(token: &str) -> Result<String, AttributeIssue> {
    let value = super::import::unquote(token).ok_or(AttributeIssue::Invalid)?;
    if value.len() > MAX_ATTRIBUTE_TEXT_BYTES {
        return Err(AttributeIssue::Limit);
    }
    Ok(value)
}

fn parse_int(token: &str) -> Option<i64> {
    if let Some(hex) = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16).ok();
    }
    token.parse().ok()
}

fn parse_float(token: &str) -> Option<f64> {
    token.parse::<f64>().ok().filter(|value| value.is_finite())
}

/// Whether an `ENUM` default is the empty string without such a label.
///
/// Vector tools write this when no default was chosen. It leaves the
/// attribute without a default and is not a fault of the file.
pub(crate) fn is_unset_enum_default(kind: &DbcAttributeKind, raw: &str) -> bool {
    matches!(kind, DbcAttributeKind::Enum(labels)
        if raw == "\"\"" && !labels.iter().any(String::is_empty))
}

/// Type checks a raw value token against a definition.
pub(crate) fn check_value(
    kind: &DbcAttributeKind,
    raw: &str,
) -> Result<DbcAttributeValue, AttributeIssue> {
    match kind {
        DbcAttributeKind::Int { min, max } | DbcAttributeKind::Hex { min, max } => {
            // Integer attributes are sometimes written with a fraction of zero.
            let value = parse_int(raw)
                .or_else(|| {
                    parse_float(raw)
                        .filter(|value| value.fract() == 0.0 && value.abs() < 9.0e15)
                        .map(|value| value as i64)
                })
                .ok_or(AttributeIssue::Invalid)?;
            if (*min != 0 || *max != 0) && !(*min..=*max).contains(&value) {
                return Err(AttributeIssue::Invalid);
            }
            Ok(DbcAttributeValue::Int(value))
        }
        DbcAttributeKind::Float { min, max } => {
            let value = parse_float(raw).ok_or(AttributeIssue::Invalid)?;
            if (*min != 0.0 || *max != 0.0) && !(*min..=*max).contains(&value) {
                return Err(AttributeIssue::Invalid);
            }
            Ok(DbcAttributeValue::Float(value))
        }
        DbcAttributeKind::String => Ok(DbcAttributeValue::Text(text_allow_empty(raw)?)),
        DbcAttributeKind::Enum(labels) => {
            let index = if raw.starts_with('"') {
                let label = text_allow_empty(raw)?;
                labels
                    .iter()
                    .position(|candidate| *candidate == label)
                    .ok_or(AttributeIssue::Invalid)?
            } else {
                raw.parse::<usize>()
                    .ok()
                    .filter(|index| *index < labels.len())
                    .ok_or(AttributeIssue::Invalid)?
            };
            Ok(DbcAttributeValue::Enum {
                index,
                label: labels[index].clone(),
            })
        }
    }
}

/// Whether `VFrameFormat` or, for a message without one, `ProtocolType`
/// declares a J1939 parameter group. The message attribute decides alone, so
/// a J1939 network may still contain proprietary 29-bit messages.
#[must_use]
pub fn declares_j1939(
    frame_format: Option<&DbcAttributeValue>,
    protocol: Option<&DbcAttributeValue>,
) -> bool {
    let is = |value: &DbcAttributeValue, wanted: &str| match value {
        DbcAttributeValue::Text(text) | DbcAttributeValue::Enum { label: text, .. } => {
            text.eq_ignore_ascii_case(wanted)
        }
        _ => false,
    };
    match frame_format {
        Some(format) => is(format, "J1939PG"),
        None => protocol.is_some_and(|protocol| is(protocol, "J1939")),
    }
}

/// Raw number of a `GenSigStartValue` value.
pub(crate) fn start_value(value: &DbcAttributeValue) -> Option<f64> {
    match value {
        DbcAttributeValue::Int(raw) => Some(*raw as f64),
        DbcAttributeValue::Float(raw) => Some(*raw),
        _ => None,
    }
}

/// Interprets a `GenMsgCycleTime` value: a positive integer number of
/// milliseconds up to [`MAX_CYCLE_TIME_MS`]; zero means "not cyclic".
#[must_use]
pub fn cycle_time(value: &DbcAttributeValue) -> Option<Duration> {
    match value {
        DbcAttributeValue::Int(ms) if (1..=MAX_CYCLE_TIME_MS).contains(ms) => {
            Some(Duration::from_millis(ms.unsigned_abs()))
        }
        _ => None,
    }
}
