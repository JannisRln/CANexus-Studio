# DEV-013 — bounded format-independent recorder worker

Status: implementation in progress on `feat/DEV-013-bounded-recorder-worker`.
This independent foundation does not change DEV-013/030 backlog or requirement
status. The DEV-009 dependency and interoperable file-format decision remain open.

## Ownership and scope

Owns `crates/canexus-core/src/recording.rs`, the corresponding independent
integration tests and this note. The only shared-file change is the module
registration after the existing transport modules in `lib.rs`. No capture
session, ingress, Trace, GUI, dependency or CI changes. The worker accepts
existing shared immutable batches; format-specific writers can be implemented
without modifying this queue.

The owner explicitly starts the worker, routes only the desired recording
stream, reports known upstream loss before stopping, then fences routing and
requests asynchronous drain or calls bounded finish. Admission uses a preallocated bounded queue and a short state lock; the writer
holds at most one additional in-flight batch. On failure queued references are
released immediately outside the lock even if the writer remains blocked. No writer I/O is performed under a
status lock or on the submitting thread. Overflow, oversized batches, known
upstream loss, writer failure, panic and stop timeout all prevent a complete
outcome. The first fault remains sticky. Write acknowledgment is not a
durability guarantee; a format writer must check all required finalization
I/O. An unsuccessful write may have partially reached the destination.
Dropping the recorder without finish is not a successful finalization.

The owner must supply budgeted batches and account for writer buffers and
variable payload storage separately. Queue limits bound batch references and
event counts; they are not a stand-alone process byte budget. An OS write
already in progress cannot be cancelled by this worker: after timeout the
worker may still hold its one in-flight batch until the writer returns. It
must not be treated as successful even if late I/O succeeds.

## Traceability

| Requirement | Evidence authored | Status |
|---|---|---|
| REQ-LOG-006 (Accepted) | Explicit construction; independent Trace/recording fan-out and overflow fixture. | Partial: no spill/cache or real files. |
| REQ-LOG-003, REQ-ARCH-013, REQ-CAN-009 (Proposed) | Bounded queue, shared backing, independently continued capture and explicit failure. | Partial: no real format or multi-session budget. |
| REQ-ARCH-031, REQ-TX-015 (Proposed) | Drain, timeout, sticky outcome, distinct write/finalize failure and counters. | Partial: no integrated runtime shutdown or actual file bytes. |
| REQ-LOG-001 (Accepted) | Writer abstraction leaves format choice open; no proprietary intermediary is introduced. | Not implemented: standard selection and independent-reader proof remain required. |

Nine tests exercise ordered and empty drain, queue saturation with independent
Trace, immediate release of queued budget, write/finalize failure, timeouts
during write and finalization, upstream loss, invalid limits, oversized batch
and worker panic. They use a deterministic memory writer and
synchronization channels rather than real disk. Local Cargo/rustfmt were
unavailable in the authoring environment; PR-head Windows/Linux workspace CI
must verify formatting, Clippy, build and tests before merge. No tests are
reported passed until there is actual execution evidence.

Next integration: select the direct standard format, connect generation-scoped
session routing and recording filters (including loss before the recorder queue),
then exercise file growth, rollover, full volume, independent reading and
the four storage combinations. Do not mark DEV-013 or DEV-030 Done on this
worker alone.
