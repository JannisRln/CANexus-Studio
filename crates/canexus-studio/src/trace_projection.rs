use std::collections::{hash_map::Entry, HashMap};

use canexus_core::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed},
    time::EventTimestamp,
    trace_spill::SpillGap,
    SourceId,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum TraceMode {
    #[default]
    Chronological,
    Fixed,
}

#[derive(Debug)]
pub(crate) struct TraceRow<'a> {
    pub(crate) event: &'a Observed<CanFrame>,
    pub(crate) first_sequence: u64,
    pub(crate) count: u64,
    pub(crate) cycle_ticks: Option<u64>,
    /// Nanoseconds since the previous frame with the same ID on the same
    /// channel, filled by [`annotate_same_id_deltas`] when a view needs it.
    pub(crate) delta_ns: Option<u64>,
    /// Previous occurrence of the row's message on this page, for change
    /// comparison (REQ-TRACE-069). `None` if unavailable or not projected.
    pub(crate) previous: Option<&'a Observed<CanFrame>>,
    /// Unavailable history (a spill gap) lies between `previous` and
    /// `event`, so their comparison is not continuous.
    pub(crate) gap_since_previous: bool,
    /// Listed with a related frame, not for a match of its own.
    pub(crate) accompanies: bool,
}

impl<'a> TraceRow<'a> {
    pub(crate) fn new(event: &'a Observed<CanFrame>) -> Self {
        Self {
            event,
            first_sequence: event.id.sequence,
            count: 1,
            cycle_ticks: None,
            delta_ns: None,
            previous: None,
            gap_since_previous: false,
            accompanies: false,
        }
    }
}

/// Key of a Fixed row: what makes two frames "the same message".
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct MessageIdentity {
    source: SourceId,
    channel: ChannelId,
    id: CanId,
    direction: EventDirection,
    format: CanFormat,
    remote: bool,
}

impl From<&Observed<CanFrame>> for MessageIdentity {
    fn from(event: &Observed<CanFrame>) -> Self {
        let flags = event.value.flags();
        Self {
            source: event.id.source,
            channel: event.channel,
            id: event.value.id(),
            direction: event.direction,
            format: flags.format,
            remote: flags.remote,
        }
    }
}

pub(crate) fn same_identity(a: &Observed<CanFrame>, b: &Observed<CanFrame>) -> bool {
    MessageIdentity::from(a) == MessageIdentity::from(b)
}

/// Projects matching events in capture order. Counts and cycles use the supplied history.
pub(crate) fn project_rows<'a>(
    events: impl IntoIterator<Item = &'a Observed<CanFrame>>,
    mode: TraceMode,
) -> Vec<TraceRow<'a>> {
    if mode == TraceMode::Chronological {
        return events.into_iter().map(TraceRow::new).collect();
    }

    let mut rows: Vec<TraceRow<'a>> = Vec::new();
    let mut positions: HashMap<MessageIdentity, usize> = HashMap::new();
    for event in events {
        match positions.entry(MessageIdentity::from(event)) {
            Entry::Vacant(entry) => {
                entry.insert(rows.len());
                rows.push(TraceRow::new(event));
            }
            Entry::Occupied(entry) => {
                let row = &mut rows[*entry.get()];
                row.cycle_ticks = cycle_ms(row.event, event);
                row.previous = Some(row.event);
                row.event = event;
                row.count = row.count.saturating_add(1);
            }
        }
    }
    rows
}

/// Annotates chronological rows in capture order, before display filtering
/// or sorting. One entry per distinct full message identity on the bounded
/// page; no decoding or history lookup is performed here.
pub(crate) fn annotate_previous<'a>(rows: &mut [TraceRow<'a>]) {
    let mut last = HashMap::new();
    for row in rows {
        row.previous = last.insert(MessageIdentity::from(row.event), row.event);
    }
}

/// Marks rows whose previous occurrence and current frame enclose an
/// unavailable history range. `gaps` are few (bounded per page).
pub(crate) fn fence_gaps(rows: &mut [TraceRow<'_>], gaps: &[SpillGap]) {
    if gaps.is_empty() {
        return;
    }
    for row in rows {
        if let Some(previous) = row.previous {
            let (after, before) = (previous.id.sequence, row.event.id.sequence);
            row.gap_since_previous = gaps
                .iter()
                .any(|gap| gap.first_sequence < before && gap.last_sequence > after);
        }
    }
}

/// Whole milliseconds between two frames of one message, or `None` across a
/// clock change or a non-increasing timestamp. The virtual source ticks in
/// ms, hardware in its own resolution (Vector: ns).
pub(crate) fn cycle_ms(previous: &Observed<CanFrame>, event: &Observed<CanFrame>) -> Option<u64> {
    let resolution = event.timestamp.resolution;
    event
        .timestamp
        .delta_ticks(previous.timestamp)
        .and_then(|delta| u64::try_from(delta).ok())
        .and_then(|delta| {
            let ns = u128::from(delta) * u128::from(resolution.numerator_ns())
                / u128::from(resolution.denominator());
            u64::try_from(ns / 1_000_000).ok()
        })
}

/// Nanoseconds from `previous` to `timestamp`, unset across a clock change or
/// an out-of-order timestamp.
pub(crate) fn delta_ns(previous: EventTimestamp, timestamp: EventTimestamp) -> Option<u64> {
    timestamp
        .delta_ticks(previous)
        .and_then(|ticks| u64::try_from(ticks).ok())
        .and_then(|ticks| {
            let resolution = timestamp.resolution;
            let ns = u128::from(ticks) * u128::from(resolution.numerator_ns())
                / u128::from(resolution.denominator());
            u64::try_from(ns).ok()
        })
}

/// Reusable map of the previous timestamp per ID and channel, so a view does
/// not allocate one every frame.
pub(crate) type DeltaScratch = HashMap<(SourceId, ChannelId, CanId), EventTimestamp>;

/// Sets `delta_ns` of chronological rows to the time since the previous frame
/// with the same ID on the same channel. `rows` must be in capture order. The
/// first frame of an ID, a different clock, a clock discontinuity or an
/// out-of-order timestamp leave the delta unset. Costs O(rows) and one map
/// bounded by the distinct IDs of the page (reused via `last`), only while a view shows the Delta
/// column.
pub(crate) fn annotate_same_id_deltas(rows: &mut [TraceRow<'_>], last: &mut DeltaScratch) {
    last.clear();
    for row in rows {
        let event = row.event;
        let key = (event.id.source, event.channel, event.value.id());
        row.delta_ns = last
            .insert(key, event.timestamp)
            .and_then(|previous| delta_ns(previous, event.timestamp));
    }
}

/// Classic frame 0x123 on channel 0 at `10 * sequence` ms, for tests.
#[cfg(test)]
pub(crate) fn test_event(sequence: u64) -> Observed<CanFrame> {
    use canexus_core::{
        can::CanFrameFlags,
        event::RawEventId,
        time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
    };
    {
        Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence,
            },
            channel: ChannelId::new(0),
            direction: EventDirection::Rx,
            timestamp: EventTimestamp::new(
                10 * sequence,
                ClockDomainId::new(0),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                1,
                &[u8::try_from(sequence).unwrap()],
            )
            .unwrap(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{can::CanFrameFlags, event::RawEventId, time::ClockDomainId};

    fn event(sequence: u64) -> Observed<CanFrame> {
        test_event(sequence)
    }

    #[test]
    fn fixed_updates_in_place_and_chronological_retains_each_event() {
        let first = event(1);
        let other = Observed {
            channel: ChannelId::new(1),
            ..event(2)
        };
        let events = [first, other, event(3), event(4)];

        let fixed = project_rows(&events, TraceMode::Fixed);
        assert_eq!(fixed.len(), 2);
        assert_eq!(fixed[0].event, &events[3]);
        assert_eq!(fixed[0].first_sequence, first.id.sequence);
        assert!(same_identity(&first, fixed[0].event));
        assert!(!same_identity(&other, fixed[0].event));
        assert_eq!(fixed[0].event.value.data(), &[4]);
        assert_eq!(fixed[0].count, 3);
        assert_eq!(fixed[0].cycle_ticks, Some(10));
        assert_eq!(fixed[1].event, &other);
        assert_eq!(fixed[1].count, 1);
        assert_eq!(fixed[1].cycle_ticks, None);

        let chronological = project_rows(&events, TraceMode::Chronological);
        assert!(chronological.iter().map(|row| row.event).eq(&events));
    }

    #[test]
    fn fixed_separates_message_identities() {
        let first = event(1);
        let remote = CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        };
        let events = [
            first,
            Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    ..first.id
                },
                ..first
            },
            Observed {
                channel: ChannelId::new(1),
                ..first
            },
            Observed {
                direction: EventDirection::Tx,
                ..first
            },
            Observed {
                value: CanFrame::new(
                    CanId::extended(0x123).unwrap(),
                    CanFrameFlags::CLASSIC,
                    0,
                    &[],
                )
                .unwrap(),
                ..first
            },
            Observed {
                value: CanFrame::new(first.value.id(), CanFrameFlags::FD, 0, &[]).unwrap(),
                ..first
            },
            Observed {
                value: CanFrame::new(first.value.id(), remote, 0, &[]).unwrap(),
                ..first
            },
        ];
        assert_eq!(project_rows(&events, TraceMode::Fixed).len(), events.len());
    }

    #[test]
    fn fixed_cycle_is_unknown_after_clock_change() {
        let mut second = event(2);
        second.timestamp.domain = ClockDomainId::new(1);
        let rows = [event(1), second];
        let fixed = project_rows(&rows, TraceMode::Fixed);

        assert_eq!(fixed[0].count, 2);
        assert_eq!(fixed[0].cycle_ticks, None);
    }

    #[test]
    fn spill_gaps_between_occurrences_fence_the_fixed_comparison() {
        let rows = [event(1), event(5), event(9)];
        let gap = |first, last| SpillGap {
            first_sequence: first,
            last_sequence: last,
            events: 1,
            reason: canexus_core::trace_spill::GapReason::QueueFull,
        };
        // Between the previous (5) and the newest (9) occurrence: fenced.
        let mut fixed = project_rows(&rows, TraceMode::Fixed);
        fence_gaps(&mut fixed, &[gap(6, 7)]);
        assert!(fixed[0].gap_since_previous);
        assert_eq!(
            crate::trace_change::row_change(&[], None, &fixed[0]).text(),
            "Unknown: history gap since the previous occurrence"
        );
        // Before the previous occurrence, or at its edges: still continuous.
        for range in [(2, 4), (9, 12), (5, 5)] {
            let mut fixed = project_rows(&rows, TraceMode::Fixed);
            fence_gaps(&mut fixed, &[gap(range.0, range.1)]);
            assert!(!fixed[0].gap_since_previous, "{range:?}");
        }
        // A row seen once has nothing to fence.
        let mut single = project_rows(&rows[..1], TraceMode::Fixed);
        fence_gaps(&mut single, &[gap(0, 100)]);
        assert!(!single[0].gap_since_previous);
    }

    #[test]
    fn chronological_previous_uses_full_identity_and_survives_display_sort() {
        let other_channel = Observed {
            channel: ChannelId::new(1),
            ..event(2)
        };
        let other_direction = Observed {
            direction: EventDirection::Tx,
            ..event(3)
        };
        let other_source = Observed {
            id: RawEventId {
                source: SourceId::new(1),
                ..event(4).id
            },
            ..event(4)
        };
        let events = [
            event(1),
            other_channel,
            other_direction,
            other_source,
            event(5),
            event(7),
        ];
        let mut rows = project_rows(&events, TraceMode::Chronological);
        annotate_previous(&mut rows);
        assert!(rows[..4].iter().all(|row| row.previous.is_none()));
        assert_eq!(rows[4].previous, Some(&events[0]));
        assert_eq!(rows[5].previous, Some(&events[4]));
        assert!(rows.iter().all(|row| row.count == 1));

        fence_gaps(
            &mut rows,
            &[SpillGap {
                first_sequence: 6,
                last_sequence: 6,
                events: 1,
                reason: canexus_core::trace_spill::GapReason::QueueFull,
            }],
        );
        assert!(!rows[4].gap_since_previous);
        assert!(rows[5].gap_since_previous);
        rows.reverse();
        assert_eq!(rows[0].previous, Some(&events[4]));
        assert_eq!(
            crate::trace_change::row_change(&[], None, &rows[0]).text(),
            "Unknown: history gap since the previous occurrence"
        );
        assert!(crate::trace_change::row_change(&[], None, &rows[1]).is_changed());
    }

    #[test]
    fn same_id_deltas_are_per_channel_and_start_unset() {
        let other = Observed {
            channel: ChannelId::new(1),
            ..event(2)
        };
        let events = [event(1), other, event(3), other, event(6)];
        let mut rows = project_rows(&events, TraceMode::Chronological);
        annotate_same_id_deltas(&mut rows, &mut DeltaScratch::new());
        let deltas: Vec<_> = rows.iter().map(|row| row.delta_ns).collect();
        // Virtual ticks are milliseconds; 10 ticks per sequence step.
        assert_eq!(
            deltas,
            [None, None, Some(20_000_000), Some(0), Some(30_000_000)]
        );
    }
}
