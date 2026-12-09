//! REQ-LOG-006 verification of the four Trace-history / file-logging modes.
//!
//! Every test uses an isolated cache directory and an isolated recording
//! directory under one temporary root, a fixture far larger than the RAM
//! retention limit, and an inventory of files, captured IDs and recorded IDs.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    mem::size_of,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface, PcapNgWriter,
        },
        reader::PcapNgReader,
        recovery::{inspect_run, RunState},
        Recorder, RecordingFailure, RecordingPhase, RecordingWriter,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, SequenceAnchor, TraceHistory},
    trace_spill::{
        GapReason, SpillConfig, SpillGap, SpillPhase, SpillQuery, SpillStats, SpilledPage,
        TraceSpill,
    },
    SourceId,
};

const SOURCE: SourceId = SourceId::new(7);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);
const WAIT: Duration = Duration::from_secs(10);
// Concurrent disk-heavy fixtures can take longer to drain and seal
// every segment on shared Windows CI runners. This is a correctness wait,
// not a throughput or production stop-latency target.
const DISK_DRAIN_WAIT: Duration = Duration::from_secs(60);
const IDS: [u32; 4] = [0x100, 0x200, 0x300, 0x400];
const BATCH_EVENTS: usize = 8;
const BATCHES: u64 = 400;
const RAM_BATCHES: usize = 4;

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

fn id_of(sequence: u64) -> u32 {
    IDS[(sequence % IDS.len() as u64) as usize]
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
            CanId::standard(id_of(sequence) as u16).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[sequence as u8, (sequence >> 8) as u8],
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
    receiver.recv_timeout(WAIT).unwrap()
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "canexus-storage-modes-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn cache(&self) -> PathBuf {
        self.0.join("cache")
    }

    fn recording(&self) -> PathBuf {
        self.0.join("recording")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn files(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
    files.sort();
    files
}

fn pcapng_files(directory: &Path) -> Vec<PathBuf> {
    files(directory)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "pcapng"))
        .collect()
}

/// Spill segments of all session subdirectories of the cache directory.
fn cache_pcapng(root: &TempRoot) -> Vec<PathBuf> {
    files(&root.cache())
        .into_iter()
        .flat_map(|path| {
            if path.is_dir() {
                pcapng_files(&path)
            } else {
                Vec::new()
            }
        })
        .collect()
}

/// Reads every observation of every finalized segment through the public
/// reader, as an independent consumer would.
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

fn ids(rows: &[Observed<CanFrame>]) -> BTreeSet<u32> {
    rows.iter().map(|row| row.value.id().raw()).collect()
}

fn history_limits() -> HistoryLimits {
    let batch_bytes = BATCH_EVENTS * size_of::<Observed<CanFrame>>();
    HistoryLimits::new(batch_bytes * RAM_BATCHES, RAM_BATCHES, 128).unwrap()
}

fn spill_config(root: &TempRoot, quota: u64) -> SpillConfig {
    SpillConfig {
        directory: root.cache(),
        source: SOURCE,
        interfaces: interfaces(),
        quota_bytes: quota,
        segment_bytes: 8 * 1024,
        queue_batches: 1024,
        max_page_rows: 256,
    }
}

fn recorder(root: &TempRoot, filter: CanRecordingFilter) -> RollingRecorder {
    RollingRecorder::start(RollingConfig {
        directory: root.recording(),
        interfaces: interfaces(),
        filter,
        rollover: RolloverPolicy {
            max_bytes: Some(16 * 1024),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(64 * 1024 + 512),
        queue_batches: 1024,
        max_events_per_batch: BATCH_EVENTS,
    })
    .unwrap()
}

fn drain_spill(spill: &TraceSpill) -> SpillStats {
    let stats = spill.stop(DISK_DRAIN_WAIT);
    assert!(!stats.stop_timed_out, "spill drain timed out: {stats:?}");
    assert_eq!(stats.phase, SpillPhase::Stopped, "{stats:?}");
    assert_eq!(stats.queued_batches, 0, "{stats:?}");
    stats
}

/// RAM history plus optional spill: the Trace data path under test.
struct Trace {
    history: TraceHistory<CanFrame>,
    spill: Option<TraceSpill>,
}

impl Trace {
    fn new(spill: Option<TraceSpill>) -> Self {
        let mut history = TraceHistory::new(SOURCE, history_limits());
        if let Some(spill) = &spill {
            history.set_eviction_sink(Some(spill.sink().into_eviction_sink()));
        }
        Self { history, spill }
    }

    fn append(&mut self, batch: &SharedBatch<CanFrame>) {
        self.history.append(batch.clone()).unwrap();
    }

    fn ram_rows(&self) -> Vec<Observed<CanFrame>> {
        self.history
            .sequence_page(SequenceAnchor::AtOrAfter(0), 128)
            .unwrap()
            .into_iter()
            .copied()
            .collect()
    }

    /// Pages the whole spilled range below the RAM window.
    fn spilled_rows(&self) -> (Vec<Observed<CanFrame>>, Vec<SpillGap>) {
        let spill = self.spill.as_ref().unwrap();
        let ram_oldest = self.history.oldest().unwrap().sequence;
        let mut rows = Vec::new();
        let mut gaps = Vec::new();
        let mut next = Some(0);
        while let Some(first) = next {
            if ram_oldest == 0 {
                break;
            }
            let page: SpilledPage = spill
                .query(&SpillQuery {
                    first_sequence: first,
                    last_sequence: ram_oldest - 1,
                    limit: 100,
                    filter: None,
                    cancel: None,
                })
                .unwrap();
            assert!(page.rows.len() <= 100);
            rows.extend(page.rows);
            gaps.extend(page.gaps);
            next = page.next_sequence.filter(|next| *next < ram_oldest);
        }
        gaps.sort_by_key(|gap| (gap.first_sequence, gap.last_sequence));
        gaps.dedup();
        (rows, gaps)
    }
}

fn all_batches() -> impl Iterator<Item = SharedBatch<CanFrame>> {
    (0..BATCHES).map(batch)
}

fn total_events() -> u64 {
    BATCHES * BATCH_EVENTS as u64
}

fn assert_contiguous(rows: &[Observed<CanFrame>], from: u64) {
    for (offset, row) in rows.iter().enumerate() {
        assert_eq!(row.id.sequence, from + offset as u64);
    }
}

#[test]
fn off_off_leaves_no_files_and_expires_old_events() {
    let root = TempRoot::new();
    let mut trace = Trace::new(None);
    for data in all_batches() {
        trace.append(&data);
    }
    let stats = trace.history.stats();
    assert_eq!(stats.admitted_events, total_events());
    assert!(stats.evicted_events > 0);
    assert_eq!(stats.retained_batches, RAM_BATCHES);
    assert!(files(&root.cache()).is_empty());
    assert!(files(&root.recording()).is_empty());
    assert!(files(&root.0).is_empty());
}

#[test]
fn on_off_spills_older_pages_and_writes_no_recording() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let mut trace = Trace::new(Some(spill));
    for data in all_batches() {
        trace.append(&data);
    }
    let evicted = trace.history.stats().evicted_events;
    assert!(evicted > 0);
    let stopped = drain_spill(trace.spill.as_ref().unwrap());
    assert_eq!(stopped.written_events, evicted);
    assert_eq!(stopped.dropped_batches + stopped.failed_batches, 0);
    assert!(stopped.segments > 1);
    assert!(stopped.bytes <= stopped.quota_bytes);

    // Inventory: spill files only; no recording directory exists.
    assert!(!cache_pcapng(&root).is_empty());
    assert!(files(&root.recording()).is_empty());
    assert!(!root.recording().exists());

    // Older pages are readable from spill; RAM + spill is the full capture.
    let (spilled, gaps) = trace.spilled_rows();
    assert!(gaps.is_empty());
    assert_eq!(spilled.len() as u64, evicted);
    assert_contiguous(&spilled, 0);
    let ram = trace.ram_rows();
    assert_contiguous(&ram, evicted);
    assert_eq!(ram.len() as u64 + evicted, total_events());
    let mut all = spilled;
    all.extend(ram);
    assert_eq!(ids(&all), IDS.into_iter().collect());
    for row in &all {
        assert_eq!(*row, event(row.id.sequence));
    }
}

#[test]
fn off_on_writes_only_the_recording_and_ram_keeps_recent_trace() {
    let root = TempRoot::new();
    let mut trace = Trace::new(None);
    let mut recorder = recorder(&root, CanRecordingFilter::default());
    for data in all_batches() {
        recorder.try_submit(data.clone()).unwrap();
        trace.append(&data);
    }
    let status = recorder.finish(DISK_DRAIN_WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete, "{status:?}");
    recorder.publish_completion().unwrap();

    assert!(!root.cache().exists());
    let recorded = read_recording(&root.recording());
    assert_eq!(recorded.len() as u64, total_events());
    assert_contiguous(&recorded, 0);
    assert_eq!(ids(&recorded), IDS.into_iter().collect());
    // Only recording segments and the completion marker exist.
    for path in files(&root.recording()) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("segment-") && name.ends_with(".pcapng")
                || name == "recording.complete"
                || name == "recording.complete.partial",
            "unexpected file {name}"
        );
    }
    let ram = trace.ram_rows();
    assert_eq!(ram.len(), RAM_BATCHES * BATCH_EVENTS);
    assert!(trace.history.stats().evicted_events > 0);
}

#[test]
fn on_on_recording_filter_does_not_filter_trace_and_cache_clear_keeps_recording() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let mut trace = Trace::new(Some(spill));
    let filter = CanRecordingFilter {
        id: Some(CanId::standard(0x100).unwrap()),
        ..CanRecordingFilter::default()
    };
    let mut recorder = recorder(&root, filter);

    // First half: both destinations active. Then the recorder is stopped
    // during capture while Trace spilling continues.
    let half = BATCHES / 2;
    for index in 0..half {
        let data = batch(index);
        recorder.try_submit(data.clone()).unwrap();
        trace.append(&data);
    }
    let status = recorder.finish(DISK_DRAIN_WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete, "{status:?}");
    recorder.publish_completion().unwrap();
    for index in half..BATCHES {
        trace.append(&batch(index));
    }

    // The recording holds only the selected ID and only the first half.
    let recorded = read_recording(&root.recording());
    assert_eq!(recorded.len() as u64, half * BATCH_EVENTS as u64 / 4);
    assert_eq!(ids(&recorded), BTreeSet::from([0x100]));
    assert!(recorded.iter().all(|row| row.id.sequence < half * 8));

    // The Trace (spill + RAM) still contains every other ID.
    let stopped = drain_spill(trace.spill.as_ref().unwrap());
    assert_eq!(stopped.written_events, trace.history.stats().evicted_events);
    let (spilled, gaps) = trace.spilled_rows();
    assert!(gaps.is_empty());
    let mut trace_rows = spilled;
    trace_rows.extend(trace.ram_rows());
    assert_eq!(trace_rows.len() as u64, total_events());
    assert_eq!(ids(&trace_rows), IDS.into_iter().collect());

    // Clearing the cache removes spill data only; the finalized recording
    // remains readable and unchanged.
    let recording_before = files(&root.recording());
    trace.spill.as_ref().unwrap().clear(WAIT).unwrap();
    assert!(cache_pcapng(&root).is_empty());
    assert_eq!(files(&root.recording()), recording_before);
    assert_eq!(read_recording(&root.recording()), recorded);
    let after = trace.spill.as_ref().unwrap().stats();
    assert_eq!((after.segments, after.bytes), (0, 0));
    // A cleared range is reported, not silently empty.
    let (spilled, gaps) = trace.spilled_rows();
    assert!(spilled.is_empty());
    assert!(gaps.iter().any(|gap| gap.reason == GapReason::Cleared));
}

#[test]
fn quota_eviction_is_bounded_and_reported_as_gaps() {
    let root = TempRoot::new();
    let quota = 32 * 1024;
    let spill = TraceSpill::start(spill_config(&root, quota)).unwrap();
    let mut trace = Trace::new(Some(spill));
    for data in all_batches() {
        trace.append(&data);
    }
    let evicted = trace.history.stats().evicted_events;
    let stats = drain_spill(trace.spill.as_ref().unwrap());
    assert!(stats.bytes <= quota);
    assert!(stats.quota_evicted_segments > 0);
    let on_disk: u64 = cache_pcapng(&root)
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum();
    assert!(on_disk <= quota + 8 * 1024, "disk bytes {on_disk}");

    let (rows, gaps) = trace.spilled_rows();
    assert!(!rows.is_empty() && (rows.len() as u64) < evicted);
    let quota_gap: Vec<_> = gaps
        .iter()
        .filter(|gap| matches!(gap.reason, GapReason::QuotaEvicted | GapReason::Merged))
        .collect();
    assert!(!quota_gap.is_empty());
    // Every evicted sequence is either served or inside a reported gap.
    let served: BTreeSet<u64> = rows.iter().map(|row| row.id.sequence).collect();
    for sequence in 0..evicted {
        let covered = gaps
            .iter()
            .any(|gap| gap.first_sequence <= sequence && sequence <= gap.last_sequence);
        assert!(served.contains(&sequence) || covered, "sequence {sequence}");
    }
    for row in &rows {
        assert_eq!(*row, event(row.id.sequence));
    }
}

#[test]
fn spill_destination_failure_is_counted_and_recording_is_unaffected() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    // The cache destination disappears before any segment can be created.
    let session = spill.directory().to_path_buf();
    fs::remove_dir_all(&session).unwrap();
    fs::write(&session, b"not a directory").unwrap();
    let mut trace = Trace::new(Some(spill));
    let mut recorder = recorder(&root, CanRecordingFilter::default());
    for data in all_batches() {
        recorder.try_submit(data.clone()).unwrap();
        trace.append(&data);
    }
    let status = recorder.finish(DISK_DRAIN_WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete, "{status:?}");
    recorder.publish_completion().unwrap();
    let stats = drain_spill(trace.spill.as_ref().unwrap());

    // Spill service reports its own failure; capture was never blocked.
    assert_eq!(stats.failed_events, trace.history.stats().evicted_events);
    assert!(stats.write_errors > 0);
    assert_eq!(stats.written_events, 0);
    assert!(stats.first_error.is_some());
    assert!(trace
        .spill
        .as_ref()
        .unwrap()
        .gaps()
        .iter()
        .all(|gap| matches!(gap.reason, GapReason::WriteFailed | GapReason::Merged)));
    // The recording is complete and exact.
    let recorded = read_recording(&root.recording());
    assert_eq!(recorded.len() as u64, total_events());
    assert_contiguous(&recorded, 0);
}

struct FailingWriter;

impl RecordingWriter<CanFrame> for FailingWriter {
    fn write_batch(&mut self, _batch: &SharedBatch<CanFrame>) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::StorageFull, "injected"))
    }

    fn finalize(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn recording_destination_failure_is_reported_and_spill_is_unaffected() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let mut trace = Trace::new(Some(spill));
    let mut failing = Recorder::start(FailingWriter, 1024, BATCH_EVENTS).unwrap();
    for data in all_batches() {
        // Admission may be refused once the failure is sticky; Trace goes on.
        let _ = failing.try_submit(data.clone());
        trace.append(&data);
    }
    let status = failing.finish(DISK_DRAIN_WAIT);
    assert_eq!(
        status.phase,
        RecordingPhase::Incomplete(RecordingFailure::Write(io::ErrorKind::StorageFull))
    );
    let evicted = trace.history.stats().evicted_events;
    let stats = drain_spill(trace.spill.as_ref().unwrap());
    assert_eq!(stats.written_events, evicted);
    assert_eq!((stats.write_errors, stats.failed_batches), (0, 0));
    let (rows, gaps) = trace.spilled_rows();
    assert!(gaps.is_empty());
    assert_eq!(rows.len() as u64, evicted);
    assert_contiguous(&rows, 0);
    assert!(files(&root.recording()).is_empty());
}

#[test]
fn full_queue_drops_without_blocking_and_reports_loss() {
    let root = TempRoot::new();
    let mut config = spill_config(&root, 4 << 20);
    config.queue_batches = 2;
    let spill = TraceSpill::start(config).unwrap();
    let sink = spill.sink();
    // The worker is held, so the queue fills deterministically.
    spill.set_paused(true);
    let mut accepted = 0_u64;
    let mut refused = 0_u64;
    for index in 0..BATCHES {
        match sink.submit(batch(index)) {
            Ok(()) => accepted += 1,
            Err(_) => refused += 1,
        }
    }
    assert_eq!((accepted, refused), (2, BATCHES - 2));
    let held = spill.stats();
    assert_eq!(held.queued_batches, 2);
    assert_eq!(
        held.queued_event_bytes,
        2 * BATCH_EVENTS as u64 * size_of::<Observed<CanFrame>>() as u64
    );
    spill.set_paused(false);
    let stats = drain_spill(&spill);
    assert_eq!(stats.queued_event_bytes, 0);
    assert_eq!(stats.dropped_batches, refused);
    assert_eq!(stats.written_batches, accepted);
    // Late submissions after stop are counted as stopped, not queued.
    assert!(sink.submit(batch(BATCHES)).is_err());
    assert!(spill
        .gaps()
        .iter()
        .any(|gap| gap.reason == GapReason::Stopped));
}

#[test]
fn headroom_trim_with_spill_sink_recovers_requested_headroom() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let config = IngestConfig::new(BATCH_EVENTS, 1, 1).unwrap();
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(batch_bytes * 8);
    let mut history = TraceHistory::new(SOURCE, HistoryLimits::new(1 << 20, 64, 128).unwrap());
    history.set_eviction_sink(Some(spill.sink().into_eviction_sink()));
    history.set_pressure_loss_sink(Some(spill.sink().into_pressure_sink()));
    for index in 0..6_u64 {
        let mut ingest = BoundedIngest::with_budget(SOURCE, config, budget.clone()).unwrap();
        let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
        ingest.start().unwrap();
        for offset in 0..BATCH_EVENTS as u64 {
            ingest.push(event(index * 8 + offset)).unwrap();
        }
        history
            .append(receiver.recv_timeout(WAIT).unwrap())
            .unwrap();
    }
    // Hold the spill worker: any batch handed to it would stay charged.
    spill.set_paused(true);
    let wanted = batch_bytes * 5;
    assert!(budget.available_bytes() < wanted);
    history
        .trim_for_headroom(&budget, wanted, NonZeroUsize::new(6).unwrap())
        .unwrap();
    assert!(budget.available_bytes() >= wanted);
    let stats = spill.stats();
    assert_eq!(stats.queued_batches, 0);
    assert!(stats.pressure_released_batches > 0);
    assert!(spill
        .gaps()
        .iter()
        .all(|gap| gap.reason == GapReason::MemoryPressure));
    spill.set_paused(false);
}

#[test]
fn clear_racing_with_worker_exit_completes() {
    for _ in 0..50 {
        let root = TempRoot::new();
        let spill = std::sync::Arc::new(TraceSpill::start(spill_config(&root, 4 << 20)).unwrap());
        let sink = spill.sink();
        for index in 0..4 {
            sink.submit(batch(index)).unwrap();
        }
        let stopper = {
            let spill = std::sync::Arc::clone(&spill);
            std::thread::spawn(move || {
                spill.stop(WAIT);
            })
        };
        spill.clear(WAIT).unwrap();
        stopper.join().unwrap();
        spill.clear(WAIT).unwrap();
        assert!(cache_pcapng(&root).is_empty());
    }
}

#[test]
fn two_instances_share_a_cache_directory_without_interference() {
    let root = TempRoot::new();
    let first = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let second = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    assert_ne!(first.directory(), second.directory());
    first.sink().submit(batch(0)).unwrap();
    drain_spill(&first);
    // Starting a third instance must not touch the others' files.
    let third = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let page = first
        .query(&SpillQuery {
            first_sequence: 0,
            last_sequence: 100,
            limit: 100,
            filter: None,
            cancel: None,
        })
        .unwrap();
    assert_eq!(page.rows.len(), BATCH_EVENTS);
    drop(third);
    drop(second);
    // Dropping an instance removes only its own session directory.
    // Worker-side removal is asynchronous; poll with a bound.
    let started = std::time::Instant::now();
    while files(&root.cache()).len() > 1 {
        assert!(started.elapsed() < WAIT);
        std::thread::yield_now();
    }
    assert_eq!(files(&root.cache()).len(), 1);
    assert!(first.directory().exists());
}

#[test]
fn invalid_input_is_rejected_and_foreign_cache_files_are_untouched() {
    let root = TempRoot::new();
    fs::create_dir_all(root.cache()).unwrap();
    let loose = root.cache().join("canexus-spill-000000000099.pcapng");
    fs::write(&loose, b"x").unwrap();
    fs::write(root.cache().join("notes.txt"), b"keep").unwrap();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    assert!(loose.exists());
    assert!(root.cache().join("notes.txt").exists());
    let sink = spill.sink();
    sink.submit(batch(5)).unwrap();
    // Not strictly increasing against the previous accepted batch.
    assert!(sink.submit(batch(2)).is_err());
    assert_eq!(spill.stats().rejected_batches, 1);
    let mut bad = spill_config(&root, 1024);
    bad.segment_bytes = 8 * 1024;
    assert!(TraceSpill::start(bad).is_err());
}

/// Accepts a fixed number of bytes, then reports a full volume.
struct FullAfter {
    remaining: usize,
}

impl io::Write for FullAfter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let count = bytes.len().min(self.remaining);
        self.remaining -= count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.remaining == 0 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }
}

#[test]
fn recording_storage_full_mid_stream_is_reported_and_spill_and_trace_continue() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let mut trace = Trace::new(Some(spill));
    // Room for the headers and a few packets only.
    let writer = PcapNgWriter::new(FullAfter { remaining: 600 }, &interfaces()).unwrap();
    let mut failing = Recorder::start(writer, 1024, BATCH_EVENTS).unwrap();
    for data in all_batches() {
        let _ = failing.try_submit(data.clone());
        trace.append(&data);
    }
    let status = failing.finish(DISK_DRAIN_WAIT);
    assert_eq!(
        status.phase,
        RecordingPhase::Incomplete(RecordingFailure::Write(io::ErrorKind::StorageFull))
    );
    let evicted = trace.history.stats().evicted_events;
    let stats = drain_spill(trace.spill.as_ref().unwrap());
    assert_eq!(stats.written_events, evicted);
    assert_eq!((stats.write_errors, stats.storage_full_errors), (0, 0));
    let (rows, gaps) = trace.spilled_rows();
    assert!(gaps.is_empty());
    assert_contiguous(&rows, 0);
    assert_eq!(
        trace.ram_rows().last().unwrap().id.sequence,
        total_events() - 1
    );
}

#[test]
fn rolling_recording_failure_after_closed_segment_keeps_it_intact() {
    let root = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&root, 4 << 20)).unwrap();
    let mut trace = Trace::new(Some(spill));
    let mut rolling = recorder(&root, CanRecordingFilter::default());
    // The second segment cannot be created: stands in for a full volume at
    // the segment boundary (the real ENOSPC kind is covered by `FullAfter`).
    fs::create_dir(
        root.recording()
            .join("segment-00000000000000000002.pcapng.partial"),
    )
    .unwrap();
    for data in all_batches() {
        // Admission may or may not already be refused; Trace goes on.
        let _ = rolling.try_submit(data.clone());
        trace.append(&data);
    }
    let status = rolling.finish(DISK_DRAIN_WAIT);
    assert!(matches!(status.phase, RecordingPhase::Incomplete(_)));
    let segment = rolling.segment_status();
    assert_eq!(segment.sealed_segments, 1);

    // Segment 1 is closed, complete and readable; no marker was published.
    let run = inspect_run(&root.recording(), &AtomicBool::new(false)).unwrap();
    assert_eq!(run.state, RunState::Incomplete);
    assert_eq!(run.sealed_segments, 1);
    assert_eq!(run.damaged_segments, 0);
    assert_eq!(run.sealed_packets, segment.sealed_events);
    assert!(!root.recording().join("recording.complete").exists());

    // Trace capture and its spill saw every event regardless.
    let evicted = trace.history.stats().evicted_events;
    let stats = drain_spill(trace.spill.as_ref().unwrap());
    assert_eq!((stats.written_events, stats.write_errors), (evicted, 0));
}

#[cfg(target_os = "linux")]
#[test]
fn real_dev_full_makes_pcapng_writer_report_storage_full() {
    let Ok(full) = fs::OpenOptions::new().write(true).open("/dev/full") else {
        eprintln!("skipped: /dev/full not writable");
        return;
    };
    let error = PcapNgWriter::new(full, &interfaces())
        .err()
        .expect("write must fail");
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
}

#[cfg(target_os = "linux")]
#[path = "support/full_volume.rs"]
mod full_volume;

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an isolated small mounted filesystem; run the qualification workflow"]
fn real_volume_pcapng_failure_preserves_sealed_segments_and_healthy_trace() {
    use full_volume::FullVolume;

    let volume = FullVolume::new();
    let healthy = TempRoot::new();
    let spill = TraceSpill::start(spill_config(&healthy, 4 << 20)).unwrap();
    let mut trace = Trace::new(Some(spill));
    let directory = volume.path().join("recording");
    let mut rolling = RollingRecorder::start(RollingConfig {
        directory: directory.clone(),
        interfaces: interfaces(),
        filter: CanRecordingFilter::default(),
        rollover: RolloverPolicy {
            max_bytes: Some(16 * 1024),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(64 * 1024 + 512),
        queue_batches: 1024,
        max_events_per_batch: BATCH_EVENTS,
    })
    .unwrap();
    let before = 64;
    for index in 0..before {
        let data = batch(index);
        rolling.try_submit(data.clone()).unwrap();
        trace.append(&data);
    }
    let deadline = std::time::Instant::now() + WAIT;
    while rolling.status().written_events < before * BATCH_EVENTS as u64 {
        assert_eq!(rolling.status().phase, RecordingPhase::Recording);
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(rolling.segment_status().sealed_segments > 0);
    let sealed = pcapng_files(&directory);
    let original = fs::read(&sealed[0]).unwrap();

    volume.fill();
    for index in before..BATCHES {
        let data = batch(index);
        let _ = rolling.try_submit(data.clone());
        trace.append(&data);
    }
    let status = rolling.finish(DISK_DRAIN_WAIT);
    assert_eq!(
        status.phase,
        RecordingPhase::Incomplete(RecordingFailure::Write(io::ErrorKind::StorageFull))
    );
    assert!(rolling.publish_completion().is_err());
    assert!(!directory.join("recording.complete").exists());
    assert_eq!(fs::read(&sealed[0]).unwrap(), original);
    assert!(!read_recording(&directory).is_empty());
    volume.release();

    let evicted = trace.history.stats().evicted_events;
    let stats = drain_spill(trace.spill.as_ref().unwrap());
    assert_eq!((stats.written_events, stats.write_errors), (evicted, 0));
    let (rows, gaps) = trace.spilled_rows();
    assert!(gaps.is_empty());
    assert_contiguous(&rows, 0);
    assert_eq!(
        trace.ram_rows().last().unwrap().id.sequence,
        total_events() - 1
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an isolated small mounted filesystem; run the qualification workflow"]
fn real_volume_cache_failure_recovers_without_interrupting_recording() {
    use full_volume::FullVolume;

    let volume = FullVolume::new();
    let healthy = TempRoot::new();
    let mut config = spill_config(&healthy, 4 << 20);
    config.directory = volume.path().join("cache");
    let spill = TraceSpill::start(config).unwrap();
    let mut trace = Trace::new(Some(spill));
    let mut rolling = recorder(&healthy, CanRecordingFilter::default());
    for index in 0..16 {
        let data = batch(index);
        rolling.try_submit(data.clone()).unwrap();
        trace.append(&data);
    }
    let spill = trace.spill.as_ref().unwrap();
    let evicted = trace.history.stats().evicted_events;
    let deadline = std::time::Instant::now() + WAIT;
    while spill.stats().written_events < evicted {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }

    volume.fill();
    for index in 16..128 {
        let data = batch(index);
        rolling.try_submit(data.clone()).unwrap();
        trace.append(&data);
    }
    let spill = trace.spill.as_ref().unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    let evicted = trace.history.stats().evicted_events;
    while spill.stats().written_events + spill.stats().failed_events < evicted {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let failed = spill.stats();
    assert!(failed.storage_full_errors > 0);
    assert!(failed.failed_events > 0);
    volume.release();

    for index in 128..BATCHES {
        let data = batch(index);
        rolling.try_submit(data.clone()).unwrap();
        trace.append(&data);
    }
    let status = rolling.finish(DISK_DRAIN_WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete, "{status:?}");
    rolling.publish_completion().unwrap();
    let recorded = read_recording(&healthy.recording());
    assert_eq!(recorded.len() as u64, total_events());
    assert_contiguous(&recorded, 0);
    let stats = drain_spill(trace.spill.as_ref().unwrap());
    assert!(stats.written_events > failed.written_events);
    assert!(stats.storage_full_errors >= failed.storage_full_errors);
    let (_, gaps) = trace.spilled_rows();
    assert!(gaps.iter().any(|gap| gap.reason == GapReason::WriteFailed));
    assert_eq!(
        trace.ram_rows().last().unwrap().id.sequence,
        total_events() - 1
    );
}

/// REQ-LOG-006: native MDF4 uses the same generation-scoped shared batches as
/// the RAM Trace and optional PCAPNG spill; no conversion or implicit logging.
#[test]
fn native_mdf4_four_storage_modes_preserve_independent_history_and_recording() {
    use canexus_core::{
        recording::mdf4::{
            inventory::{inspect_run, ReadMode, RunReader, RunState},
            rolling::{RollingMdf4Config, RollingMdf4Recorder},
            Mdf4RecordingConfig, Mdf4Route, MDF4_RECORDING_BUFFER_BYTES,
        },
        session::{CaptureSession, FlushClock, SessionConfig},
        time::correlation::ClockCalibration,
    };

    for (spill_on, logging_on) in [(false, false), (true, false), (false, true), (true, true)] {
        let root = TempRoot::new();
        let spill = spill_on.then(|| TraceSpill::start(spill_config(&root, 4 << 20)).unwrap());
        let mut trace = Trace::new(spill);
        let ingest = IngestConfig::new(BATCH_EVENTS, 8, 2).unwrap();
        let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(ingest).unwrap();
        // Small bounded capture pool, independent of the writer's staging.
        let budget = BatchBudget::new(batch_bytes * 32);
        let session = CaptureSession::start(
            SessionConfig {
                ingest,
                flush_after: Duration::from_millis(1),
                stop_grace: WAIT,
                clock: FlushClock::Manual,
            },
            budget.clone(),
            &[SOURCE],
        )
        .unwrap();
        let input = session.input();
        let generation = input.generation();
        let reference = generation.clock_epoch(DOMAIN);
        let display = session.subscribe(SOURCE, 4).unwrap();
        let recording = session.subscribe(SOURCE, 4).unwrap();
        let writer_budget = BatchBudget::new(MDF4_RECORDING_BUFFER_BYTES);
        let mut durable = logging_on.then(|| {
            RollingMdf4Recorder::start(RollingMdf4Config {
                recording: Mdf4RecordingConfig {
                    destination: root.recording(),
                    generation,
                    reference,
                    routes: vec![Mdf4Route {
                        source: SOURCE,
                        channel: ChannelId::new(0),
                        output_channel: ChannelId::new(0),
                        calibration: ClockCalibration {
                            source: reference,
                            source_resolution: clock().resolution,
                            reference,
                            anchor_tick: 0,
                            anchor_ns: 0,
                            rate: clock().resolution,
                            valid_ticks: 0..=u64::MAX,
                            uncertainty_ns: 0,
                        },
                    }],
                    filter: CanRecordingFilter {
                        id: spill_on.then(|| CanId::standard(0x100).unwrap()),
                        ..CanRecordingFilter::default()
                    },
                    buffer_budget: writer_budget.clone(),
                    queue_batches: 8,
                    max_events_per_batch: BATCH_EVENTS,
                },
                rollover: RolloverPolicy {
                    max_bytes: Some(32 * 1024),
                    max_duration: None,
                },
            })
            .unwrap()
        });
        let half = BATCHES / 2;
        for index in 0..BATCHES {
            for offset in 0..BATCH_EVENTS as u64 {
                input
                    .submit(generation, event(index * BATCH_EVENTS as u64 + offset))
                    .unwrap();
            }
            let shown = display.recv_timeout(WAIT).unwrap();
            let logged = recording.recv_timeout(WAIT).unwrap();
            assert!(shown.batch.shares_storage_with(&logged.batch));
            assert_eq!(shown.batch.len(), BATCH_EVENTS);
            trace.append(&shown.batch);
            if let Some(writer) = durable.as_mut().filter(|_| index < half) {
                writer.try_submit(logged).unwrap();
                let deadline = std::time::Instant::now() + WAIT;
                while writer.status().written_events < (index + 1) * BATCH_EVENTS as u64 {
                    assert_eq!(writer.status().phase, RecordingPhase::Recording);
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            // Drain the optional spill between batches; the fixture exceeds
            // the RAM history by two orders of magnitude, not the queue.
            if let Some(spill) = &trace.spill {
                let deadline = std::time::Instant::now() + WAIT;
                while spill.stats().written_events < trace.history.stats().evicted_events {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            if index + 1 == half {
                if let Some(writer) = durable.as_mut() {
                    let status = writer.finish(DISK_DRAIN_WAIT);
                    assert_eq!(status.phase, RecordingPhase::Complete, "{status:?}");
                    writer.publish_completion().unwrap();
                    assert_eq!(writer_budget.live_bytes(), 0);
                }
            }
        }
        let cancel = AtomicBool::new(false);
        let read_mdf4 = || {
            let report = inspect_run(root.recording().as_path(), &cancel).unwrap();
            assert_eq!(report.state, RunState::Committed);
            assert!(report.sealed_segments > 1);
            let mut reader =
                RunReader::open(&root.recording(), ReadMode::CommittedOnly, &cancel).unwrap();
            let mut rows = Vec::new();
            while let Some(row) = reader.next_frame(&cancel).unwrap() {
                rows.push(row);
            }
            rows
        };
        let recorded = if logging_on {
            let rows = read_mdf4();
            let expected: Vec<_> = (0..half * BATCH_EVENTS as u64)
                .map(event)
                .filter(|row| !spill_on || row.value.id().raw() == 0x100)
                .collect();
            assert_eq!(rows.len(), expected.len());
            for (row, expected) in rows.iter().zip(expected) {
                assert_eq!(row.value, expected.value);
                assert_eq!(row.direction, expected.direction);
                assert_eq!(row.channel, expected.channel);
                assert_eq!(row.timestamp.elapsed_ns(), expected.timestamp.elapsed_ns());
            }
            Some(rows)
        } else {
            assert!(!root.recording().exists());
            None
        };
        assert_eq!(trace.history.stats().admitted_events, total_events());
        assert_eq!(trace.history.stats().retained_batches, RAM_BATCHES);
        let ram = trace.ram_rows();
        assert_contiguous(&ram, total_events() - ram.len() as u64);
        if let Some(spill) = &trace.spill {
            let stats = drain_spill(spill);
            assert_eq!(stats.written_events, trace.history.stats().evicted_events);
            assert_eq!(stats.dropped_events + stats.failed_events, 0);
            let (mut rows, gaps) = trace.spilled_rows();
            assert!(gaps.is_empty());
            rows.extend(ram);
            assert_eq!(rows.len() as u64, total_events());
            assert_contiguous(&rows, 0);
            assert_eq!(ids(&rows), IDS.into_iter().collect());
            spill.clear(WAIT).unwrap();
            assert!(cache_pcapng(&root).is_empty());
            if let Some(recorded) = &recorded {
                assert_eq!(read_mdf4(), *recorded);
            }
        } else {
            assert!(!root.cache().exists());
        }
        if !spill_on && !logging_on {
            assert!(files(&root.0).is_empty());
        }
        assert!(budget.peak_bytes() <= batch_bytes * 32);
        assert!(writer_budget.peak_bytes() <= MDF4_RECORDING_BUFFER_BYTES);
        drop(trace);
        drop(display);
        drop(recording);
        session.stop();
        assert_eq!(budget.live_bytes(), 0);
    }
}
