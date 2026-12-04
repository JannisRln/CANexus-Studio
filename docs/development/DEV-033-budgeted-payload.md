# DEV-033 — Variable payload budget foundation

Status: In Progress, isolated prerequisite only. Base: `33c078c10926b0872ea9f04aec79029b8efbb72f`.
Branch: `feat/DEV-033-budgeted-payload`. Ownership: `ingest.rs` export/documentation,
`ingest/budget.rs` lease identity, new `ingest/payload.rs`, `crates/canexus-core/tests/variable_payload_history.rs`
and this evidence document. No changes to session,
CAN frame, public SDK, Trace history, GUI, requirements or central backlog.

## Contract

REQ-NET-014 (Accepted), REQ-ARCH-006/007: typed variable-length payloads
must participate in bounded shared byte accounting. A move-only
`BudgetedBytes` owns its backing storage and a lease on the same
`BatchBudget`. The checked `BudgetedPayloadIngest` producer enforces lease
identity against its inline batch budget before staging. Generic `BoundedIngest`
only accounts inline storage and does not provide this guarantee. It reserves bytes before
allocating, rejects unexpected excess capacity, releases the charge only
after storage is dropped, and can move into existing typed shared batches.
Consumers share the immutable batch rather than cloning payloads.
No extra dependency or CAN hot-path change is introduced.

| Evidence | Status |
|---|---|
| Exact payload, zero length, budget denial and drop release | Unit tests authored; CI pending |
| Two subscribers retain the same variable-length backing after producer shutdown | Unit test authored; CI pending |
| Failed batch admission releases the moved payload reservation | Unit test authored; CI pending |
| Foreign budget (equal limit) rejected before initial staging and during an active batch; credits released | Regression test authored; new-head CI required |
| Generic Trace pages and eviction preserve payload and charge while a separate consumer pins storage | Integration test authored; CI pending |

Managed bytes exclude allocator overhead. Allocation failure and unexpected
allocator-provided excess capacity are rejected; transient allocator behavior
is not a process-RSS guarantee. Pre-admission payload failures must be
reported by the future source, not attributed to already accepted ingestion
events. A mismatched lease is explicitly rejected as a pre-admission error and
must be reported by the routing/source owner. No foreign backing can enter the
checked producer; the generic producer is intentionally unchanged. The public
SDK is not stabilized by this type.

Remaining DEV-033 proof: deterministic Ethernet provider, scoped session and
capability contracts, byte-aware generic retention/query, consumer-specific
loss isolation with independent CAN progress, recording-contract sink,
clock/generation checks and comparative performance. Do not mark DEV-033 or
REQ-NET-014 complete on the basis of this increment.

Local Cargo, rustfmt and independent executable reviewer are unavailable in
this session. Exact-head Windows/Linux CI and independent review remain required.
