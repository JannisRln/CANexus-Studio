# DEV-008 design note: whole-history Trace query

Status: implemented preview increment. No requirement status is promoted; REQ-TRACE-047/048/049/051/058 stay as recorded in the requirement files. Companion to [DEV-008-managed-trace-retention.md](DEV-008-managed-trace-retention.md).

## What changed

Filters, sort and Fixed aggregation used to run on the projected page of at most 2,048 events. They now run over everything the application still holds: the RAM history plus the disk spill (REQ-LOG-006). Each Trace view owns its own query (REQ-TRACE-051); the primary and Comparison views never share generations, results or pages.

## When a view queries

`needs_query` is true for Fixed mode, any active filter, any sort other than ascending Sequence, and descending order. A plain chronological view (no filter, Sequence ascending) keeps the existing indexed page path and its Older/Newer anchors, so Follow on an unfiltered live trace costs nothing extra. A snapshot that has neither a stopped archive nor a capture probe (offline replay window) also stays on the page path and keeps the "current page" labels.

## Engine (`crates/canexus-studio/src/trace_query.rs`)

1. Scan the disk spill with `TraceSpill::scan` (one pass per segment, cancellable). No RAM batch is held during this long phase.
2. Only then obtain a `RetainedView` of the RAM batches: a stopped archive is read directly; a running capture hands over `Arc` clones of its batches through `HistoryProbe` (core `trace_query`). Batches that were evicted and written to disk while step 1 ran are read by short tail scans from the last scanned sequence up to the oldest sequence of a view; a first view is dropped unused and the tail scanned (at most two rounds) while the tail exceeds 8192 sequences, so the view finally kept pins only a small tail, not the whole first scan (pinning is narrowed, not eliminated). A failed disk scan is reported once and not retried. The RAM batches are then scanned in capture order and each clone is dropped right after it is scanned. A pinned batch keeps its `BatchLease` charged to the capture budget even after the history evicted it, so holding the view across the disk scan would consume the capture and spill-queue headroom; the test `a_query_held_before_its_ram_view_does_not_pin_the_disk_scan_and_capture_is_not_refused` holds a query between the phases while capture evicts 60 batches under a tight budget and asserts no refusal and no extra live bytes.
3. Chronological: each event becomes a row, the same `TraceFilters::matches` used for pages decides, the sort key is computed once. Fixed: one aggregate per message identity (latest frame, first sequence, count, cycle) over all events, filtered afterwards, as in the page projection. The same-ID delta, when the Delta column is visible or sorted, is computed over the unfiltered stream.
4. Keep the first `max_results` rows in sort order with a batched top-N selection (`select_nth_unstable` and truncate at `1.5 * max_results`). Equal keys break by first sequence, so the result equals "sort everything, take N" for every column, including payload and DBC name. A view that follows the live end (ascending Sequence, Follow on) keeps the newest `max_results` matches instead and says "Last N of M matches kept", so a live view never freezes on old data once matches exceed the cap. The sort key type is chosen per query (numeric 16 bytes, DBC name 16 bytes, payload 65 bytes), so only a payload sort or a sort by several columns pays for a wide key.
5. Result index: one 40-byte `Entry` per match (`seq`, `first`, `count`, `aux`, `slot`). RAM rows are referenced by sequence; rows that were only on disk are copied into a side array (their `slot`). No GUI object is created per event.

A page (at most 2,048 events) is materialised on a short worker: RAM entries are looked up by sequence in a fresh view of the history, disk entries come from the side array. The UI receives it through the frame's `Snapshot` (`rows` or `comparison_rows` plus `query[index]`), so the existing row drawing, selection, search and Inspector code is unchanged and the column and Tab order are untouched.

## Bounds and reporting

- Cap: `max_results`, default 200,000 entries (about 8 MB per view), override with `CANEXUS_TRACE_QUERY_RESULTS` (1 to 4,000,000). `QueryResult::memory_bytes` is the retained index plus copied disk rows. `peak_bytes` is the estimated worst case of the scan working set, sampled at its peaks: up to `1.5 * max_results` candidates (56 bytes each, 112 for a payload sort, 184 for several columns), the copied disk rows of those candidates (about 150 bytes each), the Fixed aggregate map (one latest frame per identity, at most 65,536 identities, roughly 15 MB) and the Delta map (up to 262,144 IDs). At the default cap a numeric sort peaks near 17 MB per view and a Fixed table plus its candidates a few tens of MB. Both numbers are shown in the status line as "Search index x MiB (scan peak y)" next to the managed RAM figure. This memory is not charged to the managed RAM budget; it is bounded and visible, not accounted.
- Truncation is explicit: "First N of M matches kept (result limit); narrow the filters to see the rest." `Matching rows` shows M. Nothing is dropped silently.
- Fixed identities beyond 65,536 (or the cap, if lower), and Delta IDs beyond 262,144, are counted in a note on the result.
- Unavailable disk ranges found by the scan are listed with the existing gap labels (REQ-TRACE-050). A RAM entry whose event was released after the query started is reported as "Gap: N matched events (sequence a-b) were released from RAM since the search; refresh."
- A disk read failure other than cancellation is a note; the RAM part of the result is still produced.

## Several sort columns (2026-12-29)

REQ-TRACE-007, [DEV-DEC-151](DECISIONS.md). A click on a header sorts by this column alone, as before. **Shift+click** adds the column as a further one; it orders the rows that are equal in the columns before. Another Shift+click turns it around, a third takes it out again. The same works with Shift+Space on a focused header. With more than one column the headers show their place, for example "2 ▼".

- At most three columns, each once. The capture sequence leaves no equal rows, so nothing can follow it, and Shift+click on another column replaces it.
- Each column has its own direction. Rows equal in all columns keep the capture order, reversed if the first column is descending.
- The search is the same one: in the background, cancelled by the next change, exact also when more rows match than are kept. A page without a search is sorted in the same way.
- The columns are saved with the view (`then` beside `sort` and `descending`). A list that the header could not make is reduced when it is loaded.

Tests: `further_sort_columns_order_the_rows_the_ones_before_leave_equal`, `one_page_sorts_by_several_columns`, `a_further_header_click_adds_turns_and_removes_a_sort_column`, `several_sort_columns_are_saved_and_a_wrong_list_is_reduced`.

## Related frames (2026-12-29)

REQ-TRACE-052, [DEV-DEC-160](DECISIONS.md). A filter judges one frame at a time. That cuts a message of several frames: only the last one carries the name and the signals, and an answer loses its request. **Related frames** in the filter bar of the chronological Trace also lists the other frames that belong to a match:

- all frames of a J1939 message sent with the transport protocol, also of one that ended incomplete;
- the request, the flow control, "response pending" and the answer of a UDS exchange. If all ECUs were asked, a matching answer brings the request but not the answers of the others; a matching request brings all of them;
- an XCP command and its answers, on the CAN IDs of the project ECUs, once their CONNECT was seen. Measured data belongs to no command;
- all SDO frames of an access to a CANopen object: request, segments or blocks, answer or abort. This applies to channels that showed CANopen, for example by heartbeats.

Rows that do not match themselves are muted, and the tooltip of **Refresh search** counts them ("Matches 1–120 of 120 · 100 of them related"). They come back even if another column filter leaves them out. What a Stop rule, the XCP button or clearing the view removes stays out. The option is off at first and saved with the view.

- The search reads the history twice: first to find the messages with a match, then to list them. Both passes use the messages known at the start, and the progress covers both. The result limit counts all rows.
- A live view reads everything again for each update, because a new frame can bring older ones; the shorter update for appended frames does not apply. If a message ends after the search, the search runs again.
- "Matching rows only" in the export writes the related frames as well.
- Bounds: the messages kept for the Trace anyway, 262144 frames for J1939 65536 frames in at most 4096 UDS exchanges, 32768 XCP answers and 4096 SDO accesses per node; the oldest go first. An SDO access ends with the next request or after five seconds of silence. An exchange keeps its first 1023 frames and the last one (before: 63).

Fixed: "Matching rows only" ignored a signal filter and wrote nothing with a Pass rule for a DBC message, because it did not know the DBC of the view. An export with a filter that cannot be applied is now refused with the reason.

Limits: not for messages that a plugin recognizes. An exchange without an answer counts from the moment it is given up (five seconds, or the next request).

Tests: `whole_messages` in `trace_query/tests.rs`, `matching_rows_can_bring_the_rest_of_their_message`, `an_export_refuses_filters_that_cannot_be_applied`, `the_oldest_exchanges_make_room_for_new_ones`, `an_sdo_access_has_all_its_frames`.

## Asynchrony

A control change (any filter text, format, direction, sort, mode, Delta visibility, DBC set when a name is involved) starts a new generation and cancels the running one (`CancelToken`, checked every 4,096 events and inside the segment reader). A result is adopted only if its generation is still the newest; otherwise it is discarded. The toolbar shows "Searching history… n%" from a lock-free progress counter. All work runs on `trace-query` and `trace-query-page` threads; the UI thread only polls channels.

The capture worker answers a probe request with one atomic load per loop pass and, only when a query asked, one clone of the batch handles (O(retained batches), no events copied). It never waits for a query. The test `capture_loop_is_not_blocked_by_a_query_over_a_million_events` scans 1,000,064 events while a stand-in capture loop keeps appending and asserts that the loop kept running and that no pass came near the query duration.

## Live capture semantics

A result is a snapshot as of query start. Events captured later are counted from the sequence distance: "N newer events not included", with a "Refresh search" button. A view refreshes by itself, at most once per second, never sooner than twice the duration of its last scan, never while a search is running and never while frozen (the label says "auto-refreshes every ~1 s"), when it shows the live end (chronological Follow with ascending Sequence) or a Fixed table, so a Fixed table keeps updating counts and cycles. While a refresh runs the previous result and page stay on screen. When the capture stops, the same result stays valid and its pages are read from the stopped archive. A new capture or a cache clear resets every view's query.

Events evicted from RAM while a live result is shown remain in the result index; their rows appear as a labelled gap unless they were copied from disk. Events that were evicted from RAM but are still queued for the disk writer (not yet written) when the disk scan reads them, and have left RAM before the RAM view is taken, are in neither source until the next refresh. The tail rescan narrows this window to the time between the first scan's end and the view request; it cannot close it.

## Freeze

A frozen view keeps the page and result state it had; no new search runs for it and a running one is cancelled. Freezing while a search runs keeps the last finished page and says so ("Frozen while the search was running"); with no finished page the frozen view says that the freeze came before the first search finished. Filter and sort edits on a frozen view are deferred until Resume and the view says so. When a query takes over a view, its sequence-page anchor and unseen-event reference are reset.

## Limits

- Selection, search and export operate on the displayed page of the result, as before.
- The Delta column of a displayed page uses the global delta from the query; the page path still computes it within the page.
- A sort by DBC name resolves names with the DBC set at query start; changing the DBC set restarts the query.
- Scanning 1,000,064 events took about 0.7 s in a debug build on the development host; a 10M-event or multi-GiB spill search is not benchmarked here.
- Native Windows and X11 acceptance runs were not executed for this change. The X11 workflow script now expects the Fixed label "One row per message · counts over the whole retained history".
