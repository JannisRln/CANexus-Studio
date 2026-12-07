# DEV-030 — optional temporary disk-backed Trace history (headless)

Implements the Core part of REQ-LOG-006 (Accepted): temporary Trace spill and
durable file logging are independent options. No desktop, CLI, dependency or CI change.

## Design

- `TraceHistory::set_eviction_sink` (new, minimal hook) moves every complete batch removed by
  `append`, `trim_to` or `trim_for_headroom` to an optional sink. Without a sink behavior is unchanged.
- `trace_spill::TraceSpill` owns a private session subdirectory `canexus-spill-<pid>-<time>-<n>/` inside a caller-supplied cache directory (never a project or recording
  directory), plus a byte quota. The cache directory itself may be shared by several instances. `SpillSink::submit` is non-blocking: a short state lock, then either a
  bounded queue push or a counted drop with a `SpillGap` (queue full, stopped, rejected).
- A worker thread writes batches as PCAPNG cache segments with the existing `PcapNgWriter` (same
  `canexus-v1` packet comments, so sequence, channel, direction and original ticks round-trip) and
  keeps one sequence-range index entry per segment. Segments roll at `segment_bytes`.
- Quota: after each batch the oldest sealed segments are deleted until committed bytes fit; each
  deleted range becomes a `QuotaEvicted` gap. Deletion happens outside the lock and is retried.
- Failures: a segment that cannot be created or written loses that batch (`WriteFailed` gap,
  `failed_*` and `write_errors` counters, sticky `first_error`); the committed prefix stays readable.
- `query(SpillQuery)` returns an owned page (`SpilledPage`) for an inclusive sequence range with
  optional CAN filter and cancel token. It reads only overlapping segments through `PcapNgReader`
  limited to the committed byte length, stops at the row limit, and returns `next_sequence` plus every gap
  intersecting the scanned span. Missing or corrupt segments become `Unavailable` gaps.
- Lifecycle: `start`, `stop(timeout)` (fence, drain, seal; segments stay queryable), `clear(timeout)`
  (deletes segments, records `Cleared`), `stats()` health (bytes, segments, dropped/failed batches and
  events, write/delete errors, quota evictions, oldest/newest sequence), `gaps()`.
  Dropping the handle fences input without waiting; the worker (or Drop, if already stopped) deletes the session files and directory. At `start`, only session directories older than 24 h that contain nothing but regular `canexus-spill-*.pcapng` files (no symlinks) are swept; other instances' and foreign files are never touched.
- Memory pressure: `TraceHistory::trim_for_headroom` does not hand batches to the eviction sink (queued batches would stay charged to the budget and recover no headroom). It releases them and reports the range to the pressure-loss sink (`SpillSink::into_pressure_sink`), recorded as `MemoryPressure` gaps. `trim_to` and `append` still spill. `queued_event_bytes` in stats shows bytes pinned by the queue. `set_paused` holds the worker for diagnostics/tests.

## Traceability

| Requirement | Implementation | Test (`tests/storage_modes.rs`) |
|---|---|---|
| REQ-LOG-006 Off/Off | no sink, no directory access | `off_off_leaves_no_files_and_expires_old_events` |
| REQ-LOG-006 On/Off | `TraceSpill`, eviction sink | `on_off_spills_older_pages_and_writes_no_recording` |
| REQ-LOG-006 Off/On | `RollingRecorder` only | `off_on_writes_only_the_recording_and_ram_keeps_recent_trace` |
| REQ-LOG-006 On/On, filtered recording, stop recorder, clear cache | recording filter independent of Trace; `clear` | `on_on_recording_filter_does_not_filter_trace_and_cache_clear_keeps_recording` |
| Independent failure injection | per-destination counters and status | `spill_destination_failure_...`, `recording_destination_failure_...` |
| Quota / unavailable ranges | `enforce_quota`, `SpillGap` | `quota_eviction_is_bounded_and_reported_as_gaps` |
| Non-blocking capture | bounded queue, counted drops | `full_queue_drops_without_blocking_and_reports_loss`, `invalid_input_...` |

All tests use isolated cache and recording directories, a 3,200-event fixture against a 32-event RAM
window, and inventory files, captured IDs and recorded IDs.

## Limits

- CAN frames and one source per spill; the interface table is fixed at start. Other transports need their own writer.
- Disk use is bounded by `quota_bytes` plus at most one batch and the not-yet-deleted retry set (64 paths).
- Index memory: one entry per segment plus at most 256 gap records. Beyond 256 the oldest merge into a `Merged` gap that may over-report loss, never under-report.
- Queued batches pin their backing allocation (up to `queue_batches`); reserve that headroom in the RAM profile.
- A query scans a segment from its start (bounded by `segment_bytes`); no intra-segment index. Queries run on the caller's thread.
- No fsync: the cache is disposable and not crash-consistent. Failure injection used a removed cache directory and a failing writer; ENOSPC, quota exhaustion on a real filesystem and Windows delete-while-open were not exercised.
- Gap ranges are sequence ranges, not wall-clock times.

## Remaining for desktop integration

Cache and quota settings in the machine-local resource profile, "where data is written and why a range is unavailable" display, Trace pagination that continues from RAM into spill and renders gaps, status surface for spill/recorder health, cache cleanup on app exit, trigger-armed pre-trigger behavior, and the explicit Trace export path.

## Desktop integration (examples/craft-desktop)

- **Settings** (`spill_ui.rs`): "Temporary disk history" toggle (default Off), cache directory and quota in MiB (16-1,048,576), shown in a row after the Record controls. Stored machine-local as `trace-spill.json` in the per-user state directory, never in `canexus.toml`. The default cache directory is `<state dir>/trace-cache`. The directory must be absolute, not a file and not contain `canexus.toml`. All three controls are disabled while capturing; an invalid value blocks Start with a message.
- **Lifecycle** (`capture.rs`): with the toggle On the capture worker starts `TraceSpill` after the capture clock is anchored, installs the eviction and pressure sinks on the `TraceHistory`, reserves the spill queue in the RAM headroom, and calls `stop` with a 5 s bound at capture stop. A start failure ends the capture with an explicit error. With Off no directory is created. The `TraceSpill` handle travels in the `Snapshot`, so segments stay queryable after Stop until the next capture or exit, when the core removes them.
- **Paging** (`spill_pages.rs`): `Older page`/`Newer page` below the oldest RAM sequence run a bounded `TraceSpill::query` on a worker thread (at most 2048 rows, 16 empty windows); a newer request cancels the previous query. Spilled rows replace the RAM page in the derived per-frame snapshot; "Loading Trace page" shows meanwhile. Follow and Jump to Live use `Latest` and never query the spill.
- **Gaps**: each reported `SpillGap` is shown as `Gap: N events (sequence a-b), reason` next to the paging controls (first four, then a count).
- **Health**: the capture status row shows spill bytes/quota, segments, dropped, pressure-released and quota-evicted events, write/delete errors and a stop timeout.
- **Clear cache**: enabled only when not capturing and a spill exists; asks for confirmation and clears on a worker thread.

Not covered: Trace export, trigger-armed pre-trigger spill, filter-aware spilled paging (spilled pages are unfiltered and filtered client-side like RAM pages), Windows delete-while-open.
