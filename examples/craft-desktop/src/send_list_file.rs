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

use crate::{
    diagnostics::hex,
    send_engine::{RowId, VIRTUAL_CHANNELS},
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
/// Longest accepted line, in bytes.
const MAX_LINE_BYTES: usize = 4096;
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

fn quote(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn put_str(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str(" = ");
    quote(out, value);
    out.push('\n');
}

fn put_raw(out: &mut String, key: &str, value: impl std::fmt::Display) {
    out.push_str(&format!("{key} = {value}\n"));
}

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

fn frame_keys(out: &mut String, row: &SendRow) {
    put_raw(out, "channel", row.channel);
    put_str(out, "id", &row.id_text);
    put_raw(out, "ext", row.extended);
    put_raw(out, "fd", row.format == FrameFormat::Fd);
    put_raw(out, "brs", row.brs);
    put_raw(out, "remote", false);
    if let Ok((_, dlc)) = row.parse_data() {
        put_raw(out, "dlc", dlc);
    }
    put_str(out, "data", &row.data_text);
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
    let mut out = String::new();
    out.push_str("# CANexus send list. Arming is never stored; loading never starts anything.\n");
    put_str(&mut out, "format", FORMAT);
    put_raw(&mut out, "version", VERSION);
    for row in &stored {
        out.push_str("\n[[row]]\n");
        put_str(&mut out, "name", &row.name);
        put_raw(&mut out, "enabled", row.enabled);
        frame_keys(&mut out, row);
        put_str(
            &mut out,
            "mode",
            match row.mode {
                SendMode::OneShot => "one-shot",
                SendMode::Cyclic => "cyclic",
            },
        );
        put_raw(&mut out, "period_ms", row.period_ms);
        put_raw(&mut out, "delay_ms", row.delay_ms);
        put_raw(&mut out, "repetitions", row.repetitions);
    }
    for sequence in sequences {
        check_sequence(sequence).map_err(|e| format!("Sequence \"{}\": {e}", sequence.name))?;
        out.push_str("\n[[sequence]]\n");
        put_str(&mut out, "name", &sequence.name);
        for (index, step) in sequence.steps.iter().enumerate() {
            out.push_str("\n[[sequence.step]]\n");
            render_step(&mut out, step, &names)
                .map_err(|e| format!("Sequence \"{}\" step {}: {e}", sequence.name, index + 1))?;
        }
    }
    if out.len() as u64 > MAX_FILE_BYTES {
        return Err("The send list is larger than 4 MiB".to_owned());
    }
    Ok(out)
}

fn render_step(
    out: &mut String,
    step: &StepDraft,
    names: &HashMap<RowId, &str>,
) -> Result<(), String> {
    match step {
        StepDraft::Send(source) => {
            put_str(out, "kind", "send");
            match source {
                FrameSource::Row(None) => {}
                FrameSource::Row(Some(id)) => {
                    let name = names
                        .get(id)
                        .ok_or("it references a Send row that no longer exists")?;
                    put_str(out, "row", name);
                }
                FrameSource::Inline(row) => {
                    let row = literal(row)?;
                    validate_frame(&row)?;
                    put_str(out, "name", &row.name);
                    frame_keys(out, &row);
                }
            }
        }
        StepDraft::Wait { ms } => {
            put_str(out, "kind", "wait");
            put_raw(out, "ms", ms);
        }
        StepDraft::WaitFor {
            leaf,
            timeout_ms,
            on_timeout,
        } => {
            put_str(out, "kind", "wait_for");
            put_raw(out, "timeout_ms", timeout_ms);
            match on_timeout {
                TimeoutDraft::Fail => put_str(out, "on_timeout", "fail"),
                TimeoutDraft::Continue => put_str(out, "on_timeout", "continue"),
                TimeoutDraft::Goto { target, retries } => {
                    put_str(out, "on_timeout", "goto");
                    put_raw(out, "timeout_target", target + 1);
                    put_raw(out, "timeout_retries", retries);
                }
            }
            match leaf {
                LeafDraft::Frame(frame) => {
                    put_str(out, "condition", "frame");
                    if let Some(channel) = frame.channel {
                        put_raw(out, "channel", channel);
                    }
                    put_str(out, "id", &frame.id_text);
                    put_raw(out, "ext", frame.extended);
                    put_str(out, "data", &frame.data_text);
                    put_str(out, "mask", &frame.mask_text);
                    put_str(out, "direction", direction_name(frame.direction));
                }
                LeafDraft::Signal(signal) => {
                    put_str(out, "condition", "signal");
                    put_str(out, "signal", &signal.signal);
                    put_raw(out, "channel", signal.channel);
                    put_str(out, "test", test_name(signal.test));
                    put_str(out, "op", op_name(signal.op));
                    put_str(out, "value", &signal.value_text);
                }
                _ => return Err("only frame and signal conditions can be saved".to_owned()),
            }
        }
        StepDraft::Goto { target, count } => {
            put_str(out, "kind", "goto");
            put_raw(out, "target", target + 1);
            put_raw(out, "count", count);
        }
        StepDraft::Stop => put_str(out, "kind", "stop"),
    }
    Ok(())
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
    if !VIRTUAL_CHANNELS.contains(&row.channel) {
        return Err("only virtual channels can transmit".to_owned());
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
                        check_text(&signal.value_text, "value")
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

fn parse_string(text: &str) -> Result<(String, &str), String> {
    let mut out = String::new();
    let mut chars = text.char_indices();
    chars.next(); // opening quote
    while let Some((index, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &text[index + 1..])),
            '\\' => match chars.next().map(|(_, e)| e) {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('u') => {
                    let digits: String = (0..4)
                        .filter_map(|_| chars.next().map(|(_, d)| d))
                        .collect();
                    let code = u32::from_str_radix(&digits, 16)
                        .ok()
                        .filter(|_| digits.len() == 4)
                        .and_then(char::from_u32)
                        .ok_or("invalid \\u escape")?;
                    out.push(code);
                }
                _ => return Err("invalid escape in string".to_owned()),
            },
            c => out.push(c),
        }
        if out.chars().count() > MAX_STRING_CHARS {
            return Err(format!("string longer than {MAX_STRING_CHARS} characters"));
        }
    }
    Err("unterminated string".to_owned())
}

fn parse_value(text: &str) -> Result<Val, String> {
    let text = text.trim();
    let (value, rest) = if text.starts_with('"') {
        let (s, rest) = parse_string(text)?;
        (Val::Str(s), rest)
    } else {
        let end = text.find('#').unwrap_or(text.len());
        let (word, rest) = text.split_at(end);
        let word = word.trim_end();
        let value = match word {
            "true" => Val::Bool(true),
            "false" => Val::Bool(false),
            w if !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit() || b == b'-') => {
                Val::Int(w.parse::<i64>().map_err(|_| "invalid integer".to_owned())?)
            }
            _ => return Err("unsupported value (expected string, integer or boolean)".to_owned()),
        };
        (value, rest)
    };
    let rest = rest.trim();
    if rest.is_empty() || rest.starts_with('#') {
        Ok(value)
    } else {
        Err("unexpected text after value".to_owned())
    }
}

enum Cursor {
    Top,
    Row(usize),
    Seq(usize),
    Step(usize, usize),
    Ignored,
}

#[derive(Default)]
struct Parsed {
    top: Entry,
    rows: Vec<Entry>,
    sequences: Vec<(Entry, Vec<Entry>)>,
    diagnostics: Vec<String>,
}

fn parse_document(text: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let mut cursor = Cursor::Top;
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix("[[") {
            let name = header
                .split_once("]]")
                .map(|(name, rest)| (name.trim(), rest.trim()));
            let entry = Entry {
                line: number,
                ..Entry::default()
            };
            cursor = match name {
                Some(("row", rest)) if rest.is_empty() || rest.starts_with('#') => {
                    if parsed.rows.len() >= MAX_ROWS {
                        parsed.diagnostics.push(format!(
                            "line {number}: more than {MAX_ROWS} rows; extra row ignored"
                        ));
                        Cursor::Ignored
                    } else {
                        parsed.rows.push(entry);
                        Cursor::Row(parsed.rows.len() - 1)
                    }
                }
                Some(("sequence", rest)) if rest.is_empty() || rest.starts_with('#') => {
                    if parsed.sequences.len() >= MAX_SEQUENCES {
                        parsed.diagnostics.push(format!(
                            "line {number}: more than {MAX_SEQUENCES} sequences; extra sequence ignored"
                        ));
                        Cursor::Ignored
                    } else {
                        parsed.sequences.push((entry, Vec::new()));
                        Cursor::Seq(parsed.sequences.len() - 1)
                    }
                }
                Some(("sequence.step", rest)) if rest.is_empty() || rest.starts_with('#') => {
                    let owner_index = parsed.sequences.len().saturating_sub(1);
                    match parsed.sequences.last_mut() {
                        None => {
                            parsed
                                .diagnostics
                                .push(format!("line {number}: step outside of a sequence ignored"));
                            Cursor::Ignored
                        }
                        Some((owner, steps)) => {
                            if steps.len() >= MAX_STEPS {
                                owner.fail(format!("more than {MAX_STEPS} steps"));
                                Cursor::Ignored
                            } else {
                                steps.push(entry);
                                Cursor::Step(owner_index, steps.len() - 1)
                            }
                        }
                    }
                }
                _ => {
                    parsed
                        .diagnostics
                        .push(format!("line {number}: unknown section `{line}` ignored"));
                    Cursor::Ignored
                }
            };
            continue;
        }
        if line.starts_with('[') {
            parsed.diagnostics.push(format!(
                "line {number}: unsupported section `{line}` ignored"
            ));
            cursor = Cursor::Ignored;
            continue;
        }
        let entry = match cursor {
            Cursor::Top => &mut parsed.top,
            Cursor::Row(i) => &mut parsed.rows[i],
            Cursor::Seq(i) => &mut parsed.sequences[i].0,
            Cursor::Step(s, i) => &mut parsed.sequences[s].1[i],
            Cursor::Ignored => continue,
        };
        if raw.len() > MAX_LINE_BYTES {
            entry.fail(format!("line {number}: line too long"));
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            entry.fail(format!("line {number}: expected `key = value`"));
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            entry.fail(format!("line {number}: invalid key"));
            continue;
        }
        match parse_value(value) {
            Ok(value) => {
                if entry.table.insert(key.to_owned(), value).is_some() {
                    entry.fail(format!("line {number}: duplicate key `{key}`"));
                }
            }
            Err(e) => entry.fail(format!("line {number}: {e}")),
        }
    }
    parsed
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
                    signal.test = match entry.str_req("test")?.as_str() {
                        "compare" => SignalTestKind::Compare,
                        "rising" => SignalTestKind::Rising,
                        "falling" => SignalTestKind::Falling,
                        "crossing" => SignalTestKind::Crossing,
                        other => return Err(format!("unknown test \"{other}\"")),
                    };
                    let op = entry.str_opt("op")?.unwrap_or_else(|| ">".to_owned());
                    signal.op = COMPARE_OPS
                        .iter()
                        .find(|(_, text)| *text == op)
                        .map(|(op, _)| *op)
                        .ok_or_else(|| format!("unknown operator \"{op}\""))?;
                    signal.value_text = entry.str_req("value")?;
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
    let mut parsed = parse_document(text);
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
                "line {line}: row \"{}\" skipped: name is used twice",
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
                .push(format!("line {line}: row skipped: {error}")),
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
                .push(format!("line {line}: sequence skipped: {error}")),
        }
    }
    Ok(loaded)
}

fn note_unknown(diagnostics: &mut Vec<String>, line: usize, entry: &Entry) {
    for key in entry.unknown() {
        diagnostics.push(format!("line {line}: unknown key `{key}` ignored"));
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
        let line = entry.line;
        if let Some(error) = entry.error.take() {
            return Err(format!("step {} (line {line}): {error}", index + 1));
        }
        let step = decode_step(&mut entry, rows)
            .map_err(|e| format!("step {} (line {line}): {e}", index + 1))?;
        if let Some(key) = entry.unknown().first() {
            return Err(format!(
                "step {} (line {line}): unknown key `{key}`",
                index + 1
            ));
        }
        sequence.steps.push(step);
    }
    check_sequence(&sequence)?;
    Ok(sequence)
}

// ------------------------------------------------------------------ files

/// Reads at most [`MAX_FILE_BYTES`] of `path` as UTF-8 text.
fn read_bounded(path: &Path) -> Result<String, String> {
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
    if path.exists() {
        read_bounded(path)
            .and_then(|existing| parse(&existing, 1, 1).map(|_| ()))
            .map_err(|e| {
                format!(
                    "{} exists and is not a readable send list ({e}); nothing was overwritten. \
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
    temp.persist(path)
        .map_err(|e| format!("Cannot replace {}: {}", path.display(), e.error))?;
    Ok(text.len())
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
        signal.test = SignalTestKind::Crossing;
        signal.op = CompareOp::Le;
        signal.value_text = "12.5".into();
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
            [[row]]\nname = \"syntax\nid = 1\n\
            [[row]]\nname = \"wrong dlc\"\nid = \"1\"\ndata = \"01\"\ndlc = 3\n\
            [[bogus]]\nx = 1\n\
            [[sequence]]\nname = \"good\"\n[[sequence.step]]\nkind = \"send\"\nrow = \"ok\"\n\
            [[sequence]]\nname = \"dangling\"\n[[sequence.step]]\nkind = \"send\"\nrow = \"gone\"\n\
            [[sequence]]\nname = \"loop\"\n[[sequence.step]]\nkind = \"goto\"\ntarget = 9\n";
        let loaded = parse(text, 1, 1).unwrap();
        assert_eq!(loaded.rows.len(), 1);
        assert_eq!(loaded.sequences.len(), 1);
        assert_eq!(loaded.sequences[0].name, "good");
        assert_eq!(loaded.diagnostics.len(), 8, "{:#?}", loaded.diagnostics);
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
