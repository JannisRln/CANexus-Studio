//! DEV-041: pre/post-trigger capture, truncation flags and bounds.

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trigger::{
        CaptureConfig, Condition, EngineLimits, FrameCondition, IdMatch, RearmPolicy,
        SnapshotDisposition, TriggerBuilder, TriggerEngine, TriggerError, TriggerId, TriggerOutput,
        TriggerSnapshot,
    },
    SourceId,
};

const T1: TriggerId = TriggerId(1);

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn frame(seq: u64, at_ms: u64, id: u16, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: seq,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            at_ms,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    }
}

fn trigger_on(id: u16) -> Condition {
    Condition::frame(FrameCondition::any().with_id(IdMatch::exact(CanId::standard(id).unwrap())))
}

fn engine(cfg: CaptureConfig, rearm: RearmPolicy) -> TriggerEngine {
    let mut e = TriggerEngine::new(EngineLimits::default());
    e.add(
        TriggerBuilder::new(T1, trigger_on(0x7ff))
            .rearm(rearm)
            .capture(cfg)
            .build(),
    )
    .unwrap();
    e
}

fn snapshots(out: Vec<TriggerOutput>) -> Vec<TriggerSnapshot> {
    out.into_iter()
        .filter_map(|o| match o {
            TriggerOutput::Snapshot(s) => Some(s),
            _ => None,
        })
        .collect()
}

fn seqs(frames: &[Observed<CanFrame>]) -> Vec<u64> {
    frames.iter().map(|f| f.id.sequence).collect()
}

#[test]
fn snapshot_has_requested_pre_and_post_frames_without_flags() {
    let mut e = engine(CaptureConfig::new(3, 2), RearmPolicy::Every);
    for i in 0..5 {
        assert!(e.on_frame(&frame(i, i, 1, &[i as u8])).is_empty());
    }
    let out = e.on_frame(&frame(5, 5, 0x7ff, &[]));
    assert_eq!(out.len(), 1, "firing only; snapshot still collecting");
    let TriggerOutput::Fired(f) = &out[0] else {
        panic!()
    };
    assert_eq!(f.snapshot, SnapshotDisposition::Pending);
    assert!(snapshots(e.on_frame(&frame(6, 6, 2, &[]))).is_empty());
    let snaps = snapshots(e.on_frame(&frame(7, 7, 3, &[])));
    assert_eq!(snaps.len(), 1);
    let s = &snaps[0];
    assert_eq!(seqs(&s.pre), [2, 3, 4]);
    assert_eq!(s.trigger_frame.unwrap().id.sequence, 5);
    assert_eq!(seqs(&s.post), [6, 7]);
    assert_eq!((s.pre_requested, s.post_requested), (3, 2));
    assert!(!s.flags.is_degraded());
    assert_eq!(s.firing_sequence, 1);
    assert_eq!(e.trigger_stats(T1).unwrap().snapshots_completed, 1);
}

#[test]
fn short_history_is_flagged() {
    let mut e = engine(CaptureConfig::new(5, 0), RearmPolicy::Every);
    e.on_frame(&frame(0, 0, 1, &[]));
    e.on_frame(&frame(1, 1, 1, &[]));
    let snaps = snapshots(e.on_frame(&frame(2, 2, 0x7ff, &[])));
    let s = &snaps[0];
    assert_eq!(seqs(&s.pre), [0, 1]);
    assert!(s.flags.pre_history_short);
    assert!(!s.flags.pre_byte_limited);
    assert!(s.post.is_empty() && !s.flags.post_incomplete);
}

#[test]
fn byte_bound_evicts_and_is_flagged_distinct_from_short_history() {
    let cfg = CaptureConfig::new(4, 0).with_pre_bytes(8);
    let mut e = engine(cfg, RearmPolicy::Every);
    for i in 0..6 {
        e.on_frame(&frame(i, i, 1, &[0; 4]));
    }
    let s = &snapshots(e.on_frame(&frame(6, 6, 0x7ff, &[])))[0];
    assert_eq!(seqs(&s.pre), [4, 5], "8 bytes hold two 4-byte frames");
    assert!(s.flags.pre_byte_limited);
    assert!(!s.flags.pre_history_short);
    assert!(s.flags.is_degraded());
}

#[test]
fn ring_never_exceeds_frame_capacity() {
    let mut e = engine(CaptureConfig::new(2, 0), RearmPolicy::Every);
    for i in 0..1000 {
        e.on_frame(&frame(i, i, 1, &[]));
    }
    let s = &snapshots(e.on_frame(&frame(1000, 1000, 0x7ff, &[])))[0];
    assert_eq!(seqs(&s.pre), [998, 999]);
    assert!(!s.flags.pre_history_short);
}

#[test]
fn upstream_sequence_gaps_are_reported_for_pre_and_post() {
    let mut e = engine(CaptureConfig::new(4, 2), RearmPolicy::Every);
    e.on_frame(&frame(0, 0, 1, &[]));
    e.on_frame(&frame(1, 1, 1, &[]));
    e.on_frame(&frame(5, 2, 1, &[])); // 3 missing before
    e.on_frame(&frame(6, 3, 0x7ff, &[]));
    e.on_frame(&frame(9, 4, 1, &[])); // 2 missing before (post)
    let s = &snapshots(e.on_frame(&frame(10, 5, 1, &[])))[0];
    assert_eq!(s.flags.pre_missing_events, 3);
    assert_eq!(s.flags.post_missing_events, 2);
    assert!(s.flags.is_degraded());
}

#[test]
fn timeout_and_flush_complete_incomplete_snapshots_with_flag() {
    let cfg = CaptureConfig::new(1, 5).with_post_timeout(ms(10));
    let mut e = engine(cfg, RearmPolicy::Every);
    e.on_frame(&frame(0, 0, 1, &[]));
    e.on_frame(&frame(1, 1, 0x7ff, &[]));
    e.on_frame(&frame(2, 2, 1, &[]));
    assert!(snapshots(e.on_time(ms(5))).is_empty());
    let s = &snapshots(e.on_time(ms(11)))[0];
    assert_eq!(seqs(&s.post), [2]);
    assert!(s.flags.post_incomplete);

    let mut e = engine(CaptureConfig::new(0, 5), RearmPolicy::Every);
    e.on_frame(&frame(0, 0, 0x7ff, &[]));
    let flushed = snapshots(e.flush());
    assert_eq!(flushed.len(), 1);
    assert!(flushed[0].flags.post_incomplete && flushed[0].post.is_empty());
    assert!(e.flush().is_empty());
}

#[test]
fn concurrent_snapshots_are_bounded_and_suppression_is_visible() {
    let mut e = engine(CaptureConfig::new(0, 3), RearmPolicy::Every);
    let out = e.on_frame(&frame(0, 0, 0x7ff, &[]));
    assert!(matches!(
        &out[0],
        TriggerOutput::Fired(f) if f.snapshot == SnapshotDisposition::Pending
    ));
    let out = e.on_frame(&frame(1, 1, 0x7ff, &[]));
    assert!(matches!(
        &out[0],
        TriggerOutput::Fired(f) if f.snapshot == SnapshotDisposition::Suppressed
    ));
    assert_eq!(e.trigger_stats(T1).unwrap().snapshots_suppressed, 1);

    let cfg = CaptureConfig::new(0, 2).with_max_pending(2);
    let mut e = engine(cfg, RearmPolicy::Every);
    e.on_frame(&frame(0, 0, 0x7ff, &[]));
    e.on_frame(&frame(1, 1, 0x7ff, &[]));
    let snaps = snapshots(e.on_frame(&frame(2, 2, 1, &[])));
    assert_eq!(
        snaps.len(),
        1,
        "first snapshot full: trigger frame 1 + frame 2"
    );
    assert_eq!(seqs(&snaps[0].post), [1, 2]);
}

#[test]
fn time_driven_firing_has_no_trigger_frame() {
    let mut e = TriggerEngine::new(EngineLimits::default());
    e.add(
        TriggerBuilder::new(T1, Condition::at(ms(10)))
            .capture(CaptureConfig::new(2, 0))
            .build(),
    )
    .unwrap();
    e.on_frame(&frame(0, 0, 1, &[]));
    e.on_frame(&frame(1, 1, 1, &[]));
    let snaps = snapshots(e.on_time(ms(10)));
    assert_eq!(snaps[0].trigger_frame, None);
    assert_eq!(seqs(&snaps[0].pre), [0, 1]);
}

#[test]
fn capture_bounds_are_rejected_at_configuration() {
    let limits = EngineLimits {
        max_pre_frames: 10,
        max_post_frames: 10,
        max_pending: 2,
        max_total_buffered_frames: 25,
        ..EngineLimits::default()
    };
    let mut e = TriggerEngine::new(limits);
    let add = |e: &mut TriggerEngine, id: u32, c: CaptureConfig| {
        e.add(
            TriggerBuilder::new(TriggerId(id), trigger_on(1))
                .capture(c)
                .build(),
        )
    };
    assert_eq!(
        add(&mut e, 1, CaptureConfig::new(11, 0)),
        Err(TriggerError::BufferLimit)
    );
    assert_eq!(
        add(&mut e, 1, CaptureConfig::new(0, 11)),
        Err(TriggerError::BufferLimit)
    );
    assert_eq!(
        add(&mut e, 1, CaptureConfig::new(1, 1).with_max_pending(3)),
        Err(TriggerError::BufferLimit)
    );
    assert_eq!(
        add(&mut e, 1, CaptureConfig::new(1, 1).with_max_pending(0)),
        Err(TriggerError::BufferLimit)
    );
    assert_eq!(
        add(&mut e, 1, CaptureConfig::new(1, 1).with_pre_bytes(0)),
        Err(TriggerError::BufferLimit)
    );
    // Pending snapshots copy the pre frames: 10 * (1 + 1) + 5 = 25.
    add(&mut e, 1, CaptureConfig::new(10, 5)).unwrap();
    assert_eq!(
        add(&mut e, 2, CaptureConfig::new(1, 0)),
        Err(TriggerError::BufferLimit)
    );
}

#[test]
fn pending_snapshot_copies_count_towards_the_buffer_bound() {
    let limits = EngineLimits {
        max_total_buffered_frames: 20,
        ..EngineLimits::default()
    };
    let mut e = TriggerEngine::new(limits);
    // pre 10 with two pending: 10 * 3 = 30 > 20.
    let cfg = CaptureConfig::new(10, 0).with_max_pending(2);
    assert_eq!(
        e.add(TriggerBuilder::new(T1, trigger_on(1)).capture(cfg).build()),
        Err(TriggerError::BufferLimit)
    );
}

#[test]
fn disable_completes_pending_and_reenable_marks_history_discontinuity() {
    let mut e = engine(CaptureConfig::new(2, 5), RearmPolicy::Every);
    for i in 0..4 {
        e.on_frame(&frame(i, i, 1, &[]));
    }
    e.on_frame(&frame(4, 4, 0x7ff, &[]));
    let out = e.set_enabled(T1, false).unwrap();
    let snaps = snapshots(out);
    assert_eq!(snaps.len(), 1);
    assert!(snaps[0].flags.post_incomplete);
    // Frames while disabled are not recorded and produce nothing.
    assert!(e.on_frame(&frame(5, 5, 0x7ff, &[])).is_empty());
    assert!(e.set_enabled(T1, true).unwrap().is_empty());
    e.on_frame(&frame(6, 6, 1, &[]));
    e.on_frame(&frame(7, 7, 0x7ff, &[]));
    let s = &snapshots(e.flush())[0];
    assert_eq!(seqs(&s.pre), [6]);
    assert!(
        s.flags.pre_history_short,
        "history restarted after re-enable"
    );
    assert!(s.flags.is_degraded());
}
