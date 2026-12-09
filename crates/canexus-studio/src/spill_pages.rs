//! Trace paging below the RAM window (REQ-LOG-006).
//!
//! When a Trace view pages to sequences older than the oldest RAM event, the
//! rows come from the temporary disk history. Queries run on short-lived
//! worker threads and are cancelled when a newer request supersedes them, so
//! the UI thread never touches the disk. Ranges the spill cannot serve are
//! returned as explicit gaps and labelled, never skipped silently.

use crate::capture::{PageRequests, Snapshot};
use canexus_core::{
    can::CanFrame,
    event::Observed,
    recording::reader::CancelToken,
    trace_history::SequenceAnchor,
    trace_spill::{GapReason, SpillError, SpillGap, SpillQuery, TraceSpill},
};
use eframe::egui;
use std::sync::{mpsc, Arc};
use std::thread;

/// Most consecutive empty windows scanned for one page request.
const MAX_WINDOWS: usize = 16;
/// Gap labels shown per page before the rest is summarised.
pub(crate) const MAX_GAP_LABELS: usize = 4;

/// Whether `anchor` addresses sequences older than the RAM window.
pub(crate) fn needs_spill(anchor: SequenceAnchor, ram_oldest: Option<u64>) -> bool {
    match anchor {
        SequenceAnchor::Latest => false,
        SequenceAnchor::AtOrAfter(start) => ram_oldest.is_none_or(|oldest| start < oldest),
        SequenceAnchor::Before(end) => ram_oldest.is_none_or(|oldest| end <= oldest),
    }
}

/// One page served from the spill.
#[derive(Clone, Debug)]
pub(crate) struct SpillRows {
    pub(crate) anchor: SequenceAnchor,
    pub(crate) rows: Arc<[Observed<CanFrame>]>,
    pub(crate) gaps: Arc<[SpillGap]>,
}

/// Human-readable cause of an unavailable range.
pub(crate) fn reason_text(reason: GapReason) -> &'static str {
    match reason {
        GapReason::QuotaEvicted => "disk quota reached, oldest data deleted",
        GapReason::QueueFull => "disk writer queue full",
        GapReason::WriteFailed => "disk write failed",
        GapReason::Stopped => "disk history was stopped",
        GapReason::Rejected => "batch rejected by disk history",
        GapReason::Cleared => "cache cleared",
        GapReason::Unavailable => "cache segment missing or unreadable",
        GapReason::MemoryPressure => "released under memory pressure",
        GapReason::Merged => "several older gaps merged, may over-report",
    }
}

/// Label of one gap row, for example `Gap: 120 events (sequence 4–123), disk quota reached`.
pub(crate) fn gap_label(gap: &SpillGap) -> String {
    format!(
        "Gap: {} events (sequence {}–{}), {}",
        gap.events,
        gap.first_sequence,
        gap.last_sequence,
        reason_text(gap.reason)
    )
}

/// Reads the page for `anchor` below `ram_oldest`, bounded to `limit` rows and
/// [`MAX_WINDOWS`] scans.
pub(crate) fn fetch_page(
    spill: &TraceSpill,
    anchor: SequenceAnchor,
    ram_oldest: Option<u64>,
    limit: usize,
    cancel: &CancelToken,
) -> Result<SpillRows, SpillError> {
    let query = |first: u64, last: u64| SpillQuery {
        first_sequence: first,
        last_sequence: last,
        limit,
        filter: None,
        cancel: Some(cancel.clone()),
    };
    let mut rows = Vec::new();
    let mut gaps: Vec<SpillGap> = Vec::new();
    match anchor {
        SequenceAnchor::Latest => {}
        SequenceAnchor::Before(end) => {
            let lowest = spill.stats().oldest_sequence;
            if let (Some(lowest), Some(mut last)) = (lowest, end.checked_sub(1)) {
                let span = (limit as u64).saturating_sub(1);
                for _ in 0..MAX_WINDOWS {
                    if last < lowest {
                        break;
                    }
                    let first = lowest.max(last.saturating_sub(span));
                    let page = spill.query(&query(first, last))?;
                    gaps.extend(page.gaps);
                    if !page.rows.is_empty() {
                        rows = page.rows;
                        break;
                    }
                    match first.checked_sub(1) {
                        Some(next) if first > lowest => last = next,
                        _ => break,
                    }
                }
            }
        }
        SequenceAnchor::AtOrAfter(start) => {
            let last = ram_oldest.map_or(u64::MAX, |oldest| oldest.saturating_sub(1));
            let mut first = start;
            for _ in 0..MAX_WINDOWS {
                if first > last {
                    break;
                }
                let page = spill.query(&query(first, last))?;
                gaps.extend(page.gaps);
                if !page.rows.is_empty() {
                    rows = page.rows;
                    break;
                }
                match page.next_sequence {
                    Some(next) if next > first => first = next,
                    _ => break,
                }
            }
        }
    }
    gaps.sort_by_key(|gap| (gap.first_sequence, gap.last_sequence));
    gaps.dedup();
    Ok(SpillRows {
        anchor,
        rows: rows.into(),
        gaps: gaps.into(),
    })
}

type Outcome = (SequenceAnchor, Result<SpillRows, String>);

struct Request {
    anchor: SequenceAnchor,
    cancel: CancelToken,
    receiver: mpsc::Receiver<Outcome>,
}

#[derive(Default)]
struct Slot {
    request: Option<Request>,
    ready: Option<SpillRows>,
    /// Anchor whose query failed, with the reason; retried when the user moves.
    failed: Option<(SequenceAnchor, String)>,
}

impl Slot {
    fn reset(&mut self) {
        if let Some(request) = self.request.take() {
            request.cancel.cancel();
        }
        self.ready = None;
        self.failed = None;
    }
}

/// Fetches and caches spilled pages for the two Trace views.
#[derive(Default)]
pub(crate) struct SpillPager {
    slots: [Slot; 2],
}

enum State {
    Loading,
    Ready(SpillRows),
    Failed,
}

impl SpillPager {
    /// Drops cached pages and cancels queries, for example after a cache clear.
    pub(crate) fn invalidate(&mut self) {
        for slot in &mut self.slots {
            slot.reset();
        }
    }

    /// Last fetch failure, if any.
    pub(crate) fn error(&self) -> Option<&str> {
        self.slots
            .iter()
            .find_map(|slot| slot.failed.as_ref().map(|(_, error)| error.as_str()))
    }

    /// Replaces the RAM page of each view that is paged below the RAM window
    /// with the spilled page (or a loading state), and widens `oldest` so
    /// "Older page" stays available while older spilled data exists.
    pub(crate) fn sync(
        &mut self,
        snapshot: &mut Snapshot,
        anchors: PageRequests,
        ctx: Option<&egui::Context>,
    ) {
        let Some(spill) = snapshot.spill.clone() else {
            self.invalidate();
            return;
        };
        let ram_oldest = snapshot.oldest;
        for (index, anchor) in anchors.into_iter().enumerate() {
            if !needs_spill(anchor, ram_oldest) {
                self.slots[index].reset();
                continue;
            }
            let state = self.update(index, anchor, ram_oldest, &spill, ctx);
            let (rows, gaps) = match state {
                State::Ready(page) => {
                    snapshot.anchors[index] = anchor;
                    (page.rows, page.gaps)
                }
                State::Failed => {
                    snapshot.anchors[index] = anchor;
                    (Arc::default(), Arc::default())
                }
                State::Loading => {
                    // A differing anchor makes the view show "Loading".
                    snapshot.anchors[index] = SequenceAnchor::Latest;
                    (Arc::default(), Arc::default())
                }
            };
            if index == 0 {
                snapshot.rows = rows;
            } else {
                snapshot.comparison_rows = rows;
            }
            snapshot.gaps[index] = gaps;
        }
        if let Some(oldest) = spill.stats().oldest_sequence {
            snapshot.oldest = Some(ram_oldest.map_or(oldest, |ram| ram.min(oldest)));
        }
    }

    fn update(
        &mut self,
        index: usize,
        anchor: SequenceAnchor,
        ram_oldest: Option<u64>,
        spill: &Arc<TraceSpill>,
        ctx: Option<&egui::Context>,
    ) -> State {
        let slot = &mut self.slots[index];
        let polled = slot
            .request
            .as_ref()
            .map(|request| (request.anchor, request.receiver.try_recv()));
        match polled {
            Some((requested, Ok((answered, result)))) if answered == requested => {
                slot.request = None;
                match result {
                    Ok(page) => {
                        slot.ready = Some(page);
                        slot.failed = None;
                    }
                    Err(error) => slot.failed = Some((answered, error)),
                }
            }
            Some((requested, Err(mpsc::TryRecvError::Disconnected))) => {
                slot.request = None;
                slot.failed = Some((
                    requested,
                    "Spilled Trace page query ended unexpectedly".to_owned(),
                ));
            }
            _ => {}
        }
        if let Some(page) = slot.ready.as_ref().filter(|page| page.anchor == anchor) {
            return State::Ready(page.clone());
        }
        slot.ready = None;
        if slot.request.as_ref().is_some_and(|r| r.anchor == anchor) {
            return State::Loading;
        }
        if slot
            .failed
            .as_ref()
            .is_some_and(|(failed, _)| *failed == anchor)
        {
            // Keep failing the same anchor until the user moves elsewhere.
            return State::Failed;
        }
        if let Some(request) = slot.request.take() {
            request.cancel.cancel();
        }
        slot.failed = None;
        let cancel = CancelToken::new();
        let (sender, receiver) = mpsc::channel();
        let (worker_spill, worker_cancel, worker_ctx) =
            (Arc::clone(spill), cancel.clone(), ctx.cloned());
        let spawned = thread::Builder::new()
            .name("trace-spill-page".into())
            .spawn(move || {
                let result = fetch_page(
                    &worker_spill,
                    anchor,
                    ram_oldest,
                    crate::capture::ROW_LIMIT,
                    &worker_cancel,
                )
                .map_err(|error| format!("Spilled Trace page: {error:?}"));
                let _ = sender.send((anchor, result));
                if let Some(ctx) = worker_ctx {
                    ctx.request_repaint();
                }
            });
        match spawned {
            Ok(_) => {
                slot.request = Some(Request {
                    anchor,
                    cancel,
                    receiver,
                });
                State::Loading
            }
            Err(error) => {
                slot.failed = Some((
                    anchor,
                    format!("Cannot start spilled Trace page query: {error}"),
                ));
                State::Failed
            }
        }
    }
}

/// Small-RAM fixture shared by the paging and UI tests.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        ingest::{BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
        recording::pcapng::{PcapNgClock, PcapNgInterface},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        trace_history::{HistoryLimits, TraceHistory},
        trace_spill::{SpillConfig, SpillPhase},
        SourceId,
    };
    use std::{mem::size_of, path::Path, time::Duration};

    pub(crate) const SOURCE: SourceId = SourceId::new(1);
    pub(crate) const BATCH_EVENTS: usize = 8;
    pub(crate) const RAM_BATCHES: usize = 4;
    pub(crate) const PAGE: usize = 16;

    fn clock() -> PcapNgClock {
        PcapNgClock {
            domain: ClockDomainId::new(1),
            resolution: TimestampResolution::new(1_000_000, 1).unwrap(),
            anchor_ticks: 0,
            anchor_unix_ns: 1_700_000_000_000_000_000,
        }
    }

    fn event(sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SOURCE,
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                clock().resolution,
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x100).unwrap(),
                CanFrameFlags::CLASSIC,
                1,
                &[sequence as u8],
            )
            .unwrap(),
        }
    }

    fn batch(index: u64) -> SharedBatch<CanFrame> {
        let config = IngestConfig::new(BATCH_EVENTS, 1, 1).unwrap();
        let mut ingest = BoundedIngest::new(SOURCE, config);
        let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        ingest.start().unwrap();
        for offset in 0..BATCH_EVENTS as u64 {
            ingest
                .push(event(index * BATCH_EVENTS as u64 + offset))
                .unwrap();
        }
        receiver.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    pub(crate) fn config(directory: &Path, quota_bytes: u64) -> SpillConfig {
        SpillConfig {
            directory: directory.to_path_buf(),
            source: SOURCE,
            interfaces: (0..2)
                .map(|channel| PcapNgInterface {
                    source: SOURCE,
                    channel: ChannelId::new(channel),
                    clock: clock(),
                })
                .collect(),
            quota_bytes,
            segment_bytes: 8 * 1024,
            queue_batches: 1024,
            max_page_rows: crate::capture::ROW_LIMIT,
        }
    }

    /// Appends `batches` batches to a 4-batch RAM history that spills evictions,
    /// then stops the spill so every queued batch is on disk.
    pub(crate) fn evicted_history(
        directory: &Path,
        batches: u64,
        quota_bytes: u64,
    ) -> (Arc<TraceSpill>, TraceHistory<CanFrame>) {
        let spill = Arc::new(TraceSpill::start(config(directory, quota_bytes)).unwrap());
        let batch_bytes = BATCH_EVENTS * size_of::<Observed<CanFrame>>();
        let limits = HistoryLimits::new(batch_bytes * RAM_BATCHES, RAM_BATCHES, 128).unwrap();
        let mut history = TraceHistory::new(SOURCE, limits);
        history.set_eviction_sink(Some(spill.sink().into_eviction_sink()));
        for index in 0..batches {
            history.append(batch(index)).unwrap();
        }
        // This fixture promises a fully drained spill, not a live snapshot.
        // Windows CI can spend longer than ten seconds flushing segments.
        let stats = spill.stop(Duration::from_secs(90));
        assert!(!stats.stop_timed_out, "{stats:?}");
        assert_eq!(stats.phase, SpillPhase::Stopped, "{stats:?}");
        assert_eq!(stats.queued_batches, 0, "{stats:?}");
        assert_eq!(
            stats.written_batches,
            batches.saturating_sub(RAM_BATCHES as u64),
            "{stats:?}"
        );
        (spill, history)
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::*;
    use super::*;
    use std::time::{Duration, Instant};

    fn sequences(rows: &[Observed<CanFrame>]) -> Vec<u64> {
        rows.iter().map(|row| row.id.sequence).collect()
    }

    fn ram_oldest(history: &canexus_core::trace_history::TraceHistory<CanFrame>) -> u64 {
        history.oldest().unwrap().sequence
    }

    #[test]
    fn needs_spill_only_below_the_ram_window() {
        use SequenceAnchor::*;
        assert!(!needs_spill(Latest, Some(100)));
        assert!(needs_spill(Before(100), Some(100)));
        assert!(!needs_spill(Before(101), Some(100)));
        assert!(needs_spill(AtOrAfter(99), Some(100)));
        assert!(!needs_spill(AtOrAfter(100), Some(100)));
        assert!(needs_spill(AtOrAfter(0), None));
    }

    #[test]
    fn older_pages_come_from_the_spill_after_ram_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let (spill, history) = evicted_history(dir.path(), 40, 16 << 20);
        let oldest = ram_oldest(&history);
        assert_eq!(
            oldest,
            40 * BATCH_EVENTS as u64 - (RAM_BATCHES * BATCH_EVENTS) as u64
        );
        let cancel = CancelToken::new();
        let before = SequenceAnchor::Before(oldest);
        assert!(needs_spill(before, Some(oldest)));
        let page = fetch_page(&spill, before, Some(oldest), PAGE, &cancel).unwrap();
        let expected: Vec<u64> = (oldest - PAGE as u64..oldest).collect();
        assert_eq!(sequences(&page.rows), expected);
        assert!(page.gaps.is_empty());
        let first = fetch_page(
            &spill,
            SequenceAnchor::AtOrAfter(0),
            Some(oldest),
            PAGE,
            &cancel,
        )
        .unwrap();
        assert_eq!(sequences(&first.rows), (0..PAGE as u64).collect::<Vec<_>>());
        // The page stops at the RAM window; it never overlaps RAM rows.
        let edge = fetch_page(
            &spill,
            SequenceAnchor::AtOrAfter(oldest - 4),
            Some(oldest),
            PAGE,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            sequences(&edge.rows),
            (oldest - 4..oldest).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cancelled_queries_fail_without_a_page() {
        let dir = tempfile::tempdir().unwrap();
        let (spill, history) = evicted_history(dir.path(), 40, 16 << 20);
        let cancel = CancelToken::new();
        cancel.cancel();
        let oldest = ram_oldest(&history);
        assert!(matches!(
            fetch_page(
                &spill,
                SequenceAnchor::Before(oldest),
                Some(oldest),
                PAGE,
                &cancel
            ),
            Err(SpillError::Cancelled)
        ));
    }

    #[test]
    fn quota_eviction_is_reported_as_a_labelled_gap() {
        let dir = tempfile::tempdir().unwrap();
        // The quota is about two segments, so older data is deleted.
        let (spill, history) = evicted_history(dir.path(), 400, 16 * 1024);
        let oldest = ram_oldest(&history);
        let cancel = CancelToken::new();
        let page = fetch_page(
            &spill,
            SequenceAnchor::AtOrAfter(0),
            Some(oldest),
            PAGE,
            &cancel,
        )
        .unwrap();
        let gap = page
            .gaps
            .iter()
            .find(|gap| gap.reason == GapReason::QuotaEvicted)
            .expect("quota gap");
        assert_eq!(gap.first_sequence, 0);
        let label = gap_label(gap);
        assert!(label.starts_with(&format!("Gap: {} events", gap.events)));
        assert!(label.contains("disk quota reached"));
        // Served rows start after the gap.
        assert!(page
            .rows
            .first()
            .is_none_or(|row| row.id.sequence > gap.last_sequence));
    }

    #[test]
    fn gap_labels_name_range_and_reason() {
        let gap = SpillGap {
            first_sequence: 4,
            last_sequence: 9,
            events: 6,
            reason: GapReason::MemoryPressure,
        };
        assert_eq!(
            gap_label(&gap),
            "Gap: 6 events (sequence 4–9), released under memory pressure"
        );
        for reason in [
            GapReason::QuotaEvicted,
            GapReason::QueueFull,
            GapReason::WriteFailed,
            GapReason::Stopped,
            GapReason::Rejected,
            GapReason::Cleared,
            GapReason::Unavailable,
            GapReason::Merged,
        ] {
            assert!(!reason_text(reason).is_empty());
        }
    }

    #[test]
    fn pager_loads_off_thread_and_replaces_the_ram_page() {
        let dir = tempfile::tempdir().unwrap();
        let (spill, history) = evicted_history(dir.path(), 40, 16 << 20);
        let oldest = ram_oldest(&history);
        let ram: Arc<[Observed<CanFrame>]> = history
            .sequence_page(SequenceAnchor::Latest, 8)
            .unwrap()
            .into_iter()
            .copied()
            .collect();
        let anchor = SequenceAnchor::Before(oldest);
        let base = Snapshot {
            rows: Arc::clone(&ram),
            comparison_rows: Arc::clone(&ram),
            oldest: Some(oldest),
            newest: Some(319),
            spill: Some(Arc::clone(&spill)),
            ..Snapshot::default()
        };
        let mut pager = SpillPager::default();
        let anchors = [anchor, SequenceAnchor::Latest];
        let mut first = base.clone();
        pager.sync(&mut first, anchors, None);
        // Loading: no rows, and the view sees a pending request.
        assert!(first.rows.is_empty());
        assert_ne!(first.anchors[0], anchor);
        // The comparison view stays on the RAM page.
        assert!(Arc::ptr_eq(&first.comparison_rows, &ram));
        let deadline = Instant::now() + Duration::from_secs(10);
        let shown = loop {
            let mut snapshot = base.clone();
            pager.sync(&mut snapshot, anchors, None);
            if snapshot.anchors[0] == anchor {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "page never loaded");
            std::thread::sleep(Duration::from_millis(5));
        };
        // The window is the whole spill below RAM: sequences 0..oldest.
        assert_eq!(shown.rows.len() as u64, oldest);
        assert_eq!(shown.rows[0].id.sequence, 0);
        assert_eq!(shown.rows.last().unwrap().id.sequence, oldest - 1);
        assert_eq!(shown.oldest, Some(0));
        assert!(pager.error().is_none());
        // Moving back to the RAM window drops the cached page.
        let mut live = base.clone();
        pager.sync(&mut live, [SequenceAnchor::Latest; 2], None);
        assert!(Arc::ptr_eq(&live.rows, &ram));
        // Without a spill nothing changes.
        let mut plain = Snapshot {
            spill: None,
            ..base
        };
        pager.sync(&mut plain, anchors, None);
        assert!(Arc::ptr_eq(&plain.rows, &ram));
    }
}
