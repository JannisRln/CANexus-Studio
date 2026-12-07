# DEV-008 design note: whole-history Trace query

Status: implemented preview increment. No requirement status is promoted; REQ-TRACE-047/048/049/051/058 stay as recorded in the requirement files. Companion to [DEV-008-managed-trace-retention.md](DEV-008-managed-trace-retention.md).

## What changed

Filters, sort and Fixed aggregation used to run on the projected page of at most 2,048 events. They now run over everything the application still holds: the RAM history plus the disk spill (REQ-LOG-006). Each Trace view owns its own query (REQ-TRACE-051); the primary and Comparison views never share generations, results or pages.

## When a view queries

`needs_query` is true for Fixed mode, any active filter, any sort other than ascending Sequence, and descending order. A plain chronological view (no filter, Sequence ascending) keeps the existing indexed page path and its Older/Newer anchors, so Follow on an unfiltered live trace costs nothing extra. A snapshot that has neither a stopped archive nor a capture probe (offline replay window) also stays on the page path and keeps the "current page" labels.

## Engine (`examples/craft-desktop/src/trace_query.rs`)

1. Obtain a `RetainedView` of the RAM batches: a stopped archive is read directly; a running capture hands over `Arc` clones of its batches through `HistoryProbe` (core `trace_query`).
2. Scan the disk spill below the oldest RAM sequence with `TraceSpill::scan` (one pass per segment, cancellable), then the RAM batches in capture order, releasing each batch after it is scanned so evicted data is not pinned.
3. Chronological: each event becomes a row, the same `TraceFilters::matches` used for pages decides, the sort key is computed once. Fixed: one aggregate per message identity (latest frame, first sequence, count, cycle) over all events, filtered afterwards, as in the page projection. The same-ID delta, when the Delta column is visible or sorted, is computed over the unfiltered stream.
4. Keep the first `max_results` rows in sort order with a batched top-N selection (sort and truncate at `2 * max_results`). Equal keys break by first sequence, so the result equals "sort everything, take N" for every column, including payload and DBC name.
5. Result index: one 40-byte `Entry` per match (`seq`, `first`, `count`, `aux`, `slot`). RAM rows are referenced by sequence; rows that were only on disk are copied into a side array (their `slot`). No GUI object is created per event.

A page (at most 2,048 events) is materialised on a short worker: RAM entries are looked up by sequence in a fresh view of the history, disk entries come from the side array. The UI receives it through the frame's `Snapshot` (`rows` or `comparison_rows` plus `query[index]`), so the existing row drawing, selection, search and Inspector code is unchanged and the column and Tab order are untouched.

## Bounds and reporting

- Cap: `max_results`, default 200,000 entries (about 8 MB per view), override with `CANEXUS_TRACE_QUERY_RESULTS` (1 to 4,000,000). `QueryResult::memory_bytes` estimates the retained index plus copied disk rows. The transient scan set is at most `2 * max_results` candidates.
- Truncation is explicit: "First N of M matches kept (result limit); narrow the filters to see the rest." `Matching rows` shows M. Nothing is dropped silently.
- Fixed identities beyond the cap, and Delta IDs beyond 262,144, are counted in a note on the result.
- Unavailable disk ranges found by the scan are listed with the existing gap labels (REQ-TRACE-050). A RAM entry whose event was released after the query started is reported as "Gap: N matched events (sequence a-b) were released from RAM since the search; refresh."
- A disk read failure other than cancellation is a note; the RAM part of the result is still produced.

## Asynchrony

A control change (any filter text, format, direction, sort, mode, Delta visibility, DBC set when a name is involved) starts a new generation and cancels the running one (`CancelToken`, checked every 4,096 events and inside the segment reader). A result is adopted only if its generation is still the newest; otherwise it is discarded. The toolbar shows "Searching history… n%" from a lock-free progress counter. All work runs on `trace-query` and `trace-query-page` threads; the UI thread only polls channels.

The capture worker answers a probe request with one atomic load per loop pass and, only when a query asked, one clone of the batch handles (O(retained batches), no events copied). It never waits for a query. The test `capture_loop_is_not_blocked_by_a_query_over_a_million_events` scans 1,000,064 events while a stand-in capture loop keeps appending and asserts that the loop kept running and that no pass came near the query duration.

## Live capture semantics

A result is a snapshot as of query start. Events captured later are counted from the sequence distance: "N newer events not included", with a "Refresh search" button. A view refreshes by itself, at most once per second and never while frozen, when it shows the live end (chronological Follow with ascending Sequence) or a Fixed table, so a Fixed table keeps updating counts and cycles. While a refresh runs the previous result and page stay on screen. When the capture stops, the same result stays valid and its pages are read from the stopped archive. A new capture or a cache clear resets every view's query.

Events evicted from RAM while a live result is shown remain in the result index; their rows appear as a labelled gap unless they were copied from disk. Events that were queued for the disk writer but not yet written when a query starts can be missing from both sources until the next refresh.

## Limits

- Selection, search and export operate on the displayed page of the result, as before.
- The Delta column of a displayed page uses the global delta from the query; the page path still computes it within the page.
- A sort by DBC name resolves names with the DBC set at query start; changing the DBC set restarts the query.
- Scanning 1,000,064 events took about 0.7 s in a debug build on the development host; a 10M-event or multi-GiB spill search is not benchmarked here.
- Native Windows and X11 acceptance runs were not executed for this change. The X11 workflow script now expects the Fixed label "One row per message · counts over the whole retained history".
