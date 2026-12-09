//! Regression evidence for bounded diagnostic history and capture provenance.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use canexus_plugin_canopen::monitor::history::{History, EMCY_CAPACITY, SDO_CAPACITY};
use std::{sync::Arc, time::Duration};

const SOURCE: SourceId = SourceId::new(1);
const CHANNEL: ChannelId = ChannelId::new(0);

fn event(sequence: u64, id: u16, bytes: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: CHANNEL,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            bytes.len() as u8,
            bytes,
        )
        .unwrap(),
    }
}

#[test]
fn separate_retention_limits_preserve_emcy_and_original_snapshots() {
    let mut history = History::new(SOURCE, CHANNEL);
    let emergency = event(0, 0x83, &[0x10, 0x23, 1, 2, 3, 4, 5, 6]);
    history.observe(&emergency, Duration::ZERO);
    let before = history.snapshot();
    for sequence in 1..=SDO_CAPACITY as u64 + 7 {
        history.observe(
            &event(sequence, 0x603, &[0x40, 0, 0x20, 1, 0, 0, 0, 0]),
            Duration::from_millis(sequence),
        );
    }
    let after = history.snapshot();
    assert_eq!(after.sdo.len(), SDO_CAPACITY);
    assert_eq!(after.sdo_evicted, 7);
    assert_eq!(after.sdo[0].event.id.sequence, 8);
    assert_eq!(after.emergency[0].event, emergency);
    assert!(Arc::ptr_eq(&before.emergency, &after.emergency));
    assert!(before.sdo.is_empty());
    assert!(Arc::ptr_eq(&after.sdo, &history.snapshot().sdo));
    for sequence in 0..EMCY_CAPACITY as u64 {
        history.observe(&event(sequence, 0x83, &[0; 8]), Duration::ZERO);
    }
    let final_snapshot = history.snapshot();
    assert_eq!(final_snapshot.emergency.len(), EMCY_CAPACITY);
    assert_eq!(final_snapshot.emergency_evicted, 1);
    assert_eq!(before.emergency[0].event, emergency);
    assert!(Arc::ptr_eq(&after.sdo, &final_snapshot.sdo));
}

#[test]
fn routes_and_raw_error_evidence_are_preserved() {
    let mut history = History::new(SOURCE, CHANNEL);
    let mut abort = event(1, 0x583, &[0x80, 0, 0x20, 1, 0, 0, 2, 6]);
    abort.direction = EventDirection::Tx;
    history.observe(&abort, Duration::from_millis(17));
    let mut wrong = abort;
    wrong.channel = ChannelId::new(1);
    history.observe(&wrong, Duration::ZERO);
    wrong = abort;
    wrong.id.source = SourceId::new(2);
    history.observe(&wrong, Duration::ZERO);
    history.observe(&event(2, 0x703, &[5]), Duration::ZERO);
    history.observe(&event(3, 0x80, &[0; 8]), Duration::ZERO);
    history.observe(&event(4, 0x583, &[1]), Duration::ZERO);
    history.observe(&event(5, 0x83, &[0; 8]), Duration::ZERO);
    let snapshot = history.snapshot();
    assert_eq!(snapshot.sdo.len(), 2);
    assert_eq!(snapshot.sdo[0].event, abort);
    assert_eq!(snapshot.sdo[0].observed_at, Duration::from_millis(17));
    assert!(snapshot.sdo[0].is_error());
    assert!(snapshot.sdo[0].detail().contains("Object does not exist"));
    assert!(snapshot.sdo[1].is_error());
    assert!(snapshot.sdo[1].detail().contains("InvalidLength"));
    assert_eq!(snapshot.emergency.len(), 1);
    assert!(!snapshot.emergency[0].is_error());
    assert!(snapshot.emergency[0].detail().contains("error reset"));
}
