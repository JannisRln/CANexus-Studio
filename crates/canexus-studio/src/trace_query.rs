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
    observer::Name,
    recording::reader::CancelToken,
    time::EventTimestamp,
    trace_query::{HistoryProbe, ProbeError, RetainedView},
    trace_spill::{SpillError, SpillGap, TraceSpill},
    SourceId,
};

use crate::{
    capture::StoppedHistory,
    dbc_library::DbcSlot,
    j1939_transport::TransferLog,
    trace_controls::{
        numeric_sort_key, Column, ModeControls, SortLevel, TraceFilters, MAX_SORT_COLUMNS,
    },
    trace_format::{TimeOrigins, ViewContext},
    trace_projection::{cycle_ms, delta_ns, MessageIdentity, TraceMode, TraceRow},
    trace_related::{Collector, Related},
    trace_signal_filter::undecodable_note,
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
/// Most Fixed message identities aggregated (each keeps its latest frame).
const MAX_IDENTITIES: usize = 65_536;
/// Most frames of a page and before it that are read to find the frame before
/// each row.
const MAX_LOOK_BACK: usize = 262_144;
/// Longest wait for the capture worker to hand over its retained batches.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Marks an entry whose event is still in RAM (fetched by sequence).
/// Tail scans without a RAM view before one is taken regardless.
const MAX_TAIL_ROUNDS: u32 = 2;
/// Unscanned sequences below which the RAM view is taken without a tail scan.
const SMALL_TAIL: u64 = 8192;

mod live;
pub(crate) use live::{run_append, AppendInput};

const IN_RAM: u32 = u32::MAX;
/// Marks an absent optional number inside an [`Entry`].
const NONE: u64 = u64::MAX;

/// What a query computes. Built from a view's controls.
pub(crate) struct QuerySpec {
    pub(crate) mode: TraceMode,
    pub(crate) filters: TraceFilters,
    pub(crate) sort: Column,
    pub(crate) descending: bool,
    /// Further sort columns, see [`ModeControls::then`].
    pub(crate) then: Vec<SortLevel>,
    /// Whether rows need the same-ID delta (Delta column visible or sorted).
    pub(crate) need_delta: bool,
    /// Whether chronological rows need the frame of the same message before
    /// them (Change column visible).
    pub(crate) need_previous: bool,
    /// Also list the frames that belong together with a match, see
    /// [`crate::trace_related`]. Chronological mode only.
    pub(crate) related: bool,
    /// Entry cap, `1..=`[`MAX_RESULTS_CEILING`].
    pub(crate) max_results: usize,
    /// When more rows match than fit, keep the newest (highest sequence)
    /// instead of the first in sort order. For a view that follows the live
    /// end in ascending sequence order.
    pub(crate) keep_last: bool,
    /// First sequence the view shows; earlier frames were cleared from it.
    pub(crate) first_visible: u64,
}

/// Where the history comes from.
#[derive(Clone)]
pub(crate) struct HistorySource {
    pub(crate) ram: RamSource,
    pub(crate) spill: Option<Arc<TraceSpill>>,
    /// Names of J1939 multi-frame messages in this history.
    pub(crate) transfers: TransferLog,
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
    pub(crate) fn ram_view(
        &self,
        cancel: &CancelToken,
    ) -> Result<RetainedView<CanFrame>, QueryError> {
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
                    ProbeError::Busy => QueryError::Source(
                        "Too many pending Trace history requests; search again.".to_owned(),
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
    /// No match of its own, listed with a related frame.
    accompanies: bool,
}

/// The finished, immutable index of one query.
pub(crate) struct QueryResult {
    pub(crate) mode: TraceMode,
    /// Pages get the frame before each row, see [`QuerySpec::need_previous`].
    need_previous: bool,
    /// Matches in sort order, at most the spec's cap.
    pub(crate) entries: Vec<Entry>,
    /// Frames that were only on disk at query time, referenced by `slot`.
    spilled: Vec<Observed<CanFrame>>,
    /// One actual predecessor per aggregated Fixed identity, keyed by its
    /// latest sequence; bounded by MAX_IDENTITIES, never the history length.
    fixed_previous: HashMap<u64, Observed<CanFrame>>,
    /// All rows that matched (more than `entries.len()` when truncated).
    pub(crate) total_matches: u64,
    /// Those of them that only belong together with a match.
    pub(crate) related: u64,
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
    /// Truncation kept the newest rows, not the first in sort order.
    pub(crate) kept_last: bool,
    /// Bytes held by the finished index and the copied disk rows.
    pub(crate) memory_bytes: usize,
    /// Estimated worst case of the scan's working set (candidates, copied
    /// disk rows, Fixed aggregates, delta map), sampled at its peaks.
    pub(crate) peak_bytes: usize,
    /// Bounded continuation state for an append-only live RAM query.
    live: Option<live::LiveState>,
    /// Number of new frames examined in an incremental update, if any.
    pub(crate) incremental_events: Option<usize>,
    /// An already materialised page belonging to this exact result.
    pub(crate) ready_page: Option<(usize, PageRows)>,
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
    /// Retained predecessor copied with this page, not another result's row.
    pub(crate) previous: Option<Observed<CanFrame>>,
    pub(crate) gap_since_previous: bool,
    /// Listed with a related frame, not for a match of its own.
    pub(crate) accompanies: bool,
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

/// Sort key of a candidate. One implementation is chosen per query, so a
/// numeric sort never pays for the 65-byte payload key.
trait SortKey<'a>: Copy + Ord {
    fn of(row: &TraceRow<'_>, spec: &QuerySpec, ctx: &ViewContext<'a>) -> Self;
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct NumKey(Option<u64>);

impl SortKey<'_> for NumKey {
    fn of(row: &TraceRow<'_>, spec: &QuerySpec, _: &ViewContext<'_>) -> Self {
        Self::in_column(spec.sort, spec.mode, row)
    }
}

impl NumKey {
    fn in_column(column: Column, mode: TraceMode, row: &TraceRow<'_>) -> Self {
        Self(match column {
            // Fixed rows by first appearance, as the page sort does.
            Column::Sequence if mode == TraceMode::Fixed => Some(row.first_sequence),
            column => numeric_sort_key(column, row),
        })
    }
}

/// Payload bytes ordered like slices (zero padded, then by length).
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct DataKey {
    bytes: [u8; 64],
    len: u8,
}

impl SortKey<'_> for DataKey {
    fn of(row: &TraceRow<'_>, _: &QuerySpec, _: &ViewContext<'_>) -> Self {
        Self::of_row(row)
    }
}

impl DataKey {
    fn of_row(row: &TraceRow<'_>) -> Self {
        let data = row.event.value.data();
        let mut bytes = [0_u8; 64];
        let len = data.len().min(64);
        bytes[..len].copy_from_slice(&data[..len]);
        Self {
            bytes,
            len: len as u8,
        }
    }
}

/// Frame name, borrowed from the slots and routes the query owns.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct NameKey<'a>(Option<Name<'a>>);

impl<'a> SortKey<'a> for NameKey<'a> {
    fn of(row: &TraceRow<'_>, _: &QuerySpec, ctx: &ViewContext<'a>) -> Self {
        Self(ctx.frame_name(row.event))
    }
}

/// Key of one of several sort columns.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum LevelKey<'a> {
    None,
    Num(NumKey),
    Name(NameKey<'a>),
    /// Kept beside the levels: at most one of them needs this large key.
    Data,
}

/// Keys of several sort columns (REQ-TRACE-007).
#[derive(Clone, Copy, Eq, PartialEq)]
struct MultiKey<'a> {
    levels: [LevelKey<'a>; MAX_SORT_COLUMNS],
    data: DataKey,
    /// Columns that sort against the direction of the first one, which the
    /// caller applies to the whole key.
    turned: [bool; MAX_SORT_COLUMNS],
}

impl<'a> MultiKey<'a> {
    fn new(
        row: &TraceRow<'_>,
        columns: impl Iterator<Item = SortLevel>,
        mode: TraceMode,
        ctx: &ViewContext<'a>,
    ) -> Self {
        let mut key = Self {
            levels: [LevelKey::None; MAX_SORT_COLUMNS],
            data: DataKey {
                bytes: [0; 64],
                len: 0,
            },
            turned: [false; MAX_SORT_COLUMNS],
        };
        let mut first = None;
        for (place, level) in columns.take(MAX_SORT_COLUMNS).enumerate() {
            key.turned[place] = level.descending != *first.get_or_insert(level.descending);
            key.levels[place] = match level.column {
                Column::Data => {
                    key.data = DataKey::of_row(row);
                    LevelKey::Data
                }
                Column::Name => LevelKey::Name(NameKey(ctx.frame_name(row.event))),
                column => LevelKey::Num(NumKey::in_column(column, mode, row)),
            };
        }
        key
    }
}

impl<'a> SortKey<'a> for MultiKey<'a> {
    fn of(row: &TraceRow<'_>, spec: &QuerySpec, ctx: &ViewContext<'a>) -> Self {
        let first = SortLevel {
            column: spec.sort,
            descending: spec.descending,
        };
        let columns = std::iter::once(first).chain(spec.then.iter().copied());
        Self::new(row, columns, spec.mode, ctx)
    }
}

impl Ord for MultiKey<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let levels = self.levels.iter().zip(&other.levels).zip(self.turned);
        let mut orders = levels.map(|((own, other_level), turned)| {
            let order = match (own, other_level) {
                (LevelKey::Data, LevelKey::Data) => self.data.cmp(&other.data),
                _ => own.cmp(other_level),
            };
            if turned {
                order.reverse()
            } else {
                order
            }
        });
        let decided = orders.find(|order| order.is_ne());
        decided.unwrap_or(std::cmp::Ordering::Equal)
    }
}

impl PartialOrd for MultiKey<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Sorts the rows of one page by several columns, like a query.
pub(crate) fn sort_page(
    rows: &mut [TraceRow<'_>],
    controls: &ModeControls,
    mode: TraceMode,
    ctx: &ViewContext<'_>,
) {
    rows.sort_by_cached_key(|row| {
        let key = MultiKey::new(row, controls.sort_columns(), mode, ctx);
        (key, row.first_sequence)
    });
    if controls.descending {
        rows.reverse();
    }
}

struct Cand<K> {
    key: K,
    entry: Entry,
}

#[derive(Clone)]
struct Agg {
    latest: Observed<CanFrame>,
    previous: Option<Observed<CanFrame>>,
    latest_before_failed_scan: bool,
    first_sequence: u64,
    count: u64,
    cycle_ticks: Option<u64>,
}

fn order<K: Ord>(a: &Cand<K>, b: &Cand<K>, reverse: bool) -> std::cmp::Ordering {
    let ordering = (&a.key, a.entry.first).cmp(&(&b.key, b.entry.first));
    if reverse {
        ordering.reverse()
    } else {
        ordering
    }
}

/// State of a scan that also lists frames that belong together with a match.
#[derive(Default)]
struct WholeMessages {
    /// The first pass, which only looks for messages with a match.
    collector: Option<Collector>,
    /// Their frames, in the second pass.
    related: Related,
    /// Rows listed without a match of their own.
    listed: u64,
    /// Undecodable signal values that a filter counted more than once.
    recounted: u64,
    /// Events the first pass read.
    first_pass: u64,
}

struct Scanner<'a, K> {
    spec: &'a QuerySpec,
    ctx: ViewContext<'a>,
    cancel: &'a CancelToken,
    progress: &'a Progress,
    /// Sequences below this are not in the RAM view (Fixed rows only).
    ram_oldest: u64,
    /// Events currently come from disk, so kept rows are copied.
    in_spill: bool,
    last_sequence: Option<u64>,
    cands: Vec<Cand<K>>,
    spilled: Vec<Observed<CanFrame>>,
    total: u64,
    whole: WholeMessages,
    scanned: u64,
    previous: HashMap<(SourceId, ChannelId, CanId), EventTimestamp>,
    delta_dropped: u64,
    aggregates: HashMap<MessageIdentity, Agg>,
    identities_dropped: u64,
    peak_bytes: usize,
}

impl<'a, K: SortKey<'a>> Scanner<'a, K> {
    fn working_bytes(&self) -> usize {
        self.whole.related.bytes()
            + self.cands.capacity() * size_of::<Cand<K>>()
            + self.spilled.capacity() * size_of::<Observed<CanFrame>>()
            + self.aggregates.capacity() * (size_of::<(MessageIdentity, Agg)>() + 8)
            + self.previous.capacity()
                * (size_of::<((SourceId, ChannelId, CanId), EventTimestamp)>() + 8)
    }

    fn note_peak(&mut self) {
        self.peak_bytes = self.peak_bytes.max(self.working_bytes());
    }

    /// Keeps the best `max_results` candidates (the newest ones when the
    /// view keeps the live end) and the spilled events they use.
    fn shrink(&mut self) {
        self.note_peak();
        let cap = self.spec.max_results;
        if self.cands.len() > cap {
            let reverse = self.spec.descending ^ self.spec.keep_last;
            self.cands
                .select_nth_unstable_by(cap - 1, |a, b| order(a, b, reverse));
            self.cands.truncate(cap);
        }
        if self.spilled.len() > self.cands.len() {
            let mut kept = Vec::with_capacity(self.cands.len());
            for cand in &mut self.cands {
                if cand.entry.slot != IN_RAM {
                    kept.push(self.spilled[cand.entry.slot as usize]);
                    cand.entry.slot = (kept.len() - 1) as u32;
                }
            }
            // The compacted copy coexists with the old vector until here.
            self.peak_bytes = self
                .peak_bytes
                .max(self.working_bytes() + kept.capacity() * size_of::<Observed<CanFrame>>());
            self.spilled = kept;
        }
    }

    fn offer(&mut self, row: &TraceRow<'_>, aux: u64, spilled: bool) {
        let event = row.event;
        let matched = || self.spec.filters.matches(row, &self.ctx);
        if let Some(collector) = &mut self.whole.collector {
            collector.note(event, matched);
            return;
        }
        let accompanies = !matched();
        if accompanies {
            if !self.whole.related.contains(event) {
                return;
            }
            let counted = self.spec.filters.signal_undecodable();
            let allowed = self.spec.filters.may_accompany(event, &self.ctx);
            self.whole.recounted += self.spec.filters.signal_undecodable() - counted;
            if !allowed {
                return;
            }
            self.whole.listed += 1;
        }
        self.total += 1;
        let slot = if spilled {
            self.spilled.push(*event);
            (self.spilled.len() - 1) as u32
        } else {
            IN_RAM
        };
        self.cands.push(Cand {
            key: K::of(row, self.spec, &self.ctx),
            entry: Entry {
                seq: event.id.sequence,
                first: row.first_sequence,
                count: row.count,
                aux,
                slot,
                accompanies,
            },
        });
        let cap = self.spec.max_results;
        if self.cands.len() > cap.saturating_add(cap / 2) {
            self.shrink();
        }
    }

    fn event(&mut self, event: &Observed<CanFrame>) -> Result<(), QueryError> {
        // Disk, the disk tail and RAM are disjoint; the guard keeps a race
        // between them from counting an event twice.
        if self
            .last_sequence
            .is_some_and(|last| event.id.sequence <= last)
        {
            return Ok(());
        }
        self.last_sequence = Some(event.id.sequence);
        self.scanned += 1;
        if self.scanned.is_multiple_of(CHECK_EVERY) {
            self.progress
                .done
                .store(self.whole.first_pass + self.scanned, Ordering::Relaxed);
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
                let spilled = self.in_spill;
                self.offer(&row, row.delta_ns.unwrap_or(NONE), spilled);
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
                agg.previous = (!agg.latest_before_failed_scan).then_some(agg.latest);
                agg.latest_before_failed_scan = false;
                agg.latest = *event;
                agg.count = agg.count.saturating_add(1);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                if identities >= self.spec.max_results.min(MAX_IDENTITIES) {
                    self.identities_dropped += 1;
                    return;
                }
                slot.insert(Agg {
                    latest: *event,
                    previous: None,
                    latest_before_failed_scan: false,
                    first_sequence: event.id.sequence,
                    count: 1,
                    cycle_ticks: None,
                });
            }
        }
    }

    /// Fixed rows exist only after every event was aggregated.
    fn offer_aggregates(&mut self) -> Result<HashMap<MessageIdentity, Agg>, QueryError> {
        self.note_peak();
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
                previous: agg.previous.as_ref(),
                gap_since_previous: false,
                accompanies: false,
            };
            let spilled = agg.latest.id.sequence < self.ram_oldest;
            self.offer(&row, agg.cycle_ticks.unwrap_or(NONE), spilled);
        }
        // The caller either drops the map or keeps it as bounded live state.
        Ok(aggregates)
    }

    /// Streams `first..=last` of the disk history through the scanner.
    fn scan_spill(
        &mut self,
        spill: &TraceSpill,
        first: u64,
        last: u64,
        gaps: &mut Vec<SpillGap>,
        notes: &mut Vec<String>,
    ) -> Result<bool, QueryError> {
        let cancel = self.cancel;
        let mut failure = None;
        let result = spill.scan(first, last, Some(cancel), |event| {
            match self.event(&event) {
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
            Ok(found) => gaps.extend(found),
            Err(SpillError::Cancelled) => return Err(QueryError::Cancelled),
            Err(error) => {
                // A failed range has no trustworthy positional evidence.
                // Discard predecessor pairs accumulated so far and prevent
                // the next observation of an identity crossing this boundary.
                for aggregate in self.aggregates.values_mut() {
                    aggregate.previous = None;
                    aggregate.latest_before_failed_scan = true;
                }
                notes.push(format!(
                    "Disk history could not be searched ({error:?}); only RAM is included."
                ));
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Phases a test observer can pause at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum QueryPhase {
    /// The first disk scan is done; the RAM view is requested next.
    BeforeRamView,
}

/// Everything one query run needs, owned so it can move to a worker thread.
pub(crate) struct QueryRequest {
    pub(crate) spec: QuerySpec,
    pub(crate) origins: TimeOrigins,
    pub(crate) dbc: Vec<DbcSlot>,
    pub(crate) source: HistorySource,
    pub(crate) cancel: CancelToken,
    pub(crate) progress: Arc<Progress>,
    /// Called at each [`QueryPhase`]; tests use it to hold a query still.
    pub(crate) observer: Option<Arc<dyn Fn(QueryPhase) + Send + Sync>>,
}

/// Runs a query to completion or cancellation.
pub(crate) fn run(request: QueryRequest) -> Result<QueryResult, QueryError> {
    match request.spec.sort {
        _ if !request.spec.then.is_empty() => scan::<MultiKey<'_>>(&request),
        Column::Data => scan::<DataKey>(&request),
        Column::Name => scan::<NameKey<'_>>(&request),
        _ => scan::<NumKey>(&request),
    }
}

fn scan<'a, K: SortKey<'a>>(request: &'a QueryRequest) -> Result<QueryResult, QueryError> {
    let QueryRequest {
        spec,
        origins,
        dbc,
        source,
        cancel,
        progress,
        ..
    } = request;
    let ctx = ViewContext {
        origins: Some(origins),
        dbc,
        xcp: &spec.filters.xcp,
        observers: &spec.filters.observers,
        transfers: Some(&source.transfers),
        latest: spec.mode == TraceMode::Fixed,
        ..ViewContext::default()
    };
    // `keep_last` selects the highest sequences, which only equals "newest"
    // for an ascending Sequence sort in Chronological mode.
    debug_assert!(
        !spec.keep_last
            || (spec.mode == TraceMode::Chronological
                && spec.sort == Column::Sequence
                && !spec.descending),
        "keep_last needs an ascending Sequence sort in Chronological mode"
    );
    let mut scanner = Scanner::<K> {
        spec,
        ctx,
        cancel,
        progress,
        ram_oldest: u64::MAX,
        in_spill: true,
        // Frames cleared from the view count as already seen.
        last_sequence: spec.first_visible.checked_sub(1),
        cands: Vec::new(),
        spilled: Vec::new(),
        total: 0,
        whole: WholeMessages::default(),
        scanned: 0,
        previous: HashMap::new(),
        delta_dropped: 0,
        aggregates: HashMap::new(),
        identities_dropped: 0,
        peak_bytes: 0,
    };
    if spec.related && spec.mode == TraceMode::Chronological {
        let collector = Collector::new(&source.transfers, &spec.filters.xcp);
        // Without a message of several frames there is nothing to add.
        if !collector.is_empty() {
            scanner.whole.collector = Some(collector);
            read_history(&mut scanner, request)?;
            if let Some(collector) = scanner.whole.collector.take() {
                scanner.whole.related = collector.finish();
            }
            scanner.whole.recounted = spec.filters.signal_undecodable();
            scanner.whole.first_pass = std::mem::take(&mut scanner.scanned);
            scanner.last_sequence = spec.first_visible.checked_sub(1);
            scanner.previous.clear();
            scanner.delta_dropped = 0;
            scanner.ram_oldest = u64::MAX;
            scanner.in_spill = true;
        }
    }
    let read = read_history(&mut scanner, request)?;
    finish_scan(
        scanner,
        read,
        source.spill.is_none() && matches!(source.ram, RamSource::Live(_)),
    )
}

/// What one pass over the history found besides the events.
struct HistoryRead {
    oldest_sequence: Option<u64>,
    newest_sequence: Option<u64>,
    gaps: Vec<SpillGap>,
    notes: Vec<String>,
}

/// Feeds the whole visible history to `scanner` once, in ascending order.
fn read_history<'a, K: SortKey<'a>>(
    scanner: &mut Scanner<'a, K>,
    request: &QueryRequest,
) -> Result<HistoryRead, QueryError> {
    let QueryRequest {
        spec,
        source,
        cancel,
        progress,
        observer,
        ..
    } = request;
    let before = scanner.whole.first_pass;
    let passes = 1 + u64::from(scanner.whole.collector.is_some());
    let mut gaps = Vec::new();
    let mut notes = Vec::new();
    let mut spill_events = 0;
    // Disk first and RAM last: the RAM view pins every batch it holds, and a
    // batch evicted while it is pinned stays charged to the capture budget.
    // The long disk scan therefore runs with no view held. Batches evicted
    // meanwhile are read by short tail scans, again without a view; a view is
    // kept only once the unscanned tail is small (or after MAX_TAIL_ROUNDS),
    // which narrows the pinned window to that tail plus the RAM scan itself.
    let mut spill_ok = true;
    if let Some(spill) = &source.spill {
        spill_events = spill.stats().written_events;
        progress
            .total
            .store(before + passes * spill_events, Ordering::Relaxed);
        spill_ok =
            scanner.scan_spill(spill, spec.first_visible, u64::MAX, &mut gaps, &mut notes)?;
    }
    if let Some(observer) = observer {
        observer(QueryPhase::BeforeRamView);
    }
    let mut round = 0;
    let view = loop {
        let view = source.ram_view(cancel)?;
        let (Some(spill), Some(oldest), true) = (&source.spill, view.oldest_sequence(), spill_ok)
        else {
            break view;
        };
        let from = scanner
            .last_sequence
            .map_or(0, |seen| seen.saturating_add(1));
        if round >= MAX_TAIL_ROUNDS || oldest.saturating_sub(from) <= SMALL_TAIL {
            break view;
        }
        drop(view);
        round += 1;
        spill_ok = scanner.scan_spill(spill, from, oldest - 1, &mut gaps, &mut notes)?;
    };
    let oldest_sequence = view.oldest_sequence();
    scanner.ram_oldest = oldest_sequence.unwrap_or(u64::MAX);
    let newest_sequence = view.newest_sequence();
    progress.total.store(
        before + passes * (spill_events + view.len() as u64),
        Ordering::Relaxed,
    );
    // Batches evicted (and written) while the last scan ran sit between its
    // end and the RAM view; read them so the two parts join without a gap.
    // A failed disk scan already reported itself; do not repeat it.
    if let (true, Some(spill), Some(last)) =
        (spill_ok, &source.spill, scanner.ram_oldest.checked_sub(1))
    {
        let from = scanner
            .last_sequence
            .map_or(0, |seen| seen.saturating_add(1));
        if from <= last {
            scanner.scan_spill(spill, from, last, &mut gaps, &mut notes)?;
        }
    }
    gaps.sort_by_key(|gap| (gap.first_sequence, gap.last_sequence));
    gaps.dedup();
    scanner.in_spill = false;
    // Release each batch as soon as it is scanned: evicted data must not stay
    // pinned (and charged to the capture budget) for the rest of the scan.
    for batch in view.into_batches() {
        for event in batch.events() {
            scanner.event(event)?;
        }
    }
    Ok(HistoryRead {
        oldest_sequence: oldest_sequence.map(|oldest| oldest.max(spec.first_visible)),
        newest_sequence,
        gaps,
        notes,
    })
}

fn finish_scan<'a, K: SortKey<'a>>(
    mut scanner: Scanner<'a, K>,
    read: HistoryRead,
    allow_live: bool,
) -> Result<QueryResult, QueryError> {
    let HistoryRead {
        oldest_sequence,
        newest_sequence,
        gaps,
        mut notes,
    } = read;
    let spec = scanner.spec;
    let aggregates = if spec.mode == TraceMode::Fixed {
        Some(scanner.offer_aggregates()?)
    } else {
        None
    };
    scanner.shrink();
    scanner
        .cands
        .sort_unstable_by(|a, b| order(a, b, spec.descending));
    if scanner.identities_dropped > 0 {
        notes.push(format!(
            "More than {} message identities: {} frames of further identities are not aggregated.",
            spec.max_results.min(MAX_IDENTITIES),
            scanner.identities_dropped
        ));
    }
    if scanner.delta_dropped > 0 {
        notes.push(format!(
            "Delta is unknown for {} frames of IDs beyond the first {MAX_DELTA_KEYS}.",
            scanner.delta_dropped
        ));
    }
    let undecodable = spec.filters.signal_undecodable();
    notes.extend(undecodable_note(
        undecodable.saturating_sub(scanner.whole.recounted),
    ));
    if let Some(error) = spec.filters.group_error() {
        notes.push(format!("Pass/Stop filter unresolved: {error}"));
    }
    scanner.progress.done.store(
        scanner.whole.first_pass + scanner.scanned,
        Ordering::Relaxed,
    );
    let entries: Vec<Entry> = scanner.cands.iter().map(|cand| cand.entry).collect();
    let fixed_previous: HashMap<_, _> = aggregates
        .iter()
        .flat_map(|aggregates| aggregates.values())
        .filter_map(|aggregate| {
            aggregate
                .previous
                .map(|previous| (aggregate.latest.id.sequence, previous))
        })
        .collect();
    let previous_bytes = fixed_previous.capacity() * (size_of::<(u64, Observed<CanFrame>)>() + 8);
    let live = if allow_live {
        live::LiveState::from_scan(
            spec,
            oldest_sequence,
            aggregates,
            scanner.identities_dropped,
            entries.len(),
        )
    } else {
        None
    };
    let live_bytes = live.as_ref().map_or(0, live::LiveState::bytes);
    let memory_bytes = entries.capacity() * size_of::<Entry>()
        + scanner.spilled.capacity() * size_of::<Observed<CanFrame>>()
        + live_bytes
        + previous_bytes;
    Ok(QueryResult {
        mode: spec.mode,
        need_previous: spec.need_previous,
        entries,
        spilled: scanner.spilled,
        fixed_previous,
        total_matches: scanner.total,
        related: scanner.whole.listed,
        scanned_events: scanner.scanned,
        newest_sequence,
        gaps,
        notes,
        max_results: spec.max_results,
        kept_last: spec.keep_last,
        memory_bytes,
        peak_bytes: scanner
            .peak_bytes
            .saturating_add(live_bytes)
            .saturating_add(previous_bytes)
            .max(memory_bytes),
        live,
        incremental_events: None,
        ready_page: None,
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
        events.push(*event);
        stats.push(row_stat(result, entry));
    }
    if let Some(view) = view.as_ref().filter(|_| result.need_previous) {
        find_previous(view, &events, &mut stats, cancel)?;
    }
    Ok(PageRows {
        events: events.into(),
        stats: stats.into(),
        released,
        released_range: range,
    })
}

/// Finds the frame of the same message before each row, whatever the filter
/// left out. Reads the RAM history backwards from the newest row; rows whose
/// predecessor is older than that or only on disk get none.
fn find_previous(
    view: &RetainedView<CanFrame>,
    rows: &[Observed<CanFrame>],
    stats: &mut [RowStat],
    cancel: &CancelToken,
) -> Result<(), QueryError> {
    let mut newest_first: Vec<_> = (0..rows.len()).collect();
    newest_first.sort_unstable_by_key(|&row| std::cmp::Reverse(rows[row].id.sequence));
    let Some(newest) = newest_first.first().map(|&row| rows[row].id.sequence) else {
        return Ok(());
    };
    let mut open = newest_first.into_iter().peekable();
    let mut waiting: HashMap<MessageIdentity, usize> = HashMap::new();
    let batches = view.batches().iter().rev();
    let frames = batches
        .flat_map(|batch| batch.events().iter().rev())
        .skip_while(|frame| frame.id.sequence > newest);
    for (read, frame) in frames.take(MAX_LOOK_BACK).enumerate() {
        if (read as u64).is_multiple_of(CHECK_EVERY) && cancel.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        let identity = MessageIdentity::from(frame);
        if let Some(row) = waiting.remove(&identity) {
            stats[row].previous = Some(*frame);
        }
        // Rows from disk are not part of this view.
        while open
            .peek()
            .is_some_and(|&row| rows[row].id.sequence > frame.id.sequence)
        {
            open.next();
        }
        if let Some(row) = open.next_if(|&row| rows[row].id.sequence == frame.id.sequence) {
            waiting.insert(identity, row);
        }
        if waiting.is_empty() && open.peek().is_none() {
            break;
        }
    }
    Ok(())
}

fn row_stat(result: &QueryResult, entry: &Entry) -> RowStat {
    let aux = (entry.aux != NONE).then_some(entry.aux);
    match result.mode {
        TraceMode::Chronological => RowStat {
            first_sequence: entry.first,
            count: 1,
            cycle_ticks: None,
            delta_ns: aux,
            previous: None,
            gap_since_previous: false,
            accompanies: entry.accompanies,
        },
        TraceMode::Fixed => {
            let previous = result.fixed_previous.get(&entry.seq).copied();
            let gap_since_previous = previous.as_ref().is_some_and(|previous| {
                result.gaps.iter().any(|gap| {
                    gap.first_sequence < entry.seq && gap.last_sequence > previous.id.sequence
                })
            });
            RowStat {
                first_sequence: entry.first,
                count: entry.count,
                cycle_ticks: aux,
                delta_ns: None,
                previous,
                gap_since_previous,
                accompanies: false,
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
