# DEV-031 — Sparse persisted native MDF4 run index

Stacked on #243 (base `a5308e9`), not independently mergeable before its
recording/inventory API. PR targets main so existing Windows/Linux CI runs.
No GUI, project, PCAPNG index or shared planning changes in the original index increment.

## Contract

- Only inactive committed rolling native integer-master MDF4 directories.
  Validate exact native headers, file lengths, marker totals and contiguous
  file names; reject pending segments, foreign files, unknown entries and
  symlinks. No implicit salvage or source synchronization.
- Build scans strict fixed-size native records and verifies group counts.
  Retain one point per configurable stride per segment and per-segment time
  bounds. Hard caps: 1,048,576 points, 100,000 segments. Exceeding configured
  limits is a typed error; no unbounded allocation. One 64 KiB input buffer
  at a time; offline index/identity/cache allocations are not charged to the
  resource manager in this increment.
- Share immutable index between independent cursors. File-order ordinal
  seeks scan fewer than stride records; ordered time seeks use binary
  search, including equal timestamps at boundaries. Unordered time seeks
  scan in file order cooperatively, not a guessed chronology. Exact u64
  timestamps, imported run-local IDs, segment-local offsets; implements
  virtual replay FrameSource (no physical transmission).
- Explicit external .cnxmfi cache path (other extensions are rejected). Versioned fixed binary prefix includes
  canonical UTF-8 path, config, marker and identities (length, mtime,
  head/tail 64 KiB FNV fingerprints plus native group counts). Body stores
  bounded time/offset points and checksum. Validate lengths and invariants
  before allocation. Cache hit reads metadata and sampled file bytes only.
  Missing/stale/corrupt cache triggers rebuild, optional save failure is
  separate. Cache saved with unique synced temp + rename. No cache in run.
  No cryptographic authentication, protection against forged same-mtime
  middle-file changes, concurrent mutation or directory power-loss promise.
- Native decoder is limited to #243's exact integer-master dialect. General
  MDF4 interchange remains separate. No random access to foreign/partial
  MDF4; original source/clock metadata not available in this dialect.
  Full run inventory and recovery (#238) remain separate.
- No local Rust toolchain; exact-head CI evidence required. GUI wiring,
  persisted full provenance and 8 GiB acceptance remain open.

REQ-TRACE-046/047/048 and REQ-LOG-001/004/005: partial evidence.

Five portable integration tests exercise 10,000 mixed records, exact
segment-crossing and duplicate-time seeks, independent cursors, stale and
corrupt cache rebuild, in-place payload edits, unordered timestamps,
resource limits, malformed native flags, missing files, cancellation,
empty runs and bounded virtual replay.

## Headless integration

`canexus-cli recording-inspect-mdf4-run DIRECTORY` reports structural
completion, marker counts, readable prefix, missing/damaged and pending
segments, and returns nonzero for incomplete/inconsistent input.

`canexus-cli replay DIRECTORY --max --mdf4-index-cache FILE.cnxmfi --json`
autodetects native MDF4 directory artifacts, requires a committed run and
nondecreasing reference timeline, and uses the sparse index cursor directly.
An omitted cache option builds in memory without writing a cache. Explicit
external cache requests report built/rebuilt/cache origin; save failure is
a runtime error. Existing range/loop, channel mapping, virtual pacing and
optional export are shared with other replay sources. No physical TX.
Replay output and cache cannot be created inside the source run. Incomplete
runs never silently fall back to PCAPNG or become complete; inspect and
recover explicitly. No direct CLI salvage of a whole run or GUI integration.
Three process-level tests cover range/loop across segments, cache reuse and
rebuild, missing marker, pending files, source immutability and unordered time.
