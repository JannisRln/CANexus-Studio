# DEV-008 follow-up — managed desktop Trace retention

Depends on the DEV-023 managed RAM Core PR #126. Based on its corrected head plus the already integrated #120 pressure diagnostics. This is a desktop preview increment, not full production Trace acceptance.

## Behavior

- One application-owned ResourceManager is reused across virtual capture sessions. The fixed 512-frame history is replaced by a retention byte budget. Batch-slot limits derive from the actual configured batch charge, including sparse flush capacity. Capture headroom is reserved separately; the retention worker performs bounded pressure relief. A single virtual preview session retains the stopped archive until the next Start. Large archive destruction is off the GUI thread unless thread creation fails; the next capture worker waits for the old charge to drain before starting and can be cancelled during the wait.
- Each Trace view has its own sequence-page anchor. Both default to the latest page. Older/Newer navigate independent bounded pages of at most 2,048 projected events; Jump to Live returns the selected view to its latest page. Equal requests share one projected allocation. Live requests execute on the capture worker. Stopped navigation uses immutable indexed pages; it neither scans the full archive nor waits for a capture lock.
- Filters, sorting and Fixed aggregation apply to the whole retained history (RAM plus available disk spill) through a per-view background query; see [DEV-008-global-trace-query.md](DEV-008-global-trace-query.md). The query yields a capped index of matching event references in sort order; the view pages through it. The Trace keeps the indexed page path, with page-only filtering, only when the view needs no query (chronological, ascending sequence, no filter) or when its source offers no queryable history (offline replay window). Persistent selection across unavailable pages remains production Trace work.
- Capture-only RAM mode is unchanged. No disk history or logging is automatically enabled.

## Resource profile

Set the machine-local environment variable CANEXUS_RAM_MIB before launching. The integer must be at least 16 MiB and fit the address space. Example: 4096 for 4 GiB or 65536 for 64 GiB on a 64-bit build. Invalid values prevent capture rather than silently increasing the budget. The status shows the managed live/total budget.

Linux sets the automatic profile to half the available headroom. It takes
the lower usable estimate from host `MemAvailable` and the remaining
`memory.max - memory.current` for the process cgroup and its reachable
ancestors. Discovery supports the common cgroup v2 mount layout from
`/proc/self/mountinfo`. Cgroup v1 and unavailable or unsupported mount paths
fall back to the host estimate when present. Known headroom below 32 MiB
cannot support the minimum 16 MiB automatic profile, so capture reports an
error. If neither source is available, the fallback is 1 GiB.

Windows presently uses a conservative 1 GiB default unless manually overridden. OS pressure monitoring, a Windows automatic estimate, persistent GUI profile controls and live profile changes remain open. No multi-GiB memory is preallocated; the budget is an application-managed accounting ceiling, not a limit on total process RSS. History deque metadata, GUI projections and other uninstrumented overhead are separate; the production manager still needs these allocations wired. The virtual preview remains a single source and session; its small ingest batches are not the production throughput profile.

## Authored evidence and traceability

| Requirement | Implementation | Test |
|---|---|---|
| REQ-ARCH-007/037, REQ-TRACE-045 | HistoryLimits::from_ingest_budget; app ResourceManager and bounded pressure relief | sparse capacity test, managed 1M history, profile validation |
| REQ-TRACE-021/047/048/054 | TraceHistory::sequence_page, SequenceAnchor, per-pane request | gaps, old/new ranges, bounded page size, latest and trimmed range; stopped archive worker fixture |
| REQ-TRACE-047/048/051/058 | trace_query (engine), trace_query_view (per-view generations, paging, refresh), core trace_query (RetainedView, HistoryProbe), TraceSpill::scan | brute-force equality incl. spill, result cap, cancellation and stale generation, gaps, live refresh, Fixed aggregation, capture loop over a 1M-event query |
| REQ-LOG-006 | No implicit disk access | existing RAM-only virtual worker fixture |

The one-million-event test retains real CAN observations and verifies accounting and projected pages. The 10M and 100M tests are intentionally ignored by ordinary CI; run on suitable memory-equipped 64-bit reference hosts, for example:

    cargo test -p canexus-core --release --test trace_history managed_history_retains_ten_million_frames -- --ignored --exact
    cargo test -p canexus-core --release --test trace_history managed_history_retains_one_hundred_million_frames -- --ignored --exact

These fixtures verify capacity and query correctness, not a measured real-time GUI throughput, RSS target or physical bus benchmark. Native Windows/Linux acceptance and exact-head Rust checks are required before integration. No lifecycle/Verified statuses are advanced. Reconcile BACKLOG, STATUS and coverage on integration to avoid lost parallel work.

### Ten-million-frame retention diagnostic

The optimized Linux fixture on source `a2b43a0562fcf7dfc174f25cb02183e52a588b53`
retained 10,000,000 CAN observations. Its assertions covered complete batch
accounting, zero eviction, bounded latest and middle pages, and release of
the backing charge after dropping history. `managed_history_retains_ten_million_frames`
exited 0 in 2.294 s with peak process RSS 1,411,800 KiB measured by Linux
`wait4`. This was a capacity test on a shared host. The 100-million-event
case, reference throughput and GUI responsiveness still need evidence.
