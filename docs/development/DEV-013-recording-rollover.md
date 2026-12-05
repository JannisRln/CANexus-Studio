# DEV-013 / DEV-030 — filtered PCAPNG recording and bounded segment rollover

Implementation branch: `feat/DEV-013-recording-rollover`. Scope is an isolated
increment on the integrated #106 recorder, #125 PCAPNG writer and #129 CLI
fixture. The final standard-format decision and DEV-009 dependency remain
open. No changes to session, ingest, CLI, GUI, requirements status, or shared
planning documents.

## Lifecycle and isolation

- Explicit start creates a new exclusive recording directory (existing
  destinations are rejected). No directory is created merely by opening a
  session. The caller must implement trigger arming, start and stop routing,
  generation fencing and upstream loss reporting.
- A fixed, independent CAN recording filter matches source, channel, exact
  standard/extended ID, Classic/FD and RX/TX with AND semantics. Default:
  all frames. It does not modify shared batches or read Trace filter state.
  Queue counters acknowledge processed input, not only selected output;
  segment counters separately distinguish filtered, encoded and sealed events.
  Unknown upstream loss always fails closed, even with a filter.
- Submission and status reads perform no disk I/O. The existing bounded
  recorder worker performs encoding, file writes, rollover and finalization.
  All PCAPNG segments use identical interface tables and original event
  metadata. No extra full batch copy or in-memory segment list is retained.
- The worker charges a 64 KiB file buffer and 512-byte encoding buffer to
  the supplied recorder-class BatchBudget, releasing each when its segment
  is closed. One active segment at a time; the next obtains a new reservation.
  Fixed interface lookup/configuration, queue bookkeeping and OS/runtime
  overhead are not fully charged here. Existing unbudgeted constructors are
  retained for compatibility; the rolling API requires a budget.

## Rollover and persisted state

Size limit includes headers, options, padding and trailer. A limit smaller
than the interface headers is rejected before directory creation. A packet that
cannot fit into an empty segment fails the run; no oversized packet is written.
The worker rolls before the next selected packet would exceed the limit.
Time limit measures monotonic elapsed writer time since opening the active
segment; it rolls on the next selected packet, not on idle timers or raw
uncorrelated event clocks. Both policies can be combined. No empty segments
are produced on empty input, filtering or idle time. Time accuracy is not a
real-time guarantee.

Each active segment is exclusively created as
`segment-00000000000000000001.pcapng.partial`. After successful sync and
close the worker uses a same-directory hard link to publish its final
`.pcapng` name without replacing an existing entry, then removes the
pending link. Completed segments remain readable even after later loss.
Filesystems without hard-link support fail explicitly (no unsafe rename
fallback). This initial implementation requires such a destination (e.g.
NTFS or typical Linux local filesystems). Concurrent external mutation of the
owned directory is not supported.

The entire run is not complete merely because one or all segments are sealed.
After the recorder returns Complete and the worker exits, the owner explicitly
calls `publish_completion` on a control thread; this verifies counter
consistency and writes/syncs a versioned `recording.complete` marker with
segment/event/byte counts using exclusive pending creation and no-replace
publication. The marker is never written by the asynchronous writer; a
stop timeout cannot be promoted by late worker completion. A missing marker
means incomplete or not yet committed. Keep pending files for explicit recovery.
A failed publication leaves the directory uncommitted; callers must report that
error. File data sync is not a guarantee of directory-entry durability after
power loss. No repair, truncation or arbitrary path scanning is performed.

## Evidence and remaining work

| Requirement | Evidence authored | Coverage |
|---|---|---|
| REQ-LOG-005 | Strict byte limit, time limit, multiple independently readable segments, exact packet continuity. | Partial until platform and long-run acceptance. |
| REQ-TX-014/015, REQ-LOG-006 | Independent immutable selection, filtered/encoded/sealed counters, explicit start, output path, no empty segment. | Partial: production routing, controls, full filter expressions and rate telemetry open. |
| REQ-LOG-003/004, REQ-ARCH-013/031/037 | Bounded shared queue, managed buffer reservations, loss/collision/size/budget failure cases, no false completion marker. | Partial: full RAM accounting, process kill, volume exhaustion, power-loss recovery and 8 GiB gate open. |

The existing PCAPNG integration fixture is extended with seven default rollover
tests and a second independent TShark test. The existing path-filtered workflow
selects both third-party reader tests. No test is claimed successful until
exact-head CI confirms it. No local Rust toolchain is available to this author.

Next: bind the recording owner to generation-scoped live subscriptions and
ordered detach/drain; add durable recovery inspection and interruption tests;
exercise multi-GiB sustained recordings with reference reader and resource
profiles, the four independent disk modes, and MDF4 comparison.
