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
- No fsync: the cache is disposable and not crash-consistent. Windows delete-while-open was reasoned and tested on Linux only, and quota exhaustion on a real, nearly full filesystem was not exercised (see the two-session section and Failure-mode evidence).
- Gap ranges are sequence ranges, not wall-clock times.

## Failure-mode evidence (full volume, process interruption)

Policy chosen for a full volume: the spill does not stop. Each batch whose write fails is lost, counted (`write_errors`, `failed_*`, and `storage_full_errors` when the OS error maps to `io::ErrorKind::StorageFull` or `QuotaExceeded`, a subset of `write_errors`), recorded as a `WriteFailed` gap and `first_error` stays sticky. The failed segment is truncated to its committed length (committed prefix stays queryable); the next batch tries to open a new segment, so the spill recovers by itself when space returns, at the cost of one failed open attempt per batch while full (bounded by capture batch rate; submit never blocks and nothing is retried in a loop).

Seam: `Worker` takes an internal `FileWrap` (`None` in production) that replaces the output of a freshly created segment file. Unit tests in `src/trace_spill/fault_tests.rs`:

| Evidence | Test |
|---|---|
| Injected StorageFull after 3 written batches: 5 failed batches counted, `storage_full_errors == 5`, no drops, earlier rows still queryable during the outage, WriteFailed gaps cover the lost sequences, recovery after space returns serves old and new rows | `storage_full_is_counted_gapped_nonblocking_and_recovers` |
| Real ENOSPC from `/dev/full` (Linux, no root; skips if not writable): kind is `StorageFull`, no files left behind | `real_dev_full_reports_enospc_as_storage_full` |
| Sweep removes only exact-pattern directories that are old enough and contain only spill files; foreign files, other dirs, loose files untouched | `sweep_removes_only_exact_pattern_directories_and_respects_age` |
| Real child process killed mid-run: leftover directory is never indexed or served by a new instance, is not deleted while younger than the threshold, and is swept once stale | `killed_process_leftovers_are_never_read_and_are_swept_when_stale` |

Recorder side (`tests/storage_modes.rs`): `recording_storage_full_mid_stream_is_reported_and_spill_and_trace_continue` (PcapNG writer that reports StorageFull after 600 bytes: recording `Incomplete(Write(StorageFull))`, spill exact and error-free, RAM Trace keeps the newest event), `rolling_recording_failure_after_closed_segment_keeps_it_intact` (segment 1 sealed, creation of segment 2 fails: `inspect_run` reports Incomplete, one intact sealed segment, no marker, spill unaffected) and `real_dev_full_makes_pcapng_writer_report_storage_full`. Recorder interruption was already covered by `tests/pcapng_recovery.rs` (`every_truncated_byte_boundary_returns_only_whole_native_blocks`, `killed_writer_is_incomplete_and_its_flushed_prefix_remains_recoverable` with a real killed child; recovery reports the clean or truncated tail via `ScanEnd`).

Stale directories: a killed process cannot clean up. Sweeping is age based at `TraceSpill::start`: a directory must match exactly `canexus-spill-<pid>-<hex>-<n>`, hold only spill files, and have no activity for 24 h (`STALE_AGE`), where activity is the newest mtime of the directory and all its files (appending to an open segment does not touch the directory mtime). A live instance that writes nothing for 24 h is indistinguishable from a dead one (residual risk). On a failed write the segment writer is closed first so its drop-flush cannot append past the committed length, then the file is truncated; PID liveness was deliberately not used (needs platform FFI on Windows, and wrong across PID namespaces or containers sharing a cache directory, where it could delete a live instance). Until swept, leftovers occupy disk outside the new instance's quota; the desktop default cache lives in the per-user state directory.

Not verified: a real, small, nearly full filesystem (root/loop mount required); ENOSPC at the rolling recorder's file creation, hard link or fsync (only a generic creation failure and a writer-level StorageFull were injected); other IO error kinds (EIO, quota/EDQUOT) are counted in `write_errors` but not distinguished; Windows `ERROR_DISK_FULL` mapping and a killed-process test on Windows CI (the child tests are portable but only ran on Linux here).

## Two concurrent sessions and concurrent cache I/O (evidence)

Tests: `crates/canexus-core/tests/two_session_cache.rs` (headless, bounded runtime below 2 s, no timing assertions beyond a 20 s deadlock bound).

Budget model status: ADR-008 ("shared configurable global ... per selected measurement/session budget domain") and the ADR-011 budget totals are Proposed; no requirement defines a process-wide or cross-session budget domain, and the code has none. Every budget in the code is per instance (`HistoryLimits`/`BatchBudget` per `TraceHistory`, `quota_bytes` per `TraceSpill`, `buffer_budget` per recorder). The tests therefore show isolation between per-instance budgets and do not invent a shared policy. Gap (documented, not implemented): a global cache quota or shared RAM pool across sessions; two sessions can together use the sum of their quotas in the one cache directory, and nothing arbitrates between them.

| Evidence | Test |
|---|---|
| Two sessions (own history, spill, `BatchBudget`; A also a recorder) in one cache directory: separate `canexus-spill-*` directories; each RAM budget respected; A saturating its queue (paused worker) and its quota yields counted `QueueFull`/`QuotaEvicted` gaps and drops only in A; B has zero drops, zero evictions, zero gaps and serves every evicted sequence; A's memory-pressure release is recorded only in A and leaves B's batch budget and gaps untouched; `clear` of A leaves B's files and query results identical; dropping A removes only A's directory; A's recorder (separate directory) reads back every event | `two_sessions_keep_budgets_quotas_gaps_and_lifecycle_independent` |
| Two spills + one recorder written concurrently by one producer while 3 reader threads per spill run random bounded queries during segment rollover and quota eviction (about 4,000 batches, tight quotas): each page is ordered, every row equals the source event (never torn), every sequence up to the newest written one is a row or inside a reported gap, no query errors or panics, `write_errors == 0`, per-session accounting (`accepted + dropped + rejected == evicted from RAM`, `written == accepted`), bytes within quota, disk within quota plus one segment, final full sweep covers every sequence by row or gap, recorder complete and exact | `concurrent_queries_race_writes_rollover_and_quota_eviction` |
| Quota eviction of a segment held open by an independent handle: worker not stalled, no write errors; Linux: name removed at once, `delete_errors == 0` and the open handle still reads the full original bytes; queries report an explicit gap; after the handle closes `clear` leaves no segment | `eviction_of_a_segment_held_open_by_a_reader_does_not_stall_or_corrupt` |

Bug fixed: a query that raced quota eviction (segment snapshotted, then deleted before `File::open`) reported the correct `Unavailable` gap but also incremented `write_errors`, so a healthy spill showed storage errors while being read. Now only a segment that is still indexed counts as a read-back error; an evicted or cleared one is an expected gap. Before the fix the stress test failed in 5 of 5 runs with `write_errors` of 33-63.

Windows delete-while-open: not run on Windows here. Design reasoning (unverified on Windows CI): Rust's `File::open` and `File::create` use `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`, so the worker's delete of a segment a query has open is permitted; the directory entry disappears when the last handle closes (immediately with POSIX-delete semantics on current Windows 10/11), so a query that opens in between gets an error and reports an `Unavailable` gap. A delete that still fails is counted in `delete_errors` and retried by the existing retry set (64 paths). The held-open test asserts the no-stall and eventual-cleanup parts on every platform and the POSIX-specific parts only on `cfg(unix)`.

Coverage caveats: the eviction/query race (segment snapshotted, then deleted before or during the read) has no deterministic hook; the stress test hits it only probabilistically (it reproduced reliably before the fix, but a run without the race passes). The held-open test proves different things per platform: on Unix it proves unlink-while-open semantics and an intact open handle; on Windows it proves only no stall and eventual cleanup after the handle closes, not that the name disappears at once. A read or open failure on a segment that is no longer indexed is never counted as an error; on a still-indexed segment any error kind counts.

Unverified: Windows runs of these tests; a shared/global budget domain (not defined as Accepted); query latency under contention (no timing claims); recorder fan-in from several sessions into one directory (not a supported configuration).

## Cross-process cache sharing (evidence)

Test: `trace_spill::cross_process_tests::two_processes_share_one_cache_directory_and_only_the_stale_one_is_swept`
(`src/trace_spill/cross_process_tests.rs`, runs in about 2.3 s). The test binary re-executes itself (ignored fixture `xproc_child`, selected by environment variables) twice and is driven over stdin/stdout, one command per line, so all steps are handshakes. Process A has a 12 KiB quota, process B 1 MiB; both use the same cache directory.

| Evidence | Where |
|---|---|
| Each process owns a distinct `canexus-spill-<pid>-...` directory directly inside the shared cache | start handshake asserts |
| Both write 60 batches concurrently (commands sent before either reply is read); each then runs the sweep with a 2 s injected threshold while the other is alive: neither live directory is removed | `write`, `sweep` |
| Quotas are independent: A evicts (`quota_evicted_events > 0`, `bytes <= quota`), B has zero evictions and serves all 480 rows; every row of a process equals its own bit-exact marker event (never the other process' data) and every sequence is a row or inside a reported gap | `verify` in the child |
| A is killed mid-run: its directory stays; B's sweep right after the kill keeps it (younger than the threshold) | parent |
| After the leftover is older than the threshold (bounded poll of the same newest-mtime measure the sweep uses), B, idle for the same time, writes one more batch (the flush refreshes the segment mtime) and sweeps: A's leftover is removed, B's live directory is kept and still serves all 488 rows | parent |
| Orderly exit of B removes its directory; the cache is empty | `quit` |

Reliability: every sweep that must keep a directory uses a 60 s threshold; only the final stale check uses 2 s, and it runs inside one child (`touch_sweep`: write a batch, wait written, sweep in-process) so no IPC sits in the window; the only wait is the bounded poll for the leftover to age (about 2.2 s). The residual risk is an in-process stall above 2 s between the write and the sweep. `sweep_stale_at` takes an injectable clock; the sweep reads mtimes by path (`fs::metadata(path)`), not from `DirEntry::metadata`, because on Windows the enumeration entry is updated lazily for files held open (unit test `open_appended_segment_keeps_directory_fresh_by_path_stat`). Repeated 5 times on Linux without failure. The segment writer flushes after every batch, which is what makes a live writer refresh the mtime the sweep reads. Not run on Windows yet (until CI runs it this stays unverified there; the child protocol uses only std pipes and `Child::kill`).

## Long recording qualification (opt-in, not in default CI)

Tool: `cargo run --release -p canexus-core --example long_recording -- --bytes 8GiB --dir <path> [--rollover 64MiB] [--queue-batches N] [--spill-quota 64MiB] [--seed S] [--keep]`; workflow `.github/workflows/long-recording.yml` (`workflow_dispatch` only, ubuntu and windows, size input default 8 GiB, free disk printed; the recording must stay complete for the independent read, so the runner needs about `size` free; ubuntu-latest has about 14 GB free on `/`, windows-latest more on the D: drive used by `RUNNER_TEMP`: not confirmed on a runner yet).

What it does: deterministic mixed classic CAN, CAN FD (BRS/ESI) and remote frames over 4 channels go through `BoundedIngest` with a `BatchBudget` (about 3.5 MiB at the default 64 recorder batches) into the real `RollingRecorder` (rolling PCAPNG, 64 MiB segments, recorder file-buffer budget 132 KiB) until the encoded size reaches `--bytes`. It samples every 100 ms: encoded bytes, bytes actually on disk (directory listing), buffered events, and both pools' live bytes (fails if live exceeds the limit; final peaks are checked too). The recorder's unwritten backlog is bounded by the throttle and checked at every sample. The digest covers identifier, DLC, payload, format, BRS, ESI, remote and direction. It fails if the destination did not grow during recording, or if on-disk bytes before Stop trail encoded bytes by more than 512 KiB. After `publish_completion` an independent streaming pass opens each segment with `PcapNgReader` (1 MiB read buffer, one frame at a time), recomputes the expected frame for every ordinal and checks sequence, timeline, digest, continuity across every segment boundary, count and an order-sensitive checksum. With `--spill-quota` the same stream also feeds a `TraceSpill` with its own quota and cache directory: committed bytes must never exceed the quota and the sampled on-disk peak may exceed it by at most one in-flight batch (checked against quota plus 64 KiB), no drops or write errors, and the retained rows are read back and compared with the fixture. One JSON line is printed on stdout (including `peak_rss_kib` from `VmHWM`, Linux only).

Measured on this Linux VM (release build, local disk), with `--spill-quota 64MiB`:

| Run | Result |
|---|---|
| 512 MiB (32 MiB spill quota) | 2,913,792 events, 9 segments, write 1.9 s (271 MiB/s, 1.53 M events/s), read 1.4 s (358 MiB/s), ok |
| 8 GiB (64 MiB spill quota) | 46,054,912 events, 129 segments, 8,592,912,748 bytes, write 30.1 s (272 MiB/s, 1.53 M events/s), independent read 24.2 s (339 MiB/s), 257 samples all with growing disk use, max 15,872 events buffered, ingest pool peak 2,363,392 of 3,545,088 bytes, recorder pool peak 66,048 of 132,096, peak RSS 5.3 MiB, spill peak disk 67,135,420 B for a 67,108,864 B quota, checksum verified, ok |

Throughput caveat: writes are buffered by the page cache without fsync on a container disk, so write MiB/s is not a sustained SSD figure. The workflow checks free space (size plus 3 GiB) before running.

Not verified: runs on Windows or on a GitHub runner (page cache and disk speed differ; this VM's read pass is largely served from cache), a real SSD sustained-write measurement, steady-state RSS on Windows (the tool reports no RSS there), a full or failing destination volume during the long run (covered only by the small injected tests above), reopening the 8 GiB recording in the CLI/desktop, and an external third-party reader on the 8 GiB set (only `PcapNgReader` was used; the third-party check lives in the `recording-format` workflow on small files).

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
