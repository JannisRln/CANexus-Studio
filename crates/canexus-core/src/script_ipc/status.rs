//! Status changes of the measurement for scripts (REQ-SCR-003).
//!
//! The measurement host reports the error state of each CAN controller and
//! whether a recording runs. Changes are rare, so scripts read them from one
//! bounded list with their own position; nothing is queued per script and a
//! slow script never holds up the host.

use super::Binding;
use crate::app_service::Permission;
use crate::can::bus_event::CanBusState;
use crate::event::ChannelId;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Changes kept for scripts that have not read them yet.
const CAPACITY: usize = 256;
/// Changes of one answer; the rest follows with the next request.
const PAGE: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Change {
    Channel {
        channel: ChannelId,
        old: CanBusState,
        new: CanBusState,
    },
    Recording(bool),
}

#[derive(Debug, Default)]
struct Inner {
    /// Number of the next change; the oldest kept one is `next - len`.
    next: u64,
    changes: VecDeque<Change>,
    channels: HashMap<ChannelId, CanBusState>,
    recording: bool,
}

impl Inner {
    fn push(&mut self, change: Change) {
        if self.changes.len() >= CAPACITY {
            self.changes.pop_front();
        }
        self.changes.push_back(change);
        self.next += 1;
    }

    fn state(&self, channel: ChannelId) -> CanBusState {
        // A controller starts error active and reports only changes.
        let state = self.channels.get(&channel).copied();
        state.unwrap_or(CanBusState::ErrorActive)
    }
}

/// Status of one measurement, written by its host and read by its scripts.
#[derive(Debug, Default)]
pub struct ScriptStatus {
    inner: Mutex<Inner>,
    pub(super) readers: super::backlog::Readers,
    pub(super) values: super::values::Values,
    pub(super) modules: super::modules::ModuleEvents,
    pub(super) layouts: super::pdo::Layouts,
    pub(super) replay: super::replay::Replay,
    pub(super) signals: super::signals::Signals,
}

impl ScriptStatus {
    /// Reports the error state of a CAN controller. Repeating the current
    /// state is no change.
    pub fn set_channel(&self, channel: ChannelId, new: CanBusState) {
        let mut inner = self.lock();
        let old = inner.state(channel);
        if old != new {
            inner.channels.insert(channel, new);
            inner.push(Change::Channel { channel, old, new });
        }
    }

    /// Reports whether frames are being recorded.
    pub fn set_recording(&self, active: bool) {
        let mut inner = self.lock();
        if inner.recording != active {
            inner.recording = active;
            inner.push(Change::Recording(active));
        }
    }

    /// Error state of a CAN controller as last reported.
    #[must_use]
    pub fn channel(&self, channel: ChannelId) -> CanBusState {
        self.lock().state(channel)
    }

    /// Number of the next change.
    pub(super) fn next_change(&self) -> u64 {
        self.lock().next
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn channel_name(&self, channel: ChannelId) -> &'static str {
        state_name(self.channel(channel))
    }
}

const fn state_name(state: CanBusState) -> &'static str {
    match state {
        CanBusState::ErrorActive => "error_active",
        CanBusState::ErrorWarning => "error_warning",
        CanBusState::ErrorPassive => "error_passive",
        CanBusState::BusOff => "bus_off",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StatusParams {
    /// Position of the last answer; without it only the position is returned.
    after: Option<u64>,
}

impl Binding {
    /// Names of the channels this script may still receive.
    pub(super) fn readable_channels(&self) -> Result<HashMap<ChannelId, String>, &'static str> {
        let session = self.session.ok_or("no_measurement")?;
        let service = self.service.upgrade().ok_or("stale_handle")?;
        let service = super::transmit::lock_service(&service)?;
        let events = self.events.lock().map_err(|_| "unavailable")?;
        let readable = |source| {
            let permission = Permission::ReceiveCapture(source);
            service
                .verify_approval(self.client, session, permission)
                .is_ok()
        };
        let names: HashMap<ChannelId, String> = events
            .iter()
            .filter(|state| readable(state.channel.source))
            .map(|state| (state.channel.channel, state.channel.name.clone()))
            .collect();
        if names.is_empty() {
            // The measurement ended, or this script never had a channel.
            return Err("stale_handle");
        }
        Ok(names)
    }

    /// Changes after a position, restricted to the channels of this script.
    pub(super) fn status_changes(&self, params: &StatusParams) -> Result<Value, &'static str> {
        self.session.ok_or("no_measurement")?;
        let status = self.status.as_ref().ok_or("no_measurement")?;
        let names = self.readable_channels()?;
        let inner = status.lock();
        let oldest = inner.next - inner.changes.len() as u64;
        let read = params.after.unwrap_or(inner.next);
        status.readers.note(self.client, read);
        let Some(after) = params.after else {
            return Ok(json!({"next": inner.next, "lost": 0, "changes": []}));
        };
        if after > inner.next {
            return Err("invalid_params");
        }
        let start = after.max(oldest);
        let skip = usize::try_from(start - oldest).map_err(|_| "invalid_params")?;
        let page: Vec<Change> = inner
            .changes
            .iter()
            .skip(skip)
            .take(PAGE)
            .copied()
            .collect();
        let changes: Vec<Value> = page
            .iter()
            .filter_map(|change| {
                match change {
                Change::Channel { channel, old, new } => names.get(channel).map(|name| {
                    json!({"channel": name, "old": state_name(*old), "new": state_name(*new)})
                }),
                Change::Recording(active) => Some(json!({"recording": active})),
            }
            })
            .collect();
        Ok(json!({
            "next": start + page.len() as u64,
            "lost": start - after,
            "changes": changes,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_are_kept_and_the_list_stays_bounded() {
        let status = ScriptStatus::default();
        let can = ChannelId::new(3);
        status.set_channel(can, CanBusState::ErrorActive);
        status.set_recording(false);
        assert_eq!(status.lock().next, 0, "the state before was the same");
        status.set_channel(can, CanBusState::BusOff);
        status.set_channel(can, CanBusState::BusOff);
        status.set_recording(true);
        assert_eq!(status.channel_name(can), "bus_off");
        assert_eq!(status.channel_name(ChannelId::new(4)), "error_active");
        assert_eq!(
            status.lock().changes,
            [
                Change::Channel {
                    channel: can,
                    old: CanBusState::ErrorActive,
                    new: CanBusState::BusOff,
                },
                Change::Recording(true),
            ]
        );
        for index in 0..CAPACITY {
            status.set_recording(index % 2 == 1);
        }
        let inner = status.lock();
        assert_eq!(inner.changes.len(), CAPACITY);
        assert_eq!(inner.next, CAPACITY as u64 + 2);
    }
}
