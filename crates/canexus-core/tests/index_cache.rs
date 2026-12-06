//! Persisted index cache tests: round trip, stale policy, hostile caches.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        index_cache::{
            cache_file_path, load_file_index, load_or_rebuild_file, load_or_rebuild_set,
            load_set_index, CacheError, CacheLookup, IndexOrigin, RebuildError, RebuildReason,
            StaleReason, CACHE_VERSION, FINGERPRINT_BYTES,
        },
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface, PcapNgWriter,
        },
        reader::{
            build_index, CancelToken, FileSource, IndexConfig, IndexError, PcapNgReader,
            ReaderLimits,
        },
        replay::FrameSource,
        segments::{SegmentReader, SegmentSet, SetError},
        RecordingPhase, RecordingWriter,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(7);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);
const ANCHOR: u64 = 1_700_000_000_000_000_000;
const STEP_NS: u64 = 1_000;
const WAIT: Duration = Duration::from_secs(5);

fn resolution() -> TimestampResolution {
    TimestampResolution::new(1, 1).unwrap()
}

fn interfaces() -> [PcapNgInterface; 2] {
    [0, 1].map(|channel| PcapNgInterface {
        source: SOURCE,
        channel: ChannelId::new(channel),
        clock: PcapNgClock {
            domain: DOMAIN,
            resolution: resolution(),
            anchor_ticks: 0,
            anchor_unix_ns: ANCHOR,
        },
    })
}

/// Frame `i` has timeline `ANCHOR + i * STEP_NS`.
fn frame(i: u64) -> Observed<CanFrame> {
    let fd = i % 3 == 2;
    let (flags, dlc, payload): (CanFrameFlags, u8, Vec<u8>) = if fd {
        let flags = CanFrameFlags {
            bit_rate_switch: i.is_multiple_of(2),
            error_state_indicator: i.is_multiple_of(4),
            ..CanFrameFlags::FD
        };
        (
            flags,
            9,
            (0..12).map(|b| (i as u8).wrapping_add(b)).collect(),
        )
    } else if i.is_multiple_of(5) {
        (
            CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            },
            4,
            Vec::new(),
        )
    } else {
        (CanFrameFlags::CLASSIC, 3, vec![i as u8, 2, 3])
    };
    let id = if i.is_multiple_of(2) {
        CanId::extended(0x1234_5000 + i as u32).unwrap()
    } else {
        CanId::standard(0x100 + (i as u16 % 0x100)).unwrap()
    };
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence: 1000 + i,
        },
        channel: ChannelId::new((i % 2) as u32),
        timestamp: EventTimestamp::new(
            i * STEP_NS,
            DOMAIN,
            resolution(),
            TimestampOrigin::Hardware,
            TimestampQuality::Synchronized,
        ),
        direction: if i % 4 < 2 {
            EventDirection::Rx
        } else {
            EventDirection::Tx
        },
        value: CanFrame::new(id, flags, dlc, &payload).unwrap(),
    }
}

fn frames(count: u64) -> Vec<Observed<CanFrame>> {
    (0..count).map(frame).collect()
}

fn batch(events: &[Observed<CanFrame>]) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(events.len(), 1, 1).unwrap();
    let budget = BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config).unwrap());
    let mut ingest = BoundedIngest::with_budget(events[0].id.source, config, budget).unwrap();
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for &event in events {
        ingest.push(event).unwrap();
    }
    receiver.recv_timeout(WAIT).unwrap()
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture(count: u64) -> Vec<u8> {
    let sink = Sink::default();
    let mut writer = PcapNgWriter::new(sink.clone(), &interfaces()).unwrap();
    writer.write_batch(&batch(&frames(count))).unwrap();
    writer.finalize().unwrap();
    let bytes = sink.0.lock().unwrap().clone();
    bytes
}

fn rolling_config(directory: PathBuf, max_bytes: u64) -> RollingConfig {
    RollingConfig {
        directory,
        interfaces: interfaces().to_vec(),
        filter: CanRecordingFilter::default(),
        rollover: RolloverPolicy {
            max_bytes: Some(max_bytes),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(64 * 1024 + 512),
        queue_batches: 16,
        max_events_per_batch: 8,
    }
}

/// Records `count` frames into several segments and publishes the marker.
fn record_segments(root: &Path, count: u64) -> PathBuf {
    // Segment limit: headers plus roughly thirteen of the largest packets.
    let reference = capture(count.min(12));
    let starts = block_starts(&reference);
    let headers = starts[3];
    let largest = starts[3..].windows(2).map(|w| w[1] - w[0]).max().unwrap();
    let limit = (headers + 13 * largest) as u64;
    let mut recorder = RollingRecorder::start(rolling_config(root.join("rec"), limit)).unwrap();
    let all = frames(count);
    for chunk in all.chunks(8) {
        recorder.try_submit(batch(chunk)).unwrap();
    }
    recorder.request_finish();
    let status = recorder.finish(WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    recorder.directory().to_path_buf()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "canexus-reader-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("temporary directory: {e}"),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

/// Start offsets of every block, using only raw little-endian framing.
fn block_starts(bytes: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        starts.push(at);
        at += le32(&bytes[at + 4..]) as usize;
    }
    starts
}

fn capture_file(dir: &Path, name: &str, count: u64) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, capture(count)).unwrap();
    path
}

const CONFIG: IndexConfig = IndexConfig {
    stride: 3,
    max_entries: 8,
    max_tables: 4,
};

struct Dirs {
    _temp: TempDir,
    data: PathBuf,
    cache: PathBuf,
}

fn dirs() -> Dirs {
    let temp = TempDir::new();
    let data = temp.0.join("data");
    let cache = temp.0.join("cache");
    fs::create_dir(&data).unwrap();
    Dirs {
        data,
        cache,
        _temp: temp,
    }
}

fn load(d: &Dirs, path: &Path) -> CacheLookup<canexus_core::recording::reader::FileIndex> {
    load_file_index(&d.cache, path, CONFIG, ReaderLimits::default()).unwrap()
}

fn rebuild(
    d: &Dirs,
    path: &Path,
) -> canexus_core::recording::index_cache::Loaded<canexus_core::recording::reader::FileIndex> {
    load_or_rebuild_file(
        &d.cache,
        path,
        CONFIG,
        ReaderLimits::default(),
        &CancelToken::new(),
    )
    .unwrap()
}

fn set_mtime(path: &Path, time: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn cache_files(d: &Dirs) -> Vec<PathBuf> {
    match fs::read_dir(&d.cache) {
        Ok(read) => read.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn file_round_trip_hit_and_cache_stays_out_of_data_dir() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 100);
    assert_eq!(load(&d, &path), CacheLookup::Miss);
    let first = rebuild(&d, &path);
    assert_eq!(first.origin, IndexOrigin::Rebuilt(RebuildReason::Missing));
    assert_eq!(first.save_error, None);
    assert_eq!(fs::read_dir(&d.data).unwrap().count(), 1);
    let cache_path = cache_file_path(&d.cache, &path, false).unwrap();
    assert!(cache_path.exists());
    assert_eq!(cache_files(&d).len(), 1);

    let second = rebuild(&d, &path);
    assert_eq!(second.origin, IndexOrigin::Cache);
    assert_eq!(second.index, first.index);
    assert_eq!(load(&d, &path), CacheLookup::Hit(first.index));
}

#[test]
fn stale_on_append_truncate_mtime_and_content_changes() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 3000);
    let original = fs::read(&path).unwrap();
    assert!(original.len() > 2 * FINGERPRINT_BYTES);
    rebuild(&d, &path);
    let stamp = mtime(&path);

    // Append (length changes), restoring mtime so only length differs.
    let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(&[0; 4]).unwrap();
    drop(f);
    set_mtime(&path, stamp);
    assert_eq!(load(&d, &path), CacheLookup::Stale(StaleReason::Length));

    // Truncate.
    fs::write(&path, &original[..original.len() - 8]).unwrap();
    set_mtime(&path, stamp);
    assert_eq!(load(&d, &path), CacheLookup::Stale(StaleReason::Length));

    // Same bytes, different mtime.
    fs::write(&path, &original).unwrap();
    set_mtime(&path, stamp + Duration::from_secs(5));
    assert_eq!(
        load(&d, &path),
        CacheLookup::Stale(StaleReason::ModifiedTime)
    );

    // Same bytes, same mtime: valid again after identical content restored.
    set_mtime(&path, stamp);
    assert!(matches!(load(&d, &path), CacheLookup::Hit(_)));

    // Same length and mtime, changed head and tail bytes.
    let mut head = original.clone();
    head[20] ^= 0xff;
    fs::write(&path, &head).unwrap();
    set_mtime(&path, stamp);
    assert_eq!(
        load(&d, &path),
        CacheLookup::Stale(StaleReason::HeadFingerprint)
    );
    let mut tail = original.clone();
    let last = tail.len() - 1;
    tail[last] ^= 0xff;
    fs::write(&path, &tail).unwrap();
    set_mtime(&path, stamp);
    assert_eq!(
        load(&d, &path),
        CacheLookup::Stale(StaleReason::TailFingerprint)
    );

    // Different config.
    fs::write(&path, &original).unwrap();
    set_mtime(&path, stamp);
    let other = IndexConfig {
        stride: 5,
        ..CONFIG
    };
    assert_eq!(
        load_file_index(&d.cache, &path, other, ReaderLimits::default()).unwrap(),
        CacheLookup::Stale(StaleReason::ConfigMismatch)
    );

    // A stale cache is rebuilt and replaced.
    fs::write(&path, &head).unwrap();
    set_mtime(&path, stamp);
    let rebuilt = rebuild(&d, &path);
    assert_eq!(
        rebuilt.origin,
        IndexOrigin::Rebuilt(RebuildReason::Stale(StaleReason::HeadFingerprint))
    );
    assert_eq!(cache_files(&d).len(), 1);
}

fn cache_bytes(d: &Dirs, path: &Path) -> (PathBuf, Vec<u8>) {
    rebuild(d, path);
    let cache = cache_file_path(&d.cache, path, false).unwrap();
    let bytes = fs::read(&cache).unwrap();
    (cache, bytes)
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Recomputes the trailing checksum so the decoder's field checks run.
fn reseal(mut bytes: Vec<u8>) -> Vec<u8> {
    let body = bytes.len() - 8;
    let sum = fnv(&bytes[..body]).to_le_bytes();
    bytes[body..].copy_from_slice(&sum);
    bytes
}

#[test]
fn corrupt_truncated_and_newer_version_caches_are_misses() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 100);
    let (cache, good) = cache_bytes(&d, &path);

    let invalid = |d: &Dirs, bytes: &[u8], want: CacheError| {
        fs::write(cache_file_path(&d.cache, &path, false).unwrap(), bytes).unwrap();
        assert_eq!(load(d, &path), CacheLookup::Invalid(want));
    };
    invalid(&d, &[], CacheError::Truncated);
    invalid(&d, &good[..good.len() / 2], CacheError::Corrupt);
    invalid(&d, &good[..10], CacheError::Truncated);
    let mut bad_magic = good.clone();
    bad_magic[0] ^= 1;
    invalid(&d, &bad_magic, CacheError::BadMagic);
    let mut newer = good.clone();
    newer[8..12].copy_from_slice(&(CACHE_VERSION + 1).to_le_bytes());
    invalid(
        &d,
        &newer,
        CacheError::UnsupportedVersion(CACHE_VERSION + 1),
    );
    let mut flipped = good.clone();
    flipped[good.len() / 2] ^= 0x40;
    invalid(&d, &flipped, CacheError::Corrupt);
    let mut trailing = good.clone();
    trailing.splice(good.len() - 8..good.len() - 8, [0_u8; 3]);
    invalid(&d, &reseal(trailing), CacheError::Corrupt);

    // Each invalid cache is replaced by a rebuild.
    fs::write(&cache, &newer).unwrap();
    let again = rebuild(&d, &path);
    assert_eq!(
        again.origin,
        IndexOrigin::Rebuilt(RebuildReason::Invalid(CacheError::UnsupportedVersion(
            CACHE_VERSION + 1
        )))
    );
    assert!(matches!(load(&d, &path), CacheLookup::Hit(_)));
}

#[test]
fn hostile_mutations_never_panic_and_hits_stay_bounded() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 100);
    let (cache, good) = cache_bytes(&d, &path);
    let fresh = match load(&d, &path) {
        CacheLookup::Hit(index) => index,
        other => panic!("{other:?}"),
    };
    let mut hits = 0;
    for at in 0..good.len() - 8 {
        for value in [0x00_u8, 0xff, 0x7f, 0x01] {
            let mut bytes = good.clone();
            bytes[at] = value;
            fs::write(&cache, reseal(bytes)).unwrap();
            if let CacheLookup::Hit(index) = load(&d, &path) {
                assert!(index.entries.len() <= CONFIG.max_entries);
                assert!(index.tables.len() <= CONFIG.max_tables);
                hits += 1;
            }
        }
    }
    // Value-only payload fields (timelines, counters) may still decode.
    let _ = hits;
    // Without resealing, the checksum rejects every single-byte change.
    for at in 0..good.len() {
        let mut bytes = good.clone();
        bytes[at] ^= 0x55;
        fs::write(&cache, bytes).unwrap();
        assert!(!matches!(load(&d, &path), CacheLookup::Hit(_)), "{at}");
    }
    // Huge declared counts are rejected before allocation.
    let mut huge = good.clone();
    let key_len = u32::from_le_bytes(good[13..17].try_into().unwrap()) as usize;
    let files_at = 17 + key_len + 24;
    huge[files_at..files_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    fs::write(&cache, reseal(huge)).unwrap();
    assert!(matches!(load(&d, &path), CacheLookup::Invalid(_)));
    // Directory in place of the cache file is an invalid cache, not a panic.
    fs::remove_file(&cache).unwrap();
    fs::create_dir(&cache).unwrap();
    assert!(matches!(
        load(&d, &path),
        CacheLookup::Invalid(CacheError::Io(_))
    ));
    drop(fresh);
}

#[test]
fn cancelled_rebuild_leaves_no_cache_file() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 100);
    let token = CancelToken::new();
    token.cancel();
    let error =
        load_or_rebuild_file(&d.cache, &path, CONFIG, ReaderLimits::default(), &token).unwrap_err();
    assert_eq!(error, RebuildError::Index(IndexError::Cancelled));
    assert!(cache_files(&d).is_empty());
}

#[test]
fn save_failure_is_reported_and_non_fatal() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 50);
    // The cache directory path is a regular file: saving must fail softly.
    let blocker = d.data.join("not-a-dir");
    fs::write(&blocker, b"x").unwrap();
    let loaded = load_or_rebuild_file(
        &blocker,
        &path,
        CONFIG,
        ReaderLimits::default(),
        &CancelToken::new(),
    )
    .unwrap();
    assert!(loaded.save_error.is_some());
    assert_eq!(loaded.index.frames, 50);
}

#[test]
fn seeks_through_loaded_index_match_fresh_index() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 100);
    let fresh = rebuild(&d, &path);
    let cached = rebuild(&d, &path);
    assert_eq!(cached.origin, IndexOrigin::Cache);
    let open = |index| {
        let file = io::BufReader::new(File::open(&path).unwrap());
        FileSource::new(PcapNgReader::new(file), index)
    };
    let (mut a, mut b) = (open(fresh.index), open(cached.index));
    for target in [
        0,
        ANCHOR,
        ANCHOR + 37 * STEP_NS,
        ANCHOR + 37 * STEP_NS + 1,
        ANCHOR + 99 * STEP_NS,
        u64::MAX,
    ] {
        a.seek_to_time(target).unwrap();
        b.seek_to_time(target).unwrap();
        for _ in 0..5 {
            assert_eq!(a.next_frame().unwrap(), b.next_frame().unwrap(), "{target}");
        }
    }
    // Indexes built without cache agree too.
    let mut reader = PcapNgReader::new(io::Cursor::new(capture(100)));
    let plain = build_index(&mut reader, CONFIG, a.index().file_len, &CancelToken::new()).unwrap();
    assert_eq!(&plain, a.index());
}

#[test]
fn segment_set_round_trip_stale_and_seek_equivalence() {
    let d = dirs();
    let directory = record_segments(&d.data, 40);
    let set = SegmentSet::open(&directory).unwrap();
    assert!(set.segments().len() >= 3);
    let limits = ReaderLimits::default();
    let token = CancelToken::new();
    assert_eq!(
        load_set_index(&d.cache, &directory, &set, CONFIG, limits).unwrap(),
        CacheLookup::Miss
    );
    let first = load_or_rebuild_set(&d.cache, &directory, &set, CONFIG, limits, &token).unwrap();
    assert_eq!(first.origin, IndexOrigin::Rebuilt(RebuildReason::Missing));
    assert_eq!(first.save_error, None);
    let second = load_or_rebuild_set(&d.cache, &directory, &set, CONFIG, limits, &token).unwrap();
    assert_eq!(second.origin, IndexOrigin::Cache);
    assert_eq!(second.index, first.index);

    let mut a = SegmentReader::new(&set, first.index.clone(), limits).unwrap();
    let mut b = SegmentReader::new(&set, second.index.clone(), limits).unwrap();
    let second_first = first.index.files[1].bounds.unwrap().0;
    for target in [
        0,
        second_first - 1,
        second_first,
        ANCHOR + 17 * STEP_NS,
        u64::MAX,
    ] {
        a.seek_to_time(target).unwrap();
        b.seek_to_time(target).unwrap();
        for _ in 0..4 {
            assert_eq!(a.next_frame().unwrap(), b.next_frame().unwrap());
        }
    }

    // Tail change in the last segment (same length and mtime) is stale.
    let victim = set.segments().last().unwrap().path.clone();
    let stamp = mtime(&victim);
    let mut bytes = fs::read(&victim).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&victim, &bytes).unwrap();
    set_mtime(&victim, stamp);
    // The small segment is fully covered by both fingerprints; head wins.
    assert!(matches!(
        load_set_index(&d.cache, &directory, &set, CONFIG, limits).unwrap(),
        CacheLookup::Stale(StaleReason::HeadFingerprint | StaleReason::TailFingerprint)
    ));
    // A segment removed changes the file count.
    fs::remove_file(&victim).unwrap();
    let rescan = SegmentSet::open(&directory).unwrap();
    assert_eq!(
        load_set_index(&d.cache, &directory, &rescan, CONFIG, limits).unwrap(),
        CacheLookup::Stale(StaleReason::FileCount)
    );
    // The in-memory staleness check still rejects the old index.
    assert!(matches!(
        SegmentReader::new(&rescan, first.index, limits),
        Err(SetError::StaleIndex)
    ));
}

/// Offset of the payload in a cache file with `files` identities.
fn payload_start(bytes: &[u8], files: usize) -> usize {
    let key_len = u32::from_le_bytes(bytes[13..17].try_into().unwrap()) as usize;
    17 + key_len + 24 + 4 + 45 * files
}

#[test]
fn semantically_inconsistent_file_payloads_are_invalid() {
    let d = dirs();
    let path = capture_file(&d.data, "a.pcapng", 100);
    let (cache, good) = cache_bytes(&d, &path);
    let p = payload_start(&good, 1);
    // Layout: frames(8) bounds(1+16) flags(1) invalid(8) file_len(8)
    // stride(8) count(4), then 28-byte entries (ordinal, time, offset, table).
    let file_len_at = p + 34;
    let entry = |n: usize| p + 54 + 28 * n;
    assert!(good[p + 25] & 1 == 1, "fixture index is ordered");

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("file_len", {
            let mut b = good.clone();
            b[file_len_at] ^= 1;
            b
        }),
        ("offset beyond file", {
            let mut b = good.clone();
            b[entry(1) + 16..entry(1) + 24].copy_from_slice(&u64::MAX.to_le_bytes());
            b
        }),
        ("offset not increasing", {
            let mut b = good.clone();
            let first = b[entry(0) + 16..entry(0) + 24].to_vec();
            b[entry(1) + 16..entry(1) + 24].copy_from_slice(&first);
            b
        }),
        ("timeline decreasing while ordered", {
            let mut b = good.clone();
            b[entry(2) + 8..entry(2) + 16].copy_from_slice(&0_u64.to_le_bytes());
            b
        }),
    ];
    for (name, bytes) in cases {
        fs::write(&cache, reseal(bytes)).unwrap();
        assert_eq!(
            load(&d, &path),
            CacheLookup::Invalid(CacheError::Corrupt),
            "{name}"
        );
    }
    fs::write(&cache, &good).unwrap();
    assert!(matches!(load(&d, &path), CacheLookup::Hit(_)));
}

#[test]
fn semantically_inconsistent_set_payloads_are_invalid() {
    let d = dirs();
    let directory = record_segments(&d.data, 40);
    let set = SegmentSet::open(&directory).unwrap();
    let limits = ReaderLimits::default();
    let loaded = load_or_rebuild_set(
        &d.cache,
        &directory,
        &set,
        CONFIG,
        limits,
        &CancelToken::new(),
    )
    .unwrap();
    let cache = cache_file_path(&d.cache, &directory, true).unwrap();
    let good = fs::read(&cache).unwrap();
    let files = set.segments().len();
    let p = payload_start(&good, files);
    assert!(loaded.index.bounds.is_some() && loaded.index.truncated.is_empty());
    let check = |bytes: Vec<u8>, name: &str| {
        fs::write(&cache, reseal(bytes)).unwrap();
        let found = load_set_index(&d.cache, &directory, &set, CONFIG, limits).unwrap();
        assert_eq!(found, CacheLookup::Invalid(CacheError::Corrupt), "{name}");
    };
    let mut frames = good.clone();
    frames[p] ^= 1;
    check(frames, "frames differ from per-file sum");
    // frames(8) bounds(17) ordered(1), then the truncated count.
    let mut foreign = good.clone();
    foreign[p + 26..p + 30].copy_from_slice(&1_u32.to_le_bytes());
    foreign.splice(p + 30..p + 30, 99_999_u64.to_le_bytes());
    check(foreign, "truncated number not in the set");
}
