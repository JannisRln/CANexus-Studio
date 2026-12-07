# DEV-031 — Sparse persisted native MDF4 run index

Stacked on #243 (base `a5308e9`), not independently mergeable before its
recording/inventory API. PR targets main so existing Windows/Linux CI runs.
No GUI, CLI, project, PCAPNG index or shared planning changes.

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
