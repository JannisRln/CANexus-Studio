//! DEV-012: scheduler driving the virtual CAN fixture adapter and ingest.

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection},
    ingest::{BoundedIngest, IngestConfig, OverflowPolicy},
    time::{ClockDomainId, TimestampOrigin, TimestampResolution},
    transmit::{TargetKind, TxAuthorization, TxConfig, TxEventKind, TxJobSpec, TxScheduler},
    virtual_can::{VirtualCanAdapter, VirtualCanFixture},
    SourceId,
};

#[test]
fn transmitted_frames_appear_as_tx_observations_in_ingest_and_are_confirmed() {
    let channel = ChannelId::new(3);
    let frame = CanFrame::new(
        CanId::standard(0x321).unwrap(),
        CanFrameFlags::CLASSIC,
        2,
        &[0xde, 0xad],
    )
    .unwrap();
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(channel, TargetKind::Virtual)
        .unwrap();
    scheduler
        .start(
            TxJobSpec::Cyclic {
                channel,
                frame,
                initial_delay: Duration::ZERO,
                period: Duration::from_micros(500),
                repetitions: Some(4),
            },
            &TxAuthorization::new([channel]),
            Duration::ZERO,
        )
        .unwrap();

    // Loopback helper: every request becomes a Tx fixture at its request time.
    let mut requests = Vec::new();
    for step in 0..8u64 {
        requests.extend(scheduler.poll(Duration::from_micros(step * 250)).unwrap());
    }
    assert_eq!(requests.len(), 4);
    let fixtures: Vec<VirtualCanFixture> = requests
        .iter()
        .map(|r| VirtualCanFixture {
            at_tick: u64::try_from(r.requested_at.as_nanos()).unwrap(),
            channel: r.channel,
            direction: EventDirection::Tx,
            frame: r.frame,
        })
        .collect();

    let source = SourceId::new(11);
    let mut adapter = VirtualCanAdapter::new(
        source,
        ClockDomainId::new(1),
        TimestampResolution::new(1, 1).unwrap(),
        &fixtures,
    )
    .unwrap();
    adapter.start().unwrap();
    adapter.advance_to(10_000_000).unwrap();

    let mut ingest = BoundedIngest::<CanFrame>::new(source, IngestConfig::new(4, 4, 1).unwrap());
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
    ingest.start().unwrap();
    let mut observed = Vec::new();
    while let Some(event) = adapter.next_due().unwrap() {
        observed.push(event);
        ingest.push(event).unwrap();
    }
    ingest.flush().unwrap();
    let batch = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(batch.events().len(), 4);
    for (event, request) in batch.events().iter().zip(&requests) {
        assert_eq!(event.direction, EventDirection::Tx);
        assert_eq!(event.channel, channel);
        assert_eq!(event.value, frame);
        // The adapter's synthetic timestamp is the confirmation time.
        scheduler
            .confirm(
                request.request,
                Duration::from_nanos(event.timestamp.ticks),
                TimestampOrigin::Synthetic,
            )
            .unwrap();
    }
    assert_eq!(observed.len(), 4);
    assert_eq!(scheduler.pending_requests(), 0);
    let confirmations = scheduler
        .drain_events(usize::MAX)
        .into_iter()
        .filter(|e| matches!(e.kind, TxEventKind::Confirmed { .. }))
        .count();
    assert_eq!(confirmations, 4);
    assert!(scheduler.active_jobs().is_empty());
}
