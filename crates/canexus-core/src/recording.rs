//! Bounded format-independent recording worker.
//!
//! Recording is opt-in. The caller owns capture routing and supplies a writer
//! for the selected interoperable format. No writer operation holds the status
//! lock or runs on the submission thread.

use std::{
    io,
    panic::{self, AssertUnwindSafe},
    sync::{
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Condvar, Mutex,
    },
    thread,
    time::Duration,
};

use crate::ingest::SharedBatch;

/// A format writer owned exclusively by the recording worker.
///
/// A successful batch write acknowledges the entire batch, not necessarily
/// durable storage. On an error the batch may have been partially written.
/// Finalization must check all format-required I/O before returning success.
/// Dropping a writer must not publish a recording as successfully finalized.
pub trait RecordingWriter<T>: Send + 'static {
    /// Writes a shared immutable batch without requiring an event copy.
    fn write_batch(&mut self, batch: &SharedBatch<T>) -> io::Result<()>;

    /// Completes the recording, including format-required finalization.
    fn finalize(&mut self) -> io::Result<()>;
}

/// First observed reason why a recording cannot be reported complete.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingFailure {
    /// The bounded queue could not accept another batch.
    QueueFull,
    /// The batch exceeded the configured event limit.
    BatchTooLarge,
    /// The caller reported upstream capture or delivery loss.
    UpstreamLoss,
    /// The format writer failed while writing a batch.
    Write(io::ErrorKind),
    /// The format writer failed during finalization.
    Finalize(io::ErrorKind),
    /// The writer panicked or the worker disconnected unexpectedly.
    WorkerFailed,
    /// The worker did not exit within the requested drain interval.
    StopTimeout,
    /// The owner dropped the recorder without completing shutdown.
    Abandoned,
}

/// Recording lifecycle, independent of data queue capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingPhase {
    /// Accepting new batches.
    Recording,
    /// Input fenced; previously admitted batches may still be written.
    Draining,
    /// All admitted batches were acknowledged and finalization succeeded.
    Complete,
    /// The recording must not be presented as complete.
    Incomplete(RecordingFailure),
}

/// A nonblocking status snapshot (no disk I/O or worker join).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordingStatus {
    /// Current lifecycle and sticky first failure.
    pub phase: RecordingPhase,
    /// Number of observations accepted into the recorder queue.
    pub accepted_events: u64,
    /// Observations in batches fully acknowledged by the writer.
    pub written_events: u64,
    /// Observations rejected by the first admission failure.
    pub rejected_events: u64,
    /// Known upstream losses reported before input was fenced.
    pub upstream_lost_events: u64,
    /// True once the writer has been dropped and no more I/O can occur.
    pub worker_exited: bool,
}

impl RecordingStatus {
    /// Accepted observations not yet acknowledged as fully written.
    ///
    /// Includes queued, in-flight and discarded observations. A failed
    /// batch may have partially reached the destination.
    #[must_use]
    pub const fn unacknowledged_events(self) -> u64 {
        self.accepted_events.saturating_sub(self.written_events)
    }

    fn fail(&mut self, failure: RecordingFailure) {
        if matches!(
            self.phase,
            RecordingPhase::Recording | RecordingPhase::Draining
        ) {
            self.phase = RecordingPhase::Incomplete(failure);
        }
    }

    fn is_incomplete(self) -> bool {
        matches!(self.phase, RecordingPhase::Incomplete(_))
    }
}

/// Why a batch was not admitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitError {
    /// Input is already fenced; this batch is outside the recording scope.
    Closed,
    /// Admission failed and the recording is now incomplete.
    Failed(RecordingFailure),
}

struct Shared {
    status: Mutex<RecordingStatus>,
    changed: Condvar,
}

/// Owns the sole submission endpoint for one recording.
///
/// The queue holds at most `queue_batches` shared batches plus one in-flight
/// batch in the worker. Use already budgeted batch backing; this component
/// does not duplicate payloads or reserve writer-specific buffers. The caller
/// must separately account for format buffers and variable-length payloads.
///
/// A stalled OS write cannot be forcibly cancelled by a Rust thread. A stop
/// timeout is sticky and explicitly reports incomplete output; the detached
/// worker retains its in-flight backing until the writer actually returns.
pub struct Recorder<T> {
    sender: Option<SyncSender<SharedBatch<T>>>,
    shared: Arc<Shared>,
    max_events_per_batch: usize,
}

impl<T: Send + Sync + 'static> Recorder<T> {
    /// Starts a dedicated writer with nonzero finite queue and batch limits.
    ///
    /// The writer must already be configured for this recording. No file
    /// format or storage destination is selected implicitly.
    pub fn start(
        writer: impl RecordingWriter<T>,
        queue_batches: usize,
        max_events_per_batch: usize,
    ) -> io::Result<Self> {
        if queue_batches == 0
            || max_events_per_batch == 0
            || queue_batches
                .checked_add(1)
                .and_then(|batches| batches.checked_mul(max_events_per_batch))
                .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid recording queue limits",
            ));
        }
        let (sender, receiver) = mpsc::sync_channel(queue_batches);
        let shared = Arc::new(Shared {
            status: Mutex::new(RecordingStatus {
                phase: RecordingPhase::Recording,
                accepted_events: 0,
                written_events: 0,
                rejected_events: 0,
                upstream_lost_events: 0,
                worker_exited: false,
            }),
            changed: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("canexus-recorder".into())
            .spawn(move || {
                let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                    run_writer(writer, receiver, &worker_shared)
                }));
                let mut status = worker_shared.status.lock().expect("recorder status");
                match outcome {
                    Ok(Ok(())) if status.phase == RecordingPhase::Draining => {
                        status.phase = RecordingPhase::Complete;
                    }
                    Ok(Ok(())) => {}
                    Ok(Err(failure)) => status.fail(failure),
                    Err(_) => status.fail(RecordingFailure::WorkerFailed),
                }
                status.worker_exited = true;
                worker_shared.changed.notify_all();
            })?;
        drop(worker);
        Ok(Self {
            sender: Some(sender),
            shared,
            max_events_per_batch,
        })
    }

    /// Attempts admission without waiting for space or performing writer I/O.
    ///
    /// The short status critical section is shared with the writer, never
    /// with a disk operation. An overflow permanently fences this recording.
    pub fn try_submit(&mut self, batch: SharedBatch<T>) -> Result<(), SubmitError> {
        let count = batch.len() as u64;
        let mut status = self.shared.status.lock().expect("recorder status");
        if status.phase != RecordingPhase::Recording {
            drop(status);
            return Err(SubmitError::Closed);
        }
        let (failure, rejected) = if batch.len() > self.max_events_per_batch {
            (RecordingFailure::BatchTooLarge, batch)
        } else {
            let sender = self.sender.as_ref().expect("recording sender");
            match sender.try_send(batch) {
                Ok(()) => {
                    status.accepted_events = status.accepted_events.saturating_add(count);
                    return Ok(());
                }
                Err(TrySendError::Full(batch)) => (RecordingFailure::QueueFull, batch),
                Err(TrySendError::Disconnected(batch)) => (RecordingFailure::WorkerFailed, batch),
            }
        };
        status.rejected_events = status.rejected_events.saturating_add(count);
        status.fail(failure);
        drop(status);
        drop(self.sender.take());
        drop(rejected);
        Err(SubmitError::Failed(failure))
    }

    /// Reports known upstream loss and fences input if recording is active.
    ///
    /// Count only observations that were never submitted to this recorder.
    /// The routing owner must report upstream loss before requesting finish.
    /// Returns false if input was already fenced.
    pub fn report_upstream_loss(&mut self, count: u64) -> bool {
        let mut status = self.shared.status.lock().expect("recorder status");
        if status.phase != RecordingPhase::Recording {
            return false;
        }
        if count != 0 {
            status.upstream_lost_events = status.upstream_lost_events.saturating_add(count);
            status.fail(RecordingFailure::UpstreamLoss);
            drop(status);
            drop(self.sender.take());
        }
        true
    }

    /// Returns health even while the writer is blocked in I/O.
    #[must_use]
    pub fn status(&self) -> RecordingStatus {
        *self.shared.status.lock().expect("recorder status")
    }

    /// Fences input and waits up to the supplied interval for worker exit.
    ///
    /// Repeat calls can observe eventual exit but cannot promote a timed-out
    /// recording to complete. The caller must fence upstream routing first.
    pub fn finish(&mut self, timeout: Duration) -> RecordingStatus {
        let mut status = self.shared.status.lock().expect("recorder status");
        if status.phase == RecordingPhase::Recording {
            status.phase = RecordingPhase::Draining;
        }
        drop(self.sender.take());
        let (mut status, _) = self
            .shared
            .changed
            .wait_timeout_while(status, timeout, |status| !status.worker_exited)
            .expect("recorder status");
        if !status.worker_exited {
            status.fail(RecordingFailure::StopTimeout);
        }
        *status
    }
}

impl<T> Drop for Recorder<T> {
    fn drop(&mut self) {
        let mut status = self.shared.status.lock().expect("recorder status");
        status.fail(RecordingFailure::Abandoned);
        drop(self.sender.take());
    }
}

fn run_writer<T>(
    mut writer: impl RecordingWriter<T>,
    receiver: Receiver<SharedBatch<T>>,
    shared: &Shared,
) -> Result<(), RecordingFailure> {
    while let Ok(batch) = receiver.recv() {
        if shared
            .status
            .lock()
            .expect("recorder status")
            .is_incomplete()
        {
            return Ok(());
        }
        if let Err(error) = writer.write_batch(&batch) {
            let failure = RecordingFailure::Write(error.kind());
            shared.status.lock().expect("recorder status").fail(failure);
            return Err(failure);
        }
        let mut status = shared.status.lock().expect("recorder status");
        status.written_events = status.written_events.saturating_add(batch.len() as u64);
    }
    if shared.status.lock().expect("recorder status").phase != RecordingPhase::Draining {
        return Ok(());
    }
    if let Err(error) = writer.finalize() {
        let failure = RecordingFailure::Finalize(error.kind());
        shared.status.lock().expect("recorder status").fail(failure);
        return Err(failure);
    }
    Ok(())
}
