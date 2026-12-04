//! Generic Trace retention must preserve typed variable-length payload leases.

use std::mem::size_of;

use canexus_core::{
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, BudgetedBytes, IngestConfig, OverflowPolicy},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{EventFilter, HistoryLimits, PageRequest, TraceHistory},
    SourceId,
};

#[test]
fn evicted_variable_payload_remains_charged_until_independent_consumer_releases_it() {
    let source = SourceId::new(8);
    let config = IngestConfig::new(1, 2, 2).unwrap();
    let inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(2 * inline + 80 + 1500);
    let mut ingest = BoundedIngest::with_budget(source, config, budget.clone()).unwrap();
    let (_, trace) = ingest.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
    let (_, sink) = ingest.subscribe(OverflowPolicy::FailConsumer, 2).unwrap();
    ingest.start().unwrap();

    let short = [0x12; 80];
    let long = [0x34; 1500];
    for (sequence, data) in [(0, short.as_slice()), (1, long.as_slice())] {
        let payload = BudgetedBytes::try_from_slice(&budget, data).unwrap();
        ingest
            .push(Observed {
                id: RawEventId { source, sequence },
                channel: ChannelId::new(3),
                timestamp: EventTimestamp::new(
                    sequence + 100,
                    ClockDomainId::new(9),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                direction: EventDirection::Rx,
                value: payload,
            })
            .unwrap();
    }
    ingest.shutdown().unwrap();
    drop(ingest);

    let mut history = TraceHistory::new(
        source,
        HistoryLimits::new(size_of::<Observed<BudgetedBytes>>(), 1, 1).unwrap(),
    );
    let first = sink.try_recv().unwrap();
    let second = sink.try_recv().unwrap();
    let short_trace = trace.try_recv().unwrap();
    let long_trace = trace.try_recv().unwrap();
    assert!(first.shares_storage_with(&short_trace));
    assert!(second.shares_storage_with(&long_trace));

    history.append(short_trace).unwrap();
    assert_eq!(history.append(long_trace).unwrap().evicted_events, 1);
    assert_eq!(history.stats().retained_events, 1);
    assert_eq!(first.events()[0].value.as_slice(), &short);
    assert_eq!(budget.live_bytes(), budget.limit_bytes());

    drop(first);
    assert_eq!(budget.live_bytes(), inline + 1500);
    {
        let filter = EventFilter {
            channel: Some(ChannelId::new(3)),
            ..EventFilter::default()
        };
        let page = history
            .page_with(
                PageRequest {
                    cursor: None,
                    limit: 1,
                },
                |event| filter.matches(event),
            )
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert!(page.next.is_none());
        let event = page.rows[0];
        assert_eq!(event.id.source, source);
        assert_eq!(event.id.sequence, 1);
        assert_eq!(event.timestamp.ticks, 101);
        assert_eq!(event.timestamp.domain, ClockDomainId::new(9));
        assert_eq!(event.timestamp.quality, TimestampQuality::Uncorrelated);
        assert_eq!(event.value.as_slice(), &long);
        assert_eq!(
            event.value.as_slice().as_ptr(),
            second.events()[0].value.as_slice().as_ptr()
        );
    }

    drop(history);
    assert_eq!(budget.live_bytes(), inline + 1500);
    drop(second);
    assert_eq!(budget.live_bytes(), 0);
}
