# DEV-033 — Borrowed Ethernet frame inspection

Status: In Progress (independent prerequisite, not the full DEV-033 gate).
Branch: `feat/DEV-033-ethernet-frame-view`.
Base: `add12260c20657ebe138f70babf422d4caa162b6`.

Ownership: `crates/canexus-core/src/event.rs` (module declaration only),
`src/event/ethernet.rs`, `tests/ethernet_frame.rs` within canexus-core,
and this note. PR #99 owns variable-payload budget accounting; this work
does not edit ingestion, session, CAN, Trace history, GUI, requirements,
workspace manifests, BACKLOG or STATUS. The borrowed view can inspect
storage supplied by the future Ethernet source without allocating or
selecting its ownership representation.

## Scope and acceptance

- REQ-NET-001 (Accepted), REQ-NET-014 (Accepted, partial prerequisite):
  typed Ethernet link-layer inspection independent of the CAN frame model;
  Ethernet II and IEEE 802.3 length fields, source/destination MAC addresses,
  up to two 802.1Q/802.1ad tags, exact borrowed frame and payload bytes.
- Proposed REQ-NET-002/003/006: use the existing typed observation envelope
  without changing it; parse borrowed bytes with no per-frame heap
  allocation or payload copy. Preserve the length/type distinction and
  avoid guessing whether Ethernet II trailing bytes are padding.
- Test explicit errors for short headers, incomplete VLAN tags, reserved
  type/length values, excessive tag nesting and short 802.3 payloads.
  FCS presence is explicit, never inferred; optional CRC checking must
  distinguish absent, valid and invalid FCS.
- Test payloads larger than 64 bytes, jumbo payloads, zero-copy slice
  identity, both length/type boundaries, VLAN bitfields, padding,
  provenance and all truncated header prefixes.

This is a receive-side view of captured MAC bytes, not a wire-transmission
validator. Minimum physical frame size, MTU policy, snaplen/original length,
hardware VLAN stripping, LLC/SNAP decoding, protocol parsing and physical
NIC capture are not selected here. Only 0x8100 and 0x88a8 are interpreted as
tag protocol identifiers; additional TPIDs and deeper nesting are outside
this scope. Reserved VLAN IDs are preserved for inspection. FCS validation
is opt-in, not part of the parse hot path.

The full DEV-033 gate still depends on DEV-017 and the integration of
budgeted backing, common session/capability services, consumer isolation,
generic queries, recording-contract sink, clock/generation behavior and
comparative CAN performance evidence. No task or requirement is marked Done.

## Verification

Local Rust/Cargo/rustfmt and external git clone are unavailable in this
execution environment. The exact branch-head Windows/Linux workspace CI
must establish Rustfmt, Clippy, build and test results. No passing Rust
check is claimed before that evidence exists.
