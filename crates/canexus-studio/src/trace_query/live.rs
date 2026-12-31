//! Incremental live queries over the already published, bounded RAM tail.
//!
//! The continuation is valid only when the retention start is unchanged and
//! the published tail accounts for every newly retained event. Eviction,
//! spill, an unavailable suffix or a changed query specification falls back
//! to the normal snapshot query. No batch leases or full history probes are
//! acquired by the append worker.

use super::*;
use crate::capture::{Snapshot, ROW_LIMIT};
use canexus_core::trace_history::SequenceAnchor;

/// Limit the per-refresh aggregate copy independently of the history size.
const MAX_LIVE_IDENTITIES: usize = 4096;
/// Limit the index copy of a following chronological view.
const MAX_LIVE_ENTRIES: usize = DEFAULT_MAX_RESULTS;

pub(super) struct LiveState {
    oldest: Option<u64>,
    mode: LiveMode,
}

enum LiveMode {
    Fixed {
        aggregates: HashMap<MessageIdentity, Agg>,
        identities_dropped: u64,
    },
    Chronological {
        signal_undecodable: u64,
    },
}

impl LiveState {
    pub(super) fn from_scan(
        spec: &QuerySpec,
        oldest: Option<u64>,
        aggregates: Option<HashMap<MessageIdentity, Agg>>,
        identities_dropped: u64,
        entries: usize,
    ) -> Option<Self> {
        if spec.related {
            // A new frame can bring older ones into the result.
            return None;
        }
        let mode = match spec.mode {
            TraceMode::Fixed => {
                let aggregates = aggregates?;
                if aggregates.len() > MAX_LIVE_IDENTITIES {
                    return None;
                }
                LiveMode::Fixed {
                    aggregates,
                    identities_dropped,
                }
            }
            TraceMode::Chronological
                if spec.keep_last && !spec.need_delta && entries <= MAX_LIVE_ENTRIES =>
            {
                LiveMode::Chronological {
                    signal_undecodable: spec.filters.signal_undecodable(),
                }
            }
            TraceMode::Chronological => return None,
        };
        Some(Self { oldest, mode })
    }

    pub(super) fn bytes(&self) -> usize {
        match &self.mode {
            LiveMode::Fixed { aggregates, .. } => {
                aggregates.capacity() * (size_of::<(MessageIdentity, Agg)>() + 8)
            }
            LiveMode::Chronological { .. } => 0,
        }
    }
}

/// Immutable inputs for one continuation worker. Only bounded published
/// frames and the previous result are shared with it.
pub(crate) struct AppendInput {
    previous: Arc<QueryResult>,
    rows: Arc<[Observed<CanFrame>]>,
    start: usize,
    page: usize,
    previous_page: Arc<[Observed<CanFrame>]>,
}

impl QueryResult {
    /// Finds a raw published tail that covers the entire retained suffix.
    /// The caller has already checked session and query-spec identity.
    pub(crate) fn append_input(
        self: &Arc<Self>,
        snapshot: &Snapshot,
        page: usize,
        previous_page: Arc<[Observed<CanFrame>]>,
    ) -> Option<AppendInput> {
        let state = self.live.as_ref()?;
        let newest = self.newest_sequence?;
        if snapshot.spill.is_some()
            || snapshot.archive.is_some()
            || snapshot.probe.is_none()
            || snapshot.oldest != state.oldest
            || snapshot.newest.is_none_or(|seq| seq <= newest)
        {
            return None;
        }
        let candidates = [&snapshot.rows, &snapshot.comparison_rows];
        for (index, rows) in candidates.into_iter().enumerate() {
            if snapshot.query[index].is_some()
                || snapshot.anchors[index] != SequenceAnchor::Latest
                || rows.last().map(|event| event.id.sequence) != snapshot.newest
            {
                continue;
            }
            let start = rows.partition_point(|event| event.id.sequence <= newest);
            let added = rows.len() - start;
            if added == 0
                || self.scanned_events.checked_add(added as u64) != Some(snapshot.retained as u64)
            {
                continue;
            }
            return Some(AppendInput {
                previous: Arc::clone(self),
                rows: Arc::clone(rows),
                start,
                page,
                previous_page,
            });
        }
        None
    }
}

/// Extends an existing query without reading historical batches again.
pub(crate) fn run_append(
    request: QueryRequest,
    input: AppendInput,
) -> Result<QueryResult, QueryError> {
    if request.cancel.is_cancelled() {
        return Err(QueryError::Cancelled);
    }
    match request.spec.mode {
        TraceMode::Chronological => append_chronological(&request, &input),
        TraceMode::Fixed => match request.spec.sort {
            _ if !request.spec.then.is_empty() => append_fixed::<MultiKey<'_>>(&request, &input),
            Column::Data => append_fixed::<DataKey>(&request, &input),
            Column::Name => append_fixed::<NameKey<'_>>(&request, &input),
            _ => append_fixed::<NumKey>(&request, &input),
        },
    }
}

fn append_fixed<'a, K: SortKey<'a>>(
    request: &'a QueryRequest,
    input: &AppendInput,
) -> Result<QueryResult, QueryError> {
    let previous = &input.previous;
    let live = previous.live.as_ref().expect("validated continuation");
    let LiveMode::Fixed {
        aggregates,
        identities_dropped,
    } = &live.mode
    else {
        unreachable!("fixed continuation requires fixed state");
    };
    let added = &input.rows[input.start..];
    request.progress.total.store(
        previous.scanned_events + added.len() as u64,
        Ordering::Relaxed,
    );
    let mut scanner = Scanner::<K> {
        spec: &request.spec,
        ctx: ViewContext {
            origins: Some(&request.origins),
            dbc: &request.dbc,
            xcp: &request.spec.filters.xcp,
            observers: &request.spec.filters.observers,
            transfers: Some(&request.source.transfers),
            latest: true,
            ..ViewContext::default()
        },
        cancel: &request.cancel,
        progress: &request.progress,
        ram_oldest: live.oldest.unwrap_or(u64::MAX),
        in_spill: false,
        last_sequence: previous.newest_sequence,
        cands: Vec::new(),
        spilled: Vec::new(),
        total: 0,
        whole: WholeMessages::default(),
        scanned: previous.scanned_events,
        previous: HashMap::new(),
        delta_dropped: 0,
        aggregates: aggregates.clone(),
        identities_dropped: *identities_dropped,
        peak_bytes: 0,
    };
    for event in added {
        scanner.event(event)?;
    }
    let mut result = finish_scan(
        scanner,
        HistoryRead {
            oldest_sequence: live.oldest,
            newest_sequence: added.last().map(|event| event.id.sequence),
            gaps: Vec::new(),
            notes: Vec::new(),
        },
        true,
    )?;
    result.incremental_events = Some(added.len());
    result.peak_bytes = result.peak_bytes.saturating_add(previous.memory_bytes);
    if let Some(LiveState {
        mode: LiveMode::Fixed { aggregates, .. },
        ..
    }) = &result.live
    {
        let by_sequence: HashMap<_, _> = aggregates
            .values()
            .map(|aggregate| (aggregate.latest.id.sequence, &aggregate.latest))
            .collect();
        let page = input.page.min(page_count(&result) - 1);
        result.ready_page = materialise(&result, page, |seq| by_sequence.get(&seq).copied());
    }
    if request.cancel.is_cancelled() {
        return Err(QueryError::Cancelled);
    }
    Ok(result)
}

fn append_chronological(
    request: &QueryRequest,
    input: &AppendInput,
) -> Result<QueryResult, QueryError> {
    let previous = &input.previous;
    let live = previous.live.as_ref().expect("validated continuation");
    let LiveMode::Chronological { signal_undecodable } = &live.mode else {
        unreachable!("chronological continuation requires chronological state");
    };
    let spec = &request.spec;
    debug_assert!(spec.keep_last && !spec.need_delta && spec.sort == Column::Sequence);
    let ctx = ViewContext {
        origins: Some(&request.origins),
        dbc: &request.dbc,
        xcp: &spec.filters.xcp,
        observers: &spec.filters.observers,
        transfers: Some(&request.source.transfers),
        ..ViewContext::default()
    };
    let added = &input.rows[input.start..];
    request
        .progress
        .total
        .store(added.len() as u64, Ordering::Relaxed);
    let mut matches = Vec::new();
    for event in added {
        if spec.filters.matches(&TraceRow::new(event), &ctx) {
            matches.push(Entry {
                seq: event.id.sequence,
                first: event.id.sequence,
                count: 1,
                aux: NONE,
                slot: IN_RAM,
                accompanies: false,
            });
        }
    }
    let total_matches = previous.total_matches.saturating_add(matches.len() as u64);
    let combined = previous.entries.len() + matches.len();
    let skip = combined.saturating_sub(spec.max_results);
    let old_skip = skip.min(previous.entries.len());
    let new_skip = skip - old_skip;
    let mut entries = Vec::with_capacity(combined - skip);
    entries.extend_from_slice(&previous.entries[old_skip..]);
    entries.extend_from_slice(&matches[new_skip..]);
    let memory_bytes = entries.capacity() * size_of::<Entry>();
    let undecodable = signal_undecodable.saturating_add(spec.filters.signal_undecodable());
    let mut notes: Vec<_> = undecodable_note(undecodable).into_iter().collect();
    if let Some(error) = spec.filters.group_error() {
        notes.push(format!("Pass/Stop filter unresolved: {error}"));
    }
    let mut result = QueryResult {
        mode: TraceMode::Chronological,
        need_previous: spec.need_previous,
        live: (entries.len() <= MAX_LIVE_ENTRIES).then_some(LiveState {
            oldest: live.oldest,
            mode: LiveMode::Chronological {
                signal_undecodable: undecodable,
            },
        }),
        entries,
        spilled: Vec::new(),
        fixed_previous: HashMap::new(),
        total_matches,
        related: 0,
        scanned_events: previous.scanned_events + added.len() as u64,
        newest_sequence: added.last().map(|event| event.id.sequence),
        gaps: Vec::new(),
        notes,
        max_results: spec.max_results,
        kept_last: true,
        memory_bytes,
        peak_bytes: previous.memory_bytes + memory_bytes + matches.capacity() * size_of::<Entry>(),
        incremental_events: Some(added.len()),
        ready_page: None,
    };
    // The frame before a row may be older than these rows.
    if !result.need_previous {
        result.ready_page = materialise(&result, page_count(&result) - 1, |seq| {
            find_event(&input.rows, seq).or_else(|| find_event(&input.previous_page, seq))
        });
    }
    request
        .progress
        .done
        .store(added.len() as u64, Ordering::Relaxed);
    if request.cancel.is_cancelled() {
        return Err(QueryError::Cancelled);
    }
    Ok(result)
}

fn page_count(result: &QueryResult) -> usize {
    result.entries.len().div_ceil(ROW_LIMIT).max(1)
}

fn find_event(rows: &[Observed<CanFrame>], seq: u64) -> Option<&Observed<CanFrame>> {
    rows.binary_search_by_key(&seq, |event| event.id.sequence)
        .ok()
        .and_then(|index| rows.get(index))
}

/// Materialises only the requested page. If a necessary frame is not in the
/// bounded snapshots, the caller uses the existing asynchronous indexed fetch.
fn materialise<'a>(
    result: &QueryResult,
    page: usize,
    mut event: impl FnMut(u64) -> Option<&'a Observed<CanFrame>>,
) -> Option<(usize, PageRows)> {
    let from = (page * ROW_LIMIT).min(result.entries.len());
    let to = ((page + 1) * ROW_LIMIT).min(result.entries.len());
    let mut events = Vec::with_capacity(to - from);
    let mut stats = Vec::with_capacity(to - from);
    for entry in &result.entries[from..to] {
        events.push(*event(entry.seq)?);
        stats.push(row_stat(result, entry));
    }
    Some((
        page,
        PageRows {
            events: events.into(),
            stats: stats.into(),
            released: 0,
            released_range: None,
        },
    ))
}
