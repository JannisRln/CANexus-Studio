//! Optional temporary disk-backed Trace history (REQ-LOG-006).
//!
//! [`TraceSpill`] receives complete batches evicted from the RAM
//! [`TraceHistory`](crate::trace_history::TraceHistory) through a bounded
//! queue and writes them as PCAPNG cache segments in a caller-supplied cache
//! directory, under its own byte quota. It is a disposable Trace cache, not a
//! recording: it never writes to a project or recording destination, and
//! removing it never affects durable recordings.
//!
//! Capture is never blocked. Submission takes a short state lock and either
//! queues the batch or drops it with explicit, counted loss provenance
//! ([`SpillGap`]). Disk I/O runs only on the spill worker thread (and on the
//! caller's thread inside [`TraceSpill::query`], which is bounded by the page
//! limit and the segment size).
//!
//! The index is one sequence range per segment plus a bounded list of
//! unavailable ranges. A query reports every unavailable range that
//! intersects the scanned span, so a Trace view can explain why older data is
//! missing (quota eviction, queue overflow, write failure, clear).

use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    ops::ControlFlow,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, MutexGuard,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    can::CanFrame,
    event::Observed,
    ingest::SharedBatch,
    recording::{
        pcapng::{PcapNgInterface, PcapNgWriter},
        reader::{CancelToken, PcapNgReader, ReadErrorKind},
        RecordingWriter,
    },
    trace_history::{CanTraceFilter, EvictionSink, PressureLossSink},
    SourceId,
};

const FILE_PREFIX: &str = "canexus-spill-";
const FILE_SUFFIX: &str = ".pcapng";
const BUFFER_BYTES: usize = 64 * 1024;
const MIN_SEGMENT_BYTES: u64 = 4096;
/// Maximum retained unavailable-range records; older ones merge.
pub const MAX_GAP_RECORDS: usize = 256;
const MAX_RETRY_PATHS: usize = 64;
const EVENT_BYTES: u64 = std::mem::size_of::<Observed<CanFrame>>() as u64;
const STALE_AGE: Duration = Duration::from_secs(24 * 60 * 60);
static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);

/// Static configuration for one spill cache.
#[derive(Clone, Debug)]
pub struct SpillConfig {
    /// Cache directory owned by the spill (created if missing). Must not be a
    /// project or recording directory. At start, only per-instance
    /// `canexus-spill-*` directories older than 24 hours that contain nothing
    /// but regular `canexus-spill-*.pcapng` files (left behind by a killed
    /// process) are removed; younger directories, other instances and every
    /// other file are untouched. Leftover data is never indexed or queried.
    pub directory: PathBuf,
    /// Source whose evicted batches are accepted.
    pub source: SourceId,
    /// Fixed interface and clock table written into every segment.
    pub interfaces: Vec<PcapNgInterface>,
    /// Maximum committed bytes across all segments. At least twice
    /// `segment_bytes`.
    pub quota_bytes: u64,
    /// Rollover threshold per segment (at least 4096). A segment may exceed
    /// it by one batch.
    pub segment_bytes: u64,
    /// Maximum queued batches, excluding one in flight. Queued batches pin
    /// their backing allocation until written or dropped.
    pub queue_batches: usize,
    /// Maximum rows returned by one query page.
    pub max_page_rows: usize,
}

/// Spill service lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpillPhase {
    /// Accepting batches.
    Running,
    /// Input fenced; queued batches are being written.
    Draining,
    /// Worker exited; existing segments remain queryable until cleared.
    Stopped,
}

/// Why a sequence range is not available from the spill.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GapReason {
    /// The oldest segment was deleted to honor the byte quota.
    QuotaEvicted,
    /// The bounded queue was full; the batch was dropped without blocking.
    QueueFull,
    /// Creating or writing the segment failed.
    WriteFailed,
    /// The batch arrived after the spill stopped or was fenced.
    Stopped,
    /// The batch was invalid for this spill (wrong source, empty, or not
    /// strictly increasing).
    Rejected,
    /// The cache was cleared explicitly.
    Cleared,
    /// A segment file was missing or unreadable at query time.
    Unavailable,
    /// RAM headroom trimming released the batch without spilling it, because
    /// a queued spill batch would keep its memory reservation.
    MemoryPressure,
    /// Oldest records were merged after exceeding [`MAX_GAP_RECORDS`];
    /// the range may over-report loss.
    Merged,
}

/// An inclusive source-sequence range that the spill cannot serve.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpillGap {
    /// First sequence of the range.
    pub first_sequence: u64,
    /// Last sequence of the range (inclusive).
    pub last_sequence: u64,
    /// Observations known to be in the range (a lower bound after merges).
    pub events: u64,
    /// Cause of the loss.
    pub reason: GapReason,
}

/// Health counters and limits. All counters are cumulative since start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpillStats {
    /// Lifecycle phase.
    pub phase: SpillPhase,
    /// Batches currently waiting for the worker.
    pub queued_batches: usize,
    /// Batches accepted into the queue.
    pub accepted_batches: u64,
    /// Observations in accepted batches.
    pub accepted_events: u64,
    /// Batches fully written to a segment.
    pub written_batches: u64,
    /// Observations written to segments.
    pub written_events: u64,
    /// Batches dropped because the queue was full or the spill was fenced.
    pub dropped_batches: u64,
    /// Observations in dropped batches.
    pub dropped_events: u64,
    /// Batches rejected as invalid input.
    pub rejected_batches: u64,
    /// Batches lost to segment creation or write failures.
    pub failed_batches: u64,
    /// Observations in failed batches.
    pub failed_events: u64,
    /// Segment creation, write, seal or read-back errors.
    pub write_errors: u64,
    /// Segment deletion errors (deletion is retried).
    pub delete_errors: u64,
    /// Subset of `write_errors` reported by the OS as storage full or quota
    /// exceeded (ENOSPC, EDQUOT or the Windows equivalents). The spill keeps trying on later batches and
    /// recovers by itself when space returns.
    pub storage_full_errors: u64,
    /// Bytes of inline events pinned by batches waiting in the queue.
    pub queued_event_bytes: u64,
    /// Batches released by headroom trimming without spilling.
    pub pressure_released_batches: u64,
    /// Observations in those batches.
    pub pressure_released_events: u64,
    /// Segments currently indexed (sealed and active).
    pub segments: usize,
    /// Committed bytes across indexed segments.
    pub bytes: u64,
    /// Configured byte quota.
    pub quota_bytes: u64,
    /// Segments deleted by quota enforcement.
    pub quota_evicted_segments: u64,
    /// Observations deleted by quota enforcement.
    pub quota_evicted_events: u64,
    /// Oldest observation currently served from segments.
    pub oldest_sequence: Option<u64>,
    /// Newest observation currently served from segments.
    pub newest_sequence: Option<u64>,
    /// First sticky I/O error kind, if any.
    pub first_error: Option<io::ErrorKind>,
    /// True if `stop` returned before the worker exited.
    pub stop_timed_out: bool,
}

/// Why a submission did not enter the queue. The loss is already recorded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpillDrop {
    /// Queue full; capture was not blocked.
    QueueFull,
    /// Spill fenced or stopped.
    Stopped,
    /// Batch invalid for this spill.
    Rejected,
}

/// Query or lifecycle error.
#[derive(Debug)]
pub enum SpillError {
    /// Configuration is out of range.
    InvalidConfig(&'static str),
    /// Page limit is zero or above `max_page_rows`.
    InvalidLimit,
    /// The query was cancelled.
    Cancelled,
    /// A bounded wait elapsed.
    Timeout,
    /// I/O failure.
    Io(io::Error),
}

impl From<io::Error> for SpillError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A bounded sequence-range query over spilled history.
#[derive(Clone, Debug)]
pub struct SpillQuery {
    /// Inclusive lower sequence bound.
    pub first_sequence: u64,
    /// Inclusive upper sequence bound.
    pub last_sequence: u64,
    /// Maximum rows, `1..=max_page_rows`.
    pub limit: usize,
    /// Optional CAN/metadata predicate applied to rows.
    pub filter: Option<CanTraceFilter>,
    /// Optional cancellation checked between blocks.
    pub cancel: Option<CancelToken>,
}

/// One page of spilled observations plus explicit unavailable ranges.
#[derive(Clone, Debug, Default)]
pub struct SpilledPage {
    /// Matching observations in ascending source sequence.
    pub rows: Vec<Observed<CanFrame>>,
    /// Sequence to resume from, or `None` when the requested range is done.
    pub next_sequence: Option<u64>,
    /// Last sequence covered by this page's scan.
    pub scanned_through: u64,
    /// Unavailable ranges intersecting `first_sequence..=scanned_through`.
    pub gaps: Vec<SpillGap>,
}

struct Segment {
    path: PathBuf,
    first_sequence: u64,
    last_sequence: u64,
    events: u64,
    bytes: u64,
    sealed: bool,
}

struct State {
    phase: SpillPhase,
    queue: VecDeque<SharedBatch<CanFrame>>,
    stats: SpillStats,
    segments: VecDeque<Segment>,
    gaps: VecDeque<SpillGap>,
    last_accepted: Option<u64>,
    clear_requested: bool,
    clear_epoch: u64,
    worker_exited: bool,
    paused: bool,
    abandoned: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    source: SourceId,
    queue_capacity: usize,
    max_page_rows: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A poisoned lock only means a worker panic; state stays consistent
        // because every critical section is a short field update.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn push_gap(state: &mut State, gap: SpillGap) {
    state.gaps.push_back(gap);
    if state.gaps.len() > MAX_GAP_RECORDS {
        if let (Some(a), Some(b)) = (state.gaps.pop_front(), state.gaps.pop_front()) {
            state.gaps.push_front(SpillGap {
                first_sequence: a.first_sequence.min(b.first_sequence),
                last_sequence: a.last_sequence.max(b.last_sequence),
                events: a.events.saturating_add(b.events),
                reason: GapReason::Merged,
            });
        }
    }
}

fn batch_range(batch: &SharedBatch<CanFrame>) -> Option<(u64, u64)> {
    let events = batch.events();
    Some((events.first()?.id.sequence, events.last()?.id.sequence))
}

fn refresh_range(state: &mut State) {
    let mut populated = state.segments.iter().filter(|segment| segment.events > 0);
    state.stats.oldest_sequence = populated.next().map(|segment| segment.first_sequence);
    state.stats.newest_sequence = state
        .segments
        .iter()
        .rev()
        .find(|segment| segment.events > 0)
        .map(|segment| segment.last_sequence);
    state.stats.segments = state.segments.len();
}

/// Cheap, clonable submission handle for the history eviction hook.
#[derive(Clone)]
pub struct SpillSink {
    shared: Arc<Shared>,
}

impl SpillSink {
    /// Offers an evicted batch without blocking or disk I/O.
    ///
    /// On refusal the loss is recorded as a [`SpillGap`] and counters; the
    /// batch is released immediately.
    pub fn submit(&self, batch: SharedBatch<CanFrame>) -> Result<(), SpillDrop> {
        let shared = &self.shared;
        // O(n) validation runs before the state lock is taken.
        let range = batch_range(&batch);
        let internally_valid = range.is_some()
            && batch
                .events()
                .windows(2)
                .all(|pair| pair[0].id.sequence < pair[1].id.sequence)
            && batch
                .events()
                .iter()
                .all(|event| event.id.source == shared.source);
        let count = batch.len() as u64;
        let (first, last) = range.unwrap_or((0, 0));
        let mut state = shared.lock();
        let valid = internally_valid && state.last_accepted.is_none_or(|previous| first > previous);
        let (reason, refusal) = if !valid {
            (GapReason::Rejected, SpillDrop::Rejected)
        } else if state.phase != SpillPhase::Running {
            (GapReason::Stopped, SpillDrop::Stopped)
        } else if state.queue.len() >= shared.queue_capacity {
            (GapReason::QueueFull, SpillDrop::QueueFull)
        } else {
            state.last_accepted = Some(last);
            state.queue.push_back(batch);
            state.stats.accepted_batches += 1;
            state.stats.accepted_events += count;
            state.stats.queued_batches = state.queue.len();
            state.stats.queued_event_bytes += count * EVENT_BYTES;
            shared.changed.notify_all();
            return Ok(());
        };
        if refusal == SpillDrop::Rejected {
            state.stats.rejected_batches += 1;
        } else {
            state.stats.dropped_batches += 1;
            state.stats.dropped_events += count;
            state.last_accepted = Some(last);
            push_gap(
                &mut state,
                SpillGap {
                    first_sequence: first,
                    last_sequence: last,
                    events: count,
                    reason,
                },
            );
        }
        drop_after_unlock(state, batch);
        Err(refusal)
    }

    /// Records a range that RAM headroom trimming released without spilling.
    ///
    /// Queued spill batches stay charged to the shared memory budget, so
    /// handing pressure-evicted batches to the queue would not recover
    /// headroom. Such ranges become [`GapReason::MemoryPressure`] gaps.
    pub fn report_pressure_release(&self, first_sequence: u64, last_sequence: u64, events: u64) {
        let mut state = self.shared.lock();
        state.stats.pressure_released_batches += 1;
        state.stats.pressure_released_events += events;
        if state
            .last_accepted
            .is_none_or(|previous| last_sequence > previous)
        {
            state.last_accepted = Some(last_sequence);
        }
        push_gap(
            &mut state,
            SpillGap {
                first_sequence,
                last_sequence,
                events,
                reason: GapReason::MemoryPressure,
            },
        );
    }

    /// Adapts this sink to `TraceHistory::set_pressure_loss_sink`.
    pub fn into_pressure_sink(self) -> PressureLossSink {
        Box::new(move |first, last, events| self.report_pressure_release(first, last, events))
    }

    /// Adapts this sink to `TraceHistory::set_eviction_sink`.
    pub fn into_eviction_sink(self) -> EvictionSink<CanFrame> {
        Box::new(move |batch| {
            // Loss is already counted inside `submit`.
            let _ = self.submit(batch);
        })
    }
}

fn drop_after_unlock(state: MutexGuard<'_, State>, batch: SharedBatch<CanFrame>) {
    drop(state);
    drop(batch);
}

/// Owner of the spill worker, cache directory and index.
pub struct TraceSpill {
    shared: Arc<Shared>,
    directory: PathBuf,
}

impl TraceSpill {
    /// Validates the configuration, prepares the cache directory and starts
    /// the worker. Performs directory I/O on the caller's control thread.
    pub fn start(config: SpillConfig) -> Result<Self, SpillError> {
        Self::start_inner(config, None)
    }

    fn start_inner(config: SpillConfig, wrap: FileWrap) -> Result<Self, SpillError> {
        if config.segment_bytes < MIN_SEGMENT_BYTES {
            return Err(SpillError::InvalidConfig("segment_bytes below 4096"));
        }
        if config
            .segment_bytes
            .checked_mul(2)
            .is_none_or(|min| config.quota_bytes < min)
        {
            return Err(SpillError::InvalidConfig(
                "quota_bytes below twice segment_bytes",
            ));
        }
        if config.queue_batches == 0 || config.max_page_rows == 0 {
            return Err(SpillError::InvalidConfig("zero queue or page limit"));
        }
        // Validates the interface table without touching the disk.
        PcapNgWriter::new(io::sink(), &config.interfaces)?;
        fs::create_dir_all(&config.directory)?;
        sweep_stale(&config.directory, STALE_AGE);
        // Each instance owns a private session subdirectory, so the cache
        // directory itself may be shared by several instances.
        let session = config.directory.join(format!(
            "{FILE_PREFIX}{}-{:x}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos()),
            NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&session)?;
        let mut config = config;
        config.directory = session;

        let mut queue = VecDeque::new();
        queue
            .try_reserve_exact(config.queue_batches)
            .map_err(io::Error::other)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                phase: SpillPhase::Running,
                queue,
                stats: SpillStats {
                    phase: SpillPhase::Running,
                    queued_batches: 0,
                    queued_event_bytes: 0,
                    pressure_released_batches: 0,
                    pressure_released_events: 0,
                    accepted_batches: 0,
                    accepted_events: 0,
                    written_batches: 0,
                    written_events: 0,
                    dropped_batches: 0,
                    dropped_events: 0,
                    rejected_batches: 0,
                    failed_batches: 0,
                    failed_events: 0,
                    write_errors: 0,
                    delete_errors: 0,
                    storage_full_errors: 0,
                    segments: 0,
                    bytes: 0,
                    quota_bytes: config.quota_bytes,
                    quota_evicted_segments: 0,
                    quota_evicted_events: 0,
                    oldest_sequence: None,
                    newest_sequence: None,
                    first_error: None,
                    stop_timed_out: false,
                },
                segments: VecDeque::new(),
                gaps: VecDeque::with_capacity(MAX_GAP_RECORDS + 1),
                last_accepted: None,
                clear_requested: false,
                clear_epoch: 0,
                worker_exited: false,
                paused: false,
                abandoned: false,
            }),
            changed: Condvar::new(),
            source: config.source,
            queue_capacity: config.queue_batches,
            max_page_rows: config.max_page_rows,
        });
        let directory = config.directory.clone();
        let worker_shared = Arc::clone(&shared);
        let session_dir = config.directory.clone();
        thread::Builder::new()
            .name("canexus-trace-spill".into())
            .spawn(move || {
                let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                    Worker::new(&worker_shared, config, wrap).run();
                }));
                let mut state = worker_shared.lock();
                if outcome.is_err() {
                    state.stats.write_errors += 1;
                    state.stats.first_error.get_or_insert(io::ErrorKind::Other);
                }
                // Release queued batches and refuse further input.
                let leftover: Vec<_> = state.queue.drain(..).collect();
                for batch in &leftover {
                    if let Some((first, last)) = batch_range(batch) {
                        state.stats.failed_batches += 1;
                        state.stats.failed_events += batch.len() as u64;
                        push_gap(
                            &mut state,
                            SpillGap {
                                first_sequence: first,
                                last_sequence: last,
                                events: batch.len() as u64,
                                reason: GapReason::WriteFailed,
                            },
                        );
                    }
                }
                state.stats.queued_batches = 0;
                state.stats.queued_event_bytes = 0;
                state.phase = SpillPhase::Stopped;
                state.stats.phase = SpillPhase::Stopped;
                state.worker_exited = true;
                worker_shared.changed.notify_all();
                let abandoned = state.abandoned;
                let paths = if abandoned {
                    take_all(&mut state)
                } else {
                    Vec::new()
                };
                drop(state);
                drop(leftover);
                if abandoned {
                    remove_paths(&paths);
                    let _ = fs::remove_dir(&session_dir);
                }
            })?;
        Ok(Self { shared, directory })
    }

    /// Returns a submission handle for the history eviction hook.
    #[must_use]
    pub fn sink(&self) -> SpillSink {
        SpillSink {
            shared: Arc::clone(&self.shared),
        }
    }

    /// The cache directory.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Nonblocking health snapshot.
    #[must_use]
    pub fn stats(&self) -> SpillStats {
        let state = self.shared.lock();
        let mut stats = state.stats;
        stats.queued_batches = state.queue.len();
        stats
    }

    /// Currently recorded unavailable ranges, oldest first.
    #[must_use]
    pub fn gaps(&self) -> Vec<SpillGap> {
        self.shared.lock().gaps.iter().copied().collect()
    }

    /// Fences input, lets the worker write queued batches and seal the active
    /// segment, and waits at most `timeout`. Segments stay queryable.
    pub fn stop(&self, timeout: Duration) -> SpillStats {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        if state.phase == SpillPhase::Running {
            state.phase = SpillPhase::Draining;
            state.stats.phase = SpillPhase::Draining;
            self.shared.changed.notify_all();
        }
        while !state.worker_exited {
            let now = Instant::now();
            if now >= deadline {
                state.stats.stop_timed_out = true;
                break;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        let mut stats = state.stats;
        stats.queued_batches = state.queue.len();
        stats
    }

    /// Deletes all cache segments and records the range as
    /// [`GapReason::Cleared`]. Queued batches are discarded the same way.
    /// Waits at most `timeout` for the worker to release its active file.
    pub fn clear(&self, timeout: Duration) -> Result<(), SpillError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        let target = state.clear_epoch + 1;
        if !state.worker_exited {
            state.clear_requested = true;
            self.shared.changed.notify_all();
        }
        loop {
            if state.worker_exited {
                // The worker is gone (possibly just now, while we waited):
                // clear directly; no one else will serve the request.
                state.clear_requested = false;
                let paths = take_all(&mut state);
                drop(state);
                let failed = remove_paths(&paths);
                let _ = fs::remove_dir(&self.directory);
                if failed > 0 {
                    self.shared.lock().stats.delete_errors += failed;
                    return Err(SpillError::Io(io::Error::other("cache files not removed")));
                }
                return Ok(());
            }
            if state.clear_epoch >= target {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(SpillError::Timeout);
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Pauses or resumes the worker's consumption of the queue.
    ///
    /// For diagnostics and tests: while paused, accepted batches stay queued
    /// (and pinned) until the queue is full. Stopping overrides a pause.
    pub fn set_paused(&self, paused: bool) {
        let mut state = self.shared.lock();
        state.paused = paused;
        self.shared.changed.notify_all();
    }

    /// True while the segment is still part of the index (not evicted or cleared).
    fn is_indexed(&self, path: &Path) -> bool {
        self.shared.lock().segments.iter().any(|s| s.path == path)
    }

    /// Reads one bounded page of spilled observations.
    ///
    /// Scans only segments overlapping the requested range, each at most about
    /// `segment_bytes`, and stops after `limit` rows. Missing or corrupt
    /// segments yield [`GapReason::Unavailable`] gaps rather than failing the
    /// page.
    pub fn query(&self, query: &SpillQuery) -> Result<SpilledPage, SpillError> {
        if query.limit == 0 || query.limit > self.shared.max_page_rows {
            return Err(SpillError::InvalidLimit);
        }
        let mut page = SpilledPage::default();
        let outcome = self.scan_segments(
            query.first_sequence,
            query.last_sequence,
            query.cancel.as_ref(),
            |event| {
                if query.filter.is_some_and(|filter| !filter.matches(&event)) {
                    return ControlFlow::Continue(());
                }
                let sequence = event.id.sequence;
                page.rows.push(event);
                if page.rows.len() == query.limit {
                    page.next_sequence = sequence.checked_add(1);
                    return ControlFlow::Break(sequence);
                }
                ControlFlow::Continue(())
            },
        )?;
        page.scanned_through = outcome.stopped_at.unwrap_or(query.last_sequence);
        page.gaps = outcome.gaps_through(query.first_sequence, page.scanned_through);
        Ok(page)
    }

    /// Streams every spilled observation of `first_sequence..=last_sequence`
    /// to `visit` in ascending sequence order with one pass per segment.
    ///
    /// Unlike repeated [`TraceSpill::query`] pages this never rescans a
    /// segment, so whole-history queries stay linear. `visit` may return
    /// [`ControlFlow::Break`] to stop early. Unavailable ranges intersecting
    /// the scanned range are returned, never skipped silently; cancellation
    /// is checked between blocks.
    pub fn scan<F>(
        &self,
        first_sequence: u64,
        last_sequence: u64,
        cancel: Option<&CancelToken>,
        mut visit: F,
    ) -> Result<Vec<SpillGap>, SpillError>
    where
        F: FnMut(Observed<CanFrame>) -> ControlFlow<()>,
    {
        let outcome = self.scan_segments(first_sequence, last_sequence, cancel, |event| {
            let sequence = event.id.sequence;
            match visit(event) {
                ControlFlow::Continue(()) => ControlFlow::Continue(()),
                ControlFlow::Break(()) => ControlFlow::Break(sequence),
            }
        })?;
        let through = outcome.stopped_at.unwrap_or(last_sequence);
        Ok(outcome.gaps_through(first_sequence, through))
    }

    fn scan_segments<F>(
        &self,
        first_sequence: u64,
        last_sequence: u64,
        cancel: Option<&CancelToken>,
        mut visit: F,
    ) -> Result<ScanOutcome, SpillError>
    where
        F: FnMut(Observed<CanFrame>) -> ControlFlow<u64>,
    {
        let (segments, gaps) = {
            let state = self.shared.lock();
            let segments: Vec<_> = state
                .segments
                .iter()
                .filter(|segment| {
                    segment.events > 0
                        && segment.last_sequence >= first_sequence
                        && segment.first_sequence <= last_sequence
                })
                .map(|segment| {
                    (
                        segment.path.clone(),
                        segment.first_sequence,
                        segment.last_sequence,
                        segment.events,
                        segment.bytes,
                    )
                })
                .collect();
            (segments, state.gaps.iter().copied().collect::<Vec<_>>())
        };
        let mut stopped_at = None;
        let mut extra = Vec::new();
        let mut stats_errors = 0_u64;
        'segments: for (path, seg_first, seg_last, events, bytes) in segments {
            let unavailable = |extra: &mut Vec<SpillGap>| {
                extra.push(SpillGap {
                    first_sequence: seg_first,
                    last_sequence: seg_last,
                    events,
                    reason: GapReason::Unavailable,
                });
            };
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(_) => {
                    unavailable(&mut extra);
                    // A segment evicted or cleared after the snapshot was
                    // taken is expected loss (NotFound on Unix, possibly
                    // PermissionDenied for a delete-pending file on Windows),
                    // not a storage error: whatever the error kind, only a
                    // segment that is still indexed counts as a read-back
                    // error in the health counters.
                    if self.is_indexed(&path) {
                        stats_errors += 1;
                    }
                    continue;
                }
            };
            let mut reader =
                PcapNgReader::new(BufReader::with_capacity(BUFFER_BYTES, file.take(bytes)));
            if let Some(token) = cancel {
                reader.set_cancel(token.clone());
            }
            loop {
                match reader.next_frame() {
                    Ok(Some(frame)) => {
                        let event = frame.observed;
                        let sequence = event.id.sequence;
                        if sequence < first_sequence {
                            continue;
                        }
                        if sequence > last_sequence {
                            break 'segments;
                        }
                        if let ControlFlow::Break(at) = visit(event) {
                            stopped_at = Some(at);
                            break 'segments;
                        }
                    }
                    Ok(None) => break,
                    Err(error) if error.kind == ReadErrorKind::Cancelled => {
                        return Err(SpillError::Cancelled);
                    }
                    Err(_) => {
                        unavailable(&mut extra);
                        // Same rule as for open: a read that fails because
                        // the segment was deleted meanwhile is not an error.
                        if self.is_indexed(&path) {
                            stats_errors += 1;
                        }
                        break;
                    }
                }
            }
        }
        if stats_errors > 0 {
            self.shared.lock().stats.write_errors += stats_errors;
        }
        Ok(ScanOutcome {
            stopped_at,
            gaps: gaps.into_iter().chain(extra).collect(),
        })
    }
}

/// Result of one segment pass: where the visitor stopped and every known
/// unavailable range (not yet narrowed to the scanned span).
struct ScanOutcome {
    stopped_at: Option<u64>,
    gaps: Vec<SpillGap>,
}

impl ScanOutcome {
    fn gaps_through(self, first: u64, last: u64) -> Vec<SpillGap> {
        let mut gaps: Vec<_> = self
            .gaps
            .into_iter()
            .filter(|gap| gap.last_sequence >= first && gap.first_sequence <= last)
            .collect();
        gaps.sort_by_key(|gap| (gap.first_sequence, gap.last_sequence));
        gaps
    }
}

impl Drop for TraceSpill {
    /// Fences input and removes the session cache without waiting: the
    /// worker deletes it on exit, or it is deleted here if already stopped.
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        if state.phase == SpillPhase::Running {
            state.phase = SpillPhase::Draining;
            state.stats.phase = SpillPhase::Draining;
        }
        state.paused = false;
        if state.worker_exited {
            let paths = take_all(&mut state);
            drop(state);
            remove_paths(&paths);
            let _ = fs::remove_dir(&self.directory);
        } else {
            state.abandoned = true;
            self.shared.changed.notify_all();
        }
    }
}

fn is_full(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// True for exactly `canexus-spill-<pid>-<hex time>-<n>`.
fn is_session_dir(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(FILE_PREFIX) else {
        return false;
    };
    let mut parts = rest.split('-');
    let digits = |part: Option<&str>, radix: u32| {
        part.is_some_and(|part| !part.is_empty() && part.chars().all(|c| c.is_digit(radix)))
    };
    digits(parts.next(), 10)
        && digits(parts.next(), 16)
        && digits(parts.next(), 10)
        && parts.next().is_none()
}

fn is_spill_file(name: &str) -> bool {
    name.starts_with(FILE_PREFIX) && name.ends_with(FILE_SUFFIX)
}

/// Removes abandoned session directories with no activity for `min_age`.
///
/// A directory qualifies only if it is a real directory (not a symlink) named
/// exactly `canexus-spill-<pid>-<hex>-<n>` and contains nothing but regular
/// `canexus-spill-*.pcapng` files. Activity is the newest modification time
/// of the directory and of every file in it: a live instance appends to its
/// open segment (which does not touch the directory mtime), so a live
/// low-traffic instance is never mistaken for a dead one while it keeps
/// writing. A live instance that writes nothing for `min_age` (24 h) is
/// indistinguishable from a dead one; this age-only heuristic is the
/// documented residual risk. Errors are ignored: a failed sweep must not
/// prevent starting.
fn sweep_stale(cache: &Path, min_age: Duration) {
    sweep_stale_at(cache, min_age, SystemTime::now());
}

/// [`sweep_stale`] with an injectable clock (tests).
///
/// Modification times are read by path (`fs::metadata(path)`, which opens the
/// file or directory), never from `DirEntry::metadata`: on Windows the latter
/// comes from the directory enumeration, which NTFS updates lazily for files
/// held open, so a live, appended segment could look stale.
fn sweep_stale_at(cache: &Path, min_age: Duration, now: SystemTime) {
    let Ok(entries) = fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() || !is_session_dir(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(mut newest) = fs::metadata(entry.path()).and_then(|meta| meta.modified()) else {
            continue;
        };
        let Ok(children) = fs::read_dir(entry.path()) else {
            continue;
        };
        let mut files = Vec::new();
        let mut only_spill = true;
        for child in children.flatten() {
            let regular = child.file_type().is_ok_and(|kind| kind.is_file());
            if regular && is_spill_file(&child.file_name().to_string_lossy()) {
                match fs::metadata(child.path()).and_then(|meta| meta.modified()) {
                    Ok(modified) => newest = newest.max(modified),
                    Err(_) => only_spill = false,
                }
                files.push(child.path());
            } else {
                only_spill = false;
            }
        }
        let old = now.duration_since(newest).is_ok_and(|age| age >= min_age);
        if only_spill && old {
            for file in files {
                let _ = fs::remove_file(file);
            }
            let _ = fs::remove_dir(entry.path());
        }
    }
}

fn remove_paths(paths: &[PathBuf]) -> u64 {
    let mut failed = 0;
    for path in paths {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => failed += 1,
        }
    }
    failed
}

/// Removes every segment from the index, recording the cleared range.
fn take_all(state: &mut State) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut range: Option<(u64, u64, u64)> = None;
    while let Some(segment) = state.segments.pop_front() {
        if segment.events > 0 {
            range = Some(match range {
                None => (
                    segment.first_sequence,
                    segment.last_sequence,
                    segment.events,
                ),
                Some((first, last, events)) => (
                    first.min(segment.first_sequence),
                    last.max(segment.last_sequence),
                    events + segment.events,
                ),
            });
        }
        paths.push(segment.path);
    }
    if let Some((first_sequence, last_sequence, events)) = range {
        push_gap(
            state,
            SpillGap {
                first_sequence,
                last_sequence,
                events,
                reason: GapReason::Cleared,
            },
        );
    }
    state.stats.bytes = 0;
    refresh_range(state);
    paths
}

/// Test seam: replaces the output of a freshly created segment file, so
/// storage-full and other write failures can be injected deterministically.
/// Production always passes `None` (one `Option` check per segment open).
type FileWrap = Option<Arc<dyn Fn(File) -> Box<dyn Write + Send> + Send + Sync>>;

/// Counts bytes that reach the file, so committed sizes are exact.
struct CountingFile {
    file: Box<dyn Write + Send>,
    written: Arc<AtomicU64>,
    /// Set after a failed segment: every further write is refused, so a
    /// buffer drop-flush cannot append bytes past the committed length.
    closed: Arc<AtomicBool>,
}

impl Write for CountingFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::Acquire) {
            return Err(io::Error::other("spill segment closed after failure"));
        }
        let count = self.file.write(bytes)?;
        self.written.fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(io::Error::other("spill segment closed after failure"));
        }
        self.file.flush()
    }
}

struct Active {
    writer: PcapNgWriter<BufWriter<CountingFile>>,
    written: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    file: File,
}

struct Worker<'a> {
    shared: &'a Shared,
    directory: PathBuf,
    interfaces: Vec<PcapNgInterface>,
    quota_bytes: u64,
    segment_bytes: u64,
    next_index: u64,
    active: Option<Active>,
    retry: Vec<PathBuf>,
    wrap: FileWrap,
}

impl<'a> Worker<'a> {
    fn new(shared: &'a Shared, config: SpillConfig, wrap: FileWrap) -> Self {
        Self {
            shared,
            directory: config.directory,
            interfaces: config.interfaces,
            quota_bytes: config.quota_bytes,
            segment_bytes: config.segment_bytes,
            next_index: 0,
            active: None,
            retry: Vec::new(),
            wrap,
        }
    }

    fn run(&mut self) {
        loop {
            let mut state = self.shared.lock();
            while !state.clear_requested
                && state.phase == SpillPhase::Running
                && (state.queue.is_empty() || state.paused)
            {
                state = self
                    .shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if state.clear_requested {
                let discarded: Vec<_> = state.queue.drain(..).collect();
                for batch in &discarded {
                    if let Some((first, last)) = batch_range(batch) {
                        push_gap(
                            &mut state,
                            SpillGap {
                                first_sequence: first,
                                last_sequence: last,
                                events: batch.len() as u64,
                                reason: GapReason::Cleared,
                            },
                        );
                    }
                }
                state.stats.queued_batches = 0;
                state.stats.queued_event_bytes = 0;
                drop(state);
                drop(discarded);
                // Close the active file before deleting it.
                self.active = None;
                let mut state = self.shared.lock();
                let paths = take_all(&mut state);
                drop(state);
                self.delete(paths);
                let mut state = self.shared.lock();
                state.clear_requested = false;
                state.clear_epoch += 1;
                self.shared.changed.notify_all();
                continue;
            }
            let Some(batch) = state.queue.pop_front() else {
                // Draining with an empty queue: finish.
                drop(state);
                self.seal();
                self.delete(Vec::new());
                return;
            };
            state.stats.queued_batches = state.queue.len();
            state.stats.queued_event_bytes = state
                .stats
                .queued_event_bytes
                .saturating_sub(batch.len() as u64 * EVENT_BYTES);
            drop(state);
            self.write(&batch);
            drop(batch);
            self.delete(Vec::new());
        }
    }

    fn fail(&mut self, kind: io::ErrorKind, first: u64, last: u64, events: u64) {
        let mut state = self.shared.lock();
        state.stats.write_errors += 1;
        if is_full(kind) {
            state.stats.storage_full_errors += 1;
        }
        state.stats.failed_batches += 1;
        state.stats.failed_events += events;
        state.stats.first_error.get_or_insert(kind);
        push_gap(
            &mut state,
            SpillGap {
                first_sequence: first,
                last_sequence: last,
                events,
                reason: GapReason::WriteFailed,
            },
        );
    }

    fn write(&mut self, batch: &SharedBatch<CanFrame>) {
        let Some((first, last)) = batch_range(batch) else {
            return;
        };
        let events = batch.len() as u64;
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.written.load(Ordering::Relaxed) >= self.segment_bytes)
        {
            self.seal();
        }
        if self.active.is_none() {
            match self.open() {
                Ok(active) => self.active = Some(active),
                Err(error) => {
                    self.fail(error.kind(), first, last, events);
                    return;
                }
            }
        }
        let Some(active) = self.active.as_mut() else {
            return;
        };
        match active.writer.write_batch(batch) {
            Ok(()) => {
                let bytes = active.written.load(Ordering::Relaxed);
                let mut state = self.shared.lock();
                if let Some(segment) = state.segments.back_mut() {
                    if segment.events == 0 {
                        segment.first_sequence = first;
                    }
                    segment.last_sequence = last;
                    segment.events += events;
                    let grown = bytes - segment.bytes;
                    segment.bytes = bytes;
                    state.stats.bytes += grown;
                }
                state.stats.written_batches += 1;
                state.stats.written_events += events;
                refresh_range(&mut state);
                let evicted = self.enforce_quota(&mut state);
                drop(state);
                self.delete(evicted);
            }
            Err(error) => {
                // Keep the committed prefix; the failed batch is lost.
                self.fail(error.kind(), first, last, events);
                self.seal_failed();
            }
        }
    }

    fn open(&mut self) -> io::Result<Active> {
        let index = self.next_index;
        self.next_index += 1;
        // The session directory is recreated after an explicit clear.
        fs::create_dir_all(&self.directory)?;
        let path = self
            .directory
            .join(format!("{FILE_PREFIX}{index:012}{FILE_SUFFIX}"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let probe = file.try_clone()?;
        let written = Arc::new(AtomicU64::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let output = BufWriter::with_capacity(
            BUFFER_BYTES,
            CountingFile {
                file: match &self.wrap {
                    Some(wrap) => wrap(file),
                    None => Box::new(file),
                },
                written: Arc::clone(&written),
                closed: Arc::clone(&closed),
            },
        );
        let writer = match PcapNgWriter::new(output, &self.interfaces) {
            Ok(writer) => writer,
            Err(error) => {
                drop(probe);
                let _ = fs::remove_file(&path);
                return Err(error);
            }
        };
        let mut state = self.shared.lock();
        state.segments.push_back(Segment {
            path,
            first_sequence: 0,
            last_sequence: 0,
            events: 0,
            bytes: 0,
            sealed: false,
        });
        refresh_range(&mut state);
        Ok(Active {
            writer,
            written,
            closed,
            file: probe,
        })
    }

    /// Orderly seal of the active segment.
    fn seal(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        let result = active.writer.finalize();
        drop(active);
        let mut state = self.shared.lock();
        if let Err(error) = result {
            state.stats.write_errors += 1;
            if is_full(error.kind()) {
                state.stats.storage_full_errors += 1;
            }
            state.stats.first_error.get_or_insert(error.kind());
        }
        self.finish_segment(&mut state);
    }

    /// Seal after a write error: truncate the unindexed tail best-effort.
    fn seal_failed(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        let committed = {
            let state = self.shared.lock();
            state.segments.back().map_or(0, |segment| segment.bytes)
        };
        // Refuse the buffer's drop-flush first, then cut the file back.
        active.closed.store(true, Ordering::Release);
        let Active { writer, file, .. } = active;
        drop(writer);
        let _ = file.set_len(committed);
        drop(file);
        let mut state = self.shared.lock();
        self.finish_segment(&mut state);
    }

    fn finish_segment(&mut self, state: &mut State) {
        let mut path = None;
        if let Some(segment) = state.segments.back_mut() {
            if segment.events == 0 {
                path = Some(segment.path.clone());
            } else {
                segment.sealed = true;
            }
        }
        if let Some(path) = path {
            state.segments.pop_back();
            self.retry.push(path);
        }
        refresh_range(state);
    }

    fn enforce_quota(&self, state: &mut State) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        while state.stats.bytes > self.quota_bytes {
            let Some(front) = state.segments.front() else {
                break;
            };
            if !front.sealed {
                break;
            }
            let Some(segment) = state.segments.pop_front() else {
                break;
            };
            state.stats.bytes = state.stats.bytes.saturating_sub(segment.bytes);
            state.stats.quota_evicted_segments += 1;
            state.stats.quota_evicted_events += segment.events;
            push_gap(
                state,
                SpillGap {
                    first_sequence: segment.first_sequence,
                    last_sequence: segment.last_sequence,
                    events: segment.events,
                    reason: GapReason::QuotaEvicted,
                },
            );
            paths.push(segment.path);
        }
        refresh_range(state);
        paths
    }

    /// Deletes files outside the state lock; failed deletions are retried.
    fn delete(&mut self, mut paths: Vec<PathBuf>) {
        paths.append(&mut self.retry);
        let mut errors = 0;
        for path in paths {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => {
                    errors += 1;
                    if self.retry.len() < MAX_RETRY_PATHS {
                        self.retry.push(path);
                    }
                }
            }
        }
        if errors > 0 {
            self.shared.lock().stats.delete_errors += errors;
        }
    }
}

#[cfg(test)]
mod cross_process_tests;
#[cfg(test)]
mod fault_tests;
