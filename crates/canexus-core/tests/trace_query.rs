//! Tests for the retained-view hand-off used by whole-history queries.

use std::{thread, time::Duration};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::reader::CancelToken,
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, TraceHistory},
    trace_query::{HistoryProbe, ProbeError, RetainedView},
    SourceId,
};

fn event(sequence: u64) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(3),
            sequence,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x10).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[1],
        )
        .unwrap(),
    }
}

fn batch(first: u64, count: u64) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(count as usize, 1, 1).unwrap();
    let mut ingest = BoundedIngest::new(SourceId::new(3), config);
    let (_id, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for sequence in first..first + count {
        ingest.push(event(sequence)).unwrap();
    }
    ingest.shutdown().unwrap();
    receiver.recv().unwrap()
}

fn history(batches: u64) -> TraceHistory<CanFrame> {
    let limits = HistoryLimits::new(1 << 20, 64, 16).unwrap();
    let mut history = TraceHistory::new(SourceId::new(3), limits);
    for index in 0..batches {
        history.append(batch(index * 4 + 10, 4)).unwrap();
    }
    history
}

#[test]
fn view_finds_events_by_sequence_and_reports_bounds() {
    let history = history(5);
    let view = RetainedView::from_history(&history);
    assert_eq!(view.len(), 20);
    assert_eq!(view.oldest_sequence(), Some(10));
    assert_eq!(view.newest_sequence(), Some(29));
    for sequence in 10..30 {
        assert_eq!(
            view.event_by_sequence(sequence).unwrap().id.sequence,
            sequence
        );
    }
    assert!(view.event_by_sequence(9).is_none());
    assert!(view.event_by_sequence(30).is_none());
    let empty = RetainedView::from_history(&TraceHistory::<CanFrame>::new(
        SourceId::new(3),
        HistoryLimits::new(1024, 1, 1).unwrap(),
    ));
    assert!(empty.is_empty() && empty.event_by_sequence(0).is_none());
}

#[test]
fn view_is_a_snapshot_unaffected_by_later_appends() {
    let mut history = history(2);
    let view = RetainedView::from_history(&history);
    history.append(batch(100, 4)).unwrap();
    assert_eq!(view.newest_sequence(), Some(17));
    assert_eq!(
        RetainedView::from_history(&history).newest_sequence(),
        Some(103)
    );
}

#[test]
fn probe_serves_a_waiting_reader_and_close_releases_it() {
    let probe = HistoryProbe::<CanFrame>::new();
    let history = history(3);
    assert!(!probe.has_request());
    probe.serve(&history);
    let ticket = probe.request().unwrap();
    assert!(probe.has_request());
    probe.serve(&history);
    assert!(!probe.has_request());
    let view = ticket
        .wait(&CancelToken::new(), Duration::from_secs(5))
        .unwrap();
    assert_eq!(view.len(), 12);

    let waiting = probe.request().unwrap();
    let closer = probe.clone();
    thread::spawn(move || closer.close());
    assert_eq!(
        waiting
            .wait(&CancelToken::new(), Duration::from_secs(5))
            .err(),
        Some(ProbeError::Closed)
    );
    assert_eq!(probe.request().err(), Some(ProbeError::Closed));
}

#[test]
fn probe_wait_honours_cancel_and_timeout() {
    let probe = HistoryProbe::<CanFrame>::new();
    let ticket = probe.request().unwrap();
    assert_eq!(
        ticket
            .wait(&CancelToken::new(), Duration::from_millis(20))
            .err(),
        Some(ProbeError::TimedOut)
    );
    let cancel = CancelToken::new();
    cancel.cancel();
    assert_eq!(
        ticket.wait(&cancel, Duration::from_secs(5)).err(),
        Some(ProbeError::Cancelled)
    );
}

#[test]
fn independent_sequence_page_tickets_are_bounded_and_served_separately() {
    use canexus_core::{
        trace_history::SequenceAnchor,
        trace_query::{SequencePageError, MAX_PENDING_SEQUENCE_PAGES},
    };
    let history = history(5);
    let probe = HistoryProbe::new();
    let a = probe.request_page(SequenceAnchor::Latest, 3).unwrap();
    let b = probe
        .request_page(SequenceAnchor::AtOrAfter(11), 4)
        .unwrap();
    assert!(a.poll().unwrap().is_none());
    probe.serve_pages(&history);
    assert_eq!(
        a.poll()
            .unwrap()
            .unwrap()
            .iter()
            .map(|row| row.id.sequence)
            .collect::<Vec<_>>(),
        vec![27, 28, 29]
    );
    assert_eq!(
        b.poll()
            .unwrap()
            .unwrap()
            .iter()
            .map(|row| row.id.sequence)
            .collect::<Vec<_>>(),
        vec![11, 12, 13, 14]
    );
    let invalid = probe.request_page(SequenceAnchor::Latest, 17).unwrap();
    probe.serve_pages(&history);
    assert!(matches!(
        invalid.poll(),
        Err(SequencePageError::InvalidPage(_))
    ));
    let tickets: Vec<_> = (0..MAX_PENDING_SEQUENCE_PAGES)
        .map(|_| probe.request_page(SequenceAnchor::Latest, 1).unwrap())
        .collect();
    assert!(matches!(
        probe.request_page(SequenceAnchor::Latest, 1),
        Err(SequencePageError::Busy)
    ));
    probe.close();
    assert!(matches!(tickets[0].poll(), Err(SequencePageError::Closed)));
}
