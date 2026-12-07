# DEV-013 — direct native MDF4 recorder candidate

Base: `fe860ce`. Integrates the existing MDF4 interchange writer (#206)
with the bounded recording worker (#106), independent filter and managed
budget. The previous native MDF4 recovery PR #238 is independent; both
edit mdf4.rs but in distinct locations. No CLI, GUI, session, cache,
Cargo or shared planning changes. Existing format CI is extended with a
separate direct-recording interoperability script.

## Contract

- Explicit start creates a unique pending sibling of the desired file.
  One recording accepts one CaptureBatch generation, using the existing
  bounded shared-batch queue. Stale generations are rejected without
  admitting data. The owner fences routing and reports upstream loss
  before stop; reset/reconnect inside a generation requires a new run.
- Each source-qualified route specifies a unique output bus channel,
  source calibration tied to that generation and one common reference
  epoch. Unknown selected routes, discontinuities, imported clocks,
  mismatched resolution or expired calibration fail closed. Both ends of
  the uncertainty interval must fit in unsigned relative nanoseconds.
  Encode the midpoint rounded toward earlier nanoseconds using the native
  u64 master representation. No inferred UTC or raw cross-clock ordering.
  The MDF4 dialect does not persist original timestamps, clock uncertainty,
  source identity or the route table. The owner must keep provenance
  separately; this is a format evaluation candidate, not final selection.
- Immutable recording filter is independent of Trace. Each complete batch
  is flushed to the OS before acknowledgement (including sparse batches).
  One stack event copy for time/channel mapping, no batch-sized copy.
  Encoder staging is fixed 64 KiB + 128 bytes, reserved against the supplied
  recorder budget; no extra file buffer. Capacity is checked. Header build,
  route table and queue/runtime overhead are separately bounded but not
  charged here. Counts distinguish selected/filtered input and bytes passed
  to OS, not durable bytes.
- Healthy drain finalizes the standard file and syncs data. The owner
  publishes only after Complete and worker exit, with a no-replace
  same-directory hard link, then best-effort pending-link removal. A
  stopped/failed/timed-out run cannot be promoted. A late successful
  finalization may leave a structurally finalized pending file, not a
  committed recording. No directory-entry power-loss guarantee; requires
  hard-link-capable storage. No automatic cleanup or in-place repair.

## Verification scope

Five portable integration tests: actual capture/Trace shared storage,
sparse flush and file growth, filter isolation, exact native u64 time and
channel mapping, stale generation, invalid routes/clock and upstream loss,
budget admission, no overwrite, independent clock-domain calibration.
The opt-in direct-capture fixture is independently checked by asammdf for
all four frames, including a remote and FD frame, timestamps, IDs, payloads,
channels and direction/flags, without creating any intermediate file.
Live session routing in production GUI,
persisted full provenance, 8 GiB MDF4-specific qualification and format
decision remain open. No requirement or DEV task marked Done.

REQ-LOG-001/002/003/004/006, REQ-TX-014/015 and REQ-TIME-001:
partial evidence only. Exact-head Windows/Linux CI must confirm tests.
No local Rust toolchain is available to this author.

## Rolling MDF4 (REQ-LOG-005)

The same PR adds `recording::mdf4::rolling`: exclusive directory, lazy
independently readable segments, exact size limit including header and
record bytes, writer-monotonic age evaluated before the next selected
record (no idle or filtered empty segments). All files use the same
reference timeline, without resetting timestamps at rollover. One
reserved encoder buffer is reused in sequence; no segment list retained.
Each sealed segment is synced and published by a no-replace hard link.
A separate `mdf4-recording.complete` version-one marker includes counts
and byte totals, only after successful drain and explicit publication.
It is intentionally distinct from the existing PCAPNG marker, so PCAPNG
readers cannot interpret MDF4 runs as committed PCAPNG sets.
Pending or sealed files from failed runs remain intact. The marker is
not an authentication mechanism or directory-entry durability guarantee.
MDF4 run inventory/replay integration, recovery of pending segments
and persisted original provenance remain separate acceptance work.
Five new tests cover size/age, exact timestamps, filter, loss, collisions
and empty output. A second opt-in fixture validates each of four independently
readable segments against asammdf, including exact timestamps and the
completion marker's totals. No GUI or shared status changes.

## Offline inventory and ordered prefix access (DEV-030/031 increment)

`recording::mdf4::inventory` scans inactive rolling directories without a
retained path list or a file-sized allocation. Exact canonical integer-master
headers and file lengths are reconstructed from native counts, then every
record is read through the bounded MDF4 reader. Foreign headers, trailing
bytes, empty segments and skipped records cannot be committed. A marker is
reconciled against contiguous sealed indices, counts and bytes. Pending
files are classified separately (finalized/readable, unfinalized flag, or
damaged); pending duplicates are never counted as sealed. The filtered
count is marker metadata, not independently verifiable. A matching pending
marker duplicate is tolerated, not a pending segment.

`RunReader` requires committed input by default through explicit
`ReadMode::CommittedOnly`; explicit `SealedPrefix` permits the consecutive
validated sealed prefix, never gaps or pending files. It retains one
reader, preserves file order and reference timestamps and assigns unique
run-local imported sequence IDs. The full inventory is scanned before
streaming, so startup is O(file bytes); no random seek/index or GUI/CLI
integration in this increment. A source must remain unchanged, and direct
symlinks are rejected; this is not a filesystem sandbox or checksum.
Cancellation is cooperative between records and directory entries.
Unfinalized record salvage is handled separately by #238, not inferred
from an identification flag or automatically published as a complete run.

Six additional integration tests exercise real rolling output, unique imported IDs,
missing segments, corrupted headers and extra bytes, pending duplicates, marker
limits, cancellation, extreme segment numbers and zero-segment completion.
