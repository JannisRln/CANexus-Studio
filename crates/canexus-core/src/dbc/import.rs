//! Read-only import of DBC text: integer and float signals, multiplexing,
//! value tables and per-message diagnostics.
//!
//! The parser consumes caller-owned UTF-8 text and performs no filesystem access.
//! It accepts `BO_`, `SG_`, `SIG_VALTYPE_`, `VAL_`, `VAL_TABLE_` and
//! `SG_MUL_VAL_` declarations, retains message/signal descriptions from
//! `CM_` and type-checked message attributes from `BA_DEF_`, `BA_DEF_DEF_` and
//! `BA_` (see [`super::attributes`]). Other directives are ignored because they
//! do not change the supported signal layout.
//!
//! A declaration that is malformed, unsupported or in conflict with another one
//! is reported as a [`DbcDiagnostic`] and left out; everything else in the file
//! stays usable (REQ-DBC-004). A signal with an error-severity diagnostic is
//! excluded from the imported message rather than decoded ambiguously. This
//! includes a signal whose value type or multiplexing cannot be read.
//!
//! The import aborts with a typed [`DbcImportError`] only if the rest of the
//! file cannot be read safely: an unterminated string or comment, a signal
//! without a message, a value type or multiplexing of an unknown signal that
//! cannot be read, or an exceeded resource limit. It also fails if every
//! message is invalid.
//!
//! A signal name repeated within a message occurs when long names were cut to
//! 32 characters. The first signal keeps the name; later ones are renamed to
//! `<name>_bit<start bit>` and reported. Statements using the name apply to the
//! first signal.
//!
//! Vector tools store signals that belong to no message in the pseudo message
//! `VECTOR__INDEPENDENT_SIG_MSG`. It never appears on a bus, so it, its signals
//! and statements about them are skipped without a diagnostic.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use sha2::{Digest, Sha256};

use crate::{
    can::CanId,
    dbc::{
        attributes::{
            self, AttributeIssue, AttributeStatement, DbcAttributeDefinition, DbcAttributeScope,
            DbcAttributeValue, CYCLE_TIME_ATTRIBUTE, FRAME_FORMAT_ATTRIBUTE,
            MAX_ATTRIBUTE_DEFINITIONS, PROTOCOL_ATTRIBUTE, START_VALUE_ATTRIBUTE,
        },
        signal::{
            DbcByteOrder, DbcDecodeError, DbcPhysicalConversion, DbcSignalLayout, DbcSignedness,
            DbcValueType, MAX_DBC_PAYLOAD_BYTES,
        },
        DbcSource, DbcSourceId,
    },
};

/// Maximum accepted DBC text size in bytes.
pub const MAX_DBC_TEXT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of messages in one resource.
pub const MAX_MESSAGES: usize = 16_384;
/// Longest supported message in bytes: the longest J1939 transport message.
/// One above 64 bytes never fits one CAN frame.
pub const MAX_MESSAGE_BYTES: u16 = MAX_DBC_PAYLOAD_BYTES;
/// Maximum number of signals in one message (one per bit of a 64-byte frame).
pub const MAX_SIGNALS_PER_MESSAGE: usize = 512;
/// Maximum number of named value tables in one resource.
pub const MAX_VALUE_TABLES: usize = 4_096;
/// Maximum number of entries in one value table.
pub const MAX_VALUE_ENTRIES: usize = 4_096;
/// Maximum length of a value-table label in bytes.
pub const MAX_LABEL_BYTES: usize = 256;
/// Maximum number of `SG_MUL_VAL_` ranges for one signal.
pub const MAX_MULTIPLEX_RANGES: usize = 256;
/// Maximum number of retained diagnostics; further ones set `diagnostics_truncated`.
pub const MAX_DIAGNOSTICS: usize = 1_024;
/// Upper bound on elementary steps spent on overlap analysis per message.
const OVERLAP_WORK_BUDGET: usize = 2_000_000;
const MAX_STATEMENT_BYTES: usize = 1024 * 1024;
/// Packed ID and name of Vector's container for signals without a message.
/// The ID (`0xC0000000`) lies outside the 29-bit range of real identifiers.
const INDEPENDENT_SIGNALS_ID: u32 = 0xc000_0000;
const INDEPENDENT_SIGNALS_NAME: &str = "VECTOR__INDEPENDENT_SIG_MSG";

/// Characters of the Windows-1252 bytes `0x80..=0x9f`; `None` is unassigned.
const WINDOWS_1252_HIGH: [Option<char>; 32] = [
    Some('€'),
    None,
    Some('‚'),
    Some('ƒ'),
    Some('„'),
    Some('…'),
    Some('†'),
    Some('‡'),
    Some('ˆ'),
    Some('‰'),
    Some('Š'),
    Some('‹'),
    Some('Œ'),
    None,
    Some('Ž'),
    None,
    None,
    Some('‘'),
    Some('’'),
    Some('“'),
    Some('”'),
    Some('•'),
    Some('–'),
    Some('—'),
    Some('˜'),
    Some('™'),
    Some('š'),
    Some('›'),
    Some('œ'),
    None,
    Some('ž'),
    Some('Ÿ'),
];

/// Decodes DBC file bytes: UTF-8 if valid, otherwise Windows-1252, the usual
/// encoding of files written by Vector tools.
///
/// The flag is `true` if the bytes are neither; bytes without a Windows-1252
/// character then become U+FFFD and other text may be wrong as well.
#[must_use]
pub fn decode_dbc_text(bytes: Vec<u8>) -> (String, bool) {
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return (text, false),
        Err(error) => error.into_bytes(),
    };
    let mut lossy = false;
    let text = bytes
        .into_iter()
        .map(|byte| match byte {
            0x80..=0x9f => WINDOWS_1252_HIGH[usize::from(byte - 0x80)].unwrap_or_else(|| {
                lossy = true;
                char::REPLACEMENT_CHARACTER
            }),
            _ => char::from(byte),
        })
        .collect();
    (text, lossy)
}

/// One raw-value label from `VAL_` or `VAL_TABLE_`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbcValueEntry {
    /// Raw integer the label describes.
    pub raw: i64,
    /// Text label with DBC string escapes resolved.
    pub label: String,
}

/// Activation rule of a multiplexed signal.
///
/// The signal is active when its multiplexor signal is active and the
/// multiplexor's raw value lies in one of the inclusive `ranges`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbcMultiplexCondition {
    /// Index of the multiplexor within [`DbcMessage::signals`].
    pub multiplexor: usize,
    /// Inclusive raw-value ranges selecting this signal.
    pub ranges: Vec<(u64, u64)>,
}

/// One imported signal with exact geometry, scaling, multiplexing and labels.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct DbcSignal {
    /// Signal name as declared in the DBC file.
    pub name: String,
    /// Bit layout, including integer or float storage type.
    pub layout: DbcSignalLayout,
    /// Conversion from the raw value to the physical value.
    pub conversion: DbcPhysicalConversion,
    /// Unit string from the DBC declaration.
    pub unit: String,
    /// Declared minimum physical value; informational, not enforced.
    pub minimum: f64,
    /// Declared maximum physical value; informational, not enforced.
    pub maximum: f64,
    /// Whether other signals are selected by this signal's value (`M`, `mNNM`).
    pub is_multiplexor: bool,
    /// Activation rule; `None` for signals that are always active.
    pub multiplex: Option<DbcMultiplexCondition>,
    /// Value labels sorted by raw value, without duplicates.
    pub value_table: Vec<DbcValueEntry>,
    /// Physical start value from `GenSigStartValue` (assignment or default).
    /// The attribute holds a raw value; one the signal cannot store, such as
    /// a fraction for an integer signal, is ignored.
    pub start_value: Option<f64>,
}

/// One DBC message and its supported signals.
#[derive(Clone, Debug, PartialEq)]
pub struct DbcMessage {
    /// Message name as declared in the DBC file.
    pub name: String,
    /// Declared payload length in bytes, at most [`MAX_MESSAGE_BYTES`].
    pub length: u16,
    /// Signals in source-file order, excluding those rejected by diagnostics.
    pub signals: Vec<DbcSignal>,
}

/// Hexadecimal digits of a [`DbcMessage::definition_id`].
pub const DEFINITION_DIGITS: usize = 16;

impl DbcMessage {
    /// Short fingerprint of everything that decides which bytes the message is
    /// sent with and what its values mean: length, and for each signal its
    /// name, bits, type, scaling, unit and multiplexing. The order of the
    /// signals, limits, value labels and start values do not count. Saved in
    /// projects, so it must stay stable.
    #[must_use]
    pub fn definition_id(&self) -> String {
        let mut hash = Sha256::new();
        let mut text = |value: &str| {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        };
        text(&self.length.to_string());
        let mut signals: Vec<_> = self.signals.iter().collect();
        signals.sort_by(|a, b| a.name.cmp(&b.name));
        for signal in signals {
            let layout = signal.layout;
            text(&signal.name);
            text(&signal.unit);
            text(match layout.byte_order() {
                DbcByteOrder::Intel => "intel",
                DbcByteOrder::Motorola => "motorola",
            });
            text(match (layout.value_type(), layout.signedness()) {
                (DbcValueType::Integer, DbcSignedness::Unsigned) => "unsigned",
                (DbcValueType::Integer, DbcSignedness::Signed) => "signed",
                (DbcValueType::Float32, _) => "float32",
                (DbcValueType::Float64, _) => "float64",
            });
            text(&format!(
                "{} {} {:x} {:x} {}",
                layout.start_bit(),
                layout.bit_length(),
                signal.conversion.factor().to_bits(),
                signal.conversion.offset().to_bits(),
                signal.is_multiplexor
            ));
            if let Some(condition) = &signal.multiplex {
                text(
                    self.signals
                        .get(condition.multiplexor)
                        .map_or("", |multiplexor| &multiplexor.name),
                );
                for (first, last) in &condition.ranges {
                    text(&format!("{first}-{last}"));
                }
            }
        }
        let digest = hash.finalize();
        let digits = digest.iter().map(|byte| format!("{byte:02x}"));
        digits.take(DEFINITION_DIGITS / 2).collect()
    }
}

/// A named `VAL_TABLE_` definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbcNamedValueTable {
    /// Table name.
    pub name: String,
    /// Entries sorted by raw value, without duplicates.
    pub entries: Vec<DbcValueEntry>,
}

/// Severity of a [`DbcDiagnostic`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DbcSeverity {
    /// The definition is kept but ambiguous or redundant.
    Warning,
    /// The offending signal or directive was excluded from the import.
    Error,
}

/// What a [`DbcDiagnostic`] reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DbcDiagnosticKind {
    /// A message declaration is malformed, or its identifier or length is not
    /// supported; the message and its signals are left out.
    InvalidMessage,
    /// A CAN identifier is declared more than once; the first message wins.
    DuplicateMessage,
    /// A signal declaration is malformed; the signal is left out.
    InvalidSignal,
    /// A signal is wider than 64 bits; it is left out.
    SignalTooWide,
    /// A signal's `SIG_VALTYPE_` is malformed; the signal is left out.
    InvalidValueType,
    /// A signal's `SG_MUL_VAL_` is malformed; the signal is left out.
    InvalidMultiplex,
    /// A `VAL_` or `VAL_TABLE_` is malformed or lacks its semicolon; its labels
    /// are left out.
    InvalidValueTable,
    /// A value label belongs to a raw value that is not supported; it is left
    /// out.
    UnsupportedValue,
    /// Signal geometry exceeds the message's declared payload length.
    SignalOutOfMessage,
    /// A signal name repeats within a message; the signal was renamed to
    /// [`DbcDiagnostic::related_signal`].
    DuplicateSignalName,
    /// Two signals that can be active together share payload bits.
    OverlappingSignals,
    /// A float value type does not match the signal width (32 or 64 bits).
    InvalidFloatLength,
    /// A signal received more than one `SIG_VALTYPE_`.
    ConflictingValueType,
    /// A value-type declaration names no imported message or signal.
    UnknownValueTypeSignal,
    /// A `VAL_` declaration names no imported message or signal.
    UnknownValueTableSignal,
    /// A `SG_MUL_VAL_` declaration names no imported message or signal.
    UnknownMultiplexSignal,
    /// A `SG_MUL_VAL_` multiplexor names no usable signal.
    UnknownMultiplexor,
    /// The named multiplexor is not an integer multiplexor signal.
    InvalidMultiplexor,
    /// A multiplexed signal has no multiplexor to select it.
    MultiplexedWithoutMultiplexor,
    /// A message declares more than one plain `M` multiplexor.
    MultipleMultiplexors,
    /// Multiplexor references form a cycle.
    MultiplexCycle,
    /// `SG_MUL_VAL_` names a signal that is not multiplexed; it is ignored.
    ExtendedMultiplexOnPlainSignal,
    /// More than one `SG_MUL_VAL_` defines the same signal; the first wins.
    DuplicateExtendedMultiplex,
    /// A value table lists the same raw value more than once; the first wins.
    DuplicateValueEntry,
    /// A signal received more than one `VAL_`; the first wins.
    DuplicateSignalValueTable,
    /// A `VAL_TABLE_` name was defined more than once; the first wins.
    DuplicateValueTable,
    /// A value-table, multiplex or comment statement exceeded a limit and was skipped.
    StatementLimitExceeded,
    /// A `VAL_` or `SG_MUL_VAL_` statement carries an invalid packed message ID.
    InvalidMessageId,
    /// A message or signal comment cannot be parsed; its description is omitted.
    InvalidComment,
    /// A comment references an undeclared message or signal.
    UnknownCommentTarget,
    /// More than one comment describes the same declaration; the first wins.
    DuplicateComment,
    /// An attribute statement is malformed, has an unknown type, or its value
    /// does not match the definition; it is skipped.
    InvalidAttribute,
    /// An attribute value names no definition of the target's scope.
    UndefinedAttribute,
    /// An attribute assignment targets an undeclared message.
    UnknownAttributeTarget,
    /// An attribute definition, default or message assignment repeats an
    /// earlier one; the first wins.
    DuplicateAttribute,
}

/// A non-fatal finding bound to one message (REQ-DBC-004).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbcDiagnostic {
    /// One-based line of the declaration that caused the finding.
    pub line: usize,
    /// Message the finding belongs to, or the unresolved referenced ID.
    pub message: Option<CanId>,
    /// Primary signal, or table name for table diagnostics.
    pub signal: Option<String>,
    /// Second signal involved, e.g. the other side of an overlap.
    pub related_signal: Option<String>,
    /// How serious the finding is.
    pub severity: DbcSeverity,
    /// Finding category.
    pub kind: DbcDiagnosticKind,
}

/// Source location and optional description of a declared signal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbcSignalMetadata {
    /// One-based line of the signal declaration.
    pub line: usize,
    /// Description from the first valid `CM_ SG_` declaration.
    pub description: Option<String>,
}

/// Source location, optional descriptions and attributes of a declared message.
#[derive(Clone, Debug, PartialEq)]
pub struct DbcMessageMetadata {
    /// One-based line of the message declaration.
    pub line: usize,
    /// Description from the first valid `CM_ BO_` declaration.
    pub description: Option<String>,
    /// Signal metadata indexed by its exact declared name, including signals
    /// rejected by semantic diagnostics.
    pub signals: HashMap<String, DbcSignalMetadata>,
    /// Explicit `BA_ ... BO_` assignments, type-checked against their
    /// definitions. Defaults are not copied here; use
    /// [`DbcImport::message_attribute`] to resolve them.
    pub attributes: BTreeMap<String, DbcAttributeValue>,
    /// Expected period from `GenMsgCycleTime` (assignment or default), if it
    /// is a positive integer number of milliseconds within
    /// [`attributes::MAX_CYCLE_TIME_MS`].
    pub cycle_time: Option<Duration>,
    /// The file declares this 29-bit message as a J1939 parameter group
    /// (see [`attributes::declares_j1939`]).
    pub j1939: bool,
}

/// Result of [`import_dbc`].
#[derive(Debug)]
pub struct DbcImport {
    /// Indexed messages for the priority catalog.
    pub source: DbcSource<DbcMessage>,
    /// Source locations and descriptions keyed by typed message identifier.
    pub metadata: HashMap<CanId, DbcMessageMetadata>,
    /// Earliest error-severity finding, even when diagnostics were truncated.
    pub first_error: Option<DbcImportError>,
    /// Named `VAL_TABLE_` tables in declaration order.
    pub value_tables: Vec<DbcNamedValueTable>,
    /// Findings in discovery order, at most [`MAX_DIAGNOSTICS`].
    pub diagnostics: Vec<DbcDiagnostic>,
    /// Whether additional findings were dropped after reaching the limit.
    pub diagnostics_truncated: bool,
    /// Valid `BA_DEF_` definitions of every scope, in declaration order.
    pub attribute_definitions: Vec<DbcAttributeDefinition>,
}

impl DbcImport {
    /// Resolves a message attribute: the explicit assignment, otherwise the
    /// default of its message-scope definition.
    #[must_use]
    pub fn message_attribute(&self, id: CanId, name: &str) -> Option<&DbcAttributeValue> {
        self.metadata
            .get(&id)
            .and_then(|metadata| metadata.attributes.get(name))
            .or_else(|| {
                self.attribute_definitions
                    .iter()
                    .find(|definition| {
                        definition.scope == DbcAttributeScope::Message && definition.name == name
                    })
                    .and_then(|definition| definition.default.as_ref())
            })
    }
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
#[non_exhaustive]
pub enum DbcImportErrorKind {
    /// A message or signal declaration appeared before a message.
    MissingMessage,
    /// Message syntax, identifier, or declared payload length is invalid.
    InvalidMessage,
    /// Signal declaration syntax or a required value is invalid.
    InvalidSignal,
    /// The frame contains the same CAN identifier more than once.
    DuplicateMessage,
    /// Signal geometry exceeds the message's declared payload length.
    SignalOutOfMessage,
    /// Retained for source compatibility; multiplexing is now supported.
    MultiplexedSignal,
    /// Retained for source compatibility; float signals are now supported.
    NonIntegerSignal,
    /// A quoted field is not terminated.
    UnterminatedString,
    /// A multiline comment declaration was not terminated by an unquoted semicolon.
    UnterminatedComment,
    /// A value-type declaration refers to no imported message signal.
    UnknownValueTypeSignal,
    /// A `VAL_` or `VAL_TABLE_` declaration is malformed.
    InvalidValueTable,
    /// A `SG_MUL_VAL_` declaration is malformed.
    InvalidMultiplex,
    /// A `VAL_`, `VAL_TABLE_` or `SG_MUL_VAL_` statement lacks its semicolon.
    UnterminatedStatement,
    /// A documented resource limit was exceeded.
    LimitExceeded,
    /// The compatibility parser met an error-severity diagnostic.
    InconsistentDefinition,
}

#[derive(Clone, Copy, Debug)]
enum Marker {
    Plain,
    Multiplexor,
    Multiplexed { switch: u64, multiplexor: bool },
}

#[derive(Debug)]
struct ExtendedMux {
    multiplexor: String,
    ranges: Vec<(u64, u64)>,
}

#[derive(Debug)]
struct PendingSignal {
    signal: DbcSignal,
    line: usize,
    /// Why the signal cannot be used, and the line that says so.
    problem: Option<(usize, DbcDiagnosticKind)>,
    marker: Marker,
    value_type: Option<u8>,
    extended: Option<ExtendedMux>,
    has_table: bool,
}

#[derive(Debug)]
struct PendingMessage {
    id: CanId,
    name: String,
    line: usize,
    length: u16,
    signals: Vec<PendingSignal>,
    names: HashMap<String, usize>,
}

#[derive(Default)]
struct Diagnostics {
    items: Vec<DbcDiagnostic>,
    truncated: bool,
    first_error: Option<DbcImportError>,
}

impl Diagnostics {
    fn push(
        &mut self,
        line: usize,
        message: Option<CanId>,
        signal: Option<&str>,
        related: Option<&str>,
        severity: DbcSeverity,
        kind: DbcDiagnosticKind,
    ) {
        if severity == DbcSeverity::Error && self.first_error.is_none_or(|error| line < error.line)
        {
            self.first_error = Some(DbcImportError {
                line,
                kind: match kind {
                    DbcDiagnosticKind::SignalOutOfMessage => DbcImportErrorKind::SignalOutOfMessage,
                    DbcDiagnosticKind::UnknownValueTypeSignal => {
                        DbcImportErrorKind::UnknownValueTypeSignal
                    }
                    DbcDiagnosticKind::InvalidMessage => DbcImportErrorKind::InvalidMessage,
                    DbcDiagnosticKind::DuplicateMessage => DbcImportErrorKind::DuplicateMessage,
                    DbcDiagnosticKind::InvalidSignal
                    | DbcDiagnosticKind::SignalTooWide
                    | DbcDiagnosticKind::InvalidValueType => DbcImportErrorKind::InvalidSignal,
                    DbcDiagnosticKind::InvalidValueTable => DbcImportErrorKind::InvalidValueTable,
                    DbcDiagnosticKind::InvalidMultiplex => DbcImportErrorKind::InvalidMultiplex,
                    _ => DbcImportErrorKind::InconsistentDefinition,
                },
            });
        }
        if self.items.len() >= MAX_DIAGNOSTICS {
            self.truncated = true;
            return;
        }
        self.items.push(DbcDiagnostic {
            line,
            message,
            signal: signal.map(str::to_owned),
            related_signal: related.map(str::to_owned),
            severity,
            kind,
        });
    }
}

struct OpenStatement {
    line: usize,
    text: String,
    state: CommentState,
}

/// Parses a DBC text resource into an indexed, read-only message catalog.
///
/// This is the compatibility entry point: it returns only the message source
/// and fails closed on every error-severity diagnostic (earliest line first).
/// Warnings are discarded; use
/// [`import_dbc`] to inspect them and the named value tables.
pub fn parse_dbc_source(
    id: DbcSourceId,
    enabled: bool,
    text: &str,
) -> Result<DbcSource<DbcMessage>, DbcImportError> {
    let import = import_dbc(id, enabled, text)?;
    if let Some(error) = import.first_error {
        return Err(error);
    }
    Ok(import.source)
}

/// Imports a DBC text resource with diagnostics and value tables.
///
/// Signals may be integer or `SIG_VALTYPE_` float32/float64, with Intel or
/// Motorola byte order, finite factor/offset scaling and a quoted unit.
/// Multiplexing supports `M`, `mNN`, and extended multiplexing through `mNNM`
/// and `SG_MUL_VAL_` ranges with nested multiplexors. Full-line `//` comments
/// and unrelated directives are ignored. No path, expression or variable is
/// expanded.
pub fn import_dbc(id: DbcSourceId, enabled: bool, text: &str) -> Result<DbcImport, DbcImportError> {
    if text.len() > MAX_DBC_TEXT_BYTES {
        return Err(DbcImportError {
            line: 1,
            kind: DbcImportErrorKind::LimitExceeded,
        });
    }
    let mut messages: Vec<PendingMessage> = Vec::new();
    let mut positions: HashMap<CanId, usize> = HashMap::new();
    let mut value_types = Vec::new();
    let mut value_lists = Vec::new();
    let mut multiplex_lists = Vec::new();
    let mut tables: Vec<(usize, DbcNamedValueTable)> = Vec::new();
    let mut comment_state: Option<OpenStatement> = None;
    let mut comments = Vec::new();
    let mut open: Option<OpenStatement> = None;
    let mut diagnostics = Diagnostics::default();
    let mut in_namespace_symbols = false;
    // Signals of a message that is left out.
    let mut skip_signals = false;
    let mut first_invalid_message = None;
    let mut attribute_statements: Vec<(usize, AttributeStatement)> = Vec::new();

    let text = plain_backslashes(text.strip_prefix('\u{feff}').unwrap_or(text));
    for (line_index, raw_line) in text.lines().enumerate() {
        let line = line_index + 1;
        let trimmed = raw_line.trim();
        if let Some(statement) = comment_state.as_mut() {
            statement.text.push('\n');
            statement.text.push_str(raw_line);
            if comment_ends(raw_line, &mut statement.state) {
                if let Some(done) = comment_state.take() {
                    comments.push((done.line, done.text));
                }
            }
            continue;
        }
        let keyword = trimmed.split_whitespace().next().unwrap_or("");
        if let Some(statement) = open.take_if(|statement| {
            !statement.state.quoted
                && STATEMENT_KEYWORDS.contains(&keyword)
                && !directive(statement.text.trim_start(), "SG_MUL_VAL_")
        }) {
            unterminated_labels(&statement, &mut diagnostics);
        }
        if let Some(statement) = open.as_mut() {
            if !statement.state.quoted && (trimmed.is_empty() || trimmed.starts_with("//")) {
                continue;
            }
            if !statement.state.quoted && STATEMENT_KEYWORDS.contains(&keyword) {
                return Err(DbcImportError {
                    line: statement.line,
                    kind: DbcImportErrorKind::UnterminatedStatement,
                });
            }
            statement.text.push('\n');
            statement.text.push_str(raw_line);
            if statement.text.len() > MAX_STATEMENT_BYTES {
                return Err(DbcImportError {
                    line: statement.line,
                    kind: DbcImportErrorKind::LimitExceeded,
                });
            }
            if comment_ends(raw_line, &mut statement.state) {
                let Some(done) = open.take() else {
                    continue;
                };
                handle_statement(
                    done.line,
                    &done.text,
                    &mut value_lists,
                    &mut multiplex_lists,
                    &mut tables,
                    &mut diagnostics,
                )?;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        // NS_ lists bare directive names, not actual declarations.
        if trimmed
            .strip_prefix("NS_")
            .is_some_and(|suffix| suffix.trim() == ":")
        {
            in_namespace_symbols = true;
            continue;
        }
        if in_namespace_symbols {
            if !trimmed.contains(':') && trimmed.split_whitespace().nth(1).is_none() {
                continue;
            }
            in_namespace_symbols = false;
        }
        if is_comment_declaration(trimmed) {
            let mut state = CommentState::default();
            if comment_ends(raw_line, &mut state) {
                comments.push((line, raw_line.to_owned()));
            } else {
                comment_state = Some(OpenStatement {
                    line,
                    text: raw_line.to_owned(),
                    state,
                });
            }
            continue;
        }
        if directive(trimmed, "VAL_")
            || directive(trimmed, "VAL_TABLE_")
            || directive(trimmed, "SG_MUL_VAL_")
        {
            let mut state = CommentState::default();
            if comment_ends(raw_line, &mut state) {
                handle_statement(
                    line,
                    raw_line,
                    &mut value_lists,
                    &mut multiplex_lists,
                    &mut tables,
                    &mut diagnostics,
                )?;
            } else {
                open = Some(OpenStatement {
                    line,
                    text: raw_line.to_owned(),
                    state,
                });
            }
            continue;
        }
        if is_attribute_directive(trimmed) {
            collect_attribute(line, raw_line, &mut attribute_statements, &mut diagnostics);
            continue;
        }
        if directive(trimmed, "BO_") {
            skip_signals = true;
            if is_independent_signals_header(trimmed) {
                continue;
            }
            let Some((can_id, name, length)) = parse_message_header(trimmed) else {
                let kind = DbcDiagnosticKind::InvalidMessage;
                diagnostics.push(line, None, None, None, DbcSeverity::Error, kind);
                first_invalid_message.get_or_insert(line);
                continue;
            };
            if positions.contains_key(&can_id) {
                let kind = DbcDiagnosticKind::DuplicateMessage;
                diagnostics.push(line, Some(can_id), None, None, DbcSeverity::Error, kind);
                continue;
            }
            skip_signals = false;
            if messages.len() >= MAX_MESSAGES {
                return Err(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::LimitExceeded,
                });
            }
            positions.insert(can_id, messages.len());
            messages.push(PendingMessage {
                id: can_id,
                name: name.to_owned(),
                line,
                length,
                signals: Vec::new(),
                names: HashMap::new(),
            });
            continue;
        }
        if directive(trimmed, "SG_") {
            if skip_signals {
                continue;
            }
            let Some(current) = messages.last_mut() else {
                return Err(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::MissingMessage,
                });
            };
            let Some((mut signal, marker, problem)) = parse_signal(trimmed) else {
                let kind = DbcDiagnosticKind::InvalidSignal;
                let id = Some(current.id);
                diagnostics.push(line, id, None, None, DbcSeverity::Error, kind);
                continue;
            };
            if current.names.contains_key(&signal.name) {
                let unique = unique_signal_name(&current.names, &signal.name, trimmed);
                diagnostics.push(
                    line,
                    Some(current.id),
                    Some(&signal.name),
                    Some(&unique),
                    DbcSeverity::Warning,
                    DbcDiagnosticKind::DuplicateSignalName,
                );
                signal.name = unique;
            }
            if current.signals.len() >= MAX_SIGNALS_PER_MESSAGE {
                return Err(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::LimitExceeded,
                });
            }
            current
                .names
                .insert(signal.name.clone(), current.signals.len());
            current.signals.push(PendingSignal {
                signal,
                line,
                problem: problem.map(|kind| (line, kind)),
                marker,
                value_type: None,
                extended: None,
                has_table: false,
            });
            continue;
        }
        if directive(trimmed, "SIG_VALTYPE_") {
            let (message_id, signal_name, value_type) =
                parse_value_type(trimmed).ok_or(DbcImportError {
                    line,
                    kind: DbcImportErrorKind::InvalidSignal,
                })?;
            if message_id == INDEPENDENT_SIGNALS_ID {
                continue;
            }
            let Some(can_id) = decode_dbc_id(message_id) else {
                // No message of the file can have this identifier.
                diagnostics.push(
                    line,
                    None,
                    Some(signal_name),
                    None,
                    DbcSeverity::Error,
                    DbcDiagnosticKind::InvalidMessage,
                );
                continue;
            };
            value_types.push((can_id, signal_name.to_owned(), value_type, line));
        }
    }

    if let Some(statement) = comment_state {
        return Err(DbcImportError {
            line: statement.line,
            kind: DbcImportErrorKind::UnterminatedComment,
        });
    }
    if let Some(statement) = open {
        if !statement.state.quoted && !directive(statement.text.trim_start(), "SG_MUL_VAL_") {
            unterminated_labels(&statement, &mut diagnostics);
        } else {
            return Err(DbcImportError {
                line: statement.line,
                kind: DbcImportErrorKind::UnterminatedStatement,
            });
        }
    }

    for (can_id, signal_name, value_type, line) in value_types {
        let Some(signal) = lookup_signal(&mut messages, &positions, can_id, &signal_name) else {
            diagnostics.push(
                line,
                Some(can_id),
                Some(&signal_name),
                None,
                DbcSeverity::Error,
                DbcDiagnosticKind::UnknownValueTypeSignal,
            );
            continue;
        };
        if signal.value_type.is_some() {
            diagnostics.push(
                line,
                Some(can_id),
                Some(&signal_name),
                None,
                DbcSeverity::Warning,
                DbcDiagnosticKind::ConflictingValueType,
            );
        } else {
            signal.value_type = Some(value_type);
            if value_type == UNKNOWN_VALUE_TYPE {
                let problem = (line, DbcDiagnosticKind::InvalidValueType);
                signal.problem.get_or_insert(problem);
            }
        }
    }
    for (can_id, signal_name, entries, line) in value_lists {
        let Some(signal) = lookup_signal(&mut messages, &positions, can_id, &signal_name) else {
            diagnostics.push(
                line,
                Some(can_id),
                Some(&signal_name),
                None,
                DbcSeverity::Error,
                DbcDiagnosticKind::UnknownValueTableSignal,
            );
            continue;
        };
        if signal.has_table {
            diagnostics.push(
                line,
                Some(can_id),
                Some(&signal_name),
                None,
                DbcSeverity::Warning,
                DbcDiagnosticKind::DuplicateSignalValueTable,
            );
            continue;
        }
        signal.has_table = true;
        let (table, duplicates) = normalize_entries(entries);
        signal.signal.value_table = table;
        for _ in 0..duplicates {
            diagnostics.push(
                line,
                Some(can_id),
                Some(&signal_name),
                None,
                DbcSeverity::Warning,
                DbcDiagnosticKind::DuplicateValueEntry,
            );
        }
    }
    for (can_id, signal_name, multiplexor, ranges, line) in multiplex_lists {
        let Some(signal) = lookup_signal(&mut messages, &positions, can_id, &signal_name) else {
            diagnostics.push(
                line,
                Some(can_id),
                Some(&signal_name),
                Some(&multiplexor),
                DbcSeverity::Error,
                DbcDiagnosticKind::UnknownMultiplexSignal,
            );
            continue;
        };
        if signal.extended.is_some() {
            diagnostics.push(
                line,
                Some(can_id),
                Some(&signal_name),
                Some(&multiplexor),
                DbcSeverity::Warning,
                DbcDiagnosticKind::DuplicateExtendedMultiplex,
            );
        } else {
            if ranges.is_empty() {
                let problem = (line, DbcDiagnosticKind::InvalidMultiplex);
                signal.problem.get_or_insert(problem);
            }
            signal.extended = Some(ExtendedMux {
                multiplexor,
                ranges,
            });
        }
    }

    if let Some(line) = first_invalid_message.filter(|_| messages.is_empty()) {
        // Not a DBC file, or nothing of it can be used.
        return Err(DbcImportError {
            line,
            kind: DbcImportErrorKind::InvalidMessage,
        });
    }

    let mut value_tables = Vec::with_capacity(tables.len());
    let mut table_names = HashSet::new();
    for (line, table) in tables {
        let (entries, duplicates) = normalize_entries(
            table
                .entries
                .iter()
                .map(|entry| (entry.raw, entry.label.clone()))
                .collect(),
        );
        for _ in 0..duplicates {
            diagnostics.push(
                line,
                None,
                Some(&table.name),
                None,
                DbcSeverity::Warning,
                DbcDiagnosticKind::DuplicateValueEntry,
            );
        }
        if !table_names.insert(table.name.clone()) {
            diagnostics.push(
                line,
                None,
                Some(&table.name),
                None,
                DbcSeverity::Warning,
                DbcDiagnosticKind::DuplicateValueTable,
            );
            continue;
        }
        value_tables.push(DbcNamedValueTable {
            name: table.name,
            entries,
        });
    }

    let mut metadata: HashMap<CanId, DbcMessageMetadata> = messages
        .iter()
        .map(|message| {
            let signals = message
                .signals
                .iter()
                .map(|signal| {
                    (
                        signal.signal.name.clone(),
                        DbcSignalMetadata {
                            line: signal.line,
                            description: None,
                        },
                    )
                })
                .collect();
            (
                message.id,
                DbcMessageMetadata {
                    line: message.line,
                    description: None,
                    signals,
                    attributes: BTreeMap::new(),
                    cycle_time: None,
                    j1939: false,
                },
            )
        })
        .collect();
    for (line, text) in comments {
        apply_comment(line, &text, &mut metadata, &mut diagnostics);
    }
    let (attribute_definitions, start_values) =
        resolve_attributes(attribute_statements, &mut metadata, &mut diagnostics);

    let mut definitions = Vec::with_capacity(messages.len());
    for pending in messages {
        let id = pending.id;
        let mut message = finish_message(pending, &mut diagnostics);
        for signal in &mut message.signals {
            signal.start_value = start_values.physical(id, signal);
        }
        definitions.push((id, message));
    }
    let source = DbcSource::new(id, enabled, definitions).map_err(|_| DbcImportError {
        line: 1,
        kind: DbcImportErrorKind::DuplicateMessage,
    })?;
    Ok(DbcImport {
        source,
        metadata,
        first_error: diagnostics.first_error,
        value_tables,
        diagnostics: diagnostics.items,
        diagnostics_truncated: diagnostics.truncated,
        attribute_definitions,
    })
}

const STATEMENT_KEYWORDS: [&str; 14] = [
    "BO_",
    "SG_",
    "VAL_",
    "VAL_TABLE_",
    "SG_MUL_VAL_",
    "SIG_VALTYPE_",
    "CM_",
    "BA_",
    "BA_DEF_",
    "BU_",
    "BS_",
    "VERSION",
    "NS_",
    "BO_TX_BU_",
];

type ValueList = Vec<(CanId, String, Vec<(i64, String)>, usize)>;
type MultiplexList = Vec<(CanId, String, String, Vec<(u64, u64)>, usize)>;

fn lookup_signal<'a>(
    messages: &'a mut [PendingMessage],
    positions: &HashMap<CanId, usize>,
    id: CanId,
    name: &str,
) -> Option<&'a mut PendingSignal> {
    let message = &mut messages[*positions.get(&id)?];
    let index = *message.names.get(name)?;
    message.signals.get_mut(index)
}

fn normalize_entries(entries: Vec<(i64, String)>) -> (Vec<DbcValueEntry>, usize) {
    let mut seen = HashSet::new();
    let mut duplicates = 0;
    let mut table = Vec::with_capacity(entries.len());
    for (raw, label) in entries {
        if seen.insert(raw) {
            table.push(DbcValueEntry { raw, label });
        } else {
            duplicates += 1;
        }
    }
    table.sort_by_key(|entry| entry.raw);
    (table, duplicates)
}

/// Labels without their semicolon are left out: some may be missing.
fn unterminated_labels(statement: &OpenStatement, diagnostics: &mut Diagnostics) {
    diagnostics.push(
        statement.line,
        None,
        statement.text.split_whitespace().nth(2),
        None,
        DbcSeverity::Error,
        DbcDiagnosticKind::InvalidValueTable,
    );
}

/// Reads a `VAL_`, `VAL_TABLE_` or `SG_MUL_VAL_` statement. Malformed labels
/// are only reported. Malformed multiplexing makes its signal unusable, because
/// nothing else says when the signal is valid.
fn handle_statement(
    line: usize,
    text: &str,
    values: &mut ValueList,
    multiplex: &mut MultiplexList,
    tables: &mut Vec<(usize, DbcNamedValueTable)>,
    diagnostics: &mut Diagnostics,
) -> Result<(), DbcImportError> {
    let Err(error) = read_statement(line, text, values, multiplex, tables, diagnostics) else {
        return Ok(());
    };
    let mut fields = text.split_whitespace();
    let keyword = fields.next();
    let id = fields.next().and_then(|id| id.parse().ok());
    let id = id.and_then(decode_dbc_id);
    if keyword != Some("SG_MUL_VAL_") {
        let signal = fields.next().filter(|_| keyword == Some("VAL_"));
        diagnostics.push(
            line,
            id,
            signal,
            None,
            DbcSeverity::Error,
            DbcDiagnosticKind::InvalidValueTable,
        );
        return Ok(());
    }
    let signal = fields.next().map(|name| name.trim_end_matches(';'));
    let (Some(id), Some(signal)) = (id, signal.filter(|name| !name.is_empty())) else {
        return Err(error);
    };
    multiplex.push((id, signal.to_owned(), String::new(), Vec::new(), line));
    Ok(())
}

fn read_statement(
    line: usize,
    text: &str,
    values: &mut ValueList,
    multiplex: &mut MultiplexList,
    tables: &mut Vec<(usize, DbcNamedValueTable)>,
    diagnostics: &mut Diagnostics,
) -> Result<(), DbcImportError> {
    let error = |kind| DbcImportError { line, kind };
    let end = statement_end_index(text).ok_or(error(DbcImportErrorKind::UnterminatedStatement))?;
    if !text[end + 1..].trim().is_empty() {
        return Err(error(DbcImportErrorKind::InvalidValueTable));
    }
    let tokens = tokenize(&text[..end]).map_err(error)?;
    match tokens.first().map(String::as_str) {
        Some("VAL_") => {
            let Some(packed) = tokens.get(1).and_then(|t| t.parse::<u32>().ok()) else {
                // Environment-variable value descriptions are not signal labels.
                return Ok(());
            };
            if packed == INDEPENDENT_SIGNALS_ID {
                return Ok(());
            }
            let signal = tokens
                .get(2)
                .ok_or(error(DbcImportErrorKind::InvalidValueTable))?;
            let Some(can_id) = decode_dbc_id(packed) else {
                diagnostics.push(
                    line,
                    None,
                    Some(signal),
                    None,
                    DbcSeverity::Error,
                    DbcDiagnosticKind::InvalidMessageId,
                );
                return Ok(());
            };
            let entries = match parse_value_entries(&tokens[3..]) {
                Ok((entries, unsupported)) => {
                    let id = Some(can_id);
                    report_unsupported(line, id, signal, unsupported, diagnostics);
                    entries
                }
                Err(Soft::Syntax(kind)) => return Err(error(kind)),
                Err(Soft::Limit) => {
                    diagnostics.push(
                        line,
                        Some(can_id),
                        Some(signal),
                        None,
                        DbcSeverity::Error,
                        DbcDiagnosticKind::StatementLimitExceeded,
                    );
                    return Ok(());
                }
            };
            values.push((can_id, signal.clone(), entries, line));
        }
        Some("VAL_TABLE_") => {
            let name = tokens
                .get(1)
                .ok_or(error(DbcImportErrorKind::InvalidValueTable))?;
            let entries = match parse_value_entries(&tokens[2..]) {
                Ok((entries, unsupported)) if tables.len() < MAX_VALUE_TABLES => {
                    report_unsupported(line, None, name, unsupported, diagnostics);
                    entries
                }
                Ok(_) | Err(Soft::Limit) => {
                    diagnostics.push(
                        line,
                        None,
                        Some(name),
                        None,
                        DbcSeverity::Error,
                        DbcDiagnosticKind::StatementLimitExceeded,
                    );
                    return Ok(());
                }
                Err(Soft::Syntax(kind)) => return Err(error(kind)),
            };
            tables.push((
                line,
                DbcNamedValueTable {
                    name: name.clone(),
                    entries: entries
                        .into_iter()
                        .map(|(raw, label)| DbcValueEntry { raw, label })
                        .collect(),
                },
            ));
        }
        Some("SG_MUL_VAL_") => {
            let packed = tokens
                .get(1)
                .and_then(|t| t.parse::<u32>().ok())
                .ok_or(error(DbcImportErrorKind::InvalidMultiplex))?;
            if packed == INDEPENDENT_SIGNALS_ID {
                return Ok(());
            }
            let (Some(signal), Some(multiplexor)) = (tokens.get(2), tokens.get(3)) else {
                return Err(error(DbcImportErrorKind::InvalidMultiplex));
            };
            let Some(can_id) = decode_dbc_id(packed) else {
                diagnostics.push(
                    line,
                    None,
                    Some(signal),
                    Some(multiplexor),
                    DbcSeverity::Error,
                    DbcDiagnosticKind::InvalidMessageId,
                );
                return Ok(());
            };
            let ranges = match parse_ranges(&tokens[4..]) {
                Ok(ranges) => ranges,
                Err(Soft::Syntax(kind)) => return Err(error(kind)),
                Err(Soft::Limit) => {
                    diagnostics.push(
                        line,
                        Some(can_id),
                        Some(signal),
                        Some(multiplexor),
                        DbcSeverity::Error,
                        DbcDiagnosticKind::StatementLimitExceeded,
                    );
                    return Ok(());
                }
            };
            multiplex.push((can_id, signal.clone(), multiplexor.clone(), ranges, line));
        }
        _ => return Err(error(DbcImportErrorKind::InvalidValueTable)),
    }
    Ok(())
}

/// Retains message and signal comments without changing their interpretation.
fn apply_comment(
    line: usize,
    text: &str,
    metadata: &mut HashMap<CanId, DbcMessageMetadata>,
    diagnostics: &mut Diagnostics,
) {
    // Global, node and environment-variable descriptions are not signal metadata.
    let target = text.split_whitespace().nth(1);
    if !matches!(target, Some("BO_" | "SG_")) {
        return;
    }
    let warn = |diagnostics: &mut Diagnostics, id, signal, kind| {
        diagnostics.push(line, id, signal, None, DbcSeverity::Warning, kind);
    };
    if text.len() > MAX_STATEMENT_BYTES {
        warn(
            diagnostics,
            None,
            None,
            DbcDiagnosticKind::StatementLimitExceeded,
        );
        return;
    }
    let Some(end) = statement_end_index(text) else {
        return;
    };
    let Ok(tokens) = tokenize(&text[..end]) else {
        warn(diagnostics, None, None, DbcDiagnosticKind::InvalidComment);
        return;
    };
    let (packed, signal, description) = match tokens.as_slice() {
        [_, target, packed, description] if target == "BO_" => (packed, None, description),
        [_, target, packed, signal, description] if target == "SG_" => {
            (packed, Some(signal.as_str()), description)
        }
        _ => {
            warn(diagnostics, None, None, DbcDiagnosticKind::InvalidComment);
            return;
        }
    };
    let packed = packed.parse::<u32>().ok();
    if packed == Some(INDEPENDENT_SIGNALS_ID) {
        return;
    }
    let id = packed.and_then(decode_dbc_id);
    let Some(description) = unquote(description) else {
        warn(diagnostics, id, signal, DbcDiagnosticKind::InvalidComment);
        return;
    };
    let location = id
        .and_then(|id| metadata.get_mut(&id))
        .and_then(|message| match signal {
            Some(name) => message
                .signals
                .get_mut(name)
                .map(|signal| &mut signal.description),
            None => Some(&mut message.description),
        });
    match location {
        None => warn(
            diagnostics,
            id,
            signal,
            DbcDiagnosticKind::UnknownCommentTarget,
        ),
        Some(existing) if existing.is_some() => {
            warn(diagnostics, id, signal, DbcDiagnosticKind::DuplicateComment);
        }
        Some(existing) => *existing = Some(description),
    }
}

fn report_unsupported(
    line: usize,
    message: Option<CanId>,
    name: &str,
    count: usize,
    diagnostics: &mut Diagnostics,
) {
    for _ in 0..count {
        diagnostics.push(
            line,
            message,
            Some(name),
            None,
            DbcSeverity::Warning,
            DbcDiagnosticKind::UnsupportedValue,
        );
    }
}

/// Returns the labels and the number of labels whose raw value is beyond the
/// supported range or a fraction.
#[allow(clippy::type_complexity)]
fn parse_value_entries(tokens: &[String]) -> Result<(Vec<(i64, String)>, usize), Soft> {
    if !tokens.len().is_multiple_of(2) {
        return Err(Soft::Syntax(DbcImportErrorKind::InvalidValueTable));
    }
    if tokens.len() / 2 > MAX_VALUE_ENTRIES {
        return Err(Soft::Limit);
    }
    let mut entries = Vec::with_capacity(tokens.len() / 2);
    let mut unsupported = 0;
    for pair in tokens.chunks(2) {
        let label = unquote(&pair[1]).ok_or(Soft::Syntax(DbcImportErrorKind::InvalidValueTable))?;
        if label.len() > MAX_LABEL_BYTES {
            return Err(Soft::Limit);
        }
        // Some tools write whole numbers as 1.0 or 1e0. Beyond 2^53 such a
        // number would not be exact.
        let exact = 9_007_199_254_740_992.0;
        let raw = match (pair[0].parse::<i64>(), pair[0].parse::<f64>()) {
            (Ok(raw), _) => Some(raw),
            (_, Ok(value)) if value.fract() == 0.0 && value.abs() < exact => Some(value as i64),
            (_, Ok(value)) if value.is_finite() => None,
            _ => return Err(Soft::Syntax(DbcImportErrorKind::InvalidValueTable)),
        };
        match raw {
            Some(raw) => entries.push((raw, label)),
            None => unsupported += 1,
        }
    }
    Ok((entries, unsupported))
}

/// Doubles every backslash in a string that is meant as a character.
///
/// Only `\"` and `\\` are escapes. Tools that know no escapes also write a
/// path such as `"C:\tools"`, and one that ends with a backslash: `"C:\"`. The
/// quote of the latter ends the string if it ends the statement as well:
/// nothing but `;` follows on the line, and the next line starts a statement.
fn plain_backslashes(text: &str) -> Cow<'_, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    let mut plain = String::with_capacity(text.len() + 64);
    let mut quoted = false;
    let mut lines = text.split_inclusive('\n');
    while let Some(line) = lines.next() {
        if !quoted && line.trim_start().starts_with("//") {
            plain.push_str(line);
            continue;
        }
        let mut characters = line.char_indices().peekable();
        while let Some((index, character)) = characters.next() {
            plain.push(character);
            if character == '"' {
                quoted = !quoted;
            }
            if !quoted || character != '\\' {
                continue;
            }
            match characters.peek() {
                Some((_, '"')) if line[index + 2..].trim() == ";" && starts_statement(&lines) => {
                    plain.push('\\');
                }
                Some(&(_, next @ ('"' | '\\'))) => {
                    plain.push(next);
                    characters.next();
                }
                _ => plain.push('\\'),
            }
        }
    }
    Cow::Owned(plain)
}

/// Whether the next line with text starts a statement, or there is none.
fn starts_statement(lines: &std::str::SplitInclusive<'_, char>) -> bool {
    lines
        .clone()
        .find_map(|line| line.split_whitespace().next())
        .is_none_or(|word| {
            let mut letters = word.trim_end_matches(':').bytes();
            word.starts_with("//")
                || word == "VERSION"
                || (word.contains('_') && letters.all(|b| b.is_ascii_uppercase() || b == b'_'))
        })
}

pub(crate) fn unquote(token: &str) -> Option<String> {
    let inner = token.strip_prefix('"')?.strip_suffix('"')?;
    let mut label = String::with_capacity(inner.len());
    let mut escaped = false;
    for character in inner.chars() {
        if escaped {
            label.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else {
            label.push(character);
        }
    }
    if escaped {
        return None;
    }
    Some(label)
}

fn parse_ranges(tokens: &[String]) -> Result<Vec<(u64, u64)>, Soft> {
    let joined: String = tokens.concat();
    let mut ranges = Vec::new();
    for part in joined.split(',') {
        let (low, high) = part
            .split_once('-')
            .ok_or(Soft::Syntax(DbcImportErrorKind::InvalidMultiplex))?;
        let low = low
            .parse::<u64>()
            .map_err(|_| Soft::Syntax(DbcImportErrorKind::InvalidMultiplex))?;
        let high = high
            .parse::<u64>()
            .map_err(|_| Soft::Syntax(DbcImportErrorKind::InvalidMultiplex))?;
        if low > high {
            return Err(Soft::Syntax(DbcImportErrorKind::InvalidMultiplex));
        }
        if ranges.len() >= MAX_MULTIPLEX_RANGES {
            return Err(Soft::Limit);
        }
        ranges.push((low, high));
    }
    Ok(normalize_ranges(ranges))
}

/// Sorts and merges overlapping or adjacent ranges.
fn normalize_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (low, high) in ranges {
        match merged.last_mut() {
            Some(last) if low <= last.1.saturating_add(1) => last.1 = last.1.max(high),
            _ => merged.push((low, high)),
        }
    }
    merged
}

/// Why a statement cannot be used.
enum Soft {
    Syntax(DbcImportErrorKind),
    Limit,
}

fn statement_end_index(text: &str) -> Option<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if character == ';' && !quoted {
            return Some(index);
        }
    }
    None
}

/// Reports whether two sorted, merged range lists share no value.
fn ranges_disjoint(a: &[(u64, u64)], b: &[(u64, u64)]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].1 < b[j].0 {
            i += 1;
        } else if b[j].1 < a[i].0 {
            j += 1;
        } else {
            return false;
        }
    }
    true
}

struct Link {
    parent: usize,
    ranges: Vec<(u64, u64)>,
}

/// Applies value types, resolves multiplexing and checks bit overlap.
fn finish_message(pending: PendingMessage, diagnostics: &mut Diagnostics) -> DbcMessage {
    let PendingMessage {
        id,
        name,
        length,
        mut signals,
        ..
    } = pending;
    let count = signals.len();
    let mut dropped = vec![false; count];

    for (index, entry) in signals.iter_mut().enumerate() {
        let value_type = match entry.value_type {
            Some(1) => DbcValueType::Float32,
            Some(2) => DbcValueType::Float64,
            _ => DbcValueType::Integer,
        };
        let problem = if entry.problem.is_some() {
            entry.problem
        } else if entry.signal.layout.required_bytes() > length {
            Some((entry.line, DbcDiagnosticKind::SignalOutOfMessage))
        } else {
            match entry.signal.layout.with_value_type(value_type) {
                Ok(layout) => {
                    entry.signal.layout = layout;
                    None
                }
                Err(_) => Some((entry.line, DbcDiagnosticKind::InvalidFloatLength)),
            }
        };
        if let Some((line, kind)) = problem {
            diagnostics.push(
                line,
                Some(id),
                Some(&entry.signal.name),
                None,
                DbcSeverity::Error,
                kind,
            );
            dropped[index] = true;
        }
    }

    // Resolve each multiplexed signal to its multiplexor.
    let mut base: Option<usize> = None;
    for index in 0..count {
        if !matches!(signals[index].marker, Marker::Multiplexor) {
            continue;
        }
        if base.is_none() {
            base = Some(index);
        } else {
            diagnostics.push(
                signals[index].line,
                Some(id),
                Some(&signals[index].signal.name),
                base.map(|b| signals[b].signal.name.as_str()),
                DbcSeverity::Error,
                DbcDiagnosticKind::MultipleMultiplexors,
            );
            dropped[index] = true;
        }
    }
    let by_name: HashMap<&str, usize> = signals
        .iter()
        .enumerate()
        .filter(|(index, _)| !dropped[*index])
        .map(|(index, entry)| (entry.signal.name.as_str(), index))
        .collect();
    let usable = |index: usize| {
        let entry = &signals[index];
        !dropped[index]
            && entry.signal.layout.value_type() == DbcValueType::Integer
            && matches!(
                entry.marker,
                Marker::Multiplexor
                    | Marker::Multiplexed {
                        multiplexor: true,
                        ..
                    }
            )
    };
    let mut links: Vec<Option<Link>> = (0..count).map(|_| None).collect();
    let mut failed = vec![false; count];
    for index in 0..count {
        if dropped[index] {
            continue;
        }
        let entry = &signals[index];
        let Marker::Multiplexed { switch, .. } = entry.marker else {
            if let Some(ext) = &entry.extended {
                diagnostics.push(
                    entry.line,
                    Some(id),
                    Some(&entry.signal.name),
                    Some(&ext.multiplexor),
                    DbcSeverity::Warning,
                    DbcDiagnosticKind::ExtendedMultiplexOnPlainSignal,
                );
            }
            continue;
        };
        let resolved = if let Some(ext) = &entry.extended {
            match by_name.get(ext.multiplexor.as_str()) {
                None => Err(DbcDiagnosticKind::UnknownMultiplexor),
                Some(&parent) if parent == index => Err(DbcDiagnosticKind::MultiplexCycle),
                Some(&parent) if !usable(parent) => Err(DbcDiagnosticKind::InvalidMultiplexor),
                Some(&parent) => Ok(Link {
                    parent,
                    ranges: ext.ranges.clone(),
                }),
            }
        } else {
            match base {
                Some(parent) if usable(parent) => Ok(Link {
                    parent,
                    ranges: vec![(switch, switch)],
                }),
                Some(_) => Err(DbcDiagnosticKind::InvalidMultiplexor),
                None => Err(DbcDiagnosticKind::MultiplexedWithoutMultiplexor),
            }
        };
        match resolved {
            Ok(link) => links[index] = Some(link),
            Err(kind) => {
                diagnostics.push(
                    entry.line,
                    Some(id),
                    Some(&entry.signal.name),
                    entry.extended.as_ref().map(|e| e.multiplexor.as_str()),
                    DbcSeverity::Error,
                    kind,
                );
                failed[index] = true;
            }
        }
    }
    // A chain must end at an always-active signal within `count` steps.
    let mut cyclic = Vec::new();
    for index in 0..count {
        if dropped[index] || failed[index] {
            continue;
        }
        let mut current = index;
        let mut steps = 0;
        let outcome = loop {
            let Some(link) = &links[current] else {
                break None;
            };
            current = link.parent;
            if dropped[current] || failed[current] {
                break Some(DbcDiagnosticKind::MultiplexedWithoutMultiplexor);
            }
            steps += 1;
            if steps > count {
                break Some(DbcDiagnosticKind::MultiplexCycle);
            }
        };
        if let Some(kind) = outcome {
            diagnostics.push(
                signals[index].line,
                Some(id),
                Some(&signals[index].signal.name),
                None,
                DbcSeverity::Error,
                kind,
            );
            // Defer removal so every member of a cycle is reported once.
            cyclic.push(index);
        }
    }
    for index in cyclic {
        links[index] = None;
        dropped[index] = true;
    }
    for index in 0..count {
        if failed[index] {
            dropped[index] = true;
        }
    }
    // Dropping a cycle member could leave dependants pointing at removed
    // signals; remove them as well so indices stay valid.
    loop {
        let mut changed = false;
        for index in 0..count {
            if !dropped[index] {
                if let Some(link) = &links[index] {
                    if dropped[link.parent] {
                        diagnostics.push(
                            signals[index].line,
                            Some(id),
                            Some(&signals[index].signal.name),
                            Some(&signals[link.parent].signal.name),
                            DbcSeverity::Error,
                            DbcDiagnosticKind::MultiplexedWithoutMultiplexor,
                        );
                        dropped[index] = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut remap = vec![usize::MAX; count];
    let mut kept = 0;
    for (index, slot) in remap.iter_mut().enumerate() {
        if !dropped[index] {
            *slot = kept;
            kept += 1;
        }
    }
    let mut result = Vec::with_capacity(kept);
    for (index, entry) in signals.into_iter().enumerate() {
        if dropped[index] {
            continue;
        }
        let mut signal = entry.signal;
        signal.is_multiplexor = matches!(
            entry.marker,
            Marker::Multiplexor
                | Marker::Multiplexed {
                    multiplexor: true,
                    ..
                }
        );
        signal.multiplex = links[index].take().map(|link| DbcMultiplexCondition {
            multiplexor: remap[link.parent],
            ranges: link.ranges,
        });
        result.push((signal, entry.line));
    }

    report_overlaps(id, &result, diagnostics);
    DbcMessage {
        name,
        length,
        signals: result.into_iter().map(|(signal, _)| signal).collect(),
    }
}

fn report_overlaps(id: CanId, signals: &[(DbcSignal, usize)], diagnostics: &mut Diagnostics) {
    let hops = |start: usize| {
        let mut chain = Vec::new();
        let mut current = start;
        while let Some(condition) = &signals[current].0.multiplex {
            chain.push((condition.multiplexor, &condition.ranges));
            current = condition.multiplexor;
            if chain.len() > signals.len() {
                break;
            }
        }
        chain
    };
    let chains: Vec<_> = (0..signals.len()).map(hops).collect();
    let mut budget = OVERLAP_WORK_BUDGET;
    for a in 0..signals.len() {
        for b in a + 1..signals.len() {
            if diagnostics.items.len() >= MAX_DIAGNOSTICS {
                diagnostics.truncated = true;
                return;
            }
            if !signals[a].0.layout.overlaps(signals[b].0.layout) {
                continue;
            }
            let mut exclusive = false;
            'hops: for (pa, ra) in &chains[a] {
                for (pb, rb) in &chains[b] {
                    let cost = 1 + if pa == pb { ra.len() + rb.len() } else { 0 };
                    if budget < cost {
                        // Remaining pairs are not analysed; say so.
                        diagnostics.truncated = true;
                        return;
                    }
                    budget -= cost;
                    if pa == pb && ranges_disjoint(ra, rb) {
                        exclusive = true;
                        break 'hops;
                    }
                }
            }
            if !exclusive {
                diagnostics.push(
                    signals[b].1,
                    Some(id),
                    Some(&signals[a].0.name),
                    Some(&signals[b].0.name),
                    DbcSeverity::Warning,
                    DbcDiagnosticKind::OverlappingSignals,
                );
            }
        }
    }
}

fn parse_message_header(line: &str) -> Option<(CanId, &str, u16)> {
    let (header, body) = line.split_once(':')?;
    let mut fields = header.split_whitespace();
    if fields.next()? != "BO_" {
        return None;
    }
    let encoded_id = fields.next()?.parse::<u32>().ok()?;
    let name = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    let length = body.split_whitespace().next()?.parse::<u16>().ok()?;
    if length > MAX_MESSAGE_BYTES {
        return None;
    }

    // DBC reserves bit 31 to mark extended CAN identifiers.
    let can_id = decode_dbc_id(encoded_id)?;
    Some((can_id, name, length))
}

fn is_independent_signals_header(line: &str) -> bool {
    let mut fields = line
        .split(|character: char| character.is_whitespace() || character == ':')
        .filter(|field| !field.is_empty())
        .skip(1);
    fields.next().and_then(|id| id.parse().ok()) == Some(INDEPENDENT_SIGNALS_ID)
        && fields.next() == Some(INDEPENDENT_SIGNALS_NAME)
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

fn parse_marker(token: &str) -> Option<Marker> {
    if token == "M" {
        return Some(Marker::Multiplexor);
    }
    let rest = token.strip_prefix('m')?;
    let (digits, multiplexor) = match rest.strip_suffix('M') {
        Some(digits) => (digits, true),
        None => (rest, false),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(Marker::Multiplexed {
        switch: digits.parse().ok()?,
        multiplexor,
    })
}

/// `None` if not even the name can be read. A signal with a problem only has its
/// name, so that statements about it still find it.
fn parse_signal(line: &str) -> Option<(DbcSignal, Marker, Option<DbcDiagnosticKind>)> {
    let (header, body) = line.split_once(':')?;
    let mut fields = header.split_whitespace();
    if fields.next() != Some("SG_") {
        return None;
    }
    let name = fields.next()?;
    let marker = match fields.next() {
        Some(token) => parse_marker(token),
        None => Some(Marker::Plain),
    }
    .filter(|_| fields.next().is_none());
    let parsed = match marker {
        Some(_) => parse_signal_body(name, body),
        None => Err(DbcDiagnosticKind::InvalidSignal),
    };
    let (signal, problem) = match parsed {
        Ok(signal) => (signal, None),
        Err(problem) => (placeholder(name)?, Some(problem)),
    };
    Some((signal, marker.unwrap_or(Marker::Plain), problem))
}

fn placeholder(name: &str) -> Option<DbcSignal> {
    parse_signal_body(name, "0|1@1+ (1,0) [0|0] \"\"").ok()
}

fn parse_signal_body(name: &str, body: &str) -> Result<DbcSignal, DbcDiagnosticKind> {
    let invalid = DbcDiagnosticKind::InvalidSignal;
    // Punctuation delimits these grammar elements independently of whitespace.
    let (geometry, scale_and_rest) = body.split_once('(').ok_or(invalid)?;
    let (scale, rest) = scale_and_rest.split_once(')').ok_or(invalid)?;
    let range_and_rest = rest.trim_start().strip_prefix('[').ok_or(invalid)?;
    let (range, rest) = range_and_rest.split_once(']').ok_or(invalid)?;
    let (start_bit, bit_length, byte_order, signedness) =
        parse_geometry(geometry).ok_or(invalid)?;
    let (factor, offset) = parse_scale(scale).ok_or(invalid)?;
    let (minimum, maximum) = parse_range(range).ok_or(invalid)?;
    let unit = quoted_prefix(rest.trim_start()).ok_or(invalid)?;
    let unit = unquote(unit).ok_or(invalid)?;

    let bit_length = u8::try_from(bit_length)
        .ok()
        .filter(|&bits| bits <= 64)
        .ok_or(DbcDiagnosticKind::SignalTooWide)?;
    let layout =
        DbcSignalLayout::new(start_bit, bit_length, byte_order, signedness).map_err(|error| {
            match error {
                DbcDecodeError::OutOfFrame => DbcDiagnosticKind::SignalOutOfMessage,
                _ => invalid,
            }
        })?;
    let conversion = DbcPhysicalConversion::new(factor, offset).map_err(|_| invalid)?;
    Ok(DbcSignal {
        name: name.to_owned(),
        layout,
        conversion,
        unit,
        minimum,
        maximum,
        is_multiplexor: false,
        multiplex: None,
        value_table: Vec::new(),
        start_value: None,
    })
}

/// Derives a name from the declared start bit, which stays the same when other
/// signals are added to or removed from the file.
fn unique_signal_name(names: &HashMap<String, usize>, name: &str, declaration: &str) -> String {
    let start_bit = declaration
        .split_once(':')
        .and_then(|(_, body)| body.split_once('|'))
        .map_or("", |(start, _)| start.trim());
    let mut unique = format!("{name}_bit{start_bit}");
    while names.contains_key(&unique) {
        unique.push('_');
    }
    unique
}

/// Finds a complete leading quoted string, including the quotes.
fn quoted_prefix(value: &str) -> Option<&str> {
    let rest = value.strip_prefix('"')?;
    let mut escaped = false;
    for (index, character) in rest.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            return value.get(..index + 2);
        }
    }
    None
}

fn parse_range(value: &str) -> Option<(f64, f64)> {
    let (minimum, maximum) = value.split_once('|')?;
    let minimum = minimum.trim().parse::<f64>().ok()?;
    let maximum = maximum.trim().parse::<f64>().ok()?;
    (minimum.is_finite() && maximum.is_finite()).then_some((minimum, maximum))
}

fn parse_geometry(value: &str) -> Option<(u16, u16, DbcByteOrder, DbcSignedness)> {
    let (start, remaining) = value.split_once('|')?;
    let (width, order_sign) = remaining.split_once('@')?;
    let order_sign = order_sign.trim_start();
    let (order, sign) = if let Some(sign) = order_sign.strip_prefix('1') {
        ("1", sign)
    } else {
        ("0", order_sign.strip_prefix('0')?)
    };
    let start = start.trim().parse().ok()?;
    let width = width.trim().parse().ok()?;
    let order = match order {
        "1" => DbcByteOrder::Intel,
        "0" => DbcByteOrder::Motorola,
        _ => return None,
    };
    let sign = match sign.trim() {
        "+" => DbcSignedness::Unsigned,
        "-" => DbcSignedness::Signed,
        _ => return None,
    };
    Some((start, width, order, sign))
}

fn parse_scale(value: &str) -> Option<(f64, f64)> {
    let (factor, offset) = value.split_once(',')?;
    let factor = factor.trim().parse::<f64>().ok()?;
    let offset = offset.trim().parse::<f64>().ok()?;
    if !factor.is_finite() || !offset.is_finite() {
        return None;
    }
    Some((factor, offset))
}

/// Value type of a `SIG_VALTYPE_` statement that cannot be read.
const UNKNOWN_VALUE_TYPE: u8 = u8::MAX;

/// `None` if the message or signal cannot be read. The colon is optional: the
/// file format does not have it, but Vector tools write it.
fn parse_value_type(line: &str) -> Option<(u32, &str, u8)> {
    let mut fields = line
        .split(|character: char| character.is_whitespace() || character == ':')
        .filter(|field| !field.is_empty());
    if fields.next()? != "SIG_VALTYPE_" {
        return None;
    }
    let message_id = fields.next()?.parse::<u32>().ok()?;
    let signal_name = fields.next().filter(|name| !name.contains(';'))?;
    let value: String = fields.collect::<Vec<_>>().join(" ");
    let value_type = value
        .strip_suffix(';')
        .and_then(|value| value.trim().parse::<u8>().ok())
        // 0 = integer, 1 = float32, 2 = float64.
        .filter(|&value_type| value_type <= 2)
        .unwrap_or(UNKNOWN_VALUE_TYPE);
    Some((message_id, signal_name, value_type))
}

fn is_attribute_directive(line: &str) -> bool {
    matches!(
        line.split_whitespace().next(),
        Some("BA_DEF_" | "BA_DEF_DEF_" | "BA_" | "BA_DEF_REL_" | "BA_REL_" | "BA_DEF_DEF_REL_")
    )
}

/// Parses a single-line attribute statement. A statement without its
/// semicolon on the same line is skipped with a warning rather than read
/// across lines, so a malformed attribute can never abort the import.
fn collect_attribute(
    line: usize,
    raw_line: &str,
    statements: &mut Vec<(usize, AttributeStatement)>,
    diagnostics: &mut Diagnostics,
) {
    let parsed = statement_end_index(raw_line)
        .filter(|end| raw_line[end + 1..].trim().is_empty())
        .ok_or(AttributeIssue::Invalid)
        .and_then(|end| tokenize(&raw_line[..end]).map_err(|_| AttributeIssue::Invalid))
        .and_then(|tokens| {
            // `BA_ "name" BO_ id value`: the pseudo message has no real target.
            if matches!(tokens.as_slice(), [_, _, scope, id, ..]
                if scope == "BO_" && id.parse() == Ok(INDEPENDENT_SIGNALS_ID))
            {
                return Ok(AttributeStatement::Ignored);
            }
            attributes::parse_statement(&tokens, decode_dbc_id)
        });
    match parsed {
        Ok(AttributeStatement::Ignored) => {}
        Ok(statement) => statements.push((line, statement)),
        Err(issue) => report_attribute(line, None, None, issue, diagnostics),
    }
}

fn report_attribute(
    line: usize,
    message: Option<CanId>,
    name: Option<&str>,
    issue: AttributeIssue,
    diagnostics: &mut Diagnostics,
) {
    let kind = match issue {
        AttributeIssue::Invalid => DbcDiagnosticKind::InvalidAttribute,
        AttributeIssue::Undefined => DbcDiagnosticKind::UndefinedAttribute,
        AttributeIssue::UnknownTarget => DbcDiagnosticKind::UnknownAttributeTarget,
        AttributeIssue::Duplicate => DbcDiagnosticKind::DuplicateAttribute,
        AttributeIssue::Limit => DbcDiagnosticKind::StatementLimitExceeded,
    };
    diagnostics.push(line, message, name, None, DbcSeverity::Warning, kind);
}

/// Raw `GenSigStartValue` numbers of one file.
#[derive(Default)]
struct StartValues {
    assigned: HashMap<CanId, HashMap<String, f64>>,
    default: Option<f64>,
}

impl StartValues {
    /// Physical start value of `signal`, if it can store the raw one. Its
    /// value type must be final.
    fn physical(&self, id: CanId, signal: &DbcSignal) -> Option<f64> {
        let assigned = self.assigned.get(&id);
        let raw = assigned
            .and_then(|signals| signals.get(&signal.name).copied())
            .or(self.default)?;
        if signal.layout.value_type() == DbcValueType::Integer && raw.fract() != 0.0 {
            return None;
        }
        let physical = signal.conversion.convert_float(raw);
        signal
            .layout
            .physical_to_raw(signal.conversion, physical)
            .is_ok()
            .then_some(physical)
    }
}

/// Resolves definitions, then defaults, then message and signal assignments,
/// independent of their order in the file. Returns the valid definitions and
/// the start values of signals.
fn resolve_attributes(
    statements: Vec<(usize, AttributeStatement)>,
    metadata: &mut HashMap<CanId, DbcMessageMetadata>,
    diagnostics: &mut Diagnostics,
) -> (Vec<DbcAttributeDefinition>, StartValues) {
    let mut definitions: Vec<DbcAttributeDefinition> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut rest = Vec::new();
    for (line, statement) in statements {
        let AttributeStatement::Definition { scope, name, kind } = statement else {
            rest.push((line, statement));
            continue;
        };
        if by_name.contains_key(&name) {
            report_attribute(
                line,
                None,
                Some(&name),
                AttributeIssue::Duplicate,
                diagnostics,
            );
        } else if definitions.len() >= MAX_ATTRIBUTE_DEFINITIONS {
            report_attribute(line, None, Some(&name), AttributeIssue::Limit, diagnostics);
        } else {
            by_name.insert(name.clone(), definitions.len());
            definitions.push(DbcAttributeDefinition {
                name,
                scope,
                kind,
                default: None,
                line,
            });
        }
    }
    let mut defaulted = HashSet::new();
    let mut assignments = Vec::new();
    for (line, statement) in rest {
        match statement {
            AttributeStatement::Default { name, value } => {
                let Some(&index) = by_name.get(&name) else {
                    report_attribute(
                        line,
                        None,
                        Some(&name),
                        AttributeIssue::Undefined,
                        diagnostics,
                    );
                    continue;
                };
                if !defaulted.insert(index) {
                    report_attribute(
                        line,
                        None,
                        Some(&name),
                        AttributeIssue::Duplicate,
                        diagnostics,
                    );
                    continue;
                }
                if attributes::is_unset_enum_default(&definitions[index].kind, &value) {
                    continue;
                }
                match attributes::check_value(&definitions[index].kind, &value) {
                    Ok(value) => definitions[index].default = Some(value),
                    Err(issue) => report_attribute(line, None, Some(&name), issue, diagnostics),
                }
            }
            AttributeStatement::Assignment {
                name,
                scope,
                message,
                signal,
                value,
            } => assignments.push((line, name, scope, message, signal, value)),
            AttributeStatement::Definition { .. } | AttributeStatement::Ignored => {}
        }
    }
    let mut protocol = None;
    let mut start_values = StartValues::default();
    for (line, name, scope, message, signal, value) in assignments {
        let definition = by_name
            .get(&name)
            .map(|&index| &definitions[index])
            .filter(|definition| definition.scope == scope);
        let Some(definition) = definition else {
            report_attribute(
                line,
                message,
                Some(&name),
                AttributeIssue::Undefined,
                diagnostics,
            );
            continue;
        };
        let checked = match attributes::check_value(&definition.kind, &value) {
            Ok(checked) => checked,
            Err(issue) => {
                report_attribute(line, message, Some(&name), issue, diagnostics);
                continue;
            }
        };
        if scope == DbcAttributeScope::Network && name == PROTOCOL_ATTRIBUTE && protocol.is_none() {
            protocol = Some(checked);
            continue;
        }
        if let Some(signal) = signal {
            // Other signal attributes are checked only. The first value counts.
            if let Some((id, raw)) = message
                .filter(|_| name == START_VALUE_ATTRIBUTE)
                .zip(attributes::start_value(&checked))
            {
                let signals = start_values.assigned.entry(id).or_default();
                signals.entry(signal).or_insert(raw);
            }
            continue;
        }
        // Only message values are retained; other scopes are checked only.
        let Some(id) = message else {
            continue;
        };
        let Some(entry) = metadata.get_mut(&id) else {
            report_attribute(
                line,
                Some(id),
                Some(&name),
                AttributeIssue::UnknownTarget,
                diagnostics,
            );
            continue;
        };
        if entry.attributes.contains_key(&name) {
            report_attribute(
                line,
                Some(id),
                Some(&name),
                AttributeIssue::Duplicate,
                diagnostics,
            );
            continue;
        }
        entry.attributes.insert(name, checked);
    }
    let default = |scope: DbcAttributeScope, name: &str| {
        definitions
            .iter()
            .find(|definition| definition.scope == scope && definition.name == name)
            .and_then(|definition| definition.default.as_ref())
    };
    let default_cycle = default(DbcAttributeScope::Message, CYCLE_TIME_ATTRIBUTE);
    let default_format = default(DbcAttributeScope::Message, FRAME_FORMAT_ATTRIBUTE);
    let protocol = protocol
        .as_ref()
        .or(default(DbcAttributeScope::Network, PROTOCOL_ATTRIBUTE));
    for (id, entry) in metadata.iter_mut() {
        entry.cycle_time = entry
            .attributes
            .get(CYCLE_TIME_ATTRIBUTE)
            .or(default_cycle)
            .and_then(attributes::cycle_time);
        entry.j1939 = id.is_extended()
            && attributes::declares_j1939(
                entry
                    .attributes
                    .get(FRAME_FORMAT_ATTRIBUTE)
                    .or(default_format),
                protocol,
            );
    }
    start_values.default =
        default(DbcAttributeScope::Signal, START_VALUE_ATTRIBUTE).and_then(attributes::start_value);
    (definitions, start_values)
}

fn directive(line: &str, name: &str) -> bool {
    line.split_whitespace().next() == Some(name)
}

// A bare CM_ in the NS_ symbol list is not a comment declaration.
// Match tokens rather than literal spaces, and include global comments.
fn is_comment_declaration(line: &str) -> bool {
    let mut fields = line.split_whitespace();
    if fields.next() != Some("CM_") {
        return false;
    }
    fields.next().is_some_and(|target| {
        target.starts_with('"') || matches!(target, "BO_" | "SG_" | "EV_" | "BU_")
    })
}

#[derive(Default)]
struct CommentState {
    quoted: bool,
    escaped: bool,
}

fn comment_ends(line: &str, state: &mut CommentState) -> bool {
    for character in line.chars() {
        if state.escaped {
            state.escaped = false;
        } else if state.quoted && character == '\\' {
            state.escaped = true;
        } else if character == '"' {
            state.quoted = !state.quoted;
        } else if character == ';' && !state.quoted {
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
