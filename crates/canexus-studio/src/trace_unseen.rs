//! Per-view unseen-event accounting for a Trace that is not following live.
//!
//! REQ-TRACE-054 and ADR-009 ask for a visible unseen-event count while
//! Follow is off, the page is not the live end, or the display is frozen.
//! The count is derived from monotonic capture counters, so each frame costs
//! O(1) and history is never rescanned.
//!
//! Proposal (not an accepted requirement): the retained history carries no
//! per-view filter index, so the count is the number of frames accepted since
//! the reference point. With active filters it is only an upper bound for the
//! matching frames, and the label says so instead of claiming an exact match.

use crate::capture::Snapshot;

/// Capture counters recorded when a view stopped following live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reference {
    epoch: u64,
    accepted: u64,
    lost: u64,
    newest: Option<u64>,
}

impl Reference {
    fn of(live: &Snapshot) -> Self {
        Self {
            epoch: live.epoch,
            accepted: live.accepted,
            lost: lost_total(live),
            newest: live.newest,
        }
    }
}

/// Frames that never reached history: queue loss plus RAM rejection.
fn lost_total(live: &Snapshot) -> u64 {
    live.receiver_loss.saturating_add(live.rejected)
}

/// What arrived since the reference point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnseenReport {
    /// Frames accepted into history since the pause; exact, includes evicted ones.
    pub arrived: u64,
    /// Frames lost before reaching history since the pause.
    pub lost: u64,
    /// Whether some unseen frames were already evicted from retained history.
    pub evicted: bool,
    /// Whether view filters were active, making `arrived` an upper bound.
    pub filtered: bool,
}

impl UnseenReport {
    /// Human-readable text, also used as the accessible name of the label.
    pub fn label(&self) -> String {
        let mut text = if self.filtered {
            format!(
                "Up to {} new since pause (filters not applied)",
                self.arrived
            )
        } else {
            format!("{} new since pause", self.arrived)
        };
        if self.lost > 0 {
            text.push_str(&format!(" · {} lost", self.lost));
        }
        if self.evicted {
            text.push_str(" · some evicted");
        }
        text
    }
}

/// Reference point of one Trace view; each view owns its own tracker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnseenTracker {
    reference: Option<Reference>,
}

impl UnseenTracker {
    /// Updates the tracker from the live (never frozen) snapshot.
    ///
    /// A paused view keeps its first reference; following again clears it. A
    /// different snapshot epoch, or a counter that moved backwards, means a new
    /// capture session began, so the reference restarts there.
    pub fn observe(&mut self, paused: bool, live: &Snapshot) {
        if !paused {
            self.reference = None;
            return;
        }
        match self.reference {
            Some(reference)
                if live.epoch == reference.epoch
                    && live.accepted >= reference.accepted
                    && lost_total(live) >= reference.lost => {}
            _ => self.reference = Some(Reference::of(live)),
        }
    }

    /// Returns the report for a paused view, or `None` when it follows live.
    pub fn report(&self, live: &Snapshot, filters_active: bool) -> Option<UnseenReport> {
        let reference = self.reference?;
        // Paused on empty history: every frame since then is unseen, so any
        // eviction (the oldest retained sequence moved past 0) loses some.
        let evicted = match (reference.newest, live.oldest) {
            (Some(newest), Some(oldest)) => oldest > newest.saturating_add(1),
            (None, Some(oldest)) => oldest > 0,
            _ => false,
        };
        Some(UnseenReport {
            arrived: live.accepted.saturating_sub(reference.accepted),
            lost: lost_total(live).saturating_sub(reference.lost),
            evicted,
            filtered: filters_active,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(accepted: u64, newest: u64, oldest: u64) -> Snapshot {
        Snapshot {
            accepted,
            newest: Some(newest),
            oldest: Some(oldest),
            ..Snapshot::default()
        }
    }

    #[test]
    fn following_view_has_no_report() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(false, &live(10, 9, 0));
        assert_eq!(tracker.report(&live(20, 19, 0), false), None);
    }

    #[test]
    fn counts_arrivals_since_pause_only() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &live(10, 9, 0));
        tracker.observe(true, &live(15, 14, 0));
        let report = tracker.report(&live(25, 24, 0), false).unwrap();
        assert_eq!(report.arrived, 15);
        assert_eq!(report.label(), "15 new since pause");
    }

    #[test]
    fn reference_is_kept_while_paused_and_cleared_on_follow() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &live(10, 9, 0));
        tracker.observe(true, &live(30, 29, 0));
        assert_eq!(tracker.report(&live(30, 29, 0), false).unwrap().arrived, 20);
        tracker.observe(false, &live(30, 29, 0));
        assert_eq!(tracker.report(&live(31, 30, 0), false), None);
        tracker.observe(true, &live(31, 30, 0));
        assert_eq!(tracker.report(&live(33, 32, 0), false).unwrap().arrived, 2);
    }

    #[test]
    fn active_filters_label_the_count_as_an_upper_bound() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &live(0, 0, 0));
        let report = tracker.report(&live(7, 6, 0), true).unwrap();
        assert!(report.filtered);
        assert_eq!(
            report.label(),
            "Up to 7 new since pause (filters not applied)"
        );
    }

    #[test]
    fn loss_is_reported_separately_from_arrivals() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &live(10, 9, 0));
        let mut now = live(14, 13, 0);
        now.receiver_loss = 3;
        now.rejected = 2;
        let report = tracker.report(&now, false).unwrap();
        assert_eq!((report.arrived, report.lost), (4, 5));
        assert_eq!(report.label(), "4 new since pause · 5 lost");
    }

    #[test]
    fn eviction_of_unseen_frames_is_flagged_but_counts_stay_exact() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &live(10, 9, 0));
        // Oldest retained is past the first unseen sequence (10).
        let report = tracker.report(&live(1010, 1009, 500), false).unwrap();
        assert_eq!(report.arrived, 1000);
        assert!(report.evicted);
        assert!(report.label().ends_with("some evicted"));
        // Eviction of already seen frames only is not flagged.
        let report = tracker.report(&live(20, 19, 10), false).unwrap();
        assert!(!report.evicted);
    }

    #[test]
    fn counter_reset_by_a_new_session_restarts_the_reference() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &live(100, 99, 0));
        tracker.observe(true, &live(5, 4, 0));
        assert_eq!(tracker.report(&live(8, 7, 0), false).unwrap().arrived, 3);
    }

    #[test]
    fn new_session_that_overtakes_the_old_counters_restarts_the_reference() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &live(10, 9, 0));
        let mut next = live(500, 499, 0);
        next.epoch = 2;
        tracker.observe(true, &next);
        let mut later = live(503, 502, 0);
        later.epoch = 2;
        assert_eq!(tracker.report(&later, false).unwrap().arrived, 3);
    }

    #[test]
    fn eviction_after_pausing_on_empty_history_is_flagged() {
        let mut tracker = UnseenTracker::default();
        tracker.observe(true, &Snapshot::default());
        assert!(!tracker.report(&live(5, 4, 0), false).unwrap().evicted);
        assert!(tracker.report(&live(50, 49, 20), false).unwrap().evicted);
    }

    #[test]
    fn views_track_independently() {
        let mut primary = UnseenTracker::default();
        let mut comparison = UnseenTracker::default();
        primary.observe(true, &live(10, 9, 0));
        comparison.observe(false, &live(10, 9, 0));
        let now = live(15, 14, 0);
        assert_eq!(primary.report(&now, false).unwrap().arrived, 5);
        assert_eq!(comparison.report(&now, false), None);
        comparison.observe(true, &now);
        assert_eq!(primary.report(&live(20, 19, 0), false).unwrap().arrived, 10);
        assert_eq!(
            comparison.report(&live(20, 19, 0), false).unwrap().arrived,
            5
        );
    }
}
