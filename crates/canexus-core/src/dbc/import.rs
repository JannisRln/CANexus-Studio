//! Bounded read-only import of the integer subset of DBC text.
//!
//! The parser consumes caller-owned UTF-8 text and performs no filesystem access.
//! It accepts `BO_`, `SG_` and `SIG_VALTYPE_` declarations. Other DBC directives
//! are ignored because they do not change the supported integer layout.

use std::collections::{HashMap, HashSet};

use crate::{
    can::CanId,
    dbc::{
        signal::{DbcByteOrder, DbcPhysicalConversion, DbcSignalLayout, DbcSignedness},
        DbcSource, DbcSourceId,
    },
};

/// One imported signal with exact integer geometry and physical scaling.
#[derive(Clone, Debug, PartialEq)]
pub struct DbcSignal {
    /// Signal name as declared in the DBC file.
    pub name: String,
    /// Bit layout used to extract the raw integer.
    pub layout: DbcSignalLayout,
    /// Conversion from the raw integer to the physical value.
    pub conversion: DbcPhysicalConversion,
    /// Unit string from the DBC declaration.
    pub unit: String,
}

/// One DBC message and its supported plain integer signals.
#[derive(Clone, Debug, PartialEq)]
pub struct DbcMessage {
    /// Message name as declared in the DBC file.
    pub name: String,
    /// Declared payload length in bytes.
    pub length: u8,
    /// Signals in source-file order.
    pub signals: Vec<DbcSignal>,
}

/// DBC import error with one-based source line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DbcImportError {
    /// One-based line number where the invalid declaration begins.
    pub line: usize,
    /// Reason the supported declaration could not be imported.
    pub kind: DbcImportErrorKind,
}

/// Why a DBC declaration was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbcImportErrorKind {
    /// A message or signal declaration appeared before a message.
    MissingMessage,
    /// Message syntax, identifier, or declared payload length is invalid.
    InvalidMessage,
    /// Signal declaration syntax or a required value is invalid.
    InvalidSignal,
    /// The frame contains the same CAN identifier more than once.
    DuplicateMessage,
    /// The message contains a duplicate signal name.
    DuplicateSignal,
    /// Signal geometry exceeds the message's declared payload length.
    SignalOutOfMessage,
    /// Multiplexed signals require a separate decoder.
    MultiplexedSignal,
    /// The declaration explicitly identifies a floating-point signal.
    NonIntegerSignal,
    /// A quoted field is not terminated.
    UnterminatedString,
}

#[derive(Debug)]
struct PendingMessage {
    id: CanId,
    message: DbcMessage,
    names: HashSet<String>,
}

/// Parses a DBC text resource into an indexed, read-only message catalog.
///
/// Supported declarations are `BO_`, `SG_`, and `SIG_VALTYPE_`. Signal
/// geometry must describe a 1–64 bit integer that fits both the 64-byte CAN FD
/// limit and the message's declared DLC. Only DBC integer byte orders, signed
/// and unsigned values, finite factor/offset scaling and a quoted unit are
/// imported. Multiplexing and explicit float encodings return typed errors.
///
/// Full-line `//` comments and unrelated directives are ignored. No message
/// content is read from a path and no expression, variable or external resource
/// is expanded.
pub fn parse_dbc_source(
    id: DbcSourceId,
    enabled: bool,
    text: &str,
) -> Result<DbcSource<DbcMessage>, DbcImportError> {
    let mut messages: Vec<PendingMessage> = Vec::new();
    let mut positions = HashMap::new();
    let mut float_signals = Vec::new();
    let mut in_comment = false;

    for (line_index, raw_line) in text.lines().enumerate() {
        let line = line_index + 1;
        let trimmed = raw_line.trim();
        if in_comment {
            if comment_ends(raw_line) {
                in_comment = false;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if ["CM_ BO_", "CM_ SG_", "CM_ EV_", "CM_ BU_"]
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
        {
            in_comment = !comment_ends(raw_line);
            continue;
        }
        if directive(trimmed, "BO_") {
            let (can_id, name, length) = parse_message_header(trimmed).ok_or(DbcImportError {
                line,
                kind: DbcImportErrorKind::InvalidMessage,
            })?;
            if positions.contains_key(&can_id) {
                return Err(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::DuplicateMessage,
                });
            }
            positions.insert(can_id, messages.len());
            messages.push(PendingMessage {
                id: can_id,
                message: DbcMessage {
                    name: name.to_owned(),
                    length,
                    signals: Vec::new(),
                },
                names: HashSet::new(),
            });
            continue;
        }
        if directive(trimmed, "SG_") {
            let Some(current) = messages.last_mut() else {
                return Err(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::MissingMessage,
                });
            };
            let (signal, multiplexed) = parse_signal(trimmed, current.message.length)
                .map_err(|kind| DbcImportError { line, kind })?;
            if multiplexed {
                return Err(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::MultiplexedSignal,
                });
            }
            if !current.names.insert(signal.name.clone()) {
                return Err(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::DuplicateSignal,
                });
            }
            current.message.signals.push(signal);
            continue;
        }
        if directive(trimmed, "SIG_VALTYPE_") {
            let (message_id, signal_name, value_type) =
                parse_value_type(trimmed).ok_or(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::InvalidSignal,
                })?;
            if value_type != 0 {
                let can_id = decode_dbc_id(message_id).ok_or(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::InvalidMessage,
                })?;
                float_signals.push((can_id, signal_name.to_owned(), line));
            }
        }
    }

    for (can_id, signal_name, line) in float_signals {
        let Some(index) = positions.get(&can_id).copied() else {
            continue;
        };
        if messages[index]
            .message
            .signals
            .iter()
            .any(|signal| signal.name == signal_name)
        {
            return Err(DbcImportError {
                line,
                kind: DbcImportErrorKind::NonIntegerSignal,
            });
        }
    }

    let definitions = messages
        .into_iter()
        .map(|pending| (pending.id, pending.message))
        .collect::<Vec<_>>();
    DbcSource::new(id, enabled, definitions).map_err(|_| DbcImportError {
        line: 1,
        kind: DbcImportErrorKind::DuplicateMessage,
    })
}

fn parse_message_header(line: &str) -> Option<(CanId, &str, u8)> {
    let mut fields = line.split_whitespace();
    if fields.next()? != "BO_" {
        return None;
    }
    let encoded_id = fields.next()?.parse::<u32>().ok()?;
    let name = fields.next()?.strip_suffix(':')?;
    if name.is_empty() {
        return None;
    }
    let length = fields.next()?.parse::<u8>().ok()?;
    if length > 64 {
        return None;
    }

    // DBC reserves bit 31 to mark extended CAN identifiers.
    let can_id = decode_dbc_id(encoded_id)?;
    Some((can_id, name, length))
}

fn decode_dbc_id(encoded_id: u32) -> Option<CanId> {
    let extended = encoded_id & 0x8000_0000 != 0;
    let raw_id = encoded_id & 0x7fff_ffff;
    if extended {
        CanId::extended(raw_id)
    } else {
        CanId::standard(u16::try_from(raw_id).ok()?)
    }
}

fn parse_signal(line: &str, message_length: u8) -> Result<(DbcSignal, bool), DbcImportErrorKind> {
    let fields = tokenize(line)?;
    if fields.first().map(String::as_str) != Some("SG_") {
        return Err(DbcImportErrorKind::InvalidSignal);
    }
    let name = fields.get(1).ok_or(DbcImportErrorKind::InvalidSignal)?;
    if name.ends_with(':') || name.is_empty() {
        return Err(DbcImportErrorKind::InvalidSignal);
    }

    let mut geometry_index = 2;
    let marker = fields
        .get(geometry_index)
        .ok_or(DbcImportErrorKind::InvalidSignal)?;
    let multiplexed = marker != ":" && !marker.starts_with(':');
    if multiplexed && marker != "M" && !marker.starts_with('m') {
        return Err(DbcImportErrorKind::InvalidSignal);
    }
    if multiplexed {
        geometry_index += 1;
    }
    let geometry_token = fields
        .get(geometry_index)
        .ok_or(DbcImportErrorKind::InvalidSignal)?;
    let geometry = if geometry_token == ":" {
        geometry_index += 1;
        fields
            .get(geometry_index)
            .map(String::as_str)
            .ok_or(DbcImportErrorKind::InvalidSignal)?
    } else {
        geometry_token
            .strip_prefix(':')
            .filter(|value| !value.is_empty())
            .ok_or(DbcImportErrorKind::InvalidSignal)?
    };

    let (start_bit, bit_length, byte_order, signedness) =
        parse_geometry(geometry).ok_or(DbcImportErrorKind::InvalidSignal)?;
    let scale = fields.get(geometry_index + 1).map(String::as_str);
    let (factor, offset) = parse_scale(scale).ok_or(DbcImportErrorKind::InvalidSignal)?;
    let unit_index = geometry_index + 3;
    let unit = fields
        .get(unit_index)
        .filter(|value| value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
        .ok_or(DbcImportErrorKind::InvalidSignal)?;

    // A token between the signal name and ':' denotes a multiplexor marker.
    let layout = DbcSignalLayout::new(start_bit, bit_length, byte_order, signedness)
        .map_err(|_| DbcImportErrorKind::InvalidSignal)?;
    if layout.required_bytes() > message_length {
        return Err(DbcImportErrorKind::SignalOutOfMessage);
    }
    let conversion = DbcPhysicalConversion::new(factor, offset)
        .map_err(|_| DbcImportErrorKind::InvalidSignal)?;

    Ok((
        DbcSignal {
            name: name.to_owned(),
            layout,
            conversion,
            unit: unit[1..unit.len() - 1].to_owned(),
        },
        multiplexed,
    ))
}

fn parse_geometry(value: &str) -> Option<(u16, u8, DbcByteOrder, DbcSignedness)> {
    let (start, remaining) = value.split_once('|')?;
    let (width, order_sign) = remaining.split_once('@')?;
    let (order, sign) = if let Some(sign) = order_sign.strip_prefix('1') {
        ("1", sign)
    } else {
        ("0", order_sign.strip_prefix('0')?)
    };
    let start = start.parse().ok()?;
    let width = width.parse().ok()?;
    let order = match order {
        "1" => DbcByteOrder::Intel,
        "0" => DbcByteOrder::Motorola,
        _ => return None,
    };
    let sign = match sign {
        "+" => DbcSignedness::Unsigned,
        "-" => DbcSignedness::Signed,
        _ => return None,
    };
    Some((start, width, order, sign))
}

fn parse_scale(value: Option<&str>) -> Option<(f64, f64)> {
    let value = value?;
    let inner = value.strip_prefix('(')?.strip_suffix(')')?;
    let (factor, offset) = inner.split_once(',')?;
    let factor = factor.parse::<f64>().ok()?;
    let offset = offset.parse::<f64>().ok()?;
    if !factor.is_finite() || !offset.is_finite() {
        return None;
    }
    Some((factor, offset))
}

fn parse_value_type(line: &str) -> Option<(u32, &str, u8)> {
    let mut fields = line.split_whitespace();
    if fields.next()? != "SIG_VALTYPE_" {
        return None;
    }
    let message_id = fields.next()?.parse::<u32>().ok()?;
    let signal_name = fields.next()?;
    let value_token = fields.next()?;
    let value_type = if value_token == ":" {
        fields.next()?.strip_suffix(';')?.parse::<u8>().ok()?
    } else {
        value_token
            .strip_prefix(':')?
            .strip_suffix(';')?
            .parse::<u8>()
            .ok()?
    };
    Some((message_id, signal_name, value_type))
}

fn directive(line: &str, name: &str) -> bool {
    line.split_whitespace().next() == Some(name)
}

fn comment_ends(line: &str) -> bool {
    let mut quoted = false;
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            escaped = false;
        } else if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if character == ';' && !quoted {
            return true;
        }
    }
    false
}

fn tokenize(line: &str) -> Result<Vec<String>, DbcImportErrorKind> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            token.push(character);
            escaped = false;
        } else if in_quotes && character == '\\' {
            token.push(character);
            escaped = true;
        } else if character == '"' {
            token.push(character);
            in_quotes = !in_quotes;
        } else if character.is_whitespace() && !in_quotes {
            if !token.is_empty() {
                tokens.push(std::mem::take(&mut token));
            }
        } else {
            token.push(character);
        }
    }
    if in_quotes {
        return Err(DbcImportErrorKind::UnterminatedString);
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    Ok(tokens)
}
