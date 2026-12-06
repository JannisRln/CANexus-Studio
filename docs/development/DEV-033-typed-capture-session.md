# DEV-033 — Shared typed capture session

Status: In Progress. Branch: `feat/DEV-033-typed-capture-session`.
Base: `e740863967b30b76220fe25ecb7e73ec3ad4a922`.
Scope: `session.rs`, new `session/provider.rs`, new
`tests/ethernet_capture_session.rs` and task-specific notes.
Existing PR #124 remains independent. No GUI, shared status, Trace
history or public plugin ABI changes. The command-permission decision
required by DEV-017 remains open; this is an internal RX-only increment.

Reuse the existing timer, subscriber queues, bounded drain, health and
generation logic for typed CAN and Ethernet sessions. Preserve existing
CAN type names as aliases and keep the CAN frame layout unchanged.
Ethernet uses immutable byte-budgeted storage and explicit source-side
admission errors. No mixed-payload session or physical transmission
is implied. REQ-NET-014 (Accepted, partial), REQ-NET-001 (Accepted),
and proposed REQ-NET-002/003/006/007. No status is promoted.

## Contract

- Existing CAN names are concrete aliases to the monomorphized typed
  runtime. Only CAN and Ethernet have public constructors and input
  submission APIs. No per-observation transport enum or dynamic dispatch
  is added to the CAN hot path.
- Ethernet checks generation, lifecycle, source identity and structural
  frame validity under the same ordered admission lock as CAN. The
  caller assigns sequence numbers and timestamps. Budgeted backing is
  allocated by the session itself, so no foreign lease can be submitted.
  Allocation failures are reported independently of inline staging
  failures and retain the original raw event ID.
- Each transport session owns the same timer, bounded subscriber queues,
  flush and stop/drain algorithm. Generations are unique across both
  typed instantiations using the existing process-local counter.
- The internal built-in provider catalog offers versioned descriptors,
  discovery, explicit opt-in for Ethernet and common start. It rejects
  incompatible versions and disabled selections before worker creation.
  Transport branching occurs at the control boundary, not per event.
- The existing application resource manager can protect CAN from
  synthetic Ethernet exhaustion when the host assigns Ethernet to the
  flexible budget and CAN to the capture budget. This is an explicit
  fixture admission policy, not a new default network priority.

## Authored evidence

| Requirement | Integration test |
|---|---|
| REQ-NET-014 / REQ-NET-001 | Timed sparse flush, 60 and 9014 byte MAC captures, paginated Trace and shared immutable batch backing, preserved raw domain and tick, final lease release. |
| REQ-NET-014 / proposed REQ-ARCH-006/007 | Separate payload and inline budget failures, exact sequence and recovery, rejection before allocation for stale, stopped, unknown and invalid input. |
| REQ-NET-014 / proposed REQ-NET-007 | Concurrent typed session lifetimes, independent CAN and Ethernet clocks, stalled Ethernet subscriber, bounded stop and discarded event counts. |
| REQ-NET-014 | Exhaust common capacity with pinned synthetic Ethernet, reject further Ethernet input, continue CAN in its explicitly protected reserve; release all credits after stop. |
| REQ-NET-014 / proposed REQ-NET-004/010 | Versioned built-in provider discovery and selection; disabled Ethernet and incompatible versions rejected; actual virtual CAN and Ethernet capture started through the catalog. |

Seven integration tests in `tests/ethernet_capture_session.rs`.
Local checks were attempted: no Cargo or rustfmt executable was available,
and GitHub clone failed due to DNS resolution in the execution environment.
Required Windows/Linux workspace and native desktop CI must pass before
integration. No Rust test pass is claimed yet.

## Limitations and next work

The input accepts structurally valid captured MAC bytes without FCS.
No arbitrary physical capture length policy, malformed-frame preservation,
or hardware TX is introduced. Allocation/copy of variable-length data
occurs under the Ethernet session lock; comparative latency/throughput
evidence and a production packet-size policy remain open. The existing
CAN path does not copy Ethernet data. Different typed session instances
have distinct generation identities; there is no heterogeneous batch or
single mixed-network session identity. The provider registry is fixed to
built-ins and is neither a dynamic plugin loader nor an authorization
boundary. The DEV-017 command-permission decision, public service/SDK
contract and common authorization remain open.

PR #124 provides a separate deterministic fixture driver around the
checked producer; after integration, route that fixture's scheduling
through the typed session input rather than maintaining a parallel
production runtime. Complete the end-to-end recorder, provider disablement
and comparative CAN regression gates on the integrated revision before
marking DEV-033 Done. No central task or requirement status is promoted.
