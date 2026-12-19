//! Bus error frames and controller state transitions in the Trace
//! (REQ-TRACE-019, REQ-TRACE-050).
//!
//! The events live in `Snapshot::bus_events`, beside (never inside) the frame
//! history. In Chronological mode they are merged into the *visible window*
//! of the frame rows by hardware timestamp. The merge never materialises the
//! merged list: a binary "merge path" search finds where a window starts and a
//! two-pointer iterator walks it, so the per-frame cost is `O(log n)` plus the
//! visible rows and nothing is allocated.
//!
//! When clocks cannot be correlated, live Sequence order uses a measured
//! receipt boundary instead. Other independent events remain ordinary table
//! rows, with an explicit placement marker rather than a second panel.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    ops::Range,
};

use canexus_core::{
    can::bus_event::{CanBusEvent, CanBusState},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::TimestampQuality,
};
use canexus_studio::design_system::components::{self, StatusKind};
use eframe::egui;

use crate::{
    capture::Snapshot,
    trace_controls::{Column, ModeControls},
    trace_format::{direction_name, time_provenance_lines, TimeMode, ViewContext},
    trace_projection::{TraceMode, TraceRow},
};

/// Per-Trace-view state of bus-event display. Independent per view.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BusEventView {
    /// Whether bus events are shown (default: yes).
    pub(crate) show: bool,
    show_errors: bool,
    show_states: bool,
    /// Whether actual events could not be ordered by a common clock on the last page.
    time_merge_blocked: bool,
    /// Bus event selected for the Inspector, if any. Mutually exclusive with
    /// the frame selection of the same view.
    pub(crate) selected: Option<Observed<CanBusEvent>>,
}

#[derive(Clone, Copy)]
pub(crate) struct RowPresentation {
    pub(crate) placement: Placement,
    pub(crate) projected_time: Option<canexus_core::time::EventTimestamp>,
    pub(crate) count: Option<u64>,
}

impl Default for BusEventView {
    fn default() -> Self {
        Self {
            show: true,
            show_errors: true,
            show_states: true,
            time_merge_blocked: false,
            selected: None,
        }
    }
}

impl BusEventView {
    pub(crate) fn alignment_blocked(&self) -> bool {
        self.time_merge_blocked
    }

    /// Whether bus events are merged into the rows for these view settings.
    pub(crate) fn merges(&self, mode: TraceMode, controls: &ModeControls) -> bool {
        self.show
            && mode == TraceMode::Chronological
            && matches!(controls.sort, Column::Sequence | Column::Time)
    }

    /// Filter event types independently of message predicates.
    pub(crate) fn filter<'a>(
        &self,
        events: &'a [Observed<CanBusEvent>],
    ) -> Cow<'a, [Observed<CanBusEvent>]> {
        if !self.show || (!self.show_errors && !self.show_states) {
            return Cow::Borrowed(&[]);
        }
        if self.show_errors && self.show_states {
            return Cow::Borrowed(events);
        }
        Cow::Owned(
            events
                .iter()
                .copied()
                .filter(|event| match event.value {
                    CanBusEvent::ErrorFrame { .. } => self.show_errors,
                    CanBusEvent::StateChange { .. } => self.show_states,
                })
                .collect(),
        )
    }

    /// Keep a time-order diagnostic only when there are actual incompatible events.
    pub(crate) fn visible_events<'a>(
        &mut self,
        rows: &[TraceRow<'_>],
        events: &'a [Observed<CanBusEvent>],
        descending: bool,
    ) -> &'a [Observed<CanBusEvent>] {
        self.time_merge_blocked = !events.is_empty() && !mergeable(rows, events, descending);
        if self.time_merge_blocked {
            &[]
        } else {
            events
        }
    }

    fn filter_for<'a>(
        &self,
        events: &'a [Observed<CanBusEvent>],
        controls: &ModeControls,
    ) -> Cow<'a, [Observed<CanBusEvent>]> {
        let events = self.filter(events);
        if controls.channel.trim().is_empty() && controls.dir.is_none() {
            return events;
        }
        let matches = controls.bus_event_predicate();
        Cow::Owned(
            events
                .iter()
                .copied()
                .filter(|event| matches(event.channel.get(), event.direction))
                .collect(),
        )
    }

    /// Prepare a single table projection without making incompatible clocks
    /// comparable or turning controller reports into ordinary CAN frames.
    pub(crate) fn presentation<'a>(
        &mut self,
        snapshot: &'a Snapshot,
        rows: &[TraceRow<'_>],
        mode: TraceMode,
        controls: &ModeControls,
    ) -> BusRows<'a> {
        let descending = controls.descending;
        let offline = snapshot.replay_page_probe.is_some();
        self.time_merge_blocked = false;
        let all = &snapshot.bus_events.events;
        let time_candidate = if !offline && self.merges(mode, controls) {
            self.filter_for(window(snapshot), controls)
        } else {
            Cow::Borrowed(&[][..])
        };
        let time_ordered =
            self.visible_events(rows, &time_candidate, descending).len() == time_candidate.len();
        if !offline
            && self.merges(mode, controls)
            && time_ordered
            && !(snapshot.rows.is_empty() && snapshot.retained != 0)
        {
            return BusRows::ordinary(time_candidate, Placement::Timestamp);
        }

        let events = self.filter_for(all, controls);
        if offline && self.merges(mode, controls) && controls.sort == Column::Time {
            if events.is_empty() {
                self.time_merge_blocked = false;
            } else if let Some((events, mapped_times)) =
                correlated_page(snapshot, rows, &events, descending)
            {
                self.time_merge_blocked = false;
                return BusRows::correlated(events, mapped_times);
            } else {
                self.time_merge_blocked = true;
            }
        }
        if mode == TraceMode::Fixed {
            return BusRows::fixed(&events);
        }
        if !offline && controls.sort == Column::Sequence {
            if let Some((events, boundaries)) = receipt_page(snapshot, rows, &events, descending) {
                return BusRows {
                    events: Cow::Owned(events),
                    boundaries,
                    mapped_times: Vec::new(),
                    counts: HashMap::new(),
                    placement: Placement::Receipt,
                };
            }
        }
        BusRows::ordinary(events, Placement::Independent)
    }
}

/// The time column is always the original observation. The marker explains
/// whether the row is positioned by clock, delivery boundary or independently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Placement {
    Timestamp,
    Receipt,
    Correlated,
    Independent,
}

impl Placement {
    fn marker(self) -> &'static str {
        match self {
            Self::Timestamp => "",
            Self::Correlated => "~",
            Self::Receipt | Self::Independent => "*",
        }
    }

    fn explanation(self) -> &'static str {
        match self {
            Self::Timestamp => "Ordered by comparable original timestamps.",
            Self::Receipt => "Receipt order: positioned at the observed Trace frame delivery boundary, not a synchronized bus time.",
            Self::Correlated => {
                "Aligned to replay time using the saved MDF4 calibration; uncertainty intervals do not overlap neighboring rows. The original bus timestamp is preserved."
            }
            Self::Independent => "Independent retained event: not aligned with the frame sort or replay time.",
        }
    }
}

/// The bounded event input for the ordinary virtualized table.
pub(crate) struct BusRows<'a> {
    events: Cow<'a, [Observed<CanBusEvent>]>,
    boundaries: Vec<u64>,
    mapped_times: Vec<u64>,
    counts: HashMap<(RawEventId, ChannelId), u64>,
    pub(crate) placement: Placement,
}

impl<'a> BusRows<'a> {
    fn ordinary(events: Cow<'a, [Observed<CanBusEvent>]>, placement: Placement) -> Self {
        Self {
            events,
            boundaries: Vec::new(),
            mapped_times: Vec::new(),
            counts: HashMap::new(),
            placement,
        }
    }

    fn correlated(events: Vec<Observed<CanBusEvent>>, mapped_times: Vec<u64>) -> Self {
        debug_assert_eq!(events.len(), mapped_times.len());
        Self {
            events: Cow::Owned(events),
            boundaries: Vec::new(),
            mapped_times,
            counts: HashMap::new(),
            placement: Placement::Correlated,
        }
    }

    fn fixed(events: &[Observed<CanBusEvent>]) -> Self {
        let mut groups = BTreeMap::new();
        for event in events {
            let key = (
                event.id.source.get(),
                event.channel.get(),
                direction_name(event.direction),
                match event.value {
                    CanBusEvent::ErrorFrame { .. } => event.value.describe(),
                    CanBusEvent::StateChange { state, .. } => state.label().to_owned(),
                },
            );
            let entry = groups.entry(key).or_insert((0_u64, *event));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = *event;
        }
        let mut summary = Vec::with_capacity(groups.len());
        let mut counts = HashMap::with_capacity(groups.len());
        for (count, event) in groups.into_values() {
            counts.insert((event.id, event.channel), count);
            summary.push(event);
        }
        Self {
            events: Cow::Owned(summary),
            boundaries: Vec::new(),
            mapped_times: Vec::new(),
            counts,
            placement: Placement::Independent,
        }
    }

    pub(crate) fn count(&self, event: &Observed<CanBusEvent>) -> Option<u64> {
        self.counts.get(&(event.id, event.channel)).copied()
    }

    pub(crate) fn merged<'b, 's>(
        &'b self,
        rows: &'b [TraceRow<'s>],
        descending: bool,
    ) -> Merged<'b, 's> {
        match self.placement {
            Placement::Timestamp => Merged::new(rows, &self.events, descending),
            Placement::Receipt => Merged::receipt(rows, &self.events, &self.boundaries, descending),
            Placement::Correlated => {
                Merged::correlated(rows, &self.events, &self.mapped_times, descending)
            }
            Placement::Independent => Merged::independent(rows, &self.events, descending),
        }
    }
}

/// Use only measured live delivery boundaries. The frame ordering is still
/// the selected Sequence ordering. Events before the first frame of a
/// non-oldest page belong to an earlier page; no hardware ticks are compared.
fn receipt_page(
    snapshot: &Snapshot,
    rows: &[TraceRow<'_>],
    events: &[Observed<CanBusEvent>],
    descending: bool,
) -> Option<(Vec<Observed<CanBusEvent>>, Vec<u64>)> {
    if !rows.windows(2).all(|pair| {
        if descending {
            pair[0].first_sequence >= pair[1].first_sequence
        } else {
            pair[0].first_sequence <= pair[1].first_sequence
        }
    }) {
        return None;
    }
    let low = rows.iter().map(|row| row.first_sequence).min();
    let high = rows.iter().map(|row| row.first_sequence).max();
    let mut placed = Vec::with_capacity(events.len());
    for event in events {
        let boundary = *snapshot
            .bus_events
            .receipt_boundaries
            .get(&(event.id, event.channel))?;
        let before_page = low.is_some_and(|low| {
            snapshot.oldest.is_some_and(|oldest| oldest < low) && boundary <= low
        });
        let after_page = high.is_some_and(|high| {
            snapshot.newest.is_some_and(|newest| high < newest) && boundary > high.saturating_add(1)
        });
        if !before_page && !after_page {
            placed.push((boundary, *event));
        }
    }
    placed.sort_by_key(|(boundary, event)| {
        (
            *boundary,
            event.id.source.get(),
            event.channel.get(),
            event.id.sequence,
        )
    });
    let (boundaries, events) = placed.into_iter().unzip();
    Some((events, boundaries))
}

/// The events that belong to the frame page of `snapshot`: all of them when
/// the page reaches the oldest (newest) retained frame, otherwise only those
/// inside the page's time span. Sorted by ticks, like `snapshot.bus_events`.
pub(crate) fn window(snapshot: &Snapshot) -> &[Observed<CanBusEvent>] {
    let events = &*snapshot.bus_events.events;
    if snapshot.rows.is_empty() {
        // No frame page: either nothing was captured (every event is shown),
        // or the page is loading or failed while frames are retained, where
        // showing only bus rows would mislead.
        return if snapshot.retained > 0 { &[] } else { events };
    }
    // Never clip incomparable hardware clocks using another domain's ticks.
    let first = snapshot.rows[0].timestamp;
    let comparable = |timestamp: canexus_core::time::EventTimestamp| {
        timestamp.domain == first.domain
            && timestamp.resolution == first.resolution
            && timestamp.quality != TimestampQuality::Discontinuous
    };
    if snapshot.rows.iter().any(|row| !comparable(row.timestamp))
        || events.iter().any(|event| !comparable(event.timestamp))
    {
        return events;
    }
    // A page of a sorted or descending search is not in capture order, so
    // its span comes from the extremes, not from the first and last row.
    let (mut low_seq, mut high_seq) = (u64::MAX, 0);
    let (mut low_ticks, mut high_ticks) = (u64::MAX, 0);
    for row in snapshot.rows.iter() {
        low_seq = low_seq.min(row.id.sequence);
        high_seq = high_seq.max(row.id.sequence);
        low_ticks = low_ticks.min(row.timestamp.ticks);
        high_ticks = high_ticks.max(row.timestamp.ticks);
    }
    let from = if snapshot.oldest.is_some_and(|oldest| oldest < low_seq) {
        events.partition_point(|event| event.timestamp.ticks < low_ticks)
    } else {
        0
    };
    let to = if snapshot.newest.is_some_and(|newest| high_seq < newest) {
        events.partition_point(|event| event.timestamp.ticks <= high_ticks)
    } else {
        events.len()
    };
    &events[from.min(to)..to]
}

#[derive(Clone, Copy)]
struct ReplayInterval {
    lower: i128,
    upper: i128,
    center: u64,
}

fn replay_interval(bounds: (i128, i128)) -> Option<ReplayInterval> {
    let (lower, upper) = bounds;
    let span = upper.checked_sub(lower)?;
    if span < 0 {
        return None;
    }
    let center = lower.checked_add(span / 2)?;
    Some(ReplayInterval {
        lower,
        upper,
        center: u64::try_from(center).ok()?,
    })
}

pub(crate) fn projected_timestamp(
    correlation: canexus_core::time::correlation::CorrelatedTimestamp,
    mut timeline_timestamp: canexus_core::time::EventTimestamp,
) -> Option<canexus_core::time::EventTimestamp> {
    let interval = replay_interval(correlation.bounds_ns())?;
    timeline_timestamp.ticks = interval.center;
    Some(timeline_timestamp)
}

/// Returns bus events aligned to the current MDF4 frame page only when the
/// persisted calibration maps every retained input and uncertainty bounds
/// establish an unambiguous merge order.
fn correlated_page(
    snapshot: &Snapshot,
    rows: &[TraceRow<'_>],
    events: &[Observed<CanBusEvent>],
    descending: bool,
) -> Option<(Vec<Observed<CanBusEvent>>, Vec<u64>)> {
    if rows.is_empty() || events.is_empty() {
        return None;
    }
    let mut frame_intervals = Vec::with_capacity(rows.len());
    let mut reference = None;
    for row in rows {
        let provenance = snapshot
            .original_provenance
            .get(&(row.event.id, row.event.channel))?;
        if reference.is_some_and(|reference| reference != provenance.reference) {
            return None;
        }
        reference = Some(provenance.reference);
        let interval = replay_interval(provenance.reference_bounds_ns)?;
        if row.event.timestamp.ticks != interval.center {
            return None;
        }
        frame_intervals.push(interval);
    }
    if !rows.windows(2).all(|pair| {
        if descending {
            pair[0].event.timestamp.ticks >= pair[1].event.timestamp.ticks
        } else {
            pair[0].event.timestamp.ticks <= pair[1].event.timestamp.ticks
        }
    }) {
        return None;
    }

    let mut mapped = Vec::with_capacity(events.len());
    for event in events {
        let timestamp = *snapshot
            .bus_event_correlations
            .get(&(event.id, event.channel))?;
        if Some(timestamp.reference()) != reference {
            return None;
        }
        mapped.push((*event, replay_interval(timestamp.bounds_ns())?));
    }
    mapped.sort_by_key(|(event, interval)| {
        (
            interval.center,
            event.id.source.get(),
            event.channel.get(),
            event.id.sequence,
        )
    });

    let page_low = frame_intervals
        .iter()
        .map(|interval| interval.lower)
        .min()?;
    let page_high = frame_intervals
        .iter()
        .map(|interval| interval.upper)
        .max()?;
    let page_first = snapshot
        .oldest
        .is_some_and(|oldest| rows.iter().map(|row| row.first_sequence).min() <= Some(oldest));
    let page_last = snapshot
        .newest
        .is_some_and(|newest| rows.iter().map(|row| row.first_sequence).max() >= Some(newest));
    mapped.retain(|(_, interval)| {
        (page_first || interval.upper >= page_low) && (page_last || interval.lower <= page_high)
    });

    let mut ordered = Vec::with_capacity(frame_intervals.len() + mapped.len());
    ordered.extend(frame_intervals.iter().map(|interval| {
        (
            i128::from(interval.center),
            interval.lower,
            interval.upper,
            0_u8,
        )
    }));
    ordered.extend(mapped.iter().map(|(_, interval)| {
        (
            i128::from(interval.center),
            interval.lower,
            interval.upper,
            1_u8,
        )
    }));
    ordered.sort_by_key(|(center, _, _, kind)| (*center, *kind));
    for pair in ordered.windows(2) {
        let [first, second] = pair else {
            unreachable!();
        };
        let coincident_points = first.1 == first.2 && second.1 == second.2 && first.1 == second.1;
        if !coincident_points && first.2 >= second.1 {
            return None;
        }
    }

    Some(
        mapped
            .into_iter()
            .map(|(event, interval)| (event, interval.center))
            .unzip(),
    )
}

/// Whether the merge is well defined for these rows: one clock domain for
/// rows and events and ticks monotonic in display order (non-decreasing, or
/// non-increasing when `descending`). A discontinuous clock or mixed domains
/// would make windows disagree, so the caller then shows frames only.
pub(crate) fn mergeable(
    rows: &[TraceRow<'_>],
    events: &[Observed<CanBusEvent>],
    descending: bool,
) -> bool {
    let first = rows
        .first()
        .map(|row| row.event.timestamp)
        .or_else(|| events.first().map(|event| event.timestamp));
    let Some(first) = first else {
        return true;
    };
    let comparable = |timestamp: canexus_core::time::EventTimestamp| {
        timestamp.domain == first.domain
            && timestamp.resolution == first.resolution
            && timestamp.quality != TimestampQuality::Discontinuous
    };
    rows.iter().all(|row| comparable(row.event.timestamp))
        && events.iter().all(|event| comparable(event.timestamp))
        && rows.windows(2).all(|pair| {
            let (a, b) = (pair[0].event.timestamp.ticks, pair[1].event.timestamp.ticks);
            if descending {
                a >= b
            } else {
                a <= b
            }
        })
}

/// One displayed row: a (projected) frame or a bus event.
#[derive(Debug)]
pub(crate) enum Item<'a, 's> {
    Frame(&'a TraceRow<'s>),
    Bus(&'a Observed<CanBusEvent>),
}

/// Ordering contract for the binary merge path.
#[derive(Clone, Copy)]
enum MergeOrder<'a> {
    Timestamp,
    Receipt(&'a [u64]),
    Correlated(&'a [u64]),
    Independent,
}

/// A virtual merge of frame rows and bus events. Comparable clocks use
/// ticks; live receipt order uses exclusive frame sequence boundaries.
/// Independent rows follow frames without asserting a chronological order.
pub(crate) struct Merged<'a, 's> {
    rows: &'a [TraceRow<'s>],
    events: &'a [Observed<CanBusEvent>],
    descending: bool,
    order: MergeOrder<'a>,
}

impl<'a, 's> Merged<'a, 's> {
    pub(crate) fn new(
        rows: &'a [TraceRow<'s>],
        events: &'a [Observed<CanBusEvent>],
        descending: bool,
    ) -> Self {
        Self {
            rows,
            events,
            descending,
            order: MergeOrder::Timestamp,
        }
    }

    fn receipt(
        rows: &'a [TraceRow<'s>],
        events: &'a [Observed<CanBusEvent>],
        boundaries: &'a [u64],
        descending: bool,
    ) -> Self {
        debug_assert_eq!(events.len(), boundaries.len());
        Self {
            rows,
            events,
            descending,
            order: MergeOrder::Receipt(boundaries),
        }
    }

    fn correlated(
        rows: &'a [TraceRow<'s>],
        events: &'a [Observed<CanBusEvent>],
        mapped_times: &'a [u64],
        descending: bool,
    ) -> Self {
        debug_assert_eq!(events.len(), mapped_times.len());
        Self {
            rows,
            events,
            descending,
            order: MergeOrder::Correlated(mapped_times),
        }
    }

    fn independent(
        rows: &'a [TraceRow<'s>],
        events: &'a [Observed<CanBusEvent>],
        descending: bool,
    ) -> Self {
        Self {
            rows,
            events,
            descending,
            order: MergeOrder::Independent,
        }
    }

    /// Number of displayed rows (frames plus events).
    pub(crate) fn len(&self) -> usize {
        self.rows.len() + self.events.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn frame_ticks(&self, index: usize) -> u64 {
        match self.order {
            MergeOrder::Receipt(_) => self.rows[index].first_sequence,
            _ => self.rows[index].event.timestamp.ticks,
        }
    }

    /// Ordering key of the `index`-th event in display order.
    fn event_ticks(&self, index: usize) -> u64 {
        match self.order {
            MergeOrder::Receipt(boundaries) => boundaries[self.event_index(index)],
            MergeOrder::Correlated(mapped_times) => mapped_times[self.event_index(index)],
            _ => self.event(index).timestamp.ticks,
        }
    }

    fn event_index(&self, index: usize) -> usize {
        if self.descending {
            self.events.len() - 1 - index
        } else {
            index
        }
    }

    fn event(&self, index: usize) -> &'a Observed<CanBusEvent> {
        &self.events[self.event_index(index)]
    }

    /// Whether the frame is displayed before the event.
    fn frame_first(&self, frame: u64, event: u64) -> bool {
        match self.order {
            MergeOrder::Independent => true,
            MergeOrder::Receipt(_) if self.descending => frame >= event,
            MergeOrder::Receipt(_) => frame < event,
            MergeOrder::Correlated(_) if self.descending => frame > event,
            MergeOrder::Correlated(_) => frame <= event,
            MergeOrder::Timestamp if self.descending => frame > event,
            MergeOrder::Timestamp => frame <= event,
        }
    }

    /// Number of frames among the first `diagonal` displayed rows.
    fn frames_before(&self, diagonal: usize) -> usize {
        let mut low = diagonal.saturating_sub(self.events.len());
        let mut high = diagonal.min(self.rows.len());
        while low < high {
            let mid = low + (high - low) / 2;
            if self.frame_first(self.frame_ticks(mid), self.event_ticks(diagonal - mid - 1)) {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    }

    /// Index in the merged list of the frame row `frame` (an index into the
    /// frame rows). `frame` must be below the number of frame rows.
    pub(crate) fn position_of_frame(&self, frame: usize) -> usize {
        let mut low = frame;
        let mut high = frame + self.events.len();
        while low < high {
            let mid = low + (high - low) / 2;
            if self.frames_before(mid + 1) > frame {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        low
    }

    /// The displayed rows of `range` (clamped to the list), without
    /// allocating.
    pub(crate) fn window(&self, range: Range<usize>) -> Window<'_, 'a, 's> {
        let end = range.end.min(self.len());
        let start = range.start.min(end);
        let frames = self.frames_before(start);
        Window {
            merged: self,
            frame: frames,
            event: start - frames,
            remaining: end - start,
        }
    }
}

impl Window<'_, '_, '_> {
    /// Number of frame rows consumed so far in the whole list, so the frame
    /// item just returned by `next` has index `frame_position() - 1`.
    pub(crate) fn frame_position(&self) -> usize {
        self.frame
    }
}

/// Iterator over a window of a [`Merged`] list.
pub(crate) struct Window<'m, 'a, 's> {
    merged: &'m Merged<'a, 's>,
    frame: usize,
    event: usize,
    remaining: usize,
}

impl<'m, 'a, 's> Iterator for Window<'m, 'a, 's> {
    type Item = Item<'a, 's>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let merged = self.merged;
        let take_frame = self.frame < merged.rows.len()
            && (self.event >= merged.events.len()
                || merged.frame_first(
                    merged.frame_ticks(self.frame),
                    merged.event_ticks(self.event),
                ));
        if take_frame {
            self.frame += 1;
            Some(Item::Frame(&merged.rows[self.frame - 1]))
        } else {
            self.event += 1;
            Some(Item::Bus(merged.event(self.event - 1)))
        }
    }
}

/// Toolbar control: the per-view show/hide toggle and the loss counter.
pub(crate) fn toolbar(
    ui: &mut egui::Ui,
    view: &mut BusEventView,
    mode: TraceMode,
    comparison: bool,
) {
    let response =
        components::icon_toggle_button(ui, view.show, ToolbarIcon::Bolt, "Bus events", true);
    let response = response.on_hover_text(if mode == TraceMode::Fixed {
        "Show retained bus-event totals in the Fixed table."
    } else {
        "Show CAN error frames and controller state changes in the Trace table. A marked time indicates receipt order or an independent event."
    });
    if comparison {
        response.clone().accessible_name("Comparison Bus events");
    }
    if response.clicked() {
        view.show = !view.show;
    }
    response.context_menu(|ui| {
        ui.checkbox(&mut view.show_errors, "Error frames");
        ui.checkbox(&mut view.show_states, "Controller state changes");
    });
}

/// Displays acquisition loss independently of the toolbar's button geometry.
pub(crate) fn loss_status(ui: &mut egui::Ui, lost: u64) {
    if lost > 0 {
        components::status(ui, StatusKind::Warning, &format!("Bus events lost: {lost}"))
            .on_hover_text(
            "Bus events dropped before reaching Trace history because a bounded queue was full \
             (for example during an error storm). Frames are not affected.",
        );
    }
}

fn channel_text(event: &Observed<CanBusEvent>) -> String {
    let channel = u64::from(event.channel.get()) + 1;
    match event.direction {
        EventDirection::Rx => format!("CAN {channel}"),
        EventDirection::Tx => format!("CAN {channel} Tx"),
    }
}

fn color(ui: &egui::Ui, event: &CanBusEvent) -> egui::Color32 {
    match event {
        event if event.is_error() => StatusKind::Error.foreground(ui.visuals()),
        CanBusEvent::StateChange {
            state: CanBusState::ErrorActive,
            ..
        } => StatusKind::Success.foreground(ui.visuals()),
        _ => StatusKind::Warning.foreground(ui.visuals()),
    }
}

/// Draws one bus-event row aligned with the visible columns; returns whether
/// it was clicked. Rows are italic and coloured so they cannot be mistaken
/// for frames; unrelated columns show a dash.
pub(crate) fn draw_row(
    ui: &mut egui::Ui,
    event: &Observed<CanBusEvent>,
    columns: &[(Column, &str, f32)],
    selected: bool,
    view: &ViewContext<'_>,
    presentation: RowPresentation,
) -> bool {
    let RowPresentation {
        placement,
        projected_time,
        count,
    } = presentation;
    let tint = color(ui, &event.value);
    let height = crate::trace_signals::line_height(ui);
    let text = |value: String| egui::RichText::new(value).italics().color(tint);
    let description = match count {
        Some(count) => format!("{} × {count} (retained)", event.value.describe()),
        None => event.value.describe(),
    };
    let mut clicked = false;
    let mut described = false;
    for &(column, _, width) in columns {
        let response = match column {
            Column::Sequence => ui.add_sized(
                [width, height],
                egui::Button::selectable(selected, text(format!("Bus{}", placement.marker())))
                    .truncate()
                    .corner_radius(0)
                    .frame_when_inactive(false),
            ),
            Column::Time => ui.add_sized(
                [width, height],
                egui::Label::new(
                    text(match view.time_mode {
                        // Delta is defined between frame rows only.
                        TimeMode::Delta => "—".to_owned(),
                        _ => {
                            let timestamp = if placement == Placement::Correlated {
                                projected_time.as_ref().unwrap_or(&event.timestamp)
                            } else {
                                &event.timestamp
                            };
                            format!("{}{}", view.time_cell(timestamp), placement.marker())
                        }
                    })
                    .monospace(),
                )
                .truncate()
                .sense(egui::Sense::CLICK),
            ),
            Column::Channel => ui.add_sized(
                [width, height],
                egui::Label::new(text(channel_text(event)))
                    .truncate()
                    .sense(egui::Sense::CLICK),
            ),
            Column::Dir => ui.add_sized(
                [width, height],
                egui::Label::new(text(direction_name(event.direction).to_owned()))
                    .truncate()
                    .sense(egui::Sense::CLICK),
            ),
            Column::Count if count.is_some() => ui.add_sized(
                [width, height],
                egui::Label::new(text(count.unwrap_or_default().to_string()))
                    .truncate()
                    .sense(egui::Sense::CLICK),
            ),
            Column::Data | Column::Interpretation | Column::Name if !described => {
                described = true;
                ui.add_sized(
                    [width, height],
                    egui::Label::new(text(description.clone()))
                        .truncate()
                        .sense(egui::Sense::CLICK),
                )
            }
            _ => ui.add_sized(
                [width, height],
                egui::Label::new(text("—".into()))
                    .truncate()
                    .sense(egui::Sense::CLICK),
            ),
        };
        super::paint_trace_cell_divider(ui, response.rect);
        let response = response.on_hover_text(placement.explanation());
        clicked |= response.clicked();
    }
    if !described {
        // The Data column is hidden: keep the description visible.
        clicked |= ui
            .add(
                egui::Label::new(text(description))
                    .extend()
                    .sense(egui::Sense::CLICK),
            )
            .clicked();
    }
    clicked
}

/// Inspector content of a selected bus event. Returns whether the user asked
/// to clear the selection.
pub(crate) fn inspector(
    ui: &mut egui::Ui,
    event: &Observed<CanBusEvent>,
    correlation: Option<canexus_core::time::correlation::CorrelatedTimestamp>,
    view: &ViewContext<'_>,
) -> bool {
    ui.heading(event.value.describe());
    ui.label(format!("Bus event {}", event.id.sequence));
    ui.label(time_provenance_lines(&event.timestamp, view).join("\n"));
    if let Some(correlation) = correlation {
        let (lower, upper) = correlation.bounds_ns();
        let reference = correlation.reference();
        ui.strong("Saved MDF4 clock correlation");
        ui.monospace(format!(
            "Source epoch {} / {} · reference epoch {} / {}",
            correlation.source().domain.get(),
            correlation.source().generation,
            reference.domain.get(),
            reference.generation
        ));
        ui.monospace(format!(
            "Projected interval: {lower} to {upper} ns · calibration uncertainty included"
        ));
        ui.label("Reference time is relative to the persisted calibration, not a UTC claim.");
    }
    ui.label(format!("{} · {:?}", channel_text(event), event.direction));
    match event.value {
        CanBusEvent::ErrorFrame { kind } => {
            ui.label(format!("Error class: {}", kind.label()));
            ui.label(match event.direction {
                EventDirection::Tx => "Reported while this channel was transmitting.",
                EventDirection::Rx => "Observed on the bus.",
            });
            ui.label(
                "The adapter reports the class only; the frame content and bit position of an \
                 error frame are not available.",
            );
        }
        CanBusEvent::StateChange { state, tec, rec } => {
            ui.label(format!("Controller state entered: {}", state.label()));
            ui.label(format!("Transmit error counter (TEC): {tec}"));
            ui.label(format!("Receive error counter (REC): {rec}"));
        }
    }
    ui.label("The event retains its original source timestamp and channel. Recording and replay availability depend on the source.");
    ui.add(icon_button(ToolbarIcon::Close, "Clear selection"))
        .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_projection::project_rows;
    use canexus_core::{
        can::{bus_event::CanErrorKind, CanFrame, CanFrameFlags, CanId},
        event::{ChannelId, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn stamp(ticks: u64) -> EventTimestamp {
        EventTimestamp::new(
            ticks,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        )
    }

    fn frame(ticks: u64, sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: stamp(ticks),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x100).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
            .unwrap(),
        }
    }

    fn bus(ticks: u64, sequence: u64) -> Observed<CanBusEvent> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: stamp(ticks),
            direction: EventDirection::Rx,
            value: CanBusEvent::ErrorFrame {
                kind: CanErrorKind::Stuff,
            },
        }
    }

    #[test]
    fn position_of_frame_inverts_the_merge() {
        let frames: Vec<_> = [1, 3, 3, 8, 9]
            .iter()
            .zip(0..)
            .map(|(&t, n)| frame(t, n))
            .collect();
        let events = [bus(2, 10), bus(3, 11), bus(10, 12)];
        for descending in [false, true] {
            let mut ordered: Vec<_> = frames.iter().collect();
            if descending {
                ordered.reverse();
            }
            let rows = project_rows(ordered, crate::trace_projection::TraceMode::Chronological);
            let merged = Merged::new(&rows, &events, descending);
            let mut seen = 0;
            for index in 0..merged.len() {
                if let Some(Item::Frame(row)) = merged.window(index..index + 1).next() {
                    assert_eq!(merged.position_of_frame(seen), index);
                    assert_eq!(row.first_sequence, rows[seen].first_sequence);
                    seen += 1;
                }
            }
            assert_eq!(seen, rows.len());
        }
    }

    /// Frames render as `F<ticks>`, events as `E<ticks>`.
    fn render(merged: &Merged<'_, '_>, range: Range<usize>) -> Vec<String> {
        merged
            .window(range)
            .map(|item| match item {
                Item::Frame(row) => format!("F{}", row.event.timestamp.ticks),
                Item::Bus(event) => format!("E{}", event.timestamp.ticks),
            })
            .collect()
    }

    fn fixture(
        frames: &[u64],
        events: &[u64],
    ) -> (Vec<Observed<CanFrame>>, Vec<Observed<CanBusEvent>>) {
        (
            frames
                .iter()
                .enumerate()
                .map(|(i, t)| frame(*t, i as u64))
                .collect(),
            events
                .iter()
                .enumerate()
                .map(|(i, t)| bus(*t, i as u64))
                .collect(),
        )
    }

    #[test]
    fn frame_position_gives_each_frame_item_its_row_index() {
        let (frames, events) = fixture(&[10, 20, 40], &[5, 20, 50]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let merged = Merged::new(&rows, &events, false);
        // Window starting mid-list: E20 F? ordering is E5 F10 F20 E20 F40 E50.
        let mut window = merged.window(2..6);
        let mut indices = Vec::new();
        while let Some(item) = window.next() {
            if let Item::Frame(row) = item {
                let index = window.frame_position() - 1;
                assert_eq!(rows[index].event.id, row.event.id);
                indices.push(index);
            }
        }
        assert_eq!(indices, [1, 2]);
    }

    #[test]
    fn merges_by_timestamp_with_ties_frame_first() {
        let (frames, events) = fixture(&[10, 20, 20, 40], &[5, 20, 20, 50]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let merged = Merged::new(&rows, &events, false);
        assert_eq!(merged.len(), 8);
        assert_eq!(
            render(&merged, 0..8),
            ["E5", "F10", "F20", "F20", "E20", "E20", "F40", "E50"]
        );
    }

    #[test]
    fn every_window_equals_the_slice_of_the_full_merge() {
        let (frames, events) = fixture(&[1, 3, 3, 3, 9, 12, 12, 30], &[0, 3, 3, 12, 12, 12, 40]);
        for descending in [false, true] {
            let mut sorted_frames: Vec<_> = frames.clone();
            if descending {
                sorted_frames.reverse();
            }
            let rows = project_rows(sorted_frames.iter(), TraceMode::Chronological);
            let merged = Merged::new(&rows, &events, descending);
            let all = render(&merged, 0..merged.len());
            assert_eq!(all.len(), 15);
            for start in 0..=15 {
                for end in start..=18 {
                    let expected: Vec<_> = all[start.min(15)..end.min(15)].to_vec();
                    assert_eq!(
                        render(&merged, start..end),
                        expected,
                        "window {start}..{end} descending={descending}"
                    );
                }
            }
        }
    }

    #[test]
    fn descending_is_the_exact_reverse_of_ascending_including_ties() {
        let (frames, events) = fixture(&[10, 20, 20, 40], &[5, 20, 50]);
        let ascending_rows = project_rows(frames.iter(), TraceMode::Chronological);
        let ascending = Merged::new(&ascending_rows, &events, false);
        let mut expected = render(&ascending, 0..ascending.len());
        expected.reverse();
        let reversed: Vec<_> = frames.iter().rev().copied().collect();
        let rows = project_rows(reversed.iter(), TraceMode::Chronological);
        let descending = Merged::new(&rows, &events, true);
        assert_eq!(render(&descending, 0..descending.len()), expected);
    }

    #[test]
    fn empty_frame_window_shows_only_events_and_empty_events_show_only_frames() {
        let (frames, events) = fixture(&[], &[7, 9]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let merged = Merged::new(&rows, &events, false);
        assert_eq!(render(&merged, 0..10), ["E7", "E9"]);
        assert_eq!(render(&merged, 1..2), ["E9"]);
        let (frames, none) = fixture(&[1, 2], &[]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let merged = Merged::new(&rows, &none, false);
        assert_eq!(render(&merged, 0..5), ["F1", "F2"]);
        let (nothing, no_events) = fixture(&[], &[]);
        let rows = project_rows(nothing.iter(), TraceMode::Chronological);
        let merged = Merged::new(&rows, &no_events, false);
        assert!(merged.is_empty());
        assert!(render(&merged, 0..4).is_empty());
    }

    #[test]
    fn toggle_hides_events_and_other_views_are_unaffected() {
        let mut view = BusEventView::default();
        let controls = ModeControls::default();
        assert!(view.merges(TraceMode::Chronological, &controls));
        view.show = false;
        assert!(!view.merges(TraceMode::Chronological, &controls));
        // An independent view keeps its own state.
        let other = BusEventView::default();
        assert!(other.merges(TraceMode::Chronological, &controls));
        // Fixed mode never merges, even when shown.
        assert!(!other.merges(TraceMode::Fixed, &controls));
        // Hidden: the merge input is empty, so the rows are exactly the frames.
        let (frames, events) = fixture(&[1, 2], &[1]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let shown = Merged::new(&rows, &events, false);
        let hidden = Merged::new(&rows, &[], false);
        assert_eq!((shown.len(), hidden.len()), (3, 2));
    }

    #[test]
    fn timestamp_merge_requires_a_supported_sort_but_allows_frame_filters() {
        let view = BusEventView::default();
        let mut controls = ModeControls::default();
        assert!(view.merges(TraceMode::Chronological, &controls));
        controls.sort = Column::Time;
        assert!(view.merges(TraceMode::Chronological, &controls));
        controls.sort = Column::Id;
        assert!(!view.merges(TraceMode::Chronological, &controls));
        controls.sort = Column::Sequence;
        controls.id = "123".into();
        assert!(view.merges(TraceMode::Chronological, &controls));
    }

    fn snapshot_with(
        frames: &[Observed<CanFrame>],
        events: &[Observed<CanBusEvent>],
        oldest: u64,
        newest: u64,
    ) -> Snapshot {
        Snapshot {
            rows: frames.to_vec().into(),
            oldest: Some(oldest),
            newest: Some(newest),
            bus_events: canexus_core::can::bus_event::BusEventSet {
                events: events.to_vec().into(),
                ..Default::default()
            },
            ..Snapshot::default()
        }
    }

    fn correlated_timestamp(
        timestamp: EventTimestamp,
        reference: canexus_core::time::correlation::ClockEpoch,
        uncertainty_ns: u64,
    ) -> canexus_core::time::correlation::CorrelatedTimestamp {
        use canexus_core::time::correlation::{ClockCalibration, ClockCorrelation, ClockEpoch};

        ClockCorrelation::new(ClockCalibration {
            source: ClockEpoch {
                domain: timestamp.domain,
                generation: 1,
            },
            source_resolution: timestamp.resolution,
            reference,
            anchor_tick: 0,
            anchor_ns: 0,
            rate: timestamp.resolution,
            valid_ticks: 0..=100,
            uncertainty_ns,
        })
        .unwrap()
        .map(
            ClockEpoch {
                domain: timestamp.domain,
                generation: 1,
            },
            timestamp,
        )
        .unwrap()
    }

    #[test]
    fn offline_events_merge_only_with_matching_saved_reference_and_disjoint_bounds() {
        use canexus_core::{
            recording::mdf4::provenance::OriginalProvenance, time::correlation::ClockEpoch,
        };
        use std::sync::Arc;

        let (frames, events) = fixture(&[10, 20], &[15]);
        let reference = ClockEpoch {
            domain: ClockDomainId::new(9),
            generation: 1,
        };
        let mut snapshot = snapshot_with(&frames, &events, 0, 1);
        snapshot.original_provenance = Arc::new(
            frames
                .iter()
                .map(|frame| {
                    (
                        (frame.id, frame.channel),
                        OriginalProvenance {
                            id: RawEventId {
                                source: frame.id.source,
                                sequence: frame.id.sequence,
                            },
                            channel: frame.channel,
                            timestamp: frame.timestamp,
                            reference,
                            reference_bounds_ns: (
                                i128::from(frame.timestamp.ticks),
                                i128::from(frame.timestamp.ticks),
                            ),
                        },
                    )
                })
                .collect(),
        );
        snapshot.bus_event_correlations = Arc::new(
            [(
                (events[0].id, events[0].channel),
                correlated_timestamp(events[0].timestamp, reference, 0),
            )]
            .into_iter()
            .collect(),
        );
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let (aligned, times) = correlated_page(&snapshot, &rows, &events, false).unwrap();
        assert_eq!(aligned, events);
        assert_eq!(times, [15]);
        let aligned_rows = BusRows::correlated(aligned, times);
        let merged = aligned_rows.merged(&rows, false);
        assert!(matches!(
            merged.window(1..2).next(),
            Some(Item::Bus(event)) if event.id == events[0].id
        ));

        snapshot.bus_event_correlations = Arc::new(
            [(
                (events[0].id, events[0].channel),
                correlated_timestamp(events[0].timestamp, reference, 5),
            )]
            .into_iter()
            .collect(),
        );
        assert!(correlated_page(&snapshot, &rows, &events, false).is_none());

        snapshot.bus_event_correlations = Arc::new(
            [(
                (events[0].id, events[0].channel),
                correlated_timestamp(
                    events[0].timestamp,
                    ClockEpoch {
                        domain: ClockDomainId::new(10),
                        generation: 1,
                    },
                    0,
                ),
            )]
            .into_iter()
            .collect(),
        );
        assert!(correlated_page(&snapshot, &rows, &events, false).is_none());
    }

    #[test]
    fn independent_type_filter_keeps_errors_or_states_without_frame_predicates() {
        let (_, events) = fixture(&[], &[1, 2]);
        let mut view = BusEventView::default();
        assert_eq!(view.filter(&events).len(), 2);
        view.show_errors = false;
        assert!(view.filter(&events).is_empty());
        view.show_errors = true;
        view.show_states = false;
        assert_eq!(view.filter(&events).len(), 2);
        view.show = false;
        assert!(view.filter(&events).is_empty());
    }

    #[test]
    fn the_window_follows_the_frame_page_bounds() {
        let (frames, events) = fixture(&[10, 20, 30, 40], &[1, 15, 25, 35, 99]);
        // The page covers sequences 1..=2 of 0..=3: only events inside its span.
        let inner = snapshot_with(&frames[1..3], &events, 0, 3);
        let ticks: Vec<_> = window(&inner).iter().map(|e| e.timestamp.ticks).collect();
        assert_eq!(ticks, [25]);
        // A page reaching both ends shows everything, including events before
        // the first and after the last frame.
        let all = snapshot_with(&frames, &events, 0, 3);
        assert_eq!(window(&all).len(), 5);
        // No frames at all: every event is shown.
        let none = snapshot_with(&[], &events, 0, 0);
        assert_eq!(window(&none).len(), 5);
    }

    #[test]
    fn a_descending_or_sorted_page_uses_its_extremes_for_the_window() {
        let (frames, events) = fixture(&[10, 20, 30, 40], &[1, 15, 25, 35, 99]);
        // The same inner page as above, in descending (search) order.
        let reversed: Vec<_> = frames[1..3].iter().rev().copied().collect();
        let inner = snapshot_with(&reversed, &events, 0, 3);
        let ticks: Vec<_> = window(&inner).iter().map(|e| e.timestamp.ticks).collect();
        assert_eq!(ticks, [25]);
        // A shuffled page that spans both ends still shows everything.
        let shuffled = [frames[3], frames[0], frames[2], frames[1]];
        assert_eq!(window(&snapshot_with(&shuffled, &events, 0, 3)).len(), 5);
    }

    #[test]
    fn non_monotonic_or_mixed_domain_pages_are_not_merged() {
        let (frames, events) = fixture(&[10, 20, 30], &[15]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        assert!(mergeable(&rows, &events, false));
        assert!(!mergeable(&rows, &events, true));
        // A discontinuous tick step.
        let (jumpy, _) = fixture(&[10, 500, 20], &[]);
        let rows = project_rows(jumpy.iter(), TraceMode::Chronological);
        assert!(!mergeable(&rows, &events, false));
        // An event from another clock domain.
        let (frames, mut other) = fixture(&[10, 20], &[15]);
        other[0].timestamp.domain = ClockDomainId::new(2);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        assert!(!mergeable(&rows, &other, false));
        // No rows: nothing to disagree about.
        assert!(mergeable(&[], &events, false));
    }

    #[test]
    fn time_merge_diagnostic_requires_actual_hidden_events_and_clears_on_recovery() {
        let (frames, events) = fixture(&[10, 500, 20], &[15]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let mut view = BusEventView::default();
        assert!(view.visible_events(&rows, &[], false).is_empty());
        assert!(!view.time_merge_blocked);
        assert!(view.visible_events(&rows, &events, false).is_empty());
        assert!(view.time_merge_blocked);
        assert!(!BusEventView::default().time_merge_blocked);
        let (frames, _) = fixture(&[10, 20, 30], &[]);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        assert_eq!(view.visible_events(&rows, &events, false).len(), 1);
        assert!(!view.time_merge_blocked);
    }

    #[test]
    fn mixed_clocks_use_measured_receipt_boundaries_in_both_directions() {
        let (frames, mut events) = fixture(&[10, 20, 30, 40], &[900, 1, 200]);
        events[0].timestamp.domain = ClockDomainId::new(2);
        events[1].timestamp.domain = ClockDomainId::new(3);
        let mut snapshot = snapshot_with(&frames, &events, 0, 3);
        snapshot.bus_events.receipt_boundaries = std::sync::Arc::new(
            events
                .iter()
                .zip([1, 3, 4])
                .map(|(event, boundary)| ((event.id, event.channel), boundary))
                .collect(),
        );
        let mut view = BusEventView::default();
        for descending in [false, true] {
            let mut ordered: Vec<_> = frames.iter().collect();
            if descending {
                ordered.reverse();
            }
            let rows = project_rows(ordered, TraceMode::Chronological);
            let controls = ModeControls {
                descending,
                ..ModeControls::default()
            };
            let prepared = view.presentation(&snapshot, &rows, TraceMode::Chronological, &controls);
            assert_eq!(prepared.placement, Placement::Receipt);
            let merged = prepared.merged(&rows, descending);
            let mut expected = vec!["F10", "E900", "F20", "F30", "E1", "F40", "E200"];
            if descending {
                expected.reverse();
            }
            assert_eq!(render(&merged, 0..merged.len()), expected);
            for (index, row) in rows.iter().enumerate() {
                let position = merged.position_of_frame(index);
                assert!(matches!(
                    merged.window(position..position + 1).next(),
                    Some(Item::Frame(found)) if found.event.id == row.event.id
                ));
            }
        }
    }

    #[test]
    fn independent_rows_remain_in_the_table_without_invented_clock_order() {
        let (frames, mut events) = fixture(&[10, 20], &[5, 6]);
        events[0].timestamp.domain = ClockDomainId::new(2);
        let snapshot = snapshot_with(&frames, &events, 0, 1);
        let rows = project_rows(frames.iter(), TraceMode::Chronological);
        let prepared = BusEventView::default().presentation(
            &snapshot,
            &rows,
            TraceMode::Chronological,
            &ModeControls::default(),
        );
        assert_eq!(prepared.placement, Placement::Independent);
        let merged = prepared.merged(&rows, false);
        assert_eq!(render(&merged, 0..4), ["F10", "F20", "E5", "E6"]);
    }

    #[test]
    fn channel_filter_and_fixed_counts_apply_to_retained_bus_rows() {
        let (_, mut events) = fixture(&[], &[1, 2, 3]);
        events[1].channel = ChannelId::new(2);
        events[2].channel = ChannelId::new(2);
        let snapshot = snapshot_with(&[], &events, 0, 0);
        let controls = ModeControls {
            channel: "3".into(),
            ..ModeControls::default()
        };
        let mut view = BusEventView::default();
        let prepared = view.presentation(&snapshot, &[], TraceMode::Fixed, &controls);
        assert_eq!(prepared.events.len(), 1);
        assert_eq!(prepared.events[0].channel, ChannelId::new(2));
        assert_eq!(prepared.count(&prepared.events[0]), Some(2));
    }

    #[test]
    fn a_loading_or_failed_page_with_retained_frames_shows_no_bus_rows() {
        let (_, events) = fixture(&[], &[5, 6]);
        let mut snapshot = snapshot_with(&[], &events, 0, 0);
        assert_eq!(window(&snapshot).len(), 2);
        snapshot.retained = 100;
        assert!(window(&snapshot).is_empty());
    }
}
