# DEV-023 follow-up — managed RAM admission

Status: implementation on a feature branch; verification pending. The completed DEV-023 prototype status is historical and does not imply completion of the application-wide resource manager. Owner direction confirmed 2026-12-05; see [ADR-011](../requirements/22-adr-011-high-performance-core-architecture.md#managed-ram-admission-and-retention-policy).

## Contracts

- `MemoryProfile` validates a machine-local managed byte ceiling and disjoint capture/recorder reserves. Automatic sizing consumes a host-supplied available-memory estimate; manual sizing accepts multi-GiB profiles without preallocating that capacity.
- One `ResourceManager` per application instance creates cloneable capture, recorder and flexible budget handles. Flexible allocations share common capacity. Critical allocations may split a single reservation between common capacity and their own protected reserve. Independent managers are independent admission domains and must not be used per session.
- Existing `BatchBudget` and variable-payload APIs remain compatible. The managed capture budget travels with the backing allocation across all batch references. Additional writer/cache allocations hold a `MemoryReservation` until their backing capacity has been freed. This is cooperative accounting, not an allocator or an RSS cap.
- `available_bytes` estimates effective current admission headroom across classes. `TraceHistory::trim_for_headroom` lets the history worker release a bounded number of oldest whole batches and recheck actual headroom after each. `trim_to` supports explicit retention bounds. Neither changes capture-loss counters, sequence ordering guards, configured append limits or disk policies. A remaining consumer can pin an evicted allocation.
- Admission and release use atomics, no mutex, blocking I/O, or allocation of a separate lease object. The manager adds work at allocation boundaries; no throughput claim is made without a benchmark. Under racing allocations, admission is conservative and may fail even when a subsequent attempt would succeed. Pool peaks include provisional charges; they are not a simultaneous global peak.

## Traceability (partial)

| Requirement | Code | Authored evidence |
|---|---|---|
| REQ-ARCH-006/007/037 | `ingest/budget.rs`: MemoryProfile, ResourceManager, BatchBudget, MemoryReservation | protected reserve isolation, split reservation/rollback, shared clone identity, concurrent class admission, 64 GiB accounting without allocation |
| REQ-TRACE-045 / REQ-ARCH-007 | `trace_history.rs`: trim_to, trim_for_headroom | typed ingest/Trace integration: retention provenance, cursor invalidation, bounded pressure relief, pinned lifetime and resumed capture |
| REQ-LOG-006 | No implicit disk access in the memory APIs | RAM-only semantics preserved; production recorder/cache routing remains outside this increment |

## Handoff and remaining gates

PR #120 owns desktop capture pressure presentation. This branch does not change desktop source, recorder worker, session host, protocol APIs or shared manifests. After the Core contract is verified, coordinate DEV-008/009/013/028/030: instantiate one manager at the application boundary, wire all producers and writer/cache allocations, implement host available-memory detection and local profile persistence/UI, derive retained byte and metadata limits from the profile, and schedule pressure relief away from the capture and UI threads. Prioritize expendable caches before Trace history; bound pinned queries and reserve staging headroom. The protected capture reserve cannot prevent capture-class pinned batches themselves from exhausting the budget.

Full large-history GUI queries, real OS memory-pressure feedback, actual allocation failure/recovery, cross-session fairness, automated 1/10/100-million-event runs, Windows/Linux reference measurements and native workflows remain open. No benchmark or production GUI acceptance is claimed. Keep shared BACKLOG/STATUS reconciliation for integration to avoid overwriting concurrent work.

Local Rust toolchain unavailable in the connector environment. Rustfmt, Clippy, locked builds and all-target tests require exact-head CI evidence before integration. No Done or Verified status is changed.
