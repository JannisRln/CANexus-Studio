# DEV-033 — Shared typed capture session

Status: In Progress. Branch: `feat/DEV-033-typed-capture-session`.
Base: `e740863967b30b76220fe25ecb7e73ec3ad4a922`.
Scope: `session.rs`, `ingest/payload.rs`, new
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
