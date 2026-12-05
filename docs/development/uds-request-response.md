# Transport-independent UDS request/response core

## Scope and ownership

Independent headless UDS increment, based on the merged ISO-TP TX foundation
(#122). The transaction consumes application PDUs and transport lifecycle observations,
not CAN frames. Merged #132 permits real ISO-TP peer integration tests without
coupling the UDS module to CAN. Owns
only the root module declaration, new UDS module, dedicated unit/peer integration tests and this note. No GUI, session, HAL, shared manifest, capture or shared status changes.

| Requirement | Evidence | Remaining |
|---|---|---|
| REQ-DIAG-002 (Proposed) | Bounded request/response transactions, P2/P2*, pending/negative semantics, send and response transfer deadlines. | Authorized session/transport binding and independent interoperability. |
| REQ-DIAG-003 (Proposed) | Typed session control, Tester Present, single DID read/write, DTC count/list/clear requests and responses. | Persistent session/S3 scheduling, multi-DID schemas and additional services. |
| REQ-DIAG-004/009 (Proposed) | Original application bytes, typed replies and NRCs. | Raw-frame provenance, ECU identity, timings UI and route correlation. |
| REQ-DIAG-007 (Accepted) | Shared raw and structured request representation. | Form/browser GUI and end-to-end equivalence acceptance. |
| REQ-DIAG-006 (Proposed) | Explicit proposal/confirmation, no automatic retries or physical transmission. | Shared authorization and transport scheduler. |

## Contracts and profile

- One physical ECU route and one outstanding request per instance. The owner
  must validate authorization, source/channel/generation and transport
  identity. Same-SID/echo stale responses are indistinguishable on the wire;
  an owner must isolate stale work. No functional addressing, suppression
  of positive response, implicit retries or bus access.
- Borrowed request/response slices and caller-owned typed encoding storage.
  Configured request/response limits are checked; transport admission must
  bound reassembly before delivering complete PDUs. No allocations or threads
  in this module.
- P2 begins at successful complete request-PDU confirmation, not enqueue
  or individual CAN frame. For segmented responses a matching start
  notification ends P2/P2* and starts an independent bounded transfer
  deadline; otherwise a complete PDU is the response observation. The owner
  delivers ordered transport events on a common monotonic clock.
- Matching NRC 0x78 restarts P2* after complete reception, subject to finite
  pending count and absolute overall timeout from construction. Other valid
  NRCs are final negative outcomes, preserving unknown codes. Unrelated SIDs
  do not refresh deadlines; malformed or wrong-echo matching replies fail
  closed. Deadlines are inclusive. Cancellation/gap/transport failure do not
  cancel queued hardware by themselves.
- Typed profile: single DID with nonempty record, modern six-byte session
  response with P2 in ms and P2* in 10 ms units, Tester Present without
  suppression, DTC 0x19 subfunctions 1/2 and 0x14 24-bit group (no optional
  memory selection). Server-advertised timings are decoded, not silently
  applied. Raw mode uses explicit echo matching and retains the original
  PDU. Exact supported profiles remain an open product decision.
- Security access provider, flashing, S3, UDS ECU simulation, DoIP, and
  session/hardware authorization are out of scope. No ISO 14229 conformance
  or vendor compatibility claim. No requirement marked Done/Verified.

## Verification

Thirteen integration tests cover known wire vectors, typed/raw response
agreement, buffer limits, NRC handling, P2/P2* and transfer boundaries,
bounded pending, cancellation, route/service isolation, stale/malformed
responses, DTC records and a borrowed 4096-byte response.
Local Rust tools are unavailable; exact-head Windows/Linux workspace CI
must verify the change. Native post-merge CI follows CI.md.

Four additional virtual-wire tests use the merged ISO-TP sender and active
receiver in both directions. They cover normal/prefix addressing and Classic/FD,
4096-byte DID replies after NRC 0x78 with response start before P2* and completion
after it, segmented request confirmation, final NRCs and missing CF failure.
The scripted peer is a test fixture, not a persistent virtual UDS ECU or live
session/HAL integration. The production UDS module remains transport independent.
