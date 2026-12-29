//! Standalone, versioned send list file (DEV-012, REQ-TX-002 Proposed).
//!
//! The file stores the Send panel rows and the sequence drafts as a small,
//! human readable TOML document (`format = "canexus-send-list"`, `version = 1`).
//! It is independent of `canexus.toml`: that schema is untouched. The desktop
//! has no TOML dependency, so this module writes and reads a strict TOML
//! *subset* (tables of arrays, basic strings, integers, booleans, comments)
//! that is valid TOML for any standard parser.
//!
//! Safety rules (DEV-DEC-016): the file never contains arming, loading never
//! starts a job or sequence, and everything read is bounded and validated.
//! One bad row or sequence yields a diagnostic and is skipped; the others
//! load. A newer `version` is refused. Output is deterministic: rows and
//! sequences keep list order and keys are written in a fixed order.

// Draft structs are filled field by field from decoded keys.
#![allow(clippy::field_reassign_with_default)]

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::Path,
};

use canexus_core::trigger::condition::CompareOp;
use serde::Serialize;

use crate::{
    diagnostics::hex,
    send_engine::{RowId, MAX_DESKTOP_CHANNELS},
    send_model::{FrameFormat, SendMode, SendRow, MAX_ROWS},
    sequence_host::SeqId,
    sequence_model::{
        FrameSource, SequenceDraft, StepDraft, TimeoutDraft, MAX_DURATION_MS, MAX_SEQUENCES,
        MAX_STEPS,
    },
    trigger_model::{
        DirectionFilter, FrameDraft, LeafDraft, SignalDraft, SignalTestKind, COMPARE_OPS,
    },
};

/// Value of the `format` key.
pub const FORMAT: &str = "canexus-send-list";
/// Highest `version` this build reads and the one it writes.
pub const VERSION: i64 = 1;
/// Largest file read or written (4 MiB).
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Longest accepted row or sequence name, in characters.
pub const MAX_NAME_CHARS: usize = 64;
/// Longest accepted string value, in characters.
const MAX_STRING_CHARS: usize = 256;
/// Largest iteration/retry count accepted for loops (core default limit).
const MAX_LOOP_COUNT: u64 = 1_000_000;

/// Result of reading a file: the accepted content and what was skipped.
#[derive(Debug, Default, PartialEq)]
pub struct Loaded {
    /// Accepted rows, with ids allocated from the requested start id.
    pub rows: Vec<SendRow>,
    /// Accepted sequences, with ids allocated from the requested start id.
    pub sequences: Vec<SequenceDraft>,
    /// One message per skipped or partly ignored entry.
    pub diagnostics: Vec<String>,
}

// ---------------------------------------------------------------- writing

/// Row as it is stored: DBC rows are stored as the literal frame they encode.
fn literal(row: &SendRow) -> Result<SendRow, String> {
    let mut literal = row.clone();
    if let Some(binding) = &row.dbc {
        let frame = row
            .build_frame()
            .map_err(|e| format!("Row \"{}\": {e}", row.name))?;
        literal.id_text = format!("{:X}", binding.can_id.raw());
        literal.extended = binding.can_id.is_extended();
        literal.data_text = hex(frame.data());
        literal.dbc = None;
    }
    Ok(literal)
}

/// Fields of the written file, in the order they appear.
#[derive(Serialize)]
struct FileOut {
    format: &'static str,
    version: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    row: Vec<RowOut>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sequence: Vec<SequenceOut>,
}

#[derive(Serialize)]
struct RowOut {
    name: String,
    enabled: bool,
    channel: u32,
    id: String,
    ext: bool,
    fd: bool,
    brs: bool,
    remote: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    dlc: Option<u8>,
    data: String,
    mode: &'static str,
    period_ms: u64,
    delay_ms: u64,
    repetitions: u32,
}

#[derive(Serialize)]
struct SequenceOut {
    name: String,
    step: Vec<StepOut>,
}

/// One step; keys that do not apply to its kind are omitted.
#[derive(Default, Serialize)]
struct StepOut {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    row: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    condition: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ext: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fd: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    brs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dlc: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mask: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    direction: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    op: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_timeout: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_target: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_retries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<u32>,
}

/// Renders rows and sequences. Fails with a message naming the first entry
/// that cannot be stored (nothing is written then).
pub fn render(rows: &[SendRow], sequences: &[SequenceDraft]) -> Result<String, String> {
    if rows.len() > MAX_ROWS {
        return Err(format!("At most {MAX_ROWS} rows can be saved"));
    }
    if sequences.len() > MAX_SEQUENCES {
        return Err(format!("At most {MAX_SEQUENCES} sequences can be saved"));
    }
    let mut stored = Vec::with_capacity(rows.len());
    let mut names: HashMap<RowId, &str> = HashMap::new();
    let mut seen = HashSet::new();
    for row in rows {
        let literal = literal(row)?;
        validate_row(&literal).map_err(|e| format!("Row \"{}\": {e}", row.name))?;
        if !seen.insert(row.name.as_str()) {
            return Err(format!(
                "Row name \"{}\" is used twice; names must be unique to save",
                row.name
            ));
        }
        names.insert(row.id, row.name.as_str());
        stored.push(literal);
    }
    let mut sequence_out = Vec::with_capacity(sequences.len());
    for sequence in sequences {
        check_sequence(sequence).map_err(|e| format!("Sequence \"{}\": {e}", sequence.name))?;
        let mut step = Vec::with_capacity(sequence.steps.len());
        for (index, draft) in sequence.steps.iter().enumerate() {
            step.push(
                render_step(draft, &names).map_err(|e| {
                    format!("Sequence \"{}\" step {}: {e}", sequence.name, index + 1)
                })?,
            );
        }
        sequence_out.push(SequenceOut {
            name: sequence.name.clone(),
            step,
        });
    }
    let file = FileOut {
        format: FORMAT,
        version: VERSION,
        row: stored
            .iter()
            .map(|row| RowOut {
                name: row.name.clone(),
                enabled: row.enabled,
                channel: row.channel,
                id: row.id_text.clone(),
                ext: row.extended,
                fd: row.format == FrameFormat::Fd,
                brs: row.brs,
                remote: false,
                dlc: row.parse_data().ok().map(|(_, dlc)| dlc),
                data: row.data_text.clone(),
                mode: match row.mode {
                    SendMode::OneShot => "one-shot",
                    SendMode::Cyclic => "cyclic",
                },
                period_ms: row.period_ms,
                delay_ms: row.delay_ms,
                repetitions: row.repetitions,
            })
            .collect(),
        sequence: sequence_out,
    };
    let body = toml::to_string(&file).map_err(|e| format!("Cannot encode the send list: {e}"))?;
    let out = format!(
        "# CANexus send list. Arming is never stored; loading never starts anything.\n{body}"
    );
    if out.len() as u64 > MAX_FILE_BYTES {
        return Err("The send list is larger than 4 MiB".to_owned());
    }
    Ok(out)
}

fn render_step(step: &StepDraft, names: &HashMap<RowId, &str>) -> Result<StepOut, String> {
    let mut out = StepOut::default();
    match step {
        StepDraft::Send(source) => {
            out.kind = "send";
            match source {
                FrameSource::Row(None) => {}
                FrameSource::Row(Some(id)) => {
                    let name = names
                        .get(id)
                        .ok_or("it references a Send row that no longer exists")?;
                    out.row = Some((*name).to_owned());
                }
                FrameSource::Inline(row) => {
                    let row = literal(row)?;
                    validate_frame(&row)?;
                    out.name = Some(row.name.clone());
                    out.channel = Some(row.channel);
                    out.id = Some(row.id_text.clone());
                    out.ext = Some(row.extended);
                    out.fd = Some(row.format == FrameFormat::Fd);
                    out.brs = Some(row.brs);
                    out.remote = Some(false);
                    out.dlc = row.parse_data().ok().map(|(_, dlc)| dlc);
                    out.data = Some(row.data_text.clone());
                }
            }
        }
        StepDraft::Wait { ms } => {
            out.kind = "wait";
            out.ms = Some(*ms);
        }
        StepDraft::WaitFor {
            leaf,
            timeout_ms,
            on_timeout,
        } => {
            out.kind = "wait_for";
            out.timeout_ms = Some(*timeout_ms);
            match on_timeout {
                TimeoutDraft::Fail => out.on_timeout = Some("fail"),
                TimeoutDraft::Continue => out.on_timeout = Some("continue"),
                TimeoutDraft::Goto { target, retries } => {
                    out.on_timeout = Some("goto");
                    out.timeout_target = Some(target + 1);
                    out.timeout_retries = Some(*retries);
                }
            }
            match leaf {
                LeafDraft::Frame(frame) => {
                    out.condition = Some("frame");
                    out.channel = frame.channel;
                    out.id = Some(frame.id_text.clone());
                    out.ext = Some(frame.extended);
                    out.data = Some(frame.data_text.clone());
                    out.mask = Some(frame.mask_text.clone());
                    out.direction = Some(direction_name(frame.direction));
                }
                LeafDraft::Signal(signal) => {
                    out.condition = Some("signal");
                    out.signal = Some(signal.signal.clone());
                    out.channel = Some(signal.channel);
                    out.test = Some(test_name(signal.test.kind));
                    out.op = Some(op_name(signal.test.op));
                    out.value = Some(signal.test.value_text.clone());
                }
                _ => return Err("only frame and signal conditions can be saved".to_owned()),
            }
        }
        StepDraft::Goto { target, count } => {
            out.kind = "goto";
            out.target = Some(target + 1);
            out.count = Some(*count);
        }
        StepDraft::Stop => out.kind = "stop",
    }
    Ok(out)
}

const fn direction_name(direction: DirectionFilter) -> &'static str {
    match direction {
        DirectionFilter::Any => "any",
        DirectionFilter::Rx => "rx",
        DirectionFilter::Tx => "tx",
    }
}

const fn test_name(test: SignalTestKind) -> &'static str {
    match test {
        SignalTestKind::Compare => "compare",
        SignalTestKind::Rising => "rising",
        SignalTestKind::Falling => "falling",
        SignalTestKind::Crossing => "crossing",
    }
}

fn op_name(op: CompareOp) -> &'static str {
    COMPARE_OPS
        .iter()
        .find(|(candidate, _)| *candidate == op)
        .map_or("==", |(_, text)| *text)
}

// ------------------------------------------------------------ validation

fn check_text(text: &str, what: &str) -> Result<(), String> {
    if text.chars().count() > MAX_STRING_CHARS {
        return Err(format!(
            "{what} is longer than {MAX_STRING_CHARS} characters"
        ));
    }
    Ok(())
}

fn validate_frame(row: &SendRow) -> Result<(), String> {
    if row.channel >= MAX_DESKTOP_CHANNELS {
        return Err(format!("CAN {} is not a desktop channel", row.channel + 1));
    }
    check_text(&row.id_text, "ID")?;
    check_text(&row.data_text, "data")?;
    row.parse_id()?;
    row.parse_data()?;
    Ok(())
}

fn validate_row(row: &SendRow) -> Result<(), String> {
    let name = row.name.trim();
    if name.is_empty() || row.name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("name must be 1 to {MAX_NAME_CHARS} characters"));
    }
    validate_frame(row)?;
    row.schedule().map(|_| ())
}

/// Structural checks shared by saving and loading a sequence (everything
/// except row references).
fn check_sequence(sequence: &SequenceDraft) -> Result<(), String> {
    if sequence.name.trim().is_empty() || sequence.name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("name must be 1 to {MAX_NAME_CHARS} characters"));
    }
    if sequence.steps.len() > MAX_STEPS {
        return Err(format!("at most {MAX_STEPS} steps"));
    }
    let len = sequence.steps.len();
    let duration = |ms: u64, what: &str| {
        if (1..=MAX_DURATION_MS).contains(&ms) {
            Ok(())
        } else {
            Err(format!("{what} must be 1 to {MAX_DURATION_MS} ms"))
        }
    };
    let count = |n: u32, what: &str| {
        if (1..=MAX_LOOP_COUNT).contains(&u64::from(n)) {
            Ok(())
        } else {
            Err(format!("{what} must be 1 to {MAX_LOOP_COUNT}"))
        }
    };
    let target = |t: usize| {
        if t < len {
            Ok(())
        } else {
            Err(format!(
                "target step {} does not exist",
                t.saturating_add(1)
            ))
        }
    };
    for (index, step) in sequence.steps.iter().enumerate() {
        let number = index + 1;
        let result = match step {
            StepDraft::Send(FrameSource::Inline(row)) => validate_frame(row),
            StepDraft::Send(FrameSource::Row(_)) | StepDraft::Stop => Ok(()),
            StepDraft::Wait { ms } => duration(*ms, "wait"),
            StepDraft::Goto {
                target: t,
                count: n,
            } => target(*t).and_then(|()| count(*n, "count")),
            StepDraft::WaitFor {
                leaf,
                timeout_ms,
                on_timeout,
            } => duration(*timeout_ms, "timeout")
                .and_then(|()| match on_timeout {
                    TimeoutDraft::Goto { target: t, retries } => {
                        target(*t).and_then(|()| count(*retries, "retries"))
                    }
                    _ => Ok(()),
                })
                .and_then(|()| match leaf {
                    LeafDraft::Frame(frame) => {
                        check_frame_text(frame)?;
                        leaf.condition().map(|_| ())
                    }
                    LeafDraft::Signal(signal) => {
                        check_text(&signal.signal, "signal name")?;
                        check_text(&signal.test.value_text, "value")
                    }
                    _ => Err("only frame and signal conditions can be waited for".to_owned()),
                }),
        };
        result.map_err(|e| format!("step {number}: {e}"))?;
    }
    Ok(())
}

fn check_frame_text(frame: &FrameDraft) -> Result<(), String> {
    check_text(&frame.id_text, "ID")?;
    check_text(&frame.data_text, "data")?;
    check_text(&frame.mask_text, "mask")
}

// ---------------------------------------------------------------- parsing

#[derive(Clone, Debug, PartialEq)]
enum Val {
    Str(String),
    Int(i64),
    Bool(bool),
}

/// One `[[table]]`: its key/value pairs and the first syntax error.
#[derive(Default)]
struct Entry {
    line: usize,
    table: BTreeMap<String, Val>,
    error: Option<String>,
}

impl Entry {
    fn fail(&mut self, message: String) {
        if self.error.is_none() {
            self.error = Some(message);
        }
    }

    fn str_opt(&mut self, key: &str) -> Result<Option<String>, String> {
        match self.table.remove(key) {
            None => Ok(None),
            Some(Val::Str(s)) => Ok(Some(s)),
            Some(_) => Err(format!("`{key}` must be a string")),
        }
    }

    fn str_req(&mut self, key: &str) -> Result<String, String> {
        self.str_opt(key)?.ok_or_else(|| format!("missing `{key}`"))
    }

    fn bool_or(&mut self, key: &str, default: bool) -> Result<bool, String> {
        match self.table.remove(key) {
            None => Ok(default),
            Some(Val::Bool(b)) => Ok(b),
            Some(_) => Err(format!("`{key}` must be true or false")),
        }
    }

    fn int_opt(&mut self, key: &str) -> Result<Option<u64>, String> {
        match self.table.remove(key) {
            None => Ok(None),
            Some(Val::Int(i)) => u64::try_from(i)
                .map(Some)
                .map_err(|_| format!("`{key}` must not be negative")),
            Some(_) => Err(format!("`{key}` must be an integer")),
        }
    }

    fn u32_or(&mut self, key: &str, default: u32) -> Result<u32, String> {
        self.int_opt(key)?.map_or(Ok(default), |v| {
            u32::try_from(v).map_err(|_| format!("`{key}` is too large"))
        })
    }

    fn u64_or(&mut self, key: &str, default: u64) -> Result<u64, String> {
        Ok(self.int_opt(key)?.unwrap_or(default))
    }

    /// Keys nobody consumed (reported, never fatal: forward compatible).
    fn unknown(&self) -> Vec<&str> {
        self.table.keys().map(String::as_str).collect()
    }
}

#[derive(Default)]
struct Parsed {
    top: Entry,
    rows: Vec<Entry>,
    sequences: Vec<(Entry, Vec<Entry>)>,
    diagnostics: Vec<String>,
}

/// Converts one TOML table into an entry. Only strings, integers and
/// booleans are accepted as values; keys in `skip` are left out.
fn entry_from(value: &toml::Value, ordinal: usize, skip: &[&str]) -> Entry {
    let mut entry = Entry {
        line: ordinal,
        ..Entry::default()
    };
    let Some(table) = value.as_table() else {
        entry.fail("it is not a table".to_owned());
        return entry;
    };
    for (key, value) in table {
        if skip.contains(&key.as_str()) {
            continue;
        }
        match value {
            toml::Value::String(s) => {
                if s.chars().count() > MAX_STRING_CHARS {
                    entry.fail(format!(
                        "`{key}` is longer than {MAX_STRING_CHARS} characters"
                    ));
                }
                entry.table.insert(key.clone(), Val::Str(s.clone()));
            }
            toml::Value::Integer(i) => {
                entry.table.insert(key.clone(), Val::Int(*i));
            }
            toml::Value::Boolean(b) => {
                entry.table.insert(key.clone(), Val::Bool(*b));
            }
            _ => entry.fail(format!("`{key}` must be a string, integer or boolean")),
        }
    }
    entry
}

/// Parses the TOML document and splits it into entries. Only a syntax error
/// of the whole document is fatal; every row, sequence and step becomes its
/// own entry that is converted (and may fail) individually. Standard TOML
/// forms such as inline tables and inline arrays of tables are accepted.
fn parse_document(text: &str) -> Result<Parsed, String> {
    let root: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| format!("Not a valid TOML file: {e}"))?;
    let mut parsed = Parsed::default();
    let root_value = toml::Value::Table(root);
    let root = root_value.as_table().ok_or("Not a valid TOML file")?;
    parsed.top = entry_from(&root_value, 0, &["row", "sequence"]);
    // Only format and version matter for the header; other top-level keys are
    // reported later as unknown, whatever their type.
    for key in root.keys() {
        if matches!(key.as_str(), "format" | "version" | "row" | "sequence") {
            continue;
        }
        parsed.top.table.remove(key);
        parsed
            .diagnostics
            .push(format!("unknown top-level key `{key}` ignored"));
    }
    parsed.top.error = None;
    if let Some(value) = root.get("row") {
        match value.as_array() {
            Some(items) => {
                if items.len() > MAX_ROWS {
                    parsed.diagnostics.push(format!(
                        "more than {MAX_ROWS} rows; the extra rows are ignored"
                    ));
                }
                for (index, item) in items.iter().take(MAX_ROWS).enumerate() {
                    parsed.rows.push(entry_from(item, index + 1, &[]));
                }
            }
            None => parsed
                .diagnostics
                .push("`row` must be an array of tables; ignored".to_owned()),
        }
    }
    if let Some(value) = root.get("sequence") {
        match value.as_array() {
            Some(items) => {
                if items.len() > MAX_SEQUENCES {
                    parsed.diagnostics.push(format!(
                        "more than {MAX_SEQUENCES} sequences; the extra sequences are ignored"
                    ));
                }
                for (index, item) in items.iter().take(MAX_SEQUENCES).enumerate() {
                    let mut head = entry_from(item, index + 1, &["step"]);
                    let mut steps = Vec::new();
                    match item.get("step") {
                        None => {}
                        Some(toml::Value::Array(list)) => {
                            if list.len() > MAX_STEPS {
                                head.fail(format!("more than {MAX_STEPS} steps"));
                            }
                            for (n, step) in list.iter().take(MAX_STEPS).enumerate() {
                                steps.push(entry_from(step, n + 1, &[]));
                            }
                        }
                        Some(_) => head.fail("`step` must be an array of tables".to_owned()),
                    }
                    parsed.sequences.push((head, steps));
                }
            }
            None => parsed
                .diagnostics
                .push("`sequence` must be an array of tables; ignored".to_owned()),
        }
    }
    Ok(parsed)
}

fn decode_frame(entry: &mut Entry, row: &mut SendRow) -> Result<(), String> {
    row.channel = entry.u32_or("channel", row.channel)?;
    row.id_text = entry.str_req("id")?;
    row.extended = entry.bool_or("ext", false)?;
    let fd = entry.bool_or("fd", false)?;
    row.format = if fd {
        FrameFormat::Fd
    } else {
        FrameFormat::Classic
    };
    row.brs = entry.bool_or("brs", false)?;
    if entry.bool_or("remote", false)? {
        return Err("remote frames are not supported".to_owned());
    }
    let dlc = entry.int_opt("dlc")?;
    row.data_text = entry.str_req("data")?;
    validate_frame(row)?;
    if let Some(dlc) = dlc {
        let (_, actual) = row.parse_data()?;
        if dlc != u64::from(actual) {
            return Err(format!(
                "`dlc` {dlc} does not match the data (DLC {actual})"
            ));
        }
    }
    Ok(())
}

fn decode_row(entry: &mut Entry, id: RowId) -> Result<SendRow, String> {
    let mut row = SendRow::new_frame(id);
    row.name = entry.str_req("name")?;
    row.enabled = entry.bool_or("enabled", true)?;
    decode_frame(entry, &mut row)?;
    row.mode = match entry.str_opt("mode")?.as_deref() {
        None | Some("one-shot") => SendMode::OneShot,
        Some("cyclic") => SendMode::Cyclic,
        Some(other) => return Err(format!("unknown mode \"{other}\"")),
    };
    row.period_ms = entry.u64_or("period_ms", row.period_ms)?;
    row.delay_ms = entry.u64_or("delay_ms", row.delay_ms)?;
    row.repetitions = entry.u32_or("repetitions", row.repetitions)?;
    validate_row(&row)?;
    Ok(row)
}

fn one_based(entry: &mut Entry, key: &str) -> Result<usize, String> {
    let value = entry
        .int_opt(key)?
        .ok_or_else(|| format!("missing `{key}`"))?;
    usize::try_from(value)
        .ok()
        .and_then(|v| v.checked_sub(1))
        .ok_or_else(|| format!("`{key}` must be 1 or more"))
}

fn decode_step(entry: &mut Entry, rows: &HashMap<String, RowId>) -> Result<StepDraft, String> {
    let kind = entry.str_req("kind")?;
    match kind.as_str() {
        "send" => {
            if let Some(name) = entry.str_opt("row")? {
                let id = rows
                    .get(&name)
                    .ok_or_else(|| format!("unknown Send row \"{name}\""))?;
                return Ok(StepDraft::Send(FrameSource::Row(Some(*id))));
            }
            if entry.table.is_empty() {
                return Ok(StepDraft::Send(FrameSource::Row(None)));
            }
            let mut row = SendRow::new_frame(0);
            row.name = entry.str_req("name")?;
            decode_frame(entry, &mut row)?;
            Ok(StepDraft::Send(FrameSource::Inline(Box::new(row))))
        }
        "wait" => Ok(StepDraft::Wait {
            ms: entry.int_opt("ms")?.ok_or("missing `ms`")?,
        }),
        "stop" => Ok(StepDraft::Stop),
        "goto" => Ok(StepDraft::Goto {
            target: one_based(entry, "target")?,
            count: entry.u32_or("count", 1)?,
        }),
        "wait_for" => {
            let timeout_ms = entry.int_opt("timeout_ms")?.ok_or("missing `timeout_ms`")?;
            let on_timeout = match entry.str_opt("on_timeout")?.as_deref() {
                None | Some("fail") => TimeoutDraft::Fail,
                Some("continue") => TimeoutDraft::Continue,
                Some("goto") => TimeoutDraft::Goto {
                    target: one_based(entry, "timeout_target")?,
                    retries: entry.u32_or("timeout_retries", 1)?,
                },
                Some(other) => return Err(format!("unknown on_timeout \"{other}\"")),
            };
            let leaf = match entry.str_req("condition")?.as_str() {
                "frame" => {
                    let mut frame = FrameDraft::default();
                    frame.channel = entry
                        .int_opt("channel")?
                        .map(|c| u32::try_from(c).map_err(|_| "`channel` is too large"))
                        .transpose()?;
                    frame.id_text = entry.str_opt("id")?.unwrap_or_default();
                    frame.extended = entry.bool_or("ext", false)?;
                    frame.data_text = entry.str_opt("data")?.unwrap_or_default();
                    frame.mask_text = entry.str_opt("mask")?.unwrap_or_default();
                    frame.direction = match entry.str_opt("direction")?.as_deref() {
                        None | Some("rx") => DirectionFilter::Rx,
                        Some("any") => DirectionFilter::Any,
                        Some("tx") => DirectionFilter::Tx,
                        Some(other) => return Err(format!("unknown direction \"{other}\"")),
                    };
                    LeafDraft::Frame(frame)
                }
                "signal" => {
                    let mut signal = SignalDraft::default();
                    signal.signal = entry.str_req("signal")?;
                    signal.channel = entry.u32_or("channel", 0)?;
                    signal.test.kind = match entry.str_req("test")?.as_str() {
                        "compare" => SignalTestKind::Compare,
                        "rising" => SignalTestKind::Rising,
                        "falling" => SignalTestKind::Falling,
                        "crossing" => SignalTestKind::Crossing,
                        other => return Err(format!("unknown test \"{other}\"")),
                    };
                    let op = entry.str_opt("op")?.unwrap_or_else(|| ">".to_owned());
                    signal.test.op = COMPARE_OPS
                        .iter()
                        .find(|(_, text)| *text == op)
                        .map(|(op, _)| *op)
                        .ok_or_else(|| format!("unknown operator \"{op}\""))?;
                    signal.test.value_text = entry.str_req("value")?;
                    LeafDraft::Signal(signal)
                }
                other => return Err(format!("unknown condition \"{other}\"")),
            };
            Ok(StepDraft::WaitFor {
                leaf,
                timeout_ms,
                on_timeout,
            })
        }
        other => Err(format!("unknown step kind \"{other}\"")),
    }
}

fn check_header(parsed: &mut Parsed) -> Result<(), String> {
    if let Some(error) = &parsed.top.error {
        return Err(format!("Not a CANexus send list: {error}"));
    }
    match parsed.top.str_opt("format") {
        Ok(Some(format)) if format == FORMAT => {}
        _ => {
            return Err(format!(
                "Not a CANexus send list (missing format = \"{FORMAT}\")"
            ))
        }
    }
    match parsed.top.table.remove("version") {
        Some(Val::Int(version)) if version > VERSION => Err(format!(
            "The send list has version {version}; this build reads up to version {VERSION}. \
             Update CANexus Studio to open it."
        )),
        Some(Val::Int(version)) if version >= 1 => Ok(()),
        _ => Err("The send list has no valid `version`".to_owned()),
    }
}

/// Parses a send list. Fatal problems (wrong format, newer version, oversize)
/// return `Err`; bad entries become diagnostics and are skipped. Accepted
/// rows get ids from `first_row_id`, sequences from `first_seq_id`.
pub fn parse(text: &str, first_row_id: RowId, first_seq_id: SeqId) -> Result<Loaded, String> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err("The send list is larger than 4 MiB".to_owned());
    }
    let mut parsed = parse_document(text)?;
    check_header(&mut parsed)?;
    let mut loaded = Loaded {
        diagnostics: std::mem::take(&mut parsed.diagnostics),
        ..Loaded::default()
    };
    for key in parsed.top.unknown() {
        loaded
            .diagnostics
            .push(format!("unknown top-level key `{key}` ignored"));
    }
    let mut ids: HashMap<String, RowId> = HashMap::new();
    let mut next_row = first_row_id;
    for mut entry in parsed.rows {
        let line = entry.line;
        let result = match entry.error.take() {
            Some(error) => Err(error),
            None => decode_row(&mut entry, next_row),
        };
        match result {
            Ok(row) if ids.contains_key(&row.name) => loaded.diagnostics.push(format!(
                "row #{line}: row \"{}\" skipped: name is used twice",
                row.name
            )),
            Ok(row) => {
                ids.insert(row.name.clone(), row.id);
                note_unknown(&mut loaded.diagnostics, line, &entry);
                next_row = next_row.saturating_add(1);
                loaded.rows.push(row);
            }
            Err(error) => loaded
                .diagnostics
                .push(format!("row #{line}: row skipped: {error}")),
        }
    }
    let mut next_seq = first_seq_id;
    for (mut head, steps) in parsed.sequences {
        let line = head.line;
        match decode_sequence(&mut head, steps, &ids, next_seq) {
            Ok(sequence) => {
                note_unknown(&mut loaded.diagnostics, line, &head);
                next_seq = next_seq.saturating_add(1);
                loaded.sequences.push(sequence);
            }
            Err(error) => loaded
                .diagnostics
                .push(format!("sequence #{line}: sequence skipped: {error}")),
        }
    }
    Ok(loaded)
}

fn note_unknown(diagnostics: &mut Vec<String>, line: usize, entry: &Entry) {
    for key in entry.unknown() {
        diagnostics.push(format!("#{line}: unknown key `{key}` ignored"));
    }
}

fn decode_sequence(
    head: &mut Entry,
    steps: Vec<Entry>,
    rows: &HashMap<String, RowId>,
    id: SeqId,
) -> Result<SequenceDraft, String> {
    if let Some(error) = head.error.take() {
        return Err(error);
    }
    let mut sequence = SequenceDraft::new(id);
    sequence.name = head.str_req("name")?;
    sequence.steps.clear();
    for (index, mut entry) in steps.into_iter().enumerate() {
        if let Some(error) = entry.error.take() {
            return Err(format!("step {}: {error}", index + 1));
        }
        let step = decode_step(&mut entry, rows).map_err(|e| format!("step {}: {e}", index + 1))?;
        if let Some(key) = entry.unknown().first() {
            return Err(format!("step {}: unknown key `{key}`", index + 1));
        }
        sequence.steps.push(step);
    }
    check_sequence(&sequence)?;
    Ok(sequence)
}

// ------------------------------------------------------------------ files

/// Reads at most [`MAX_FILE_BYTES`] of `path` as UTF-8 text.
pub(crate) fn read_bounded(path: &Path) -> Result<String, String> {
    // Refuse FIFOs, devices and directories before opening: opening or
    // reading them could block the UI thread.
    let meta = fs::metadata(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("{} is larger than 4 MiB", path.display()));
    }
    let file = fs::File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("{} is larger than 4 MiB", path.display()));
    }
    String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8 text", path.display()))
}

/// Reads and parses a send list file. The read is bounded (4 MiB) and
/// synchronous: typical lists are a few KiB, so it is fast enough for the UI
/// thread.
pub fn load_file(path: &Path, first_row_id: RowId, first_seq_id: SeqId) -> Result<Loaded, String> {
    parse(&read_bounded(path)?, first_row_id, first_seq_id)
}

/// Writes the send list atomically (temporary file in the target directory,
/// then rename). An existing file is replaced only if it is itself a readable
/// send list of a version this build understands; anything else is never
/// overwritten. Returns the number of bytes written. Bounded and synchronous
/// like [`load_file`].
pub fn save_file(
    path: &Path,
    rows: &[SendRow],
    sequences: &[SequenceDraft],
) -> Result<usize, String> {
    let text = render(rows, sequences)?;
    replace_file(path, &text, "send list", |existing| {
        parse(existing, 1, 1).map(|_| ())
    })?;
    Ok(text.len())
}

/// Writes `text` atomically. An existing file is replaced only if `known`
/// accepts its content as a `kind`; anything else is left untouched.
pub(crate) fn replace_file(
    path: &Path,
    text: &str,
    kind: &str,
    known: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    let existing = match fs::symlink_metadata(path) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Cannot inspect {}: {e}", path.display())),
    };
    if let Some(meta) = &existing {
        // A symlink is followed for the content check only when it points
        // to a regular file; read_bounded refuses anything else.
        if !meta.is_file() && !meta.file_type().is_symlink() {
            return Err(format!(
                "{} exists and is not a regular file; nothing was overwritten. \
                 Choose a new path.",
                path.display()
            ));
        }
        read_bounded(path)
            .and_then(|existing| known(&existing))
            .map_err(|e| {
                format!(
                    "{} exists and is not a readable {kind} ({e}); nothing was overwritten. \
                     Choose a new path.",
                    path.display()
                )
            })?;
    }
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| format!("Cannot write in {}: {e}", dir.display()))?;
    temp.write_all(text.as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    if let Some(meta) = fs::metadata(path).ok().filter(|m| m.is_file()) {
        // Keep the permissions of the file that is being replaced.
        let _ = temp.as_file().set_permissions(meta.permissions());
    }
    temp.persist(path)
        .map_err(|e| format!("Cannot replace {}: {}", path.display(), e.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sequence_model::wait_leaf, trigger_model::LeafKind};

    fn row(id: RowId, name: &str) -> SendRow {
        let mut row = SendRow::new_frame(id);
        row.name = name.to_owned();
        row
    }

    fn sample() -> (Vec<SendRow>, Vec<SequenceDraft>) {
        let mut a = row(1, "Heartbeat");
        a.id_text = "1FFFFFF0".into();
        a.extended = true;
        a.set_format(FrameFormat::Fd);
        a.brs = true;
        a.data_text = "DE AD BE EF 01 02 03 04 05 06 07 08".into();
        a.mode = SendMode::Cyclic;
        a.period_ms = 250;
        a.delay_ms = 5;
        a.repetitions = 7;
        let mut b = row(2, "Quote \"x\" \\ é");
        b.enabled = false;
        b.channel = 1;
        let mut inline = SendRow::new_frame(0);
        inline.name = "Inline".into();
        inline.data_text = "01".into();
        let mut frame = FrameDraft::default();
        frame.channel = Some(1);
        frame.id_text = "7E8".into();
        frame.data_text = "02 41".into();
        frame.mask_text = "FF FF".into();
        frame.direction = DirectionFilter::Tx;
        let mut signal = SignalDraft::default();
        signal.signal = "Speed".into();
        signal.channel = 1;
        signal.test.kind = SignalTestKind::Crossing;
        signal.test.op = CompareOp::Le;
        signal.test.value_text = "12.5".into();
        let mut seq = SequenceDraft::new(1);
        seq.name = "Everything".into();
        seq.steps = vec![
            StepDraft::Send(FrameSource::Row(Some(2))),
            StepDraft::Send(FrameSource::Row(None)),
            StepDraft::Send(FrameSource::Inline(Box::new(inline))),
            StepDraft::Wait { ms: 20 },
            StepDraft::WaitFor {
                leaf: LeafDraft::Frame(frame),
                timeout_ms: 500,
                on_timeout: TimeoutDraft::Goto {
                    target: 0,
                    retries: 3,
                },
            },
            StepDraft::WaitFor {
                leaf: LeafDraft::Signal(signal),
                timeout_ms: 800,
                on_timeout: TimeoutDraft::Continue,
            },
            StepDraft::WaitFor {
                leaf: wait_leaf(LeafKind::Frame),
                timeout_ms: 1,
                on_timeout: TimeoutDraft::Fail,
            },
            StepDraft::Goto {
                target: 3,
                count: 2,
            },
            StepDraft::Stop,
        ];
        let mut second = SequenceDraft::new(2);
        second.name = "Second".into();
        (vec![a, b], vec![seq, second])
    }

    #[test]
    fn round_trip_keeps_rows_and_every_step_type() {
        let (rows, sequences) = sample();
        let text = render(&rows, &sequences).unwrap();
        let loaded = parse(&text, 1, 1).unwrap();
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert_eq!(loaded.rows, rows);
        assert_eq!(loaded.sequences, sequences);
    }

    #[test]
    fn ids_are_reallocated_and_references_follow() {
        let (rows, sequences) = sample();
        let text = render(&rows, &sequences).unwrap();
        let loaded = parse(&text, 40, 9).unwrap();
        assert_eq!(loaded.rows[0].id, 40);
        assert_eq!(loaded.rows[1].id, 41);
        assert_eq!(loaded.sequences[0].id, 9);
        assert_eq!(
            loaded.sequences[0].steps[0],
            StepDraft::Send(FrameSource::Row(Some(41)))
        );
    }

    #[test]
    fn output_is_deterministic_and_never_mentions_arming() {
        let (rows, sequences) = sample();
        let first = render(&rows, &sequences).unwrap();
        let again = render(&rows, &sequences).unwrap();
        assert_eq!(first, again);
        let reloaded = parse(&first, 1, 1).unwrap();
        assert_eq!(first, render(&reloaded.rows, &reloaded.sequences).unwrap());
        assert!(first.starts_with("# CANexus send list."));
        assert!(!first.to_lowercase().contains("armed = "));
        assert!(first.contains("format = \"canexus-send-list\"\nversion = 1\n"));
    }

    #[test]
    fn bad_entries_are_reported_and_skipped_while_others_load() {
        let text = "format = \"canexus-send-list\"\nversion = 1\n\
            [[row]]\nname = \"ok\"\nid = \"123\"\ndata = \"01\"\n\
            [[row]]\nname = \"bad id\"\nid = \"ZZZ\"\ndata = \"01\"\n\
            [[row]]\nname = \"remote\"\nid = \"1\"\ndata = \"\"\nremote = true\n\
            [[row]]\nname = \"ok\"\nid = \"1\"\ndata = \"\"\n\
                        [[row]]\nname = \"wrong dlc\"\nid = \"1\"\ndata = \"01\"\ndlc = 3\n\
            [[bogus]]\nx = 1\n\
            [[sequence]]\nname = \"good\"\n[[sequence.step]]\nkind = \"send\"\nrow = \"ok\"\n\
            [[sequence]]\nname = \"dangling\"\n[[sequence.step]]\nkind = \"send\"\nrow = \"gone\"\n\
            [[sequence]]\nname = \"loop\"\n[[sequence.step]]\nkind = \"goto\"\ntarget = 9\n";
        let loaded = parse(text, 1, 1).unwrap();
        assert_eq!(loaded.rows.len(), 1);
        assert_eq!(loaded.sequences.len(), 1);
        assert_eq!(loaded.sequences[0].name, "good");
        assert_eq!(loaded.diagnostics.len(), 7, "{:#?}", loaded.diagnostics);
        assert!(loaded
            .diagnostics
            .iter()
            .any(|d| d.contains("remote frames")));
        assert!(loaded
            .diagnostics
            .iter()
            .any(|d| d.contains("unknown Send row")));
        assert!(loaded.diagnostics.iter().any(|d| d.contains("used twice")));
    }

    #[test]
    fn hand_edited_files_with_inline_tables_and_arrays_load() {
        let text = r#"
format = "canexus-send-list"
version = 1
row = [
  { name = "A", id = "123", data = "01 02" },
  { name = "B", id = "7FF", data = "", enabled = false },
]
[[sequence]]
name = "S"
step = [
  { kind = "send", row = "A" },
  { kind = "wait", ms = 10 },
  { kind = "goto", target = 1, count = 2 },
]
"#;
        let loaded = parse(text, 1, 1).unwrap();
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert_eq!(loaded.rows.len(), 2);
        assert!(!loaded.rows[1].enabled);
        assert_eq!(loaded.sequences[0].steps.len(), 3);
    }

    #[test]
    fn a_syntax_error_in_the_document_is_refused() {
        let error = parse(
            "format = \"canexus-send-list\"\nversion = 1\n[[row]]\nname = \"x\n",
            1,
            1,
        )
        .unwrap_err();
        assert!(error.contains("Not a valid TOML"), "{error}");
    }

    #[test]
    fn wrong_format_and_newer_versions_are_refused() {
        assert!(parse("version = 1\n", 1, 1).is_err());
        assert!(parse("format = \"other\"\nversion = 1\n", 1, 1).is_err());
        let newer = parse("format = \"canexus-send-list\"\nversion = 2\n", 1, 1).unwrap_err();
        assert!(newer.contains("version 2"), "{newer}");
        assert!(parse("format = \"canexus-send-list\"\n", 1, 1).is_err());
        assert!(parse("format = \"canexus-send-list\"\nversion = 0\n", 1, 1).is_err());
    }

    #[test]
    fn oversize_files_are_refused_without_reading_them_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.toml");
        let mut text = String::from("format = \"canexus-send-list\"\nversion = 1\n# ");
        text.push_str(&"x".repeat(MAX_FILE_BYTES as usize));
        fs::write(&path, text).unwrap();
        let error = load_file(&path, 1, 1).unwrap_err();
        assert!(error.contains("larger than 4 MiB"), "{error}");
    }

    #[test]
    fn save_replaces_a_send_list_but_never_a_foreign_file() {
        let (rows, sequences) = sample();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.toml");
        save_file(&path, &rows, &sequences).unwrap();
        save_file(&path, &rows, &sequences).unwrap();
        assert_eq!(load_file(&path, 1, 1).unwrap().rows, rows);
        let foreign = dir.path().join("canexus.toml");
        fs::write(&foreign, "[project]\nname = \"ecu\"\n").unwrap();
        let error = save_file(&foreign, &rows, &sequences).unwrap_err();
        assert!(error.contains("nothing was overwritten"), "{error}");
        assert_eq!(
            fs::read_to_string(&foreign).unwrap(),
            "[project]\nname = \"ecu\"\n"
        );
        let newer = dir.path().join("newer.toml");
        fs::write(&newer, "format = \"canexus-send-list\"\nversion = 5\n").unwrap();
        assert!(save_file(&newer, &rows, &sequences).is_err());
        let binary = dir.path().join("bin.toml");
        fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert!(save_file(&binary, &rows, &sequences).is_err());
        // No stray temporary files remain.
        let names: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn non_regular_paths_are_refused_for_load_and_save() {
        let (rows, sequences) = sample();
        let dir = tempfile::tempdir().unwrap();
        assert!(load_file(dir.path(), 1, 1)
            .unwrap_err()
            .contains("not a regular file"));
        assert!(save_file(dir.path(), &rows, &sequences)
            .unwrap_err()
            .contains("not a regular file"));
        #[cfg(unix)]
        {
            let device = Path::new("/dev/null");
            assert!(load_file(device, 1, 1)
                .unwrap_err()
                .contains("not a regular file"));
            assert!(save_file(device, &rows, &sequences)
                .unwrap_err()
                .contains("not a regular file"));
        }
    }

    #[test]
    fn missing_targets_are_created_and_inspection_errors_refuse() {
        let (rows, sequences) = sample();
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("new.toml");
        save_file(&fresh, &rows, &sequences).unwrap();
        assert!(fresh.is_file());
        // A parent that is a file makes inspection fail with a non-NotFound error.
        let below_file = fresh.join("child.toml");
        assert!(save_file(&below_file, &rows, &sequences).is_err());
    }

    #[test]
    fn saving_refuses_ambiguous_or_dangling_content() {
        let (mut rows, sequences) = sample();
        rows[1].name = rows[0].name.clone();
        assert!(render(&rows, &sequences).unwrap_err().contains("twice"));
        let (rows, mut sequences) = sample();
        sequences[0].steps[0] = StepDraft::Send(FrameSource::Row(Some(99)));
        assert!(render(&rows, &sequences)
            .unwrap_err()
            .contains("no longer exists"));
        let (mut rows, sequences) = sample();
        rows[0].data_text = "XYZ".into();
        assert!(render(&rows, &sequences).is_err());
    }

    #[test]
    fn strings_with_control_characters_survive() {
        let mut r = row(1, "tab\there\u{1}");
        r.data_text = String::new();
        let text = render(&[r.clone()], &[]).unwrap();
        assert_eq!(parse(&text, 1, 1).unwrap().rows, vec![r]);
    }
}
