# DEV-041 increment — Desktop Trigger panel

**Branch:** `feat/DEV-041-desktop-trigger-panel` · **Scope:** `examples/craft-desktop/src/**` (package `canexus-studio`). `canexus-core` is unchanged. Builds on the headless engine in [DEV-041-trigger-engine.md](DEV-041-trigger-engine.md).

## What it adds

A dockable **Trigger** tab (default layout: Inspector / Diagnostics / Send / Trigger group; the "Show Trigger" / "Hide Trigger" layout buttons manage it).

| Module | Role |
|---|---|
| `trigger_model.rs` | Toolkit-independent form model (`TriggerDraft`) that builds a `TriggerConfig` with `TriggerBuilder` only. No text syntax (open decision). |
| `trigger_host.rs` | Toolkit-independent host of `TriggerEngine`: bounded commands, action dispatch, published `TriggerStatus` snapshot. |
| `trigger_panel.rs` | egui panel: editable list, editor form, bookmarks, notifications, snapshots. |
| `capture.rs` | `TriggerLink` (UI handle, like `TxLink`) and `TriggerRuntime` inside the capture worker. |

### Conditions offered (REQ-TX-011)

Frame (channel / ID / optional data+mask / direction), DBC signal from the Signals panel library (compare, rising, falling, crossing), time after start, count-in-window (N matching frames), and one level of AND/OR over 2 to 4 conditions. AND accepts at most one event condition (frame, count, rising/falling/crossing) because two events never coincide (see the engine design); the form reports this instead of building a trigger that can never fire. Re-arm: Once / Every / Holdoff. Pre/post frame counts (each at most 2 000, which also bounds retained snapshot memory). Per-trigger enable/disable.

### Engine hosting

The `TriggerEngine` runs on the capture worker thread, never on the UI thread. It is fed every delivered batch, in capture order, before the Trace page projection and any UI filter: this is the unfiltered observed stream the engine design requires (sequence gaps then reflect real upstream loss). The UI sends `TriggerCommand`s through a bounded queue (64) using `try_send`; a UI-side outbox retries when the queue is full, so the UI never blocks. The worker publishes an immutable `Arc<TriggerStatus>` at most every 20 ms: per-trigger fires, suppressed (Once / holdoff) counts, last firing time, snapshot counters, engine counters, bookmarks, notifications and snapshots.

### Actions (REQ-TX-012)

Dispatched: **Bookmark** (marker list, at most 256; clicking one pages the primary Trace to `AtOrAfter(sequence)`, time-driven firings have no sequence and are not clickable) and **Notify** (log of at most 64). **Not available in this increment:** StartTx, StopTx, StartLogging, StopLogging, InvokeScript. The form does not offer them; if one ever reaches the host it is counted in `undispatched_actions` and shown, and never executed. Triggers never transmit.

### Snapshots (REQ-TX-013)

The last 16 completed `TriggerSnapshot`s are kept (`Arc`-shared, oldest dropped, drop count shown). The list shows pre/post counts and flags (`pre_history_short`, `pre_byte_limited`, pre/post missing events, `post_incomplete`); a selected snapshot shows the trigger frame and up to 40 pre and 40 post frames. Pending snapshots are completed as incomplete (`flush`) when capture stops. Each trigger collects at most 2 snapshots concurrently; more firings are counted as suppressed snapshots.

## Lifecycle

- Definitions are **session-only**: kept in the panel, not persisted, not part of the saved layout. Old saved layouts load without the Trigger tab (test `layouts_saved_before_trigger_load_without_it_and_the_trigger_panel_round_trips`).
- Each capture session has its own engine (`TriggerLink::session()` differs per `Capture::start`). When the panel sees a new session it clears the previous status and re-sends every definition. **Restarting capture therefore keeps definitions and resets counters, bookmarks, notifications, snapshots and pre-trigger history.** After capture stops, the last status stays visible until the next session starts.
- Triggers do not apply during offline replay (the engine is hosted by the live capture worker only).

## Core limitations (documented, `canexus-core` untouched)

- The engine has no remove or replace operation. Delete and edit disable the old engine slot and hide it, and an edit adds a new slot (resetting that trigger's counters and history). Slots are freed only by restarting capture; the 64 slot limit surfaces as a row error ("restart capture").
- Time conditions use the capture clock domain (virtual-capture ticks); there is no wall-clock `on_time` call, so time-only triggers evaluate when frames arrive.
- Missing-event counts remain the sequence-gap heuristic of the engine.
- Bookmarks page the Trace to the bookmarked sequence; the vertical scroll position inside the page is not repositioned (same as the Older/Newer page buttons).
- Bus-error conditions stay unsupported (no error events in the event model).

## Verification

Headless tests: `trigger_model` (form validation, bounds, AND rule), `trigger_host` (dispatch, Once/Holdoff, disabled, snapshots/flags, bounds, no TX dispatch), `trigger_panel` (outbox, session re-sync), `capture` worker tests (frame trigger fires on the virtual stream through the worker with bookmark, notify and snapshots; Once/Holdoff visible in status; disabled does not fire; capture restart resets counts and keeps definitions; capture stop flushes `post_incomplete`), layout compatibility, and Trace paging from a bookmark.

| Requirement | Status |
|---|---|
| REQ-TX-011 | partial: UI for frame, signal, time, count, AND/OR; no text syntax, no bus error |
| REQ-TX-012 | partial: Bookmark and Notify dispatched; other actions not available |
| REQ-TX-013 | partial: snapshots with flags shown, bounded |

Requirement statuses are unchanged.
