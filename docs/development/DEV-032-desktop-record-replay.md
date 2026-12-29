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
  `recording.complete`; the UI thread never waits. Each run writes into a new `recording-<YYYYMMDD-HHMMSS>-<n>`
  subdirectory, named by the local start time of the recording, of the chosen base directory (text field, default `<OS temp>/canexus-recordings`, never a project directory);
  existing runs are never overwritten. Defaults: 32 MiB or 10 min per segment, 64 queued batches.
  Tick 0 of the synthetic millisecond clock is anchored to the wall clock when the capture starts.
- **Offline source** (`offline_source.rs`). `OpenJob` indexes a `.pcapng` or segment directory on a background
  thread (cancellable, byte progress via a counting reader). Incomplete recordings open with explicit warnings
  (missing marker/segments, `.partial` segment, truncated segment/file, count mismatches, invalid packets).
- **Replay/paging design.** A worker thread owns a sans-IO `ReplayEngine` and samples a monotonic clock about every
  16 ms (not per UI frame, so no file I/O or seek runs on the UI thread). Each poll emits at most 512 frames
  (also at 100x and "Max"). Emitted frames fill a history of the latest 262,144 frames; Trace panels page that window
  (<= `ROW_LIMIT` = 2048 rows per page) through the live `Snapshot` type, so row projection, filters, sorting,
  Fixed/Chronological modes and the comparison Trace work unchanged. A seek clears the window, reads
  the time before the target (see below) and continues there; the whole file is reachable through the seek slider with constant memory. Snapshots are published
  at most every 30 ms.
- **UI** (`recording_ui.rs`, `recording_ui/replay.rs`; revised 2026-12-25, DEV-DEC-088). "Record" starts at once into the
  directory chosen under More; its tooltip names that place. "Stop recording" ends the run. The status bar shows frames,
  size and losses, and then "Open" for the finished run. "Open recording…" (More and File menu) goes straight to the
  file dialog. The palette and the Measurement and File menus offer the same commands and state why one cannot run.
  The replay bar is one row: Play/Pause, Stop, seek slider over the free width, `position / duration`, state,
  speed 0.1x..100x and Max, Loop, Range, Details, Close; it wraps in narrow windows. While an offline source is open it
  replaces the live snapshot in all Trace panels; live capture continues underneath and returns on Close.
  "Range" opens the range row (REQ-TX-016, Proposed): start and end in seconds relative to the recording start with
  "Set start/end from position", Apply range and Clear range. "Details" shows the source, its counts and warnings.
  Commands travel over the worker command channel; typed engine errors (`InvalidRange`, `RangeOutOfBounds`,
  `LoopNeedsBounds`) appear as readable messages while the previous range stays active. Replayed frames keep their
  source timestamps. Accessible names: "Replay Loop", "Replay range", "Replay range start seconds", "Replay range end
  seconds", "Replay set range start from position", "Replay set range end from position", "Replay apply range",
  "Replay clear range", "Close replay", "Open last recording".

  Replay is virtual only; nothing is transmitted.

## Data without playing (2026-12-29)

A recording can be looked at without playing it, as in a measurement data viewer (REQ-PLOT-004, DEV-DEC-136).

- **After opening** the position is the end of the recording. All views show the last 30 seconds. "Play" starts at the beginning.
- **After a jump** (slider, Loop range, Stop) the views show the 30 seconds before the new position, but nothing from before the range. "Play" continues there. At the start nothing comes before it, so the views are empty.
- **A signal added while paused** gets its values at once: the part of the recording that is shown, up to 5 minutes, is read again for the signals. The Trace stays as it is. A signal added during playback has values from then on.
- **Triggers and scripts** only get frames that are played, never those read for the views.
- "Frames played" does not count these frames. The totals of Bus Statistics do.
- Every view keeps its own bounds: the Trace holds 262,144 frames, a signal its newest samples. A signal with 1000 values per second therefore covers about 16 of the 30 seconds.

## Filters and Fixed mode of a recording (2026-12-29)

The Trace of a recording works like that of a measurement (REQ-CAN-007, REQ-TRACE-047, DEV-DEC-137).

- Filters, sorting, Fixed mode with its counts and cycle times, and "All retained history" of the export cover all frames that are kept: those read before the position and those played since, at most 262,144. Before, they covered the page on screen with at most 2048 rows.
- A jump and every pass of a loop start again with an empty Trace.
- The rows of a Trace have rising numbers. If the numbers in the file do not rise, or it has frames of several sources, the later frames get the next free number.
- Frames further back need a jump there, or a search.
- A frozen view keeps its rows over a jump until it is resumed, also in a project page.

## Search in the whole recording (2026-12-29)

With an opened recording, the Find box of a Trace has "Previous in recording" and "Next in recording" (REQ-CAN-007, REQ-TRACE-048, DEV-DEC-138).

- A match passes the filters of the view and has the text or bytes in the Find box. One of the two is enough.
- The search starts at the match or frame chosen in the view, otherwise at the position of the replay. It covers the recording, or the range, once and continues at the other end.
- At a match the replay stands still there, with the 30 seconds before it, and the frame is selected.
- Without a match, and after "Cancel search", everything stays as it was. A command of the replay, such as "Play", ends the search.
- The replay worker (`offline_source/find.rs`) reads the file, at most 8 ms at a time. Nothing is loaded into the views until there is a match.
- Only for the chronological view. Names that need earlier frames, such as those of multi-frame messages, are known if the message starts in the part being read.

## Trace and Graphics on different pages (2026-12-29)

A Trace and a Graphics widget show each other's frames also if they are on different pages of the main window or behind another tab (REQ-CAN-012). This works for a measurement and for a recording.

- "Inspect sample" in the legend menu of a Graphics widget goes to the raw frame. It uses the Trace on the page if that can show every frame: chronological, without filters and not frozen. Otherwise it opens the first page with such a Trace.
- "Show in Graphics" in the menu of a Trace row, and "Show exact frame in Plot" in the Inspector, move the cursor of a Graphics widget to the frame. The widget on the page is used if it shows a signal of the message, otherwise the first one on another page.
- If no Graphics widget shows a signal of the message, the cursor of one with other signals goes to the time of the frame, on the page or on another one ([DEV-DEC-163](DECISIONS.md), REQ-TRACE-044). So a UDS request or an unknown message shows what the signals did then. The same applies if the sample itself is no longer kept. The widget says that it shows only the time.
- The time comes from the clock of the frame. The widget says so if that clock cannot be related to the signals: in a file joined from several, or if the measurement has a second clock.
- Only without any Graphics widget with signals, the page stays and the Trace says so.
- Pages in windows of their own are not searched. Widgets of the pages shown there are used by "Show in Graphics".

## Channel statistics while replaying (2026-12-27)

Bus Statistics counts the replayed frames per channel (REQ-CAN-013) as long as no measurement runs. Before, it went on showing the last measurement.

- **Rates** refer to the time of the recording. They are the same at every replay speed and stay visible while the replay is paused. After about half a second without frames they are zero.
- **Totals** start 30 seconds before the last jump (seek, a changed range), at the start after Stop, or with the next pass of a loop.
- **Not available:** bus load, because recordings do not hold the bit rate; bus state and error frames, because recorded bus events are not synchronized with the frames.
- Capture loss and capture memory belong to a measurement and are not shown for a recording.
- After the recording is closed, the numbers of the last measurement are back.

## Import of ASC, BLF and MF4 logs (REQ-TX-018, Proposed; status unchanged)

"Open recording…" also accepts `.asc`, `.blf` and `.mf4` (extension, case-insensitive) next to `.pcapng` and segment
directories (`import.rs`).

- **Approach (a), temporary PCAPNG.** The log is converted on the background open job into
  `<OS temp>/canexus-import-*/import.pcapng` and then opened through the unchanged PCAPNG index/seek/replay path, so
  range, loop, Trace, Signals and Plot work without new code. Chosen over a bespoke seekable `FrameSource` adapter
  because the core interchange readers are forward-only: seeking needs a second index implementation and every replay
  feature would depend on it. Cost: temporary disk (about 100-130 bytes per frame) and one extra conversion pass.
- **Two passes, bounded memory.** Pass 1 streams the file to collect (source, channel) pairs, because the PCAPNG
  interface table must precede the first packet (more than 1024 channels is rejected). Pass 2 streams again and writes
  256-frame batches through `PcapNgWriter`. Memory is one reader buffer, one batch and the channel list.
- **Timestamps.** Readers produce `Imported` origin, clock domain 0, 1 ns ticks; the PCAPNG packet comment preserves
  origin, ticks and sequence, so replayed frames keep the source times (not rebased).
- **Progress, cancel, errors.** The progress bar shows "Import: scanning", "Import: converting", then "Indexing".
  Cancel, or opening another recording (the Open button stays enabled while a job runs), cancels the job; cancellation is
  checked every 256 frames. Fatal reader errors show the reader's own position ("ASC line 2: ...", "BLF offset N: ...",
  "MDF4 offset N: ..."). Skipped records appear as warnings, e.g. "ASC: 12 lines skipped (line 5: ...; ... more not
  listed)", also for BLF objects and MF4 groups/records. A file without CAN frames is an error.
- **Temp lifetime.** The `TempDir` is owned by the replay source and dropped after its file is closed, so Close, opening
  another recording, cancel, failure and app exit remove it. App exit cancels a running import and waits up to 500 ms in
  total for the open/import worker and the replay worker (`RecordingUi` drop). Nothing is ever written next to the source
  file or into a project.
- **Crash leftovers.** A hard kill can leave a `canexus-import-` plus six alphanumerics directory. At startup a background
  thread (`import::sweep_stale_imports`) removes such directories only when they are real directories (symlinks are not
  followed), older than 24 h, and contain nothing but `import.pcapng`. Anything else keeps the directory and is logged in
  debug builds.
- **Relative temp directory.** If the OS temp directory is not absolute (for example a relative `TMPDIR`), the import is
  refused with an error asking for an absolute `TMPDIR`; nothing is written under the working directory.
- **Limits.** MF4 follows the core reader (ASAM MDF 4.1 bus logging, no compression). No GUI run was performed.

## Traceability

| Requirement | Implementation | Tests |
|---|---|---|
| REQ-LOG-006 | `RecordingTap`, independent of `TraceHistory` | `recorded_virtual_frames_reopen_identically...` (RAM rows unaffected), `unwritable_directory...`, `recorder_failure_mid_run...` |
| REQ-LOG-001/003/005 | Rolling PCAPNG writer, completion marker, reader | reopen test (identical frames/order/timestamps, complete set, >= 2 segments) |
| REQ-TRACE-046/047/048 | Index, seek, speed, pause, bounded pages | `replay_controller_state_transitions`, `paging_and_window_stay_bounded`, `worker_session_plays_seeks_and_closes` |
| REQ-PLOT-004 | Reading the time before the position | `a_jump_shows_the_time_before_it_in_every_state`, `a_signal_added_while_paused_shows_what_was_played`, `the_time_before_a_target_is_read_at_once_in_every_state` |
| REQ-ARCH-013 | Non-blocking tap, background index/replay/finalize | failure tests keep capture running |
| REQ-TX-018 (Proposed) | `import.rs`, `OpenJob` dispatch by extension | `each_format_imports_...`, `asc_skipped_lines_...`, `corrupt_files_fail_...`, `cancel_mid_conversion_...`, `dropping_a_job_cancels_...`, `replay_session_plays_an_import_...` |
| Explicit failure | Warnings and error text | `missing_marker_and_segments...`, `truncated_file_shows_partial_data...`, `bad_input_fails_explicitly...`, `recording_requires_a_running_capture...` |

## Limitations

- Only the virtual capture is recordable (fixed source 1, channels 0/1, no recording filter UI, no rollover settings UI).
- Paging reaches the latest 262,144 replayed frames; older data needs a seek. Sequence anchors assume increasing
  sequences within a replay (foreign files use reader ordinals).
- `.partial` segments are replayed only if the recording has no completion marker (2026-12-29); no persisted index; no 10M-event timing or process-memory evidence.
- The recorder queue retains shared capture batches; under a saturated writer the recording fails (explicitly) rather
  than slowing capture, but retained batches count against the capture RAM budget.
- Closing the app mid-recording abandons the run (no marker); reopening shows the missing marker.
- Windows CI not yet confirmed; no GUI screenshot/interactive run was performed (headless tests only).
