# Owned XCP CAN calibration lifecycle

**Owner:** `feat/xcp-can-lifecycle`; #223 integrated in `383261e`. Scope is headless,
sans-I/O orchestration of the already integrated calibration owner and
central CAN scheduler, not a physical adapter or desktop feature.

`CanCalibration` owns its `CalibrationSession` and uses the endpoint's
validated CTO/DTO limits. An explicit operation admits one CTO through
`TxScheduler` and enters Queued. An original scheduler request with the
exact job, channel, frame and current authorization context receives one
dispatch permit. The live scheduler authorization is rechecked, including
physical confirmation. The adapter report must be routed through this owner
before the corresponding RX; a terminal reply before confirmation fails
closed. The host must serialize report/RX or provide bounded buffering and
loss detection for asynchronous adapters. This ordering limitation is
intentional, not general out-of-order transport support.

Queue and dispatch-to-terminal-response budgets are distinct, inclusive
monotonic deadlines. An adapter confirmation transitions to AwaitingResponse
without extending the deadline. Unsolicited DTO/event/service traffic does
not extend it. Capture loss, disconnect, owner replacement, clock regression,
expired or withdrawn scheduler work, malformed response or adapter failure
permanently invalidates the owner. No retry; a write may already have reached
the ECU. A new owner requires a clean transport correlation boundary.
Unrelated observations and jobs are not consumed.

The scheduler gains targeted withdrawal of active and unconfirmed one-shot
work, a liveness query, central stop generation and dispatch-time authorization
validation. These
are additive APIs; the existing scheduler API and other owners retain
their behavior. Host obligations: exclusive physical routes, one scheduler
instance for the owner's lifetime, route original requests without
modification, enforce cancellation at actual dispatch, do not fall back to
sending a rejected/unclaimed XCP request, drive tick even when no response
arrives (including after central stop), notify owners of context or adapter
changes, and explicitly
invalidate before dropping an owner. Physical TX remains gated by the
actual adapter's capabilities and normal authorization; no hardware path
is implemented here.

## Acceptance evidence

Partial REQ-XCP-001/004/007/008/010 and REQ-TX-007/008/009: ten new tests
in the real DWARF fixture suite cover typed end-to-end calibration through
the central scheduler and virtual ECU, targeted cancellation after poll,
live physical permission/revision changes, queue/confirmation/response
deadlines, unrelated/unsolicited traffic, early responses, duplicate
dispatch, adapter failure/central stop/capture loss, independent owners,
lost DOWNLOAD acknowledgement/readback, stale idle bindings and altered
scheduler requests.
No timing or hardware qualification claim. Existing #223's seven CAN/FD
framing tests are predecessors. No new dependencies. Exact-head workspace
and native validation required before integration. Actual host worker and
physical send/report integration, Ethernet, DAQ, GUI and optional A2L remain
open; no requirement status promotion.
