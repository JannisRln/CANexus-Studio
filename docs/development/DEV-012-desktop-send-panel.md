# DEV-012 — Desktop Send panel (increment 2)

**Branch:** `feat/DEV-012-desktop-send-panel` · **Scope:** `examples/craft-desktop` only; virtual targets only (REQ-TX-017). No core, CLI, script binding or real hardware path.

## Authorization (OPEN decision, strictest behaviour)

TX authorization defaults are an open decision (`10-transmission-trigger-replay.md`). The panel implements the strictest reading:

- Nothing is sent until the user ticks **Arm transmission**. Arming belongs to one capture session: it is not persisted, it is cleared when the capture stops or restarts, and nothing starts on load, layout restore or project open.
- The engine enforces this independently of the UI. `TxCommand::Start` while disarmed is refused before the scheduler sees it (the row shows "Transmission is not armed"). Disarming stops every job. After the capture ends the engine is disposed and cannot be re-armed.
- Only virtual channels 0 and 1 are registered with the core scheduler (`TargetKind::Virtual`), so physical hardware is unreachable from this panel.
- **Stop all** is always visible next to the arm toggle.

## Design

- `send_engine.rs` (toolkit independent): wraps `TxScheduler`; owns arming, row-to-job mapping, an outbox of polled but not yet executed requests, per-row counters and a bounded event log (64 entries; 256 row statuses). Time is passed in, so it is unit tested with virtual time. Stop/Stop all/dispose call `drain_cancelled()` and purge the outbox, so cancelled requests are never executed.
- `capture.rs`: the virtual capture worker polls the engine on its own clock (`Instant`), at most every 10 ms and at the next job due time. Emissions become `Direction::Tx` observations built through `VirtualCanAdapter` and submitted to the same ingest as the fixture traffic, so Trace, the recorder tap and the signal store see them. The request is confirmed (`TimestampOrigin::Synthetic`) only after the submit succeeded; a refused submit fails the request. Fixture traffic and Tx share one sequence counter and a monotonic millisecond tick. The UI talks to the worker through a bounded `sync_channel(64)` (`try_send`, never blocks) and reads a published `TxStatus` snapshot (at most every 20 ms). On every worker exit path `TxRuntime::drop` disposes all jobs (`AdapterDisconnected`) and publishes the final status; dropping `Capture` (app close) stops the worker.
- `send_model.rs`: row model and validation (hex ID with standard/extended range, hex payload, Classic 0..=8 bytes, FD DLC lengths, BRS only with FD, period/delay/repetition bounds, at most 64 rows and 64 bytes). DBC rows compute a preview with the core encoder (`encode_frame`), per-signal raw value, value-table label, declared range warning, encode error, and a decode round trip that flags overlap/endianness problems.
- `send_panel.rs`: the dockable **Send** tab (right-hand group with Inspector and Diagnostics): frame list (add, duplicate, delete), one-shot or cyclic (period, initial delay, repetitions; 0 = unlimited), Send/Start/Stop per row, active job list with frame counts, late/missed/failed counters, totals, and a TX event log whose entries say whether the time is a request time, a confirmation (with origin) or a report. Older layout files without `send` still load; the panel can be shown from the layout buttons.
- DBC signal editor: pick a message from the loaded DBC library, edit physical (or raw) values; signals not selected by the multiplexor value are hidden. Cyclic DBC rows run as `SignalDriven` jobs: edits re-encode in place via `update_signal`. The core cannot remove a signal from a job, so a change of the multiplexor selection (different active signal set) restarts the job with zero initial delay; counters are kept.
- Trace: transmitted observations show `CAN n Tx` in the Channel column; the Inspector explains that a Tx timestamp is the adapter's synthetic observation time, not a bus measurement. A separate Direction column was not added to avoid changing saved column layouts.

## Traceability

| Requirement | Coverage | Tests |
|---|---|---|
| REQ-TX-001 | one-shot, cyclic and signal-driven from the GUI (sequence and trigger jobs not exposed) | `send_engine::tests::*`, `capture::tests::armed_one_shot_*` |
| REQ-TX-002 | frame list with channel, ID, ext, CAN/FD/BRS, DLC/data, enable, name | `send_model::tests::literal_rows_*`, `fd_brs_and_dlc_consistency`, `invalid_hex_*` |
| REQ-TX-003 | interval, initial delay, repetitions, status (no start/stop conditions) | `cyclic_job_honours_delay_period_and_repetitions_in_virtual_time`, `schedule_validates_*` |
| REQ-TX-005 | physical/raw edit, payload preview, range/DLC/round-trip checks | `dbc_preview_matches_the_core_encoder_*`, `multiplexor_selection_*` |
| REQ-TX-007 | active jobs visible, central Stop all | `stop_all_cancels_*`, `stop_all_command_ends_cyclic_traffic` |
| REQ-TX-008/009 | no implicit start; dispose on capture stop and app close | `nothing_is_queued_until_the_user_arms`, `disarmed_capture_sends_nothing_*`, `capture_stop_disposes_*`, `dropping_the_capture_*`, `app_starts_disarmed_*` |
| REQ-TX-010 | Tx rows in Trace; request/confirmation kinds in the TX log | `trace_marks_transmitted_frames_*`, `armed_one_shot_emits_exactly_one_frame_and_completes` |
| REQ-TX-017 | virtual channels only | `unknown_channels_and_double_starts_are_refused` |

Requirement statuses are unchanged.

## Review follow-ups

- Disarm and Stop all are atomic flags on the link that the worker checks every loop, so a full command queue cannot lose them; queued Start commands are discarded when a flag is seen. Row Stop still uses the queue, so Delete keeps the row until its Stop was queued.
- A multiplexor restart keeps the cyclic phase (next due time) and only the remaining repetitions. The active job list shows time remaining until the next slot, as of the last published snapshot.
- Stop on a row whose job already completed withdraws its final queued request.
- "Confirmed" means the observation was accepted into ingest. It does not guarantee retention in the Trace, which is bounded and evicts old rows.
- While cyclic traffic is active the worker publishes the Trace snapshot about every 20 ms (instead of every 75 ms); this costs one bounded page projection per publish and is accepted for the preview.

## Send list file (REQ-TX-002 Proposed; statuses unchanged)

The **Save list** / **Load list** buttons (with a path field above the rows) write and read one standalone file; `canexus.toml` is not involved. `send_list_file.rs` is toolkit independent. The file is written and read with the `toml` crate (already in the workspace through `canexus-project`; the desktop uses it with `parse`, `display`, `serde`). Output uses `[[row]]`, `[[sequence]]`, `[[sequence.step]]` with fixed key order. Hand-edited files may use any standard TOML form (inline tables, inline arrays of tables); values must be strings, integers or booleans. A syntax error in the document as a whole is fatal (nothing is loaded); semantic problems are reported per entry.

```toml
format = "canexus-send-list"
version = 1

[[row]]
name = "Heartbeat"      # unique, 1..64 chars; referenced by sequences
enabled = true
channel = 0             # virtual channel index
id = "123"              # hex text as typed
ext = false
fd = false
brs = false
remote = false          # always false; true is rejected (no remote frames)
dlc = 2                 # derived, checked on load
data = "00 00"
mode = "one-shot"       # or "cyclic"
period_ms = 100
delay_ms = 0
repetitions = 0

[[sequence]]
name = "Start-up"

[[sequence.step]]       # kind: send | wait | wait_for | goto | stop
kind = "send"
row = "Heartbeat"       # or an inline frame: name, channel, id, ext, fd, brs, remote, dlc, data
```

- `wait`: `ms`. `goto`: `target` (one-based step number), `count`. `wait_for`: `timeout_ms`, `on_timeout` (`fail`, `continue`, `goto` with `timeout_target` one-based and `timeout_retries`) and `condition = "frame"` (`channel` optional, `id`, `ext`, `data`, `mask`, `direction` = `rx`/`any`/`tx`) or `condition = "signal"` (`signal`, `channel`, `test`, `op`, `value`). Signal conditions are stored by name only; the DBC message is not saved, so after loading it must be chosen again. After-start and count conditions are not offered for waits and are not saved.
- DBC-bound rows are stored as the literal frame they currently encode (ID, format, payload); the signal binding is not saved.
- Output is deterministic: list order, fixed key order, no timestamps. The file never contains arming; **loading never starts a job or sequence and never changes arming** (DEV-DEC-016).
- Load replaces the whole list and refuses with "Stop all first" while any job or sequence runs. Row and sequence ids are reallocated; sequences reference rows by name. Trigger TX actions that pointed at replaced rows are reported by the trigger form as before.
- Diagnostics: one bad row or sequence (wrong value type, bad hex, remote flag, DLC mismatch, duplicate row name, unknown row reference, bad step, over the 64 row / 16 sequence / 64 step bounds) is reported in the panel message and skipped; the others load. If nothing valid remains the current list is kept. Unknown keys are ignored with a diagnostic. A `version` above 1 is refused; so is a wrong or missing `format`.
- Bounds: files up to 4 MiB (read with a hard cap), lines up to 4096 bytes, strings up to 256 characters. Save refuses duplicate or empty row names, invalid rows and sequences with dangling row references, naming the entry.
- Overwrite safety: Save writes a temporary file in the target directory and renames it. An existing file is replaced only if it is itself a readable send list of an understood version; any other existing file (foreign, unreadable, newer) is left untouched and the user is asked to choose a new path.
- I/O is synchronous on the UI thread: the data is a few KiB and the read/write is hard-capped at 4 MiB.
- Tests: `send_list_file::tests::*` (round trip with every step type, deterministic bytes, partial-bad diagnostics, newer-version and oversize refusal, overwrite safety) and `send_panel::tests::list_files_round_trip_*`, `load_is_refused_while_jobs_or_sequences_run`, `load_with_only_bad_entries_*` (arming never restored).

## Known limits and follow-ups

- The frame list is session state; it is persisted only on request through the standalone send list file below (layout files and `canexus.toml` are unchanged).
- Timing is host-loop timing (about 10 ms wake granularity, 5 ms late tolerance); no jitter budget (open decision).
- Sequence jobs, trigger-initiated jobs, replay to a virtual channel, CLI/script bindings, authorization policy configuration and physical adapters remain future work.
- A failed or full ingest budget fails the request instead of retrying.
