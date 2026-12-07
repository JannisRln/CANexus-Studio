# DEV-008 design note: Trace export, including live all-history export

Status: implemented preview increment. REQ-TRACE-017 stays Proposed; nothing is promoted. Companion to [DEV-008-global-trace-query.md](DEV-008-global-trace-query.md), whose spill-first scan this export reuses.

## Scopes

The Trace toolbar's Export dialog (per view, `trace_tools.rs`) writes ASC, BLF or CSV through the core interchange writers on the `trace-export` worker (`trace_export.rs`). Scopes, always named in the dialog and the result text:

- Displayed rows of this view (the loaded page of at most 2,048 events).
- Selected rows (inside the loaded page).
- All retained history: RAM plus the disk spill, in capture (sequence) order, independent of the view's sort.

Unchanged from the first export increment: raw source-clock timestamps, clock-domain, discontinuity and backwards-time warnings, a temporary `.canexus-part` file renamed only on success, refusal of destinations inside an ECU project (`canexus.toml` in the directory or an ancestor) unless explicitly overridden, and replacement of an existing file only on request.

## All retained history during a live capture

All retained history used to need a stopped capture. It is now also available while capture runs (`ExportInput::Live`, `trace_export::stream_live`). Capture is not paused, blocked or refused.

1. **Fixed upper bound.** The export asks the capture worker for a RAM view through the same `HistoryProbe` as the whole-history query, reads the newest sequence `B` and drops the view at once. The file covers every retained event with sequence `<= B`, in sequence order. Events captured later are never written, and the result text says so ("events up to sequence B ... newer events are not included").
2. **Disk first, no RAM pinned.** The disk spill is scanned `0..=B` with no RAM batch held. A held batch keeps its memory charge on the capture budget even after the history evicted it, so pinning across a long scan would starve capture.
3. **Short tail.** Batches evicted while the disk scan ran are read by tail scans of the spill (at most two rounds without a view, while more than 8,192 sequences remain), exactly as the query does.
4. **RAM last.** The RAM view is taken once the unscanned tail is small; each batch is dropped as soon as it is written. Events above `B` are skipped, and a guard drops any event whose sequence is not above the last one written, so the disk part, the tail and RAM can never write an event twice.

Test `live_export_under_a_tight_budget_never_pins_ram_and_capture_is_not_refused` repeats the #263 pinning test: a capture under a 16-batch budget keeps evicting for 60 batches while the export waits between its disk and RAM phases; live bytes stay within 6 batches and capture reports zero refused and zero rejected events.

## Gap reporting (never claim completeness)

- **Disk gaps.** Ranges the spill itself reports (quota eviction, queue full, write failure, memory pressure, merged records) are listed with sequence ranges exactly as for a stopped capture.
- **Evicted and not on disk.** Between the last event read from disk (or the start, without a disk history) and the oldest event in the RAM view lies the range that was evicted from RAM and not (yet) on the spill. It is reported as "Not retained: sequence a-b was evicted from RAM and is not on disk (not yet written or no disk history)", minus any range a disk gap already names. Sequence ranges are inclusive; the event count of such a range is not claimed. The check assumes the capture numbers its events densely from 0; a source that skips sequence numbers can make a range over-report, never under-report.
- **Spill disabled.** Only RAM is exported and the text says "Disk history is off: only RAM was exported; older events not retained" (the last clause only when a range really is missing).
- **Unreadable spill.** A disk read failure other than cancellation is noted in the result; the RAM part is still written.
- **ASC.** The same statements are appended as `//` comment lines at the end of the file (bound, disk state, up to 16 gap and range lines). BLF and CSV have no comment mechanism, so their gaps appear in the result text only.
- **Everything evicted.** If capture evicts every event at or below `B` before the RAM view is taken and nothing is on disk, the file has zero frames and names `0..=B` as not retained (test `live_export_that_loses_its_whole_window_to_eviction_says_so`).

## View filters: "matching rows only" versus "all events"

For the all-history scope the dialog offers a checkbox (default off = all events). When ticked, the view's current filters are evaluated per event as chronological rows, the same `TraceFilters::matches` the whole-history query uses, with the view's time origins and DBC set. The result says "Only events matching the view's filters were written (N of M events scanned)" and the ASC file carries the same comment. Fixed mode aggregates messages (count and cycle filters need aggregates), so the checkbox is disabled there; use Displayed rows for a Fixed view. A filter that fails to parse blocks the export with the parse error. The scope wording of REQ-TRACE-017 (view versus all data) is kept in the radio labels, the hover text and the result.

## UI and responsiveness

All work runs on the export worker; the UI polls an atomic progress counter and a result channel. Progress counts events scanned (written or filtered out) against an estimate (RAM events at start plus spilled events); Cancel stops the worker at the next check (every 256 events, between spill blocks and while waiting for the capture worker) and removes the temporary file. The new widgets sit inside the export window, behind a `ui.scope`, and add nothing to the Trace panel's cells, Tab order, names or the y<420 split used by the X11/Windows acceptance scripts. The only change outside the export code is one extra `controls` field passed to `trace_tools::FrameInput` in `main.rs`.

## Limits

- A live file is a consistent prefix of the capture, not a snapshot of one instant of RAM: the disk part is read while capture continues.
- The progress total is an estimate; events evicted and spilled during the export can make `done` exceed it slightly.
- A 10M-event or multi-GiB spill export is not benchmarked here.
