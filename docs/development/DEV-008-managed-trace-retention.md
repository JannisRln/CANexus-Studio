# DEV-008 follow-up — managed desktop Trace retention

Depends on the DEV-023 managed RAM Core PR #126. Based on its corrected head plus the already integrated #120 pressure diagnostics. This is a desktop preview increment, not full production Trace acceptance.

## Behavior

- One application-owned ResourceManager is reused across virtual capture sessions. The fixed 512-frame history is replaced by a retention byte budget. Batch-slot limits derive from the actual configured batch charge, including sparse flush capacity. Capture headroom is reserved separately; the retention worker performs bounded pressure relief. A single virtual preview session retains the stopped archive until the next Start. Large archive destruction is off the GUI thread unless thread creation fails; the next capture worker waits for the old charge to drain before starting and can be cancelled during the wait.
- Each Trace view has its own sequence-page anchor. Both default to the latest page. Older/Newer navigate independent bounded pages of at most 2,048 projected events; Jump to Live returns the selected view to its latest page. Equal requests share one projected allocation. Live requests execute on the capture worker. Stopped navigation uses immutable indexed pages; it neither scans the full archive nor waits for a capture lock.
- Filters, sorting and Fixed aggregation apply to the current projected page only. This is explicitly labeled. Global filtering, indexed sorted results, and persistent selection across unavailable pages remain production Trace work.
- Capture-only RAM mode is unchanged. No disk history or logging is automatically enabled.

## Resource profile

Set the machine-local environment variable CANEXUS_RAM_MIB before launching. The integer must be at least 16 MiB and fit the address space. Example: 4096 for 4 GiB or 65536 for 64 GiB on a 64-bit build. Invalid values prevent capture rather than silently increasing the budget. The status shows the managed live/total budget.

On Linux the automatic profile uses half of the host-reported MemAvailable estimate when usable; otherwise it falls back to 1 GiB. Windows presently uses a conservative 1 GiB default unless manually overridden. OS pressure monitoring, a Windows automatic estimate, persistent GUI profile controls and live profile changes remain open. No multi-GiB memory is preallocated; the budget is an application-managed accounting ceiling, not a limit on total process RSS. History deque metadata, GUI projections and other uninstrumented overhead are separate; the production manager still needs these allocations wired. The virtual preview remains a single source and session; its small ingest batches are not the production throughput profile.

## Authored evidence and traceability

| Requirement | Implementation | Test |
|---|---|---|
| REQ-ARCH-007/037, REQ-TRACE-045 | HistoryLimits::from_ingest_budget; app ResourceManager and bounded pressure relief | sparse capacity test, managed 1M history, profile validation |
| REQ-TRACE-021/047/048/054 | TraceHistory::sequence_page, SequenceAnchor, per-pane request | gaps, old/new ranges, bounded page size, latest and trimmed range; stopped archive worker fixture |
| REQ-LOG-006 | No implicit disk access | existing RAM-only virtual worker fixture |

The one-million-event test retains real CAN observations and verifies accounting and projected pages. The 10M and 100M tests are intentionally ignored by ordinary CI; run on suitable memory-equipped 64-bit reference hosts, for example:

    cargo test -p canexus-core --release --test trace_history managed_history_retains_ten_million_frames -- --ignored --exact
    cargo test -p canexus-core --release --test trace_history managed_history_retains_one_hundred_million_frames -- --ignored --exact

These fixtures verify capacity and query correctness, not a measured real-time GUI throughput, RSS target or physical bus benchmark. Native Windows/Linux acceptance and exact-head Rust checks are required before integration. No lifecycle/Verified statuses are advanced. Reconcile BACKLOG, STATUS and coverage on integration to avoid lost parallel work.

On Linux, automatic sizing uses the lower of `/proc/meminfo` `MemAvailable` and
the remaining `memory.max - memory.current` across the process cgroup and its
reachable ancestors. Discovery supports the common cgroup v2 mount layout in
`/proc/self/mountinfo`; escaped mount paths, unusual bind-mount layouts, and
other cgroup versions may leave cgroup telemetry unavailable, in which case
host `MemAvailable` (or the 1 GiB fallback if all telemetry is unavailable) is
used. Set `CANEXUS_RAM_MIB` to select an explicit profile. Known headroom below
16 MiB produces a startup error instead of selecting the fixed fallback.
