//! DEV-030 failure-mode evidence for the Trace spill: storage-full injection
//! through the segment write seam, a real `/dev/full` device on Linux, and
//! leftovers of an interrupted (killed) process.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use super::{
    sweep_stale, sweep_stale_at, FileWrap, GapReason, SpillConfig, SpillQuery, TraceSpill,
    STALE_AGE,
};
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::pcapng::{PcapNgClock, PcapNgInterface},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

pub(super) const SOURCE: SourceId = SourceId::new(7);
pub(super) const DOMAIN: ClockDomainId = ClockDomainId::new(9);
pub(super) const WAIT: Duration = Duration::from_secs(10);
pub(super) const PER_BATCH: u64 = 8;
const CHILD_DIR: &str = "CANEXUS_SPILL_FAULT_CHILD_DIR";

pub(super) fn clock() -> PcapNgClock {
    PcapNgClock {
        domain: DOMAIN,
        resolution: TimestampResolution::new(125, 2).unwrap(),
        anchor_ticks: 0,
        anchor_unix_ns: 1_700_000_000_000_000_000,
    }
}

pub(super) fn config(directory: &Path) -> SpillConfig {
    SpillConfig {
        directory: directory.to_path_buf(),
        source: SOURCE,
        interfaces: vec![PcapNgInterface {
            source: SOURCE,
            channel: ChannelId::new(0),
            clock: clock(),
        }],
        quota_bytes: 1 << 20,
        segment_bytes: 8 * 1024,
        queue_batches: 64,
        max_page_rows: 256,
    }
}

pub(super) fn event(sequence: u64) -> Observed<CanFrame> {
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
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[sequence as u8, 0],
        )
        .unwrap(),
    }
}

fn batch(index: u64) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(PER_BATCH as usize, 1, 1).unwrap();
    let mut ingest = BoundedIngest::new(SOURCE, config);
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for offset in 0..PER_BATCH {
        ingest.push(event(index * PER_BATCH + offset)).unwrap();
    }
    receiver.recv_timeout(WAIT).unwrap()
}

pub(super) fn wait_until(mut condition: impl FnMut() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < WAIT, "condition not reached in time");
        thread::sleep(Duration::from_millis(1));
    }
}

pub(super) struct TempRoot(pub(super) PathBuf);

impl TempRoot {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "canexus-spill-fault-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn query_all(spill: &TraceSpill) -> (Vec<u64>, Vec<super::SpillGap>) {
    let page = spill
        .query(&SpillQuery {
            first_sequence: 0,
            last_sequence: u64::MAX,
            limit: 256,
            filter: None,
            cancel: None,
        })
        .unwrap();
    (
        page.rows.iter().map(|row| row.id.sequence).collect(),
        page.gaps,
    )
}

/// Output that fails with `StorageFull` while the switch is set.
struct Switched {
    inner: File,
    full: Arc<AtomicBool>,
}

impl Write for Switched {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.full.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.full.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.inner.flush()
    }
}

#[test]
fn storage_full_is_counted_gapped_nonblocking_and_recovers() {
    let root = TempRoot::new();
    let full = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&full);
    let wrap: FileWrap = Some(Arc::new(move |file| {
        Box::new(Switched {
            inner: file,
            full: Arc::clone(&switch),
        })
    }));
    let spill = TraceSpill::start_inner(config(&root.0), wrap).unwrap();
    let sink = spill.sink();

    for index in 0..3 {
        sink.submit(batch(index)).unwrap();
    }
    wait_until(|| spill.stats().written_batches == 3);

    // The volume fills: submissions still succeed immediately, the loss is
    // counted per batch and reported as an explicit gap.
    full.store(true, Ordering::SeqCst);
    for index in 3..8 {
        sink.submit(batch(index)).unwrap();
    }
    wait_until(|| spill.stats().failed_batches == 5);
    let outage = spill.stats();
    assert_eq!(outage.storage_full_errors, 5);
    assert_eq!(outage.write_errors, 5);
    assert_eq!(outage.failed_events, 5 * PER_BATCH);
    assert_eq!(outage.dropped_batches, 0);
    assert_eq!(outage.first_error, Some(io::ErrorKind::StorageFull));
    // Already written segments stay queryable during the outage.
    let (rows, gaps) = query_all(&spill);
    assert_eq!(rows, (0..3 * PER_BATCH).collect::<Vec<_>>());
    assert!(gaps.iter().all(|gap| gap.reason == GapReason::WriteFailed));

    // Space returns: the worker retries on its own with the next batch.
    full.store(false, Ordering::SeqCst);
    for index in 8..11 {
        sink.submit(batch(index)).unwrap();
    }
    wait_until(|| spill.stats().written_batches == 6);
    let (rows, gaps) = query_all(&spill);
    let expected: Vec<u64> = (0..3 * PER_BATCH)
        .chain(8 * PER_BATCH..11 * PER_BATCH)
        .collect();
    assert_eq!(rows, expected);
    for sequence in 3 * PER_BATCH..8 * PER_BATCH {
        assert!(
            gaps.iter().any(|gap| gap.reason == GapReason::WriteFailed
                && gap.first_sequence <= sequence
                && sequence <= gap.last_sequence),
            "sequence {sequence} not covered by a WriteFailed gap"
        );
    }
    let stats = spill.stop(WAIT);
    assert_eq!(stats.storage_full_errors, 5);
    assert_eq!(stats.failed_events, 5 * PER_BATCH);
}

#[cfg(target_os = "linux")]
#[test]
fn real_dev_full_reports_enospc_as_storage_full() {
    // /dev/full fails every write with ENOSPC and needs no privileges.
    if fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .is_err()
    {
        eprintln!("skipped: /dev/full not writable");
        return;
    }
    let root = TempRoot::new();
    let wrap: FileWrap = Some(Arc::new(|_file| {
        Box::new(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .expect("probed above"),
        )
    }));
    let spill = TraceSpill::start_inner(config(&root.0), wrap).unwrap();
    let sink = spill.sink();
    for index in 0..3 {
        sink.submit(batch(index)).unwrap();
    }
    wait_until(|| spill.stats().failed_batches == 3);
    let stats = spill.stats();
    assert_eq!(stats.storage_full_errors, 3);
    assert_eq!(stats.written_events, 0);
    assert_eq!(stats.first_error, Some(io::ErrorKind::StorageFull));
    let (rows, gaps) = query_all(&spill);
    assert!(rows.is_empty());
    assert!(!gaps.is_empty());
    // Failed segments leave no files behind.
    assert_eq!(fs::read_dir(spill.directory()).unwrap().count(), 0);
    spill.stop(WAIT);
}

#[test]
fn sweep_removes_only_exact_pattern_directories_and_respects_age() {
    let root = TempRoot::new();
    let backup = root.0.join("canexus-spill-backup");
    fs::create_dir(&backup).unwrap();
    fs::write(backup.join("canexus-spill-000000000000.pcapng"), b"x").unwrap();
    let stale = root.0.join("canexus-spill-1-abc-0");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("canexus-spill-000000000000.pcapng"), b"x").unwrap();
    let foreign = root.0.join("canexus-spill-2-abc-0");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("canexus-spill-000000000000.pcapng"), b"x").unwrap();
    fs::write(foreign.join("notes.txt"), b"keep").unwrap();
    let unrelated = root.0.join("other");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("canexus-spill-000000000000.pcapng"), b"x").unwrap();
    let loose = root.0.join("canexus-spill-000000000099.pcapng");
    fs::write(&loose, b"x").unwrap();

    // Younger than the threshold: nothing is touched.
    sweep_stale(&root.0, STALE_AGE);
    assert!(stale.exists() && foreign.exists() && unrelated.exists() && loose.exists());

    sweep_stale(&root.0, Duration::ZERO);
    assert!(!stale.exists());
    assert!(backup.exists());
    assert!(foreign.join("notes.txt").exists());
    assert!(unrelated.exists());
    assert!(loose.exists());
}

pub(super) struct ChildGuard(pub(super) Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "child process fixture invoked by the interruption test"]
fn spill_child_fixture() {
    let Some(cache) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let spill = TraceSpill::start(config(&cache)).unwrap();
    let sink = spill.sink();
    for index in 0..3 {
        sink.submit(batch(index)).unwrap();
    }
    wait_until(|| spill.stats().written_batches == 3);
    // Publish readiness only after the complete path is written and closed.
    // The parent may observe a newly created file before fs::write finishes.
    let pending = cache.join("ready.pending");
    fs::write(&pending, spill.directory().to_string_lossy().as_bytes()).unwrap();
    fs::rename(pending, cache.join("ready")).unwrap();
    // Stay alive without finalizing until the parent kills the process.
    loop {
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn killed_process_leftovers_are_never_read_and_are_swept_when_stale() {
    let root = TempRoot::new();
    let cache = root.0.join("cache");
    fs::create_dir(&cache).unwrap();
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "trace_spill::fault_tests::spill_child_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_DIR, &cache)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while !cache.join("ready").exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before writing"
        );
        assert!(started.elapsed() < WAIT, "child did not become ready");
        thread::sleep(Duration::from_millis(10));
    }
    let leftover = PathBuf::from(fs::read_to_string(cache.join("ready")).unwrap());
    assert!(!leftover.as_os_str().is_empty());
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    assert!(leftover.is_dir());
    assert!(fs::read_dir(&leftover).unwrap().count() > 0);

    // A new instance starts next to the leftovers, owns a different private
    // directory, serves none of the dead process' data and (being younger
    // than the stale threshold) leaves it alone.
    let spill = TraceSpill::start(config(&cache)).unwrap();
    assert_ne!(spill.directory(), leftover);
    let (rows, gaps) = query_all(&spill);
    assert!(rows.is_empty() && gaps.is_empty());
    assert_eq!(spill.stats().segments, 0);
    assert!(leftover.is_dir());

    // Once older than the threshold the leftover is swept, and only it.
    spill.stop(WAIT);
    sweep_stale(&cache, Duration::ZERO);
    assert!(!leftover.exists());
    assert!(cache.join("ready").exists());
}

#[test]
fn directory_with_recently_written_file_is_not_stale() {
    let root = TempRoot::new();
    let live = root.0.join("canexus-spill-1-abc-0");
    fs::create_dir(&live).unwrap();
    let segment = live.join("canexus-spill-000000000000.pcapng");
    fs::write(&segment, b"x").unwrap();
    thread::sleep(Duration::from_millis(400));
    // Appending to an open segment does not touch the directory mtime.
    fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap()
        .write_all(b"y")
        .unwrap();
    let threshold = Duration::from_millis(200);
    sweep_stale(&root.0, threshold);
    assert!(live.exists(), "recent file activity must keep the dir");
    thread::sleep(Duration::from_millis(400));
    sweep_stale(&root.0, threshold);
    assert!(!live.exists());
}

#[test]
fn open_appended_segment_keeps_directory_fresh_by_path_stat() {
    let root = TempRoot::new();
    let live = root.0.join("canexus-spill-1-abc-0");
    fs::create_dir(&live).unwrap();
    let segment = live.join("canexus-spill-000000000000.pcapng");
    // The handle stays open across the sweeps, like a live segment writer.
    let mut open = File::create(&segment).unwrap();
    open.write_all(b"x").unwrap();
    open.flush().unwrap();
    let now = std::time::SystemTime::now();
    sweep_stale_at(&root.0, Duration::from_secs(60), now);
    assert!(live.is_dir(), "fresh open segment must keep the directory");
    // Same files, clock moved past the threshold: now it is stale.
    sweep_stale_at(
        &root.0,
        Duration::from_secs(60),
        now + Duration::from_secs(120),
    );
    assert!(!live.exists());
    drop(open);
}

/// Fails exactly one write once armed, then works again (transient error).
struct FailOnce {
    inner: File,
    armed: Arc<AtomicBool>,
}

impl Write for FailOnce {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.armed.swap(false, Ordering::SeqCst) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[test]
fn failed_segment_is_cut_back_to_committed_length_despite_transient_failure() {
    let root = TempRoot::new();
    let armed = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&armed);
    let wrap: FileWrap = Some(Arc::new(move |file| {
        Box::new(FailOnce {
            inner: file,
            armed: Arc::clone(&switch),
        })
    }));
    let spill = TraceSpill::start_inner(config(&root.0), wrap).unwrap();
    let sink = spill.sink();
    for index in 0..3 {
        sink.submit(batch(index)).unwrap();
    }
    wait_until(|| spill.stats().written_batches == 3);
    armed.store(true, Ordering::SeqCst);
    sink.submit(batch(3)).unwrap();
    wait_until(|| spill.stats().failed_batches == 1);
    // The buffered bytes of the failed batch must not reach the file when the
    // writer is dropped, even though the device works again.
    // Failure counters are published before sealing the segment. Segment count
    // alone does not distinguish an active segment from a sealed one.
    wait_until(|| {
        let state = spill.shared.lock();
        state.segments.len() == 1 && state.segments[0].sealed
    });
    let committed = spill.stats().bytes;
    let files: Vec<_> = fs::read_dir(spill.directory()).unwrap().flatten().collect();
    assert_eq!(files.len(), 1);
    // Windows directory enumeration can return cached metadata. Query the
    // file handle after the worker has finished truncating and closed it.
    assert_eq!(
        File::open(files[0].path())
            .unwrap()
            .metadata()
            .unwrap()
            .len(),
        committed
    );
    let (rows, _) = query_all(&spill);
    assert_eq!(rows, (0..3 * PER_BATCH).collect::<Vec<_>>());
    spill.stop(WAIT);
}
