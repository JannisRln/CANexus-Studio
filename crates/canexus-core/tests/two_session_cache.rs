//! DEV-030 evidence: two concurrent capture sessions sharing one cache
//! directory, and concurrent cache I/O (queries racing the spill worker).
//!
//! Each session owns its own `TraceHistory` (RAM budget), `TraceSpill` (disk
//! quota) and, where stated, a recorder in a separate directory. The tests
//! assert only structural properties (ordering, coverage by rows or explicit
//! gaps, per-session accounting); no assertion depends on wall-clock timing
//! beyond a generous deadlock bound.

use std::{
    fs::{self, File},
    mem::size_of,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface,
        },
        reader::PcapNgReader,
        RecordingPhase,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, TraceHistory},
    trace_spill::{GapReason, SpillConfig, SpillGap, SpillQuery, TraceSpill},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(7);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);
/// Deadlock bound only; never a performance assertion.
const WAIT: Duration = Duration::from_secs(20);
const BATCH_EVENTS: usize = 8;

fn clock() -> PcapNgClock {
    PcapNgClock {
        domain: DOMAIN,
        resolution: TimestampResolution::new(125, 2).unwrap(),
        anchor_ticks: 0,
        anchor_unix_ns: 1_700_000_000_000_000_000,
    }
}

fn interfaces() -> Vec<PcapNgInterface> {
    vec![PcapNgInterface {
        source: SOURCE,
        channel: ChannelId::new(0),
        clock: clock(),
    }]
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
            DOMAIN,
            clock().resolution,
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x100 + (sequence % 4) as u16).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[sequence as u8, (sequence >> 8) as u8],
        )
        .unwrap(),
    }
}

fn ingest_config() -> IngestConfig {
    IngestConfig::new(BATCH_EVENTS, 1, 1).unwrap()
}

/// Builds batch `index`; backing storage is charged to `budget` if given.
fn batch_in(index: u64, budget: Option<&BatchBudget>) -> SharedBatch<CanFrame> {
    let mut ingest = match budget {
        Some(budget) => BoundedIngest::with_budget(SOURCE, ingest_config(), budget.clone()),
        None => Ok(BoundedIngest::new(SOURCE, ingest_config())),
    }
    .unwrap();
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for offset in 0..BATCH_EVENTS as u64 {
        ingest
            .push(event(index * BATCH_EVENTS as u64 + offset))
            .unwrap();
    }
    receiver.recv_timeout(WAIT).unwrap()
}

fn batch(index: u64) -> SharedBatch<CanFrame> {
    batch_in(index, None)
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "canexus-two-session-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn cache(&self) -> PathBuf {
        self.0.join("cache")
    }

    fn recording(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pcapng_files(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pcapng"))
        .collect();
    files.sort();
    files
}

fn spill_config(root: &TempRoot, quota: u64, queue_batches: usize) -> SpillConfig {
    SpillConfig {
        directory: root.cache(),
        source: SOURCE,
        interfaces: interfaces(),
        quota_bytes: quota,
        segment_bytes: 4096,
        queue_batches,
        max_page_rows: 64,
    }
}

fn history(ram_batches: usize) -> TraceHistory<CanFrame> {
    let bytes = BATCH_EVENTS * size_of::<Observed<CanFrame>>() * ram_batches;
    TraceHistory::new(SOURCE, HistoryLimits::new(bytes, ram_batches, 64).unwrap())
}

fn recorder(directory: PathBuf) -> RollingRecorder {
    RollingRecorder::start(RollingConfig {
        directory,
        interfaces: interfaces(),
        filter: CanRecordingFilter::default(),
        rollover: RolloverPolicy {
            max_bytes: Some(16 * 1024),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(64 * 1024 + 512),
        queue_batches: 256,
        max_events_per_batch: BATCH_EVENTS,
    })
    .unwrap()
}

fn read_recording(directory: &Path) -> Vec<Observed<CanFrame>> {
    let mut rows = Vec::new();
    for path in pcapng_files(directory) {
        let mut reader = PcapNgReader::new(File::open(path).unwrap());
        while let Some(frame) = reader.next_frame().unwrap() {
            rows.push(frame.observed);
        }
    }
    rows
}

fn query_all(spill: &TraceSpill, last: u64) -> (Vec<Observed<CanFrame>>, Vec<SpillGap>) {
    let mut rows = Vec::new();
    let mut gaps = Vec::new();
    let mut next = Some(0);
    while let Some(first) = next {
        let page = spill
            .query(&SpillQuery {
                first_sequence: first,
                last_sequence: last,
                limit: 64,
                filter: None,
                cancel: None,
            })
            .unwrap();
        rows.extend(page.rows);
        gaps.extend(page.gaps);
        next = page.next_sequence;
    }
    gaps.sort_by_key(|gap| (gap.first_sequence, gap.last_sequence));
    gaps.dedup();
    (rows, gaps)
}

fn covered(gaps: &[SpillGap], sequence: u64) -> bool {
    gaps.iter()
        .any(|gap| gap.first_sequence <= sequence && sequence <= gap.last_sequence)
}

/// A session: its own RAM history and spill, sharing only the cache directory.
struct Session {
    history: TraceHistory<CanFrame>,
    spill: TraceSpill,
}

impl Session {
    fn new(root: &TempRoot, ram_batches: usize, quota: u64, queue_batches: usize) -> Self {
        let spill = TraceSpill::start(spill_config(root, quota, queue_batches)).unwrap();
        let mut history = history(ram_batches);
        history.set_eviction_sink(Some(spill.sink().into_eviction_sink()));
        history.set_pressure_loss_sink(Some(spill.sink().into_pressure_sink()));
        Self { history, spill }
    }
}

#[test]
fn two_sessions_keep_budgets_quotas_gaps_and_lifecycle_independent() {
    let root = TempRoot::new();
    // Session A: tiny RAM, tiny quota, small queue and a held worker, so it
    // saturates its queue and its quota. Session B: roomy and healthy.
    let mut a = Session::new(&root, 2, 8 * 1024, 4);
    let mut b = Session::new(&root, 6, 4 << 20, 1024);
    assert_ne!(a.spill.directory(), b.spill.directory());
    assert_eq!(a.spill.directory().parent(), b.spill.directory().parent());
    let mut a_recorder = recorder(root.recording("rec-a"));

    a.spill.set_paused(true);
    let total = 300_u64;
    for index in 0..total {
        let data_a = batch(index);
        a_recorder_submit(&mut a_recorder, &data_a);
        a.history.append(data_a).unwrap();
        b.history.append(batch(index)).unwrap();
    }

    // RAM budgets are per session and respected.
    let limit_a = 2 * BATCH_EVENTS * size_of::<Observed<CanFrame>>();
    let limit_b = 6 * BATCH_EVENTS * size_of::<Observed<CanFrame>>();
    assert!(a.history.stats().retained_event_bytes <= limit_a);
    assert!(b.history.stats().retained_event_bytes <= limit_b);
    assert_eq!(a.history.stats().retained_batches, 2);
    assert_eq!(b.history.stats().retained_batches, 6);

    // A overflowed its own queue (explicit counted loss); B lost nothing.
    let a_stats = a.spill.stats();
    assert_eq!(a_stats.accepted_batches, 4);
    assert!(a_stats.dropped_batches > 0);
    assert!(a
        .spill
        .gaps()
        .iter()
        .any(|g| g.reason == GapReason::QueueFull));
    let b_evicted = b.history.stats().evicted_events;
    assert_eq!(b.spill.stats().dropped_batches, 0);
    assert!(b
        .spill
        .gaps()
        .iter()
        .all(|g| g.reason != GapReason::QueueFull));

    // Release A's worker; it now writes into its small quota and evicts.
    a.spill.set_paused(false);
    // More traffic for A with a live worker, until it has evicted segments.
    let deadline = Instant::now() + WAIT;
    let mut next = total;
    while a.spill.stats().quota_evicted_segments == 0 {
        assert!(Instant::now() < deadline, "A never exceeded its quota");
        a.history.append(batch(next)).unwrap();
        next += 1;
        thread::yield_now();
    }
    let a_stopped = a.spill.stop(WAIT);
    let b_stopped = b.spill.stop(WAIT);
    assert!(!a_stopped.stop_timed_out && !b_stopped.stop_timed_out);

    // Quotas are per session: A evicted under its quota, B kept everything.
    assert!(a_stopped.bytes <= a_stopped.quota_bytes);
    assert_eq!(b_stopped.quota_evicted_segments, 0);
    assert_eq!(b_stopped.written_events, b_evicted);
    assert_eq!(b_stopped.quota_bytes, 4 << 20);
    assert_eq!(a_stopped.quota_bytes, 8 * 1024);

    // B serves every evicted sequence without a single gap.
    let (b_rows, b_gaps) = query_all(&b.spill, b_evicted - 1);
    assert!(b_gaps.is_empty());
    assert_eq!(b_rows.len() as u64, b_evicted);
    for (offset, row) in b_rows.iter().enumerate() {
        assert_eq!(*row, event(offset as u64));
    }

    // A's rows are intact and every sequence is a row or an explicit gap.
    let a_last = a.history.stats().evicted_events - 1;
    let (a_rows, a_gaps) = query_all(&a.spill, a_last);
    for row in &a_rows {
        assert_eq!(*row, event(row.id.sequence));
    }
    let served: std::collections::BTreeSet<u64> =
        a_rows.iter().map(|row| row.id.sequence).collect();
    for sequence in 0..=a_last {
        assert!(
            served.contains(&sequence) || covered(&a_gaps, sequence),
            "A sequence {sequence} neither served nor gapped"
        );
    }
    assert!(a_gaps.iter().any(|g| g.reason == GapReason::QuotaEvicted));

    // Memory-pressure release is accounted to the session that released.
    // Each session owns its batch budget; A is trimmed, B is not.
    let budget_bytes = BoundedIngest::<CanFrame>::batch_bytes(ingest_config()).unwrap() * 8;
    let budget_a = BatchBudget::new(budget_bytes);
    let budget_b = BatchBudget::new(budget_bytes);
    let mut pa = Session::new(&root, 64, 4 << 20, 64);
    let mut pb = Session::new(&root, 64, 4 << 20, 64);
    for index in 0..6 {
        pa.history.append(batch_in(index, Some(&budget_a))).unwrap();
        pb.history.append(batch_in(index, Some(&budget_b))).unwrap();
    }
    let wanted = BoundedIngest::<CanFrame>::batch_bytes(ingest_config()).unwrap() * 5;
    let b_available = budget_b.available_bytes();
    pa.spill.set_paused(true);
    pa.history
        .trim_for_headroom(&budget_a, wanted, NonZeroUsize::new(6).unwrap())
        .unwrap();
    assert!(budget_a.available_bytes() >= wanted);
    assert_eq!(budget_b.available_bytes(), b_available);
    assert!(pa.spill.stats().pressure_released_batches > 0);
    assert_eq!(pb.spill.stats().pressure_released_batches, 0);
    assert!(pb.spill.gaps().is_empty());
    assert_eq!(pb.history.stats().retained_batches, 6);
    pa.spill.set_paused(false);

    // Recorder of A (separate directory) completes with every event.
    let status = a_recorder.finish(WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete);
    a_recorder.publish_completion().unwrap();
    let recorded = read_recording(&root.recording("rec-a"));
    assert_eq!(recorded.len() as u64, total * BATCH_EVENTS as u64);
    for (offset, row) in recorded.iter().enumerate() {
        assert_eq!(*row, event(offset as u64));
    }

    // Lifecycle: clearing A leaves B's data and queries untouched.
    let b_files = pcapng_files(b.spill.directory());
    assert!(!b_files.is_empty());
    a.spill.clear(WAIT).unwrap();
    assert!(pcapng_files(a.spill.directory()).is_empty());
    assert_eq!(pcapng_files(b.spill.directory()), b_files);
    let (again, gaps) = query_all(&b.spill, b_evicted - 1);
    assert_eq!(again, b_rows);
    assert!(gaps.is_empty());
    assert!(a
        .spill
        .gaps()
        .iter()
        .any(|g| g.reason == GapReason::Cleared));
    assert!(!b
        .spill
        .gaps()
        .iter()
        .any(|g| g.reason == GapReason::Cleared));

    // Dropping A removes only A's directory; B and the recording remain.
    let a_dir = a.spill.directory().to_path_buf();
    drop(a);
    let deadline = Instant::now() + WAIT;
    while a_dir.exists() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(b.spill.directory().exists());
    assert_eq!(pcapng_files(b.spill.directory()), b_files);
    assert_eq!(read_recording(&root.recording("rec-a")), recorded);
}

/// Submits to the recorder with caller-side flow control. The recorder fails
/// fast (and becomes incomplete) when its queue is full, so the producer waits
/// until the worker has caught up to a bounded backlog first.
fn a_recorder_submit(recorder: &mut RollingRecorder, data: &SharedBatch<CanFrame>) {
    const BACKLOG_EVENTS: u64 = 16 * BATCH_EVENTS as u64;
    let deadline = Instant::now() + WAIT;
    loop {
        let status = recorder.status();
        if status.accepted_events - status.written_events <= BACKLOG_EVENTS {
            break;
        }
        assert!(Instant::now() < deadline, "recorder stalled: {status:?}");
        thread::yield_now();
    }
    recorder.try_submit(data.clone()).unwrap();
}

/// Reader verdicts accumulated across threads.
#[derive(Default)]
struct ReaderTotals {
    queries: AtomicU64,
    rows: AtomicU64,
    gap_pages: AtomicU64,
}

/// One racing reader: random bounded pages, each checked for torn frames,
/// ordering and coverage by rows or explicit gaps.
fn reader(spill: &TraceSpill, done: &AtomicBool, seed: u64, totals: &ReaderTotals) {
    let mut state = seed | 1;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    loop {
        let finished = done.load(Ordering::Acquire);
        // Everything up to `known_newest` was written, failed or gapped
        // before this query takes its snapshot.
        let newest = spill.stats().newest_sequence;
        let known_newest = newest.unwrap_or(0);
        let first = random() % (known_newest + 1);
        let span = 1 + random() % 2_000;
        let limit = 1 + (random() % 64) as usize;
        let last = first + span;
        let page = spill
            .query(&SpillQuery {
                first_sequence: first,
                last_sequence: last,
                limit,
                filter: None,
                cancel: None,
            })
            .expect("query must not fail under concurrent writes");
        totals.queries.fetch_add(1, Ordering::Relaxed);
        totals
            .rows
            .fetch_add(page.rows.len() as u64, Ordering::Relaxed);
        assert!(page.rows.len() <= limit);
        let mut previous: Option<u64> = None;
        for row in &page.rows {
            let sequence = row.id.sequence;
            assert!(sequence >= first && sequence <= last);
            assert!(previous.is_none_or(|p| sequence > p), "rows out of order");
            previous = Some(sequence);
            // Never torn or partial: every field matches the source event.
            assert_eq!(*row, event(sequence));
        }
        if !page.gaps.is_empty() {
            totals.gap_pages.fetch_add(1, Ordering::Relaxed);
        }
        let upper = page.scanned_through.min(known_newest);
        // Nothing written yet: nothing to cover.
        for sequence in first..=upper {
            if newest.is_none() {
                break;
            }
            let served = page
                .rows
                .binary_search_by_key(&sequence, |row| row.id.sequence)
                .is_ok();
            assert!(
                served || covered(&page.gaps, sequence),
                "sequence {sequence} neither served nor in a gap"
            );
        }
        if finished {
            return;
        }
    }
}

#[test]
fn concurrent_queries_race_writes_rollover_and_quota_eviction() {
    const BATCHES: u64 = 4_000;
    const READERS_PER_SESSION: u64 = 3;
    let root = TempRoot::new();
    let [first, second] = [
        Session::new(&root, 4, 24 * 1024, 1024),
        Session::new(&root, 3, 40 * 1024, 1024),
    ];
    let mut histories = [first.history, second.history];
    let spills = [first.spill, second.spill];
    let recorder_dir = root.recording("rec");
    let mut rec = recorder(recorder_dir.clone());

    let done = AtomicBool::new(false);
    let totals = [ReaderTotals::default(), ReaderTotals::default()];
    let mut max_submit = Duration::ZERO;
    let mut evicted = [0_u64; 2];
    /// Releases the readers even if the producer panics, so a failure cannot hang.
    struct Release<'a>(&'a AtomicBool);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    thread::scope(|scope| {
        let done = &done;
        let _release = Release(done);
        let mut readers = Vec::new();
        for (slot, spill) in spills.iter().enumerate() {
            for n in 0..READERS_PER_SESSION {
                let totals = &totals[slot];
                readers.push(scope.spawn(move || {
                    reader(
                        spill,
                        done,
                        0x9E37_79B9_7F4A_7C15 ^ (slot as u64 * 31 + n),
                        totals,
                    );
                }));
            }
        }
        // Single producer feeds both sessions and the recorder, like one
        // process fanning a capture out to independent consumers.
        for index in 0..BATCHES {
            let data = batch(index);
            a_recorder_submit(&mut rec, &data);
            for history in &mut histories {
                let started = Instant::now();
                history.append(data.clone()).unwrap();
                max_submit = max_submit.max(started.elapsed());
            }
        }
        for (slot, history) in histories.iter().enumerate() {
            evicted[slot] = history.stats().evicted_events;
        }
        for spill in &spills {
            assert!(!spill.stop(WAIT).stop_timed_out);
        }
        done.store(true, Ordering::Release);
        for handle in readers {
            handle.join().expect("reader panicked");
        }
    });
    // Deadlock bound for the non-blocking submit path (not a latency claim).
    assert!(max_submit < WAIT);

    for (slot, spill) in spills.iter().enumerate() {
        let stats = spill.stats();
        // Per-session accounting: everything handed over was queued, dropped
        // or rejected; everything queued was written (no failures injected).
        assert_eq!(stats.rejected_batches, 0);
        assert_eq!(stats.accepted_events + stats.dropped_events, evicted[slot]);
        assert_eq!(stats.written_events, stats.accepted_events);
        assert_eq!(stats.failed_batches + stats.write_errors, 0);
        assert!(stats.bytes <= stats.quota_bytes);
        assert!(stats.quota_evicted_segments > 0, "quota never exercised");
        assert!(totals[slot].queries.load(Ordering::Relaxed) > 0);
        // Final consistent sweep of the whole evicted range.
        let (rows, gaps) = query_all(spill, evicted[slot] - 1);
        assert!(rows.windows(2).all(|w| w[0].id.sequence < w[1].id.sequence));
        for row in &rows {
            assert_eq!(*row, event(row.id.sequence));
        }
        for sequence in 0..evicted[slot] {
            assert!(
                rows.binary_search_by_key(&sequence, |row| row.id.sequence)
                    .is_ok()
                    || covered(&gaps, sequence),
                "session {slot}: sequence {sequence} lost without a gap"
            );
        }
        assert!(gaps
            .iter()
            .any(|g| matches!(g.reason, GapReason::QuotaEvicted | GapReason::Merged)));
        // Quota respected on disk too (one segment of slack). Files that
        // vanish or are delete-pending (Windows) are skipped, and files whose
        // delete failed and is being retried add their size as extra slack.
        let on_disk: u64 = pcapng_files(spill.directory())
            .iter()
            .filter_map(|path| fs::metadata(path).ok())
            .map(|meta| meta.len())
            .sum();
        let pending_slack = if stats.delete_errors > 0 {
            64 * 8192
        } else {
            0
        };
        assert!(
            on_disk <= stats.quota_bytes + 4096 + 2048 + pending_slack,
            "disk {on_disk}"
        );
    }

    // The recorder, in its own directory, saw every event exactly once.
    assert_eq!(rec.finish(WAIT).phase, RecordingPhase::Complete);
    rec.publish_completion().unwrap();
    let recorded = read_recording(&recorder_dir);
    assert_eq!(recorded.len() as u64, BATCHES * BATCH_EVENTS as u64);
    for (offset, row) in recorded.iter().enumerate() {
        assert_eq!(*row, event(offset as u64));
    }
    // The two spills used separate directories under the shared cache.
    assert_ne!(spills[0].directory(), spills[1].directory());
}

/// Submits a batch, waiting while the bounded queue is full: a slow volume
/// (e.g. Windows CI) must not fail a test that only needs the data on disk.
fn submit_paced(sink: &canexus_core::trace_spill::SpillSink, batch: SharedBatch<CanFrame>) {
    let deadline = Instant::now() + WAIT;
    loop {
        match sink.submit(batch.clone()) {
            Ok(()) => return,
            Err(canexus_core::trace_spill::SpillDrop::QueueFull) => {
                assert!(Instant::now() < deadline, "spill queue stayed full");
                thread::sleep(Duration::from_millis(1));
            }
            Err(other) => panic!("submit failed: {other:?}"),
        }
    }
}

#[test]
fn eviction_of_a_segment_held_open_by_a_reader_does_not_stall_or_corrupt() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 12 * 1024, 1024)).unwrap();
    let sink = spill.sink();
    let mut index = 0;
    while spill.stats().segments < 2 {
        submit_paced(&sink, batch(index));
        index += 1;
        assert!(index < 10_000);
        thread::yield_now();
    }
    // Wait until the worker has written what was queued.
    let deadline = Instant::now() + WAIT;
    while spill.stats().written_batches < index {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    // An independent reader keeps the oldest segment open, as a query does.
    let oldest = pcapng_files(spill.directory())[0].clone();
    let mut held = File::open(&oldest).unwrap();
    let held_len = held.metadata().unwrap().len();
    let evicted_before = spill.stats().quota_evicted_segments;

    // Keep writing until that segment (still open here) has been evicted.
    // Eviction is the oldest-first policy; the worker deletes outside its lock.
    let deadline = Instant::now() + WAIT;
    while spill.stats().quota_evicted_segments == evicted_before || (cfg!(unix) && oldest.exists())
    {
        assert!(Instant::now() < deadline, "no eviction happened");
        submit_paced(&sink, batch(index));
        index += 1;
        thread::yield_now();
    }
    let stopped = spill.stop(WAIT);
    assert!(!stopped.stop_timed_out, "eviction stalled the worker");
    assert_eq!(stopped.write_errors, 0);
    #[cfg(unix)]
    {
        // POSIX unlink semantics: the name is gone at once, the open handle
        // keeps reading the complete, unchanged bytes.
        use std::io::Read;
        assert!(!oldest.exists());
        assert_eq!(stopped.delete_errors, 0);
        let mut bytes = Vec::new();
        held.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, held_len);
    }
    #[cfg(not(unix))]
    let _ = (&mut held, held_len);
    // Queries for the evicted range report an explicit gap, never an error.
    let page = spill
        .query(&SpillQuery {
            first_sequence: 0,
            last_sequence: 15,
            limit: 16,
            filter: None,
            cancel: None,
        })
        .unwrap();
    for sequence in 0..16 {
        assert!(
            page.rows.iter().any(|row| row.id.sequence == sequence)
                || covered(&page.gaps, sequence)
        );
    }
    // After the handle closes, clearing leaves no segment behind (on Windows
    // a delete that was pending behind the open handle is retried).
    drop(held);
    spill.clear(WAIT).unwrap();
    let deadline = Instant::now() + WAIT;
    while !pcapng_files(spill.directory()).is_empty() {
        assert!(Instant::now() < deadline, "segments linger");
        thread::sleep(Duration::from_millis(10));
    }
}
