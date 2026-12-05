# DEV-033 — Synthetic Ethernet source

Status: In Progress, isolated prerequisite of REQ-NET-014.
Branch: `feat/DEV-033-synthetic-ethernet-source`.
Base: `2bf6fa6daae8ec02d30d31a5d5200ab47efcd129`.

Ownership: `event/ethernet.rs` (module declaration only),
`event/ethernet/synthetic.rs`, `tests/synthetic_ethernet.rs` in canexus-core,
and this note. PR #119 owns shared budget/session changes. No change to
existing CAN, session, ingest, GUI or shared status files.

Scope: deterministic single-use source of valid MAC captures without FCS,
manual clock advancement, stable source-local sequences, checked payload
admission, bounded typed fan-out and explicit source-local loss snapshots.
Integrate the frame view (#109) with the checked byte producer (#99).
The fixture input is caller-owned and not charged to the runtime budget;
only captured backing and batch storage are charged. No physical NIC or
TX; fixture TX direction describes an observation, not an actual send.

REQ-NET-001/014 (Accepted, partial); proposed REQ-NET-002/003/006/007.
Common session/capability registration remains blocked by DEV-017 and
requires separate work. The wrapper is a deterministic proof driver, not
a parallel production session host. It does not expose a public SDK ABI.
No task or requirement status is promoted. Tests and CI evidence follow.
