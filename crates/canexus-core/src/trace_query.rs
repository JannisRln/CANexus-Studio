//! Whole-history query support: immutable retained views and a hand-off
//! from the thread that owns a [`TraceHistory`] to query worker threads.
//!
//! A live history is owned by the capture worker and is never locked by
//! readers. A query thread instead asks the worker for a [`RetainedView`]:
//! the worker clones the `Arc` handles of the retained batches (no event is
//! copied) between two of its ordinary loop passes and the query scans the
//! view on its own thread. The worker never waits for the query, and the
//! request itself costs O(retained batches).
//!
//! A view pins its batches, and therefore their memory charge, until it is
//! dropped. Scanners should consume it batch by batch with
//! [`RetainedView::into_batches`] so the pin shrinks as the scan advances.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, PoisonError,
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
    batches: Vec<SharedBatch<T>>,
    events: usize,
}

impl<T> Clone for RetainedView<T> {
    fn clone(&self) -> Self {
        Self {
            batches: self.batches.clone(),
            events: self.events,
        }
    }
}

impl<T> RetainedView<T> {
    /// Captures the batches currently retained by `history`.
    #[must_use]
    pub fn from_history(history: &TraceHistory<T>) -> Self {
        let batches = history.retained_batches();
        let events = batches.iter().map(SharedBatch::len).sum();
        Self { batches, events }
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
    #[must_use]
    pub fn into_batches(self) -> Vec<SharedBatch<T>> {
        self.batches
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
}

/// Independent indexed-page requests are bounded and served in small batches.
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
    anchor: SequenceAnchor,
    limit: usize,
    reply: mpsc::Sender<PageReply<T>>,
}

/// Nonblocking ticket for one bounded, indexed sequence page. It never pins the
/// complete retained history or starts a query thread.
pub struct SequencePageTicket<T> {
    receiver: mpsc::Receiver<PageReply<T>>,
}

impl<T> SequencePageTicket<T> {
    pub fn poll(&self) -> Result<Option<Arc<[Observed<T>]>>, SequencePageError> {
        match self.receiver.try_recv() {
            Ok(result) => result.map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(SequencePageError::Closed),
        }
    }
}

struct ProbeShared<T> {
    pending: AtomicBool,
    page_pending: AtomicBool,
    state: Mutex<ProbeState<T>>,
}

struct ProbeState<T> {
    waiting: Vec<mpsc::Sender<RetainedView<T>>>,
    pages: VecDeque<SequencePageRequest<T>>,
    closed: bool,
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
pub struct ProbeTicket<T> {
    receiver: mpsc::Receiver<RetainedView<T>>,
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
                    closed: false,
                }),
            }),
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
        if !self.shared.pending.swap(false, Ordering::Relaxed) {
            return;
        }
        let waiting = std::mem::take(
            &mut self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .waiting,
        );
        if waiting.is_empty() {
            return;
        }
        let view = RetainedView::from_history(history);
        for sender in waiting {
            // A reader that gave up has dropped its receiver.
            let _ = sender.send(view.clone());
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
        if state.pages.len() >= MAX_PENDING_SEQUENCE_PAGES {
            return Err(SequencePageError::Busy);
        }
        state.pages.push_back(SequencePageRequest {
            anchor,
            limit,
            reply,
        });
        self.shared.page_pending.store(true, Ordering::Relaxed);
        Ok(SequencePageTicket { receiver })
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
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let count = state.pages.len().min(PAGES_PER_PASS);
            let requests: Vec<_> = state.pages.drain(..count).collect();
            self.shared
                .page_pending
                .store(!state.pages.is_empty(), Ordering::Relaxed);
            requests
        };
        for request in requests {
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

    /// Registers a request for a view of the history. Reader side.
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
        state.waiting.push(sender);
        self.shared.pending.store(true, Ordering::Relaxed);
        Ok(ProbeTicket { receiver })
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
                Ok(view) => return Ok(view),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(ProbeError::Closed),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Err(ProbeError::TimedOut);
                    }
                }
            }
        }
    }
}
