//! Signals a script computes, `canexus.set_signal`, and the store that
//! scripts read computed signals from (REQ-SIG-013, REQ-SCR-017).
//!
//! The project names the signals; the measurement host connects its signal
//! store. A value goes there directly and never through the capture path.

use super::{computed::Reader, Binding, ScriptBacklog, ScriptList, ScriptStatus};
use crate::app_service::ClientHandle;
use crate::event::ChannelId;
use crate::measurement::runtime::script::{ScriptSample, ScriptTime};
use crate::measurement::runtime::SignalFeed;
use crate::measurement::ComputedSignalKey;
use crate::SourceId;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Where the values go.
#[derive(Clone)]
struct Output {
    feed: SignalFeed,
    source: SourceId,
    channel: ChannelId,
    first_ns: u64,
}

#[derive(Default)]
struct Inner {
    output: Option<Output>,
    /// The script that sets each signal.
    writers: HashMap<ComputedSignalKey, ClientHandle>,
    /// Scripts that read computed signals.
    readers: HashMap<ClientHandle, Reader>,
}

/// Signals set by the scripts of one measurement or replay.
#[derive(Default)]
pub(super) struct Signals(Mutex<Inner>);

impl std::fmt::Debug for Signals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signals").finish_non_exhaustive()
    }
}

impl Signals {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn feed(&self) -> Option<SignalFeed> {
        let inner = self.lock();
        inner.output.as_ref().map(|output| output.feed.clone())
    }

    pub(super) fn has_reader(&self, client: ClientHandle) -> bool {
        self.lock().readers.contains_key(&client)
    }

    /// `None` without a signal store.
    pub(super) fn with_reader<R>(
        &self,
        client: ClientHandle,
        with: impl FnOnce(&mut Reader) -> R,
    ) -> Option<R> {
        let mut inner = self.lock();
        let Inner {
            output, readers, ..
        } = &mut *inner;
        let reader = match readers.entry(client) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(Reader::new(&output.as_ref()?.feed)?),
        };
        Some(with(reader))
    }

    pub(super) fn each_reader<R>(&self, with: impl FnMut(&mut Reader) -> R) -> Vec<R> {
        self.lock().readers.values_mut().map(with).collect()
    }

    /// How far every script has read, and how much it has not.
    pub(super) fn backlogs(&self) -> Vec<ScriptBacklog> {
        let inner = self.lock();
        let readers = inner.readers.iter();
        readers
            .map(|(&client, reader)| ScriptBacklog {
                client,
                list: ScriptList::Computed,
                position: reader.read,
                waiting: reader.backlog(),
            })
            .collect()
    }

    /// The script ended: nobody sets its signals any more.
    pub(super) fn release(&self, client: ClientHandle) {
        let mut inner = self.lock();
        let mut ended = Vec::new();
        inner.writers.retain(|signal, writer| {
            let keep = *writer != client;
            if !keep {
                ended.push(signal.clone());
            }
            keep
        });
        let output = inner.output.clone();
        let reader = inner.readers.remove(&client);
        drop(inner);
        drop(reader);
        if let Some(output) = output {
            output.feed.end_script(ended);
        }
    }
}

impl ScriptStatus {
    /// Connects the signal store that shows the values scripts set. They
    /// belong to `source` and `channel`. A replay gives the time of its first
    /// frame, from which the store counts.
    pub fn set_signal_output(
        &self,
        feed: SignalFeed,
        source: SourceId,
        channel: ChannelId,
        first_ns: u64,
    ) {
        self.signals.lock().output = Some(Output {
            feed,
            source,
            channel,
            first_ns,
        });
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SetParams {
    name: String,
    /// `None` for a value that is not finite, which JSON cannot carry.
    value: Option<f64>,
    /// Time and channel of the event the value belongs to.
    timestamp_ns: Option<u64>,
    /// Instead, the position of a replay a timer ran for.
    timeline_ns: Option<u64>,
    channel: Option<String>,
}

impl Binding {
    pub(super) fn set_signal(&self, params: SetParams) -> Result<Value, &'static str> {
        self.session.ok_or("no_measurement")?;
        let status = self.status.as_ref().ok_or("no_measurement")?;
        // The measurement may be over, or the script was never allowed to
        // take part in it.
        let names = self.readable_channels()?;
        let output = status.signals.lock().output.clone();
        let output = output.ok_or("no_measurement")?;
        let signal = output.feed.script_signal(&params.name)?;
        {
            let mut inner = status.signals.lock();
            let writer = inner.writers.entry(signal.clone()).or_insert(self.client);
            if *writer != self.client {
                return Err("signal_in_use");
            }
        }
        let channel = match params.channel {
            Some(wanted) => names.iter().find(|(_, name)| **name == wanted),
            None if names.len() == 1 => names.iter().next(),
            None => None,
        };
        let channel = channel.map(|(id, _)| *id);
        let position = |timeline: u64| Some(timeline.saturating_sub(output.first_ns));
        let time = match (params.timestamp_ns, params.timeline_ns) {
            (Some(timestamp_ns), _) if !output.feed.is_replay() => Some(ScriptTime {
                timestamp_ns,
                timeline_ns: None,
            }),
            (Some(timestamp_ns), _) => {
                let offset = status.replay_offset(channel)?;
                let timeline = offset.and_then(|by| timestamp_ns.checked_add_signed(by));
                timeline.map(|timeline| ScriptTime {
                    timestamp_ns,
                    timeline_ns: position(timeline),
                })
            }
            (None, Some(timeline)) if output.feed.is_replay() => Some(ScriptTime {
                timestamp_ns: timeline,
                timeline_ns: position(timeline),
            }),
            _ => None,
        };
        let sample = ScriptSample {
            signal,
            value: params.value.unwrap_or(f64::NAN),
            time,
        };
        // While the views show something else, nobody needs the value. That is
        // no mistake of the script.
        output
            .feed
            .submit_script(sample, output.source, output.channel);
        Ok(json!({}))
    }
}
