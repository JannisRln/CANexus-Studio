//! Deterministic virtual replay engine tests (explicit time, no threads).

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    recording::{
        reader::{CancelToken, IndexConfig, ReadError, ReadErrorKind, ReaderLimits, RecordedFrame},
        replay::{FrameSource, ReplayEngine, ReplayError, ReplayState, Speed},
        segments::{SegmentReader, SegmentSet},
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const MS: u64 = 1_000_000;

fn at(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn frame_at(timeline_ns: u64, n: u64) -> RecordedFrame {
    let id = CanId::standard((n % 0x7ff) as u16).unwrap();
    RecordedFrame {
        observed: Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: n,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                timeline_ns,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Host,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(id, CanFrameFlags::CLASSIC, 1, &[n as u8]).unwrap(),
        },
        original_provenance: None,
        timeline_ns,
        offset: n,
    }
}

/// In-memory source with an optional injected error at one position.
struct VecSource {
    frames: Vec<RecordedFrame>,
    next: usize,
    known_bounds: bool,
    fail_at: Option<(usize, ReadError)>,
}

impl VecSource {
    fn new(timelines_ms: &[u64]) -> Self {
        let frames = timelines_ms
            .iter()
            .enumerate()
            .map(|(n, ms)| frame_at(ms * MS, n as u64))
            .collect();
        Self {
            frames,
            next: 0,
            known_bounds: true,
            fail_at: None,
        }
    }
}

impl FrameSource for VecSource {
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        if let Some((position, error)) = self.fail_at {
            if position == self.next {
                self.fail_at = None;
                if !error.is_fatal() {
                    self.next += 1;
                }
                return Err(error);
            }
        }
        let frame = self.frames.get(self.next).copied();
        self.next += usize::from(frame.is_some());
        Ok(frame)
    }

    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
        self.next = self.frames.partition_point(|f| f.timeline_ns < timeline_ns);
        Ok(())
    }

    fn bounds(&self) -> Option<(u64, u64)> {
        if !self.known_bounds {
            return None;
        }
        Some((
            self.frames.first()?.timeline_ns,
            self.frames.last()?.timeline_ns,
        ))
    }
}

fn poll(engine: &mut ReplayEngine<VecSource>, now: Duration) -> Vec<u64> {
    let mut out = Vec::new();
    engine.poll(now, &mut out).unwrap();
    out.iter().map(|f| f.observed.id.sequence).collect()
}

fn engine(timelines_ms: &[u64], batch: usize) -> ReplayEngine<VecSource> {
    ReplayEngine::new(VecSource::new(timelines_ms), batch).unwrap()
}

#[test]
fn real_time_playback_emits_frames_when_due() {
    // Absolute timeline starts at 1000 ms; wall clock starts at 50 ms.
    let mut e = engine(&[1000, 1010, 1010, 1030], 16);
    assert_eq!(e.state(), ReplayState::Paused);
    assert_eq!(poll(&mut e, at(50)), Vec::<u64>::new());
    e.play(at(50)).unwrap();
    assert_eq!(poll(&mut e, at(50)), vec![0]);
    assert_eq!(poll(&mut e, at(59)), Vec::<u64>::new());
    assert_eq!(poll(&mut e, at(60)), vec![1, 2]);
    assert_eq!(e.position(at(70)), 1020 * MS);
    let mut out = Vec::new();
    let status = e.poll(at(70), &mut out).unwrap();
    assert_eq!(status.next_due_in, Some(at(10)));
    assert_eq!(poll(&mut e, at(80)), vec![3]);
    let mut out = Vec::new();
    let status = e.poll(at(80), &mut out).unwrap();
    assert_eq!(status.state, ReplayState::Finished);
    assert_eq!(status.next_due_in, None);
    // Position never exceeds the recording end.
    assert_eq!(e.position(at(10_000)), 1030 * MS);
    assert_eq!(e.emitted(), 4);
}

#[test]
fn pause_and_resume_do_not_skip_or_burst() {
    let mut e = engine(&[0, 10, 20, 30, 40], 16);
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(10)), vec![0, 1]);
    e.pause(at(15)); // 5 ms into the gap before frame 2
    assert_eq!(e.state(), ReplayState::Paused);
    assert_eq!(poll(&mut e, at(1_000)), Vec::<u64>::new());
    assert_eq!(e.position(at(5_000)), 15 * MS);
    e.play(at(2_000)).unwrap();
    assert_eq!(poll(&mut e, at(2_004)), Vec::<u64>::new());
    assert_eq!(poll(&mut e, at(2_005)), vec![2]);
    assert_eq!(poll(&mut e, at(2_015)), vec![3]);
    // A wall clock that goes backwards is clamped to the last control
    // event: no panic and no re-emission (callers should stay monotonic).
    assert_eq!(poll(&mut e, at(1)), Vec::<u64>::new());
    assert_eq!(e.position(at(1)), 15 * MS);
}

#[test]
fn speed_scaling_and_changes_keep_position_continuous() {
    let mut e = engine(&[0, 100, 200, 300, 400, 500], 16);
    e.play(at(0)).unwrap();
    e.set_speed(at(0), Speed::new(2000).unwrap()).unwrap();
    assert_eq!(poll(&mut e, at(50)), vec![0, 1]); // 100 ms of timeline
    assert_eq!(e.position(at(50)), 100 * MS);
    e.set_speed(at(50), Speed::new(100).unwrap()).unwrap(); // 0.1x
    assert_eq!(e.position(at(60)), 101 * MS);
    let mut out = Vec::new();
    let status = e.poll(at(60), &mut out).unwrap();
    assert_eq!(status.next_due_in, Some(at(990))); // 99 ms at 0.1x
    assert_eq!(poll(&mut e, at(1_049)), Vec::<u64>::new());
    assert_eq!(poll(&mut e, at(1_050)), vec![2]);
    e.set_speed(at(1_050), Speed::new(100_000).unwrap())
        .unwrap(); // 100x
    assert_eq!(poll(&mut e, at(1_051)), vec![3]); // 300 ms
    assert_eq!(poll(&mut e, at(1_053)), vec![4, 5]);
    assert_eq!(
        e.set_speed(at(0), Speed::Milli(99)),
        Err(ReplayError::InvalidSpeed)
    );
    assert_eq!(
        e.set_speed(at(0), Speed::Milli(100_001)),
        Err(ReplayError::InvalidSpeed)
    );
    assert_eq!(Speed::new(100), Some(Speed::Milli(100)));
    assert_eq!(Speed::new(99), None);
}

#[test]
fn unbounded_speed_is_limited_only_by_batch_size() {
    let timelines: Vec<u64> = (0..25).map(|n| n * 1_000).collect();
    let mut e = engine(&timelines, 10);
    e.set_speed(at(0), Speed::Unbounded).unwrap();
    e.play(at(0)).unwrap();
    let mut out = Vec::new();
    let status = e.poll(at(0), &mut out).unwrap();
    assert_eq!((out.len(), status.emitted), (10, 10));
    assert_eq!(status.next_due_in, Some(Duration::ZERO));
    assert_eq!(status.state, ReplayState::Playing);
    out.clear();
    e.poll(at(0), &mut out).unwrap();
    assert_eq!(out.len(), 10);
    out.clear();
    let status = e.poll(at(0), &mut out).unwrap();
    assert_eq!(out.len(), 5);
    assert_eq!(status.next_due_in, None);
    assert_eq!(status.state, ReplayState::Finished);
    assert_eq!(e.position(at(0)), 24_000 * MS);
}

#[test]
fn batch_bound_applies_when_many_frames_are_overdue() {
    let mut e = engine(&[0; 40], 7);
    e.play(at(0)).unwrap();
    let mut total = 0;
    let mut polls = 0;
    loop {
        let mut out = Vec::new();
        e.poll(at(0), &mut out).unwrap();
        assert!(out.len() <= 7);
        total += out.len();
        polls += 1;
        if out.is_empty() {
            break;
        }
    }
    assert_eq!((total, polls), (40, 7));
    assert!(matches!(
        ReplayEngine::new(VecSource::new(&[0]), 0),
        Err(ReplayError::ZeroBatch)
    ));
}

#[test]
fn seek_before_start_after_end_and_exact_boundary() {
    let mut e = engine(&[100, 110, 120, 130], 16);
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![0]);
    // Exact boundary: the frame at the target is emitted first.
    e.seek(at(10), 120 * MS).unwrap();
    assert_eq!(poll(&mut e, at(10)), vec![2]);
    assert_eq!(poll(&mut e, at(20)), vec![3]);
    // Before start clamps to the first frame; playing intent is preserved.
    e.seek(at(100), 0).unwrap();
    assert_eq!(e.position(at(100)), 100 * MS);
    assert_eq!(poll(&mut e, at(100)), vec![0]);
    assert_eq!(poll(&mut e, at(110)), vec![1]);
    // Just after a frame skips it.
    e.seek(at(200), 110 * MS + 1).unwrap();
    assert_eq!(poll(&mut e, at(210)), vec![2]);
    // After the end: nothing is emitted, state finishes, position clamps.
    e.seek(at(300), 10_000 * MS).unwrap();
    let mut out = Vec::new();
    let status = e.poll(at(300), &mut out).unwrap();
    assert!(out.is_empty());
    assert_eq!(status.state, ReplayState::Finished);
    assert_eq!(e.position(at(300)), 130 * MS);
    // Seeking back revives a finished engine.
    e.seek(at(400), 100 * MS).unwrap();
    assert_eq!(e.state(), ReplayState::Playing);
    assert_eq!(poll(&mut e, at(400)), vec![0]);
    // Seeking while paused holds the position.
    e.pause(at(400));
    e.seek(at(500), 120 * MS).unwrap();
    assert_eq!(e.position(at(9_999)), 120 * MS);
    assert_eq!(poll(&mut e, at(9_999)), Vec::<u64>::new());
}

#[test]
fn the_time_before_a_target_is_read_at_once_in_every_state() {
    let mut e = engine(&[0, 10, 20, 30, 40, 50], 2);
    let advance = |e: &mut ReplayEngine<VecSource>, now, end, position| {
        let mut out = Vec::new();
        let done = e.advance(now, end * MS, position * MS, &mut out).unwrap();
        let times = out.iter().map(|f| f.timeline_ns / MS).collect::<Vec<_>>();
        (times, done)
    };
    // Paused, in batches; a frame exactly at the target is not before it.
    e.seek_from(at(0), 10 * MS, 40 * MS).unwrap();
    assert_eq!(e.position(at(0)), 40 * MS);
    assert_eq!(advance(&mut e, at(1), 40, 40), (vec![10, 20], false));
    assert_eq!(advance(&mut e, at(2), 40, 40), (vec![30], true));
    assert_eq!(e.state(), ReplayState::Paused);
    assert_eq!(e.position(at(9)), 40 * MS);
    e.play(at(10)).unwrap();
    assert_eq!(poll(&mut e, at(10)), vec![4]);
    // While playing, the time spent reading does not count.
    e.seek_from(at(10), 0, 30 * MS).unwrap();
    assert_eq!(advance(&mut e, at(500), 30, 30), (vec![0, 10], false));
    assert_eq!(advance(&mut e, at(900), 30, 30), (vec![20], true));
    assert_eq!(poll(&mut e, at(905)), vec![3]);
    // The end belongs to it; the replay is then finished.
    e.seek_from(at(1_000), 40 * MS, 50 * MS).unwrap();
    assert_eq!(advance(&mut e, at(1_000), 50, 50), (vec![40, 50], false));
    assert_eq!(advance(&mut e, at(1_000), 50, 50), (vec![], true));
    assert_eq!(e.state(), ReplayState::Finished);
    // The same with a range, which is not left.
    e.set_range(at(1_000), Some((10 * MS, 30 * MS))).unwrap();
    e.seek_from(at(1_000), 0, 30 * MS).unwrap();
    assert_eq!(advance(&mut e, at(1_000), 30, 30), (vec![10, 20], false));
    assert_eq!(advance(&mut e, at(1_000), 30, 30), (vec![30], true));
}

#[test]
fn unknown_bounds_start_at_first_frame() {
    let mut source = VecSource::new(&[5_000, 5_010]);
    source.known_bounds = false;
    let mut e = ReplayEngine::new(source, 8).unwrap();
    e.play(at(7)).unwrap();
    assert_eq!(poll(&mut e, at(7)), vec![0]);
    assert_eq!(poll(&mut e, at(17)), vec![1]);
}

#[test]
fn cancellation_is_terminal_and_cross_thread_safe() {
    let mut e = engine(&[0, 10, 20], 16);
    let token = e.cancel_token();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![0]);
    std::thread::spawn(move || token.cancel()).join().unwrap();
    let mut out = Vec::new();
    let status = e.poll(at(1_000), &mut out).unwrap();
    assert!(out.is_empty());
    assert_eq!(status.state, ReplayState::Cancelled);
    e.play(at(2_000)).unwrap();
    e.seek(at(2_000), 0).unwrap();
    assert_eq!(poll(&mut e, at(3_000)), Vec::<u64>::new());
    assert_eq!(e.state(), ReplayState::Cancelled);

    let mut direct = engine(&[0, 10], 16);
    direct.play(at(0)).unwrap();
    direct.cancel();
    assert_eq!(direct.state(), ReplayState::Cancelled);
    assert_eq!(poll(&mut direct, at(100)), Vec::<u64>::new());
}

fn error(kind: ReadErrorKind) -> ReadError {
    ReadError { offset: 99, kind }
}

#[test]
fn source_errors_are_handled_by_severity() {
    // Recoverable packet errors are skipped and counted.
    let mut source = VecSource::new(&[0, 10, 20]);
    source.fail_at = Some((1, error(ReadErrorKind::InvalidPacket("bad"))));
    let mut e = ReplayEngine::new(source, 8).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(100)), vec![0, 2]);
    assert_eq!(e.skipped_invalid(), 1);

    // A truncated tail ends playback and is flagged, prefix intact.
    let mut source = VecSource::new(&[0, 10, 20]);
    source.fail_at = Some((2, error(ReadErrorKind::Truncated)));
    let mut e = ReplayEngine::new(source, 8).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(100)), vec![0, 1]);
    assert!(e.truncated());
    assert_eq!(e.state(), ReplayState::Finished);

    // Other fatal errors surface once and the engine fails.
    let mut source = VecSource::new(&[0, 10, 20]);
    source.fail_at = Some((
        1,
        error(ReadErrorKind::LengthMismatch {
            leading: 1,
            trailing: 2,
        }),
    ));
    let mut e = ReplayEngine::new(source, 8).unwrap();
    e.play(at(0)).unwrap();
    let mut out = Vec::new();
    assert!(matches!(
        e.poll(at(100), &mut out),
        Err(ReplayError::Source(_))
    ));
    assert_eq!(e.state(), ReplayState::Failed);
    assert_eq!(poll(&mut e, at(200)), Vec::<u64>::new());
}

#[test]
fn skipped_packets_mark_the_following_frame_of_a_poll() {
    // Skip inside one batch: the frame after the gap has offset 1.
    let mut source = VecSource::new(&[0, 10, 20]);
    source.fail_at = Some((1, error(ReadErrorKind::InvalidPacket("bad"))));
    let mut e = ReplayEngine::new(source, 8).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(100)), vec![0, 2]);
    assert_eq!(e.last_poll_gaps(), &[1]);
    // The next poll reports nothing new.
    assert_eq!(poll(&mut e, at(200)), Vec::<u64>::new());
    assert!(e.last_poll_gaps().is_empty());

    // A frame loaded after a skip but not yet due keeps its mark until it is
    // emitted, at offset 0 of the later poll.
    let mut source = VecSource::new(&[0, 10, 20]);
    source.fail_at = Some((1, error(ReadErrorKind::InvalidPacket("bad"))));
    let mut e = ReplayEngine::new(source, 8).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(5)), vec![0]);
    assert!(e.last_poll_gaps().is_empty());
    assert_eq!(poll(&mut e, at(25)), vec![2]);
    assert_eq!(e.last_poll_gaps(), &[0]);

    // A seek discards the mark with the pending frame.
    let mut source = VecSource::new(&[0, 10, 20, 30]);
    source.fail_at = Some((1, error(ReadErrorKind::InvalidPacket("bad"))));
    let mut e = ReplayEngine::new(source, 8).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(5)), vec![0]);
    e.seek(at(5), 30 * MS).unwrap();
    assert_eq!(poll(&mut e, at(100)), vec![3]);
    assert!(e.last_poll_gaps().is_empty());
    assert_eq!(e.skipped_invalid(), 1);
}

#[test]
fn endless_invalid_packets_cannot_stall_a_poll() {
    struct Hostile;
    impl FrameSource for Hostile {
        fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
            Err(error(ReadErrorKind::InvalidPacket("bad")))
        }
        fn seek_to_time(&mut self, _: u64) -> Result<(), ReadError> {
            Ok(())
        }
        fn bounds(&self) -> Option<(u64, u64)> {
            None
        }
    }
    let mut e = ReplayEngine::new(Hostile, 4).unwrap();
    e.play(at(0)).unwrap();
    let mut out = Vec::new();
    let status = e.poll(at(0), &mut out).unwrap();
    assert!(out.is_empty());
    assert_eq!(status.next_due_in, Some(Duration::ZERO));
    assert!(e.skipped_invalid() > 0);
}

// ---- Replay across real rolled segments ----

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "canexus-replay-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Writes segment files with a minimal hand-built PCAPNG encoding so the
/// test controls exactly which frames land in which segment.
fn write_segment(path: &std::path::Path, timelines_ns: &[u64]) {
    fn block(kind: u32, body: &[u8]) -> Vec<u8> {
        let length = (body.len() + 12) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(&length.to_le_bytes());
        out
    }
    let mut shb = Vec::new();
    shb.extend_from_slice(&0x1a2b_3c4d_u32.to_le_bytes());
    shb.extend_from_slice(&1_u16.to_le_bytes());
    shb.extend_from_slice(&0_u16.to_le_bytes());
    shb.extend_from_slice(&u64::MAX.to_le_bytes());
    let mut idb = Vec::new();
    idb.extend_from_slice(&227_u16.to_le_bytes());
    idb.extend_from_slice(&[0, 0]);
    idb.extend_from_slice(&72_u32.to_le_bytes());
    idb.extend_from_slice(&9_u16.to_le_bytes()); // if_tsresol
    idb.extend_from_slice(&1_u16.to_le_bytes());
    idb.extend_from_slice(&[9, 0, 0, 0]);
    idb.extend_from_slice(&[0; 4]);
    let mut bytes = block(0x0a0d_0d0a, &shb);
    bytes.extend_from_slice(&block(1, &idb));
    for &ns in timelines_ns {
        let mut packet = vec![0_u8; 16];
        packet[..4].copy_from_slice(&0x123_u32.to_be_bytes());
        packet[4] = 1;
        packet[8] = ns as u8;
        let mut body = Vec::new();
        for field in [0, (ns >> 32) as u32, ns as u32, 16, 16] {
            body.extend_from_slice(&field.to_le_bytes());
        }
        body.extend_from_slice(&packet);
        bytes.extend_from_slice(&block(6, &body));
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn replay_position_is_stable_across_segment_boundaries() {
    let temp = TempDir::new();
    let segments: [&[u64]; 3] = [&[0, 10, 20], &[30, 40, 50], &[60, 70]];
    for (i, ms) in segments.iter().enumerate() {
        let ns: Vec<u64> = ms.iter().map(|v| 5_000 * MS + v * MS).collect();
        write_segment(&temp.0.join(format!("segment-{:020}.pcapng", i + 1)), &ns);
    }
    let set = SegmentSet::open(&temp.0).unwrap();
    assert_eq!(set.segments().len(), 3);
    let index = set
        .build_index(
            IndexConfig::default(),
            ReaderLimits::default(),
            &CancelToken::new(),
        )
        .unwrap();
    let source = SegmentReader::new(&set, index, ReaderLimits::default()).unwrap();
    let mut e = ReplayEngine::new(source, 3).unwrap();

    let ms_of = |frames: &[RecordedFrame]| -> Vec<u64> {
        frames
            .iter()
            .map(|f| (f.timeline_ns - 5_000 * MS) / MS)
            .collect()
    };
    let mut seen = Vec::new();
    e.play(at(0)).unwrap();
    // Walk 7 ms at a time across both boundaries.
    let mut last_position = 0;
    for step in 0..=11 {
        let now = at(step * 7);
        let mut out = Vec::new();
        e.poll(now, &mut out).unwrap();
        seen.extend(ms_of(&out));
        let position = e.position(now);
        assert!(position >= last_position, "position must not regress");
        last_position = position;
    }
    assert_eq!(seen, vec![0, 10, 20, 30, 40, 50, 60, 70]);
    assert_eq!(e.state(), ReplayState::Finished);

    // Seek exactly onto the first frame of segment 2 and of segment 3.
    for (target, want) in [(30, vec![30]), (60, vec![60]), (29, vec![30])] {
        e.seek(at(1_000), 5_000 * MS + target * MS).unwrap();
        let mut out = Vec::new();
        e.poll(at(1_001), &mut out).unwrap();
        assert_eq!(ms_of(&out), want, "target {target}");
    }
    // Pause just before a boundary, resume, no duplicate or skipped frame.
    e.seek(at(2_000), 5_000 * MS).unwrap();
    let mut out = Vec::new();
    e.poll(at(2_000), &mut out).unwrap();
    e.poll(at(2_029), &mut out).unwrap();
    e.pause(at(2_029));
    e.play(at(5_000)).unwrap();
    e.poll(at(5_001), &mut out).unwrap();
    assert_eq!(ms_of(&out), vec![0, 10, 20, 30]);
}
