//! Every new value of chosen signals for a consumer outside the store.
//!
//! Views read the retained samples when they draw. A trigger must see each
//! sample once instead, also of signals that no view shows. A [`ValueWatch`]
//! selects its signals behind the visible ones and collects their samples
//! until the consumer takes them.

use super::{lock, Bus, Sample, SeriesMeta, Shared, SignalFeed, SignalKey, StoreState, MAX_SERIES};
use crate::{
    event::{ChannelId, RawEventId},
    measurement::MeasurementReading,
    time::EventTimestamp,
    SourceId,
};
use std::{
    collections::{HashSet, VecDeque},
    sync::{atomic::Ordering, Arc, Mutex},
};

/// Values kept for a consumer that has not taken them yet; the oldest are lost
/// first.
pub const WATCH_CAPACITY: usize = 16_384;

/// One value of a watched signal.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchedValue {
    /// The signal.
    pub signal: SignalKey,
    /// Source its messages come from.
    pub source: SourceId,
    /// Channel its messages were received on.
    pub channel: ChannelId,
    /// When the value was measured.
    pub timestamp: EventTimestamp,
    /// The same time on the axis of the views; in a replay the position in
    /// the recording, in seconds.
    pub t: f64,
    /// The message that carried the value.
    pub event_id: Option<RawEventId>,
    /// Physical value; `None` if there is no valid one any more.
    pub value: Option<f64>,
}

#[derive(Debug, Default)]
struct Queue {
    values: VecDeque<WatchedValue>,
    lost: u64,
}

/// Signals of one consumer. Dropping it ends the selection.
pub struct ValueWatch {
    shared: Arc<Shared>,
    id: u64,
    queue: Arc<Mutex<Queue>>,
}

impl SignalFeed {
    /// Watches signals of this acquisition; `None` for a feed that is not
    /// bound to one. Values arrive only while the store decodes this feed.
    #[must_use]
    pub fn watch(&self) -> Option<ValueWatch> {
        self.add_watch(true)
    }

    /// Like [`Self::watch`], but only keeps the signals measured, for
    /// [`Self::newest`]; there is nothing to take.
    #[must_use]
    pub fn hold(&self) -> Option<ValueWatch> {
        self.add_watch(false)
    }

    /// The newest value of a signal that is selected or watched, with `None`
    /// as its value if it is no longer measured.
    #[must_use]
    pub fn newest(&self, key: &SignalKey) -> Option<WatchedValue> {
        let producer = self.producer?.id;
        let state = lock(&self.shared.state);
        if state.feeder != Some(producer) {
            return None;
        }
        let series = state.series.iter().filter(|series| &series.meta.key == key);
        let newest = series.filter_map(|series| {
            let gap = |sample: &&Sample| sample.observation.reading != MeasurementReading::Gap;
            Some((series.bus, *series.samples().iter().rev().find(gap)?))
        });
        let (bus, sample) = newest.max_by(|(_, a), (_, b)| a.t.total_cmp(&b.t))?;
        let measured = state.is_measured(key);
        let value = Some(sample.value()).filter(|value| measured && value.is_finite());
        Some(watched_value(key, bus, &sample, value))
    }

    fn add_watch(&self, collects: bool) -> Option<ValueWatch> {
        let producer = self.producer?;
        let queue = Arc::new(Mutex::new(Queue::default()));
        let mut state = lock(&self.shared.state);
        state.watch_ids += 1;
        let id = state.watch_ids;
        state.watches.push(Watch {
            id,
            producer: producer.id,
            collects,
            signals: Vec::new(),
            queue: Arc::clone(&queue),
        });
        Some(ValueWatch {
            shared: Arc::clone(&self.shared),
            id,
            queue,
        })
    }
}

impl ValueWatch {
    /// Replaces the watched signals. A new one starts with its latest value,
    /// if it has one; a signal that stays goes on without a gap.
    pub fn set_signals(&self, signals: Vec<SeriesMeta>) {
        self.change(|state| state.replace_watched(self.id, signals));
    }

    /// Appends the values since the last call to `into`, in the order in which
    /// they were decoded, and returns how many were lost before them.
    pub fn take(&self, into: &mut Vec<WatchedValue>) -> u64 {
        let mut queue = lock(&self.queue);
        into.extend(queue.values.drain(..));
        std::mem::take(&mut queue.lost)
    }

    /// Number of values that wait.
    #[must_use]
    pub fn waiting(&self) -> usize {
        lock(&self.queue).values.len()
    }

    fn change(&self, change: impl FnOnce(&mut StoreState)) {
        let mut state = lock(&self.shared.state);
        change(&mut state);
        state.settle_inputs();
        state.revision += 1;
        self.shared
            .selected
            .store(state.selection.len(), Ordering::Relaxed);
    }
}

impl Drop for ValueWatch {
    fn drop(&mut self) {
        self.change(|state| state.watches.retain(|watch| watch.id != self.id));
    }
}

/// The store's side of a [`ValueWatch`].
#[derive(Debug)]
pub(super) struct Watch {
    id: u64,
    producer: u64,
    collects: bool,
    signals: Vec<Watched>,
    queue: Arc<Mutex<Queue>>,
}

#[derive(Debug)]
struct Watched {
    meta: SeriesMeta,
    /// Values before the signal was chosen are no news.
    from: f64,
    tracks: Vec<Track>,
}

/// What was handed over from one bus.
#[derive(Debug)]
struct Track {
    bus: Bus,
    /// Identity of the series and samples taken from it.
    serial: u64,
    taken: u64,
    /// Last sample handed over.
    last: Option<Sample>,
    /// Up to this time an earlier series with the same values was read. The
    /// values of a computed signal can be computed again.
    done: f64,
    /// The consumer has a valid value.
    valid: bool,
}

impl Watched {
    fn value(&self, bus: Bus, sample: &Sample, value: Option<f64>) -> WatchedValue {
        watched_value(&self.meta.key, bus, sample, value)
    }
}

fn watched_value(key: &SignalKey, bus: Bus, sample: &Sample, value: Option<f64>) -> WatchedValue {
    WatchedValue {
        signal: key.clone(),
        source: SourceId::new(bus.source),
        channel: ChannelId::new(bus.channel),
        timestamp: sample.observation.timestamp,
        t: sample.t,
        event_id: sample.event_id(),
        value,
    }
}

impl Queue {
    fn push(&mut self, value: WatchedValue) {
        if self.values.len() >= WATCH_CAPACITY {
            self.values.pop_front();
            self.lost += 1;
        }
        self.values.push_back(value);
    }
}

impl StoreState {
    fn replace_watched(&mut self, id: u64, signals: Vec<SeriesMeta>) {
        let from = self.newest_t.unwrap_or(f64::NEG_INFINITY);
        let Some(watch) = self.watches.iter_mut().find(|watch| watch.id == id) else {
            return;
        };
        let mut old = std::mem::take(&mut watch.signals);
        let mut known = HashSet::new();
        for meta in signals {
            if watch.signals.len() >= MAX_SERIES
                || !meta.fits_budget()
                || !known.insert(meta.key.clone())
            {
                continue;
            }
            let kept = old.iter().position(|watched| watched.meta.key == meta.key);
            watch.signals.push(match kept {
                Some(index) => Watched {
                    meta,
                    ..old.swap_remove(index)
                },
                None => Watched {
                    meta,
                    from,
                    tracks: Vec::new(),
                },
            });
        }
    }

    /// Descriptions of all watched signals.
    pub(super) fn watched(&self) -> Vec<SeriesMeta> {
        let watches = self.watches.iter();
        watches
            .flat_map(|watch| &watch.signals)
            .map(|watched| watched.meta.clone())
            .collect()
    }

    /// The samples and their times are gone, for example after a seek.
    pub(super) fn reset_watches(&mut self) {
        for watch in &mut self.watches {
            *lock(&watch.queue) = Queue::default();
            for watched in &mut watch.signals {
                watched.from = f64::NEG_INFINITY;
                watched.tracks.clear();
            }
        }
    }

    /// Hands new samples to the watches of the acquisition that is decoded.
    pub(super) fn forward_watched(&mut self) {
        if self.watches.is_empty() {
            return;
        }
        let mut watches = std::mem::take(&mut self.watches);
        for watch in &mut watches {
            if Some(watch.producer) != self.feeder || !watch.collects {
                continue;
            }
            let mut queue = lock(&watch.queue);
            for watched in &mut watch.signals {
                self.forward(watched, &mut queue);
            }
        }
        self.watches = watches;
    }

    fn forward(&self, watched: &mut Watched, queue: &mut Queue) {
        let key = &watched.meta.key;
        for series in self.series.iter().filter(|s| &s.meta.key == key) {
            let position = watched.tracks.iter().position(|t| t.bus == series.bus);
            let index = position.unwrap_or_else(|| {
                watched.tracks.push(Track {
                    bus: series.bus,
                    serial: series.serial,
                    taken: 0,
                    last: None,
                    done: f64::NEG_INFINITY,
                    valid: false,
                });
                watched.tracks.len() - 1
            });
            let track = &mut watched.tracks[index];
            let evicted = series.evicted();
            if track.serial == series.serial && track.last.is_some() {
                queue.lost += evicted.saturating_sub(track.taken);
            }
            if track.serial != series.serial {
                track.serial = series.serial;
                track.taken = 0;
                track.done = track.last.map_or(f64::NEG_INFINITY, |sample| sample.t);
            }
            let unread = usize::try_from(track.taken.saturating_sub(evicted)).unwrap_or(usize::MAX);
            track.taken = evicted + series.len() as u64;
            let mut first = None;
            let mut fresh = Vec::new();
            for sample in series.samples().iter().skip(unread) {
                if sample.observation.reading == MeasurementReading::Gap || sample.t <= track.done {
                    continue;
                }
                if sample.t < watched.from {
                    first = Some(*sample);
                } else {
                    fresh.push(*sample);
                }
            }
            let first = first.filter(|_| track.last.is_none());
            for sample in first.into_iter().chain(fresh) {
                let value = Some(sample.value()).filter(|value| value.is_finite());
                let track = &mut watched.tracks[index];
                track.valid = value.is_some();
                track.last = Some(sample);
                queue.push(watched.value(series.bus, &sample, value));
            }
        }
        if watched.tracks.iter().all(|track| !track.valid) {
            return;
        }
        let measured = self.is_measured(key);
        for track in 0..watched.tracks.len() {
            let track = &mut watched.tracks[track];
            if measured || !std::mem::take(&mut track.valid) {
                continue;
            }
            let bus = track.bus;
            if let Some(sample) = track.last {
                queue.push(watched.value(bus, &sample, None));
            }
        }
    }

    /// Whether the signal, and all it is computed from, is still measured. In
    /// a recording the measurement can have ended before the position.
    fn is_measured(&self, key: &SignalKey) -> bool {
        let own = [key.clone()];
        let sources = match key.as_computed() {
            Some(_) if !self.is_script(key) => self.computed.sources(key),
            _ => &own[..],
        };
        let now = self.newest_t.unwrap_or(f64::NEG_INFINITY);
        self.object_available(key)
            && sources.iter().all(|source| {
                let mut series = self.series.iter();
                let series = series.position(|series| &series.meta.key == source);
                series.is_none_or(|series| now <= self.input_end(source, series))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        computed::{tests::xcp, ComputedSet, ComputedSignal},
        script::{
            tests::{define, frame, meta, wait},
            ScriptSample, ScriptTime,
        },
        test_support::SRC,
        FeedOrigin, SignalHub,
    };
    use super::*;
    use crate::measurement::{
        formula::Formula, xcp::XcpBatch, MeasurementObservation, MeasurementScalar,
        SampleProvenance,
    };

    fn set(feed: &SignalFeed, ms: u64, value: f64) {
        let sample = ScriptSample {
            signal: feed.script_signal("Battery power").unwrap(),
            value,
            time: Some(ScriptTime {
                timestamp_ns: ms * 1_000_000,
                timeline_ns: None,
            }),
        };
        assert!(feed.submit_script(sample, SRC, ChannelId::new(1)));
    }

    /// Time in milliseconds since the first frame, signal and value.
    fn taken(watch: &ValueWatch) -> Vec<(u64, String, Option<f64>)> {
        let mut values = Vec::new();
        assert_eq!(watch.take(&mut values), 0);
        let mut values: Vec<_> = values
            .into_iter()
            .map(|value| {
                let id = value.signal.as_computed().unwrap().id.clone();
                ((value.t * 1e3).round() as u64, id, value.value)
            })
            .collect();
        values.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        values
    }

    fn at(ms: u64, id: &str, value: impl Into<Option<f64>>) -> (u64, String, Option<f64>) {
        (ms, id.to_owned(), value.into())
    }

    /// Waits until the decoder has handled everything, also what it does only
    /// when nothing is left.
    fn settle(feed: &SignalFeed) {
        assert!(feed.drain(std::time::Duration::from_secs(10)));
        std::thread::sleep(std::time::Duration::from_millis(120));
    }

    #[test]
    fn each_value_of_a_signal_no_view_shows_arrives_once() {
        let hub = SignalHub::with_capacity(100).unwrap();
        define(&hub, "W");
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        let watch = feed.watch().unwrap();
        // The script signal is needed by the formula and watched itself.
        watch.set_signals(vec![meta("double", "W"), meta("power", "W")]);
        assert!(hub.with_state(|state| state.selection().is_empty()));
        feed.submit(&[frame(0), frame(100)]);
        set(&feed, 10, 1.0);
        set(&feed, 20, f64::NAN);
        settle(&feed);
        assert_eq!(
            taken(&watch),
            [
                at(10, "double", 2.0),
                at(10, "power", 1.0),
                at(20, "double", None),
                at(20, "power", None)
            ]
        );
        set(&feed, 30, 2.0);
        settle(&feed);
        let news = [at(30, "double", 4.0), at(30, "power", 2.0)];
        assert_eq!(taken(&watch), news);
        // A view that shows the signal and leaves again changes nothing.
        let shown = meta("power", "W");
        hub.with_state(|state| state.select(shown.clone()).unwrap());
        hub.with_state(|state| state.deselect(&shown.key));
        settle(&feed);
        assert_eq!(taken(&watch), []);
        // The script ended: neither signal has a value any more.
        feed.end_script(vec![shown.key.as_computed().unwrap().clone()]);
        settle(&feed);
        let ended = [at(30, "double", None), at(30, "power", None)];
        assert_eq!(taken(&watch), ended);
        settle(&feed);
        assert_eq!(taken(&watch), []);
        drop(watch);
        hub.with_state(|state| assert!(state.series().is_empty()));
    }

    #[test]
    fn old_values_are_no_news_for_a_new_watch_or_a_changed_formula() {
        let hub = SignalHub::with_capacity(100).unwrap();
        define(&hub, "W");
        hub.with_state(|state| state.select(meta("power", "W")).unwrap());
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        feed.submit(&[frame(0), frame(100)]);
        set(&feed, 10, 1.0);
        set(&feed, 20, 2.0);
        settle(&feed);
        let watch = feed.watch().unwrap();
        watch.set_signals(vec![meta("double", "W")]);
        settle(&feed);
        // Only the value it has now.
        assert_eq!(taken(&watch), [at(20, "double", 4.0)]);
        // The formula changes while it is watched.
        let formula = ComputedSignal {
            meta: meta("double", "W"),
            name: "Double".into(),
            formula: Some(Formula::parse("20 * P").unwrap()),
            inputs: vec![meta("power", "W")],
        };
        let script = hub.with_state(|state| {
            let signal = state.computed().get(&meta("power", "").key);
            signal.unwrap().clone()
        });
        let (changed, _) = ComputedSet::new(vec![formula, script]);
        hub.with_state(|state| state.set_computed(Arc::new(changed)));
        settle(&feed);
        assert_eq!(taken(&watch), []);
        set(&feed, 110, 3.0);
        settle(&feed);
        assert_eq!(taken(&watch), [at(110, "double", 60.0)]);
    }

    #[test]
    fn a_retired_acquisition_ends_the_value_and_a_slow_consumer_loses_the_oldest() {
        let hub = SignalHub::with_capacity(100).unwrap();
        let (acquisition, load) = xcp();
        let feed = hub.feed(FeedOrigin::Live).bind_fixture();
        let watch = feed.watch().unwrap();
        watch.set_signals(vec![load]);
        let batch = |values: std::ops::Range<u64>| XcpBatch {
            acquisition: Arc::clone(&acquisition),
            samples: values
                .map(|ms| {
                    let event = frame(ms);
                    let observation = MeasurementObservation {
                        timestamp: event.timestamp,
                        uncertainty_ns: None,
                        provenance: SampleProvenance::XcpPoll {
                            event_id: event.id,
                            channel: ChannelId::new(1),
                            message: crate::can::CanId::standard(0x601).unwrap(),
                            signal: 1,
                        },
                        reading: MeasurementReading::Valid {
                            raw: None,
                            physical: MeasurementScalar::Unsigned(ms),
                        },
                    };
                    (0, observation)
                })
                .collect(),
            dropped: 0,
        };
        feed.submit_xcp(batch(0..2));
        settle(&feed);
        let mut values = Vec::new();
        assert_eq!(watch.take(&mut values), 0);
        let last = values.last().unwrap();
        assert_eq!((values.len(), last.value), (2, Some(1.0)));
        assert_eq!(last.event_id, Some(frame(1).id));
        let capacity = WATCH_CAPACITY as u64;
        for chunk in 0..capacity / 50 + 2 {
            feed.submit_xcp(batch(chunk * 50 + 2..chunk * 50 + 52));
            assert!(feed.drain(std::time::Duration::from_secs(10)));
        }
        let all = (capacity / 50 + 2) * 50;
        values.clear();
        assert_eq!(watch.take(&mut values), all - capacity);
        assert_eq!(values.last().unwrap().value, Some((all + 1) as f64));
        acquisition.retire();
        wait("the end", || {
            values.clear();
            watch.take(&mut values);
            values.last().is_some_and(|value| value.value.is_none())
        });
    }

    #[test]
    fn a_watch_gets_only_the_values_of_its_own_acquisition() {
        let hub = SignalHub::with_capacity(100).unwrap();
        define(&hub, "W");
        assert!(hub.feed(FeedOrigin::Live).watch().is_none());
        let (live, replay) = (hub.feed(FeedOrigin::Live), hub.feed(FeedOrigin::Replay));
        let (live, replay) = (live.bind_fixture(), replay.bind_fixture());
        let watches = [&live, &replay].map(|feed| {
            let watch = feed.watch().unwrap();
            watch.set_signals(vec![meta("power", "W")]);
            watch
        });
        hub.set_active_origin(FeedOrigin::Replay);
        replay.submit(&[frame(0)]);
        set(&replay, 0, 7.0);
        settle(&replay);
        let [live, replay] = watches;
        assert_eq!(taken(&live), []);
        assert_eq!(taken(&replay), [at(0, "power", 7.0)]);
    }
}
