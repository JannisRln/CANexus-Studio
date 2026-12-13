//! Reproducible, hardware-free publication comparison; not a line-rate claim.

#![cfg(feature = "publication-benchmark")]

use std::time::{Duration, Instant};

use canexus_core::{
    can::CanFrame,
    event::{
        ethernet::synthetic::{EthernetFixture, VirtualEthernetAdapter},
        ChannelId, EventDirection,
    },
    ingest::{BatchBudget, BoundedIngest, BudgetedBytes, IngestConfig},
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider, CONTRACT_VERSION},
        FlushClock, PublicationLatency, SessionConfig,
    },
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter, VirtualCanFixture},
    SourceId,
};

const EVENTS: usize = 16_384;
const BATCH: usize = 64;
const CAN: SourceId = SourceId::new(1);
const ETH: SourceId = SourceId::new(8);
const WAIT: Duration = Duration::from_secs(5);

struct Measurement {
    elapsed: Duration,
    managed_peak: usize,
    can_latency: PublicationLatency,
    ethernet_latency: Option<PublicationLatency>,
}

fn measure(
    mixed: bool,
    can_script: &[VirtualCanFixture],
    ethernet_script: &[EthernetFixture<'_>],
) -> Measurement {
    let config = SessionConfig {
        ingest: IngestConfig::new(BATCH, 1, 1).unwrap(),
        flush_after: Duration::from_secs(1),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let can_inline = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let eth_inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let eth_backing = BATCH * ethernet_script[0].bytes.len();
    let budget = BatchBudget::new(can_inline + eth_inline + eth_backing);
    let providers = CaptureProviders::new(mixed);
    let StartedProvider::Can(can) = providers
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
    let can_rx = can.subscribe(CAN, 1).unwrap();
    let can_input = can.input();
    let mut can_adapter = VirtualCanAdapter::new(
        CAN,
        ClockDomainId::new(1),
        TimestampResolution::new(1, 1).unwrap(),
        can_script,
    )
    .unwrap();
    can_adapter.start().unwrap();

    let mut ethernet = if mixed {
        let StartedProvider::Ethernet(session) = providers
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
        let receiver = session.subscribe(ETH, 1).unwrap();
        let input = session.input();
        let mut adapter = VirtualEthernetAdapter::new(
            ETH,
            ClockDomainId::new(2),
            TimestampResolution::new(125, 2).unwrap(),
            ethernet_script,
        )
        .unwrap();
        adapter.start().unwrap();
        Some((session, receiver, input, adapter))
    } else {
        None
    };

    let began = Instant::now();
    for index in 0..EVENTS {
        assert!(can_input
            .poll_virtual(can_input.generation(), &mut can_adapter, index as u64)
            .unwrap());
        if let Some((_, _, input, adapter)) = &mut ethernet {
            assert!(input
                .poll_virtual(input.generation(), adapter, index as u64)
                .unwrap());
        }
        if (index + 1).is_multiple_of(BATCH) {
            let delivery = can_rx.recv_timeout(WAIT).unwrap();
            assert_eq!(delivery.batch.len(), BATCH);
            assert_eq!(delivery.batch.events()[BATCH - 1].id.sequence, index as u64);
            if let Some((_, receiver, _, _)) = &ethernet {
                let delivery = receiver.recv_timeout(WAIT).unwrap();
                assert_eq!(delivery.batch.len(), BATCH);
                assert_eq!(delivery.batch.events()[BATCH - 1].id.sequence, index as u64);
            }
        }
    }
    let elapsed = began.elapsed();
    let can_status = can.stop();
    assert_eq!(can_status.sources[0].ingest.accepted_events, EVENTS as u64);
    assert_eq!(can_status.sources[0].budget_rejections, 0);
    assert!(!can_status.incomplete_delivery);
    let can_latency = can.publication_latency();
    assert_eq!(can_latency.samples(), EVENTS as u64);

    let ethernet_latency = ethernet.map(|(session, _, _, _)| {
        let status = session.stop();
        assert_eq!(status.sources[0].ingest.accepted_events, EVENTS as u64);
        assert_eq!(status.sources[0].budget_rejections, 0);
        assert!(!status.incomplete_delivery);
        let latency = session.publication_latency();
        assert_eq!(latency.samples(), EVENTS as u64);
        latency
    });
    let managed_peak = budget.peak_bytes();
    assert_eq!(
        managed_peak,
        if mixed {
            can_inline + eth_inline + eth_backing
        } else {
            can_inline
        }
    );
    assert_eq!(budget.live_bytes(), 0);
    Measurement {
        elapsed,
        managed_peak,
        can_latency,
        ethernet_latency,
    }
}

fn print_latency(name: &str, latency: &PublicationLatency) {
    println!(
        "{name}: samples={} p95_us={:?} p99_us={:?} at_or_above_10ms={}",
        latency.samples(),
        latency.percentile_bounds_us(95),
        latency.percentile_bounds_us(99),
        latency.overflows()
    );
}

#[test]
fn comparative_publication_report() {
    // Fixture allocations and validation are outside the measured interval.
    let can_examples = fixtures::mixed_classic_fd();
    let can_script: Vec<_> = (0..EVENTS)
        .map(|index| VirtualCanFixture {
            at_tick: index as u64,
            ..can_examples[index % can_examples.len()]
        })
        .collect();
    // Keep the original 1514-byte comparison and exercise both extremes of
    // the existing fixture's supported payload range without changing CAN.
    for (mixed, frame_bytes, scenario) in [
        (false, 1514, "can-only"),
        (true, 1514, "mixed"),
        (true, 60, "mixed-60"),
        (true, 9014, "mixed-9014"),
    ] {
        let mut bytes = vec![0x5a; frame_bytes];
        bytes[12..14].copy_from_slice(&0x0800_u16.to_be_bytes());
        let ethernet_script: Vec<_> = (0..EVENTS)
            .map(|index| EthernetFixture {
                at_tick: index as u64,
                channel: ChannelId::new(3),
                direction: EventDirection::Rx,
                bytes: &bytes,
            })
            .collect();
        let result = measure(mixed, &can_script, &ethernet_script);
        let total = if mixed { EVENTS * 2 } else { EVENTS };
        let seconds = result.elapsed.as_secs_f64();
        println!(
            "{scenario}: elapsed={seconds:.6}s can_events_per_second={:.0} total_events_per_second={:.0} managed_peak_bytes={} losses=0",
            EVENTS as f64 / seconds,
            total as f64 / seconds,
            result.managed_peak
        );
        println!(
            "{scenario}: ethernet_payload_bytes={} events_per_batch={BATCH}",
            if mixed { EVENTS * frame_bytes } else { 0 }
        );
        print_latency("CAN", &result.can_latency);
        if let Some(latency) = &result.ethernet_latency {
            print_latency("Ethernet", latency);
        }
    }
}
