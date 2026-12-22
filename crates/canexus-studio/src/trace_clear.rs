//! Clearing one Trace view without touching the shared history.
//!
//! A cleared view hides every frame and bus event captured before the clear.
//! The data stays retained, so other views, exports, recordings and capture
//! are unaffected and the frames can be shown again. Releasing the memory is
//! the separate "Discard measurement" command.

use std::{collections::HashSet, sync::Arc};

use canexus_core::{
    can::{
        bus_event::{BusEventSet, CanBusEvent},
        CanFrame,
    },
    event::{ChannelId, Observed, RawEventId},
};

use crate::capture::Snapshot;

type Rows = Arc<[Observed<CanFrame>]>;
type BusEvents = Arc<[Observed<CanBusEvent>]>;

/// Point up to which one view hides the session it was cleared in.
pub(crate) struct ViewClear {
    epoch: u64,
    /// First sequence that stays visible.
    first_visible: u64,
    /// Events admitted to the history when the view was cleared.
    admitted: u64,
    /// Bus events known at the clear; they have no frame sequence. Bounded by
    /// the bus event ring.
    bus: HashSet<(RawEventId, ChannelId)>,
    /// Last filtered bus events with the set they came from.
    bus_cache: Option<(BusEvents, BusEvents)>,
}

impl ViewClear {
    /// Hides everything `live`, an unmodified source snapshot, holds now.
    pub(crate) fn at(live: &Snapshot) -> Self {
        Self {
            epoch: live.epoch,
            first_visible: live.newest.map_or(0, |newest| newest.saturating_add(1)),
            admitted: live.admitted,
            bus: live
                .bus_events
                .events
                .iter()
                .map(|event| (event.id, event.channel))
                .collect(),
            bus_cache: None,
        }
    }

    /// First sequence that stays visible.
    pub(crate) fn first_visible(&self) -> u64 {
        self.first_visible
    }

    /// Whether the clear belongs to the session (or replay window) of
    /// `snapshot`; sequences of another one are unrelated.
    pub(crate) fn applies_to(&self, snapshot: &Snapshot) -> bool {
        self.epoch == snapshot.epoch
    }

    /// Removes the hidden data from a view's copy of the snapshot.
    pub(crate) fn apply(&mut self, snapshot: &mut Snapshot) {
        let first = self.first_visible;
        let retained = snapshot.retained;
        if snapshot.newest.is_some_and(|newest| newest >= first) {
            // Retention removes the oldest events first, so everything
            // admitted after the clear is hidden last.
            let since = snapshot.admitted.saturating_sub(self.admitted);
            snapshot.retained = retained.min(usize::try_from(since).unwrap_or(usize::MAX));
            snapshot.oldest = snapshot.oldest.map(|oldest| oldest.max(first));
        } else {
            snapshot.retained = 0;
            snapshot.oldest = None;
            snapshot.newest = None;
        }
        snapshot.cleared = retained - snapshot.retained;
        for rows in [&mut snapshot.rows, &mut snapshot.comparison_rows] {
            if rows.iter().any(|event| event.id.sequence < first) {
                *rows = visible(rows, first);
            }
        }
        for gaps in &mut snapshot.gaps {
            if gaps.iter().any(|gap| gap.last_sequence < first) {
                *gaps = gaps
                    .iter()
                    .filter(|gap| gap.last_sequence >= first)
                    .cloned()
                    .collect();
            }
        }
        self.apply_bus(&mut snapshot.bus_events);
    }

    fn apply_bus(&mut self, set: &mut BusEventSet) {
        if self.bus.is_empty() || set.events.is_empty() {
            return;
        }
        let cached = self
            .bus_cache
            .as_ref()
            .filter(|(source, _)| Arc::ptr_eq(source, &set.events));
        let filtered = match cached {
            Some((_, filtered)) => Arc::clone(filtered),
            None => {
                let filtered: BusEvents = set
                    .events
                    .iter()
                    .filter(|event| !self.bus.contains(&(event.id, event.channel)))
                    .copied()
                    .collect();
                self.bus_cache = Some((Arc::clone(&set.events), Arc::clone(&filtered)));
                filtered
            }
        };
        set.events = filtered;
    }
}

fn visible(rows: &Rows, first: u64) -> Rows {
    rows.iter()
        .filter(|event| event.id.sequence >= first)
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_projection::test_event;

    fn snapshot(range: std::ops::Range<u64>, admitted: u64) -> Snapshot {
        let rows: Rows = range.clone().map(test_event).collect();
        Snapshot {
            comparison_rows: Arc::clone(&rows),
            retained: rows.len(),
            oldest: rows.first().map(|event| event.id.sequence),
            newest: rows.last().map(|event| event.id.sequence),
            rows,
            admitted,
            epoch: 3,
            ..Snapshot::default()
        }
    }

    #[test]
    fn a_cleared_view_is_empty_and_then_shows_only_newer_frames() {
        let before = snapshot(0..10, 10);
        let mut clear = ViewClear::at(&before);
        let mut view = before.clone();
        clear.apply(&mut view);
        assert!(view.rows.is_empty() && view.comparison_rows.is_empty());
        assert_eq!((view.retained, view.cleared), (0, 10));
        assert_eq!((view.oldest, view.newest), (None, None));

        let mut view = snapshot(0..14, 14);
        clear.apply(&mut view);
        assert_eq!((view.retained, view.cleared), (4, 10));
        assert_eq!((view.oldest, view.newest), (Some(10), Some(13)));
        assert!(view.rows.iter().all(|event| event.id.sequence >= 10));

        // Once retention has passed the clear, nothing is hidden any more.
        let mut view = snapshot(12..20, 20);
        clear.apply(&mut view);
        assert_eq!((view.retained, view.cleared), (8, 0));
        assert_eq!(view.oldest, Some(12));
        // The source itself is never changed.
        assert_eq!(before.rows.len(), 10);
    }

    #[test]
    fn a_clear_belongs_to_one_session() {
        let live = snapshot(0..3, 3);
        let clear = ViewClear::at(&live);
        assert!(clear.applies_to(&live));
        assert!(!clear.applies_to(&Snapshot {
            epoch: 4,
            ..live.clone()
        }));
    }
}
