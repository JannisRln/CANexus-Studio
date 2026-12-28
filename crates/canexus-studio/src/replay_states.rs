//! Recorded states of the CAN controllers for the scripts of a replay
//! (REQ-SCR-003, REQ-SCR-014).
//!
//! A state change is placed among the frames only by a clock both share: the
//! clock of the device, or the saved calibration of an MDF4 recording. A
//! change that cannot be placed is not reported.

use std::collections::HashMap;

use canexus_core::{
    can::bus_event::{BusEventSet, CanBusEvent, CanBusState},
    event::{ChannelId, RawEventId},
    time::{correlation::CorrelatedTimestamp, EventTimestamp, TimestampQuality},
};

/// Saved places of recorded bus events on the timeline of an MDF4 recording.
pub(crate) type Correlations = HashMap<(RawEventId, ChannelId), CorrelatedTimestamp>;

#[derive(Clone, Copy, Debug)]
struct Change {
    ticks: u128,
    channel: ChannelId,
    state: CanBusState,
}

/// Changes that can be compared with the same frames, by time.
#[derive(Debug)]
struct Clock {
    /// Clock of the device; `None` for the timeline of an MDF4 recording.
    device: Option<EventTimestamp>,
    changes: Vec<Change>,
    /// Changes before the last frame; `None` before the first one.
    passed: Option<usize>,
}

impl Clock {
    /// Time of a frame, if it can be compared.
    fn ticks(&self, frame: EventTimestamp) -> Option<u128> {
        match self.device {
            Some(device) => same_clock(device, frame).then(|| u128::from(frame.ticks)),
            None => frame.elapsed_ns().map(u128::from),
        }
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

/// Follows the recorded controller states during a replay.
#[derive(Debug, Default)]
pub(crate) struct ReplayStates(Vec<Clock>);

impl ReplayStates {
    pub(crate) fn new(events: &BusEventSet, correlations: &Correlations, mdf4: bool) -> Self {
        let mut clocks: Vec<Clock> = Vec::new();
        for event in events.events.iter() {
            let CanBusEvent::StateChange { state, .. } = event.value else {
                continue;
            };
            let (device, ticks) = if mdf4 {
                let place = correlations.get(&(event.id, event.channel));
                // Late rather than early where the calibration is not exact.
                match place.and_then(|place| u128::try_from(place.bounds_ns().1).ok()) {
                    Some(ticks) => (None, ticks),
                    None => continue,
                }
            } else {
                (Some(event.timestamp), u128::from(event.timestamp.ticks))
            };
            let change = Change {
                ticks,
                channel: event.channel,
                state,
            };
            let known = clocks
                .iter_mut()
                .find(|clock| match (clock.device, device) {
                    (Some(a), Some(b)) => same_clock(a, b),
                    (a, b) => a.is_none() && b.is_none(),
                });
            match known {
                Some(clock) => clock.changes.push(change),
                None => clocks.push(Clock {
                    device,
                    changes: vec![change],
                    passed: None,
                }),
            }
        }
        for clock in &mut clocks {
            clock.changes.sort_by_key(|change| change.ticks);
        }
        Self(clocks)
    }

    /// The replay continues at another position.
    pub(crate) fn restart(&mut self) {
        for clock in &mut self.0 {
            clock.passed = None;
        }
    }

    /// Reports the states up to a frame. After a jump only the state that
    /// holds there is reported, not the way to it.
    pub(crate) fn observe(
        &mut self,
        frame: EventTimestamp,
        mut report: impl FnMut(ChannelId, CanBusState),
    ) {
        for clock in &mut self.0 {
            let Some(ticks) = clock.ticks(frame) else {
                continue;
            };
            let changes = &clock.changes;
            let end = match clock.passed {
                Some(passed) => {
                    let new = changes[passed..].iter();
                    let new = new.take_while(|change| change.ticks <= ticks);
                    passed + new.inspect(|c| report(c.channel, c.state)).count()
                }
                None => {
                    let end = changes.partition_point(|change| change.ticks <= ticks);
                    let mut states: HashMap<_, _> = changes
                        .iter()
                        .map(|change| (change.channel, CanBusState::ErrorActive))
                        .collect();
                    states.extend(changes[..end].iter().map(|c| (c.channel, c.state)));
                    for (channel, state) in states {
                        report(channel, state);
                    }
                    end
                }
            };
            clock.passed = Some(end);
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
    fn states_are_reported_with_the_frames_of_their_clock() {
        use CanBusState::{BusOff, ErrorActive, ErrorPassive};
        let events = states(&[
            (7, 10, 0, ErrorPassive),
            (7, 20, 0, BusOff),
            (8, 5, 1, BusOff),
            (7, 40, 0, ErrorActive),
        ]);
        let mut replay = ReplayStates::new(&events, &Correlations::new(), false);
        let mut seen = |domain, ticks| {
            let mut seen = Vec::new();
            replay.observe(at(domain, ticks), |channel, state| {
                seen.push((channel.get(), state));
            });
            seen
        };
        assert_eq!(seen(7, 9), [(0, ErrorActive)]);
        assert_eq!(seen(7, 20), [(0, ErrorPassive), (0, BusOff)]);
        assert_eq!(seen(7, 39), []);
        // The clock of the other device has not been seen until here.
        assert_eq!(seen(8, 6), [(1, BusOff)]);
        // Nothing is known about a third clock.
        assert_eq!(seen(9, 100), []);
        replay.restart();
        let mut after = Vec::new();
        replay.observe(at(7, 30), |channel, state| {
            after.push((channel.get(), state))
        });
        assert_eq!(after, [(0, BusOff)], "only what holds after a jump");
        // Without a calibration an MDF4 recording places nothing.
        assert!(ReplayStates::new(&events, &Correlations::new(), true)
            .0
            .is_empty());
    }
}
