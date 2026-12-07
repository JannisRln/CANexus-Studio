//! Per-view signal-value filter of the Trace (DEV-008, REQ-TRACE-005/006/014).
//!
//! Text form: `[Message.]Signal <op> <value>` with `op` one of
//! `= != < <= > >=`, or a range `Signal low..high`. The value is a number
//! (physical, after scaling) or, for `=` and `!=`, a value-table text such as
//! `Gear = "Drive"`.
//!
//! Parsing is pure ([`parse_syntax`]); [`resolve`] binds the text to the
//! loaded DBC slots and reports unknown or ambiguous signal names. Evaluation
//! uses the same message lookup and decoder as the Inspector and signal rows
//! ([`find_message`] and `DbcMessage::decode_signals`). It runs inside the
//! whole-history query worker, never on the UI thread, and counts rows it
//! could not decode.

use std::sync::atomic::{AtomicU64, Ordering};

use canexus_core::{can::CanFrame, event::Observed};

use crate::{dbc_library::DbcSlot, trace_signals::find_message};

/// Longest saved signal filter in bytes.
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
    "Use [Message.]Signal <op> <value>, op one of = != < <= > >= or a range 20..80; text values in quotes.";

/// Parses a signal filter. `Ok(None)` for empty text.
pub(crate) fn parse_syntax(text: &str) -> Result<Option<Syntax>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > SIGNAL_FILTER_MAX {
        return Err("Signal filter is too long".to_owned());
    }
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
        message,
        signal,
        condition,
    }))
}

fn parse_number(text: &str) -> Option<f64> {
    let text = text.trim();
    let starts_numeric = text
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.'));
    if !starts_numeric {
        return None;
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
            return Err(format!("Range bounds must be numbers. {SYNTAX_HELP}"));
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

/// A filter bound to the loaded DBC, ready to evaluate frames.
#[derive(Debug)]
pub(crate) struct SignalFilter {
    /// Name of the one message that carries the signal.
    message: String,
    /// Signal name as declared in the DBC.
    signal: String,
    condition: Condition,
    /// Rows of the signal's message that could not be decoded.
    undecodable: AtomicU64,
}

/// Binds `syntax` to `slots`: finds the message of the signal, or reports an
/// unknown, ambiguous or value-table-less name.
pub(crate) fn resolve(syntax: Syntax, slots: &[DbcSlot]) -> Result<SignalFilter, String> {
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
            for message in &slot.entry.messages {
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
    Ok(SignalFilter {
        message,
        signal,
        condition: syntax.condition,
        undecodable: AtomicU64::new(0),
    })
}

/// Parses `text` and binds it to `slots`. `Ok(None)` for empty text.
pub(crate) fn parse(text: &str, slots: &[DbcSlot]) -> Result<Option<SignalFilter>, String> {
    parse_syntax(text)?
        .map(|syntax| resolve(syntax, slots))
        .transpose()
}

fn numbers_equal(a: f64, b: f64) -> bool {
    (a - b).abs() <= EQUALITY_TOLERANCE * a.abs().max(b.abs()).max(1.0)
}

impl SignalFilter {
    /// Rows of the signal's message that failed to decode so far.
    pub(crate) fn undecodable(&self) -> u64 {
        self.undecodable.load(Ordering::Relaxed)
    }

    /// Whether `event` carries the signal with a value satisfying the filter.
    /// Frames of other messages, frames where a multiplexed signal is not
    /// active, and frames that fail to decode do not match; the last are
    /// counted.
    pub(crate) fn matches(&self, slots: &[DbcSlot], event: &Observed<CanFrame>) -> bool {
        let Some((_, found)) = find_message(slots, event.channel, event.value.id()) else {
            return false;
        };
        if found.message.name != self.message {
            return false;
        }
        let outcomes = match found.message.decode_signals(&event.value) {
            Ok(outcomes) => outcomes,
            Err(_) => {
                self.undecodable.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        };
        let Some(outcome) = outcomes
            .into_iter()
            .find(|outcome| outcome.signal.name == self.signal)
        else {
            return false;
        };
        let Ok(value) = outcome.result else {
            self.undecodable.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match &self.condition {
            Condition::Compare(op, wanted) => match op {
                Op::Eq => numbers_equal(value.physical, *wanted),
                Op::Ne => !numbers_equal(value.physical, *wanted),
                Op::Lt => value.physical < *wanted,
                Op::Le => value.physical <= *wanted,
                Op::Gt => value.physical > *wanted,
                Op::Ge => value.physical >= *wanted,
            },
            Condition::Range(low, high) => (*low..=*high).contains(&value.physical),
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
