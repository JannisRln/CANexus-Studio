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
No task or requirement status is promoted. See the evidence matrix below.

## Evidence matrix

| Requirement | Implemented fixture and authored test |
|---|---|
| REQ-NET-001/014 | Real borrowed Ethernet II frame bytes at 60/1514/9014 octets, same checked producer and generic Trace history; bounded paginated rows match the source, tick, direction, and original capture bytes. |
| REQ-NET-002/003/006 (Proposed) | Trace and independent sink use the same immutable backing. Ethernet frame inspection borrows it; no copy per subscriber. |
| REQ-NET-014 / REQ-ARCH-006/007 | Separate source allocation and inline batch rejection tests, explicit identity of loss, recovery after final lease release. |
| REQ-NET-014 / REQ-NET-007 (Proposed) | Interleaved virtual CAN and Ethernet under one shared budget with explicitly provisioned headroom, stalled Ethernet sink and independent CAN clock domain. |
| REQ-NET-014 | Actual format-independent Recorder worker accepts Ethernet batch references identical to Trace; source loss must fence the recording before finish. Test writer only; not a durable recording format. |
| REQ-NET-014 | Deterministic lifecycle, sparse explicit flush, rejected backward clock, invalid fixture, stopped source and unattempted fixture handling. |

Seven integration tests in `tests/synthetic_ethernet.rs`. Local toolchain
and external git clone were checked and are unavailable; GitHub Actions
must establish Rustfmt, Clippy, build and test evidence on both platforms.
The native validation note requests the extra desktop gate because this
is a capture-related increment.

## Remaining integration

This uses a dedicated deterministic fixture driver around the shared
checked producer, not a second production runtime. Byte payloads are
`Observed<BudgetedBytes>` associated with the Ethernet source contract;
a generic mixed-network discriminator and a common capability registry
are not implemented. FCS is explicitly absent throughout this fixture;
physical capture truncation, malformed capture retention and hardware
metadata are separate. No per-source quota or reservation priority is
introduced; CAN coexistence is demonstrated only with available shared
budget headroom. There is no global overload isolation guarantee when
one source can exhaust all credit. Trace history still limits inline
rows, not independently attributed heap bytes.

The full DEV-033 gate needs common session start/subscribe/stop,
generation rejection, capability registration and disablement, bounded
cross-source admission policies, and comparative CAN performance
evidence. The DEV-017 dependency and existing CAN hot path remain
unchanged. No requirement or backlog task is promoted.
