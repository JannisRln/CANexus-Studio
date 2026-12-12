use std::{
    io,
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{Recorder, RecordingFailure, RecordingPhase, RecordingWriter, SubmitError},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const WAIT: Duration = Duration::from_secs(5);
const SOURCE: SourceId = SourceId::new(1);

fn event(sequence: u64) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: ChannelId::new(2),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[0x42],
        )
        .unwrap(),
    }
}

fn batch(events: usize) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(events, 1, 1).unwrap();
    let mut ingest = BoundedIngest::new(SOURCE, config);
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for sequence in 0..events {
        ingest.push(event(sequence as u64)).unwrap();
    }
    receiver.recv_timeout(WAIT).unwrap()
}

#[derive(Default)]
struct Output {
    events: Vec<Observed<CanFrame>>,
    finalized: usize,
}

#[derive(Default)]
struct Writer {
    output: Arc<Mutex<Output>>,
    gate: Option<(Sender<()>, Receiver<()>)>,
    finalize_gate: Option<(Sender<()>, Receiver<()>)>,
    write_error: bool,
    finalize_error: bool,
    panic_on_write: bool,
}

impl RecordingWriter<CanFrame> for Writer {
    fn write_batch(&mut self, batch: &SharedBatch<CanFrame>) -> io::Result<()> {
        if let Some((entered, release)) = self.gate.take() {
            entered.send(()).unwrap();
            release.recv_timeout(WAIT).unwrap();
        }
        assert!(!self.panic_on_write, "injected writer panic");
        if self.write_error {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        self.output
            .lock()
            .unwrap()
            .events
            .extend_from_slice(batch.events());
        Ok(())
    }

    fn finalize(&mut self) -> io::Result<()> {
        if let Some((entered, release)) = self.finalize_gate.take() {
            entered.send(()).unwrap();
            release.recv_timeout(WAIT).unwrap();
        }
        if self.finalize_error {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        self.output.lock().unwrap().finalized += 1;
        Ok(())
    }
}

fn gated_writer() -> (Writer, Receiver<()>, Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    (
        Writer {
            gate: Some((entered_tx, release_rx)),
            ..Writer::default()
        },
        entered_rx,
        release_tx,
    )
}

#[test]
fn ordered_drain_finalizes_once_and_rejects_late_input() {
    let writer = Writer::default();
    let output = Arc::clone(&writer.output);
    let mut recorder = Recorder::start(writer, 4, 2).unwrap();
    for count in [1, 2, 1] {
        recorder.try_submit(batch(count)).unwrap();
    }
    let complete = recorder.finish(WAIT);
    assert_eq!(complete.phase, RecordingPhase::Complete);
    assert!(complete.worker_exited);
    assert_eq!(complete.accepted_events, 4);
    assert_eq!(complete.written_events, 4);
    assert_eq!(complete.unacknowledged_events(), 0);
    assert_eq!(recorder.try_submit(batch(1)), Err(SubmitError::Closed));
    assert_eq!(recorder.finish(WAIT), complete);
    let output = output.lock().unwrap();
    assert_eq!(output.events, [event(0), event(0), event(1), event(0)]);
    assert_eq!(output.finalized, 1);
}

#[test]
fn recorder_overflow_does_not_stop_capture_or_trace() {
    let config = IngestConfig::new(1, 2, 2).unwrap();
    let charge = BoundedIngest::<CanFrame>::batch_bytes(config).unwrap();
    let budget = BatchBudget::new(charge * 3);
    let mut ingest = BoundedIngest::with_budget(SOURCE, config, budget.clone()).unwrap();
    let (_, trace) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    let (_, routing) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();

    let (writer, entered, release) = gated_writer();
    let output = Arc::clone(&writer.output);
    let mut recorder = Recorder::start(writer, 1, 1).unwrap();

    for sequence in 0..3 {
        ingest.push(event(sequence)).unwrap();
        let recording = routing.recv_timeout(WAIT).unwrap();
        let displayed = trace.recv_timeout(WAIT).unwrap();
        assert!(recording.shares_storage_with(&displayed));
        assert_eq!(displayed.events(), &[event(sequence)]);
        let result = recorder.try_submit(recording);
        if sequence == 0 {
            result.unwrap();
            entered.recv_timeout(WAIT).unwrap();
            let (status, queue) = recorder.status_with_queue();
            assert_eq!(queue.queued_batches, 0);
            assert_eq!(queue.capacity_batches, 1);
            assert_eq!(status.unacknowledged_events(), 1);
        } else if sequence == 1 {
            result.unwrap();
            let (status, queue) = recorder.status_with_queue();
            assert_eq!(queue.queued_batches, 1);
            assert_eq!(queue.capacity_batches, 1);
            assert_eq!(status.unacknowledged_events(), 2);
        } else {
            assert_eq!(
                result,
                Err(SubmitError::Failed(RecordingFailure::QueueFull))
            );
        }
    }

    let (fault, queue) = recorder.status_with_queue();
    assert_eq!(queue.queued_batches, 0);
    assert_eq!(queue.capacity_batches, 1);
    assert_eq!(
        fault.phase,
        RecordingPhase::Incomplete(RecordingFailure::QueueFull)
    );
    assert_eq!(fault.accepted_events, 2);
    assert_eq!(fault.rejected_events, 1);
    assert_eq!(fault.written_events, 0);
    // Only the in-flight write may pin backing after failure.
    assert_eq!(budget.live_bytes(), charge);
    ingest.push(event(3)).unwrap();
    assert_eq!(trace.recv_timeout(WAIT).unwrap().events(), &[event(3)]);
    drop(routing.recv_timeout(WAIT).unwrap());
    assert_eq!(ingest.stats().accepted_events, 4);
    assert_eq!(ingest.stats().rejected_events, 0);
    release.send(()).unwrap();

    let done = recorder.finish(WAIT);
    assert_eq!(done.phase, fault.phase);
    assert!(done.worker_exited);
    assert_eq!(done.written_events, 1);
    assert_eq!(done.unacknowledged_events(), 1);
    assert_eq!(budget.live_bytes(), 0);
    let output = output.lock().unwrap();
    assert_eq!(output.events, [event(0)]);
    assert_eq!(output.finalized, 0);
}

#[test]
fn write_and_finalization_errors_are_distinct_and_sticky() {
    for (write_error, finalize_error, expected, written) in [
        (
            true,
            false,
            RecordingFailure::Write(io::ErrorKind::StorageFull),
            0,
        ),
        (
            false,
            true,
            RecordingFailure::Finalize(io::ErrorKind::PermissionDenied),
            1,
        ),
    ] {
        let writer = Writer {
            write_error,
            finalize_error,
            ..Writer::default()
        };
        let output = Arc::clone(&writer.output);
        let mut recorder = Recorder::start(writer, 1, 1).unwrap();
        recorder.try_submit(batch(1)).unwrap();
        let done = recorder.finish(WAIT);
        assert!(done.worker_exited);
        assert_eq!(done.phase, RecordingPhase::Incomplete(expected));
        assert_eq!(done.written_events, written);
        assert_eq!(output.lock().unwrap().finalized, 0);
        assert_eq!(recorder.finish(WAIT), done);
    }
}

#[test]
fn stalled_writer_does_not_block_finish_and_late_success_stays_incomplete() {
    let (writer, entered, release) = gated_writer();
    let output = Arc::clone(&writer.output);
    let mut recorder = Recorder::start(writer, 1, 1).unwrap();
    recorder.try_submit(batch(1)).unwrap();
    entered.recv_timeout(WAIT).unwrap();
    let timeout = recorder.finish(Duration::ZERO);
    assert_eq!(
        timeout.phase,
        RecordingPhase::Incomplete(RecordingFailure::StopTimeout)
    );
    assert!(!timeout.worker_exited);
    assert_eq!(timeout.unacknowledged_events(), 1);
    release.send(()).unwrap();
    let done = recorder.finish(WAIT);
    assert!(done.worker_exited);
    assert_eq!(done.phase, timeout.phase);
    assert_eq!(done.written_events, 1);
    assert_eq!(output.lock().unwrap().finalized, 0);
}

#[test]
fn upstream_loss_prevents_success_even_with_empty_queue() {
    let writer = Writer::default();
    let output = Arc::clone(&writer.output);
    let mut recorder = Recorder::start(writer, 1, 1).unwrap();
    assert!(recorder.report_upstream_loss(0));
    assert!(recorder.report_upstream_loss(5));
    assert!(!recorder.report_upstream_loss(2));
    let done = recorder.finish(WAIT);
    assert_eq!(
        done.phase,
        RecordingPhase::Incomplete(RecordingFailure::UpstreamLoss)
    );
    assert_eq!(done.upstream_lost_events, 5);
    assert_eq!(output.lock().unwrap().finalized, 0);
}

#[test]
fn invalid_limits_and_oversized_batches_are_rejected() {
    for (slots, events) in [(0, 1), (1, 0), (usize::MAX, 1), (2, usize::MAX)] {
        assert!(matches!(
            Recorder::<CanFrame>::start(Writer::default(), slots, events),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput
        ));
    }
    assert!(Recorder::<CanFrame>::start(Writer::default(), usize::MAX - 1, 1).is_err());
    let mut recorder = Recorder::start(Writer::default(), 1, 1).unwrap();
    assert_eq!(
        recorder.try_submit(batch(2)),
        Err(SubmitError::Failed(RecordingFailure::BatchTooLarge))
    );
    let done = recorder.finish(WAIT);
    assert_eq!(done.rejected_events, 2);
    assert_eq!(done.accepted_events, 0);
    assert_eq!(
        done.phase,
        RecordingPhase::Incomplete(RecordingFailure::BatchTooLarge)
    );
}

#[test]
fn writer_panic_is_not_reported_complete() {
    let writer = Writer {
        panic_on_write: true,
        ..Writer::default()
    };
    let mut recorder = Recorder::start(writer, 1, 1).unwrap();
    recorder.try_submit(batch(1)).unwrap();
    let done = recorder.finish(WAIT);
    assert!(done.worker_exited);
    assert_eq!(
        done.phase,
        RecordingPhase::Incomplete(RecordingFailure::WorkerFailed)
    );
    assert_eq!(done.written_events, 0);
}

#[test]
fn timeout_during_finalization_cannot_be_promoted_by_late_io_success() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer = Writer {
        finalize_gate: Some((entered_tx, release_rx)),
        ..Writer::default()
    };
    let output = Arc::clone(&writer.output);
    let mut recorder = Recorder::start(writer, 1, 1).unwrap();
    recorder.try_submit(batch(1)).unwrap();
    recorder.request_finish();
    entered_rx.recv_timeout(WAIT).unwrap();
    assert_eq!(recorder.status().phase, RecordingPhase::Draining);
    let timeout = recorder.finish(Duration::ZERO);
    assert_eq!(
        timeout.phase,
        RecordingPhase::Incomplete(RecordingFailure::StopTimeout)
    );
    assert!(!timeout.worker_exited);
    assert_eq!(timeout.written_events, 1);
    release_tx.send(()).unwrap();
    let done = recorder.finish(WAIT);
    assert!(done.worker_exited);
    assert_eq!(done.phase, timeout.phase);
    assert_eq!(output.lock().unwrap().finalized, 1);
}

#[test]
fn empty_recording_finalizes_without_accepting_late_batches() {
    let writer = Writer::default();
    let output = Arc::clone(&writer.output);
    let mut recorder = Recorder::start(writer, 1, 1).unwrap();
    recorder.request_finish();
    assert_eq!(recorder.try_submit(batch(1)), Err(SubmitError::Closed));
    let done = recorder.finish(WAIT);
    assert_eq!(done.phase, RecordingPhase::Complete);
    assert_eq!(done.written_events, 0);
    assert_eq!(output.lock().unwrap().finalized, 1);
}
