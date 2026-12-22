# DEV-031 increment — bounded PCAPNG offline reader and virtual replay

Status: partial increment on `feat/DEV-031-pcapng-replay` (base 7c5940d). DEV-031 stays open; no
STATUS/BACKLOG, Cargo, writer or requirement-status change. The module registration in
`recording.rs` and three new modules under `recording/` are the only production changes.

## Scope delivered

- `recording/reader.rs`: streaming `PcapNgReader<R: Read>` (optional `Seek` for restore),
  `ReaderLimits` (default 1 MiB block, 4096 interfaces), `CancelToken`, sparse `FileIndex`,
  `FileSource`.
- `recording/segments.rs`: `SegmentSet` (directory scan, completeness issues), `SetIndex`,
  `SegmentReader` (one open file at a time, seek across segments).
- `recording/replay.rs`: `FrameSource` trait and sans-IO `ReplayEngine`.
- Tests: `tests/recording_reader.rs` (writer round trips, rollover, corruption, segment issues),
  `tests/replay_engine.rs` (timing, speed, seek, cancellation, segment boundaries).

## Reader behavior

- Reads exactly what the DEV-013 writer emits: little-endian SHB, one IDB per source/channel
  (`source-N/channel-M` name, `if_tsresol` 9, link type 227), EPB with SocketCAN payload (16 byte
  Classic incl. RTR, 72 byte FD with BRS/ESI), direction in `epb_flags`, and the `canexus-v1`
  packet comment, which restores sequence, original ticks, clock domain, rational resolution,
  origin and quality. The decoded value is the existing `Observed<CanFrame>`; no parallel type.
- Foreign/unknown input: either byte order, any `if_tsresol` (decimal or binary), unknown block
  types skipped (`ReaderStats::skipped_blocks`), non-CAN link types and CAN error frames counted
  (`unsupported_packets`), frames without a CANexus comment get a synthetic ns timestamp in clock
  domain 0 and a reader ordinal as sequence. Foreign interface names map to source 0 / channel =
  interface index.
- Validation: SHB magic/byte order/version, length >= 12, multiple of four, `<= max_block_bytes`
  (checked before any allocation; reads grow only with available data), trailing length equality,
  option bounds, captured length within block, declared interface. Every error carries the block
  start offset (`ReadError`).
- Severity: framing errors are fatal (reader then yields `Ok(None)`). A malformed CAN payload in a
  well-framed block is recoverable (`ReadError::is_fatal() == false`) and reading continues. A
  file ending inside a block is `ReadErrorKind::Truncated` (incomplete recording); all preceding
  frames were already delivered. A cut at a block boundary is indistinguishable from a shorter
  file at format level; completeness comes from the segment marker.
- Ethernet: the writer does not emit Ethernet; the reader skips other link types and does not
  claim Ethernet support.

## Segments

`SegmentSet::open` reads names and sizes only. Issues: missing/invalid `recording.complete`
marker, missing segment ranges, pending `.partial` segments, marker segment-count and byte-total
mismatch, truncated segments (from the index), and frame-count mismatch via `verify_frames`.
A recording is complete only without issues. `is_stale` compares segment list and file lengths
with a `SetIndex`; `SegmentReader::new` rejects a stale index, and the caller rebuilds it.
The marker is not authenticated; concurrent external mutation is unsupported (as in DEV-013).

## Index and seek

One pass, one entry every `stride` frames (timeline ns, offset, interface-table snapshot index),
capped at `max_entries` by halving (decimation, stride doubles). Interface-table snapshots are
capped (`max_tables`). Index memory is O(max_entries * files), independent of frame count. Seek
picks the last entry strictly before the target and scans forward, so a frame exactly at the target
is returned and seeking is exact for non-decreasing timelines (`FileIndex::ordered`); for unordered
files seek is best effort. Building is cancellable and records truncation and invalid packets.

## Replay engine

- Time is an explicit monotonic `Duration` per call; there are no threads, sleeps or clocks.
  Position = base position + (now - base wall) * speed, recomputed from the last play/pause/
  speed/seek event, so it is drift-free and polling does not change it.
- Speed 0.1x-100x (`Speed::Milli(100..=100_000)`), or `Speed::Unbounded`. Batches are bounded by
  `max_batch`; overdue frames continue in later polls and `next_due_in` reports the wall delay.
- Seek before the start clamps to the first frame; after the end the position stays at the target
  (reported clamped to the end) and the engine finishes without frames. Play/pause is preserved.
- Position is a timeline value, not a file offset, so it is stable at segment boundaries.
- Cancellation through a cloneable `CancelToken` is terminal. A truncated tail ends playback and
  is flagged (`truncated()`); other fatal errors fail the engine once; recoverable invalid
  packets are skipped and counted; reads per poll are bounded.
- Frames are emitted unchanged for virtual (analysis) replay. Nothing here transmits; physical
  replay needs a separate, explicitly gated path.

## Range and loop (REQ-TX-016, Proposed; status unchanged)

Requirement to implementation to tests:

- Play/pause/seek/speed: existing `ReplayEngine` controls (`replay_engine.rs`).
- Time range: `ReplayEngine::set_range(now, Option<(start_ns, end_ns)>)`, both ends inclusive.
  Typed errors: `InvalidRange` (start >= end), `RangeOutOfBounds` (outside known source bounds),
  `LoopNeedsBounds`. The position snaps into the new range; a failed call changes nothing.
  Seek clamps into the active range (documented choice, no error). Without looping the engine
  finishes at the range end; clearing the range resumes the rest of the file.
- Loop: `set_loop(now, bool)` (needs a range or known bounds; without a range the whole source
  is looped). At the range end, once all in-range frames were emitted, the timeline anchor is
  re-based to the range start plus the overshoot, so there is no drift. The end frame and the
  start frame may be due at the same wrap instant. Frames inside the overshoot are emitted
  exactly once; a stall longer than one range length skips whole iterations (no catch-up burst;
  each skipped iteration is counted). At most one wrap per poll; `Speed::Unbounded` wraps once
  per poll. Iterations: `loop_iterations()`. `last_poll_wrap()` gives the batch offset of the first frame after a wrap.
- Source timestamps are never modified; frames are the recorded values.
- Tests: `tests/replay_loop.rs` (range, loop wrap, stall, speed change, pause across wrap, seek,
  invalid range, cancellation, unbounded).

Segment-boundary evidence (same file, real three-segment set): seeking to the exact first
timestamp of a segment, 1 ns before and 1 ns after it, yields the expected next frame; `position()`
equals the seek target regardless of wall time; a loop whose range spans a segment boundary
replays every frame once per iteration.

Follow-up: desktop transport controls (range handles, loop toggle) are not integrated.

## CLI replay (DEV-031-CLIREPLAY; REQ-TX-016/017/019 Proposed, statuses unchanged)

`canexus-cli replay <INPUT> [--speed X | --max] [--range START_S END_S] [--loop N]
[--channel-map FILE_CH=VIRT_CH ...] [--output FILE] [--json]` (`crates/canexus-cli/src/replay_cli.rs`, tests in
`crates/canexus-cli/tests/replay.rs`).

- Input: `.pcapng` (indexed `FileSource`), a recording directory (`SegmentSet` + `SegmentReader`,
  completeness issues are reported, not fatal), `.asc`, `.blf`, `.mf4`.
- Interchange formats use a forward-only source with rewind by reopening the file (chosen over a
  temporary PCAPNG because `convert` has no PCAPNG output). A first streaming pass derives bounds
  and import diagnostics; the timeline is rebased to the first frame. No temporary files exist, so
  no cleanup is needed on error or Ctrl-C.
- Drives `ReplayEngine` (`set_speed`, `set_range`, `seek`, `play`, `poll`) with a real monotonic
  clock; batches of 256 frames, reused buffers, no per-frame heap allocation. The replay target is
  a paced in-process virtual output stream: frames are counted per (mapped) channel and, with
  `--output FILE` (.asc/.csv/.blf/.mf4, existing interchange writers, `create_new`, partial file
  removed on error), written with their source timestamps unchanged and the channel map applied.
  Looped iterations therefore repeat the source timestamps. There is no bus or hardware
  transmission of any kind (REQ-TX-017: physical replay needs a separate confirmed action that
  this command does not offer). The deterministic `VirtualCanAdapter` is a fixture source and is
  not used here.
- `--range` seconds are relative to the first frame; an end beyond the last frame is clamped.
  `--loop N` runs N iterations driven by the CLI (seek to range start after `Finished`), padded to
  the range length at finite speed; N > 1 needs a non-empty range. `--max` is `Speed::Unbounded`.
- Late frame: emitted more than 5 ms after its due wall time (DEV-DEC-018); always 0 with `--max`.
- Output: summary on stderr; `--json` writes one object on stdout (`input`, `output`, `frames_emitted`,
  `per_channel`, `loop_iterations`, `wall_time_s`, `late_frames`, `skipped`, `unsupported`,
  `truncated`, `issues`). Import diagnostics are counted once, not per iteration.
- Exit codes: 0 ok, 1 runtime/input error (missing, corrupt, no frames), 2 usage error.
- Limits: no Ctrl-C handler (default signal terminates); interchange rewind is O(file) per loop
  iteration; recording-directory input is covered by a one-segment test only.

## Persisted index

REQ-TRACE-046/047 (Proposed, status unchanged) -> `recording/index_cache.rs` -> `tests/index_cache.rs`.
The caller supplies `cache_dir`; core never picks an OS directory and never writes beside a
recording or into a project. File name `index-<fnv1a64(kind, canonical path)>.cnxidx`; the full
canonical path is stored too, so a collision reads as `PathMismatch`. Format: magic, version
(`CACHE_VERSION` = 1), kind, path, `IndexConfig`, per-file identity (segment number, length, mtime
when available, FNV-1a of the first and last 64 KiB), payload, trailing FNV-1a checksum.

- Stale policy: any identity or config difference -> `CacheLookup::Stale(reason)`; unknown/newer
  version, truncated, oversized or corrupt data -> `Invalid(error)`; both are misses and the caller
  rebuilds. `Hit` data is also checked for invariants (entry/table ordering and references).
- Limits: counts capped by the requested `IndexConfig` (entries, tables), `ReaderLimits`
  (interfaces), `MAX_SEGMENTS`, `MAX_SET_INDEX_ENTRIES`; cache file at most `MAX_CACHE_BYTES`
  (128 MiB); counts are checked against remaining bytes before allocation.
- Save: unique temp file in `cache_dir` plus rename; failure is returned in `Loaded::save_error`
  and never fails the load. `load_or_rebuild_file/_set` capture identity before the build (growth
  during a build reads as stale next time) and write nothing when cancelled.
- Limitation: the checksum detects accidental damage, not tampering; the fingerprints cannot
  detect a change of the middle bytes that preserves length and mtime.

## Traceability (partial)

REQ-LOG-001 (direct interoperable format read back), REQ-LOG-005 (rolled segments read),
REQ-TRACE-046/047/048 and REQ-CAN-007/010 (offline index, seek, pause, speed; no physical replay).
Statuses are unchanged.

## Open follow-ups

- Incremental pages/search UI integration, 10M/100M-event fixture timings and process-memory
  profiling, background index job wrapper (the persisted index/stale policy is done, see above), reading `.partial`
  segments on request, replay time correlation across clock domains, Ethernet reading once the
  writer supports it, Windows CI confirmation.
