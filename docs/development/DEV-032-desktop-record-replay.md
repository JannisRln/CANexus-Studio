# DEV-032 increment — recording and offline replay in the egui desktop

Status: partial increment on `feat/DEV-032-desktop-record-replay` (base 94ced28). No STATUS/BACKLOG,
requirement-status, core or Cargo change. Vertical slice: virtual capture, rolling PCAPNG recorder,
reader/replay engine, Trace panels.

## Design

- **Recording** (`recording_controller.rs`). `RecordingTap` is the only link between the capture worker and
  the recorder. The worker clones each delivered `SharedBatch` into the core `RollingRecorder` bounded queue
  (`try_submit`, no disk I/O) before appending it to the RAM history; the history path is unchanged. A full
  queue, write error or upstream loss fences the recorder (sticky); the capture keeps running and the RAM Trace is
  not affected. Upstream loss (ingest rejections + receiver drops) is reported to the recorder
  (`report_upstream_loss`). Stop fences the tap, then a finalizer thread drains (10 s bound) and publishes
  `recording.complete`; the UI thread never waits. Each run writes into a new `recording-<unix>-<n>` subdirectory
  of the chosen base directory (text field, default `<OS temp>/canexus-recordings`, never a project directory);
  existing runs are never overwritten. Defaults: 32 MiB or 10 min per segment, 64 queued batches.
  Tick 0 of the synthetic millisecond clock is anchored to the wall clock when the capture starts.
- **Offline source** (`offline_source.rs`). `OpenJob` indexes a `.pcapng` or segment directory on a background
  thread (cancellable, byte progress via a counting reader). Incomplete recordings open with explicit warnings
  (missing marker/segments, `.partial` segment, truncated segment/file, count mismatches, invalid packets).
- **Replay/paging design.** A worker thread owns a sans-IO `ReplayEngine` and samples a monotonic clock about every
  16 ms (not per UI frame, so no file I/O or seek runs on the UI thread). Each poll emits at most 512 frames
  (also at 100x and "Max"). Emitted frames fill a window of the latest 8192 frames; Trace panels page that window
  (<= `ROW_LIMIT` = 2048 rows per page) through the live `Snapshot` type, so row projection, filters, sorting,
  Fixed/Chronological modes and the comparison Trace work unchanged. A seek clears the window and restarts at the
  target time; the whole file is reachable through the seek slider with constant memory. Snapshots are published
  at most every 30 ms.
- **UI** (`recording_ui.rs`, minimal `main.rs` hooks). Row with output directory, "Record…"/"Stop recording",
  recording path, "Open recording…" with progress and Cancel; replay bar with Play/Pause/Replay, speed 0.1x..100x and
  Max, seek slider, `position / duration`, frames emitted, Close; status line with recording state, frames, bytes,
  segments, lost and error text. While an offline source is open it replaces the live snapshot in all Trace panels;
  live capture continues underneath and returns on Close. With no recording or offline source, capture is unchanged.
  A second row adds range and loop controls (REQ-TX-016, Proposed): a Loop checkbox, range start/end inputs in seconds
  relative to the recording start with "Set start/end from position", Apply range and Clear range, and a summary of
  the active range and completed loop iterations. Commands travel over the worker command channel; typed engine
  errors (`InvalidRange`, `RangeOutOfBounds`, `LoopNeedsBounds`) appear as readable messages while the previous range
  stays active. Replayed frames keep their source timestamps. Accessible names: "Replay Loop", "Replay range start
  seconds", "Replay range end seconds", "Replay set range start from position", "Replay set range end from position",
  "Replay apply range", "Replay clear range".

  Replay is virtual only; nothing is transmitted.

## Traceability

| Requirement | Implementation | Tests |
|---|---|---|
| REQ-LOG-006 | `RecordingTap`, independent of `TraceHistory` | `recorded_virtual_frames_reopen_identically...` (RAM rows unaffected), `unwritable_directory...`, `recorder_failure_mid_run...` |
| REQ-LOG-001/003/005 | Rolling PCAPNG writer, completion marker, reader | reopen test (identical frames/order/timestamps, complete set, >= 2 segments) |
| REQ-TRACE-046/047/048 | Index, seek, speed, pause, bounded pages | `replay_controller_state_transitions`, `paging_and_window_stay_bounded`, `worker_session_plays_seeks_and_closes` |
| REQ-ARCH-013 | Non-blocking tap, background index/replay/finalize | failure tests keep capture running |
| Explicit failure | Warnings and error text | `missing_marker_and_segments...`, `truncated_file_shows_partial_data...`, `bad_input_fails_explicitly...`, `recording_requires_a_running_capture...` |

## Limitations

- Only the virtual capture is recordable (fixed source 1, channels 0/1, no recording filter UI, no rollover settings UI).
- Paging reaches the latest 8192 replayed frames; older data needs a seek. Sequence anchors assume increasing
  sequences within a replay (foreign files use reader ordinals).
- `.partial` segments are listed but not replayed; no persisted index; no 10M-event timing or process-memory evidence.
- The recorder queue retains shared capture batches; under a saturated writer the recording fails (explicitly) rather
  than slowing capture, but retained batches count against the capture RAM budget.
- Closing the app mid-recording abandons the run (no marker); reopening shows the missing marker.
- Windows CI not yet confirmed; no GUI screenshot/interactive run was performed (headless tests only).
