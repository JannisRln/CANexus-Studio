# XCP read-only CTO session foundation

**Ownership:** `feat/xcp-readonly-cto-session`, independent Core protocol work.
**State:** implementation increment in progress until exact-head CI and integration
evidence. The backlog currently has no dedicated XCP session task; DEV-015 is
post-v1 signal generation and is not changed by this increment.

## Scope and design

- Normal CONNECT, GET_STATUS, single-CTO SHORT_UPLOAD and DISCONNECT, XCP
  protocol major version 1. Retain negotiated resource/communication flags,
  transport/protocol major versions, byte order, address granularity and separate
  CTO/DTO limits.
- Transport-neutral logical payloads: no CAN IDs, Ethernet headers, scheduling,
  physical I/O, allocation, dependencies or GUI types. A caller supplies an
  exclusively routed endpoint, validated mapped XCP address, normal access
  checks, deadlines and transmit authorization. The wire address is not
  automatically interpreted as a host address or dereferenced.
- One outstanding request. Positive responses are decoded in its command
  context; negative responses preserve raw error and originating command.
  Unsolicited DTO, service and event packets retain their bytes and cannot
  complete a command. Session-terminated events and synchronization errors
  invalidate the instance.
- On malformed/unexpected packets, transport loss, timeout or uncertain
  cancellation, the session fails closed. A new instance requires a fresh
  transport synchronization boundary; simply resetting the local state would
  allow a late, untagged XCP reply to satisfy a different command.
- The adapter chooses exact-length or trailing-padding framing explicitly.
  Known-length read results borrow only the expected data, never padding.
  Packets must fit negotiated limits. If a link pads above that limit, the
  adapter must normalize its payloads first.
- Byte, word and dword elements use negotiated response alignment and counts.
  Single-CTO limits are enforced before encoding; no block-mode transfers,
  guesses about ECU address mapping, automatic retries or security bypass.

Protocol layout cross-checks: [ASAM XCP overview](https://www.asam.net/standards/detail/mcd-1-xcp/wiki/),
[pyXCP protocol type definitions](https://github.com/christoph2/pyxcp/blob/master/pyxcp/types.py)
and [Scapy response format descriptions](https://github.com/secdev/scapy/blob/master/scapy/contrib/automotive/xcp/cto_commands_slave.py).
These are interoperability references, not imported source or a conformance claim.

## Requirements traceability

| Requirement | Implementation | Evidence / limitation |
|---|---|---|
| REQ-XCP-001, REQ-XCP-005 (Proposed) | Independent session/CTO layer | Transport-independent fixtures; actual CAN and Ethernet adapters and profile decisions remain open. |
| REQ-XCP-007 (Accepted), REQ-XCP-008 (Proposed) | Independent session instances | Two-session test; no A2L/ECU identity discovery or endpoint binding service yet. |
| REQ-XCP-ELF-002, REQ-XCP-ELF-007 (Proposed) | Bounded mapped-address read and typed failures | Golden wire fixtures, endian/alignment matrix, negative responses and length limits; actual ELF resolver, normal permissions and transport integration remain open. |
| REQ-XCP-ELF-001 (Proposed) | Permanent invalidation after loss of correlation | Timeout, unexpected response and session-terminated fixtures; complete artifact/session binding invalidation remains open. |

No requirement is marked Implemented or Verified. No write command, A2L parser,
GET_ID identity checking, DAQ, seed/key, physical transport, automatic calibration,
or full application workflow is included. XCP-driven signal generation is not v1.

## Verification

The integration suite `crates/canexus-core/tests/xcp_session.rs` contains 11
deterministic tests covering golden packets, both byte orders and all three
granularities, independent CTO/DTO budgets, padding, ECU errors, interleaved
unsolicited packets, timeout/recovery, invalid negotiated values, malformed
packets, unexpected replies and independent sessions.

Local Rust tooling is unavailable in this session. Exact-head GitHub Actions
Rustfmt, Clippy, workspace build and tests on Windows and Linux are required
before merging. No hardware interoperability or timing benchmark is claimed.
Shared BACKLOG/STATUS updates must be reconciled after integration rather than
overwriting other active work.

Next increment: introduce exclusive logical endpoint routing with transport
authorization, explicit deadlines and a verified recovery boundary; then use the
same layer for simulated ECU identity discovery and artifact compatibility.
