//! Per-view state of the whole-history Trace query (DEV-008, REQ-TRACE-048/051).
//!
//! Each Trace view owns one [`ViewQuery`]. Every frame [`ViewQuery::sync`]
//! compares the view's controls with the last query, starts a background
//! query when they changed (cancelling the running one), adopts a finished
//! result only if it belongs to the newest generation, loads the visible
//! page of the result on a short worker, and finally replaces the view's rows
//! in the frame's [`Snapshot`] with that page. Nothing here blocks the UI
//! thread or the capture worker.
//!
//! Live semantics: a result is a snapshot as of query start. Events captured
//! later are counted ("N newer events not included"); the view refreshes on
//! request, and automatically while it shows the live end (Follow) or a
//! Fixed table. Exact append-only RAM continuations target 30 Hz; full scans
//! retain their slower, measured backoff.

use std::{
    sync::{mpsc, Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFrame, event::Observed, recording::reader::CancelToken, trace_spill::SpillGap,
};
use eframe::egui;

use crate::{
    capture::{Snapshot, ROW_LIMIT},
    dbc_library::DbcSlot,
    trace_controls::{Column, ModeControls, ModePreferences},
    trace_projection::TraceMode,
    trace_query::{
        self, AppendInput, HistorySource, PageRows, Progress, QueryError, QueryRequest,
        QueryResult, QuerySpec, RamSource, RowStat,
    },
};

/// Shortest pause between full-history automatic scans.
pub(crate) const AUTO_REFRESH: Duration = Duration::from_secs(1);
/// Target cadence for bounded incremental RAM updates.
const LIVE_REFRESH: Duration = Duration::from_millis(33);
/// Environment variable overriding the result cap of every view.
pub(crate) const MAX_RESULTS_ENV: &str = "CANEXUS_TRACE_QUERY_RESULTS";

/// The configured result cap: the environment value when valid, else the default.
pub(crate) fn configured_max_results() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var(MAX_RESULTS_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|cap| (1..=trace_query::MAX_RESULTS_CEILING).contains(cap))
            .unwrap_or(trace_query::DEFAULT_MAX_RESULTS)
    })
}

/// Whether a view's controls need the whole history: Fixed aggregation, any
/// filter, or an order other than ascending capture sequence. Plain
/// chronological viewing keeps the indexed page path.
pub(crate) fn needs_query(controls: &ModeControls, mode: TraceMode) -> bool {
    mode == TraceMode::Fixed
        || controls.any_filter_active()
        || controls.sort != Column::Sequence
        || controls.descending
}

/// What the view shows about its query, readable from the frame's snapshot.
pub(crate) struct QueryView {
    /// Numbers of the page rows now placed in the snapshot.
    pub(crate) stats: Arc<[RowStat]>,
    pub(crate) state: QueryState,
}

/// Display state of one view's query.
#[derive(Clone, Default)]
pub(crate) struct QueryState {
    /// Progress while a query runs for the view's current controls.
    pub(crate) searching: Option<f32>,
    /// A newer result is being computed while the previous one stays shown.
    pub(crate) refreshing: bool,
    pub(crate) total_matches: u64,
    /// Those of them that only belong together with a match.
    pub(crate) related: u64,
    /// Result rows `from..to` are on screen.
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) page: usize,
    pub(crate) pages: usize,
    pub(crate) loading_page: bool,
    /// The result cap, when matches beyond it were not kept.
    pub(crate) truncated_at: Option<usize>,
    /// Events captured after the result was computed.
    pub(crate) newer_events: u64,
    /// Entries of the page whose RAM event was released since the query.
    pub(crate) released: u64,
    /// Sequence range of those entries.
    pub(crate) released_range: Option<(u64, u64)>,
    pub(crate) notes: Arc<[String]>,
    pub(crate) error: Option<String>,
    /// Bytes held by the finished index.
    pub(crate) memory_bytes: usize,
    /// Estimated worst case of the scan's working set.
    pub(crate) peak_bytes: usize,
    pub(crate) scanned: u64,
    /// New frames examined by the last incremental update.
    pub(crate) incremental_events: Option<usize>,
    /// Whether the view refreshes by itself.
    pub(crate) auto_refresh: bool,
    /// The truncation kept the newest matches.
    pub(crate) kept_last: bool,
    /// The view was frozen while a search was running; this is the last
    /// completed result.
    pub(crate) frozen_mid_search: bool,
}

impl QueryState {
    /// Progress line, or the match range of the finished result.
    pub(crate) fn headline(&self) -> String {
        if let Some(fraction) = self.searching {
            let percent = (fraction * 100.0).floor() as u32;
            let verb = if self.refreshing {
                "Updating"
            } else {
                "Searching history"
            };
            return format!("{verb}… {percent}%");
        }
        if let Some(error) = &self.error {
            return error.clone();
        }
        if self.loading_page {
            return "Loading Trace page".to_owned();
        }
        if self.total_matches == 0 {
            return "No matches in the retained history".to_owned();
        }
        let hint = if self.auto_refresh {
            if self.incremental_events.is_some() {
                " · live incremental"
            } else {
                " · auto-refreshes every ~1 s"
            }
        } else {
            ""
        };
        let related = if self.related > 0 {
            format!(" · {} of them related", self.related)
        } else {
            String::new()
        };
        format!(
            "Matches {}–{} of {}{related}{hint}",
            self.from + 1,
            self.to,
            self.total_matches
        )
    }

    /// Explicit limits and staleness of the result for the refresh tooltip.
    pub(crate) fn warnings(&self) -> Vec<String> {
        self.warnings_impl(true)
    }

    /// Keep actionable query problems visible without constantly displaying
    /// the routine difference between the query snapshot and live capture.
    pub(crate) fn header_warnings(&self) -> Vec<String> {
        self.warnings_impl(false)
    }

    fn warnings_impl(&self, include_newer: bool) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(cap) = self.truncated_at {
            let which = if self.kept_last { "Last" } else { "First" };
            warnings.push(format!(
                "{which} {cap} of {} matches kept (result limit); narrow the filters to see the rest.",
                self.total_matches
            ));
        }
        if include_newer && self.newer_events > 0 {
            warnings.push(format!("{} newer events not included", self.newer_events));
        }
        if self.released > 0 {
            let range = self
                .released_range
                .map_or_else(String::new, |(a, b)| format!(" (sequence {a}–{b})"));
            warnings.push(format!(
                "Gap: {} matched events{range} were released from RAM since the search; refresh.",
                self.released
            ));
        }
        if self.frozen_mid_search {
            warnings.push(
                "Frozen while the search was running; showing the last completed result."
                    .to_owned(),
            );
        }
        warnings.extend(self.notes.iter().cloned());
        warnings
    }
}

/// Inputs of [`ViewQuery::sync`] taken from the view.
pub(crate) struct SyncInput<'a> {
    pub(crate) controls: &'a ModeControls,
    pub(crate) mode: TraceMode,
    /// The Delta column is visible.
    pub(crate) delta_visible: bool,
    /// The Change column is visible.
    pub(crate) change_visible: bool,
    pub(crate) dbc: &'a [DbcSlot],
    /// The view follows the live end in ascending sequence order.
    pub(crate) follow_tail: bool,
    /// A frozen view never refreshes by itself.
    pub(crate) frozen: bool,
    /// First sequence the view shows, see [`crate::trace_clear`].
    pub(crate) first_visible: u64,
}

/// What a result was computed for; any difference starts a new query.
#[derive(Clone, PartialEq)]
struct SpecKey {
    mode: TraceMode,
    controls: ModePreferences,
    groups: crate::trace_filter_groups::QueryKey,
    need_delta: bool,
    need_previous: bool,
    /// Messages of several frames decide on the result.
    related: bool,
    /// Names decide on the result.
    names: bool,
    /// The view follows the live end, so truncation keeps the newest rows.
    keep_last: bool,
    /// DBC identity, only while a Name or signal filter or a Name sort depends on it.
    dbc: Vec<(u64, bool, crate::dbc_library::ChannelScope)>,
    /// XCP routes, under the same condition or while their frames are hidden.
    xcp: crate::xcp_names::XcpNames,
    hide_xcp: bool,
    /// Observers, while a Name filter or sort depends on them.
    observers: crate::trace_observers::Settings,
    max_results: usize,
    first_visible: u64,
}

struct Running {
    generation: u64,
    key: SpecKey,
    /// Revision of the names that observers find later, at the start.
    names: u64,
    cancel: CancelToken,
    progress: Arc<Progress>,
    receiver: mpsc::Receiver<(u64, Result<QueryResult, QueryError>)>,
    refresh: bool,
    started: Instant,
}

struct Shown {
    generation: u64,
    key: SpecKey,
    names: u64,
    result: Arc<QueryResult>,
    gaps: Arc<[SpillGap]>,
    finished: Instant,
    /// Most recent full scan time; full refreshes wait twice that.
    scan_time: Duration,
    /// Most recent append time; incremental updates have their own backoff.
    append_time: Duration,
}

struct PageJob {
    generation: u64,
    page: usize,
    cancel: CancelToken,
    receiver: mpsc::Receiver<Result<PageRows, QueryError>>,
}

struct Cached {
    key: SpecKey,
    generation: u64,
    page: usize,
    rows: Arc<PageRows>,
    summary: QueryState,
    gaps: Arc<[SpillGap]>,
    newest_sequence: Option<u64>,
}

/// Rows and display state of a finished page.
type LastPage = (Arc<[Observed<CanFrame>]>, Arc<QueryView>);

/// Query state of one Trace view.
pub(crate) struct ViewQuery {
    session: Option<(u64, usize)>,
    generation: u64,
    running: Option<Running>,
    shown: Option<Shown>,
    failed: Option<(SpecKey, bool, String)>,
    page: usize,
    page_job: Option<PageJob>,
    cached: Option<Cached>,
    refresh_requested: bool,
    max_results: usize,
    /// Last page shown with a finished result, for a freeze taken mid-search.
    last_complete: Option<LastPage>,
}

/// Whether a filter or the sort depends on the names of frames. The signal
/// filter is bound to the DBC set too, so changing the library re-runs the
/// query.
fn name_used(controls: &ModeControls) -> bool {
    !controls.name.trim().is_empty()
        || controls.sort_place(Column::Name).is_some()
        || !controls.signal.trim().is_empty()
        || controls.groups.active()
}

impl Default for ViewQuery {
    fn default() -> Self {
        Self::with_max_results(configured_max_results())
    }
}

impl ViewQuery {
    /// A view with an explicit result cap (tests).
    pub(crate) fn with_max_results(max_results: usize) -> Self {
        Self {
            session: None,
            generation: 0,
            running: None,
            shown: None,
            failed: None,
            page: 0,
            page_job: None,
            cached: None,
            refresh_requested: false,
            last_complete: None,
            max_results: max_results.clamp(1, trace_query::MAX_RESULTS_CEILING),
        }
    }

    /// Generation of the newest query started by this view.
    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Moves the visible page of the result by `delta` pages.
    pub(crate) fn go_page(&mut self, delta: isize) {
        self.page = self.page.saturating_add_signed(delta);
    }

    /// Recomputes the result at the next frame.
    pub(crate) fn request_refresh(&mut self) {
        self.refresh_requested = true;
    }

    /// Cancels everything and forgets every result.
    pub(crate) fn reset(&mut self) {
        if let Some(running) = self.running.take() {
            running.cancel.cancel();
        }
        if let Some(job) = self.page_job.take() {
            job.cancel.cancel();
        }
        self.shown = None;
        self.cached = None;
        self.failed = None;
        self.last_complete = None;
        self.page = 0;
        self.refresh_requested = false;
    }

    /// Makes a snapshot frozen mid-search show something useful: the last
    /// completed page, or an explicit note when there was none.
    pub(crate) fn patch_frozen(&self, frozen: &mut Snapshot, index: usize) {
        let Some(query) = &frozen.query[index] else {
            return;
        };
        let mid_search = query.state.searching.is_some() || query.state.loading_page;
        if !mid_search {
            let mut state = query.state.clone();
            state.auto_refresh = false;
            frozen.query[index] = Some(Arc::new(QueryView {
                stats: Arc::clone(&query.stats),
                state,
            }));
            return;
        }
        let (events, query) = match &self.last_complete {
            Some((events, query)) => {
                let mut state = query.state.clone();
                state.frozen_mid_search = true;
                state.auto_refresh = false;
                (
                    Arc::clone(events),
                    Arc::new(QueryView {
                        stats: Arc::clone(&query.stats),
                        state,
                    }),
                )
            }
            None => (
                Arc::default(),
                Arc::new(QueryView {
                    stats: Arc::default(),
                    state: QueryState {
                        error: Some(
                            "Frozen before the first search finished; resume to see results."
                                .to_owned(),
                        ),
                        ..QueryState::default()
                    },
                }),
            ),
        };
        if index == 0 {
            frozen.rows = events;
        } else {
            // `comparison_view` copied the comparison rows into `rows`, which
            // is what the comparison panel draws; keep both in step.
            frozen.rows = Arc::clone(&events);
            frozen.comparison_rows = events;
        }
        frozen.query[index] = Some(query);
    }

    fn spec_key(&self, input: &SyncInput<'_>) -> SpecKey {
        let controls = ModePreferences::from(input.controls);
        let name_used = name_used(input.controls);
        let hide_xcp = input.controls.leaves_out_xcp();
        SpecKey {
            mode: input.mode,
            keep_last: input.follow_tail,
            need_delta: input.mode == TraceMode::Chronological
                && (input.delta_visible || input.controls.sort_place(Column::Delta).is_some()),
            need_previous: input.mode == TraceMode::Chronological && input.change_visible,
            dbc: if name_used {
                crate::dbc_library::set_key(input.dbc)
            } else {
                Vec::new()
            },
            related: input.mode == TraceMode::Chronological && input.controls.related,
            names: name_used,
            hide_xcp,
            observers: if name_used {
                input.controls.observers.clone()
            } else {
                Default::default()
            },
            xcp: if name_used || hide_xcp {
                input.controls.xcp.without_symbols()
            } else {
                Default::default()
            },
            controls,
            groups: input.controls.groups.query_key(),
            max_results: self.max_results,
            first_visible: input.first_visible,
        }
    }

    /// Advances the query of one view and places its page into `snapshot`
    /// (`index` 0 is the primary view, 1 the comparison view).
    pub(crate) fn sync(
        &mut self,
        input: &SyncInput<'_>,
        snapshot: &mut Snapshot,
        index: usize,
        repaint: Option<&egui::Context>,
    ) {
        let session = (
            snapshot.epoch,
            snapshot
                .spill
                .as_ref()
                .map_or(0, |s| Arc::as_ptr(s) as usize),
        );
        if self.session != Some(session) {
            self.reset();
            self.session = Some(session);
        }
        let source = HistorySource::from_snapshot(snapshot);
        let filters = input.controls.parse_filters_with(input.dbc);
        let (Some(source), Ok(filters), true) =
            (source, filters, needs_query(input.controls, input.mode))
        else {
            // The indexed page path serves this view (or reports the error).
            self.reset();
            snapshot.query[index] = None;
            return;
        };
        if input.frozen {
            // A frozen view runs no search: stop the running one and leave
            // the (already placed) rows of the frozen snapshot untouched.
            if let Some(running) = self.running.take() {
                running.cancel.cancel();
            }
            if let Some(job) = self.page_job.take() {
                job.cancel.cancel();
            }
            snapshot.query[index] = None;
            return;
        }
        let live = matches!(source.ram, RamSource::Live(_));
        let key = self.spec_key(input);
        self.poll_running(live);

        let same_running = self.running.as_ref().is_some_and(|run| run.key == key);
        let current = self.shown.as_ref().is_some_and(|shown| shown.key == key);
        let failed_here = self
            .failed
            .as_ref()
            .is_some_and(|(failed, was_live, _)| *failed == key && *was_live == live);
        let newer = self.newer_events(snapshot, current);
        // The answers of plugins arrive after their frames, so names must be
        // read again. That needs a full query.
        // The same applies when a channel turns out to carry CANopen.
        let transfers = &snapshot.transfers;
        // So does a message of several frames, which ends with its last one.
        let renamed = current
            && self
                .shown
                .as_ref()
                .is_some_and(|shown| shown.names != revision(&key, transfers));
        let names_change =
            renamed || (name_used(input.controls) && transfers.external.iter().next().is_some());
        // Time filters can become meaningful for old frames when a new clock
        // origin is published. Until origin revisions are part of the key,
        // chronological time filtering uses the full-query path.
        let append = if live
            && current
            && !names_change
            && !same_running
            && self.page_job.is_none()
            && (input.mode == TraceMode::Fixed
                || (input.follow_tail && input.controls.time_ms.trim().is_empty()))
        {
            self.shown.as_ref().and_then(|shown| {
                let previous_page = self
                    .cached
                    .as_ref()
                    .filter(|cached| cached.generation == shown.generation && cached.key == key)
                    .map_or_else(Arc::default, |cached| Arc::clone(&cached.rows.events));
                shown
                    .result
                    .append_input(snapshot, self.page, previous_page)
            })
        } else {
            None
        };
        let follows = input.mode == TraceMode::Fixed || input.follow_tail;
        let auto_delay = if ((live && follows && newer > 0) || (renamed && (follows || !live)))
            && !input.frozen
            && !same_running
            && !failed_here
            && self.page_job.is_none()
        {
            self.shown.as_ref().map(|shown| {
                let interval = if append.is_some() {
                    LIVE_REFRESH.max(shown.append_time * 2)
                } else {
                    AUTO_REFRESH.max(shown.scan_time * 2)
                };
                interval.saturating_sub(shown.finished.elapsed())
            })
        } else {
            None
        };
        let auto = auto_delay.is_some_and(|delay| delay.is_zero());
        if let (Some(delay), Some(ctx)) = (auto_delay, repaint) {
            if !delay.is_zero() {
                ctx.request_repaint_after(delay);
            }
        }
        let manual = std::mem::take(&mut self.refresh_requested);
        if !same_running && (manual || !failed_here) && (!current || manual || auto) {
            if manual {
                self.failed = None;
            }
            let spec = QuerySpec {
                mode: input.mode,
                filters,
                sort: input.controls.sort,
                descending: input.controls.descending,
                then: input.controls.then.clone(),
                need_delta: key.need_delta,
                need_previous: key.need_previous,
                related: key.related,
                max_results: self.max_results,
                keep_last: input.follow_tail,
                first_visible: input.first_visible,
            };
            let dbc = if key.dbc.is_empty() {
                Vec::new()
            } else {
                input.dbc.to_vec()
            };
            self.start(
                spec,
                key.clone(),
                source.clone(),
                (snapshot, dbc, append),
                current,
                repaint,
            );
        }
        self.sync_page(&key, input, &source, repaint);
        self.place(&key, snapshot, index, input, live);
        if let Some(query) = &snapshot.query[index] {
            let state = &query.state;
            if state.searching.is_none() && !state.loading_page && state.error.is_none() {
                let rows = if index == 0 {
                    &snapshot.rows
                } else {
                    &snapshot.comparison_rows
                };
                self.last_complete = Some((Arc::clone(rows), Arc::clone(query)));
            }
        }
        if self.running.is_some() || self.page_job.is_some() {
            if let Some(ctx) = repaint {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    fn newer_events(&self, snapshot: &Snapshot, current: bool) -> u64 {
        let (true, Some(shown)) = (current, &self.shown) else {
            return 0;
        };
        newer_events_since(snapshot.newest, shown.result.newest_sequence)
    }

    fn start(
        &mut self,
        spec: QuerySpec,
        key: SpecKey,
        source: HistorySource,
        context: (&Snapshot, Vec<DbcSlot>, Option<AppendInput>),
        refresh: bool,
        repaint: Option<&egui::Context>,
    ) {
        let (snapshot, dbc, append) = context;
        if let Some(running) = self.running.take() {
            running.cancel.cancel();
        }
        self.generation += 1;
        let generation = self.generation;
        let names = revision(&key, &snapshot.transfers);
        let cancel = CancelToken::new();
        let progress = Arc::new(Progress::default());
        let request = QueryRequest {
            spec,
            origins: snapshot.time_origins.clone(),
            dbc,
            source,
            cancel: cancel.clone(),
            progress: Arc::clone(&progress),
            observer: None,
        };
        let (sender, receiver) = mpsc::channel();
        let repaint = repaint.cloned();
        let spawned = thread::Builder::new()
            .name("trace-query".into())
            .spawn(move || {
                let result = match append {
                    Some(input) => trace_query::run_append(request, input),
                    None => trace_query::run(request),
                };
                let _ = sender.send((generation, result));
                if let Some(ctx) = repaint {
                    ctx.request_repaint();
                }
            });
        match spawned {
            Ok(_) => {
                if !refresh {
                    self.shown = None;
                    self.cached = None;
                    self.page = 0;
                }
                self.running = Some(Running {
                    generation,
                    key,
                    names,
                    cancel,
                    progress,
                    receiver,
                    refresh,
                    started: Instant::now(),
                });
            }
            Err(error) => {
                self.failed = Some((key, false, format!("Cannot start history search: {error}")));
            }
        }
    }

    fn poll_running(&mut self, live: bool) {
        let Some(running) = &self.running else {
            return;
        };
        let polled = running.receiver.try_recv();
        match polled {
            Ok((generation, outcome)) => {
                let running = self.running.take().expect("polled run");
                if generation != self.generation || generation != running.generation {
                    // A result of a superseded query is never adopted.
                    return;
                }
                match outcome {
                    Ok(mut result) => {
                        let gaps: Arc<[SpillGap]> = result.gaps.clone().into();
                        let ready_page = result.ready_page.take();
                        let elapsed = running.started.elapsed();
                        let (scan_time, append_time) = if result.incremental_events.is_some() {
                            (
                                self.shown.as_ref().map_or(Duration::ZERO, |s| s.scan_time),
                                elapsed,
                            )
                        } else {
                            (elapsed, Duration::ZERO)
                        };
                        self.failed = None;
                        let shown = Shown {
                            generation,
                            key: running.key,
                            names: running.names,
                            result: Arc::new(result),
                            gaps,
                            finished: Instant::now(),
                            scan_time,
                            append_time,
                        };
                        let pages = shown.result.entries.len().div_ceil(ROW_LIMIT).max(1);
                        let target = if shown.key.keep_last {
                            pages - 1
                        } else {
                            self.page.min(pages - 1)
                        };
                        if let Some((page, rows)) = ready_page.filter(|(page, _)| *page == target) {
                            if let Some(job) = self.page_job.take() {
                                job.cancel.cancel();
                            }
                            self.cached = Some(Cached {
                                key: shown.key.clone(),
                                generation,
                                page,
                                rows: Arc::new(rows),
                                summary: result_summary(&shown, page),
                                gaps: Arc::clone(&shown.gaps),
                                newest_sequence: shown.result.newest_sequence,
                            });
                        }
                        self.shown = Some(shown);
                    }
                    Err(QueryError::Cancelled) => {}
                    Err(QueryError::Source(message)) => {
                        self.failed = Some((running.key, live, message));
                    }
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let running = self.running.take().expect("polled run");
                self.failed = Some((
                    running.key,
                    live,
                    "History search ended unexpectedly".to_owned(),
                ));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn sync_page(
        &mut self,
        key: &SpecKey,
        input: &SyncInput<'_>,
        source: &HistorySource,
        repaint: Option<&egui::Context>,
    ) {
        if let Some(job) = &self.page_job {
            match job.receiver.try_recv() {
                Ok(Ok(rows)) => {
                    let job = self.page_job.take().expect("polled job");
                    if let Some(shown) = self
                        .shown
                        .as_ref()
                        .filter(|shown| shown.generation == job.generation && shown.key == *key)
                    {
                        self.cached = Some(Cached {
                            key: key.clone(),
                            generation: job.generation,
                            page: job.page,
                            rows: Arc::new(rows),
                            summary: result_summary(shown, job.page),
                            gaps: Arc::clone(&shown.gaps),
                            newest_sequence: shown.result.newest_sequence,
                        });
                    }
                }
                Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.page_job = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self
            .cached
            .as_ref()
            .is_some_and(|cached| cached.key != *key)
        {
            self.cached = None;
        }
        let Some(shown) = self.shown.as_ref().filter(|shown| shown.key == *key) else {
            return;
        };
        let pages = shown.result.entries.len().div_ceil(ROW_LIMIT).max(1);
        self.page = if input.follow_tail {
            pages - 1
        } else {
            self.page.min(pages - 1)
        };
        let up_to_date = self
            .cached
            .as_ref()
            .is_some_and(|c| c.generation == shown.generation && c.page == self.page);
        let in_flight = self
            .page_job
            .as_ref()
            .is_some_and(|j| j.generation == shown.generation && j.page == self.page);
        if up_to_date || in_flight {
            return;
        }
        if let Some(job) = self.page_job.take() {
            job.cancel.cancel();
        }
        let cancel = CancelToken::new();
        let (sender, receiver) = mpsc::channel();
        let (result, source, page, worker_cancel) = (
            Arc::clone(&shown.result),
            source.clone(),
            self.page,
            cancel.clone(),
        );
        let repaint = repaint.cloned();
        let spawned = thread::Builder::new()
            .name("trace-query-page".into())
            .spawn(move || {
                let rows = trace_query::fetch_page(
                    &result,
                    &source,
                    page * ROW_LIMIT,
                    ROW_LIMIT,
                    &worker_cancel,
                );
                let _ = sender.send(rows);
                if let Some(ctx) = repaint {
                    ctx.request_repaint();
                }
            });
        if spawned.is_ok() {
            self.page_job = Some(PageJob {
                generation: shown.generation,
                page,
                cancel,
                receiver,
            });
        }
    }

    fn place(
        &self,
        key: &SpecKey,
        snapshot: &mut Snapshot,
        index: usize,
        input: &SyncInput<'_>,
        live: bool,
    ) {
        let mut state = QueryState::default();
        let current = self.shown.as_ref().filter(|shown| shown.key == *key);
        let mut events = Arc::default();
        let mut stats: Arc<[RowStat]> = Arc::default();
        let mut gaps: Arc<[SpillGap]> = Arc::default();
        if let Some(shown) = current {
            // A live refresh may change the tail page number. Keep the last
            // materialised page and its own summary until the replacement is
            // complete. Never pair old rows with a newer index's counters.
            let cached = self.cached.as_ref().filter(|cached| {
                cached.key == *key
                    && (cached.page == self.page
                        || (input.follow_tail && cached.generation != shown.generation))
            });
            if let Some(cached) = cached {
                state = cached.summary.clone();
                state.newer_events = newer_events_since(snapshot.newest, cached.newest_sequence);
                events = Arc::clone(&cached.rows.events);
                stats = Arc::clone(&cached.rows.stats);
                gaps = Arc::clone(&cached.gaps);
                state.released = cached.rows.released;
                state.released_range = cached.rows.released_range;
                state.loading_page =
                    cached.generation != shown.generation || cached.page != self.page;
            } else {
                state = result_summary(shown, self.page);
                state.newer_events = self.newer_events(snapshot, true);
                gaps = Arc::clone(&shown.gaps);
                state.loading_page = true;
            }
        }
        state.auto_refresh = live && (input.mode == TraceMode::Fixed || input.follow_tail);
        if let Some(running) = &self.running {
            state.searching = Some(running.progress.fraction());
            state.refreshing = running.refresh && current.is_some();
        }
        if let Some((failed, _, message)) = &self.failed {
            if failed == key {
                state.error = Some(message.clone());
            }
        }
        snapshot.gaps[index] = gaps;
        if index == 0 {
            snapshot.rows = events;
        } else {
            snapshot.comparison_rows = events;
        }
        snapshot.query[index] = Some(Arc::new(QueryView { stats, state }));
    }
}

/// Changes when stored frames get other names or turn out to belong together,
/// as far as the result depends on it.
fn revision(key: &SpecKey, transfers: &crate::j1939_transport::TransferLog) -> u64 {
    let names = key.names.then(|| transfers.names_revision());
    let related = key.related.then(|| transfers.relations_revision());
    names
        .unwrap_or_default()
        .wrapping_add(related.unwrap_or_default())
}

/// Metadata that belongs to a materialised page, not to a later index.
fn result_summary(shown: &Shown, page: usize) -> QueryState {
    let result = &shown.result;
    QueryState {
        total_matches: result.total_matches,
        related: result.related,
        truncated_at: result.truncated().then_some(result.max_results),
        notes: result.notes.clone().into(),
        memory_bytes: result.memory_bytes,
        peak_bytes: result.peak_bytes,
        kept_last: result.kept_last,
        scanned: result.scanned_events,
        incremental_events: result.incremental_events,
        page,
        pages: result.entries.len().div_ceil(ROW_LIMIT).max(1),
        from: (page * ROW_LIMIT).min(result.entries.len()),
        to: ((page + 1) * ROW_LIMIT).min(result.entries.len()),
        ..QueryState::default()
    }
}

fn newer_events_since(now: Option<u64>, then: Option<u64>) -> u64 {
    match (now, then) {
        (Some(now), Some(then)) => now.saturating_sub(then),
        (Some(now), None) => now.saturating_add(1),
        _ => 0,
    }
}

impl HistorySource {
    /// The queryable history of a snapshot, if its producer offers one
    /// (offline replay windows do not).
    pub(crate) fn from_snapshot(snapshot: &Snapshot) -> Option<Self> {
        let ram = match (&snapshot.archive, &snapshot.probe) {
            (Some(archive), _) => RamSource::Archive(Arc::clone(archive)),
            (None, Some(probe)) => RamSource::Live(probe.clone()),
            (None, None) => return None,
        };
        Some(Self {
            ram,
            spill: snapshot.spill.clone(),
            transfers: snapshot.transfers.clone(),
        })
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use crate::{
        capture::StoppedHistory,
        trace_query::tests::{archive_source, batch_of, history_of, traffic},
    };
    use canexus_core::{
        can::CanFrame,
        trace_history::{HistoryLimits, TraceHistory},
        trace_query::HistoryProbe,
        SourceId,
    };
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    fn archive_snapshot(count: u64) -> Snapshot {
        let history = history_of(count, 100);
        Snapshot {
            retained: count as usize,
            oldest: history.oldest().map(|id| id.sequence),
            newest: history.newest().map(|id| id.sequence),
            archive: Some(Arc::new(StoppedHistory::for_test(history))),
            epoch: 1,
            ..Snapshot::default()
        }
    }

    fn input<'a>(controls: &'a ModeControls, mode: TraceMode) -> SyncInput<'a> {
        SyncInput {
            controls,
            mode,
            delta_visible: false,
            change_visible: false,
            dbc: &[],
            follow_tail: false,
            frozen: false,
            first_visible: 0,
        }
    }

    /// Calls `sync` until the view stops searching and loading.
    fn settle(
        view: &mut ViewQuery,
        base: &Snapshot,
        index: usize,
        sync_input: &SyncInput<'_>,
    ) -> Snapshot {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut snapshot = base.clone();
            view.sync(sync_input, &mut snapshot, index, None);
            let state = &snapshot.query[index].as_ref().expect("query view").state;
            if state.searching.is_none() && !state.loading_page {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "query never finished");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn id_filter(text: &str) -> ModeControls {
        let mut controls = ModeControls::default();
        controls.id = text.into();
        controls
    }

    #[test]
    fn plain_chronological_views_keep_the_indexed_page_path() {
        let controls = ModeControls::default();
        assert!(!needs_query(&controls, TraceMode::Chronological));
        assert!(needs_query(&controls, TraceMode::Fixed));
        assert!(needs_query(&id_filter("123"), TraceMode::Chronological));
        let mut sorted = ModeControls::default();
        sorted.sort = Column::Id;
        assert!(needs_query(&sorted, TraceMode::Chronological));
        let mut descending = ModeControls::default();
        descending.descending = true;
        assert!(needs_query(&descending, TraceMode::Chronological));

        let base = archive_snapshot(500);
        let mut view = ViewQuery::default();
        let mut snapshot = base.clone();
        view.sync(
            &input(&controls, TraceMode::Chronological),
            &mut snapshot,
            0,
            None,
        );
        assert!(snapshot.query[0].is_none());
        assert!(snapshot.rows.is_empty());
    }

    #[test]
    fn snapshots_without_a_history_source_fall_back_to_the_page_path() {
        // The empty start state has neither an archive nor a probe.
        let controls = id_filter("100");
        let mut snapshot = Snapshot::default();
        let mut view = ViewQuery::default();
        view.sync(
            &input(&controls, TraceMode::Chronological),
            &mut snapshot,
            0,
            None,
        );
        assert!(snapshot.query[0].is_none());
    }

    #[test]
    fn a_filter_change_supersedes_the_running_query_and_only_the_newest_is_shown() {
        let base = archive_snapshot(30_000);
        let mut view = ViewQuery::default();
        let first = id_filter("100..103");
        let second = id_filter("105..106");
        let mut snapshot = base.clone();
        view.sync(
            &input(&first, TraceMode::Chronological),
            &mut snapshot,
            0,
            None,
        );
        assert_eq!(view.generation(), 1);
        // Changed before the first finished: the second replaces it.
        view.sync(
            &input(&second, TraceMode::Chronological),
            &mut snapshot,
            0,
            None,
        );
        assert_eq!(view.generation(), 2);
        let done = settle(
            &mut view,
            &base,
            0,
            &input(&second, TraceMode::Chronological),
        );
        let state = &done.query[0].as_ref().unwrap().state;
        let expected = (0..30_000)
            .map(traffic)
            .filter(|e| (0x105..=0x106).contains(&e.value.id().raw()))
            .count();
        assert_eq!(state.total_matches as usize, expected);
        assert_eq!(view.generation(), 2);
        assert!(done
            .rows
            .iter()
            .all(|event| (0x105..=0x106).contains(&event.value.id().raw())));
        // An unchanged view does not start another query.
        view.sync(
            &input(&second, TraceMode::Chronological),
            &mut done.clone(),
            0,
            None,
        );
        assert_eq!(view.generation(), 2);
    }

    /// Frames before the evidence of CANopen get their names later.
    #[test]
    fn a_recognized_canopen_channel_updates_a_finished_name_filter() {
        use crate::xcp_names::tests::frame;
        use canexus_plugin_canopen::observer::Recognizer;
        let snapshot = archive_snapshot(100);
        let settled = |controls: &ModeControls, view: &mut ViewQuery| {
            settle(
                view,
                &snapshot,
                0,
                &input(controls, TraceMode::Chronological),
            );
            view.generation()
        };
        let mut named = ModeControls::default();
        named.name = "heartbeat".into();
        let mut unnamed = ModeControls::default();
        unnamed.id = "1".into();
        let (mut by_name, mut plain) = (ViewQuery::default(), ViewQuery::default());
        let before = (settled(&named, &mut by_name), settled(&unnamed, &mut plain));
        assert_eq!(settled(&named, &mut by_name), before.0);
        let heartbeats = [frame(0x705, &[5], 1), frame(0x705, &[5], 2)];
        Recognizer::default().observe(&snapshot.transfers.canopen, &heartbeats);
        // Automatic queries keep a distance to the one before.
        thread::sleep(AUTO_REFRESH);
        let after = settled(&named, &mut by_name);
        assert!(after > before.0);
        assert_eq!(settled(&named, &mut by_name), after);
        assert_eq!(settled(&unnamed, &mut plain), before.1);
    }

    #[test]
    fn answers_of_a_plugin_update_a_finished_name_filter() {
        use crate::external_observers::{tests, Feeder};
        let mut controls = ModeControls::default();
        controls.name = "unlocked".into();
        let snapshot = archive_snapshot(100);
        let external = &snapshot.transfers.external;
        let archive = snapshot.archive.as_ref().unwrap();
        let events: Vec<_> = archive
            .history()
            .retained_batches()
            .iter()
            .flat_map(|batch| batch.events().to_vec())
            .collect();
        let mut view = ViewQuery::default();
        let matches = |view: &mut ViewQuery| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let mut shown = snapshot.clone();
                view.sync(
                    &input(&controls, TraceMode::Chronological),
                    &mut shown,
                    0,
                    None,
                );
                if view.running.is_none() {
                    if let Some(shown) = view.shown.as_ref() {
                        if shown.names == snapshot.transfers.names_revision() {
                            return shown.result.total_matches;
                        }
                    }
                }
                assert!(Instant::now() < deadline, "no result");
                thread::sleep(Duration::from_millis(2));
            }
        };
        assert_eq!(matches(&mut view), 0);
        external.push(&events);
        tests::run(&mut Feeder::default(), external, |event| {
            (event.id.sequence < 7)
                .then(|| tests::answer("Unlocked", canexus_core::observer::Status::Good))
                .flatten()
        });
        assert_eq!(matches(&mut view), 7);
        let generation = view.generation();
        assert_eq!(matches(&mut view), 7);
        assert_eq!(view.generation(), generation, "nothing changed since");
    }

    #[test]
    fn a_result_of_an_older_generation_is_discarded() {
        let mut view = ViewQuery::default();
        let controls = id_filter("100");
        let key = view.spec_key(&input(&controls, TraceMode::Chronological));
        let source = archive_source(history_of(100, 50));
        let spec = trace_query::tests::spec(TraceMode::Chronological, &controls, 100);
        let stale = trace_query::run(trace_query::tests::request(spec, source)).unwrap();
        let (sender, receiver) = mpsc::channel();
        sender.send((1, Ok(stale))).unwrap();
        view.generation = 2;
        view.running = Some(Running {
            generation: 2,
            key,
            names: 0,
            cancel: CancelToken::new(),
            progress: Arc::default(),
            receiver,
            refresh: false,
            started: Instant::now(),
        });
        view.poll_running(false);
        assert!(
            view.shown.is_none(),
            "the generation-1 result must not be adopted"
        );
        assert!(view.running.is_none());
    }

    #[test]
    fn views_page_through_the_result_and_stay_independent() {
        let base = archive_snapshot(6_000);
        let mut primary = ViewQuery::default();
        let mut comparison = ViewQuery::default();
        let mut sorted = ModeControls::default();
        sorted.sort = Column::Id;
        let narrow = id_filter("100");
        let first = settle(
            &mut primary,
            &base,
            0,
            &input(&sorted, TraceMode::Chronological),
        );
        assert_eq!(first.rows.len(), 2048);
        let state = &first.query[0].as_ref().unwrap().state;
        assert_eq!(
            (state.pages, state.page, state.total_matches),
            (3, 0, 6_000)
        );
        assert_eq!(state.headline(), "Matches 1–2048 of 6000");
        primary.go_page(1);
        let second = settle(
            &mut primary,
            &base,
            0,
            &input(&sorted, TraceMode::Chronological),
        );
        let state = &second.query[0].as_ref().unwrap().state;
        assert_eq!(state.page, 1);
        assert_eq!(state.headline(), "Matches 2049–4096 of 6000");
        primary.go_page(5);
        let last = settle(
            &mut primary,
            &base,
            0,
            &input(&sorted, TraceMode::Chronological),
        );
        assert_eq!(last.query[0].as_ref().unwrap().state.page, 2);
        assert_eq!(last.rows.len(), 6_000 - 4096);
        // The comparison view (index 1) filters on its own.
        let other = settle(
            &mut comparison,
            &base,
            1,
            &input(&narrow, TraceMode::Chronological),
        );
        assert!(other
            .comparison_rows
            .iter()
            .all(|e| e.value.id().raw() == 0x100));
        assert!(other.rows.is_empty(), "the primary rows are untouched");
        assert_eq!(primary.generation(), 3 - 2);
    }

    #[test]
    fn follow_shows_the_last_page_of_the_result() {
        let base = archive_snapshot(5_000);
        let mut view = ViewQuery::default();
        let controls = id_filter("100..10C");
        let follow = SyncInput {
            follow_tail: true,
            ..input(&controls, TraceMode::Chronological)
        };
        let done = settle(&mut view, &base, 0, &follow);
        let state = &done.query[0].as_ref().unwrap().state;
        assert_eq!(state.page + 1, state.pages);
        assert_eq!(done.rows.last().unwrap().id.sequence, 4_999);
    }

    #[test]
    fn truncation_and_staleness_are_spelled_out() {
        let base = archive_snapshot(3_000);
        let mut view = ViewQuery::with_max_results(1_000);
        let controls = id_filter("100..10C");
        let done = settle(
            &mut view,
            &base,
            0,
            &input(&controls, TraceMode::Chronological),
        );
        let state = &done.query[0].as_ref().unwrap().state;
        assert_eq!(state.truncated_at, Some(1_000));
        assert_eq!(state.total_matches, 3_000);
        assert_eq!(
            state.warnings(),
            ["First 1000 of 3000 matches kept (result limit); narrow the filters to see the rest."]
        );
        assert_eq!(
            QueryState {
                searching: Some(0.426),
                ..QueryState::default()
            }
            .headline(),
            "Searching history… 42%"
        );
        let released = QueryState {
            released: 3,
            released_range: Some((4, 9)),
            total_matches: 9,
            ..QueryState::default()
        };
        assert!(released.warnings()[0].starts_with("Gap: 3 matched events (sequence 4–9)"));
        let expected = released.warnings();
        let state = QueryState {
            newer_events: 28,
            ..released
        };
        assert_eq!(state.header_warnings(), expected);
        assert!(state
            .warnings()
            .contains(&"28 newer events not included".to_owned()));
    }

    /// A capture worker stand-in: owns the history, answers the probe and
    /// appends on request.
    struct Worker {
        stop: Arc<AtomicBool>,
        extra: Arc<AtomicU64>,
        handle: Option<thread::JoinHandle<()>>,
        probe: HistoryProbe<CanFrame>,
    }

    impl Worker {
        fn start(initial: u64) -> Self {
            let probe = HistoryProbe::<CanFrame>::new();
            let stop = Arc::new(AtomicBool::new(false));
            let extra = Arc::new(AtomicU64::new(0));
            let (worker_probe, worker_stop, worker_extra) =
                (probe.clone(), Arc::clone(&stop), Arc::clone(&extra));
            let handle = thread::spawn(move || {
                let mut history = TraceHistory::new(
                    SourceId::new(1),
                    HistoryLimits::new(1 << 40, 1 << 20, 2048).unwrap(),
                );
                let mut next = 0;
                let mut append = |history: &mut TraceHistory<CanFrame>, to: u64| {
                    while next < to {
                        let end = (next + 100).min(to);
                        let events: Vec<_> = (next..end).map(traffic).collect();
                        history.append(batch_of(&events)).unwrap();
                        next = end;
                    }
                };
                append(&mut history, initial);
                while !worker_stop.load(Ordering::Relaxed) {
                    if worker_probe.has_request() {
                        worker_probe.serve(&history);
                    }
                    append(&mut history, initial + worker_extra.load(Ordering::Relaxed));
                    thread::sleep(Duration::from_millis(1));
                }
                worker_probe.close();
            });
            Self {
                stop,
                extra,
                handle: Some(handle),
                probe,
            }
        }

        /// Waits until the worker retains `len` events.
        fn wait_for(&self, len: usize) {
            let cancel = CancelToken::new();
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                let view = self
                    .probe
                    .request()
                    .unwrap()
                    .wait(&cancel, Duration::from_secs(5))
                    .unwrap();
                if view.len() == len {
                    return;
                }
                thread::sleep(Duration::from_millis(2));
            }
            panic!("worker never retained {len} events");
        }

        fn snapshot(&self, newest: u64) -> Snapshot {
            Snapshot {
                newest: Some(newest),
                oldest: Some(0),
                probe: Some(self.probe.clone()),
                epoch: 7,
                ..Snapshot::default()
            }
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn live_results_are_a_snapshot_with_a_newer_events_indicator_and_refresh() {
        let worker = Worker::start(3_000);
        let mut view = ViewQuery::default();
        let controls = id_filter("100..10C");
        let mode = TraceMode::Chronological;
        let base = worker.snapshot(2_999);
        let done = settle(&mut view, &base, 0, &input(&controls, mode));
        let state = &done.query[0].as_ref().unwrap().state;
        assert_eq!((state.total_matches, state.newer_events), (3_000, 0));
        assert!(!state.auto_refresh);

        // 500 more events are captured; the snapshot's newest sequence moves.
        worker.extra.store(500, Ordering::Relaxed);
        worker.wait_for(3_500);
        let newer = worker.snapshot(3_499);
        let mut snapshot = newer.clone();
        view.sync(&input(&controls, mode), &mut snapshot, 0, None);
        let state = &snapshot.query[0].as_ref().unwrap().state;
        assert_eq!(state.newer_events, 500);
        assert_eq!(
            state.total_matches, 3_000,
            "the result is a snapshot as of query start"
        );
        assert!(state
            .warnings()
            .contains(&"500 newer events not included".to_owned()));
        assert_eq!(
            view.generation(),
            1,
            "no automatic refresh in a manual view"
        );

        view.request_refresh();
        let refreshed = settle(&mut view, &newer, 0, &input(&controls, mode));
        let state = &refreshed.query[0].as_ref().unwrap().state;
        assert_eq!(view.generation(), 2);
        assert_eq!((state.total_matches, state.newer_events), (3_500, 0));
        assert!(!state.refreshing);
    }

    #[test]
    fn live_append_matches_a_full_query_without_rescanning_history() {
        for mode in [TraceMode::Fixed, TraceMode::Chronological] {
            let worker = Worker::start(10_000);
            let controls = id_filter("100..103");
            let input = SyncInput {
                follow_tail: mode == TraceMode::Chronological,
                ..input(&controls, mode)
            };
            let published = |count: u64| Snapshot {
                rows: ((count.saturating_sub(ROW_LIMIT as u64))..count)
                    .map(traffic)
                    .collect(),
                retained: count as usize,
                ..worker.snapshot(count - 1)
            };
            let mut view = ViewQuery::with_max_results(250);
            let initial = published(10_000);
            settle(&mut view, &initial, 0, &input);
            worker.extra.store(100, Ordering::Relaxed);
            worker.wait_for(10_100);
            let newer = published(10_100);
            view.shown.as_mut().unwrap().finished = Instant::now() - Duration::from_secs(1);
            let done = settle(&mut view, &newer, 0, &input);
            let query = done.query[0].as_ref().unwrap();
            assert_eq!(query.state.incremental_events, Some(100));
            assert_eq!(query.state.scanned, 10_100);

            let mut reference = ViewQuery::with_max_results(250);
            let expected = settle(&mut reference, &archive_snapshot(10_100), 0, &input);
            let expected_query = expected.query[0].as_ref().unwrap();
            assert_eq!(
                query.state.total_matches,
                expected_query.state.total_matches
            );
            assert_eq!(done.rows, expected.rows);
            let stats = |query: &QueryView| {
                query
                    .stats
                    .iter()
                    .map(|s| {
                        (
                            s.first_sequence,
                            s.count,
                            s.cycle_ticks,
                            s.delta_ns,
                            s.previous,
                            s.gap_since_previous,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(stats(query), stats(expected_query));

            let result = &view.shown.as_ref().unwrap().result;
            let mut evicted = published(10_101);
            evicted.oldest = Some(1);
            evicted.retained -= 1;
            assert!(result.append_input(&evicted, 0, Arc::default()).is_none());
            let mut missing = published(10_101);
            missing.retained += 1;
            assert!(result.append_input(&missing, 0, Arc::default()).is_none());
        }
    }

    #[test]
    fn following_refresh_keeps_the_old_page_until_the_new_tail_is_ready() {
        let count = ROW_LIMIT as u64;
        let worker = Worker::start(count);
        let controls = id_filter("100..10C");
        let input = SyncInput {
            follow_tail: true,
            ..input(&controls, TraceMode::Chronological)
        };
        let mut view = ViewQuery::default();
        let initial = settle(&mut view, &worker.snapshot(count - 1), 0, &input);
        assert_eq!(initial.rows.len(), ROW_LIMIT);

        worker.extra.store(1, Ordering::Relaxed);
        worker.wait_for(ROW_LIMIT + 1);
        let newer = worker.snapshot(count);
        let mut replacement = ViewQuery::default();
        let finished = settle(&mut replacement, &newer, 0, &input);
        assert_eq!(finished.rows.len(), 1);
        // Model the deterministic interval between index completion and page
        // materialisation, without depending on worker thread scheduling.
        let mut shown = replacement.shown.take().unwrap();
        shown.generation = view.generation + 1;
        view.shown = Some(shown);
        view.page = 1;
        let key = view.spec_key(&input);
        let mut loading = newer.clone();
        view.place(&key, &mut loading, 0, &input, true);
        let state = &loading.query[0].as_ref().unwrap().state;
        assert!(state.loading_page);
        assert!(Arc::ptr_eq(&loading.rows, &initial.rows));
        assert_eq!(
            (state.page, state.total_matches, state.newer_events),
            (0, count, 1)
        );

        let mut cached = replacement.cached.take().unwrap();
        cached.generation = view.generation + 1;
        view.cached = Some(cached);
        view.place(&key, &mut loading, 0, &input, true);
        let state = &loading.query[0].as_ref().unwrap().state;
        assert!(!state.loading_page);
        assert_eq!(
            (state.page, state.total_matches, state.newer_events),
            (1, count + 1, 0)
        );
        assert!(Arc::ptr_eq(&loading.rows, &finished.rows));
    }

    #[test]
    fn a_live_fixed_table_refreshes_by_itself_but_not_while_frozen() {
        let worker = Worker::start(1_000);
        let mut view = ViewQuery::default();
        let controls = ModeControls::default();
        let mode = TraceMode::Fixed;
        let done = settle(&mut view, &worker.snapshot(999), 0, &input(&controls, mode));
        assert!(done.query[0].as_ref().unwrap().state.auto_refresh);
        worker.extra.store(200, Ordering::Relaxed);
        worker.wait_for(1_200);
        let newer = worker.snapshot(1_199);
        // Too soon after the last result: no automatic refresh yet.
        view.sync(&input(&controls, mode), &mut newer.clone(), 0, None);
        assert_eq!(view.generation(), 1);
        view.shown.as_mut().unwrap().finished = Instant::now() - Duration::from_secs(5);
        let frozen = SyncInput {
            frozen: true,
            ..input(&controls, mode)
        };
        view.sync(&frozen, &mut newer.clone(), 0, None);
        assert_eq!(
            view.generation(),
            1,
            "a frozen view never refreshes by itself"
        );
        let refreshed = settle(&mut view, &newer, 0, &input(&controls, mode));
        assert_eq!(view.generation(), 2);
        let page_total: u64 = refreshed.query[0]
            .as_ref()
            .unwrap()
            .stats
            .iter()
            .map(|stat| stat.count)
            .sum();
        assert_eq!(page_total, 1_200);
    }

    #[test]
    fn a_view_adopts_the_archive_when_the_live_worker_ends() {
        let worker = Worker::start(500);
        let mut view = ViewQuery::default();
        let controls = id_filter("100..10C");
        let mode = TraceMode::Chronological;
        let live = worker.snapshot(499);
        let done = settle(&mut view, &live, 0, &input(&controls, mode));
        assert_eq!(done.query[0].as_ref().unwrap().state.total_matches, 500);
        // The capture stops: the same session now offers an archive and the
        // probe is closed. The result stays valid and its page is re-read
        // from the archive.
        drop(worker);
        let stopped = Snapshot {
            archive: Some(Arc::new(StoppedHistory::for_test(history_of(500, 100)))),
            ..live
        };
        view.request_refresh();
        let after = settle(&mut view, &stopped, 0, &input(&controls, mode));
        let state = &after.query[0].as_ref().unwrap().state;
        assert_eq!(state.total_matches, 500);
        assert_eq!(after.rows.len(), 500);
        assert!(state.error.is_none());
    }

    #[test]
    fn a_running_virtual_capture_answers_a_whole_history_query() {
        use crate::{
            capture::{Capture, PageRequests},
            recording_controller::RecordingTap,
        };
        use canexus_core::ingest::ResourceManager;
        use std::sync::Mutex;
        let output = Arc::new(Mutex::new(Snapshot::default()));
        let manager = ResourceManager::new(crate::capture::manual_profile(16).unwrap());
        let mut capture = Capture::start(
            Arc::clone(&output),
            manager,
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut controls = ModeControls::default();
        controls.sort = Column::Id;
        controls.descending = true;
        let mut view = ViewQuery::default();
        let shown = loop {
            let mut snapshot = output.lock().unwrap().clone();
            assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
            if snapshot.probe.is_some() && snapshot.retained >= 50 {
                view.sync(
                    &input(&controls, TraceMode::Chronological),
                    &mut snapshot,
                    0,
                    None,
                );
                let state = &snapshot.query[0].as_ref().unwrap().state;
                if state.searching.is_none() && !state.loading_page {
                    break snapshot;
                }
            }
            assert!(Instant::now() < deadline, "live query never finished");
            thread::sleep(Duration::from_millis(5));
        };
        let state = &shown.query[0].as_ref().unwrap().state;
        assert!(state.total_matches >= 50);
        assert!(shown
            .rows
            .windows(2)
            .all(|pair| pair[0].value.id().raw() >= pair[1].value.id().raw()));
        capture.stop();
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let last = output.lock().unwrap().clone();
        assert!(last.archive.is_some());
        assert!(last.retained as u64 >= state.total_matches);
    }

    #[test]
    fn follow_with_a_truncating_cap_reports_the_last_matches() {
        let base = archive_snapshot(3_000);
        let mut view = ViewQuery::with_max_results(500);
        let controls = id_filter("100..10C");
        let follow = SyncInput {
            follow_tail: true,
            ..input(&controls, TraceMode::Chronological)
        };
        let done = settle(&mut view, &base, 0, &follow);
        let state = &done.query[0].as_ref().unwrap().state;
        assert!(state.kept_last);
        assert_eq!(done.rows.last().unwrap().id.sequence, 2_999);
        assert_eq!(done.rows.first().unwrap().id.sequence, 2_500);
        assert!(state.warnings()[0].starts_with("Last 500 of 3000 matches kept"));
    }

    #[test]
    fn a_freeze_taken_mid_search_keeps_the_last_finished_page() {
        let base = archive_snapshot(6_000);
        let mut view = ViewQuery::default();
        let first = id_filter("100..103");
        let done = settle(
            &mut view,
            &base,
            0,
            &input(&first, TraceMode::Chronological),
        );
        let finished_rows = done.rows.len();
        assert!(finished_rows > 0);
        // A new filter starts a search; freezing right then must not capture
        // an empty "Searching" page.
        let second = id_filter("105");
        let mut live = base.clone();
        view.sync(
            &input(&second, TraceMode::Chronological),
            &mut live,
            0,
            None,
        );
        assert!(live.query[0].as_ref().unwrap().state.searching.is_some());
        let mut frozen = live.clone();
        view.patch_frozen(&mut frozen, 0);
        let state = &frozen.query[0].as_ref().unwrap().state;
        assert!(state.searching.is_none() && state.frozen_mid_search);
        assert_eq!(frozen.rows.len(), finished_rows);
        assert!(state
            .warnings()
            .iter()
            .any(|w| w.starts_with("Frozen while the search was running")));
        // Without any finished result the frozen view says so.
        let mut fresh = ViewQuery::default();
        let mut early = base.clone();
        fresh.sync(
            &input(&second, TraceMode::Chronological),
            &mut early,
            0,
            None,
        );
        fresh.patch_frozen(&mut early, 0);
        let state = &early.query[0].as_ref().unwrap().state;
        assert!(state.searching.is_none());
        assert!(state
            .headline()
            .starts_with("Frozen before the first search"));
    }

    #[test]
    fn a_comparison_freeze_taken_mid_search_shows_the_last_finished_page() {
        let base = archive_snapshot(6_000);
        let mut view = ViewQuery::default();
        let first = id_filter("100..103");
        let done = settle(
            &mut view,
            &base,
            1,
            &input(&first, TraceMode::Chronological),
        );
        let finished_rows = done.comparison_rows.len();
        assert!(finished_rows > 0);
        let second = id_filter("105");
        let mut live = base.clone();
        view.sync(
            &input(&second, TraceMode::Chronological),
            &mut live,
            1,
            None,
        );
        assert!(live.query[1].as_ref().unwrap().state.searching.is_some());
        let mut frozen = live.comparison_view();
        view.patch_frozen(&mut frozen, 1);
        let state = &frozen.query[1].as_ref().unwrap().state;
        assert!(state.frozen_mid_search);
        // The comparison panel draws `rows` of the frozen snapshot.
        assert_eq!(frozen.rows.len(), finished_rows);
        assert_eq!(frozen.comparison_rows.len(), finished_rows);
    }

    #[test]
    fn a_frozen_view_runs_no_search_and_cancels_the_running_one() {
        let base = archive_snapshot(30_000);
        let mut view = ViewQuery::default();
        let controls = id_filter("100..103");
        let mut snapshot = base.clone();
        view.sync(
            &input(&controls, TraceMode::Chronological),
            &mut snapshot,
            0,
            None,
        );
        assert_eq!(view.generation(), 1);
        let frozen = SyncInput {
            frozen: true,
            ..input(&controls, TraceMode::Chronological)
        };
        let changed = id_filter("105");
        let frozen_changed = SyncInput {
            frozen: true,
            ..input(&changed, TraceMode::Chronological)
        };
        let mut snapshot = base.clone();
        view.sync(&frozen, &mut snapshot, 0, None);
        view.sync(&frozen_changed, &mut snapshot, 0, None);
        assert!(snapshot.query[0].is_none());
        assert!(view.running.is_none());
        assert_eq!(view.generation(), 1, "no query is started while frozen");
    }

    #[test]
    fn automatic_refresh_waits_twice_the_last_scan_time() {
        let worker = Worker::start(1_000);
        let mut view = ViewQuery::default();
        let controls = ModeControls::default();
        let mode = TraceMode::Fixed;
        settle(&mut view, &worker.snapshot(999), 0, &input(&controls, mode));
        worker.extra.store(100, Ordering::Relaxed);
        worker.wait_for(1_100);
        let newer = worker.snapshot(1_099);
        let shown = view.shown.as_mut().unwrap();
        shown.finished = Instant::now() - Duration::from_secs(5);
        shown.scan_time = Duration::from_secs(10);
        view.sync(&input(&controls, mode), &mut newer.clone(), 0, None);
        assert_eq!(view.generation(), 1, "a slow scan backs the refresh off");
        view.shown.as_mut().unwrap().scan_time = Duration::from_millis(1);
        let done = settle(&mut view, &newer, 0, &input(&controls, mode));
        assert_eq!(view.generation(), 2);
        assert!(done.query[0]
            .as_ref()
            .unwrap()
            .state
            .headline()
            .ends_with("auto-refreshes every ~1 s"));
    }

    #[test]
    fn the_query_page_feeds_the_trace_rows_without_further_filtering() {
        let base = archive_snapshot(4_000);
        let mut trace = crate::Trace::default();
        trace.mode = TraceMode::Fixed;
        let controls = ModeControls::default();
        let mut snapshot = settle(
            &mut trace.query,
            &base,
            0,
            &input(&controls, TraceMode::Fixed),
        );
        snapshot.anchors = Default::default();
        let rows = trace
            .rows_in(&snapshot, 0, &crate::trace_format::ViewContext::default())
            .unwrap();
        let events: Vec<_> = (0..4_000).map(traffic).collect();
        let identities = crate::trace_projection::project_rows(events.iter(), TraceMode::Fixed);
        assert_eq!(rows.len(), identities.len());
        assert!(
            rows.len() < 2048,
            "the table is no longer limited to one page of events"
        );
        assert_eq!(rows.iter().map(|row| row.count).sum::<u64>(), 4_000);
    }

    fn byte0_dbc(enabled: bool) -> Vec<DbcSlot> {
        let text = "VERSION \"t\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\n\
            BO_ 256 M0: 8 ECU\n SG_ Byte0 : 0|8@1+ (1,0) [0|255] \"\" ECU\n";
        let entry = crate::dbc_library::import_text(
            canexus_core::dbc::DbcSourceId::new(1),
            "b0.dbc".into(),
            None,
            text,
            false,
        )
        .expect("fixture imports");
        vec![DbcSlot {
            entry: Arc::new(entry),
            scope: crate::dbc_library::ChannelScope::All,
            enabled,
        }]
    }

    #[test]
    fn named_groups_query_whole_history_independently_and_rebind() {
        use crate::trace_filter_groups::{FilterKind, Target};
        let count = 5_000;
        let base = archive_snapshot(count);
        let dbc = byte0_dbc(true);
        let mut pass = ModeControls::default();
        let key = pass.groups.groups[0].key;
        pass.groups.groups[0].enabled = true;
        let target = Target::from_dbc(
            &dbc[0],
            canexus_core::can::CanId::standard(0x100).unwrap(),
            Some("Byte0"),
            None,
        )
        .unwrap();
        pass.groups
            .add_targets(key, FilterKind::Pass, &[target])
            .unwrap();
        pass.groups.groups[0].pass[0].condition = ">= 128".into();
        let mut stop = ModeControls::default();
        stop.groups = pass.groups.clone();
        stop.groups.groups[0].stop = std::mem::take(&mut stop.groups.groups[0].pass);
        let expected = (0..count)
            .map(traffic)
            .filter(|event| {
                event.value.id().raw() == 0x100
                    && event.value.data().first().is_some_and(|byte| *byte >= 128)
            })
            .count();
        assert!(expected > 0);
        let mut first = ViewQuery::default();
        let mut second = ViewQuery::default();
        let mut pass_input = input(&pass, TraceMode::Chronological);
        pass_input.dbc = &dbc;
        let mut stop_input = input(&stop, TraceMode::Chronological);
        stop_input.dbc = &dbc;
        let done = settle(&mut first, &base, 0, &pass_input);
        let excluded = settle(&mut second, &base, 0, &stop_input);
        assert_eq!(
            done.query[0].as_ref().unwrap().state.total_matches,
            expected as u64
        );
        assert_eq!(
            excluded.query[0].as_ref().unwrap().state.total_matches,
            (count as usize - expected) as u64
        );
        let generation = first.generation();
        pass.groups.groups[0].name = "Engine".into();
        let mut renamed = input(&pass, TraceMode::Chronological);
        renamed.dbc = &dbc;
        settle(&mut first, &base, 0, &renamed);
        assert_eq!(first.generation(), generation);
        let disabled = byte0_dbc(false);
        renamed.dbc = &disabled;
        let unresolved = settle(&mut first, &base, 0, &renamed);
        let state = &unresolved.query[0].as_ref().unwrap().state;
        assert_eq!(state.total_matches, 0);
        assert!(state
            .notes
            .iter()
            .any(|note| note.contains("Pass/Stop filter unresolved")));
        assert_eq!(second.generation(), 1);
    }

    #[test]
    fn an_active_signal_filter_queries_the_whole_history_and_follows_the_dbc() {
        let mut controls = ModeControls::default();
        assert!(!needs_query(&controls, TraceMode::Chronological));
        controls.signal = "Byte0 >= 128".into();
        assert!(needs_query(&controls, TraceMode::Chronological));

        let count = 5_000;
        let base = archive_snapshot(count);
        let dbc = byte0_dbc(true);
        let mut with_dbc = input(&controls, TraceMode::Chronological);
        with_dbc.dbc = &dbc;
        let mut view = ViewQuery::default();
        let done = settle(&mut view, &base, 0, &with_dbc);
        let state = &done.query[0].as_ref().unwrap().state;
        let of_message: Vec<_> = (0..count)
            .map(traffic)
            .filter(|e| e.value.id().raw() == 0x100)
            .collect();
        let expected = of_message
            .iter()
            .filter(|e| e.value.data().first().is_some_and(|byte| *byte >= 128))
            .count();
        let empty = of_message
            .iter()
            .filter(|e| e.value.data_len() == 0)
            .count();
        assert!(expected > 0 && empty > 0);
        assert_eq!(state.total_matches as usize, expected);
        assert!(state.notes.iter().any(
            |note| note == &format!("{empty} rows could not be decoded for the signal filter.")
        ));
        assert!(done.rows.iter().all(|e| e.value.id().raw() == 0x100));
        let generation = view.generation();

        // The same input does not search again; a changed DBC does.
        settle(&mut view, &base, 0, &with_dbc);
        assert_eq!(view.generation(), generation);
        let disabled = byte0_dbc(false);
        let mut off = input(&controls, TraceMode::Chronological);
        off.dbc = &disabled;
        let done = settle(&mut view, &base, 0, &off);
        assert!(
            view.generation() > generation,
            "DBC change re-runs the query"
        );
        // The signal is unknown without an enabled DBC: not filtered at all.
        assert_eq!(
            done.query[0].as_ref().unwrap().state.total_matches,
            u64::from(count as u32)
        );
        assert!(controls
            .signal_filter_error(&disabled)
            .is_some_and(|error| error.contains("no enabled DBC")));
    }

    #[test]
    fn a_query_skips_frames_cleared_from_the_view() {
        for mode in [TraceMode::Fixed, TraceMode::Chronological] {
            let mut spec = crate::trace_query::tests::spec(mode, &ModeControls::default(), 1_000);
            spec.first_visible = 250;
            let request =
                crate::trace_query::tests::request(spec, archive_source(history_of(300, 100)));
            let result = trace_query::run(request).unwrap();
            assert_eq!(result.scanned_events, 50, "{mode:?}");
        }
    }

    #[test]
    fn a_cleared_live_view_restarts_its_counts_and_stays_incremental() {
        use crate::{
            capture::{Capture, PageRequests},
            recording_controller::RecordingTap,
            trace_clear::ViewClear,
        };
        use canexus_core::ingest::ResourceManager;
        use std::sync::Mutex;

        let output = Arc::new(Mutex::new(Snapshot::default()));
        let mut capture = Capture::start(
            Arc::clone(&output),
            ResourceManager::new(crate::capture::manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let controls = ModeControls::default();
        let mut view = ViewQuery::default();
        let mut clear: Option<ViewClear> = None;
        loop {
            assert!(Instant::now() < deadline, "no incremental result");
            thread::sleep(Duration::from_millis(2));
            let mut snapshot = output.lock().unwrap().clone();
            if snapshot.retained < 50 {
                continue;
            }
            let clear = clear.get_or_insert_with(|| ViewClear::at(&snapshot));
            clear.apply(&mut snapshot);
            let first_visible = clear.first_visible();
            let sync_input = SyncInput {
                first_visible,
                ..input(&controls, TraceMode::Fixed)
            };
            view.sync(&sync_input, &mut snapshot, 0, None);
            let query = snapshot.query[0].as_ref().unwrap();
            assert!(query
                .stats
                .iter()
                .all(|stat| stat.first_sequence >= first_visible));
            if query.state.incremental_events.is_some() {
                let counted: u64 = query.stats.iter().map(|stat| stat.count).sum();
                assert_eq!(counted, query.state.scanned);
                break;
            }
        }
        capture.stop();
    }
}
