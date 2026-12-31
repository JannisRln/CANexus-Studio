//! Independent project Trace state and indexed paging outside the two legacy slots.
use crate::{
    capture::{Snapshot, ROW_LIMIT},
    dbc_library::DbcSlot,
    project_pages::TraceView,
    spill_pages::SpillPager,
    trace_bookmarks,
    trace_controls::Column,
    trace_projection::TraceMode,
    trace_query_view::SyncInput,
    Trace,
};
use canexus_core::{
    can::CanFrame,
    event::{Observed, RawEventId},
    trace_history::SequenceAnchor,
    trace_query::{SequencePageError, SequencePageTicket},
};
use eframe::egui;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

type Rows = Arc<[Observed<CanFrame>]>;
type PageVersion = (Option<u64>, Option<u64>, u64);
struct Pending {
    anchor: SequenceAnchor,
    version: PageVersion,
    ticket: SequencePageTicket<CanFrame>,
    started: Instant,
}
#[derive(Default)]
struct Pager {
    pending: Option<Pending>,
    cached: Option<(SequenceAnchor, PageVersion, Rows)>,
    spill: SpillPager,
}
impl Pager {
    fn reset(&mut self) {
        self.pending = None;
        self.cached = None;
        self.spill.invalidate();
    }
    fn fill(
        &mut self,
        snapshot: &mut Snapshot,
        anchor: SequenceAnchor,
        ctx: &egui::Context,
    ) -> Option<String> {
        if snapshot.spill.is_some() && crate::spill_pages::needs_spill(anchor, snapshot.oldest) {
            self.pending = None;
            self.cached = None;
            self.spill
                .sync(snapshot, [anchor, SequenceAnchor::Latest], Some(ctx));
            return self.spill.error().map(str::to_owned);
        }
        self.spill.invalidate();
        if snapshot.anchors[0] == anchor {
            self.pending = None;
            self.cached = None;
            return None;
        }
        if snapshot.anchors[1] == anchor {
            snapshot.rows = Arc::clone(&snapshot.comparison_rows);
            snapshot.anchors[0] = anchor;
            self.pending = None;
            self.cached = None;
            return None;
        }
        snapshot.rows = Arc::default();
        if let Some(archive) = &snapshot.archive {
            self.pending = None;
            self.cached = None;
            return match archive.history().sequence_page(anchor, ROW_LIMIT) {
                Ok(rows) => {
                    snapshot.rows = rows.into_iter().copied().collect();
                    snapshot.anchors[0] = anchor;
                    None
                }
                Err(error) => Some(format!("Trace page: {error:?}")),
            };
        }
        let Some(probe) = snapshot.probe.as_ref() else {
            snapshot.anchors[0] = anchor;
            return Some("No independent page source is available. Use Jump to Live.".into());
        };
        let version = (snapshot.oldest, snapshot.newest, snapshot.accepted);
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.anchor != anchor || p.started.elapsed() > Duration::from_secs(2))
        {
            self.pending = None;
        }
        if let Some(pending) = &self.pending {
            match pending.ticket.poll() {
                Ok(Some(rows)) => {
                    self.cached = Some((pending.anchor, pending.version, rows));
                    self.pending = None;
                }
                Ok(None) => {}
                Err(error) => {
                    self.pending = None;
                    return Some(format!("Trace page: {error:?}"));
                }
            }
        }
        let fresh = if let Some((cached_anchor, cached_version, rows)) = &self.cached {
            if *cached_anchor == anchor {
                snapshot.rows = Arc::clone(rows);
                snapshot.anchors[0] = anchor;
                *cached_version == version
            } else {
                false
            }
        } else {
            false
        };
        if !fresh && self.pending.is_none() {
            match probe.request_page(anchor, ROW_LIMIT) {
                Ok(ticket) => {
                    self.pending = Some(Pending {
                        anchor,
                        version,
                        ticket,
                        started: Instant::now(),
                    })
                }
                Err(SequencePageError::Busy) => {}
                Err(error) => return Some(format!("Trace page: {error:?}")),
            }
        }
        if !fresh || self.pending.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        None
    }
}
pub(crate) struct ExtraTrace {
    trace: Trace,
    snapshot: Snapshot,
    frozen: Option<Snapshot>,
    pager: Pager,
    epoch: Option<u64>,
    active: bool,
    pub(crate) notice: Option<String>,
}
impl ExtraTrace {
    /// The view state of this Trace.
    pub(crate) fn trace_mut(&mut self) -> &mut Trace {
        &mut self.trace
    }

    pub(crate) fn new(view: TraceView, bookmarks: trace_bookmarks::Shared) -> Self {
        let mut trace = Trace {
            bookmarks,
            ..Trace::default()
        };
        view.restore(&mut trace, false);
        Self {
            trace,
            snapshot: Snapshot::default(),
            frozen: None,
            pager: Pager::default(),
            epoch: None,
            active: false,
            notice: None,
        }
    }
    pub(crate) fn settings(&self) -> TraceView {
        TraceView::from_trace(&self.trace)
    }
    pub(crate) fn reset(&mut self) {
        self.settings().restore(&mut self.trace, false);
        self.snapshot = Snapshot::default();
        self.frozen = None;
        self.pager.reset();
        self.epoch = None;
        self.active = false;
        self.notice = None;
    }
    /// The replay jumped or began its next pass, so the pages and rows of
    /// before are gone. The search box, the selection and a freeze stay.
    pub(crate) fn rewind(&mut self) {
        self.trace.page_anchor = SequenceAnchor::Latest;
        self.trace.edge_landing = None;
        self.trace.diff_reference = None;
        self.trace.reset_unseen();
        self.pager.reset();
        if self.frozen.is_none() {
            self.snapshot = Snapshot::default();
        }
    }
    pub(crate) fn deactivate(&mut self) {
        if self.active {
            self.trace.query.reset();
            self.trace.query_active = false;
            self.pager.reset();
            self.snapshot = Snapshot::default();
            self.active = false;
        }
    }
    /// Starts anew if the data changed while the view was not shown. A jump to
    /// a frame needs this first, or the next sync would undo it.
    pub(crate) fn catch_up(&mut self, raw: &Snapshot) {
        if self.epoch.is_some_and(|epoch| epoch != raw.epoch) {
            // Another recording resets the view when it is opened.
            if raw.replay.is_some() {
                self.rewind();
            } else {
                self.reset();
            }
        }
        self.epoch = Some(raw.epoch);
    }
    pub(crate) fn sync(&mut self, raw: &Snapshot, dbc: &[DbcSlot], ctx: &egui::Context) {
        self.catch_up(raw);
        self.active = true;
        self.trace.refresh_unseen(self.frozen.is_some(), raw);
        if self.frozen.is_some() {
            return;
        }
        let mut snapshot = raw.clone();
        snapshot.query = [None, None];
        snapshot.gaps = Default::default();
        self.notice = self.pager.fill(&mut snapshot, self.trace.page_anchor, ctx);
        self.trace.apply_clear(&mut snapshot);
        let mode = self.trace.mode;
        let controls = self.trace.controls.get(mode);
        let input = SyncInput {
            controls,
            mode,
            delta_visible: self.trace.delta_drawn(),
            change_visible: self.trace.draws(Column::Change),
            dbc,
            follow_tail: mode == TraceMode::Chronological
                && controls.follow
                && controls.sort == Column::Sequence
                && !controls.descending,
            frozen: false,
            first_visible: self.trace.first_visible(),
        };
        self.trace.query.sync(&input, &mut snapshot, 0, Some(ctx));
        let active = snapshot.query[0].is_some();
        if active && !self.trace.query_active {
            self.trace.page_anchor = SequenceAnchor::Latest;
            self.trace.reset_unseen();
        }
        self.trace.query_active = active;
        self.snapshot = snapshot;
    }
    pub(crate) fn parts(&mut self) -> (&mut Trace, &Snapshot, bool) {
        (
            &mut self.trace,
            self.frozen.as_ref().unwrap_or(&self.snapshot),
            self.frozen.is_some(),
        )
    }
    pub(crate) fn is_frozen(&self) -> bool {
        self.frozen.is_some()
    }
    pub(crate) fn can_page_for_plot(&self) -> bool {
        !self.is_frozen() && !self.has_query() && shows_every_frame(&self.trace)
    }

    /// Whether the view shows the latest frame per message now and could go to
    /// any retained frame in chronological order.
    pub(crate) fn can_list_every_frame(&self) -> bool {
        // The latest frames are always the result of a query.
        let listed = self.trace.controls.get(TraceMode::Chronological);
        !self.is_frozen()
            && self.trace.mode == TraceMode::Fixed
            && !crate::trace_query_view::needs_query(listed, TraceMode::Chronological)
            && !crate::has_active_filters(&self.trace)
    }

    pub(crate) fn select_exact_plot_sample(&mut self, id: RawEventId) -> bool {
        let (trace, snapshot, _) = self.parts();
        trace.select_exact_plot_sample(snapshot, id)
    }

    pub(crate) fn has_query(&self) -> bool {
        self.frozen.as_ref().unwrap_or(&self.snapshot).query[0].is_some()
    }
    pub(crate) fn toggle_freeze(&mut self) {
        if self.frozen.take().is_none() {
            let mut frozen = self.snapshot.clone();
            self.trace.query.patch_frozen(&mut frozen, 0);
            self.trace.query.reset();
            self.pager.reset();
            self.frozen = Some(frozen);
        }
    }
    pub(crate) fn jump_to_live(&mut self) {
        self.trace.jump_to_live();
        self.trace.reset_unseen();
        self.frozen = None;
    }
    /// Hides everything captured so far from this view only.
    pub(crate) fn clear_view(&mut self, live: &Snapshot) {
        self.trace.clear_view(live);
        self.pager.reset();
        self.frozen = None;
    }
    pub(crate) fn show_sequence(&mut self, sequence: u64) {
        self.trace.reveal(sequence);
        self.trace.page_anchor = SequenceAnchor::AtOrAfter(sequence);
        self.trace.controls.get_mut(self.trace.mode).follow = false;
        self.frozen = None;
    }
}
/// Whether the view can go to any retained frame.
pub(crate) fn shows_every_frame(trace: &Trace) -> bool {
    trace.mode == TraceMode::Chronological && !crate::has_active_filters(trace)
}

impl Drop for ExtraTrace {
    fn drop(&mut self) {
        self.trace.query.reset();
        self.pager.reset();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capture::StoppedHistory, trace_query::tests::history_of};
    #[test]
    fn a_view_of_the_latest_frames_can_list_every_frame_unless_filtered_or_sorted() {
        let raw = Snapshot {
            archive: Some(Arc::new(StoppedHistory::for_test(history_of(5000, 100)))),
            retained: 5000,
            oldest: Some(0),
            newest: Some(4999),
            epoch: 1,
            ..Snapshot::default()
        };
        let bookmarks = crate::trace_bookmarks::BookmarkStore::shared();
        let mut view = ExtraTrace::new(TraceView::default(), bookmarks);
        assert!(!view.can_list_every_frame(), "it does already");
        view.trace.mode = TraceMode::Fixed;
        let ctx = egui::Context::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !view.has_query() && std::time::Instant::now() < deadline {
            view.sync(&raw, &[], &ctx);
            std::thread::yield_now();
        }
        assert!(view.has_query());
        assert!(view.can_list_every_frame());
        view.trace
            .controls
            .get_mut(TraceMode::Chronological)
            .descending = true;
        assert!(!view.can_list_every_frame());
    }

    #[test]
    fn separate_archive_anchors_and_freeze_are_independent() {
        let raw = Snapshot {
            archive: Some(Arc::new(StoppedHistory::for_test(history_of(5000, 100)))),
            retained: 5000,
            oldest: Some(0),
            newest: Some(4999),
            epoch: 1,
            ..Snapshot::default()
        };
        let ctx = egui::Context::default();
        let bookmarks = crate::trace_bookmarks::BookmarkStore::shared();
        let mut a = ExtraTrace::new(TraceView::default(), bookmarks.clone());
        let mut b = ExtraTrace::new(TraceView::default(), bookmarks);
        a.sync(&raw, &[], &ctx);
        b.sync(&raw, &[], &ctx);
        a.show_sequence(50);
        b.show_sequence(2500);
        a.sync(&raw, &[], &ctx);
        b.sync(&raw, &[], &ctx);
        assert_eq!(a.parts().1.rows[0].id.sequence, 50);
        assert_eq!(b.parts().1.rows[0].id.sequence, 2500);
        a.toggle_freeze();
        b.show_sequence(100);
        b.sync(&raw, &[], &ctx);
        assert!(a.is_frozen());
        assert_eq!(a.parts().1.rows[0].id.sequence, 50);
        assert_eq!(b.parts().1.rows[0].id.sequence, 100);
    }

    #[test]
    fn clearing_one_view_leaves_the_other_and_can_be_undone() {
        let raw = Snapshot {
            archive: Some(Arc::new(StoppedHistory::for_test(history_of(5000, 100)))),
            retained: 5000,
            admitted: 5000,
            oldest: Some(0),
            newest: Some(4999),
            epoch: 1,
            ..Snapshot::default()
        };
        let ctx = egui::Context::default();
        let bookmarks = crate::trace_bookmarks::BookmarkStore::shared();
        let mut a = ExtraTrace::new(TraceView::default(), bookmarks.clone());
        let mut b = ExtraTrace::new(TraceView::default(), bookmarks);
        let anchor = SequenceAnchor::AtOrAfter(4000);
        for trace in [&mut a, &mut b] {
            trace.trace.page_anchor = anchor;
            trace.sync(&raw, &[], &ctx);
            assert_eq!(trace.parts().1.rows.len(), 1000);
        }
        a.toggle_freeze();
        a.clear_view(&raw);
        assert!(!a.is_frozen(), "a cleared view shows new frames");
        a.sync(&raw, &[], &ctx);
        b.sync(&raw, &[], &ctx);
        assert!(a.parts().1.rows.is_empty());
        assert_eq!((a.snapshot.retained, a.snapshot.cleared), (0, 5000));
        assert_eq!(b.parts().1.rows.len(), 1000);
        // Navigating to a cleared frame shows it again.
        a.show_sequence(100);
        a.sync(&raw, &[], &ctx);
        assert_eq!(a.parts().1.rows[0].id.sequence, 100);
    }
}
