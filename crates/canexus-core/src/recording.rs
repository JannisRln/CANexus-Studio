//! Bounded format-independent recording worker.
//!
//! Recording is opt-in. The caller owns capture routing and supplies a writer
//! for the selected interoperable format. No writer operation holds the status
//! lock or runs on the submission thread.

use std::{
    collections::VecDeque,
    io,
    panic::{self, AssertUnwindSafe},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

pub mod bus_events;
pub mod index_cache;
pub mod mdf4;
pub mod pcapng;
pub mod reader;
pub mod recovery;
pub mod replay;
pub mod segments;

use crate::ingest::SharedBatch;

/// Whether the directory has the marker of a finished recording. It says
/// nothing about the content.
pub fn is_marked_complete(directory: &std::path::Path) -> io::Result<bool> {
    let markers = [segments::MARKER_NAME, mdf4::inventory::MARKER];
    for marker in markers {
        if directory.join(marker).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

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

struct State<T> {
    status: RecordingStatus,
    queue: VecDeque<SharedBatch<T>>,
}

impl<T> State<T> {
    // Release queued backing independently of any stalled in-flight writer.
    // The returned queue is dropped by the caller outside the status lock.
    fn fail(&mut self, failure: RecordingFailure) -> VecDeque<SharedBatch<T>> {
        self.status.fail(failure);
        std::mem::take(&mut self.queue)
    }
}

struct Shared<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
}

impl<T> Shared<T> {
    fn fail(&self, failure: RecordingFailure) {
        let discarded = self.state.lock().expect("recorder state").fail(failure);
        self.changed.notify_all();
        drop(discarded);
    }
}

/// Instantaneous occupancy of the bounded pending-batch queue.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QueueOccupancy {
    /// Batches waiting for the writer, excluding its in-flight batch.
    pub queued_batches: usize,
    /// Configured queue capacity, excluding the in-flight batch.
    pub capacity_batches: usize,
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
/// Queued batches are released immediately on failure.
pub struct Recorder<T> {
    shared: Arc<Shared<T>>,
    queue_batches: usize,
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
        let mut queue = VecDeque::new();
        queue
            .try_reserve_exact(queue_batches)
            .map_err(io::Error::other)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                status: RecordingStatus {
                    phase: RecordingPhase::Recording,
                    accepted_events: 0,
                    written_events: 0,
                    rejected_events: 0,
                    upstream_lost_events: 0,
                    worker_exited: false,
                },
                queue,
            }),
            changed: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("canexus-recorder".into())
            .spawn(move || {
                let outcome =
                    panic::catch_unwind(AssertUnwindSafe(|| run_writer(writer, &worker_shared)));
                if outcome.is_err() {
                    worker_shared.fail(RecordingFailure::WorkerFailed);
                }
                let mut state = worker_shared.state.lock().expect("recorder state");
                if state.status.phase == RecordingPhase::Draining {
                    state.status.phase = RecordingPhase::Complete;
                }
                state.status.worker_exited = true;
                worker_shared.changed.notify_all();
            })?;
        drop(worker);
        Ok(Self {
            shared,
            queue_batches,
            max_events_per_batch,
        })
    }

    /// Attempts admission without waiting for space or performing writer I/O.
    ///
    /// The short state critical section is shared with the writer, never
    /// with a disk operation. An overflow permanently fences this recording.
    /// On failure queued references are released outside the state lock.
    pub fn try_submit(&mut self, batch: SharedBatch<T>) -> Result<(), SubmitError> {
        let count = batch.len() as u64;
        let mut state = self.shared.state.lock().expect("recorder state");
        if state.status.phase != RecordingPhase::Recording {
            drop(state);
            return Err(SubmitError::Closed);
        }
        let failure = if batch.len() > self.max_events_per_batch {
            RecordingFailure::BatchTooLarge
        } else if state.queue.len() == self.queue_batches {
            RecordingFailure::QueueFull
        } else {
            state.queue.push_back(batch);
            state.status.accepted_events = state.status.accepted_events.saturating_add(count);
            self.shared.changed.notify_one();
            return Ok(());
        };
        state.status.rejected_events = state.status.rejected_events.saturating_add(count);
        let discarded = state.fail(failure);
        drop(state);
        self.shared.changed.notify_all();
        drop(discarded);
        drop(batch);
        Err(SubmitError::Failed(failure))
    }

    /// Reports known upstream loss and fences input if recording is active.
    ///
    /// Count only observations that were never submitted to this recorder.
    /// The routing owner must report upstream loss before requesting finish.
    /// Returns false if input was already fenced.
    pub fn report_upstream_loss(&mut self, count: u64) -> bool {
        let mut state = self.shared.state.lock().expect("recorder state");
        if state.status.phase != RecordingPhase::Recording {
            return false;
        }
        if count != 0 {
            state.status.upstream_lost_events =
                state.status.upstream_lost_events.saturating_add(count);
            let discarded = state.fail(RecordingFailure::UpstreamLoss);
            drop(state);
            self.shared.changed.notify_all();
            drop(discarded);
        }
        true
    }

    /// Returns health even while the writer is blocked in I/O.
    #[must_use]
    pub fn status(&self) -> RecordingStatus {
        self.shared.state.lock().expect("recorder state").status
    }

    /// Samples recorder status and pending-batch occupancy under the same lock.
    #[must_use]
    pub fn status_with_queue(&self) -> (RecordingStatus, QueueOccupancy) {
        let state = self.shared.state.lock().expect("recorder state");
        (
            state.status,
            QueueOccupancy {
                queued_batches: state.queue.len(),
                capacity_batches: self.queue_batches,
            },
        )
    }

    /// Fences input and requests asynchronous drain without waiting for I/O.
    ///
    /// The caller must fence upstream routing and report known losses first.
    pub fn request_finish(&mut self) {
        let mut state = self.shared.state.lock().expect("recorder state");
        if state.status.phase == RecordingPhase::Recording {
            state.status.phase = RecordingPhase::Draining;
            self.shared.changed.notify_all();
        }
    }

    /// Fences input and waits up to the supplied interval for worker exit.
    ///
    /// Repeat calls can observe eventual exit but cannot promote a timed-out
    /// recording to complete. The caller must fence upstream routing first.
    pub fn finish(&mut self, timeout: Duration) -> RecordingStatus {
        self.request_finish();
        let state = self.shared.state.lock().expect("recorder state");
        let (mut state, _) = self
            .shared
            .changed
            .wait_timeout_while(state, timeout, |state| !state.status.worker_exited)
            .expect("recorder state");
        let discarded = if state.status.worker_exited {
            VecDeque::new()
        } else {
            state.fail(RecordingFailure::StopTimeout)
        };
        let status = state.status;
        drop(state);
        self.shared.changed.notify_all();
        drop(discarded);
        status
    }
}

impl<T> Drop for Recorder<T> {
    fn drop(&mut self) {
        self.shared.fail(RecordingFailure::Abandoned);
    }
}

fn run_writer<T>(mut writer: impl RecordingWriter<T>, shared: &Shared<T>) {
    loop {
        let mut state = shared.state.lock().expect("recorder state");
        state = shared
            .changed
            .wait_while(state, |state| {
                state.status.phase == RecordingPhase::Recording && state.queue.is_empty()
            })
            .expect("recorder state");
        if state.status.is_incomplete() {
            return;
        }
        let Some(batch) = state.queue.pop_front() else {
            // Only a healthy, drained recording reaches finalization.
            drop(state);
            if let Err(error) = writer.finalize() {
                shared.fail(RecordingFailure::Finalize(error.kind()));
            }
            return;
        };
        drop(state);
        if let Err(error) = writer.write_batch(&batch) {
            shared.fail(RecordingFailure::Write(error.kind()));
            return;
        }
        let mut state = shared.state.lock().expect("recorder state");
        state.status.written_events = state
            .status
            .written_events
            .saturating_add(batch.len() as u64);
    }
}
