# DEV-041 increment — Desktop Trigger panel

**Branch:** `feat/DEV-041-desktop-trigger-panel` · **Scope:** `crates/canexus-studio/src/**` (package `canexus-studio`). `canexus-core` is unchanged. Builds on the headless engine in [DEV-041-trigger-engine.md](DEV-041-trigger-engine.md).

## What it adds

A dockable **Trigger** tab (default layout: Inspector / Diagnostics / Send / Trigger group; the "Show Trigger" / "Hide Trigger" layout buttons manage it).

| Module | Role |
|---|---|
| `trigger_model.rs` | Toolkit-independent form model (`TriggerDraft`) that builds a `TriggerConfig` with `TriggerBuilder` only. No text syntax (open decision). |
| `trigger_host.rs` | Toolkit-independent host of `TriggerEngine`: bounded commands, action dispatch, published `TriggerStatus` snapshot. |
| `trigger_panel.rs` | egui panel: editable list, editor form, bookmarks, notifications, snapshots. |
| `trigger_actions.rs` | Worker-side dispatch of TX effects onto the `TxEngine` and bounded forwarding of logging and script requests. |
| `replay_triggers.rs` | Opt-in trigger host on the offline replay worker (2026-12-14, DEV-DEC-034). |
| `capture.rs` | `TriggerLink` (UI handle, like `TxLink`) and `TriggerRuntime` inside the capture worker. |

### Conditions offered (REQ-TX-011)

Frame (channel / ID / optional data+mask / direction), DBC signal from the Signals panel library (compare, rising, falling, crossing), [measured value](#measured-values-2026-12-29) (the same tests), bus error, time after start, count-in-window (N matching frames), and one level of AND/OR over 2 to 4 conditions. AND accepts at most one event condition (frame, bus error, count, rising/falling/crossing) because two events never coincide (see the engine design); the form reports this instead of building a trigger that can never fire. Re-arm: Once / Every / Holdoff. Pre/post frame counts (each at most 1 000, which also bounds retained snapshot memory). Per-trigger enable/disable.

### Engine hosting

The `TriggerEngine` runs on the capture worker thread, never on the UI thread. It is fed every delivered batch, in capture order, before the Trace page projection and any UI filter: this is the unfiltered observed stream the engine design requires (sequence gaps then reflect real upstream loss). The UI sends `TriggerCommand`s through a bounded queue (64) using `try_send`; a UI-side outbox retries when the queue is full, so the UI never blocks. The worker publishes an immutable `Arc<TriggerStatus>` at most every 20 ms: per-trigger fires, suppressed (Once / holdoff) counts, last firing time, snapshot counters, engine counters, bookmarks, notifications and snapshots.

### Actions (REQ-TX-012)

Dispatched: **Bookmark** (marker list, at most 256; clicking one pages the primary Trace to `AtOrAfter(sequence)`, time-driven firings have no sequence and are not clickable), **Notify** (log of at most 64), **StartTx / StopTx**, **StartLogging / StopLogging** and **Run script** (InvokeScript, below). `undispatched_actions` now only counts future action kinds the host does not know.

#### Trigger-initiated TX (DEV-DEC-016)

The host turns the action into a bounded `Effect` (at most 64 pending; more are dropped and counted). The capture worker applies it in the same loop iteration, after the UI safety flags (so a disarm or Stop all requested by the UI always wins), on the thread that owns the `TxEngine`: no UI round trip, no queueing delay beyond the worker iteration.

- A `TxJobRef` is the **Send row id** (the Send panel is the host that assigns references; ids that do not fit `u32` cannot be referenced). The form picks a row by name.
- **StartTx** uses the engine's own armed check, the same one a manual Start relies on. If the session is **disarmed** the action is refused, counted as `tx_refused_disarmed` and a notification is shown. A trigger never arms transmission, and arming stays per session and unpersisted. A missing, deleted or invalid row is refused (`tx_refused_missing_row`); a start the engine rejects, for example "already running", is `tx_rejected`.
- **StopTx** is always allowed (also while disarmed) and counted as `tx_stopped` or `tx_stop_not_running`.
- Disarm, Stop all and capture stop end trigger-started jobs exactly like manual ones.
- **Row registry.** The worker needs a row's current job, but the Send panel only sends `Start{row, job}` on a click. A bounded `JobRegistry` (`BTreeMap<RowId, RowDefinition>`, at most 64 rows) lives in the `TxLink`. The panel compares its rows with the last published state every frame and once more right after the panels are drawn; on any difference (add, edit, delete, reorder) it bumps an atomic **edit generation** synchronously and publishes with a non-blocking `try_lock` (the old map is dropped after unlocking), retrying every frame until it succeeds. Nothing is built or published while rows are unchanged. The registry stores the generation it published; while `published < edit` it is **stale** and StartTx is refused as `tx_refused_stale` instead of sending an old definition. Deleted rows disappear (refused as missing). Each session starts with an empty registry.
- **Central stop wins.** In one worker pass the safety flags (Stop all, disarm) are applied before trigger effects; if any was handled, StartTx effects of that pass are rejected, so nothing transmits after a central stop request.
- **Once triggers are spent.** A `Once` trigger is spent when it fires, even if its StartTx was refused (not armed, stale, missing row) or its logging request ignored; it needs a re-arm. The form says so.

#### Logging

The recorder lives on the UI side and uses background threads, so the worker forwards `LoggingRequest`s through a bounded queue (8, the oldest requests stay, newer ones are dropped and counted). The App takes them once per frame and applies them to the `RecordingController`; the outcome goes back as `TriggerCommand::LoggingOutcome` and is counted and notified. **Latency: one UI frame** (plus the recorder's own background start). **Frames before the trigger are not recorded retroactively**; the recording starts when the request is applied. StartLogging is ignored with a note if a recording is active or finalizing, no output directory is set, or no live capture or RAM profile is available. StopLogging is ignored if nothing is recording; a stop that arrives while the recorder is still starting is deferred and applied as soon as it is up. Outcomes report that a start or stop was *requested* (`logging_start_requested`, `logging_stop_requested`): the recorder starts and finalizes on background threads and shows its own status. The logging target is the single desktop recorder (`LoggingTargetId(0)`).

#### Run script (2026-12-14, DEV-DEC-034)

The editor offers **Run script** with a choice of the open project's `canexus.toml` script references. `ScriptRegistry` (panel-owned, at most 256 distinct expressions per session) maps an expression to the `ScriptId` carried by the core action; an id stays valid for the session, so a request in flight still names the same script after an edit. The worker forwards requests through a bounded `ScriptQueue` (8; newer requests are dropped and counted). The App takes them once per frame and calls the Script Manager's `start_for_trigger`, which uses **exactly the gates of a manual Run**: the row must be enabled, the launch approved and an absolute interpreter set; live access follows the manager's "use live measurement" choice. A script that is still running is not started again (`AlreadyRunning`). Outcomes (`scripts_started`, `scripts_refused`) go back as `TriggerCommand::ScriptOutcome` and are notified. Latency: one UI frame plus the worker launch. A trigger never approves a launch.

#### Counters and notifications

`TriggerStatus::actions` (`ActionStats`): `tx_started`, `tx_refused_disarmed`, `tx_refused_stale`, `tx_refused_missing_row`, `tx_rejected`, `tx_stopped`, `tx_stop_not_running`, `logging_forwarded`, `logging_start_requested`, `logging_stop_requested`, `logging_ignored`, `scripts_forwarded`, `scripts_started`, `scripts_refused`, `replay_suppressed`, `dropped`, `notes_coalesced`. Every outcome adds a notification; a consecutive identical text of the same trigger is merged (counted in `notes_coalesced`) so a trigger firing on every frame cannot flush the log; the counters stay exact. The panel shows the counters and a warning when starts were refused for lack of arming.

### Snapshots (REQ-TX-013)

The last 16 completed `TriggerSnapshot`s are kept (`Arc`-shared, oldest dropped, drop count shown). The list shows pre/post counts and flags (`pre_history_short`, `pre_byte_limited`, pre/post missing events, `post_incomplete`); a selected snapshot shows the trigger frame and up to 40 pre and 40 post frames. Pending snapshots are completed as incomplete (`flush`) when capture stops. Each trigger collects at most 2 snapshots concurrently; more firings are counted as suppressed snapshots.

## Lifecycle

- Definitions are saved with the open project (next section). Without a project they end with the application. They are not part of the saved layout. Old saved layouts load without the Trigger tab (test `layouts_saved_before_trigger_load_without_it_and_the_trigger_panel_round_trips`).
- Each capture session has its own engine (`TriggerLink::session()` differs per `Capture::start`). When the panel sees a new session it clears the previous status and re-sends every definition. **Restarting capture therefore keeps definitions and resets counters, bookmarks, notifications, snapshots and pre-trigger history.** After capture stops, the last status stays visible until the next session starts.
- **Replay (opt-in, 2026-12-14, DEV-DEC-034).** "Evaluate triggers during replay" (off by default, session-only) lets the open offline recording's worker feed its replayed frames, in replay order, to its own `TriggerHost` behind a regular `TriggerLink` (`TriggerLink::hosted_elsewhere`); a live capture takes precedence. Bookmark, Notify and Run script run; StartTx/StopTx and StartLogging/StopLogging of a replay firing are never run and are counted as `replay_suppressed` with a notification (replay stays virtual, REQ-TX-017/027). The engine clock follows the recording timestamps only (no wall-clock ticks), so time conditions advance with replayed frames, independent of speed, and not while paused. A seek, range change, stop/rewind or loop wrap (a timeline step backwards) restarts evaluation with the same definitions (`TriggerHost::restart_evaluation`): pending snapshots complete as incomplete, Once triggers are armed again and engine counters start over; bookmarks, notifications, snapshots and action counters stay. Bookmarks carry the recording's sequence numbers; paging to them depends on the replay window.

## Saved with the project (2026-12-27)

One file per trigger, `canexus/triggers/<id>.toml` ([DEV-DEC-107](DECISIONS.md)). **Apply trigger**, **Enabled** and **Delete** are unsaved changes of the project; **Save Project** writes them, also during a measurement, and discarding project changes takes them back.

```toml
schema_version = 1
id = "engine-hot"
name = "Engine hot"
enabled = true
combine = "any"            # or "all"; only with several conditions
rearm = "holdoff"          # "once", "every", "holdoff"
holdoff_ms = 500           # only with "holdoff"
pre_frames = 5
post_frames = 5

[[conditions]]             # 1 to 4: "frame", "signal", "value", "bus", "after_start", "count"
kind = "signal"
test = "greater"
value = 110.0
signal = { channel = "powertrain", path = "dbc/truck.dbc", message = "ET1", can_id = 419360256, extended = true, name = "EngCoolantTemp" }

[[actions]]                # "bookmark", "notify", "start_tx", "stop_tx",
kind = "start_tx"          # "start_logging", "stop_logging", "run_script"
widget = "generator-1"     # identity of the generator widget
job = "sequence"           # or "message"
id = "warning"
```

- The file name comes from the name of the trigger when it is created. Renaming the trigger keeps the file.
- Channels, DBC signals, generator rows and sequences, and scripts are named as the project names them. If a channel, DBC message or signal is missing, only that trigger is off; the list says why, and it works again as soon as the name exists. A deleted row or sequence is refused at the start. Applying the form never turns a missing channel into another one.
- **Enabled** is saved. Opening a project sends and records nothing. An enabled trigger works from the next measurement start, also with Start TX and Start logging. Scripts still need their approval in the Script Manager.
- A trigger that sends a row of the Transmit widget, or uses a DBC that the project does not assign to the channel, works in this session only; the list says why. If it was saved before, the project keeps that version.
- Changes from outside, for example a reload or a merge, reach the list. A project has at most 32 triggers. A file that is not a valid trigger is reported when the project opens, like every other project file.

## Bus errors (2026-12-27)

The condition **Bus error** fires on an error frame or when a CAN controller enters a state: error warning, error passive, bus-off, or error active again. It applies to one channel or to every channel, and can require a number of events within a time, for example 100 error frames in one second. In the project file:

```toml
[[conditions]]
kind = "bus"
event = "error_frame"   # error_active, error_warning, error_passive, bus_off
channel = "Drive"       # every channel if absent
count = 100             # 1 if absent
window_ms = 1000        # only with a count above 1
```

- It works on a bus where no frame arrives at all, for example if no other node acknowledges.
- Bookmarks and snapshots name the event, for example `Error frame (ACK error)`. A bookmark of a bus error does not jump into Trace, because it belongs to no frame.
- Vector adapters report error frames and states. PCAN adapters report error frames only. The virtual channels have no bus errors.
- The worker evaluates a bus event after the frames that arrived before it. At most 4096 events wait; events beyond that, and those shed with the backlog, are counted and shown.
- In a replay (2026-12-28) the condition fires on the recorded error frames and states, also after the last message. Their time must be comparable with the messages: by the clock of the device or the saved calibration of an MDF4 recording; other events are left out. An open recording keeps its last 4096 bus events, earlier ones do not fire. After a seek only later events count.

## Measured values (2026-12-29)

The condition **Measured value** tests an ECU variable, a CANopen value, a [computed signal](DEV-044-computed-signals.md), also one of a script, or a DBC signal. **Choose signal…** opens the picker of the plots. In the project file:

```toml
[[conditions]]
kind = "value"
test = "rising"         # as for "signal"
value = 30.0
signal = { kind = "xcp", ecu = "demo_ecu", signal = "engine.throttle_pct" }
# or { kind = "computed", id = "battery-power" }, "canopen", "dbc"
```

- No widget has to show the signal. ECU variables of a trigger that is on, also those behind a computed signal, are measured like shown ones; the list of the measured signals names the trigger as the reason. A trigger that is off measures nothing.
- The trigger uses the values of the signal store, so it sees what plots and value displays show ([DEV-DEC-148](DECISIONS.md)). Every value counts once, in the order of its time.
- During a measurement the values arrive a little after the frames that carried them: ECU variables and computed signals usually within a tenth of a second. The bookmark has the time of the value and leads to its frame; the snapshot begins at the newest frame when the trigger fires. The condition **Signal (DBC)** is evaluated with the frame itself and stays the better choice where every frame counts.
- In a replay the values are put between the frames by their time. The same recording gives the same firings at every speed.
- If a signal is no longer measured, for example because the ECU does not answer, `Compare` is false, and the next value is no edge.
- If a signal is missing in the project, only that trigger is off; the list says why.
- At most 16,384 values wait for the triggers. Lost ones are counted and shown.
- The **Wait for** step of a send sequence still offers only frames and DBC signals.

## Review fixes

- **Final status:** the App keeps the last capture's `TriggerLink` (a read-only status handle) after the capture ends, so the status published by the worker's final flush (`post_incomplete` snapshots, last counters) reaches the panel. Test: `the_final_status_reaches_the_panel_after_the_capture_ended`.
- **Slots:** an edit sends one `Replace` command, which the host applies as one atomic `TriggerEngine::replace` (2026-12-14; previously add-then-hide). Delete calls `TriggerEngine::remove`. Both free the engine slot and buffer share within the session; no capture restart is needed. The panel counts the definitions' slots against the engine's 64.
- **Buffer budget:** the panel counts `pre*(pending+1)+post*pending` frames per definition (the engine formula) against the engine's 262 144 frame budget, shows the usage, and refuses before the engine would. Per-trigger frame counts are limited to 1 000; 32 definitions at that size (160 000 frames) always fit, so the engine never refuses the panel for slots or buffers (test `edits_and_deletions_never_exhaust_the_engine_budget`).
- **Bounded worker:** delivered batches queue in a backlog; each worker iteration evaluates at most 64 batches or 2 ms, then moves on to transmit polling. Nothing is dropped unless the backlog exceeds 512 batches (then the oldest are shed, the notice is shown and the engine sees sequence gaps).
- **Time:** the engine epoch is the first fed frame's domain time (no explicit start, so any adapter clock origin works); each iteration with an empty backlog calls `on_time(newest frame domain time + wall time since it was fed)`. Before the first frame of a session the domain clock is unknown, so time triggers wait for it.
- **Shed batches:** `TriggerStatus::batches_shed`/`frames_shed` are persistent counters shown in the panel.
- **Rejected edits:** the panel keeps the previous slot and draft until the engine confirms an edit; on rejection it restores them, shows the engine's reason and removes the orphan slot row.
- **Lost commands:** if the outbox overflows the panel shows "out of sync, restart capture" until the next session.

## Core limitations

- Resolved 2026-12-14: `TriggerEngine::remove` and atomic `TriggerEngine::replace` free the slot and buffer budget immediately; snapshots the retired trigger was collecting complete as `post_incomplete`. An edit still runs under a new engine identifier and resets that trigger's counters and history. Tests: core `trigger_lifecycle` (6), host `removals_and_edits_free_engine_slots_within_one_session`, `removing_a_collecting_trigger_publishes_its_incomplete_snapshot`, `an_accepted_replacement_keeps_the_disabled_state_and_order`.
- Time conditions use the capture clock domain (virtual-capture ticks); there is no wall-clock `on_time` call, so time-only triggers evaluate when frames arrive.
- Missing-event counts remain the sequence-gap heuristic of the engine.
- Bookmarks page the Trace to the bookmarked sequence; the vertical scroll position inside the page is not repositioned (same as the Older/Newer page buttons).
- Bus errors during a replay: see [Bus errors](#bus-errors-2026-12-27).

## Verification

Headless tests: `trigger_model` (form validation, bounds, AND rule), `trigger_host` (dispatch, effects bound, outcome counters, Once/Holdoff, disabled, snapshots/flags, bounds), `trigger_actions` (disarmed refusal, armed start, ungated stop, missing row, logging bound), capture worker tests for trigger actions (disarmed refusal sends nothing, armed start shows Tx frames, StopTx stops, disarm stops a trigger-started job, missing row, StartLogging starts a recording in a temp dir), `trigger_panel` (outbox, session re-sync), `capture` worker tests (frame trigger fires on the virtual stream through the worker with bookmark, notify and snapshots; Once/Holdoff visible in status; disabled does not fire; capture restart resets counts and keeps definitions; capture stop flushes `post_incomplete`), layout compatibility, and Trace paging from a bookmark.

| Requirement | Status |
|---|---|
| REQ-TX-011 | UI for frame, signal, measured value, bus error, time, count, AND/OR; no text syntax; bus errors not yet checked with a real adapter |
| REQ-TX-012 | partial: Bookmark, Notify, StartTx/StopTx (armed sessions only), StartLogging/StopLogging and Run script (Script Manager gates) dispatched; opt-in replay evaluation (TX/logging suppressed). No native GUI evidence for the script and replay increments yet |
| REQ-TX-013 | partial: snapshots with flags shown, bounded |

Requirement statuses are unchanged.
