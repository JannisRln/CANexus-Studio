//! Per-view signal-value filter of the Trace (DEV-008, REQ-TRACE-005/006/014).
//!
//! Text form: `[Message.]Signal <op> <value>`, optionally prefixed with
//! `@DBC file label::` to select an enabled interpretation independently of
//! priority. With no prefix, the default interpretation remains in effect.
//! Operators are
//! `= != < <= > >=`, or a range `Signal low..high`. The value is a number
//! (physical, after scaling) or, for `=` and `!=`, a value-table text such as
//! `Gear = "Drive"`.
//!
//! Parsing is pure ([`parse_syntax`]); [`resolve`] binds the text to the
//! loaded DBC slots and reports unknown or ambiguous signal names. Evaluation
//! uses the same default message lookup and decoder as the Inspector and signal rows
//! ([`find_message`] and `DbcMessage::decode_signals`). It runs inside the
//! whole-history query worker, never on the UI thread, and counts rows it
//! could not decode.

use std::sync::atomic::{AtomicU64, Ordering};

use canexus_core::{
    can::{CanFrame, CanId},
    event::Observed,
};

use crate::{
    dbc_library::{set_key, shadowed_by, ChannelScope, DbcMessageRef, DbcSlot},
    j1939_transport::Transfer,
    trace_signals::find_message,
};

/// Longest saved signal filter in characters (the editor limit).
pub(crate) const SIGNAL_FILTER_MAX: usize = 128;

/// Most candidates named in an ambiguity message.
const MAX_LISTED_CANDIDATES: usize = 8;

/// Relative tolerance of `=` and `!=` on physical values, which are
/// `raw * factor + offset` in floating point.
const EQUALITY_TOLERANCE: f64 = 1e-9;

/// Comparison operator of a numeric condition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Value side of a parsed filter.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Condition {
    Presence,
    Compare(Op, f64),
    /// Inclusive range `low..high`.
    Range(f64, f64),
    /// Value-table text, equal or not equal (case-insensitive).
    Text {
        text: String,
        negate: bool,
    },
}

/// A syntactically valid filter, not yet bound to a DBC.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Syntax {
    /// Exact DBC display label, when explicitly selecting an interpretation.
    pub(crate) source: Option<String>,
    pub(crate) message: Option<String>,
    pub(crate) signal: String,
    pub(crate) condition: Condition,
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn take_ident(text: &str) -> (&str, &str) {
    let end = text
        .char_indices()
        .find(|&(index, c)| {
            !(c.is_ascii_alphanumeric() || c == '_') || (index == 0 && !is_ident_start(c))
        })
        .map_or(text.len(), |(index, _)| index);
    text.split_at(end)
}

const SYNTAX_HELP: &str =
    "Use [Message.]Signal <op> <value>, op one of = != < <= > >= or a range 20..80; text values in quotes. Prefix @DBC file label:: for an alternative DBC.";

/// Parses a signal filter. `Ok(None)` for empty text.
pub(crate) fn parse_syntax(text: &str) -> Result<Option<Syntax>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.chars().count() > SIGNAL_FILTER_MAX {
        return Err("Signal filter is too long".to_owned());
    }
    let (source, text) = if let Some(after) = text.strip_prefix('@') {
        let (label, expression) = after
            .split_once("::")
            .ok_or("Expected @DBC file label:: before the signal name")?;
        if label.is_empty() {
            return Err("Missing DBC file label".to_owned());
        }
        (Some(label.to_owned()), expression.trim_start())
    } else {
        (None, text)
    };
    let (first, rest) = take_ident(text);
    if first.is_empty() {
        return Err(format!("Expected a signal name. {SYNTAX_HELP}"));
    }
    let (message, signal, rest) = if let Some(after) = rest.strip_prefix('.') {
        let (second, rest) = take_ident(after);
        if second.is_empty() {
            return Err(format!(
                "Expected a signal name after '{first}.'. {SYNTAX_HELP}"
            ));
        }
        (Some(first.to_owned()), second.to_owned(), rest)
    } else {
        (None, first.to_owned(), rest)
    };
    let rest = rest.trim_start();
    let (op, value) = if let Some(value) = rest.strip_prefix("<=") {
        (Some(Op::Le), value)
    } else if let Some(value) = rest.strip_prefix(">=") {
        (Some(Op::Ge), value)
    } else if let Some(value) = rest.strip_prefix("!=") {
        (Some(Op::Ne), value)
    } else if let Some(value) = rest.strip_prefix('<') {
        (Some(Op::Lt), value)
    } else if let Some(value) = rest.strip_prefix('>') {
        (Some(Op::Gt), value)
    } else if let Some(value) = rest.strip_prefix('=') {
        (Some(Op::Eq), value)
    } else {
        (None, rest)
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("Missing value. {SYNTAX_HELP}"));
    }
    let condition = parse_value(op, value)?;
    Ok(Some(Syntax {
        source,
        message,
        signal,
        condition,
    }))
}

/// Whether `text` looks like a number attempt (digits, sign, dot, or a
/// non-finite spelling), so a failed parse is an error and not enum text.
fn numeric_looking(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.'))
        || ["inf", "infinity", "nan"].contains(&lower.as_str())
}

/// Decimal (`-1.5e3`) or hexadecimal integer (`0x10`, `-0xFF`) finite number.
fn parse_number(text: &str) -> Option<f64> {
    let text = text.trim();
    if !numeric_looking(text) {
        return None;
    }
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        let value = u64::from_str_radix(hex, 16).ok()?;
        #[allow(clippy::cast_precision_loss)]
        let value = value as f64;
        return Some(if negative { -value } else { value });
    }
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn parse_quoted(text: &str) -> Result<Option<String>, String> {
    let mut chars = text.chars();
    let Some(quote @ ('"' | '\'')) = chars.next() else {
        return Ok(None);
    };
    let mut out = String::new();
    let mut closed = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(escaped @ ('"' | '\'' | '\\')) => out.push(escaped),
                _ => return Err("Unsupported escape in quoted text".to_owned()),
            },
            c if c == quote => {
                closed = true;
                break;
            }
            c => out.push(c),
        }
    }
    if !closed {
        return Err("Unterminated quoted text".to_owned());
    }
    if !chars.as_str().trim().is_empty() {
        return Err("Unexpected characters after quoted text".to_owned());
    }
    Ok(Some(out))
}

fn parse_value(op: Option<Op>, value: &str) -> Result<Condition, String> {
    if let Some(text) = parse_quoted(value)? {
        return text_condition(op, text);
    }
    if let Some((low, high)) = value.split_once("..") {
        if !matches!(op, None | Some(Op::Eq)) {
            return Err("A range cannot be combined with < <= > >= or !=".to_owned());
        }
        let (Some(low), Some(high)) = (parse_number(low), parse_number(high)) else {
            return Err(format!(
                "Range bounds must be finite numbers (decimal, 1e3 or 0x10). {SYNTAX_HELP}"
            ));
        };
        if low > high {
            return Err("Range start is greater than its end".to_owned());
        }
        return Ok(Condition::Range(low, high));
    }
    let Some(op) = op else {
        return Err(format!("Missing operator. {SYNTAX_HELP}"));
    };
    match parse_number(value) {
        Some(number) => Ok(Condition::Compare(op, number)),
        None if numeric_looking(value) => Err(format!(
            "'{value}' is not a finite number (decimal, 1e3 or 0x10); quote it for value-table text"
        )),
        // An unquoted word is value-table text, e.g. `Gear = Drive`.
        None => text_condition(Some(op), value.to_owned()),
    }
}

fn text_condition(op: Option<Op>, text: String) -> Result<Condition, String> {
    match op {
        Some(Op::Eq) => Ok(Condition::Text {
            text,
            negate: false,
        }),
        Some(Op::Ne) => Ok(Condition::Text { text, negate: true }),
        _ => Err("Value-table text only supports = and !=".to_owned()),
    }
}

/// A filter bound to a DBC set: what to look for and where.
#[derive(Clone, Debug)]
pub(crate) struct Resolved {
    /// Exact loaded revision of an explicitly selected DBC, if any.
    source_generation: Option<u64>,
    /// Typed message identity for a source-qualified or exact selection.
    exact_id: Option<CanId>,
    /// Name of the one message that carries the signal.
    message: String,
    /// Signal name as declared in the DBC.
    signal: String,
    condition: Condition,
    /// Advisory: the message is shadowed or limited to some channels.
    note: Option<String>,
}

/// A filter bound to the loaded DBC, ready to evaluate frames.
#[derive(Debug)]
pub(crate) struct SignalFilter {
    resolved: Resolved,
    /// Rows of the signal's message that could not be decoded.
    undecodable: AtomicU64,
}

/// Binds `syntax` to `slots`: finds the message of the signal, or reports an
/// unknown, ambiguous or value-table-less name.
pub(crate) fn resolve(syntax: Syntax, slots: &[DbcSlot]) -> Result<Resolved, String> {
    let (slots, source_generation) = if let Some(label) = &syntax.source {
        let mut matching = slots.iter().filter(|slot| slot.entry.label == *label);
        let slot = matching
            .next()
            .ok_or_else(|| format!("Unknown DBC '{label}'"))?;
        if matching.next().is_some() {
            return Err(format!("DBC label '{label}' is ambiguous"));
        }
        if !slot.enabled {
            return Err(format!("DBC '{label}' is disabled"));
        }
        (std::slice::from_ref(slot), Some(slot.entry.generation))
    } else {
        (slots, None)
    };
    // Distinct (message, signal) pairs of enabled slots, exact name first.
    let find = |exact: bool| {
        let same = |a: &str, b: &str| {
            if exact {
                a == b
            } else {
                a.eq_ignore_ascii_case(b)
            }
        };
        let mut found: Vec<(String, String)> = Vec::new();
        let mut qualifier_seen = false;
        for slot in slots.iter().filter(|slot| slot.enabled) {
            for message in slot.entry.messages.iter() {
                let message = &message.message;
                if let Some(wanted) = &syntax.message {
                    if !same(&message.name, wanted) {
                        continue;
                    }
                    qualifier_seen = true;
                }
                for signal in &message.signals {
                    let pair = (message.name.clone(), signal.name.clone());
                    if same(&signal.name, &syntax.signal) && !found.contains(&pair) {
                        found.push(pair);
                    }
                }
            }
        }
        (found, qualifier_seen)
    };
    let (mut found, mut qualifier_seen) = find(true);
    if found.is_empty() {
        (found, qualifier_seen) = find(false);
    }
    let spelled = match &syntax.message {
        Some(message) => format!("{message}.{}", syntax.signal),
        None => syntax.signal.clone(),
    };
    if found.is_empty() {
        return Err(if slots.iter().all(|slot| !slot.enabled) {
            format!("Unknown signal '{spelled}': no enabled DBC is loaded")
        } else if syntax.message.is_some() && !qualifier_seen {
            format!(
                "Unknown message '{}'",
                syntax.message.as_deref().unwrap_or_default()
            )
        } else {
            format!("Unknown signal '{spelled}'")
        });
    }
    if found.len() > 1 {
        found.sort();
        let listed: Vec<String> = found
            .iter()
            .take(MAX_LISTED_CANDIDATES)
            .map(|(message, signal)| format!("{message}.{signal}"))
            .collect();
        let more = found.len().saturating_sub(MAX_LISTED_CANDIDATES);
        return Err(format!(
            "Signal '{spelled}' is ambiguous; qualify it with its message: {}{}",
            listed.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    let (message, signal) = found.remove(0);
    let exact_id = if source_generation.is_some() {
        let mut candidates = slots[0].entry.messages.iter().filter(|candidate| {
            candidate.message.name == message
                && candidate.message.signals.iter().any(|s| s.name == signal)
        });
        let id = candidates.next().map(|candidate| candidate.can_id);
        if candidates.next().is_some() {
            return Err(format!(
                "Signal '{message}.{signal}' has multiple CAN IDs in the selected DBC"
            ));
        }
        id
    } else {
        None
    };
    if let Condition::Text { text, .. } = &syntax.condition {
        let has_text = slots.iter().filter(|slot| slot.enabled).any(|slot| {
            slot.entry.messages.iter().any(|candidate| {
                candidate.message.name == message
                    && candidate.message.signals.iter().any(|candidate| {
                        candidate.name == signal
                            && candidate
                                .value_table
                                .iter()
                                .any(|entry| entry.label.eq_ignore_ascii_case(text))
                    })
            })
        });
        if !has_text {
            return Err(format!(
                "Signal '{message}.{signal}' has no value text '{text}'"
            ));
        }
    }
    let note = visibility_note(slots, &message);
    Ok(Resolved {
        source_generation,
        exact_id,
        message,
        signal,
        condition: syntax.condition,
        note,
    })
}

/// Explains why a resolved message may match fewer frames than expected: an
/// earlier DBC defines the same ID, or the message is limited to channels.
fn visibility_note(slots: &[DbcSlot], message: &str) -> Option<String> {
    let mut visible_scopes = Vec::new();
    let mut hidden_by = Vec::new();
    for (index, slot) in slots.iter().enumerate().filter(|(_, slot)| slot.enabled) {
        for candidate in slot
            .entry
            .messages
            .iter()
            .filter(|m| m.message.name == message)
        {
            match shadowed_by(slots, index, candidate.can_id) {
                Some(earlier) => hidden_by.push((index + 1, earlier + 1)),
                None => visible_scopes.push(slot.scope),
            }
        }
    }
    if visible_scopes.is_empty() {
        let (slot, earlier) = hidden_by.first().copied()?;
        return Some(format!(
            "Message '{message}' in slot {slot} is hidden by slot {earlier} for the same ID; no frame is decoded with it"
        ));
    }
    if visible_scopes
        .iter()
        .all(|scope| *scope != ChannelScope::All)
    {
        let mut labels: Vec<String> = visible_scopes.iter().map(|s| s.label()).collect();
        labels.dedup();
        return Some(format!(
            "Message '{message}' is decoded only for {}",
            labels.join(", ")
        ));
    }
    None
}

type Outcome = Result<Option<Resolved>, String>;

type CacheKey = (String, Vec<(u64, bool, ChannelScope)>);

/// Most (text, DBC set) results kept per thread.
const CACHE_ENTRIES: usize = 8;

thread_local! {
    static CACHE: std::cell::RefCell<Vec<(CacheKey, Outcome)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Parse and resolve `text` against `slots`, remembering the outcome per
/// (text, DBC set generation) so a frame that did not change either costs a
/// lookup, not a scan of every message and signal.
fn cached(text: &str, slots: &[DbcSlot]) -> Outcome {
    let key: CacheKey = (text.trim().to_owned(), set_key(slots));
    if let Some(hit) = CACHE.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|(cached, _)| *cached == key)
            .map(|(_, result)| result.clone())
    }) {
        return hit;
    }
    let result =
        parse_syntax(text).and_then(|syntax| syntax.map(|s| resolve(s, slots)).transpose());
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= CACHE_ENTRIES {
            let _ = cache.remove(0);
        }
        cache.push((key, result.clone()));
    });
    result
}

/// Parses `text` and binds it to `slots`. `Ok(None)` for empty text.
pub(crate) fn parse(text: &str, slots: &[DbcSlot]) -> Result<Option<SignalFilter>, String> {
    Ok(cached(text, slots)?.map(|resolved| SignalFilter {
        resolved,
        undecodable: AtomicU64::new(0),
    }))
}

/// Inline error and advisory note of `text` for the field (cached).
pub(crate) fn check(text: &str, slots: &[DbcSlot]) -> (Option<String>, Option<String>) {
    match cached(text, slots) {
        Ok(resolved) => (None, resolved.and_then(|r| r.note)),
        Err(error) => (Some(error), None),
    }
}

fn numbers_equal(a: f64, b: f64) -> bool {
    (a - b).abs() <= EQUALITY_TOLERANCE * a.abs().max(b.abs()).max(1.0)
}

/// `a < b` that does not hold for values equal within the tolerance.
fn less(a: f64, b: f64) -> bool {
    a < b && !numbers_equal(a, b)
}

/// `a <= b` that also holds for values equal within the tolerance, so
/// `3 * 0.1 <= 0.3` is true.
fn less_or_equal(a: f64, b: f64) -> bool {
    a <= b || numbers_equal(a, b)
}

impl SignalFilter {
    /// Bind an exact DBC signal without resolving a possibly ambiguous label.
    pub(crate) fn exact(
        slot: &DbcSlot,
        id: CanId,
        name: &str,
        predicate: &str,
    ) -> Result<Self, String> {
        let message = slot.entry.message(id).ok_or("Missing DBC message")?;
        let mut signals = message
            .message
            .signals
            .iter()
            .filter(|signal| signal.name == name);
        let signal = signals.next().ok_or("Missing DBC signal")?;
        if signals.next().is_some() {
            return Err("Ambiguous DBC signal".to_owned());
        }
        let condition = if predicate.trim().is_empty() {
            Condition::Presence
        } else {
            let expression = format!("S {predicate}");
            // The common grammar caps the complete expression, including S.
            parse_syntax(&expression)?
                .ok_or("Missing signal condition")?
                .condition
        };
        if let Condition::Text { text, .. } = &condition {
            if !signal
                .value_table
                .iter()
                .any(|entry| entry.label.eq_ignore_ascii_case(text))
            {
                return Err(format!("Signal has no value text '{text}'"));
            }
        }
        Ok(Self {
            resolved: Resolved {
                source_generation: Some(slot.entry.generation),
                exact_id: Some(id),
                message: message.message.name.clone(),
                signal: name.to_owned(),
                condition,
                note: None,
            },
            undecodable: AtomicU64::new(0),
        })
    }

    /// Rows of the signal's message that failed to decode so far.
    pub(crate) fn undecodable(&self) -> u64 {
        self.undecodable.load(Ordering::Relaxed)
    }

    /// Whether `event` carries the signal with a value satisfying the filter.
    /// The last frame of a J1939 multi-frame message, whose finished
    /// `transfer` is passed, carries the signals of that message. Frames of
    /// other messages, frames where a multiplexed signal is not active, and
    /// frames that fail to decode do not match; the last are counted.
    pub(crate) fn matches(
        &self,
        slots: &[DbcSlot],
        transfer: Option<&Transfer>,
        event: &Observed<CanFrame>,
    ) -> bool {
        let this = &self.resolved;
        let slot = match this.source_generation {
            Some(generation) => {
                let slot = slots.iter().find(|slot| {
                    slot.entry.generation == generation
                        && slot.enabled
                        && slot.scope.applies_to(event.channel)
                });
                if slot.is_none() {
                    return false;
                }
                slot
            }
            None => None,
        };
        let is_this = |found: &&DbcMessageRef| {
            found.message.name == this.message && this.exact_id.is_none_or(|id| id == found.can_id)
        };
        let transferred = transfer.and_then(|transfer| {
            let found = match slot {
                Some(slot) => transfer.message_in(&slot.entry),
                None => transfer.message(slots).map(|(_, found)| found),
            };
            Some((found.filter(is_this)?, transfer.completed_by(event)?))
        });
        let decoded = if let Some((found, payload)) = transferred {
            Ok(found.message.decode_payload_signals(payload))
        } else {
            let id = event.value.id();
            let found = match slot {
                Some(slot) => slot.entry.frame_message(id),
                None => find_message(slots, event.channel, id).map(|(_, found)| found),
            };
            let Some(found) = found.filter(is_this) else {
                return false;
            };
            found.message.decode_signals(&event.value)
        };
        let Ok(outcomes) = decoded else {
            self.undecodable.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let Some(outcome) = outcomes
            .into_iter()
            .find(|outcome| outcome.signal.name == this.signal)
        else {
            return false;
        };
        let Ok(value) = outcome.result else {
            self.undecodable.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match &this.condition {
            Condition::Presence => value.physical.is_finite(),
            Condition::Compare(op, wanted) => match op {
                Op::Eq => numbers_equal(value.physical, *wanted),
                Op::Ne => !numbers_equal(value.physical, *wanted),
                Op::Lt => less(value.physical, *wanted),
                Op::Le => less_or_equal(value.physical, *wanted),
                Op::Gt => less(*wanted, value.physical),
                Op::Ge => less_or_equal(*wanted, value.physical),
            },
            Condition::Range(low, high) => {
                less_or_equal(*low, value.physical) && less_or_equal(value.physical, *high)
            }
            Condition::Text { text, negate } => {
                let equal = value
                    .label
                    .is_some_and(|label| label.eq_ignore_ascii_case(text));
                equal != *negate
            }
        }
    }
}

/// Note shown with a query result when rows could not be decoded.
pub(crate) fn undecodable_note(count: u64) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 row could not be decoded for the signal filter.".to_owned()),
        n => Some(format!(
            "{n} rows could not be decoded for the signal filter."
        )),
    }
}

#[cfg(test)]
mod tests;
