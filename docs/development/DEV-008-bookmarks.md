# Trace bookmarks (DEV-008, REQ-TRACE-020)

Scope: partial DEV-008 / REQ-TRACE-020. REQ-TRACE-020 stays **Proposed**; no requirement or task status changes. Bookmarks only; annotations beyond a short note and cross-panel jump-to-time are not part of this increment.

## Behaviour

| Item | Implementation |
|---|---|
| Create / remove | Row context menu ("Bookmark row (Ctrl+B)" / "Remove bookmark (Ctrl+B)", last item, so earlier items keep their position), Inspector button (same label, below the frame details), and Ctrl+B on the selected row of the Trace view under the pointer. Ctrl+B toggles. Without a selected row it says so in the notice line. |
| Stored data | Event source and sequence, raw clock ticks, clock domain, tick resolution, CAN ID (and extended flag), the time since the first frame of the domain when the Trace could tell (display hint only), and a note of at most 80 characters (control characters removed). At most 500 bookmarks per session or recording; the add beyond that is refused with a message. Duplicates (same source and sequence) are not stored twice. |
| List | A "Bookmarks (N)" menu button at the end of each Trace toolbar (the existing Trace tools area). **It is drawn only while at least one bookmark exists**, so a default workspace has the same Tab stops, panel count and names as before. Each entry shows time, CAN ID and note with Jump, Edit note and Delete. The Comparison view's button is named "Comparison Bookmarks". The tooltip states whether the list is session-only or saved per recording. |
| Jump | Same mechanism as trigger jumps (`show_sequence`, now `show_sequence_in(panel, sequence)`): page anchor `AtOrAfter(sequence)`, Follow off for that view only, that view's frozen snapshot released. The other view is untouched. The disk spill pager serves sequences below the RAM window. |
| Evicted | Resolved by the pure `resolve()`: in the RAM window, else on the spill (oldest spill sequence), else "Bookmarked event no longer retained." and nothing moves. For a replayed recording a sequence outside the sliding replay window says "outside the current replay window; seek to its time first." (the file still holds it). |
| Marker | A small filled circle painted at the right edge of the Sequence cell. Nothing is added to the cell text, the accessible name, the copied row text, the column order or the widget tree, so the X11 and UIA fixtures see identical rows. |
| Export | "Export CSV" in the Bookmarks list (absolute path, optional "Replace"). Columns `sequence,time,can_id,clock_domain,ticks,note`; CRLF; fields quoted; a leading `= + - @` is neutralised with an apostrophe. It runs on a worker thread and reuses the Trace export destination rules (`trace_export::check_destination`: absolute path, refuses ECU project directories, temporary file then atomic `publish`). It is not an ASC/BLF/CSV frame export: bookmarks are not frames, so they do not go through the frame writers. |

## Persistence (user-local, never in an ECU project)

* Recording bookmarks: `trace-bookmarks.json` in the per-user state directory (`workspace_layout::state_dir`, next to `workspace-layout.json`). It is a separate file so the workspace-layout schema (`deny_unknown_fields`) is untouched. Each entry is keyed by file identity: canonical path, size and modification time. A file with the same path but another size or time is a different file: its old bookmarks are discarded rather than shown against wrong rows. At most 32 recordings are remembered (oldest dropped), file size is capped at 2 MiB, loaded bookmarks are re-validated (zero resolution dropped, notes cut, duplicates merged, caps enforced).
* Writes happen on a background thread with temp file plus rename and a ticket so an older save never lands after a newer one. A save failure is silent and only loses that change; an unreadable file is moved aside to `trace-bookmarks.json.bad` and reported once, never silently overwritten.
* Live capture bookmarks live in memory only and are cleared when a new capture starts or the source changes; the tooltip says so. Smoke and preview runs have no layout path and therefore no bookmark file.
* The identity is read with one `stat` when the user presses Open. Imported ASC/BLF/MDF4 files replay from a temporary PCAPNG and are treated as session-only (their bookmarks are not saved), because the temporary file is not the user's file.

## Code

`examples/craft-desktop/src/trace_bookmarks.rs` holds the model, persistence, CSV and egui hooks. Hooks elsewhere: `main.rs` (shared handle in `Trace`, toolbar call, Ctrl+B call, marker, context item, Inspector button, scope switch on source change and capture start, `apply_bookmark_requests`, `show_sequence_in`, one linking and loading block in `App::new`), `recording_ui.rs` (`offline_identity`), `trace_export.rs` (`publish` made `pub(crate)`), `trace_tools.rs` (`is_active` made `pub(crate)`).

## Verification

See the delivery report for the commands actually run and their results. Pure unit tests in `trace_bookmarks.rs` cover add/remove/dedupe/cap, notes, jump resolution (RAM, spill, evicted, replay window), persistence round-trip in memory and on disk, bad and oversized files, key mismatch for another file, size or mtime, session reset, bounded recording memory, CSV quoting and formula guard, and the export destination checks. `main.rs` has a test that a bookmark jump pages only the requested view and leaves an evicted target alone.

## Open items

* No native X11/UIA step exercises bookmarking itself (creating, jumping, marker). Existing fixtures were only checked for unchanged behaviour; a new acceptance phase is still needed, ideally with `CANEXUS_TEST_RETENTION_BATCHES` to cover "no longer retained".
* Replay sequences are per replay session; after a seek the window restarts, so bookmarks of a recording rely on the player emitting the same sequence for the same frame. This has not been verified for seek or range playback.
* Time in the list is relative to the first frame (or raw clock time marked `~`); it does not follow the view's Absolute/Delta mode.
* Bookmarks do not yet jump the Plot cursor or other panels (cross-panel jump-to-time of REQ-TRACE-020).
* Bookmarks of imported (converted) logs are session-only.
* Whole-history query views: a jump sets the page anchor like trigger jumps do; behaviour with an active query was not separately checked.
