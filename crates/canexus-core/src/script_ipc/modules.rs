//! Events of protocol modules for scripts (REQ-SCR-005, DEV-DEC-110).
//!
//! A module such as UDS reports what it recognised on the bus as an object of
//! its own shape; Core only knows its kind and its channel. Events are kept in
//! one bounded list that scripts read at their own pace, so the capture worker
//! never waits for a script.

use super::{Binding, ScriptStatus};
use crate::event::ChannelId;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Events kept for scripts that have not read them yet.
const CAPACITY: usize = 1024;
/// Encoded bytes of the kept events.
const MAX_BYTES: usize = 4 * 1024 * 1024;
/// Largest encoded event; one always fits into an answer.
const MAX_EVENT_BYTES: usize = 24 * 1024;
/// Encoded bytes after which an answer ends, well below the response limit.
const PAGE_BYTES: usize = 32 * 1024;

#[derive(Debug)]
struct Event {
    channel: ChannelId,
    kind: &'static str,
    data: Map<String, Value>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct Inner {
    /// Number of the next event; the oldest kept one is `next - len`.
    next: u64,
    bytes: usize,
    events: VecDeque<Arc<Event>>,
}

impl Inner {
    fn oldest(&self) -> u64 {
        self.next - self.events.len() as u64
    }
}

/// Module events of one measurement session.
#[derive(Debug, Default)]
pub(super) struct ModuleEvents {
    inner: Mutex<Inner>,
    pub(super) readers: super::backlog::Readers,
}

impl ModuleEvents {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Number of the next event.
    pub(super) fn next(&self) -> u64 {
        self.lock().next
    }

    fn push(&self, channel: ChannelId, kind: &'static str, data: Map<String, Value>) -> bool {
        let bytes = serde_json::to_vec(&data).map_or(usize::MAX, |bytes| bytes.len());
        if bytes > MAX_EVENT_BYTES {
            return false;
        }
        let mut inner = self.lock();
        inner.events.push_back(Arc::new(Event {
            channel,
            kind,
            data,
            bytes,
        }));
        inner.next += 1;
        inner.bytes += bytes;
        while inner.events.len() > CAPACITY || inner.bytes > MAX_BYTES {
            let Some(oldest) = inner.events.pop_front() else {
                break;
            };
            inner.bytes -= oldest.bytes;
        }
        true
    }
}

impl ScriptStatus {
    /// Whether a script was bound to this measurement. Until then events need
    /// not be described at all.
    #[must_use]
    pub fn has_listeners(&self) -> bool {
        self.values.enabled()
    }

    /// Hands an event of the module `kind` on `channel` to the scripts of this
    /// session. Never waits for a script. An event larger than 24 KiB is
    /// refused and returns `false`.
    pub fn push_module_event(
        &self,
        channel: ChannelId,
        kind: &'static str,
        data: Map<String, Value>,
    ) -> bool {
        !self.has_listeners() || self.modules.push(channel, kind, data)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModuleParams {
    /// Position of the last answer; without it only the position is returned.
    after: Option<u64>,
}

impl Binding {
    /// Events after a position, restricted to the channels of this script.
    pub(super) fn module_events(&self, params: &ModuleParams) -> Result<Value, &'static str> {
        self.session.ok_or("no_measurement")?;
        let status = self.status.as_ref().ok_or("no_measurement")?;
        let names = self.readable_channels()?;
        let inner = status.modules.lock();
        let end = inner.next;
        let read = params.after.unwrap_or(end);
        status.modules.readers.note(self.client, read);
        let Some(after) = params.after else {
            return Ok(json!({"next": end, "lost": 0, "more": false, "events": []}));
        };
        if after > end {
            return Err("invalid_params");
        }
        let start = after.max(inner.oldest());
        let skip = usize::try_from(start - inner.oldest()).map_err(|_| "invalid_params")?;
        let mut bytes = 0;
        let mut next = start;
        let mut page = Vec::new();
        for event in inner.events.iter().skip(skip) {
            if let Some(name) = names.get(&event.channel) {
                bytes += event.bytes + name.len();
                if bytes > PAGE_BYTES && !page.is_empty() {
                    break;
                }
                page.push((name, Arc::clone(event)));
            }
            next += 1;
        }
        drop(inner);
        // Copied without the lock: the capture worker may push meanwhile.
        let events: Vec<Value> = page
            .into_iter()
            .map(|(name, event)| {
                let mut data = event.data.clone();
                data.insert("channel".into(), json!(name));
                json!([event.kind, data])
            })
            .collect();
        Ok(json!({
            "next": next,
            "lost": start - after,
            "more": next < end,
            "events": events,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAN: ChannelId = ChannelId::new(1);

    fn text(len: usize) -> Map<String, Value> {
        Map::from_iter([("text".to_owned(), json!("x".repeat(len)))])
    }

    #[test]
    fn nothing_is_kept_without_a_script() {
        let status = ScriptStatus::default();
        assert!(status.push_module_event(CAN, "uds", text(1)));
        assert_eq!(status.modules.lock().next, 0);
        status.values.enable();
        assert!(status.push_module_event(CAN, "uds", text(1)));
        assert_eq!(status.modules.lock().next, 1);
    }

    #[test]
    fn the_list_is_bounded_in_number_and_bytes() {
        let events = ModuleEvents::default();
        for _ in 0..CAPACITY + 6 {
            assert!(events.push(CAN, "uds", text(1)));
        }
        assert_eq!(events.lock().oldest(), 6);
        assert!(!events.push(CAN, "uds", text(MAX_EVENT_BYTES)));
        for _ in 0..400 {
            assert!(events.push(CAN, "uds", text(MAX_EVENT_BYTES - 100)));
        }
        let inner = events.lock();
        assert!(inner.bytes <= MAX_BYTES);
        assert_eq!(
            inner.bytes,
            inner.events.iter().map(|event| event.bytes).sum::<usize>()
        );
        assert_eq!(inner.next, CAPACITY as u64 + 406);
    }
}
