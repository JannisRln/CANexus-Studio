# XCP Ethernet framing

**Owner:** `feat/xcp-ethernet-framing`. Isolated Core increment, based on
`2abaaedf0b43df769b1adc6f96926356b1a1dda0`. No desktop, CAN host, shared
scheduler or project manifest changes. This is the framing prerequisite
for a future XCP Ethernet transport provider.

## Contract

- XCP Ethernet uses a four-byte little-endian LEN/CTR header, independent
  of the protocol byte order. LEN bounds the actual on-wire packet bytes;
  padding is preserved. The caller must know the negotiated padding and
  CTO/DTO policy. Encoding writes into caller-supplied storage and does
  not modify it on error.
- UDP validates all concatenated frames before yielding a borrowed frame.
  The socket owner must reject truncated datagrams and unexpected peers.
- TCP supports arbitrary receive boundaries and coalesced frames with one
  bounded receive buffer allocated at construction. Each push consumes at
  most one frame; the caller must retain the unconsumed suffix. Malformed
  LEN poisons the decoder, incomplete EOF is an error, and no stream
  resynchronization is attempted.
- One receive counter tracker per direction/peer accepts the initial
  counter, checks modulo-65536 continuity, and invalidates on gaps,
  duplicates or reordering. This is a conservative host policy, not a
  transaction ID, retransmission policy or authentication mechanism.
- Callers must validate transport continuity before delivering packets to
  the session; transport errors/loss must invalidate the affected session.
  A new decoder/tracker requires a fresh synchronized transport boundary.
  The caller must separately enforce negotiated CTO/DTO size, actual peer
  identity, socket/capture lifecycle, timeouts and central TX permission.

Wire reference: ASAM MCD-1 XCP, Part 3, Ethernet Transport Layer (TCP/IP
and UDP/IP), LEN/CTR and multiple-frame transport; see also Vector
XCPlite's transport message padding documentation. No external code
copied and no new dependencies.

## Traceability and acceptance

| Requirement | Evidence in `xcp::ethernet_transport::tests` | Status |
|---|---|---|
| REQ-XCP-001 / REQ-XCP-005 | Little-endian header independent of ECU endian, exact framing virtual ECU CONNECT/SHORT_UPLOAD/DISCONNECT, UDP concatenation and TCP fragmented/coalesced framing | Partial implementation; CI pending |
| REQ-XCP-005 | Zero/oversize length, malformed UDP suffix, output capacity, incomplete EOF, maximum wire length and bounded TCP capacity | Partial implementation; CI pending |
| REQ-XCP-007 / REQ-XCP-008 | Independent direction counter state, wrap, gap and duplicate rejection | Framing subset only; CI pending |

Ten deterministic unit tests, including the end-to-end logical virtual
ECU fixture. No local Rust toolchain was available; exact-head Windows
and Linux workspace CI must verify formatting, Clippy, build and tests.
No requirement status changes.

## Remaining scope

No live UDP/TCP socket provider, endpoint configuration, scheduler or
desktop integration, physical ECU qualification, DAQ, seed/key, automatic
reconnection or padding negotiation is included. This module is not an
authorization boundary by itself. Integrate with the shared application
service and preserve independent per-endpoint session state before
claiming Ethernet support. Full REQ-XCP-005 remains open.
