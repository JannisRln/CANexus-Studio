//! How well a running script keeps up (REQ-SCR-040, REQ-SCR-041).
//!
//! The host sees what waits for the script and when it last came for data,
//! even if a handler never returns. The worker reports how long its handlers
//! and the garbage collection of Python took. Nothing here influences
//! delivery.

use super::{Binding, WireReply};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Longest handler name that is kept, in characters.
const MAX_NAME: usize = 64;

/// Handler times a script reported about itself.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScriptCallbacks {
    /// Longest call of a handler in this run.
    pub longest: Duration,
    /// Name of that handler.
    pub longest_name: String,
    /// Longest pause for the garbage collection of Python in this run.
    pub longest_collection: Duration,
}

/// What waits for a script and what it lost.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScriptQueue {
    /// Events that wait for the script.
    pub waiting_events: u64,
    /// Most batches that ever waited on one channel.
    pub peak_batches: usize,
    /// Batches one channel can hold before events are lost.
    pub capacity_batches: usize,
    /// Events the script missed because its queue was full.
    pub lost_events: u64,
    /// Time since the script last came for data, while it does something
    /// else. `None` while it waits for data.
    pub away: Option<Duration>,
}

/// Load of one running script.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScriptLoad {
    /// Sum of the channels the script receives; `None` if it receives none,
    /// and after its end.
    pub queue: Option<ScriptQueue>,
    /// `None` until the script ran a handler.
    pub callbacks: Option<ScriptCallbacks>,
}

#[derive(Debug, Default)]
struct Inner {
    callbacks: Option<ScriptCallbacks>,
    /// When the last answer to a data request left the host.
    answered: Option<Instant>,
}

#[derive(Debug, Default)]
pub(super) struct LoadMeter(Mutex<Inner>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportParams {
    callback_us: u64,
    callback: String,
    collection_us: u64,
}

impl LoadMeter {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers one data request and notes when the script is on its own.
    pub(super) fn data_request(
        &self,
        answer: impl FnOnce() -> Result<WireReply, &'static str>,
    ) -> Result<WireReply, &'static str> {
        self.lock().answered = None;
        let reply = answer();
        self.lock().answered = Some(Instant::now());
        reply
    }

    /// Takes the longest times since the report before.
    pub(super) fn report(&self, params: &Value) -> Result<Value, &'static str> {
        let report: ReportParams =
            serde_json::from_value(params.clone()).map_err(|_| "invalid_params")?;
        let mut inner = self.lock();
        let callbacks = inner.callbacks.get_or_insert_default();
        let longest = Duration::from_micros(report.callback_us);
        if longest > callbacks.longest || callbacks.longest_name.is_empty() {
            callbacks.longest = longest;
            callbacks.longest_name = report
                .callback
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_NAME)
                .collect();
        }
        callbacks.longest_collection = callbacks
            .longest_collection
            .max(Duration::from_micros(report.collection_us));
        Ok(json!({}))
    }

    fn away(&self) -> Option<Duration> {
        self.lock().answered.map(|answered| answered.elapsed())
    }
}

impl Binding {
    /// Load as it is now. Takes only short locks and never waits for the
    /// script.
    pub(super) fn load(&self) -> ScriptLoad {
        let callbacks = self.load.lock().callbacks.clone();
        // A prepared script receives through the binding of its activation.
        let active = self
            .prepared
            .as_ref()
            .and_then(super::PreparedControl::active);
        let receiver = active.as_deref().unwrap_or(self);
        let Ok(events) = receiver.events.lock() else {
            return ScriptLoad {
                queue: None,
                callbacks,
            };
        };
        let mut queue = ScriptQueue {
            capacity_batches: receiver.queue_batches,
            away: self.load.away(),
            ..ScriptQueue::default()
        };
        let mut channels = 0;
        // Nobody misses the events of a channel the script never asked for.
        for state in events.iter().filter(|state| state.wanted) {
            let Some(status) = state.subscription.status() else {
                continue;
            };
            channels += 1;
            queue.waiting_events = queue
                .waiting_events
                .saturating_add(status.pending_events)
                .saturating_add(state.retained_count() as u64);
            queue.peak_batches = queue.peak_batches.max(status.peak_pending_batches);
            queue.lost_events = queue.lost_events.saturating_add(status.overflow_events);
        }
        ScriptLoad {
            queue: (channels > 0).then_some(queue),
            callbacks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn callbacks(meter: &LoadMeter) -> ScriptCallbacks {
        meter.lock().callbacks.clone().unwrap()
    }

    #[test]
    fn the_longest_times_of_all_reports_are_kept() {
        let meter = LoadMeter::default();
        let report = |callback_us: u64, callback: &str, collection_us: u64| {
            meter.report(&json!({
                "callback_us": callback_us, "callback": callback, "collection_us": collection_us,
            }))
        };
        report(1500, "on_speed", 20).unwrap();
        report(900, "on_rpm", 4000).unwrap();
        report(0, "", 0).unwrap();
        let kept = callbacks(&meter);
        assert_eq!(kept.longest, Duration::from_micros(1500));
        assert_eq!(kept.longest_name, "on_speed");
        assert_eq!(kept.longest_collection, Duration::from_millis(4));
        report(2000, &format!("a\n{}", "é".repeat(500)), 0).unwrap();
        assert_eq!(callbacks(&meter).longest_name.chars().count(), MAX_NAME);
        assert!(!callbacks(&meter).longest_name.contains('\n'));
        for wrong in [
            json!({"callback_us": -1, "callback": "a", "collection_us": 0}),
            json!({"callback_us": 1.5, "callback": "a", "collection_us": 0}),
            json!({"callback_us": 1, "callback": "a"}),
        ] {
            assert_eq!(meter.report(&wrong), Err("invalid_params"));
        }
    }

    #[test]
    fn a_script_is_only_away_between_two_requests() {
        let meter = LoadMeter::default();
        assert_eq!(meter.away(), None);
        let reply = meter.data_request(|| {
            assert_eq!(meter.away(), None, "waiting for data is not being away");
            Err("rate_limited")
        });
        assert!(reply.is_err());
        assert!(meter.away().is_some());
    }
}
