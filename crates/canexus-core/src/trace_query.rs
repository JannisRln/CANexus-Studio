//! Whole-history query support: immutable retained views and a hand-off
//! from the thread that owns a [`TraceHistory`] to query worker threads.
//!
//! A live history is owned by the capture worker and is never locked by
//! readers. A query thread instead asks the worker for a [`RetainedView`]:
//! the worker clones the `Arc` handles of the retained batches (no event is
//! copied) between two of its ordinary loop passes and the query scans the
//! view on its own thread. The worker never waits for the query, and the
//! request itself costs O(retained batches), regardless of the number of
//! readers served together. Readers share the immutable batch-handle list.
//!
//! A view pins its batches, and therefore their memory charge, until it is
//! dropped. Scanners should consume it batch by batch with
//! [`RetainedView::into_batches`] so the pin shrinks as the scan advances.

use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak,
    },
    time::{Duration, Instant},
};

use crate::{
    event::Observed,
    ingest::SharedBatch,
    recording::reader::CancelToken,
    trace_history::{PageError, SequenceAnchor, TraceHistory},
};

/// An immutable, ordered set of retained batches captured at one instant.
#[derive(Debug)]
pub struct RetainedView<T> {
    batches: Arc<Vec<SharedBatch<T>>>,
    events: usize,
}

impl<T> Clone for RetainedView<T> {
    fn clone(&self) -> Self {
        Self {
            batches: Arc::clone(&self.batches),
            events: self.events,
        }
    }
}

impl<T> RetainedView<T> {
    /// Captures the batches currently retained by `history`.
    #[must_use]
    pub fn from_history(history: &TraceHistory<T>) -> Self {
        Self {
            batches: Arc::new(history.retained_batches()),
            events: history.stats().retained_events,
        }
    }

    /// Number of events in the view.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events
    }

    /// True if the view holds no events.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events == 0
    }

    /// Source sequence of the oldest event.
    #[must_use]
    pub fn oldest_sequence(&self) -> Option<u64> {
        self.batches
            .first()
            .and_then(|batch| batch.events().first())
            .map(|event| event.id.sequence)
    }

    /// Source sequence of the newest event.
    #[must_use]
    pub fn newest_sequence(&self) -> Option<u64> {
        self.batches
            .last()
            .and_then(|batch| batch.events().last())
            .map(|event| event.id.sequence)
    }

    /// The batches, oldest first.
    #[must_use]
    pub fn batches(&self) -> &[SharedBatch<T>] {
        &self.batches
    }

    /// Consumes the view so a scanner can release each batch once it is done.
    ///
    /// The last reader takes ownership of the list without copying it. Other
    /// readers clone only batch handles on their own query thread.
    #[must_use]
    pub fn into_batches(self) -> Vec<SharedBatch<T>> {
        Arc::unwrap_or_clone(self.batches)
    }

    /// Finds one event by source sequence with two binary searches.
    ///
    /// Sequences are strictly increasing across a history, so a sequence
    /// that was evicted or never admitted returns `None`.
    #[must_use]
    pub fn event_by_sequence(&self, sequence: u64) -> Option<&Observed<T>> {
        let index = self.batches.partition_point(|batch| {
            batch
                .events()
                .last()
                .is_some_and(|event| event.id.sequence < sequence)
        });
        let events = self.batches.get(index)?.events();
        let position = events.partition_point(|event| event.id.sequence < sequence);
        events
            .get(position)
            .filter(|event| event.id.sequence == sequence)
    }
}

/// Why a [`HistoryProbe`] request failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeError {
    /// The owning worker has ended; use the stopped archive instead.
    Closed,
    /// The caller cancelled the wait.
    Cancelled,
    /// The worker did not answer within the allowed time.
    TimedOut,
    /// All whole-history request slots are occupied; retry later.
    Busy,
}

/// Maximum outstanding whole-history requests, including unread replies.
pub const MAX_PENDING_RETAINED_VIEWS: usize = 32;

/// Maximum outstanding indexed-page requests, including unread replies.
pub const MAX_PENDING_SEQUENCE_PAGES: usize = 32;
const PAGES_PER_PASS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SequencePageError {
    Closed,
    Busy,
    InvalidPage(PageError),
}

type PageReply<T> = Result<Arc<[Observed<T>]>, SequencePageError>;

struct SequencePageRequest<T> {
    live: Weak<()>,
    anchor: SequenceAnchor,
    limit: usize,
    reply: mpsc::Sender<PageReply<T>>,
}

/// Nonblocking ticket for one bounded, indexed sequence page. It never pins the
/// complete retained history or starts a query thread.
pub struct SequencePageTicket<T> {
    receiver: mpsc::Receiver<PageReply<T>>,
    live: Cell<Option<Arc<()>>>,
}

impl<T> SequencePageTicket<T> {
    pub fn poll(&self) -> Result<Option<Arc<[Observed<T>]>>, SequencePageError> {
        match self.receiver.try_recv() {
            Ok(result) => {
                drop(self.live.take());
                result.map(Some)
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                drop(self.live.take());
                Err(SequencePageError::Closed)
            }
        }
    }
}

struct ProbeShared<T> {
    pending: AtomicBool,
    page_pending: AtomicBool,
    state: Mutex<ProbeState<T>>,
}

struct ViewRequest<T> {
    live: Weak<()>,
    reply: mpsc::Sender<RetainedView<T>>,
}

struct ProbeState<T> {
    waiting: Vec<ViewRequest<T>>,
    pages: VecDeque<SequencePageRequest<T>>,
    view_slots: Vec<Weak<()>>,
    page_slots: Vec<Weak<()>>,
    closed: bool,
}

// Tickets own the admission token until their reply is read or they are
// dropped. Weak tokens let the producer skip abandoned requests without
// touching a reader's lock or requiring an explicit cancellation message.
fn reserve_ticket(slots: &mut Vec<Weak<()>>, limit: usize) -> Option<Arc<()>> {
    slots.retain(|slot| slot.strong_count() != 0);
    if slots.len() >= limit {
        return None;
    }
    let live = Arc::new(());
    slots.push(Arc::downgrade(&live));
    Some(live)
}

/// Request channel between query threads and the history's owning worker.
///
/// The worker polls [`HistoryProbe::has_request`] (one relaxed atomic load)
/// in its loop and calls [`HistoryProbe::serve`] when it is set. Readers use
/// [`HistoryProbe::request`]. Cloning shares the same channel.
pub struct HistoryProbe<T> {
    shared: Arc<ProbeShared<T>>,
}

impl<T> Clone for HistoryProbe<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Default for HistoryProbe<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> std::fmt::Debug for HistoryProbe<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryProbe").finish_non_exhaustive()
    }
}

/// A registered request for a [`RetainedView`].
///
/// Drop an abandoned ticket to release its request slot and any unread view.
pub struct ProbeTicket<T> {
    receiver: mpsc::Receiver<RetainedView<T>>,
    live: Cell<Option<Arc<()>>>,
}

impl<T> HistoryProbe<T> {
    /// Creates an open probe with no waiting request.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shared: Arc::new(ProbeShared {
                pending: AtomicBool::new(false),
                page_pending: AtomicBool::new(false),
                state: Mutex::new(ProbeState {
                    waiting: Vec::new(),
                    pages: VecDeque::new(),
                    view_slots: Vec::new(),
                    page_slots: Vec::new(),
                    closed: false,
                }),
            }),
        }
    }

    // A preempted requester must not stall the capture worker. Leave the
    // pending flags set if the request lock is busy and retry next pass.
    fn try_state(&self) -> Option<MutexGuard<'_, ProbeState<T>>> {
        match self.shared.state.try_lock() {
            Ok(state) => Some(state),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Whether a reader is waiting. Cheap enough for every worker pass.
    #[must_use]
    pub fn has_request(&self) -> bool {
        self.shared.pending.load(Ordering::Relaxed)
    }

    /// Answers every waiting reader from `history`. Worker side; never blocks
    /// on a reader.
    pub fn serve(&self, history: &TraceHistory<T>) {
        if !self.shared.pending.load(Ordering::Relaxed) {
            return;
        }
        let mut waiting = {
            let Some(mut state) = self.try_state() else {
                return;
            };
            self.shared.pending.store(false, Ordering::Relaxed);
            std::mem::take(&mut state.waiting)
        };
        waiting.retain(|request| request.live.strong_count() != 0);
        if waiting.is_empty() {
            return;
        }
        let view = RetainedView::from_history(history);
        for request in waiting {
            // All readers share this immutable handle list.
            let _ = request.reply.send(view.clone());
        }
    }

    /// Requests an indexed chronological page without pinning a full history.
    /// A busy queue is reported to the caller, which may retry on a later frame.
    pub fn request_page(
        &self,
        anchor: SequenceAnchor,
        limit: usize,
    ) -> Result<SequencePageTicket<T>, SequencePageError> {
        let (reply, receiver) = mpsc::channel();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return Err(SequencePageError::Closed);
        }
        state
            .pages
            .retain(|request| request.live.strong_count() != 0);
        let live = reserve_ticket(&mut state.page_slots, MAX_PENDING_SEQUENCE_PAGES)
            .ok_or(SequencePageError::Busy)?;
        state.pages.push_back(SequencePageRequest {
            live: Arc::downgrade(&live),
            anchor,
            limit,
            reply,
        });
        self.shared.page_pending.store(true, Ordering::Relaxed);
        Ok(SequencePageTicket {
            receiver,
            live: Cell::new(Some(live)),
        })
    }

    /// Worker-side bounded service for additional independent page consumers.
    /// Only requested rows are copied, and at most four requests are served per pass.
    pub fn serve_pages(&self, history: &TraceHistory<T>)
    where
        T: Clone,
    {
        self.serve_pages_with(|anchor, limit| {
            history
                .sequence_page(anchor, limit)
                .map(|rows| rows.into_iter().cloned().collect::<Arc<[_]>>())
        });
    }

    /// Serves at most four requests using a worker-owned bounded page source.
    /// The provider validates the limit and returns rows in its source order.
    /// This does not serve whole-history requests.
    pub fn serve_pages_with(
        &self,
        mut page: impl FnMut(SequenceAnchor, usize) -> Result<Arc<[Observed<T>]>, PageError>,
    ) {
        if !self.shared.page_pending.load(Ordering::Relaxed) {
            return;
        }
        let requests = {
            let Some(mut state) = self.try_state() else {
                return;
            };
            state
                .pages
                .retain(|request| request.live.strong_count() != 0);
            let count = state.pages.len().min(PAGES_PER_PASS);
            let requests: Vec<_> = state.pages.drain(..count).collect();
            self.shared
                .page_pending
                .store(!state.pages.is_empty(), Ordering::Relaxed);
            requests
        };
        for request in requests {
            if request.live.strong_count() == 0 {
                continue;
            }
            let result =
                page(request.anchor, request.limit).map_err(SequencePageError::InvalidPage);
            let _ = request.reply.send(result);
        }
    }

    /// Ends the probe: waiting and future readers get [`ProbeError::Closed`].
    pub fn close(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        state.waiting.clear();
        state.pages.clear();
        self.shared.pending.store(false, Ordering::Relaxed);
        self.shared.page_pending.store(false, Ordering::Relaxed);
    }

    /// Registers a bounded request for a view of the history. Reader side.
    ///
    /// An unread reply occupies a slot until consumed or the ticket is dropped.
    /// Returned views remain subject to the existing shared batch memory budget.
    pub fn request(&self) -> Result<ProbeTicket<T>, ProbeError> {
        let (sender, receiver) = mpsc::channel();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return Err(ProbeError::Closed);
        }
        state
            .waiting
            .retain(|request| request.live.strong_count() != 0);
        let live = reserve_ticket(&mut state.view_slots, MAX_PENDING_RETAINED_VIEWS)
            .ok_or(ProbeError::Busy)?;
        state.waiting.push(ViewRequest {
            live: Arc::downgrade(&live),
            reply: sender,
        });
        self.shared.pending.store(true, Ordering::Relaxed);
        Ok(ProbeTicket {
            receiver,
            live: Cell::new(Some(live)),
        })
    }
}

impl<T> ProbeTicket<T> {
    /// Waits for the worker, polling `cancel` every few milliseconds.
    pub fn wait(
        &self,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<RetainedView<T>, ProbeError> {
        const SLICE: Duration = Duration::from_millis(5);
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(ProbeError::Cancelled);
            }
            match self.receiver.recv_timeout(SLICE) {
                Ok(view) => {
                    drop(self.live.take());
                    return Ok(view);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    drop(self.live.take());
                    return Err(ProbeError::Closed);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Err(ProbeError::TimedOut);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{trace_history::HistoryLimits, SourceId};
    use std::thread;

    #[test]
    fn capture_service_does_not_wait_for_request_lock() {
        let history =
            TraceHistory::<u8>::new(SourceId::new(1), HistoryLimits::new(1024, 2, 1).unwrap());
        let probe = HistoryProbe::new();
        let view = probe.request().unwrap();
        let page = probe.request_page(SequenceAnchor::Latest, 1).unwrap();
        let guard = probe.shared.state.lock().unwrap();
        let worker_probe = probe.clone();
        let (done, completed) = mpsc::channel();
        let worker = thread::spawn(move || {
            worker_probe.serve(&history);
            worker_probe.serve_pages(&history);
            done.send(history).unwrap();
        });

        // Release the lock even on a regression, so the test cannot deadlock.
        let result = completed.recv_timeout(Duration::from_secs(2));
        drop(guard);
        worker.join().unwrap();
        let history = result.expect("capture service waited for a reader's lock");
        assert!(probe.has_request());
        assert!(page.poll().unwrap().is_none());

        probe.serve(&history);
        probe.serve_pages(&history);
        assert!(view
            .wait(&CancelToken::new(), Duration::from_secs(1))
            .unwrap()
            .is_empty());
        assert!(page.poll().unwrap().unwrap().is_empty());
    }
}
