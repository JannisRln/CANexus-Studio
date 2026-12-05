use std::{mem::size_of, sync::mpsc::RecvTimeoutError, time::Duration};

use canexus_core::{
    can::CanFrame,
    event::{
        ethernet::{EthernetFrame, EthernetFrameError, FcsPresence, TypeOrLength},
        ChannelId, EventDirection, Observed, RawEventId,
    },
    ingest::{
        BatchBudget, BoundedIngest, BudgetedBytes, IngestConfig, IngestError, MemoryProfile,
        PayloadError, ResourceManager,
    },
    session::{
        provider::{
            CaptureProviders, ProviderError, ProviderId, StartedProvider, CONTRACT_VERSION,
        },
        CaptureSession, EthernetCaptureSession, FlushClock, PayloadRejection, SessionConfig,
        SessionError, SessionPhase,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, PageRequest, TraceHistory},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const ETH: SourceId = SourceId::new(8);
const CAN: SourceId = SourceId::new(1);
const ETH_CLOCK: ClockDomainId = ClockDomainId::new(9);
const CAN_CLOCK: ClockDomainId = ClockDomainId::new(2);
const WAIT: Duration = Duration::from_secs(5);

fn config(batch_events: usize) -> SessionConfig {
    SessionConfig {
        ingest: IngestConfig::new(batch_events, 4, 2).unwrap(),
        flush_after: Duration::from_millis(10),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    }
}

fn frame<const N: usize>() -> [u8; N] {
    let mut bytes = [0x5a; N];
    bytes[..6].fill(0xff);
    bytes[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
    bytes[12..14].copy_from_slice(&0x0800_u16.to_be_bytes());
    bytes
}

fn observation(sequence: u64, bytes: &[u8]) -> Observed<&[u8]> {
    Observed {
        id: RawEventId {
            source: ETH,
            sequence,
        },
        channel: ChannelId::new(3),
        timestamp: EventTimestamp::new(
            sequence + 100,
            ETH_CLOCK,
            TimestampResolution::new(125, 2).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: bytes,
    }
}

#[test]
fn timer_flush_and_trace_pages_share_the_session_backing() {
    let config = config(2);
    let inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let short = frame::<60>();
    let jumbo = frame::<9014>();
    let budget = BatchBudget::new(2 * inline + short.len() + jumbo.len());
    let session = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let trace = session.subscribe(ETH, 2).unwrap();
    let sink = session.subscribe(ETH, 2).unwrap();
    let input = session.input();
    let generation = input.generation();

    input.submit(generation, observation(0, &short)).unwrap();
    assert_eq!(
        trace.recv_timeout(Duration::ZERO).unwrap_err(),
        RecvTimeoutError::Timeout
    );
    session.advance_clock(config.flush_after).unwrap();
    let first = trace.recv_timeout(WAIT).unwrap();
    let first_sink = sink.recv_timeout(WAIT).unwrap();
    assert_eq!(first.generation, generation);
    assert!(first.batch.shares_storage_with(&first_sink.batch));

    input.submit(generation, observation(1, &jumbo)).unwrap();
    session.advance_clock(config.flush_after * 2).unwrap();
    let second = trace.recv_timeout(WAIT).unwrap();
    let second_sink = sink.recv_timeout(WAIT).unwrap();
    assert!(second.batch.shares_storage_with(&second_sink.batch));
    assert_eq!(second.generation, generation);

    let mut history = TraceHistory::new(
        ETH,
        HistoryLimits::new(2 * size_of::<Observed<BudgetedBytes>>(), 2, 1).unwrap(),
    );
    history.append(first.batch).unwrap();
    history.append(second.batch).unwrap();
    let first_page = history
        .page_with(
            PageRequest {
                cursor: None,
                limit: 1,
            },
            |_| true,
        )
        .unwrap();
    assert_eq!(first_page.rows[0].value.as_slice(), &short);
    let second_page = history
        .page_with(
            PageRequest {
                cursor: first_page.next,
                limit: 1,
            },
            |_| true,
        )
        .unwrap();
    let row = second_page.rows[0];
    assert_eq!(row.id, observation(1, &jumbo).id);
    assert_eq!(row.timestamp.domain, ETH_CLOCK);
    assert_eq!(row.timestamp.quality, TimestampQuality::Uncorrelated);
    assert_eq!(row.timestamp.ticks, 101);
    let parsed = EthernetFrame::parse(row.value.as_slice(), FcsPresence::Absent).unwrap();
    assert_eq!(parsed.type_or_length(), TypeOrLength::EtherType(0x0800));
    assert_eq!(parsed.raw_bytes(), &jumbo);
    assert_eq!(
        parsed.raw_bytes().as_ptr(),
        second_sink.batch.events()[0].value.as_slice().as_ptr()
    );
    assert!(second_page.next.is_none());
    assert_eq!(budget.live_bytes(), budget.limit_bytes());
    let done = session.stop();
    assert_eq!(done.phase, SessionPhase::Stopped);
    assert_eq!(done.sources[0].ingest.accepted_events, 2);
    assert!(!done.incomplete_delivery);
    drop(history);
    drop(first_sink);
    assert_eq!(budget.live_bytes(), inline + jumbo.len());
    drop(second_sink);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn payload_budget_rejection_is_visible_and_recovery_preserves_raw_sequence() {
    let config = config(1);
    let bytes = frame::<128>();
    let inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let budget = BatchBudget::new(inline + bytes.len());
    let session = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let rx = session.subscribe(ETH, 1).unwrap();
    let input = session.input();
    let generation = input.generation();
    input.submit(generation, observation(0, &bytes)).unwrap();
    let pinned = rx.recv_timeout(Duration::ZERO).unwrap();
    assert_eq!(
        input.submit(generation, observation(1, &bytes)),
        Err(SessionError::Payload(PayloadError::BudgetExhausted))
    );
    let status = session.status().sources[0];
    assert_eq!(status.payload_rejections, 1);
    assert_eq!(status.budget_rejections, 1);
    assert_eq!(status.ingest.rejected_events, 0);
    assert_eq!(
        status.last_payload_rejection,
        Some(PayloadRejection {
            id: observation(1, &bytes).id,
            error: PayloadError::BudgetExhausted,
        })
    );
    drop(pinned);
    input.submit(generation, observation(2, &bytes)).unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::ZERO).unwrap().batch.events()[0]
            .id
            .sequence,
        2
    );
    assert_eq!(session.stop().sources[0].ingest.accepted_events, 2);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn failed_inline_admission_releases_payload_and_records_existing_loss() {
    let config = config(1);
    let bytes = frame::<128>();
    let inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let budget = BatchBudget::new(inline.max(bytes.len()));
    let session = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let input = session.input();
    assert_eq!(
        input.submit(input.generation(), observation(4, &bytes)),
        Err(SessionError::Ingest(IngestError::BatchBudgetExhausted))
    );
    let status = session.stop().sources[0];
    assert_eq!(status.payload_rejections, 0);
    assert_eq!(status.budget_rejections, 1);
    assert_eq!(status.ingest.rejected_events, 1);
    assert_eq!(status.ingest.last_rejection.unwrap().first_sequence, 4);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn stale_and_invalid_inputs_are_rejected_before_allocation() {
    let config = config(1);
    let budget = BatchBudget::new(4096);
    let first = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let old = first.input();
    first.stop();
    let second = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let current = second.input().clone();
    assert_ne!(old.generation(), current.generation());
    let bytes = frame::<128>();
    assert_eq!(
        current.submit(old.generation(), observation(0, &bytes)),
        Err(SessionError::StaleGeneration)
    );
    assert_eq!(
        old.submit(old.generation(), observation(0, &bytes)),
        Err(SessionError::Stopped)
    );
    let foreign = Observed {
        id: RawEventId {
            source: CAN,
            sequence: 0,
        },
        ..observation(0, &bytes)
    };
    assert_eq!(
        current.submit(current.generation(), foreign),
        Err(SessionError::UnknownSource)
    );
    assert!(matches!(
        current.submit(current.generation(), observation(0, &bytes[..13])),
        Err(SessionError::EthernetFrame(
            EthernetFrameError::TruncatedHeader { .. }
        ))
    ));
    assert_eq!(budget.peak_bytes(), 0);
    assert_eq!(second.stop().sources[0].ingest.accepted_events, 0);
}

#[test]
fn stalled_ethernet_consumer_and_independent_can_session_share_budget() {
    let config = config(1);
    let bytes = frame::<128>();
    let eth_inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let can_inline = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let budget = BatchBudget::new(2 * (eth_inline + bytes.len()) + can_inline);
    let ethernet = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let trace = ethernet.subscribe(ETH, 1).unwrap();
    let stalled = ethernet.subscribe(ETH, 1).unwrap();
    let eth_input = ethernet.input();
    let can = CaptureSession::start(config, budget.clone(), &[CAN]).unwrap();
    let can_rx = can.subscribe(CAN, 1).unwrap();
    let can_input = can.input();
    assert_ne!(eth_input.generation(), can_input.generation());

    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        CAN,
        CAN_CLOCK,
        TimestampResolution::new(1, 1).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();

    for sequence in 0..3 {
        eth_input
            .submit(eth_input.generation(), observation(sequence, &bytes))
            .unwrap();
        let eth = trace.recv_timeout(Duration::ZERO).unwrap();
        assert!(can_input
            .poll_virtual(can_input.generation(), &mut adapter, 25)
            .unwrap());
        let can_batch = can_rx.recv_timeout(Duration::ZERO).unwrap();
        assert_eq!(eth.batch.events()[0].timestamp.domain, ETH_CLOCK);
        assert_eq!(can_batch.batch.events()[0].timestamp.domain, CAN_CLOCK);
        assert_eq!(can_batch.batch.events()[0].id.sequence, sequence);
        assert!(budget.live_bytes() <= budget.limit_bytes());
    }
    assert_eq!(stalled.status().unwrap().overflow_events, 2);
    assert_eq!(ethernet.status().sources[0].payload_rejections, 0);
    let done = ethernet.stop();
    assert!(done.incomplete_delivery);
    assert_eq!(stalled.status().unwrap().discarded_events, 1);
    assert_eq!(can.stop().sources[0].ingest.accepted_events, 3);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn explicitly_protected_can_reserve_survives_synthetic_ethernet_exhaustion() {
    let config = config(1);
    let bytes = frame::<128>();
    let eth_inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let can_inline = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let common = eth_inline + bytes.len();
    let manager =
        ResourceManager::new(MemoryProfile::new(common + can_inline, can_inline, 0).unwrap());
    // The test explicitly treats synthetic capture as flexible work, not
    // as a competing claimant on the protected capture-class reserve.
    let ethernet =
        EthernetCaptureSession::start(config, manager.flexible_budget(), &[ETH]).unwrap();
    let stalled = ethernet.subscribe(ETH, 1).unwrap();
    let eth_input = ethernet.input();
    eth_input
        .submit(eth_input.generation(), observation(0, &bytes))
        .unwrap();
    assert_eq!(manager.usage().shared.live_bytes, common);
    assert_eq!(
        eth_input.submit(eth_input.generation(), observation(1, &bytes)),
        Err(SessionError::Payload(PayloadError::BudgetExhausted))
    );

    let can = CaptureSession::start(config, manager.capture_budget(), &[CAN]).unwrap();
    let can_rx = can.subscribe(CAN, 1).unwrap();
    let input = can.input();
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        CAN,
        CAN_CLOCK,
        TimestampResolution::new(1, 1).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();
    for _ in 0..3 {
        assert!(input
            .poll_virtual(input.generation(), &mut adapter, 25)
            .unwrap());
        let pinned = can_rx.recv_timeout(Duration::ZERO).unwrap();
        assert_eq!(manager.usage().capture_reserve.live_bytes, can_inline);
        assert_eq!(manager.usage().live_bytes(), common + can_inline);
        drop(pinned);
        assert_eq!(manager.usage().live_bytes(), common);
    }
    assert_eq!(can.stop().sources[0].ingest.accepted_events, 3);
    assert_eq!(ethernet.stop().sources[0].payload_rejections, 1);
    assert_eq!(stalled.status().unwrap().discarded_events, 1);
    assert_eq!(manager.usage().live_bytes(), 0);
}

#[test]
fn provider_contract_checks_version_and_disablement_before_start() {
    let host = CaptureProviders::default();
    let config = config(1);
    let budget = BatchBudget::new(4096);
    let ids: Vec<_> = host.discover().map(|provider| provider.id).collect();
    assert_eq!(ids, [ProviderId::VirtualCan]);
    assert!(matches!(
        host.start(
            ProviderId::SyntheticEthernet,
            CONTRACT_VERSION,
            config,
            budget.clone(),
            &[ETH],
        ),
        Err(ProviderError::Disabled(ProviderId::SyntheticEthernet))
    ));
    assert!(matches!(
        host.start(
            ProviderId::VirtualCan,
            CONTRACT_VERSION + 1,
            config,
            budget.clone(),
            &[CAN],
        ),
        Err(ProviderError::IncompatibleVersion { .. })
    ));
    assert_eq!(budget.peak_bytes(), 0);

    let StartedProvider::Can(can) = host
        .start(
            ProviderId::VirtualCan,
            CONTRACT_VERSION,
            config,
            budget.clone(),
            &[CAN],
        )
        .unwrap()
    else {
        panic!("wrong transport");
    };
    let rx = can.subscribe(CAN, 1).unwrap();
    let input = can.input();
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        CAN,
        CAN_CLOCK,
        TimestampResolution::new(1, 1).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();
    assert!(input
        .poll_virtual(input.generation(), &mut adapter, 0)
        .unwrap());
    assert_eq!(rx.recv_timeout(WAIT).unwrap().batch.len(), 1);
    assert_eq!(can.stop().sources[0].ingest.accepted_events, 1);

    let enabled = CaptureProviders::new(true);
    let descriptors: Vec<_> = enabled.discover().collect();
    assert_eq!(descriptors.len(), 2);
    assert_eq!(descriptors[0].id, ProviderId::VirtualCan);
    assert_eq!(descriptors[1].id, ProviderId::SyntheticEthernet);
    for descriptor in descriptors {
        assert_eq!(descriptor.contract_version, CONTRACT_VERSION);
        assert!(descriptor.capture && descriptor.loss_reporting);
        assert!(descriptor.synthetic_timestamps);
        assert!(!descriptor.transmit && !descriptor.physical_device);
    }
    let StartedProvider::Ethernet(ethernet) = enabled
        .start(
            ProviderId::SyntheticEthernet,
            CONTRACT_VERSION,
            config,
            budget.clone(),
            &[ETH],
        )
        .unwrap()
    else {
        panic!("wrong transport");
    };
    let rx = ethernet.subscribe(ETH, 1).unwrap();
    let input = ethernet.input();
    let bytes = frame::<128>();
    input
        .submit(input.generation(), observation(0, &bytes))
        .unwrap();
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap().batch.events()[0]
            .value
            .as_slice(),
        &bytes
    );
    assert_eq!(ethernet.stop().sources[0].ingest.accepted_events, 1);
    assert_eq!(budget.live_bytes(), 0);
}
