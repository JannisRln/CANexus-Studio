//! Bounded per-run queue for `canexus.write` messages (Write Console).
//!
//! Messages are untrusted worker input: the level is validated, the text is
//! bounded and the queue never blocks the worker. On overflow the newest
//! message is dropped and counted, so the retained history is never rewritten.

use std::collections::VecDeque;

/// Maximum queued, not yet drained messages per script run.
pub const MAX_QUEUED_MESSAGES: usize = 1024;
/// Maximum UTF-8 bytes of one message; longer text is truncated with a marker.
pub const MAX_MESSAGE_BYTES: usize = 1024;
/// Marker appended to truncated message text.
pub const TRUNCATION_MARKER: &str = "...[truncated]";

/// Severity of a script message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptMessageLevel {
    Info,
    Warning,
    Error,
}

impl ScriptMessageLevel {
    /// Parses the wire level name; any other value is rejected.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "info" => Some(Self::Info),
            "warning" => Some(Self::Warning),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    /// Upper-case label for text output, e.g. `INFO`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
        }
    }
}

/// One message written by a script through `canexus.write`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptMessage {
    pub level: ScriptMessageLevel,
    pub text: String,
    /// Per-run sequence number; gaps indicate dropped messages.
    pub seq: u64,
}

/// Queue state of a script run's message channel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScriptMessageStatus {
    /// Messages queued and not yet read.
    pub pending: usize,
    /// Messages dropped because the queue was full (newest dropped).
    pub dropped: u64,
}

#[derive(Default)]
pub(crate) struct MessageQueue {
    queue: VecDeque<ScriptMessage>,
    next_seq: u64,
    dropped: u64,
}

impl MessageQueue {
    pub(crate) fn push(&mut self, level: ScriptMessageLevel, text: &str) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.queue.len() >= MAX_QUEUED_MESSAGES {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        self.queue.push_back(ScriptMessage {
            level,
            text: truncate(text),
            seq,
        });
    }

    pub(crate) fn drain(&mut self, max: usize) -> Vec<ScriptMessage> {
        let count = max.min(self.queue.len());
        self.queue.drain(..count).collect()
    }

    pub(crate) fn status(&self) -> ScriptMessageStatus {
        ScriptMessageStatus {
            pending: self.queue.len(),
            dropped: self.dropped,
        }
    }
}

/// Bounds text to `MAX_MESSAGE_BYTES` on a character boundary, marker included.
fn truncate(text: &str) -> String {
    if text.len() <= MAX_MESSAGE_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_MESSAGE_BYTES - TRUNCATION_MARKER.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATION_MARKER}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_drops_newest_and_counts() {
        let mut queue = MessageQueue::default();
        for index in 0..MAX_QUEUED_MESSAGES + 5 {
            queue.push(ScriptMessageLevel::Info, &index.to_string());
        }
        assert_eq!(queue.status().dropped, 5);
        let drained = queue.drain(usize::MAX);
        assert_eq!(drained.len(), MAX_QUEUED_MESSAGES);
        assert_eq!(drained[0].seq, 0);
        assert_eq!(
            drained.last().unwrap().seq as usize,
            MAX_QUEUED_MESSAGES - 1
        );
    }

    #[test]
    fn host_truncates_on_char_boundary() {
        let mut queue = MessageQueue::default();
        queue.push(ScriptMessageLevel::Error, &"é".repeat(MAX_MESSAGE_BYTES));
        let text = &queue.drain(1)[0].text;
        assert!(text.len() <= MAX_MESSAGE_BYTES);
        assert!(text.ends_with(TRUNCATION_MARKER));
        assert_eq!(ScriptMessageLevel::parse("fatal"), None);
    }
}
