//! Signals whose values a running script sets (REQ-SIG-013).
//!
//! They are computed signals without a formula. A script works on its own
//! process, so its values reach the store later than the frames that caused
//! them; they keep the time the script gives them.

use super::{
    computed::ComputedSet, Bus, Chunk, FeedOrigin, Input, MeasurementObservation,
    MeasurementReading, MeasurementScalar, PushOutcome, Sample, SampleProvenance, SignalFeed,
    SignalKey, StoreState, NO_LABEL,
};
use crate::{
    event::ChannelId,
    measurement::ComputedSignalKey,
    time::{EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// A script handles an event at most a little before the decoder stores it.
/// Later times are a mistake and would hide all values up to then.
const MAX_AHEAD_S: f64 = 1.0;

/// Longest time the end of a script waits for space in the queue.
const END_WAIT: Duration = Duration::from_millis(500);

const NANOSECOND: TimestampResolution = match TimestampResolution::new(1, 1) {
    Some(resolution) => resolution,
    None => unreachable!(),
};

/// Time of a value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScriptTime {
    /// Elapsed time in the clock of the measurement.
    pub timestamp_ns: u64,
    /// Position in the recording, as in [`SignalFeed::submit_timeline`].
    pub timeline_ns: Option<u64>,
}

/// One value a script sets.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptSample {
    /// The computed signal.
    pub signal: ComputedSignalKey,
    /// Physical value; one that is not finite is stored as invalid.
    pub value: f64,
    /// `None` for the time of the newest frame.
    pub time: Option<ScriptTime>,
}

impl SignalFeed {
    /// Offers a value of a script. A replay waits for space in the queue, a
    /// measurement counts the value as lost. `false` if this feed no longer
    /// feeds the store.
    pub fn submit_script(
        &self,
        sample: ScriptSample,
        source: SourceId,
        channel: ChannelId,
    ) -> bool {
        let bus = Bus {
            source: source.get(),
            channel: channel.get(),
        };
        self.send_script(Input::Script { sample, bus })
    }

    /// The signal of this name that a script may set.
    pub fn script_signal(&self, name: &str) -> Result<ComputedSignalKey, &'static str> {
        let state = super::lock(&self.shared.state);
        let mut named = state.computed.signals().filter(|s| s.name == name);
        let signal = named.next().ok_or("unknown_signal")?;
        if named.next().is_some() {
            return Err("ambiguous_signal");
        }
        if signal.formula.is_some() {
            return Err("signal_has_formula");
        }
        let key = signal.meta.key.as_computed();
        key.cloned().ok_or("unknown_signal")
    }

    /// The computed signals of the project.
    #[must_use]
    pub fn computed(&self) -> Arc<ComputedSet> {
        Arc::clone(super::lock(&self.shared.state).computed())
    }

    /// Tells that no script sets these signals any more.
    pub fn end_script(&self, signals: Vec<ComputedSignalKey>) {
        let Some((producer, epoch)) = self.owner_admission().filter(|_| !signals.is_empty()) else {
            return;
        };
        // Losing this would show the last value as current: wait for space,
        // which the decoder makes unless it hangs.
        let deadline = Instant::now() + END_WAIT;
        let chunk = Chunk {
            epoch,
            origin: self.origin,
            producer,
            input: Input::ScriptEnded(signals),
        };
        self.shared.queue.push_wait(chunk, || {
            self.accepts_owner(producer, epoch) && Instant::now() < deadline
        });
    }

    fn send_script(&self, input: Input) -> bool {
        let Some((producer, epoch)) = self.owner_admission() else {
            return false;
        };
        self.push(producer, epoch, input, 1);
        true
    }

    /// Whether this feed belongs to a replay.
    #[must_use]
    pub fn is_replay(&self) -> bool {
        self.origin == FeedOrigin::Replay
    }
}

impl StoreState {
    pub(super) fn is_script(&self, key: &SignalKey) -> bool {
        self.computed
            .get(key)
            .is_some_and(|signal| signal.formula.is_none())
    }

    pub(super) fn process_script(&mut self, sample: ScriptSample, bus: Bus) {
        let key = SignalKey::Computed(sample.signal);
        if !self.is_script(&key) {
            // Deleted or changed while the script runs.
            self.counters.foreign_samples += 1;
            return;
        }
        if !self.script_signals.contains(&key) {
            self.script_signals.push(key.clone());
        }
        let Some((newest, stamp)) = self.newest_t.zip(self.newest_stamp) else {
            self.counters.untimed += 1;
            return;
        };
        let (timestamp, t) = match sample.time {
            None => (stamp, newest),
            Some(time) => {
                let timestamp = EventTimestamp::new(
                    time.timestamp_ns,
                    stamp.domain,
                    NANOSECOND,
                    TimestampOrigin::Host,
                    TimestampQuality::Uncorrelated,
                );
                let t = match time.timeline_ns {
                    Some(ns) => ns as f64 / 1e9,
                    None => match self.project_time(timestamp) {
                        Some(t) => t,
                        None => return,
                    },
                };
                (timestamp, t)
            }
        };
        if t > newest + MAX_AHEAD_S {
            self.counters.untimed += 1;
            return;
        }
        let Some(index) = self.series_index(&key, bus) else {
            return;
        };
        let reading = if sample.value.is_finite() {
            MeasurementReading::Valid {
                raw: None,
                physical: MeasurementScalar::Float(sample.value),
            }
        } else {
            MeasurementReading::Invalid
        };
        let sample = Sample {
            observation: MeasurementObservation {
                timestamp,
                uncertainty_ns: None,
                provenance: SampleProvenance::Computed {
                    source: SourceId::new(bus.source),
                    channel: ChannelId::new(bus.channel),
                    event_id: None,
                },
                reading,
            },
            t,
            label: NO_LABEL,
        };
        match self.series[index].push(sample) {
            PushOutcome::Stored => self.counters.decoded_samples += 1,
            PushOutcome::Evicted => {
                self.counters.decoded_samples += 1;
                self.counters.evicted_samples += 1;
            }
            PushOutcome::OutOfOrder => self.counters.out_of_order += 1,
        }
        self.compute(false);
    }

    pub(super) fn end_script(&mut self, signals: &[ComputedSignalKey]) {
        self.script_signals
            .retain(|key| !key.as_computed().is_some_and(|key| signals.contains(key)));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::{
        computed::ComputedSignal,
        test_support::{observed, SRC},
        Freshness, SeriesMeta, SignalHub,
    };
    use super::*;
    use crate::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::Observed,
        measurement::formula::Formula,
    };

    pub(crate) fn meta(id: &str, unit: &str) -> SeriesMeta {
        SeriesMeta {
            key: SignalKey::Computed(ComputedSignalKey { id: id.into() }),
            message_name: "Computed".into(),
            unit: unit.into(),
            labels: Vec::new(),
            color: 0,
        }
    }

    /// `power` is set by a script, `double` is a formula of it.
    pub(crate) fn define(hub: &SignalHub, unit: &str) {
        let script = ComputedSignal {
            meta: meta("power", unit),
            name: "Battery power".into(),
            formula: None,
            inputs: Vec::new(),
        };
        let formula = ComputedSignal {
            meta: meta("double", unit),
            name: "Double".into(),
            formula: Some(Formula::parse("2 * P").unwrap()),
            inputs: vec![meta("power", unit)],
        };
        let (set, left) = ComputedSet::new(vec![formula, script]);
        assert!(left.is_empty());
        hub.with_state(|state| state.set_computed(Arc::new(set)));
    }

    pub(crate) fn frame(ms: u64) -> Observed<CanFrame> {
        let id = CanId::standard(1).unwrap();
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 1, &[1]).unwrap();
        observed(frame, 1, ms, ms)
    }

    /// Time in milliseconds and value; NaN for one that is not valid.
    pub(crate) fn values(hub: &SignalHub, id: &str) -> Vec<(u64, f64)> {
        let key = meta(id, "").key;
        hub.with_state(|state| {
            let mut series = state.series().iter();
            let series = series.find(|series| series.meta.key == key);
            let samples = series.map(|series| series.samples().iter());
            let samples = samples.into_iter().flatten();
            samples
                .map(|sample| {
                    let value = sample.observation.reading.physical();
                    let value = value.map_or(f64::NAN, MeasurementScalar::as_f64);
                    ((sample.t * 1e3).round() as u64, value)
                })
                .collect()
        })
    }

    pub(crate) fn wait(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn values_of_a_script_have_their_time_and_end_with_it() {
        let hub = SignalHub::with_capacity(100).unwrap();
        define(&hub, "W");
        for id in ["power", "double"] {
            hub.with_state(|state| state.select(meta(id, "W")).unwrap());
        }
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        let set = |value, ms: Option<u64>| {
            let sample = ScriptSample {
                signal: feed.script_signal("Battery power").unwrap(),
                value,
                time: ms.map(|ms| ScriptTime {
                    timestamp_ns: ms * 1_000_000,
                    timeline_ns: None,
                }),
            };
            assert!(feed.submit_script(sample, SRC, ChannelId::new(1)));
        };
        assert_eq!(feed.script_signal("Double"), Err("signal_has_formula"));
        assert_eq!(feed.script_signal("power"), Err("unknown_signal"));
        // Without any message there is no time yet.
        set(1.0, None);
        feed.submit(&[frame(100), frame(150)]);
        set(2.0, Some(120));
        set(f64::NAN, Some(130));
        set(3.0, None);
        // Too early, before the measurement, and far ahead of it.
        for ms in [110, 50, 90_000] {
            set(9.0, Some(ms));
        }
        set(4.0, None);
        wait("four values", || values(&hub, "power").len() == 4);
        let shown = values(&hub, "power");
        assert!(shown[1].1.is_nan());
        assert_eq!(
            (shown[0], shown[2..].to_vec()),
            ((20, 2.0), vec![(50, 3.0), (50, 4.0)])
        );
        wait("the formula", || values(&hub, "double").len() == 4);
        assert_eq!(values(&hub, "double")[3], (50, 8.0));
        let key = meta("power", "").key;
        let freshness = || {
            hub.with_state(|state| {
                let mut series = state.series().iter();
                let series = series.find(|series| series.meta.key == key).unwrap();
                state.freshness(series)
            })
        };
        assert_eq!(freshness(), Freshness::Fresh);
        // Another unit: values nobody can compute again are kept.
        define(&hub, "kW");
        assert_eq!(values(&hub, "power").len(), 4);
        feed.end_script(vec![feed.script_signal("Battery power").unwrap()]);
        wait("the end of the script", || {
            freshness() == Freshness::Unavailable
        });
        assert_eq!(values(&hub, "power").len(), 4);
    }
}
