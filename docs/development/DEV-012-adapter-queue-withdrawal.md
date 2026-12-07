# Scheduler-to-adapter queue withdrawal

**Owner:** `fix/DEV-012-adapter-queue-withdrawal`; in progress.
Depends on integrated #225/#240 (`fe860ce`); scoped DEV-012/DEV-010
safety increment needed for the eventual XCP worker connection.

A scheduler request can be pending even after its one-shot job finished
scheduling. The desktop previously removed only its own outbox entries
and did not withdraw a request already queued in the hardware worker.
This change keeps row and active sequence ownership until unconfirmed
work has ended, and uses the existing targeted scheduler withdrawal API.

The adapter queue reconciles against the authoritative pending request
set plus live arm state, not the bounded cancellation notification
queue. The predicate is a pure lookup on the owning scheduler; no driver
calls or user callbacks run under its lock. Under the same mutex used
to claim jobs, the adapter removes invalid queued requests without
emitting duplicate completion reports. The desktop bridge reconciles
on commands, before dispatch, on report/health processing and on
Stop all safety flags. A stale emission in an existing batch is refused
before being submitted. No new arm or implicit transmit path is created.
Stop all retains the existing armed-state semantics; disarm still
revokes the adapter's arm generation.

**Boundary:** withdrawal guarantees that a removed queue entry cannot
subsequently be claimed by the worker. A worker may already have claimed
a frame before reconciliation, or the driver may already have accepted
it; neither condition constitutes guaranteed recall. The desktop flag,
scheduler cancellation and adapter reconciliation are separate host
operations, not an atomic hardware stop. Physical scheduling latency
is not guaranteed. Late reports must not be interpreted as successful
XCP transactions. There is no automatic retransmission or rollback.
Actual XCP host/worker connection, complete capture-loss correlation,
physical bench evidence and optional protocol features remain separate.

## Verification

Partial REQ-TX-007/008/009, REQ-XCP-004/010. Four new tests cover
authoritative queue withdrawal even after cancellation notifications are
drained, distinction between claimed and unclaimed requests, targeted
one-shot cancellation and central stop, expiry/stale emissions, and
active sequence cancellation after poll. Existing workspace/native
desktop and native hardware ABI contract checks must pass. No changes
to workflow definitions, vendor ABI or dependencies. No full requirement
status promotion.
