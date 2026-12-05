# Virtual read-only XCP ECU and deterministic link

**Ownership:** `feat/xcp-virtual-ecu` (independent XCP workstream).
**Base:** `2bf6fa6daae8ec02d30d31a5d5200ab47efcd129`, after verified
integration of [#110](https://github.com/JannisRln/CANexus-Studio/pull/110).
**State:** implementation in progress; exact-head workspace CI and integration
evidence required. DEV-015 remains post-v1.

## Scope and acceptance boundary

The virtual ECU implements normal CONNECT, GET_STATUS, single-CTO SHORT_UPLOAD
and DISCONNECT against caller-owned immutable fixture bytes. It intentionally
has no physical I/O, host pointer access, hidden address conversion, writes,
seed/key bypass, background task or new dependencies. Unsupported commands
return a negative response when connected; disconnected non-CONNECT packets
are ignored. The XCP 1.x error-code assignments are cross-checked against the
[pyXCP protocol definitions](https://github.com/christoph2/pyxcp/blob/master/pyxcp/types.py).
This is a supported simulation subset, not an ASAM conformance claim.

The simulator-specific memory mapping uses element-addressed regions, sorted
by extension and base, with whole elements, checked 32-bit wire address bounds
and no overlaps. It accepts up to 256 regions and performs binary search, so
lookup cost is bounded independently of fixture byte size. Reads must fit a
single region and one CTO. A locked CAL/PAG resource reports protection and
rejects reads; a denied region cannot be read. The fixture data is immutable.
All responses fit a fixed 255-byte buffer; there is no heap allocation in
the simulated request path. These are structural properties, not benchmark
measurements.

The exclusive virtual link owns both client and ECU. Each synchronous exchange
has an explicit simulated round-trip duration and deadline. It can drop the
request, lose the reply after ECU processing, or disconnect before delivery.
A response exactly at the deadline succeeds. Timeout or disconnect invalidates
the client and cannot leave an old response queued. Explicit recovery resets
the ECU connection and replaces the client; it is valid only because this link
owns the whole virtual delivery boundary. Real CAN/Ethernet recovery requires
its own synchronization, routing, authorization and monotonic deadline service.
No production transport/SDK contract is introduced prematurely.

## Requirements traceability

| Requirement | Implementation | Test evidence to verify |
|---|---|---|
| REQ-XCP-001, REQ-XCP-005 (Proposed) | Logical transport-neutral virtual exchange | Golden raw server requests and full client/server lifecycle; no physical adapter yet. |
| REQ-XCP-007 (Accepted), REQ-XCP-008 (Proposed) | Independently owned virtual endpoint and fixture | Independent endpoint memory and recovery test; A2L/identity binding not implemented. |
| REQ-XCP-ELF-001 (Proposed) | Fail-closed simulated recovery | Lost request/reply, deadline boundary, disconnect and explicit recovery tests; no ELF binding yet. |
| REQ-XCP-ELF-002, REQ-XCP-ELF-007 (Proposed) | Bounded mapped-address read, resource and region rejection | Raw endian fixtures, six-mode round trips, boundary, locked/denied access, malformed and unknown command tests. |
| ADR-007 acceptance test 8 | Read-side simulated ECU workflow | Read and error wire checks; write side and symbol resolution are not covered. |

The twelve integration tests in `tests/xcp_virtual_ecu.rs` include independent
golden packets as well as end-to-end client/server round trips, all six
endianness/granularity combinations, region validation/overflow and maximum
CTO, fault delivery and multiple endpoint isolation. Existing XCP session
tests remain unchanged. No requirement or backlog task is promoted.

Local Rust tooling is unavailable. The Core-only PR requires exact-head
Windows/Linux workspace Rustfmt, Clippy, locked builds, all-target tests and
project-state validation under [CI policy](CI.md). No desktop-visible change;
the isolated PR does not require the native opt-in. Core integration still
requires exact-main workspace/native verification. Shared status and backlog
updates are reserved for coordinated integration.

Next: identity discovery and artifact compatibility, followed by a production
authorized transport adapter and guarded write operations.
