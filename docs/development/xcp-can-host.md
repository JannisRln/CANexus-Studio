# Multi-ECU XCP CAN host routing

**Owner:** `feat/xcp-can-host`; depends on #225. This isolated Core
increment supplies the integration contract for the common capture/adapter
worker, without modifying concurrently owned desktop files or adding I/O.

`CanHost` owns at most 64 independently configured calibration sessions.
It registers both request and response IDs on each logical CAN channel
conservatively across sources, because a scheduler request carries a
channel but not a source. Incoming frames still match exact source,
channel, direction and identifier representation. Duplicate endpoint IDs
or overlapping routes fail before an operation can start. The router
must see **all** scheduler requests before actual adapter dispatch; a
foreign job using a reserved ID is withdrawn as a whole. Rejected XCP
requests must never fall back to ordinary TX. Non-XCP traffic continues
through normal live authorization. Physical route aliases, already
dispatched traffic, and the clean adapter/capture boundary remain host
responsibilities. There is intentionally no route reuse or removal API
inside a live host; invalidated owners retain their reservations.

The host routes original scheduler job/request IDs and live per-owner
authorization. It buffers at most one full terminal RX observation per
owner **after** the dispatch permit but before the matching adapter
success report. A successful report releases that packet using its
original event ID/timestamp. Failure, a duplicate terminal response,
pre-dispatch response, capture loss, stale context, central stop or
timeout invalidates the affected owner and discards the buffer. This
supports asynchronous report/RX ordering without unbounded queues or
correlating by payload alone. XCP CAN has no transaction ID: a caller
must drain the previous capture/adapter boundary, preserve source order
and exclusively reserve the physical route. This does not claim that a
late wire packet can be distinguished from a valid reply after an
unsynchronized reconnect. No automatic retries.

The host provides typed owned completion/unsolicited events, retaining
the exact original CAN observation, per-owner status and the earliest
deadline for the worker wake-up. `tick` drives all owners and reports each
failed owner once; source loss invalidates all owners for that source
without cancelling independent sources. Explicit invalidation precedes
host disposal. The caller must enforce hardware cancellation/arm epochs
at actual dispatch and route adapter reports, capture gaps and timers.
A scheduler cancellation alone cannot retract a frame already given to
hardware. The desktop capture worker and project loading are not wired
to this API yet; physical TX remains subject to hardware qualification.

## Acceptance evidence

Partial REQ-XCP-001/004/007/008/010 and REQ-TX-007/008/009: eight portable
tests cover bounded route registration, duplicate IDs and aliased sources,
mixed report/RX order and preserved provenance, negative and duplicate
responses, stale pre-dispatch and late replies, reserved-route exclusion,
independent source recovery and context changes, complete ELF/DWARF
calibration through the scheduler and virtual ECU, and deadline/missing
authorization handling. Existing #223/#225 tests remain. No new
dependencies or full requirement promotion. Exact-head workspace and
native desktop checks are required before merge. Physical worker
integration, Ethernet, DAQ, GUI and optional A2L remain open.
