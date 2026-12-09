# DEV-042 — IPC consumer isolation and event wait

Status: In Progress, draft increment; no requirement verification or integration claim.
Scope: script IPC delivery and metrics; no native job, desktop, measurement
or runtime-profile ownership changes.

## Implementation and contracts

- Keep the existing capture producer, immutable budgeted shared batches and
  authenticated independent control/data streams. The internal channel-filtered
  subscription skips batches with no matching runtime channel. Mixed batches
  still share the original allocation; the script cursor filters them before
  serialization. Queue admission and overflow/receive/discard counters count
  only matching observations; first/last loss identities delimit the matching
  observations and need not form a contiguous sequence range. Ordinary
  source subscriptions are unchanged. This introduces a bounded scan per
  filtered subscriber at publication; its capture cost must be measured.
- A filtered subscription still retains whole underlying allocations (one
  queued batch and one partially consumed batch per script channel). It does
  not own a separate recorder or producer. This is a fixed budget, not yet
  configurable per subscription. The shared capture allocation budget is not
  independent of script retention.
- The control-only `subscription_stats(channel=...)` query is scoped to the
  live authorized channel/session. It does not dequeue events. Fields:
  generation, subscription_id, logical_channel, queued_batches, queued_events,
  received_events, overflow_events, discarded_events, dropped_batches,
  pending_events, capture_pending_events, capture_queue_occupied,
  retained_events, peak_pending_batches, queue_capacity_batches.
  Received means dequeued from the capture queue, not exported, received by
  Python, acknowledged or processed by a callback. Pending includes matching
  retained events but can temporarily omit the one batch being handed from
  a blocking receive to the cursor. Discarded counts capture-queue discard,
  not Python-held data, cursor-tail discard or wire failures. This is not a
  complete end-to-end loss ledger; no ACK protocol is introduced.
- The control handshake advertises `event_wait: lease_v1`. Python
  `transport_capabilities()` reports this and the existing CAN format.
  `wait_can`, `wait_signals`, and `wait_can_buffer(timeout_ms=None)` require
  this capability and send wire deadline 0. The host waits on publication
  until the binding's lease expires or the subscription is detached; finite
  1–1000 ms waits also cannot outlive the lease. The default live callback
  loops use lease waits when neither a timer nor a user stop predicate
  requires a deadline. `SignalCache.refresh()` retains its snapshot default;
  `refresh(wait_for_event=True)` is an explicit event wait. On transient
  service contention, bounded retry remains. No periodic empty data request
  is required in the callback-only case. A revoked source is rechecked before
  the next delivery; idle revocation is not yet a proactive wake unless
  host lifecycle tears down the binding. Stop remains supervisor-owned.
- `can_le_v1` is unchanged. Immutable worker-owned bytes and NumPy views can
  outlive a batch; worker RSS enforcement is a separate resource-control gate.
  Previously delivered bytes cannot be recalled.

Example (trusted worker, exact authorized live mapping):

```python
import canexus

assert canexus.transport_capabilities()["event_wait"] == "lease_v1"
stats = canexus.subscription_stats(channel="powertrain")
batch = canexus.wait_can_buffer(channel="powertrain", timeout_ms=None)
assert batch.buffer.readonly
```

## Verification / traceability

| Requirement | Increment | Test / remaining gate |
|---|---|---|
| REQ-SCR-036 | Channel-scoped queue admission, exact matching counters, lease event wait | Rust channel_filter_skips_unrelated_batches_and_counts_only_matches; existing real Python multi-channel and sparse/stop fixtures extended. Windows/Linux CI required. Independent simultaneous waits and signal subscriptions, per-subscription batching/flush remain open. |
| REQ-SCR-037 | Retains existing CAN binary contract; isolated synthetic comparison | scripts/script_ipc_microbench.py; actual Rust binary/JSON measurement, typed DBC/XCP/Ethernet contracts remain open. |
| REQ-SCR-034 / 040 / 041 | Control diagnostics; measured synthetic codec baseline | Full sustainable-load recording, callback latency, worker resource budgets, CPU/RSS and loss/ACK accounting remain open. |
| REQ-SCR-024 (Proposed) | Idle waits detach on teardown through existing binding | Slow/crashed worker plus recorder acceptance belongs to system qualification. No process containment claim here. |

Rustfmt, Clippy, build and Rust/process fixtures cannot run in the current
local environment (no Rust toolchain, no Git checkout connectivity). GitHub
Actions must qualify the exact PR head on Windows and Linux. Do not merge on
partial checks or promote a requirement solely because this PR exists.

## Synthetic codec benchmark evidence

```sh
python scripts/script_ipc_microbench.py --events 16384 --batches 1 32 128 --workers 1 2
```

Executed locally with CPython 3.13.5, GCC 14.2.0, Linux 6.18.64 x86_64,
glibc 2.41, AMD EPYC 9V74, five visible logical CPUs. 64-byte FD payload,
16,384 events per worker, one pass for each of 20 configurations. Separate
spawned worker processes; one request/page outstanding per worker;
TCP_NODELAY loopback. Startup excluded from throughput via a connection
barrier. Both encoders perform identical sequence and first-payload-byte
checksum work. All 20 checksum assertions passed; Python compilation passed.

This harness deliberately uses CPython on both sides and simplified framing
(12-byte length/time header + 1-byte request); binary records match
`can_le_v1`. It does NOT run the Rust encoder, SDK wire framing, capture
queue or recorder. Reported page latency starts after request reception and
before encoding, ending before callback dispatch (not capture-to-callback).
CPU times include benchmark orchestration and RSS is process high-water, not
incremental buffer usage. No flush, copy count, drop, overload, crash,
recording or native hardware evidence is provided by this harness.
Do not use it as an acceptance threshold or choose production presets from it.

Batch-callback comparison (events/s; latency in microseconds):

| Workers | Batch | Codec | Events/s | P50 | P95 | P99 | Max |
|---:|---:|---|---:|---:|---:|---:|---:|
| 1 | 1 | JSON | 23893 | 24.918 | 47.326 | 89.485 | 1945.248 |
| 1 | 1 | Binary | 43418 | 11.167 | 14.912 | 62.033 | 1077.586 |
| 1 | 32 | JSON | 88322 | 317.026 | 463.434 | 676.555 | 1701.963 |
| 1 | 32 | Binary | 829723 | 16.646 | 30.687 | 68.623 | 185.568 |
| 1 | 128 | Binary | 1487226 | 36.435 | 53.671 | 80.812 | 151.628 |
| 2 | 1 | JSON | 28886 | 47.090 | 78.823 | 129.984 | 5831.012 |
| 2 | 1 | Binary | 60502 | 16.160 | 36.680 | 59.199 | 1374.948 |
| 2 | 32 | JSON | 117220 | 439.655 | 633.336 | 782.529 | 2058.498 |
| 2 | 32 | Binary | 974994 | 37.221 | 58.984 | 118.223 | 290.591 |
| 2 | 128 | Binary | 1390124 | 95.273 | 135.673 | 157.276 | 367.927 |

One-worker, batch-32 batch callback: JSON 8,346,062 wire bytes, host
101.101254 ms CPU, worker 83.618204 ms CPU; binary 2,365,952 wire bytes,
host 9.861283 ms CPU, worker 10.635082 ms CPU. Both worker peak RSS
100,265,984 bytes. The one-worker batch-32 individual callback rates
were 88,207 JSON and 655,400 binary events/s; two-worker rates 105,657
and 1,037,071 respectively. Single-run variability is expected.

Benchmark script SHA-256:
351a3fecdc71429a061c9efb3883a13ba76a6fcc7e574ad9e53524d1084232ff.
Raw local JSON SHA-256:
7f871ec023a8611a7ae271aab1b88030d15273a9cb7edf707d482aa1e731a580.

## Parallel ownership / integration handoff

- #364 (measurement/script service): reconcile overlapping script_engine.rs
  and script_ipc.rs. Preserve grouped activation barrier, scope teardown and
  exact generation; detach subscriptions to wake lease waits on stop.
- #360 (worker lifecycle) and #366 (runtime profiles): reconcile overlapping
  worker/script source changes; preserve worker process ownership, resource
  enforcement and control stream. The optional lease capability is additive.
- #363 (native jobs): do not share the data cursor with native job operations;
  keep job cancellation outside Python callback execution.
- #365 (system qualification / Agent 5): use existing recorder fixture and
  measure same workload with scripts disabled/enabled, exact capture and
  recording sequence coverage, per-consumer queue counters, CPU/RSS and
  monotonic publication-to-handler latency. The synthetic benchmark is
  diagnostic only. Define durable result schema with the qualification owner.
- Buffer/event contract handoff to Agent 6: retain CAN format unchanged;
  proposed typed DBC and XCP records must carry generation, subscription,
  stable signal identity, original clock provenance, validity and exact
  integer/float raw representation. Prefer bounded session-local descriptor
  dictionaries with version/size checks; never use native pointers. Ethernet
  may require bounded variable-length payload descriptors. These are proposals,
  not a frozen ABI. Confirm format and ownership before implementing them.

Do not introduce shared memory until full comparable benchmarks show a
meaningful benefit over the portable binary path and read-only mapping,
per-worker quotas, lease reclamation, crash isolation and Windows/Linux
ownership are verified. No Shared Memory implementation in this increment.
Shared STATUS/BACKLOG reconciliation belongs to integration after PR review;
DEV-042 remains In Progress.
