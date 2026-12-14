//! DEV-041: trigger removal and atomic replacement free engine slots and
//! capture budget without disturbing the remaining triggers.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trigger::{
        CaptureConfig, Condition, EngineLimits, FrameCondition, IdMatch, RearmPolicy,
        TriggerAction, TriggerBuilder, TriggerConfig, TriggerEngine, TriggerError, TriggerId,
        TriggerOutput,
    },
    SourceId,
};

fn frame(seq: u64, id: u16) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: seq,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            seq,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(CanId::standard(id).unwrap(), CanFrameFlags::CLASSIC, 0, &[]).unwrap(),
    }
}

fn on(id: u16) -> Condition {
    Condition::frame(FrameCondition::any().with_id(IdMatch::exact(CanId::standard(id).unwrap())))
}

fn trig(id: u32, can_id: u16) -> TriggerConfig {
    TriggerBuilder::new(TriggerId(id), on(can_id))
        .action(TriggerAction::notify(format!("t{id}")))
        .build()
}

fn captured(id: u32, can_id: u16, pre: usize, post: usize) -> TriggerConfig {
    TriggerBuilder::new(TriggerId(id), on(can_id))
        .capture(CaptureConfig::new(pre, post))
        .build()
}

fn fired(out: &[TriggerOutput]) -> Vec<u32> {
    out.iter()
        .filter_map(|o| match o {
            TriggerOutput::Fired(f) => Some(f.trigger.0),
            _ => None,
        })
        .collect()
}

fn snapshot_count(out: &[TriggerOutput]) -> usize {
    out.iter()
        .filter(|o| matches!(o, TriggerOutput::Snapshot(_)))
        .count()
}

fn small_limits() -> EngineLimits {
    EngineLimits {
        max_triggers: 3,
        max_total_buffered_frames: 60,
        ..EngineLimits::default()
    }
}

#[test]
fn remove_frees_the_slot_and_keeps_the_order_of_the_others() {
    let mut e = TriggerEngine::new(small_limits());
    for id in 1..=3 {
        e.add(trig(id, 0x10)).unwrap();
    }
    assert_eq!(e.add(trig(4, 0x10)), Err(TriggerError::TooManyTriggers));
    assert!(e.remove(TriggerId(2)).unwrap().is_empty());
    assert_eq!(e.len(), 2);
    assert_eq!(e.trigger_stats(TriggerId(2)), None);
    e.add(trig(4, 0x10)).unwrap();
    assert_eq!(fired(&e.on_frame(&frame(1, 0x10))), vec![1, 3, 4]);
    // The removed id is unknown and may be reused.
    assert_eq!(
        e.remove(TriggerId(2)),
        Err(TriggerError::UnknownTrigger(TriggerId(2)))
    );
    e.remove(TriggerId(4)).unwrap();
    e.add(trig(2, 0x10)).unwrap();
    assert_eq!(fired(&e.on_frame(&frame(2, 0x10))), vec![1, 3, 2]);
}

#[test]
fn remove_frees_the_capture_budget_and_completes_pending_snapshots() {
    let mut e = TriggerEngine::new(small_limits());
    // pre 10, post 10, max_pending 1 (default) -> 10 * 2 + 10 * 1 = 30 frames.
    e.add(captured(1, 0x10, 10, 10)).unwrap();
    e.add(captured(2, 0x20, 10, 10)).unwrap();
    assert_eq!(e.reserved_buffer_frames(), 60);
    assert_eq!(
        e.add(captured(3, 0x30, 1, 1)),
        Err(TriggerError::BufferLimit)
    );
    e.on_frame(&frame(1, 0x10));
    let out = e.remove(TriggerId(1)).unwrap();
    assert_eq!(snapshot_count(&out), 1, "collecting snapshot completes");
    let TriggerOutput::Snapshot(s) = &out[0] else {
        panic!("{out:?}")
    };
    assert_eq!(s.trigger, TriggerId(1));
    assert!(s.flags.post_incomplete);
    assert_eq!(e.reserved_buffer_frames(), 30);
    e.add(captured(3, 0x30, 10, 10)).unwrap();
}

#[test]
fn replace_is_atomic_in_place_and_works_in_a_full_engine() {
    let mut e = TriggerEngine::new(small_limits());
    for id in 1..=3 {
        e.add(trig(id, 0x10)).unwrap();
    }
    e.on_frame(&frame(1, 0x10));
    // Full engine: a new id replaces trigger 2 at its position.
    assert!(e.replace(TriggerId(2), trig(7, 0x10)).unwrap().is_empty());
    assert_eq!(e.len(), 3);
    assert_eq!(e.trigger_stats(TriggerId(2)), None);
    assert_eq!(e.trigger_stats(TriggerId(7)).unwrap().fires, 0, "fresh");
    assert_eq!(fired(&e.on_frame(&frame(2, 0x10))), vec![1, 7, 3]);
    // The same id may be kept.
    e.replace(TriggerId(7), trig(7, 0x20)).unwrap();
    assert_eq!(fired(&e.on_frame(&frame(3, 0x10))), vec![1, 3]);
    // Another trigger's id is a duplicate.
    assert_eq!(
        e.replace(TriggerId(7), trig(1, 0x10)),
        Err(TriggerError::DuplicateTrigger(TriggerId(1)))
    );
    assert_eq!(
        e.replace(TriggerId(9), trig(9, 0x10)),
        Err(TriggerError::UnknownTrigger(TriggerId(9)))
    );
}

#[test]
fn a_rejected_replacement_leaves_the_old_trigger_running_unchanged() {
    let mut e = TriggerEngine::new(small_limits());
    e.add(
        TriggerBuilder::new(TriggerId(1), on(0x10))
            .rearm(RearmPolicy::Once)
            .capture(CaptureConfig::new(10, 10))
            .build(),
    )
    .unwrap();
    e.add(captured(2, 0x20, 10, 10)).unwrap();
    e.on_frame(&frame(1, 0x10));
    let before = e.trigger_stats(TriggerId(1)).unwrap();
    // Budget: the other trigger keeps 30, so 33 frames do not fit.
    assert_eq!(
        e.replace(TriggerId(1), captured(5, 0x10, 11, 10)),
        Err(TriggerError::BufferLimit)
    );
    assert_eq!(e.trigger_stats(TriggerId(1)), Some(before));
    assert_eq!(e.trigger_stats(TriggerId(5)), None);
    // Its collecting snapshot and Once state survive.
    let out = e.on_frame(&frame(2, 0x10));
    assert!(fired(&out).is_empty(), "Once stays disarmed");
    assert_eq!(e.flush().len(), 1);
    // The excluded trigger's own budget is available to its replacement.
    let out = e.replace(TriggerId(1), captured(5, 0x10, 10, 10)).unwrap();
    assert!(out.is_empty());
    assert_eq!(e.reserved_buffer_frames(), 60);
}

#[test]
fn replace_completes_the_snapshots_of_the_old_trigger() {
    let mut e = TriggerEngine::new(EngineLimits::default());
    e.add(captured(1, 0x10, 2, 5)).unwrap();
    e.on_frame(&frame(1, 0x10));
    let out = e.replace(TriggerId(1), captured(2, 0x10, 2, 5)).unwrap();
    assert_eq!(snapshot_count(&out), 1);
    assert!(e.flush().is_empty(), "the new trigger has nothing pending");
}

#[test]
fn many_add_remove_cycles_never_exhaust_the_engine() {
    let mut e = TriggerEngine::new(small_limits());
    for round in 0..1_000_u32 {
        e.add(captured(round, 0x10, 10, 10)).unwrap();
        e.replace(TriggerId(round), captured(round + 10_000, 0x10, 10, 10))
            .unwrap();
        e.remove(TriggerId(round + 10_000)).unwrap();
    }
    assert!(e.is_empty());
    assert_eq!(e.reserved_buffer_frames(), 0);
}
