use std::{collections::VecDeque, io, mem::size_of, sync::mpsc::TryRecvError, time::Duration};

use canexus_core::{
    can::CanFrame,
    event::{
        ethernet::{
            synthetic::{
                EthernetFixture, PollOutcome, SourceLoss, SourceLossReason, SyntheticError,
                SyntheticEthernet,
            },
            EthernetFrame, EthernetFrameError, FcsPresence, TypeOrLength,
        },
        ChannelId, EventDirection, Observed, RawEventId,
    },
    ingest::{
        BatchBudget, BoundedIngest, BudgetedBytes, BudgetedPayloadIngest, ConsumerState,
        IngestConfig, IngestError, IngestState, OverflowPolicy, PayloadAdmissionError,
        PayloadError, SharedBatch,
    },
    recording::{Recorder, RecordingFailure, RecordingPhase, RecordingWriter},
    time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, PageRequest, TraceHistory},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(8);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);

fn frame<const N: usize>() -> [u8; N] {
    let mut bytes = [0x5a; N];
    bytes[..6].fill(0xff);
    bytes[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
    bytes[12..14].copy_from_slice(&0x0800_u16.to_be_bytes());
    bytes
}

fn fixture(tick: u64, bytes: &[u8]) -> EthernetFixture<'_> {
    EthernetFixture {
        at_tick: tick,
        channel: ChannelId::new(3),
        direction: EventDirection::Rx,
        bytes,
    }
}

fn capture<'a>(
    script: &'a [EthernetFixture<'a>],
    config: IngestConfig,
    budget: BatchBudget,
) -> Result<SyntheticEthernet<'a>, SyntheticError> {
    SyntheticEthernet::new(
        SOURCE,
        DOMAIN,
        TimestampResolution::new(125, 2).unwrap(),
        script,
        config,
        budget,
    )
}

fn id(sequence: u64) -> RawEventId {
    RawEventId {
        source: SOURCE,
        sequence,
    }
}

#[test]
fn shared_capture_reaches_paginated_trace_and_independent_sink() {
    let short = frame::<60>();
    let long = frame::<1514>();
    let jumbo = frame::<9014>();
    let script = [
        fixture(1, &short),
        fixture(10, &long),
        EthernetFixture {
            direction: EventDirection::Tx,
            ..fixture(10, &jumbo)
        },
    ];
    let config = IngestConfig::new(2, 2, 2).unwrap();
    let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(2 * inline + short.len() + long.len() + jumbo.len());
    let mut source = capture(&script, config, budget.clone()).unwrap();
    let (_, trace) = source.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
    let (_, sink) = source.subscribe(OverflowPolicy::FailConsumer, 2).unwrap();
    source.start().unwrap();

    assert_eq!(source.poll(0), Ok(PollOutcome::Idle));
    assert_eq!(source.poll(1), Ok(PollOutcome::Accepted(id(0))));
    assert!(matches!(trace.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(source.poll(9), Ok(PollOutcome::Idle));
    assert_eq!(source.poll(10), Ok(PollOutcome::Accepted(id(1))));
    assert_eq!(source.poll(10), Ok(PollOutcome::Accepted(id(2))));
    assert_eq!(source.poll(10), Ok(PollOutcome::Idle));
    assert_eq!(source.remaining(), 0);
    source.stop().unwrap();
    assert_eq!(source.health().attempted, 3);
    assert_eq!(source.health().lost, 0);
    assert_eq!(source.health().ingest.accepted_events, 3);
    assert_eq!(source.health().ingest.published_batches, 2);

    let mut history = TraceHistory::new(
        SOURCE,
        HistoryLimits::new(3 * size_of::<Observed<BudgetedBytes>>(), 2, 1).unwrap(),
    );
    let first = sink.try_recv().unwrap();
    let last = sink.try_recv().unwrap();
    let first_trace = trace.try_recv().unwrap();
    let last_trace = trace.try_recv().unwrap();
    assert!(first.shares_storage_with(&first_trace));
    assert!(last.shares_storage_with(&last_trace));
    history.append(first_trace).unwrap();
    history.append(last_trace).unwrap();
    assert!(matches!(trace.try_recv(), Err(TryRecvError::Disconnected)));
    assert_eq!(budget.live_bytes(), budget.limit_bytes());

    let mut cursor = None;
    for (sequence, expected) in [short.as_slice(), long.as_slice(), jumbo.as_slice()]
        .into_iter()
        .enumerate()
    {
        let page = history
            .page_with(PageRequest { cursor, limit: 1 }, |_| true)
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        let event = page.rows[0];
        let reference = if sequence < 2 {
            &first.events()[sequence]
        } else {
            &last.events()[0]
        };
        assert_eq!(event.id, id(sequence as u64));
        assert_eq!(event.channel, ChannelId::new(3));
        assert_eq!(event.timestamp.domain, DOMAIN);
        assert_eq!(event.timestamp.origin, TimestampOrigin::Synthetic);
        assert_eq!(event.timestamp.quality, TimestampQuality::Uncorrelated);
        assert_eq!(event.timestamp.ticks, script[sequence].at_tick);
        assert_eq!(event.direction, script[sequence].direction);
        let parsed = EthernetFrame::parse(event.value.as_slice(), FcsPresence::Absent).unwrap();
        assert_eq!(parsed.type_or_length(), TypeOrLength::EtherType(0x0800));
        assert_eq!(parsed.raw_bytes(), expected);
        assert_eq!(
            parsed.raw_bytes().as_ptr(),
            reference.value.as_slice().as_ptr()
        );
        cursor = page.next;
    }
    assert!(cursor.is_none());
    drop(history);
    assert_eq!(budget.live_bytes(), budget.limit_bytes());
    drop(first);
    assert_eq!(budget.live_bytes(), inline + jumbo.len());
    drop(last);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn payload_exhaustion_consumes_sequence_and_recovers_after_release() {
    let bytes = frame::<60>();
    let script = [fixture(0, &bytes), fixture(0, &bytes), fixture(0, &bytes)];
    let config = IngestConfig::new(1, 1, 1).unwrap();
    let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(inline + bytes.len());
    let mut source = capture(&script, config, budget.clone()).unwrap();
    let (_, rx) = source.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    source.start().unwrap();
    assert_eq!(source.poll(0), Ok(PollOutcome::Accepted(id(0))));
    let pinned = rx.try_recv().unwrap();
    let loss = SourceLoss {
        id: id(1),
        reason: SourceLossReason::Payload(PayloadError::BudgetExhausted),
    };
    assert_eq!(source.poll(0), Ok(PollOutcome::Lost(loss)));
    assert_eq!(source.health().last_loss, Some(loss));
    assert_eq!(source.health().ingest.rejected_events, 0);
    drop(pinned);
    assert_eq!(source.poll(0), Ok(PollOutcome::Accepted(id(2))));
    assert_eq!(source.health().attempted, 3);
    assert_eq!(source.health().lost, 1);
    assert_eq!(source.health().ingest.accepted_events, 2);
    source.stop().unwrap();
    assert_eq!(rx.try_recv().unwrap().events()[0].id, id(2));
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn inline_admission_failure_releases_payload_credit() {
    let bytes = frame::<60>();
    let script = [fixture(0, &bytes)];
    let config = IngestConfig::new(1, 1, 1).unwrap();
    let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(inline.max(bytes.len()));
    let mut source = capture(&script, config, budget.clone()).unwrap();
    source.start().unwrap();
    let loss = SourceLoss {
        id: id(0),
        reason: SourceLossReason::Admission(PayloadAdmissionError::Ingest(
            IngestError::BatchBudgetExhausted,
        )),
    };
    assert_eq!(source.poll(0), Ok(PollOutcome::Lost(loss)));
    assert_eq!(source.health().ingest.rejected_events, 1);
    assert_eq!(source.health().last_loss, Some(loss));
    assert_eq!(budget.live_bytes(), 0);
    source.stop().unwrap();
}

#[test]
fn stalled_ethernet_sink_does_not_block_trace_or_can_with_budget_headroom() {
    let bytes = frame::<128>();
    let script = [fixture(0, &bytes), fixture(1, &bytes), fixture(2, &bytes)];
    let config = IngestConfig::new(1, 1, 2).unwrap();
    let eth_inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
    let can_inline = BoundedIngest::<CanFrame>::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(2 * (eth_inline + bytes.len()) + can_inline);
    let mut source = capture(&script, config, budget.clone()).unwrap();
    let (_, trace) = source.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    let (sink_id, sink) = source.subscribe(OverflowPolicy::FailConsumer, 1).unwrap();
    source.start().unwrap();

    let can_source = SourceId::new(1);
    let can_domain = ClockDomainId::new(2);
    let can_fixtures = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        can_source,
        can_domain,
        TimestampResolution::new(1, 1).unwrap(),
        &can_fixtures,
    )
    .unwrap();
    let mut can = BoundedIngest::with_budget(can_source, config, budget.clone()).unwrap();
    let (_, can_rx) = can.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    adapter.start().unwrap();
    can.start().unwrap();
    adapter.advance_to(25).unwrap();

    for tick in 0..3 {
        assert_eq!(source.poll(tick), Ok(PollOutcome::Accepted(id(tick))));
        let eth = trace.try_recv().unwrap();
        let event = adapter.next_due().unwrap().unwrap();
        can.push(event).unwrap();
        let can_batch = can_rx.try_recv().unwrap();
        assert_eq!(can_batch.events()[0].timestamp.domain, can_domain);
        assert_eq!(eth.events()[0].timestamp.domain, DOMAIN);
        assert_eq!(eth.events()[0].id.sequence, tick);
        assert_eq!(can_batch.events()[0].id.sequence, tick);
        assert!(budget.live_bytes() <= budget.limit_bytes());
    }
    assert_eq!(source.health().lost, 0);
    let status = source.consumer_snapshot(sink_id).unwrap();
    assert_eq!(status.state, ConsumerState::Failed);
    assert_eq!(status.stats.dropped_events, 2);
    assert_eq!(status.stats.queued_events, 1);
    assert_eq!(status.stats.last_loss.unwrap().last_sequence, 2);
    assert_eq!(can.stats().accepted_events, 3);
    source.stop().unwrap();
    can.shutdown().unwrap();
    assert_eq!(budget.live_bytes(), eth_inline + bytes.len());
    drop(sink.try_recv().unwrap());
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn invalid_scripts_and_lifecycle_errors_do_not_capture() {
    let bytes = frame::<60>();
    let config = IngestConfig::new(2, 1, 1).unwrap();
    let budget = BatchBudget::new(4096);
    let unsorted = [fixture(2, &bytes), fixture(1, &bytes)];
    assert!(matches!(
        capture(&unsorted, config, budget.clone()),
        Err(SyntheticError::UnsortedFixture { index: 1 })
    ));
    let invalid = [fixture(0, &bytes[..13])];
    assert!(matches!(
        capture(&invalid, config, budget.clone()),
        Err(SyntheticError::InvalidFrame {
            index: 0,
            error: EthernetFrameError::TruncatedHeader { .. },
        })
    ));
    let script = [fixture(1, &bytes), fixture(2, &bytes)];
    let mut source = capture(&script, config, budget.clone()).unwrap();
    assert_eq!(source.state(), IngestState::Ready);
    assert_eq!(source.poll(1), Err(IngestError::NotRunning.into()));
    assert_eq!(source.now_ticks(), 0);
    let (_, rx) = source.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    source.start().unwrap();
    assert_eq!(source.start(), Err(IngestError::NotReady));
    assert_eq!(source.poll(1), Ok(PollOutcome::Accepted(id(0))));
    assert_eq!(source.poll(0), Err(SyntheticError::ClockMovedBackwards));
    assert_eq!(source.now_ticks(), 1);
    assert!(source.flush().unwrap());
    assert!(!source.flush().unwrap());
    source.stop().unwrap();
    assert_eq!(source.state(), IngestState::Stopped);
    assert_eq!(source.remaining(), 1);
    assert_eq!(source.poll(2), Err(IngestError::Stopped.into()));
    assert_eq!(source.start(), Err(IngestError::Stopped));
    assert_eq!(rx.try_recv().unwrap().events()[0].id, id(0));
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    assert_eq!(budget.live_bytes(), 0);
}

struct CheckingWriter {
    expected: VecDeque<SharedBatch<BudgetedBytes>>,
}

impl RecordingWriter<BudgetedBytes> for CheckingWriter {
    fn write_batch(&mut self, batch: &SharedBatch<BudgetedBytes>) -> io::Result<()> {
        let expected = self.expected.pop_front().expect("expected batch");
        assert!(expected.shares_storage_with(batch));
        for event in batch.events() {
            let frame = EthernetFrame::parse(event.value.as_slice(), FcsPresence::Absent).unwrap();
            assert_eq!(frame.type_or_length(), TypeOrLength::EtherType(0x0800));
            assert!(frame.payload().len() > 64);
        }
        Ok(())
    }

    fn finalize(&mut self) -> io::Result<()> {
        assert!(self.expected.is_empty());
        Ok(())
    }
}

#[test]
fn recorder_contract_accepts_same_ethernet_backing_as_trace() {
    let short = frame::<128>();
    let long = frame::<1514>();
    let script = [fixture(1, &short), fixture(2, &long)];
    let config = IngestConfig::new(1, 2, 2).unwrap();
    let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(2 * inline + short.len() + long.len());
    let mut source = capture(&script, config, budget.clone()).unwrap();
    let (_, trace) = source.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
    let (_, sink) = source.subscribe(OverflowPolicy::FailConsumer, 2).unwrap();
    source.start().unwrap();
    assert_eq!(source.poll(1), Ok(PollOutcome::Accepted(id(0))));
    assert_eq!(source.poll(2), Ok(PollOutcome::Accepted(id(1))));
    source.stop().unwrap();

    let expected = VecDeque::from([trace.try_recv().unwrap(), trace.try_recv().unwrap()]);
    let mut recorder = Recorder::start(CheckingWriter { expected }, 2, 1).unwrap();
    recorder.try_submit(sink.try_recv().unwrap()).unwrap();
    recorder.try_submit(sink.try_recv().unwrap()).unwrap();
    let status = recorder.finish(Duration::from_secs(5));
    assert_eq!(status.phase, RecordingPhase::Complete);
    assert_eq!(status.written_events, 2);
    assert_eq!(status.accepted_events, 2);
    assert!(status.worker_exited);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn source_loss_must_fence_recording_before_finish() {
    let bytes = frame::<128>();
    let script = [fixture(0, &bytes)];
    let config = IngestConfig::new(1, 1, 1).unwrap();
    let inline = BudgetedPayloadIngest::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(inline.max(bytes.len()));
    let mut source = capture(&script, config, budget.clone()).unwrap();
    source.start().unwrap();
    assert!(matches!(source.poll(0), Ok(PollOutcome::Lost(_))));
    source.stop().unwrap();
    let mut recorder = Recorder::start(
        CheckingWriter {
            expected: VecDeque::new(),
        },
        1,
        1,
    )
    .unwrap();
    assert!(recorder.report_upstream_loss(source.health().lost));
    let status = recorder.finish(Duration::from_secs(5));
    assert_eq!(
        status.phase,
        RecordingPhase::Incomplete(RecordingFailure::UpstreamLoss)
    );
    assert_eq!(status.upstream_lost_events, 1);
    assert!(status.worker_exited);
    assert_eq!(budget.live_bytes(), 0);
}
