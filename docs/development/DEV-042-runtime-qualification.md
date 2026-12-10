# DEV-042 — CPython runtime qualification

Status: In Progress, independent runtime qualification increment.
Owner: Agent 5 (runtime/performance). Branch: feat/DEV-042-runtime-qualification.
Base: de2bab66bbd97f2825fbbd94330a343874074ad3.
Canonical scope: [REQ-SCR-027–041](../requirements/08-scripting-automation.md).
No requirement is promoted to Verified.

## Contract and limits

The host-local Rust RuntimeSelection/RuntimeProbe contract resolves Standard,
Performance and High Performance independently of script source and permission
grants. A caller supplies the explicitly selected absolute interpreter path,
expected ABI/machine/word size, exact imported package versions and independently
qualified host capabilities. Preserve venv paths. Do not treat package metadata
alone as ABI validation. The probe checks explicitly requested imports; it does
not prove every package operation or prove that a binary is trustworthy.

Standard prefers the portable JSON baseline; Performance and High Performance
prefer typed CAN only when independently qualified. Required missing features
fail rather than silently downgrade. All currently resolved item and byte
preferences preserve 32 items / 65,536 bytes; capture-owned flush behavior is
unchanged. High Performance requires explicit enforceable CPU and memory
budgets. Affinity and lower priority are opt-in and rejected if unavailable.
These are **resolution contracts**, not claims of applied host resource limits.
The existing launch path does not yet consume this selection; GUI/CLI local
persistence and supervisor enforcement remain integration work. No experimental
runtime is automatically selected. No permissions are added or changed.

The managed worker exposes explicit worker-local instrumentation:

```python
from canexus import runtime

with runtime.observe(gc_thresholds=(500, 7, 7)) as metrics:
    # ordinary trusted Python computation; no special language
    pass

print(metrics)
```

Thresholds are optional; normal GC is the default. Changes are interpreter-wide
during the context and restored even on exceptions. Only one observation at a
time; no automatic tuning, no global GC disable. Metrics cover GC pause count,
total/max GC pause and process CPU/wall time over that context. They are
cooperative observations, not externally enforced limits or delivery timestamps.
A process killed by the supervisor has no surviving Python GC state.
Do not use this facility as a security or containment boundary.

ArtifactCompatibility keys exact source digest, runtime identity, compiler,
target, CPU features, flags, signature and dependency versions. The key is
versioned; it does not authorize or load artifacts. A quota-bound, trusted local
cache and cancellable compilation adapter remain open. No native artifacts or
runtime configuration are written into an ECU repository.

## Reproduce

Run from the application repository, using preinstalled, owner-approved
interpreters. The coordinator uses isolated mode, disables bytecode writes,
runs candidate processes in a temporary directory, applies a wall-time timeout
and writes JSON to stdout. Never install packages automatically.

Linux example:

```sh
python -I -B scripts/benchmark_python_runtime.py --python baseline=/usr/bin/python3 --repeats 30 --items 16384 --batch-size 32 --workers 2
/path/to/venv/bin/python -I -B scripts/benchmark_python_runtime.py --probe --package numpy
```

Windows PowerShell example:

```powershell
$python = (Get-Command python.exe).Source
& $python -I -B scripts/benchmark_python_runtime.py --python "baseline=$python" --repeats 30 --items 16384 --batch-size 32 --workers 2
```

Compare multiple explicit --python LABEL=ABSOLUTE_EXECUTABLE arguments.
Request --package numpy or --package numba only in preconfigured environments.
--package Cython and --package mypyc report import/version evidence; neither
compiles automatically. Use --kernel module:function for an explicitly trusted
prebuilt Cython, mypyc, PyO3 or Rust extension accepting the same integer list
and returning its exact sum of squares. Report its build provenance separately.
Failed requested imports or kernel comparisons yield diagnostics and a nonzero
exit. Numba first call includes compilation; NumPy and Numba array conversion
is measured separately. Repeated fresh process startup does not mean an
OS cold page cache. Synthetic callback dispatch excludes IPC, queues and capture.
The harness reports process CPU, current/peak RSS where available, and GC pause
aggregates; it does not measure OS containment. CPU duration is a raw nonnegative
process-clock delta; short workloads can legitimately measure zero, especially
on Windows. Reports include `cpu_clock_resolution_ns` (the runtime-reported
clock resolution rounded up to nanoseconds, not a measured scheduler tick).
Compare longer workloads for CPU cost; never substitute wall time or invent a
positive sample. No timing threshold is enforced on shared CI runners.

## Preliminary local evidence — 2026-12-09

A separately executed microbenchmark matching the harness integer sum-of-squares
fixture: Linux 6.18.64 x86_64, glibc 2.41, CPython 3.13.5/GCC 14.2.0,
NumPy 2.3.5, Numba 0.65.1; 16,384 integers, 30 measured repetitions, one
worker, no capture or recording. All results checked against the exact
integer sum. This is not a full harness run or an exact-commit CI result.

| Kernel | First call (ms) | P50 steady (ms) | P99 steady (ms) | Preparation note |
|---|---:|---:|---:|---|
| Python loop | 0.612 | 0.578 | 0.867 | list already prepared |
| NumPy | 0.240 | 0.00733 | 0.0331 | input conversion 0.569 ms |
| Numba | 420.327 | 0.00637 | 0.0101 | dispatcher setup 6.062 ms, first call compiles |

Fresh interpreter subprocess startup (30 runs): first 743.849 ms, subsequent
median 698.807 ms, max 825.981 ms. Container scheduling/startup is not a
reference-machine result. Do not use these numbers to predict activation or
callback delivery, or to enable a default. NumPy conversion may eliminate the
benefit for a single small operation; Numba must be prepared explicitly before
a latency-sensitive call if selected. No PGO/LTO, tail-call, free-threaded or
JIT comparison has been executed.

## Qualification matrix

| Requirement / case | Current evidence | Remaining gate |
|---|---|---|
| SCR-027/039 CPython, ABI, architecture, import compatibility | Typed policy and executable probe; baseline smoke CI configured | Bind probe to exact launched executable/environment revision, verify Windows/Linux package and build compatibility |
| SCR-038 preparation and warm-up | Existing prepared worker retained; compile and synthetic initialization timings | Explicit signatures, bounded authorized compilation, no first-use compiler work during measurement |
| SCR-033 native compute | Exact integer kernel comparison; optional prebuilt module adapter | Native Rust/PyO3/Cython/mypyc implementations, representative signal workloads and tolerances |
| SCR-039 PGO/LTO and tail-call | Build variables and candidate comparison interface | Reproducible candidate builds on reference machines |
| SCR-039 JIT/free-threaded | Detect runtime state; require explicit opt-in and qualification | Package compatibility, callback concurrency and failure isolation tests |
| SCR-040 profile resolution | Policy and negative unit tests | Machine-local configuration, effective launch settings, GUI/CLI parity |
| SCR-041 CPU/RAM, priority, affinity | Budget contract fails closed when host support absent; local RSS/CPU smoke | Agent 4: external sampling, process-tree caps, cancellation and OS qualification |
| SCR-041 GC | Explicit managed-worker context, regression tests | GC/retention comparison under actual load, external peak-RSS observation |
| SCR-034/036/037 event/batch callbacks, typed buffers | Synthetic dispatch only; existing typed transport unchanged | Agent 3: capture enqueue-to-handler entry, queue depth, loss, batch/flush and sparse traffic; P50/P95/P99/max |
| SCR-029/034 native jobs | No measurement | Agent 2: scheduler jitter/deadlines under stalled and overloaded workers |
| SCR-034 multi-worker, capture/recording | Independent subprocess smoke, not capture | Agent 1: sustainable virtual CAN FD plus recorder, independent capture/recorder/script losses, overload and stop fences |
| SCR-035 ordinary Python | No language restriction added | Existing SDK integration fixtures plus native jobs, local modules, asyncio and package across all profiles |

Proposed reference-load parameters for coordination, not measured acceptance
criteria: fixed reference machine/OS/CPU/adapter and build, 1 and 4 workers,
1k and 10k CAN FD observations/s per logical channel, 32/128-item candidate
batches, fixed byte limit, separately declared capture flush deadline, 60s
sustainable runs plus overload and sparse traffic. Record raw fixture and
configuration identities, capture/recording loss, per-consumer queue high-water
marks/loss, callback delivery from same-clock enqueue to handler entry, process
CPU/RSS and native job lateness. Measure prepared activation separately from
startup/compile/import/warm-up. Proposed targets are <10 ms activation and
<1 ms P99 callback delivery at an agreed normal load, not hard realtime or
verified performance. Do not accept a faster configuration that increases
capture/recorder loss or weakens permission/lifetime fences.

## Integration handoff and checks

Agent 3 owns delivery timing, batch/transport policy application and queue
metrics. Agent 4 owns supervisor process-tree containment and resource limit
application; only verified capabilities may be passed to resolution. Agent 1
owns measurement/recorder fixtures and activation barriers. Agent 2 owns native
job timing. The SDK registration edit is deliberately one line; coordinate
that line and bootstrap concatenation with parallel worker/supervisor changes.
No shared status/backlog edits before integration; reconcile on main per
development workflow. No direct coordination messages or merged work are claimed.

The repository cannot be cloned and no Rust toolchain is installed in this
execution environment. Rustfmt, Clippy, workspace build/test and exact-head
Windows/Linux CI are pending. New independent smoke workflow exercises CPython
3.12/3.13 on Windows/Linux with no acceleration installs and uploads raw JSON.
Existing script-engine and workspace workflows remain required. Do not merge
until exact-head CI and integration review succeed.
