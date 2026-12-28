//! Recorded error frames and controller states in the order of a replay, for
//! its scripts and triggers (REQ-SCR-003, REQ-SCR-014, REQ-TX-012).
//!
//! A bus event is placed among the frames only by a clock both share: the
//! clock of the device, or the saved calibration of an MDF4 recording. An
//! event that cannot be placed is left out.

use std::{collections::HashMap, sync::Arc};

use canexus_core::{
    can::bus_event::{BusEventSet, CanBusEvent, CanBusState},
    event::{ChannelId, Observed, RawEventId},
    time::{correlation::CorrelatedTimestamp, EventTimestamp, TimestampQuality},
};

/// Saved places of recorded bus events on the timeline of an MDF4 recording.
pub(crate) type Correlations = HashMap<(RawEventId, ChannelId), CorrelatedTimestamp>;

type BusEvent = Observed<CanBusEvent>;

/// Events that can be compared with the same frames.
#[derive(Clone, Debug)]
struct Clock {
    /// Clock of the device; `None` for the timeline of an MDF4 recording.
    device: Option<EventTimestamp>,
    /// By time, which is in the ticks of the frames.
    events: Arc<[BusEvent]>,
    /// Events before the last frame; `None` before the first frame.
    passed: Option<usize>,
    /// Time of the last frame.
    frame: Option<EventTimestamp>,
}

impl Clock {
    fn fits(&self, frame: EventTimestamp) -> bool {
        match self.device {
            Some(device) => same_clock(device, frame),
            // The timeline counts nanoseconds.
            None => frame.elapsed_ns() == Some(frame.ticks),
        }
    }

    fn until(&self, frame: EventTimestamp) -> usize {
        self.events
            .partition_point(|event| event.timestamp.ticks <= frame.ticks)
    }

    /// Reports the events up to `end` with the clock of the frames.
    fn pass(&mut self, end: usize, report: &mut impl FnMut(BusEvent)) {
        let (Some(passed), Some(frame)) = (self.passed, self.frame) else {
            return;
        };
        for event in self.events.get(passed..end).unwrap_or_default() {
            let mut event = *event;
            event.timestamp = EventTimestamp {
                ticks: event.timestamp.ticks,
                ..frame
            };
            report(event);
        }
        self.passed = Some(passed.max(end));
    }
}

fn same_clock(a: EventTimestamp, b: EventTimestamp) -> bool {
    let usable = |time: EventTimestamp| time.quality != TimestampQuality::Discontinuous;
    a.domain == b.domain
        && a.resolution == b.resolution
        && a.origin == b.origin
        && usable(a)
        && usable(b)
}

/// Follows the recorded bus events during a replay. Every user has its own
/// copy, because each of them starts again at other times.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReplayBus {
    clocks: Vec<Clock>,
    /// Time of the first and the last frame of the recording.
    span: (u64, u64),
    /// The replay came here from the first frame without a jump.
    complete: bool,
}

impl ReplayBus {
    pub(crate) fn new(events: &BusEventSet, correlations: &Correlations, mdf4: bool) -> Self {
        let mut clocks: Vec<(Option<EventTimestamp>, Vec<BusEvent>)> = Vec::new();
        for event in events.events.iter() {
            let mut event = *event;
            let mut device = Some(event.timestamp);
            if mdf4 {
                let place = correlations.get(&(event.id, event.channel));
                // Late rather than early where the calibration is not exact.
                let Some(ns) = place.and_then(|place| u64::try_from(place.bounds_ns().1).ok())
                else {
                    continue;
                };
                event.timestamp.ticks = ns;
                device = None;
            }
            let known = clocks.iter_mut().find(|(known, _)| match (*known, device) {
                (Some(a), Some(b)) => same_clock(a, b),
                (a, b) => a.is_none() && b.is_none(),
            });
            match known {
                Some((_, events)) => events.push(event),
                None => clocks.push((device, vec![event])),
            }
        }
        let clocks = clocks.into_iter().map(|(device, mut events)| {
            events.sort_by_key(|event| event.timestamp.ticks);
            Clock {
                device,
                events: events.into(),
                passed: None,
                frame: None,
            }
        });
        Self {
            clocks: clocks.collect(),
            ..Self::default()
        }
    }

    /// Sets the time of the first and the last frame of the recording.
    pub(crate) fn set_span(&mut self, first_ns: u64, last_ns: u64) {
        self.span = (first_ns, last_ns);
    }

    /// The replay continues at another position.
    pub(crate) fn restart(&mut self) {
        self.complete = false;
        for clock in &mut self.clocks {
            clock.passed = None;
        }
    }

    /// Reports the events since the last frame. After a jump `states` first
    /// gets the controller states that hold there; the events before it are
    /// not reported.
    pub(crate) fn observe(
        &mut self,
        frame: EventTimestamp,
        timeline_ns: u64,
        mut states: impl FnMut(ChannelId, CanBusState),
        mut report: impl FnMut(BusEvent),
    ) {
        self.complete |= timeline_ns <= self.span.0;
        for clock in &mut self.clocks {
            if !clock.fits(frame) {
                continue;
            }
            clock.frame = Some(frame);
            let end = clock.until(frame);
            if clock.passed.is_none() {
                let start = if self.complete { 0 } else { end };
                clock.passed = Some(start);
                let mut holding = HashMap::new();
                for (index, event) in clock.events.iter().enumerate() {
                    if let CanBusEvent::StateChange { state, .. } = event.value {
                        let known = holding
                            .entry(event.channel)
                            .or_insert(CanBusState::ErrorActive);
                        if index < start {
                            *known = state;
                        }
                    }
                }
                for (channel, state) in holding {
                    states(channel, state);
                }
            }
            clock.pass(end, &mut report);
        }
    }

    /// Reports the events after the last frame of the recording, if the
    /// replay has reached it. A bus-off often ends a recording.
    pub(crate) fn finish(&mut self, timeline_ns: u64, mut report: impl FnMut(BusEvent)) {
        if timeline_ns < self.span.1 {
            return;
        }
        for clock in &mut self.clocks {
            clock.pass(clock.events.len(), &mut report);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::bus_event::BusEventRing,
        event::{EventDirection, Observed},
        time::{ClockDomainId, TimestampOrigin, TimestampResolution},
        SourceId,
    };

    fn at(domain: u64, ticks: u64) -> EventTimestamp {
        EventTimestamp::new(
            ticks,
            ClockDomainId::new(domain),
            TimestampResolution::new(1_000, 1).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        )
    }

    fn states(changes: &[(u64, u64, u32, CanBusState)]) -> BusEventSet {
        let mut ring = BusEventRing::new(16);
        for (sequence, &(domain, ticks, channel, state)) in changes.iter().enumerate() {
            ring.push(Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    sequence: sequence as u64,
                },
                channel: ChannelId::new(channel),
                timestamp: at(domain, ticks),
                direction: EventDirection::Rx,
                value: CanBusEvent::StateChange {
                    state,
                    tec: 0,
                    rec: 0,
                },
            });
        }
        ring.snapshot()
    }

    #[test]
    fn events_come_with_the_frames_of_their_clock() {
        use CanBusState::{BusOff, ErrorActive, ErrorPassive};
        let events = states(&[
            (7, 10, 0, ErrorPassive),
            (7, 20, 0, BusOff),
            (8, 5, 1, BusOff),
            (7, 40, 0, ErrorActive),
            (7, 60, 0, BusOff),
        ]);
        let mut replay = ReplayBus::new(&events, &Correlations::new(), false);
        replay.set_span(9, 50);
        type Seen = Vec<(u32, CanBusState)>;
        fn seen(replay: &mut ReplayBus, domain: u64, ticks: u64) -> (Seen, Seen) {
            let (mut states, mut events) = (Vec::new(), Vec::new());
            replay.observe(
                at(domain, ticks),
                ticks,
                |channel, state| states.push((channel.get(), state)),
                |event| events.push(change(event)),
            );
            (states, events)
        }
        fn change(event: BusEvent) -> (u32, CanBusState) {
            let CanBusEvent::StateChange { state, .. } = event.value else {
                panic!("{event:?}")
            };
            (event.channel.get(), state)
        }
        fn rest(replay: &mut ReplayBus, ticks: u64) -> Seen {
            let mut events = Vec::new();
            replay.finish(ticks, |event| events.push(change(event)));
            events
        }
        assert_eq!(seen(&mut replay, 7, 9), (vec![(0, ErrorActive)], vec![]));
        assert_eq!(seen(&mut replay, 7, 20).1, [(0, ErrorPassive), (0, BusOff)]);
        assert_eq!(seen(&mut replay, 7, 39), (vec![], vec![]));
        // The clock of the other device appears only now; nothing was skipped.
        assert_eq!(
            seen(&mut replay, 8, 12),
            (vec![(1, ErrorActive)], vec![(1, BusOff)])
        );
        // Nothing is known about a third clock.
        assert_eq!(seen(&mut replay, 9, 100), (vec![], vec![]));
        assert_eq!(rest(&mut replay, 39), [], "not at the end yet");
        assert_eq!(seen(&mut replay, 7, 50).1, [(0, ErrorActive)]);
        assert_eq!(rest(&mut replay, 50), [(0, BusOff)]);
        assert_eq!(rest(&mut replay, 50), [], "only once");
        replay.restart();
        assert_eq!(rest(&mut replay, 50), [], "nothing was played");
        // After a jump only the state that holds there.
        assert_eq!(seen(&mut replay, 7, 30), (vec![(0, BusOff)], vec![]));
        assert_eq!(seen(&mut replay, 7, 45).1, [(0, ErrorActive)]);
        // Without a calibration an MDF4 recording places nothing.
        assert!(ReplayBus::new(&events, &Correlations::new(), true)
            .clocks
            .is_empty());
    }
}
