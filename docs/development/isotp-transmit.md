# ISO-TP deterministic transmission planning

## Scope and requirements

Extends the merged passive receive module (#107) with a headless, single-message
transmit state machine. Only the ISO-TP submodule declaration, new transmit
module, dedicated integration tests and this note are changed. No HAL, session,
GUI, shared manifest, dependency or capture-path changes.

| Requirement | Evidence in this increment | Remaining |
|---|---|---|
| REQ-DIAG-001 (Proposed) | Classic/FD encoding, normal/prefix addressing, 12/32-bit lengths, bounded segmentation, FC encoding/handling, BS and STmin, deterministic TX/FC timeouts. | Integrated active receiver FC scheduler, RX timeouts, hardware and independent interoperability. |
| REQ-DIAG-004 (Proposed) | Typed frame proposals and explicit confirmed-byte progress, failure states. | Raw/derived event correlation and diagnostic UI. |
| REQ-DIAG-006 (Proposed) | No physical transmission path; caller must use authorized service. | Central authorization, session generations, cancellation of queued hardware work. |

## Contracts and implementation decisions

- Caller supplies immutable payload and an explicit maximum size. No heap
  allocation, owned message copy, thread, wall clock or OS-specific API.
- One frame proposal at a time; monotonically increasing indexes are scoped to
  one transfer instance. The caller confirms successful TX completion, not
  enqueue time. Duplicate or wrong confirmations cannot advance progress.
  Never reuse a transfer instance for another generation.
- A full first frame and nonfinal consecutive frames use configured link length.
  Final and single frames use the smallest legal DLC, optionally padded to at
  least eight bytes. FD rounding bytes use the configured padding value.
- FC frames are matched by typed peer ID, addressing and CAN format. The owner
  additionally routes source/channel/direction/generation. Block size zero
  permits all remaining CFs. STmin gates CF-to-CF timing from the previous
  confirmed CF, including across block boundaries. Reserved STmin aborts rather
  than assigning a timing policy. First CF can be proposed after CTS.
- Positive configured timeouts expire at the exact boundary. WAIT refreshes
  the FC timeout only within a finite count per block. Confirmation timeout
  and clock regression are terminal; cancel stops future proposals. Owners
  must poll at deadlines and separately cancel any queued hardware operations.
  A late FC observed before FF confirmation is ignored; the owner must deliver
  events in confirmed transport order. No automatic retry or authorization.
- Reference: [Linux ISO-TP documentation](https://docs.kernel.org/networking/iso15765-2.html).
  This is a conservative implementation profile, not a claim of full
  ISO 15765-2 conformance.

## Verification

Twelve integration tests cover known wire vectors, all legal configured TX lengths,
addressing, padding, 4096-byte transfers, block and sequence wrap, confirmation
and flow timeouts, WAIT bounds, reserved STmin, cancel, clock regression, invalid FC format and stale TX confirmations.
Local Rust/Cargo is unavailable; exact-head Windows/Linux workspace CI is
required. No desktop behavior changes, so pre-merge native CI follows the
Core-only policy in CI.md; post-merge native CI remains required.
Product requirement status remains unchanged. Reconcile shared task/status files
at integration, not in this parallel branch.
