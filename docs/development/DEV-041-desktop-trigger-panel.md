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

Frame (channel / ID / optional data+mask / direction), DBC signal from the Signals panel library (compare, rising, falling, crossing), time after start, count-in-window (N matching frames), and one level of AND/OR over 2 to 4 conditions. AND accepts at most one event condition (frame, count, rising/falling/crossing) because two events never coincide (see the engine design); the form reports this instead of building a trigger that can never fire. Re-arm: Once / Every / Holdoff. Pre/post frame counts (each at most 1 000, which also bounds retained snapshot memory). Per-trigger enable/disable.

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

## Review fixes

- **Final status:** the App keeps the last capture's `TriggerLink` (a read-only status handle) after the capture ends, so the status published by the worker's final flush (`post_incomplete` snapshots, last counters) reaches the panel. Test: `the_final_status_reaches_the_panel_after_the_capture_ended`.
- **Slots:** an edit sends one `Replace` command; the host adds the new slot and retires the old one only if the engine accepted the new one. The panel counts the session's engine slots (64) and refuses an add/edit with "restart capture to reclaim slots" instead of consuming the last slot.
- **Buffer budget:** the panel reserves `pre*(pending+1)+post*pending` frames per slot (the engine formula, hidden slots included) against the engine's 262 144 frame budget, shows the usage, and refuses before the engine would. Per-trigger frame counts are limited to 1 000.
- **Bounded worker:** delivered batches queue in a backlog; each worker iteration evaluates at most 64 batches or 2 ms, then moves on to transmit polling. Nothing is dropped unless the backlog exceeds 512 batches (then the oldest are shed, the notice is shown and the engine sees sequence gaps).
- **Time:** the engine epoch is the first fed frame's domain time (no explicit start, so any adapter clock origin works); each iteration with an empty backlog calls `on_time(newest frame domain time + wall time since it was fed)`. Before the first frame of a session the domain clock is unknown, so time triggers wait for it.
- **Shed batches:** `TriggerStatus::batches_shed`/`frames_shed` are persistent counters shown in the panel.
- **Rejected edits:** the panel keeps the previous slot and draft until the engine confirms an edit; on rejection it restores them, shows the engine's reason and removes the orphan slot row.
- **Lost commands:** if the outbox overflows the panel shows "out of sync, restart capture" until the next session.

## Core limitations (documented, `canexus-core` untouched)

- Follow-up: `TriggerEngine::remove` (and replace) in core would free slots and buffer budget.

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
