//! Whole-history Trace query (DEV-008, REQ-TRACE-047/048/051).
//!
//! A query scans the retained RAM history plus the available disk spill once,
//! applies a view's filters, aggregates for Fixed mode, sorts, and produces an
//! index of matching events in sort order. The index holds one small [`Entry`]
//! per match (an event sequence plus aggregate numbers), never a GUI object or
//! a copy of a RAM-resident frame; a page of at most
//! [`crate::capture::ROW_LIMIT`] events is materialised from it on demand.
//!
//! Resource bounds:
//! - At most [`QuerySpec::max_results`] entries are kept. When more rows
//!   match, the query keeps the first `max_results` in sort order (a bounded
//!   top-N selection, exact for every sort column), counts all matches and
//!   reports the truncation; nothing is dropped silently.
//! - The scan working set is at most `2 * max_results` candidates plus the
//!   copied spilled events of kept candidates; see [`QueryResult::memory_bytes`].
//! - Fixed aggregation keeps one latest event per message identity, bounded by
//!   `max_results` identities; frames of further identities are counted in
//!   [`QueryResult::notes`].
//! - Cancellation is checked every few thousand events and inside the spill
//!   reader, so a superseded query ends promptly.
//!
//! Live capture: the RAM part is a snapshot of the retained batches taken from
//! the capture worker through a [`HistoryProbe`] (see `canexus_core::trace_query`);
//! the worker only clones batch handles and never waits for the query.

use std::{
    collections::HashMap,
    mem::size_of,
    ops::ControlFlow,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, Observed},
    recording::reader::CancelToken,
    time::EventTimestamp,
    trace_query::{HistoryProbe, ProbeError, RetainedView},
    trace_spill::{SpillError, SpillGap, TraceSpill},
    SourceId,
};

use crate::{
    capture::StoppedHistory,
    dbc_library::DbcSlot,
    trace_controls::{numeric_sort_key, Column, TraceFilters},
    trace_format::{dbc_message_name, TimeOrigins, ViewContext},
    trace_projection::{cycle_ms, delta_ns, MessageIdentity, TraceMode, TraceRow},
};

/// Default entry cap of one result index. About 40 bytes per entry, so the
/// index of one view stays near 8 MB; the transient scan set is a few times
/// that.
pub(crate) const DEFAULT_MAX_RESULTS: usize = 200_000;
/// Hard ceiling accepted for a configured cap (slots are `u32`).
pub(crate) const MAX_RESULTS_CEILING: usize = 4_000_000;
/// Events between cancellation and progress checks.
const CHECK_EVERY: u64 = 4096;
/// Most previous timestamps remembered for the Delta sort.
const MAX_DELTA_KEYS: usize = 262_144;
/// Longest wait for the capture worker to hand over its retained batches.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Marks an entry whose event is still in RAM (fetched by sequence).
const IN_RAM: u32 = u32::MAX;
/// Marks an absent optional number inside an [`Entry`].
const NONE: u64 = u64::MAX;

/// What a query computes. Built from a view's controls.
pub(crate) struct QuerySpec {
    pub(crate) mode: TraceMode,
    pub(crate) filters: TraceFilters,
    pub(crate) sort: Column,
    pub(crate) descending: bool,
    /// Whether rows need the same-ID delta (Delta column visible or sorted).
    pub(crate) need_delta: bool,
    /// Entry cap, `1..=`[`MAX_RESULTS_CEILING`].
    pub(crate) max_results: usize,
}

/// Where the history comes from.
#[derive(Clone)]
pub(crate) struct HistorySource {
    pub(crate) ram: RamSource,
    pub(crate) spill: Option<Arc<TraceSpill>>,
}

/// The RAM part of a [`HistorySource`].
#[derive(Clone)]
pub(crate) enum RamSource {
    /// Stopped measurement: immutable, read directly.
    Archive(Arc<StoppedHistory>),
    /// Running capture: batches are requested from the capture worker.
    Live(HistoryProbe<CanFrame>),
}

impl HistorySource {
    fn ram_view(&self, cancel: &CancelToken) -> Result<RetainedView<CanFrame>, QueryError> {
        match &self.ram {
            RamSource::Archive(archive) => Ok(RetainedView::from_history(archive.history())),
            RamSource::Live(probe) => probe
                .request()
                .and_then(|ticket| ticket.wait(cancel, PROBE_TIMEOUT))
                .map_err(|error| match error {
                    ProbeError::Cancelled => QueryError::Cancelled,
                    ProbeError::Closed => {
                        QueryError::Source("The capture ended; search again.".to_owned())
                    }
                    ProbeError::TimedOut => QueryError::Source(
                        "The capture worker did not answer the history request.".to_owned(),
                    ),
                }),
        }
    }
}

/// Why a query or page fetch produced no result.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum QueryError {
    /// Superseded; not shown to the user.
    Cancelled,
    /// The history could not be read.
    Source(String),
}

/// Scan progress shared with the view, readable without locks.
#[derive(Default)]
pub(crate) struct Progress {
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    /// Fraction in `0.0..=1.0`; an unknown total reads as 0.
    pub(crate) fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        (self.done.load(Ordering::Relaxed) as f32 / total as f32).min(1.0)
    }
}

/// One matching row of the index.
///
/// Chronological rows use `first == seq`, `count == 1` and `aux` for the
/// same-ID delta. Fixed rows use `first`, `count` and `aux` for first
/// sequence, message count and cycle; `seq` is the latest frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub(crate) seq: u64,
    first: u64,
    count: u64,
    aux: u64,
    /// [`IN_RAM`], or the index of the copied event in `QueryResult::spilled`.
    slot: u32,
}

/// The finished, immutable index of one query.
pub(crate) struct QueryResult {
    pub(crate) mode: TraceMode,
    /// Matches in sort order, at most the spec's cap.
    pub(crate) entries: Vec<Entry>,
    /// Frames that were only on disk at query time, referenced by `slot`.
    spilled: Vec<Observed<CanFrame>>,
    /// All rows that matched (more than `entries.len()` when truncated).
    pub(crate) total_matches: u64,
    /// Events read, from disk and RAM.
    pub(crate) scanned_events: u64,
    /// Newest RAM sequence when the query started; later events are not in
    /// the result.
    pub(crate) newest_sequence: Option<u64>,
    /// Unavailable disk ranges intersecting the scan.
    pub(crate) gaps: Vec<SpillGap>,
    /// Limits or failures that affected the result, in plain words.
    pub(crate) notes: Vec<String>,
    /// Entry cap the query ran with.
    pub(crate) max_results: usize,
    /// Estimated bytes held by the index and the copied spilled events.
    pub(crate) memory_bytes: usize,
}

impl QueryResult {
    /// Whether matches beyond the cap were counted but not kept.
    pub(crate) fn truncated(&self) -> bool {
        self.total_matches > self.entries.len() as u64
    }
}

/// Per-row numbers shown next to a materialised event.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RowStat {
    pub(crate) first_sequence: u64,
    pub(crate) count: u64,
    pub(crate) cycle_ticks: Option<u64>,
    pub(crate) delta_ns: Option<u64>,
}

/// A page of a result, materialised.
pub(crate) struct PageRows {
    pub(crate) events: Arc<[Observed<CanFrame>]>,
    pub(crate) stats: Arc<[RowStat]>,
    /// Index entries whose RAM event was released after the query started.
    pub(crate) released: u64,
    /// Sequence range of those entries.
    pub(crate) released_range: Option<(u64, u64)>,
}

/// Sort key of a candidate. One variant is used per query.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Key<'n> {
    Num(Option<u64>),
    Data(DataKey),
    Name(Option<&'n str>),
}

/// Payload bytes ordered like slices (zero padded, then by length).
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct DataKey {
    bytes: [u8; 64],
    len: u8,
}

struct Cand<'n> {
    key: Key<'n>,
    entry: Entry,
}

struct Agg {
    latest: Observed<CanFrame>,
    first_sequence: u64,
    count: u64,
    cycle_ticks: Option<u64>,
}

struct Scanner<'a> {
    spec: &'a QuerySpec,
    ctx: ViewContext<'a>,
    cancel: &'a CancelToken,
    progress: &'a Progress,
    /// Sequences below this come from disk.
    ram_oldest: u64,
    cands: Vec<Cand<'a>>,
    spilled: Vec<Observed<CanFrame>>,
    total: u64,
    scanned: u64,
    previous: HashMap<(SourceId, ChannelId, CanId), EventTimestamp>,
    delta_dropped: u64,
    aggregates: HashMap<MessageIdentity, Agg>,
    identities_dropped: u64,
}

impl<'a> Scanner<'a> {
    fn key(&self, row: &TraceRow<'_>) -> Key<'a> {
        match self.spec.sort {
            Column::Data => {
                let data = row.event.value.data();
                let mut bytes = [0_u8; 64];
                let len = data.len().min(64);
                bytes[..len].copy_from_slice(&data[..len]);
                Key::Data(DataKey {
                    bytes,
                    len: len as u8,
                })
            }
            Column::Name => {
                let slots: &'a [DbcSlot] = self.ctx.dbc;
                Key::Name(dbc_message_name(
                    slots,
                    row.event.channel,
                    row.event.value.id(),
                ))
            }
            // Fixed rows by first appearance, as the page sort does.
            Column::Sequence if self.spec.mode == TraceMode::Fixed => {
                Key::Num(Some(row.first_sequence))
            }
            column => Key::Num(numeric_sort_key(column, row)),
        }
    }

    /// Keeps the best `max_results` candidates and the spilled events they use.
    fn shrink(&mut self) {
        let descending = self.spec.descending;
        self.cands.sort_unstable_by(|a, b| {
            let ordering = (a.key, a.entry.first).cmp(&(b.key, b.entry.first));
            if descending {
                ordering.reverse()
            } else {
                ordering
            }
        });
        self.cands.truncate(self.spec.max_results);
        if self.spilled.len() > self.cands.len() {
            let mut kept = Vec::with_capacity(self.cands.len());
            for cand in &mut self.cands {
                if cand.entry.slot != IN_RAM {
                    kept.push(self.spilled[cand.entry.slot as usize]);
                    cand.entry.slot = (kept.len() - 1) as u32;
                }
            }
            self.spilled = kept;
        }
    }

    fn offer(&mut self, row: &TraceRow<'_>, aux: u64) {
        if !self.spec.filters.matches(row, &self.ctx) {
            return;
        }
        self.total += 1;
        let event = row.event;
        let slot = if event.id.sequence < self.ram_oldest {
            self.spilled.push(*event);
            (self.spilled.len() - 1) as u32
        } else {
            IN_RAM
        };
        let cand = Cand {
            key: self.key(row),
            entry: Entry {
                seq: event.id.sequence,
                first: row.first_sequence,
                count: row.count,
                aux,
                slot,
            },
        };
        self.cands.push(cand);
        if self.cands.len() >= self.spec.max_results.saturating_mul(2) {
            self.shrink();
        }
    }

    fn event(&mut self, event: &Observed<CanFrame>) -> Result<(), QueryError> {
        self.scanned += 1;
        if self.scanned.is_multiple_of(CHECK_EVERY) {
            self.progress.done.store(self.scanned, Ordering::Relaxed);
            if self.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
        }
        match self.spec.mode {
            TraceMode::Chronological => {
                let mut row = TraceRow::new(event);
                if self.spec.need_delta {
                    let key = (event.id.source, event.channel, event.value.id());
                    if self.previous.len() < MAX_DELTA_KEYS || self.previous.contains_key(&key) {
                        row.delta_ns = self
                            .previous
                            .insert(key, event.timestamp)
                            .and_then(|previous| delta_ns(previous, event.timestamp));
                    } else {
                        self.delta_dropped += 1;
                    }
                }
                self.offer(&row, row.delta_ns.unwrap_or(NONE));
            }
            TraceMode::Fixed => self.aggregate(event),
        }
        Ok(())
    }

    fn aggregate(&mut self, event: &Observed<CanFrame>) {
        let identities = self.aggregates.len();
        match self.aggregates.entry(MessageIdentity::from(event)) {
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let agg = slot.get_mut();
                agg.cycle_ticks = cycle_ms(&agg.latest, event);
                agg.latest = *event;
                agg.count = agg.count.saturating_add(1);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                if identities >= self.spec.max_results {
                    self.identities_dropped += 1;
                    return;
                }
                slot.insert(Agg {
                    latest: *event,
                    first_sequence: event.id.sequence,
                    count: 1,
                    cycle_ticks: None,
                });
            }
        }
    }

    /// Fixed rows exist only after every event was aggregated.
    fn offer_aggregates(&mut self) -> Result<(), QueryError> {
        let aggregates = std::mem::take(&mut self.aggregates);
        for (index, agg) in aggregates.values().enumerate() {
            if (index as u64).is_multiple_of(CHECK_EVERY) && self.cancel.is_cancelled() {
                return Err(QueryError::Cancelled);
            }
            let row = TraceRow {
                event: &agg.latest,
                first_sequence: agg.first_sequence,
                count: agg.count,
                cycle_ticks: agg.cycle_ticks,
                delta_ns: None,
            };
            self.offer(&row, agg.cycle_ticks.unwrap_or(NONE));
        }
        Ok(())
    }
}

/// Everything one query run needs, owned so it can move to a worker thread.
pub(crate) struct QueryRequest {
    pub(crate) spec: QuerySpec,
    pub(crate) origins: TimeOrigins,
    pub(crate) dbc: Vec<DbcSlot>,
    pub(crate) source: HistorySource,
    pub(crate) cancel: CancelToken,
    pub(crate) progress: Arc<Progress>,
}

/// Runs a query to completion or cancellation.
pub(crate) fn run(request: QueryRequest) -> Result<QueryResult, QueryError> {
    let QueryRequest {
        spec,
        origins,
        dbc,
        source,
        cancel,
        progress,
    } = request;
    let view = source.ram_view(&cancel)?;
    let ram_oldest = view.oldest_sequence();
    let newest_sequence = view.newest_sequence();
    let spill_events = source
        .spill
        .as_ref()
        .map_or(0, |spill| spill.stats().written_events);
    progress
        .total
        .store(view.len() as u64 + spill_events, Ordering::Relaxed);
    let ctx = ViewContext {
        origins: Some(&origins),
        dbc: &dbc,
        ..ViewContext::default()
    };
    let mut scanner = Scanner {
        spec: &spec,
        ctx,
        cancel: &cancel,
        progress: &progress,
        ram_oldest: ram_oldest.unwrap_or(u64::MAX),
        cands: Vec::new(),
        spilled: Vec::new(),
        total: 0,
        scanned: 0,
        previous: HashMap::new(),
        delta_dropped: 0,
        aggregates: HashMap::new(),
        identities_dropped: 0,
    };
    let mut gaps = Vec::new();
    let mut notes = Vec::new();
    if let (Some(spill), Some(last)) = (&source.spill, scanner.ram_oldest.checked_sub(1)) {
        let mut failure = None;
        let result = spill.scan(0, last, Some(&cancel), |event| {
            match scanner.event(&event) {
                Ok(()) => ControlFlow::Continue(()),
                Err(error) => {
                    failure = Some(error);
                    ControlFlow::Break(())
                }
            }
        });
        if let Some(error) = failure {
            return Err(error);
        }
        match result {
            Ok(found) => gaps = found,
            Err(SpillError::Cancelled) => return Err(QueryError::Cancelled),
            Err(error) => notes.push(format!(
                "Disk history could not be searched ({error:?}); only RAM is included."
            )),
        }
    }
    // Release each batch as soon as it is scanned: evicted data must not stay
    // pinned (and charged to the capture budget) for the rest of the scan.
    for batch in view.into_batches() {
        for event in batch.events() {
            scanner.event(event)?;
        }
    }
    if spec.mode == TraceMode::Fixed {
        scanner.offer_aggregates()?;
    }
    scanner.shrink();
    if scanner.identities_dropped > 0 {
        notes.push(format!(
            "More than {} message identities: {} frames of further identities are not aggregated.",
            spec.max_results, scanner.identities_dropped
        ));
    }
    if scanner.delta_dropped > 0 {
        notes.push(format!(
            "Delta is unknown for {} frames of IDs beyond the first {MAX_DELTA_KEYS}.",
            scanner.delta_dropped
        ));
    }
    progress.done.store(scanner.scanned, Ordering::Relaxed);
    let entries: Vec<Entry> = scanner.cands.iter().map(|cand| cand.entry).collect();
    let memory_bytes = entries.capacity() * size_of::<Entry>()
        + scanner.spilled.len() * size_of::<Observed<CanFrame>>();
    Ok(QueryResult {
        mode: spec.mode,
        entries,
        spilled: scanner.spilled,
        total_matches: scanner.total,
        scanned_events: scanner.scanned,
        newest_sequence,
        gaps,
        notes,
        max_results: spec.max_results,
        memory_bytes,
    })
}

/// Materialises `start..start + len` of `result` (clamped to its length).
///
/// RAM entries are looked up by sequence in a fresh view of the history; an
/// entry whose event has left RAM since the query is reported in
/// [`PageRows::released`] instead of being shown.
pub(crate) fn fetch_page(
    result: &QueryResult,
    source: &HistorySource,
    start: usize,
    len: usize,
    cancel: &CancelToken,
) -> Result<PageRows, QueryError> {
    let end = start.saturating_add(len).min(result.entries.len());
    let entries = result.entries.get(start..end).unwrap_or(&[]);
    let view = if entries.iter().any(|entry| entry.slot == IN_RAM) {
        Some(source.ram_view(cancel)?)
    } else {
        None
    };
    let mut events = Vec::with_capacity(entries.len());
    let mut stats = Vec::with_capacity(entries.len());
    let mut released = 0_u64;
    let mut range: Option<(u64, u64)> = None;
    for entry in entries {
        let event = if entry.slot == IN_RAM {
            view.as_ref()
                .and_then(|view| view.event_by_sequence(entry.seq))
        } else {
            result.spilled.get(entry.slot as usize)
        };
        let Some(event) = event else {
            released += 1;
            range = Some(range.map_or((entry.seq, entry.seq), |(low, high)| {
                (low.min(entry.seq), high.max(entry.seq))
            }));
            continue;
        };
        let aux = (entry.aux != NONE).then_some(entry.aux);
        events.push(*event);
        stats.push(match result.mode {
            TraceMode::Chronological => RowStat {
                first_sequence: entry.first,
                count: 1,
                cycle_ticks: None,
                delta_ns: aux,
            },
            TraceMode::Fixed => RowStat {
                first_sequence: entry.first,
                count: entry.count,
                cycle_ticks: aux,
                delta_ns: None,
            },
        });
    }
    Ok(PageRows {
        events: events.into(),
        stats: stats.into(),
        released,
        released_range: range,
    })
}

#[cfg(test)]
pub(crate) mod tests;
