//! Deterministic tests for replay range and loop (REQ-TX-016) and for stable
//! positions at segment boundaries (DEV-031). Time is explicit; no threads.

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
        reader::{CancelToken, IndexConfig, ReadError, ReaderLimits, RecordedFrame},
        replay::{FrameSource, ReplayEngine, ReplayError, ReplayState, Speed},
        segments::{SegmentReader, SegmentSet},
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const MS: u64 = 1_000_000;
/// Absolute timeline offset of the in-memory fixture.
const BASE: u64 = 1000;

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

// ---------------------------------------------------------------------------
// Range and loop over an in-memory source. Frames sit at 1000, 1010, 1020,
// 1030 and 1040 ms (sequences 0..=4); the test range is 1010..=1030 ms.
// ---------------------------------------------------------------------------

fn looped(batch: usize) -> ReplayEngine<VecSource> {
    let mut e = ReplayEngine::new(VecSource::new(&[1000, 1010, 1020, 1030, 1040]), batch).unwrap();
    e.set_range(at(0), Some((1010 * MS, 1030 * MS))).unwrap();
    e
}

fn poll(e: &mut ReplayEngine<VecSource>, now: Duration) -> Vec<u64> {
    let mut out = Vec::new();
    e.poll(now, &mut out).unwrap();
    out.iter().map(|f| f.observed.id.sequence).collect()
}

#[test]
fn range_playback_without_loop_finishes_at_range_end() {
    let mut e = looped(16);
    assert_eq!(e.position(at(0)), (BASE + 10) * MS);
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![1]);
    assert_eq!(poll(&mut e, at(10)), vec![2]);
    assert_eq!(poll(&mut e, at(20)), vec![3]);
    assert_eq!(e.state(), ReplayState::Finished);
    assert_eq!(poll(&mut e, at(500)), Vec::<u64>::new());
    assert_eq!(e.position(at(500)), (BASE + 30) * MS);
    assert_eq!(e.loop_iterations(), 0);
    // Clearing the range keeps the position and resumes the rest of the file.
    e.set_range(at(500), None).unwrap();
    assert_eq!(e.state(), ReplayState::Playing);
    assert_eq!(poll(&mut e, at(510)), vec![3, 4]);
}

#[test]
fn loop_wraps_without_loss_duplication_or_burst() {
    let mut e = looped(16);
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    let mut seen = Vec::new();
    let mut stamps = Vec::new();
    for ms in (0..=60).step_by(10) {
        let mut out = Vec::new();
        let status = e.poll(at(ms), &mut out).unwrap();
        assert_eq!(status.state, ReplayState::Playing);
        stamps.extend(out.iter().map(|f| f.timeline_ns));
        seen.extend(out.iter().map(|f| f.observed.id.sequence));
    }
    // End frame, then the start frame at the same wrap instant; nothing else.
    assert_eq!(seen, vec![1, 2, 3, 1, 2, 3, 1, 2, 3, 1]);
    assert_eq!(e.loop_iterations(), 3);
    // Source timestamps are never rewritten (REQ-TX-016).
    assert!(stamps
        .iter()
        .all(|t| [1010, 1020, 1030].map(|v| v * MS).contains(t)));
}

#[test]
fn a_wrap_is_reported_at_the_first_frame_of_the_next_pass() {
    let mut e = looped(16);
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    let mut wraps = Vec::new();
    for ms in [0, 10, 25, 30, 55] {
        let mut out = Vec::new();
        e.poll(at(ms), &mut out).unwrap();
        let ids: Vec<_> = out.iter().map(|f| f.observed.id.sequence).collect();
        wraps.push((ids, e.last_poll_wrap()));
    }
    assert_eq!(
        wraps,
        vec![
            (vec![1], None),
            (vec![2], None),
            (vec![3, 1], Some(1)),
            (vec![2], None),
            (vec![3, 1, 2], Some(1)),
        ]
    );
}

#[test]
fn large_stall_skips_iterations_instead_of_bursting() {
    let mut e = looped(16);
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![1]);
    // 20 ms range; poll 1 s later. Remaining frames of this iteration, then
    // wrap; the 100 skipped periods are counted, not replayed.
    let got = poll(&mut e, at(1_005));
    assert!(got.len() <= 4, "no catch-up burst: {got:?}");
    assert_eq!(&got[..2], &[2, 3]);
    assert_eq!(e.loop_iterations(), 50);
}

#[test]
fn speed_change_during_loop_keeps_continuity() {
    let mut e = looped(16);
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(20)), vec![1, 2, 3, 1]);
    assert_eq!(e.position(at(25)), (BASE + 15) * MS);
    e.set_speed(at(25), Speed::new(2000).unwrap()).unwrap();
    assert_eq!(e.position(at(25)), (BASE + 15) * MS);
    assert_eq!(poll(&mut e, at(27)), Vec::<u64>::new());
    assert_eq!(poll(&mut e, at(28)), vec![2]);
    // 2x: position 31 ms at wall 33 -> end frame, wrap with 1 ms overshoot.
    assert_eq!(poll(&mut e, at(33)), vec![3, 1]);
    assert_eq!(e.loop_iterations(), 2);
    assert_eq!(e.position(at(33)), (BASE + 11) * MS);
    // Slow down: 0.5x, the anchor is unchanged.
    e.set_speed(at(33), Speed::new(500).unwrap()).unwrap();
    assert_eq!(poll(&mut e, at(50)), Vec::<u64>::new());
    assert_eq!(poll(&mut e, at(51)), vec![2]);
}

#[test]
fn pause_across_wrap_holds_position_and_does_not_burst() {
    let mut e = looped(16);
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(15)), vec![1, 2]);
    e.pause(at(15));
    assert_eq!(e.state(), ReplayState::Paused);
    assert_eq!(e.position(at(9_999)), (BASE + 25) * MS);
    assert_eq!(poll(&mut e, at(9_999)), Vec::<u64>::new());
    e.play(at(10_000)).unwrap();
    assert_eq!(poll(&mut e, at(10_004)), Vec::<u64>::new());
    assert_eq!(poll(&mut e, at(10_005)), vec![3, 1]);
    e.pause(at(10_005));
    e.play(at(20_000)).unwrap();
    assert_eq!(poll(&mut e, at(20_010)), vec![2]);
}

#[test]
fn seek_within_range_and_clamping_outside() {
    let mut e = looped(16);
    e.play(at(0)).unwrap();
    e.seek(at(0), (BASE + 20) * MS).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![2]);
    // Below the range clamps to its start, above clamps to its end.
    e.seek(at(1), 0).unwrap();
    assert_eq!(e.position(at(1)), (BASE + 10) * MS);
    assert_eq!(poll(&mut e, at(1)), vec![1]);
    e.seek(at(2), 9_000 * MS).unwrap();
    assert_eq!(e.position(at(2)), (BASE + 30) * MS);
    assert_eq!(poll(&mut e, at(2)), vec![3]);
    assert_eq!(e.state(), ReplayState::Finished);
    // With looping, seeking to the end wraps afterwards.
    e.set_loop(at(3), true).unwrap();
    e.seek(at(3), (BASE + 30) * MS).unwrap();
    assert_eq!(poll(&mut e, at(3)), vec![3, 1]);
}

#[test]
fn invalid_ranges_are_typed_errors_and_leave_state_unchanged() {
    let mut e = engine_plain();
    let ms = |v: u64| v * MS;
    assert_eq!(
        e.set_range(at(0), Some((ms(1030), ms(1010)))),
        Err(ReplayError::InvalidRange)
    );
    assert_eq!(
        e.set_range(at(0), Some((ms(1010), ms(1010)))),
        Err(ReplayError::InvalidRange)
    );
    assert_eq!(
        e.set_range(at(0), Some((ms(990), ms(1010)))),
        Err(ReplayError::RangeOutOfBounds)
    );
    assert_eq!(
        e.set_range(at(0), Some((ms(1010), ms(1041)))),
        Err(ReplayError::RangeOutOfBounds)
    );
    assert_eq!(e.range(), None);
    // Whole-file range is accepted.
    e.set_range(at(0), Some((ms(1000), ms(1040)))).unwrap();
    // Loop without range and without bounds is rejected.
    let mut unknown = VecSource::new(&[1000, 1010]);
    unknown.known_bounds = false;
    let mut u = ReplayEngine::new(unknown, 4).unwrap();
    assert_eq!(u.set_loop(at(0), true), Err(ReplayError::LoopNeedsBounds));
    assert!(!u.looping());
    // Loop over the whole file when bounds are known.
    let mut w = engine_plain();
    w.set_loop(at(0), true).unwrap();
    w.play(at(0)).unwrap();
    assert_eq!(poll(&mut w, at(40)), vec![0, 1, 2, 3, 4, 0]);
    assert_eq!(w.loop_iterations(), 1);
}

fn engine_plain() -> ReplayEngine<VecSource> {
    ReplayEngine::new(VecSource::new(&[1000, 1010, 1020, 1030, 1040]), 16).unwrap()
}

#[test]
fn cancellation_stops_looping_terminally() {
    let mut e = looped(16);
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![1]);
    let token = e.cancel_token();
    token.cancel();
    assert_eq!(poll(&mut e, at(100)), Vec::<u64>::new());
    assert_eq!(e.state(), ReplayState::Cancelled);
    assert_eq!(e.set_range(at(101), None), Ok(()));
    e.set_loop(at(101), false).unwrap();
    assert_eq!(poll(&mut e, at(200)), Vec::<u64>::new());
    assert_eq!(e.state(), ReplayState::Cancelled);
}

#[test]
fn unbounded_loop_wraps_once_per_poll_with_bounded_batches() {
    let mut e = looped(2);
    e.set_loop(at(0), true).unwrap();
    e.set_speed(at(0), Speed::Unbounded).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![1, 2]);
    assert_eq!(poll(&mut e, at(0)), vec![3, 1]);
    assert_eq!(e.loop_iterations(), 1);
}

// ---------------------------------------------------------------------------
// Segment boundary evidence over a real three-segment set.
// ---------------------------------------------------------------------------

const SEG_BASE: u64 = 5_000 * MS;

fn segment_engine(temp: &TempDir) -> ReplayEngine<SegmentReader> {
    let segments: [&[u64]; 3] = [&[0, 10, 20], &[30, 40, 50], &[60, 70]];
    for (i, ms) in segments.iter().enumerate() {
        let ns: Vec<u64> = ms.iter().map(|v| SEG_BASE + v * MS).collect();
        write_segment(&temp.0.join(format!("segment-{:020}.pcapng", i + 1)), &ns);
    }
    let set = SegmentSet::open(&temp.0).unwrap();
    let index = set
        .build_index(
            IndexConfig::default(),
            ReaderLimits::default(),
            &CancelToken::new(),
        )
        .unwrap();
    let source = SegmentReader::new(&set, index, ReaderLimits::default()).unwrap();
    ReplayEngine::new(source, 8).unwrap()
}

fn rel(frames: &[RecordedFrame]) -> Vec<u64> {
    frames
        .iter()
        .map(|f| (f.timeline_ns - SEG_BASE) / MS)
        .collect()
}

#[test]
fn seek_around_segment_boundaries_is_exact_and_position_is_stable() {
    let temp = TempDir::new();
    let mut e = segment_engine(&temp);
    // (target offset in ns relative to SEG_BASE, expected next frame in ms)
    let cases: [(u64, u64); 8] = [
        (30 * MS - 1, 30),
        (30 * MS, 30),
        (30 * MS + 1, 40),
        (20 * MS, 20),
        (20 * MS + 1, 30),
        (60 * MS - 1, 60),
        (60 * MS, 60),
        (60 * MS + 1, 70),
    ];
    for (offset, want) in cases {
        e.seek(at(100), SEG_BASE + offset).unwrap();
        // Paused: the position is the seek target, independent of time.
        assert_eq!(e.position(at(100)), SEG_BASE + offset, "offset {offset}");
        assert_eq!(e.position(at(7_000)), SEG_BASE + offset);
        e.play(at(100)).unwrap();
        let mut out = Vec::new();
        e.poll(at(100), &mut out).unwrap();
        // Zero elapsed time: only a frame exactly at the target is due.
        let due: Vec<u64> = rel(&out);
        if offset % MS == 0 {
            assert_eq!(due, vec![want], "offset {offset}");
        } else {
            assert!(due.is_empty(), "offset {offset}");
        }
        e.pause(at(100));
        // Let the frame become due and verify it is the expected next one.
        e.play(at(200)).unwrap();
        let mut out = Vec::new();
        e.poll(at(200 + 11), &mut out).unwrap();
        assert!(
            rel(&out).contains(&want) || due == vec![want],
            "offset {offset}"
        );
        e.pause(at(211));
    }
}

#[test]
fn loop_across_a_segment_boundary_replays_every_frame_once() {
    let temp = TempDir::new();
    let mut e = segment_engine(&temp);
    // 20 ms (last of segment 1) .. 40 ms (middle of segment 2).
    e.set_range(at(0), Some((SEG_BASE + 20 * MS, SEG_BASE + 40 * MS)))
        .unwrap();
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    let mut seen = Vec::new();
    let mut last_in_iteration = 0;
    for ms in (0..=50).step_by(10) {
        let mut out = Vec::new();
        e.poll(at(ms), &mut out).unwrap();
        seen.extend(rel(&out));
        let p = e.position(at(ms));
        assert!((SEG_BASE + 20 * MS..=SEG_BASE + 40 * MS).contains(&p));
        last_in_iteration = p;
    }
    assert_eq!(seen, vec![20, 30, 40, 20, 30, 40, 20, 30]);
    assert_eq!(e.loop_iterations(), 2);
    assert_ne!(last_in_iteration, 0);
    assert_eq!(e.state(), ReplayState::Playing);
}

#[test]
fn degenerate_bounds_do_not_panic_when_looping() {
    let mut e = ReplayEngine::new(VecSource::new(&[5, 5]), 8).unwrap();
    assert_eq!(e.set_loop(at(0), true), Err(ReplayError::InvalidRange));
    assert!(!e.looping());
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![0, 1]);
    assert_eq!(poll(&mut e, at(10)), Vec::<u64>::new());
    assert_eq!(e.state(), ReplayState::Finished);
}

#[test]
fn pause_after_lagging_past_a_period_folds_the_position() {
    let mut e = looped(16);
    e.set_loop(at(0), true).unwrap();
    e.play(at(0)).unwrap();
    assert_eq!(poll(&mut e, at(0)), vec![1]);
    // No poll for 25 ms (period 20 ms): pause must report the folded value.
    let shown = e.position(at(25));
    e.pause(at(25));
    assert_eq!(e.position(at(25)), shown);
    assert_eq!(shown, (BASE + 15) * MS);
    assert_eq!(e.position(at(900)), shown);
}

#[test]
fn unbounded_loop_over_empty_range_finishes_instead_of_spinning() {
    let mut e = ReplayEngine::new(VecSource::new(&[1000, 1100]), 8).unwrap();
    e.set_range(at(0), Some((1010 * MS, 1020 * MS))).unwrap();
    e.set_loop(at(0), true).unwrap();
    e.set_speed(at(0), Speed::Unbounded).unwrap();
    e.play(at(0)).unwrap();
    let mut out = Vec::new();
    let status = e.poll(at(0), &mut out).unwrap();
    assert!(out.is_empty());
    assert_eq!(status.state, ReplayState::Finished);
    assert_eq!(status.next_due_in, None);
    assert!(e.loop_iterations() <= 1);
    let before = e.loop_iterations();
    e.poll(at(1), &mut out).unwrap();
    assert_eq!(e.loop_iterations(), before);
}
