# DEV-009 headless ingest benchmark

Run the bounded typed-ingest workload with the pinned Rust toolchain:

```sh
cargo run --release -p canexus-core --example ingest_throughput -- 1000000
```

The optional argument sets the measured event count. The default is one million. The fixed seed generates Classic CAN frames with 8 bytes and CAN FD frames with 64 bytes across four sources. After a separate 10,000-event warmup, each producer publishes shared batches under one byte budget. A synchronous test sink validates per-source order, identity and payload. The executable exits unsuccessfully if the fixture is not delivered intact.

| Requirement | Implementation and verification | Coverage |
|---|---|---|
| `REQ-ARCH-005/006/009`, `REQ-CORE-005` | [Benchmark example](../../crates/canexus-core/examples/ingest_throughput.rs) exercises bounded shared-batch admission, publication and drain. Its focused test rejects corrupted or out-of-order fixture events. | Headless synchronous throughput. Concurrent fan-out, receiver latency and hardware input require separate runs. |
| `REQ-ARCH-035` | Fixed seed, declared warmup, measured wall time, event and loss counts, matched payload checksums and the configured batch budget are reported. | Reproducible synthetic workload. Process RSS, allocation counts and paced latency remain open. |

Two release runs at code commit `88522b8` on a shared Debian 13 x86_64 runner (AMD EPYC 9V74 host, three logical CPUs visible, Rust 1.100.0) each admitted and delivered 1,000,000 events, with zero rejections, queue drops or validation mismatches. Both produced checksum `0x7c2f1427825e10f9`. Observed throughput ranged from 2.74 to 2.90 million events/s during concurrent desktop build activity. The timer includes fixture generation, checksums, validation, ingest, synchronous drain and final shutdown. It excludes real input pacing, Trace queries, GUI rendering, recording and adapter I/O. The proposed [analysis release profiles](../requirements/25-analysis-release-baseline.md#proposed-performance-and-memory-acceptance-gates) require separate end-to-end measurements on Windows and Linux. DEV-009 remains open.

## Paced capture-to-Trace sample

The separate [`capture_trace_latency` example](../../crates/canexus-core/examples/capture_trace_latency.rs) drives four synthetic sources through `CaptureSession`, bounded shared-batch queues, receiver threads and bounded `TraceHistory`. It alternates Classic 8-byte and FD 64-byte frames. Default pacing requests 50,000 aggregate events/s for one second (50,000 events); positional arguments override rate and duration. An optional third positional value selects `reset` (the unchanged default) or `catch-up`. An optional fourth positional value sets the per-source receiver queue capacity in batches (default 32, valid range 1–1,024); it is benchmark-only calibration and does not change Core defaults. Queue and staging storage in the shared batch budget is calculated from this selected capacity with checked arithmetic. It reports scheduled submissions, accepted and delivered counts, all visible drop counters, per-source exact sequence/payload/identity validation, a content checksum, and retained/evicted history counts. For each scheduled event, the monotonic latency marker is sampled before fixture construction, after its pacing wait, and stored in the event timestamp. Each receiver samples monotonic time immediately after appending a batch to Trace, so all events in that batch use the same receipt time. The measured interval runs from that marker through Trace append; it includes fixture construction, submission/publication, capture flush, queue dequeue and Trace append. Scheduled pacing, producer and receiver checksums, and post-receipt validation are part of the overall run workload but outside this per-event latency interval. The fixed-size histogram keeps 1-us bins below 1 ms, then 10-us bins through 10 ms, with a lower-bound overflow bucket at 10 ms; reported non-overflow percentiles are bucket upper bounds and overflow percentiles are labeled `at_least`. Histogram storage does not grow with duration. The example excludes adapter I/O, GUI rendering, recording, and any physical bus.

This end-to-end software sample does not measure the analysis baseline's 5 ms `ingress-to-publish` metric. That separate profile starts when the receive worker obtains an event and ends at batch publication ([baseline definition](../requirements/25-analysis-release-baseline.md#proposed-performance-and-memory-acceptance-gates)); it does not include fixture construction, receiver dequeue or Trace append. The current benchmark starts before fixture construction and ends after the RAM history append. Its percentiles must not be used as evidence for the 5 ms profile.

The default `reset` schedule waits for each deadline and, after any late completion, schedules the following event one period after that completion. The comparison `catch-up` schedule advances against the original period deadlines without waiting when a deadline has already passed. After four consecutive starts strictly past their deadlines, it rebases the next deadline to one period after the fourth completion. This caps each uninterrupted catch-up streak at four events; work can still run late, and the mode does not guarantee a particular aggregate rate. Output labels identify late completions, maximum completion lateness, rebase count, catch-up events and maximum consecutive catch-up streak. `observed_offered_events_per_second` is measured across submission wall time, so it remains the measured aggregate rate rather than a scheduler estimate.

For a paired optimized comparison on the pinned Linux x86_64 runner (Rust 1.100.0, two available logical CPUs), both modes requested/offered/accepted/delivered 50,000 events at a nominal 50,000 events/s for 1,000 ms. The unchanged default `reset` mode took 1.252 s submission time (39,949 offered events/s), rebased 50,000 times, and had no catch-up events. `catch-up` took 1.060 s (47,181 offered events/s), rebased 12,500 times and reported 50,000 starts after deadlines, with maximum catch-up streak exactly four. Both had zero producer/session or shared-budget rejection, receiver overflow, stop discard, sequence/order error, payload/metadata mismatch or clock anomaly; each checksum matched its delivered checksum. These are single, short, synthetic runs with the same executable and host, not repeated distributions or a rate guarantee. The comparison shows these runs behaved differently under submission overhead; it does not establish a product or acceptance threshold. Samples exclude physical bus input, and machine scheduling can change results.

Before the histogram extension, two additional `catch-up` calibration samples on the same Linux x86_64 host requested 53,000 events/s for 60,000 nominal ms. They each offered, accepted and delivered 3,180,000 events with zero reported loss or validation errors and matching accepted/delivered checksums. Submission elapsed/rate was 63.212 s / 50,307 events/s and 64.415 s / 49,368 events/s; wait4 peak RSS was 8,600 and 9,320 KiB. These are historical outputs from the old 1-ms-overflow histogram: p50 was at most 579/585 us, while p95 and p99 were only known to be at least 1 ms. The saved aggregates cannot be re-binned to resolve those percentiles with the current 10-ms threshold. This calibration is synthetic, bounded evidence on a shared host, not an accepted reference rate or the analysis baseline's ingress-to-publish result. Full logs and provenance are under `/workspace/work/DEV-009-rate-calibration/`.

One earlier optimized run with Rust 1.100.0 on the shared Debian 13 x86_64 runner requested and delivered 50,000 events with zero producer or shared-budget rejection, receiver overflow, stop discard, validation mismatch or clock anomaly. The accepted and delivered checksum both equaled `0x47ed50eda6b03cdf`. Submission elapsed 1.109 s, or 45,097 offered events/s; the then-current 1-ms-overflow histogram reported p50 at most 583 us and p95/p99 at least 1,000 us. Trace admitted all 50,000 events; its bounded histories retained 12,173 and evicted 37,827 across sources. These historical bins are not reclassified using the extended histogram. The run is not a 30-minute profile or production reference measurement. The 30-minute, GUI, hardware-input, Windows, process-memory and real input-pacing gates remain open.

One optimized 50k/s, 1-second `catch-up` sample after the histogram extension, on the pinned Linux x86_64 runner with Rust 1.100.0 and two available logical CPUs, requested/offered/accepted/delivered all 50,000 events. The release executable SHA-256 was `74bb6b757b71b9f3049642c229c21594a9ce3c8053fa04eeddec5eb900baf69e`. Submission took 1.071 s (46,698 offered events/s); completion including drain took 1.072 s. Producer/session and shared-budget rejections, receiver overflow, stop discard, sequence/order error, payload/metadata mismatch and clock anomaly were zero. Accepted and delivered checksums matched at `0x5924917c7510a006`; all 50,000 events were admitted to Trace. The new histogram reported p50 upper bound 606 us, p95 1.090 ms and p99 1.400 ms, with zero samples at or above its 10 ms overflow threshold. This is a single short synthetic software sample. Its end-to-end software interval does not establish the separate 5 ms ingress-to-publish baseline.

## Longer nominal pacing sample

`capture_trace_latency` retains its default and positional short-run interface: no arguments still request 50,000 events/s for 1,000 nominal ms, and `[EVENTS_PER_SECOND] [DURATION_MS]` can now request up to 1,800,000 nominal ms (30 minutes). At the configured maximum of 250,000 events/s, the checked event-count bound is 450,000,000. The per-source queues, Trace byte/batch limits and fixed histogram remain bounded; no event-per-duration latency list is retained. The nominal duration determines the requested event count and pacing schedule, not a hard wall-clock cutoff. Event creation, checksums and producer work can make measured submission time exceed the nominal schedule. Reported offered rate uses actual submission elapsed time.

Example Linux reproduction and peak process RSS:

```sh
cargo build --release -p canexus-core --example capture_trace_latency
timeout --signal=TERM --kill-after=10s 120s \
  /usr/bin/time -v target/release/examples/capture_trace_latency 50000 60000
```

For a 30-minute nominal schedule, replace `60000` with `1800000` and set a correspondingly longer external timeout. No 30-minute run is reported here.

The earlier 60-second nominal sample on the pinned Linux x86_64 runner (Rust 1.100.0; two logical CPUs available to the process) requested, offered, accepted and delivered 3,000,000 events. Submission took 69.027 s (43,461 offered events/s); completion including stop/drain was 69.028 s. Producer/session rejections, shared-budget rejection, receiver overflow, stop discard, validation mismatch and clock anomaly were all zero. Accepted and delivered checksums matched at `0x17bfcfb18d0a6aa6`. Trace admitted all 3,000,000 events, retained 11,794 and evicted 2,988,206. The then-current 1-ms-overflow histogram sampled 3,000,000 latencies: p50 was at most 595 us; p95 and p99 were at least 1,000 us. Its archived aggregates cannot be re-binned with the extended histogram. Peak main-process RSS was 8,576 KiB, read from Linux `wait4` resource usage because `/usr/bin/time` was not installed in the execution image; the command above is the standard reproduction for Linux hosts with GNU time. This is one short synthetic soak, not a 30-minute run or an acceptance result. The duration overrun reflects actual producer/measurement work and must be considered when interpreting nominal target rate.

## 30-minute nominal attempt and loss diagnosis

A release run on Linux x86_64 at commit `ef575d1` requested 50,000 events/s for 1,800,000 nominal ms (90,000,000 events). It offered and accepted all 90,000,000 events, delivered 89,999,928, and reported 72 receiver-overflow events, with no producer rejection, shared-budget rejection or stop discard. Submission elapsed 2,059.551 s (43,699 offered events/s); completion elapsed 2,059.552 s. Peak main-process RSS was 10,564 KiB from Linux `wait4` resource usage. This attempt exited 1 after reporting genuine queue loss and did not pass the zero-loss expectation; it is not acceptance evidence.

That pre-fix run also printed 2,361,531 `validation_mismatches`. The old validator compared each received sequence with the next consecutive expected number, so once events were dropped, later valid events were counted as mismatches. That aggregate is not an independent count of corrupted payloads. The current validator checks each frame against the fixture derived from that event's actual sequence and counts forward-gap observations separately from duplicate/nonmonotone sequence events. It reports an exact missing-sequence count and reconciles it with known loss counters only when every source stream is monotonic; if any order error occurs, the missing count and reconciliation are unavailable rather than an estimate. Any known loss and any order error remain strict failures. Focused tests cover ordered interior/trailing gaps, a reordered stream, a duplicate, a valid post-gap frame and corrupted payload. The corrected validator has not been run over the 90M fixture; no payload-integrity conclusion is inferred from the old cascade. The original full stdout/stderr and binary hash remain in `/workspace/work/DEV-009-soak-ef575d1/run.log`, `run_metadata.txt` and `binary.sha256` for the exact run.

## 53k/s catch-up over-request diagnostic

The release executable from histogram candidate `b112d8f0363ac0f9b1d933beb5cd8f04eee7fc15` (SHA-256 `74bb6b757b71b9f3049642c229c21594a9ce3c8053fa04eeddec5eb900baf69e`) ran:

```sh
/workspace/work/toolchain/capture-trace-target/release/examples/capture_trace_latency 53000 1800000 catch-up
```

This nominal 53,000 events/s over-request was a Linux x86_64 diagnostic, not the 50,000 events/s reference profile. It requested, offered and accepted 95,400,000 events; 95,399,788 reached Trace. The 212 receiver-overflow events reconciled exactly with 212 missing sequence values; producer/session and shared-budget rejections, stop discards, sequence-order errors, aggregate/payload/metadata mismatches and clock anomalies were zero. The checksum differed across accepted and delivered streams because of the accounted loss. Submission took 1,900.146 s (50,207 offered events/s); completion took 1,900.147 s. The fixture-construction-to-Trace-append histogram reported p50 ≤577 us, p95 ≤1.050 ms and p99 ≤1.120 ms; 3,913 samples were at least 10 ms. Peak process RSS from `wait4` was 11,216 KiB. It exited 1 for known loss, without hitting the 3,000 s external timeout. These percentiles use this benchmark's software endpoint and do not measure the separate 5 ms receive-worker-to-batch-publish reference metric above. This result is diagnostic evidence, not acceptance. It is not like-for-like with the older nominal 50k/s `reset` attempt at `ef575d1` above.

Full stdout, stderr and run metadata for this attempt are preserved in `/workspace/work/DEV-009-long-catch-up-b112d8f/`.

## Queue-capacity-64 30-minute sample (2026-12-03)

An optimized build from PR #67 source revision `7e8391b08b5399520d4a5038f0782af8327e5196` (executable SHA-256 `5137ddedf7019986a682e007a7371ef81379ee6441e2fe6a95c115b225768c76`) ran on Linux x86_64 with four synthetic sources and a 64-batch receiver queue:

```sh
/workspace/work/toolchain/capture-trace-target/release/examples/capture_trace_latency 53000 1800000 catch-up 64
```

The 53,000 events/s, 30-minute nominal schedule requested, offered, accepted and delivered 95,400,000 events. All visible producer/session, shared-budget, receiver-overflow, stop-discard, sequence, payload, metadata and clock-anomaly counters were zero; missing events were zero and accepted/delivered checksums matched. Trace admitted all events, retained 13,281 and evicted 95,386,719 within its configured bounds. Observed offered rate was 50,445 events/s. The benchmark reported 1,891.182 s submission and 1,891.184 s completion; the outer `wait4` measurement was 1,891.575 s and peak process RSS was 11,088 KiB.

The fixture-start-through-Trace-append histogram reported p50 ≤577 µs, p95 ≤1.050 ms and p99 ≤1.120 ms. 5,950 latency observations landed in the lower-bound `≥10 ms` bucket; this histogram count is not an event-loss count. The interval includes fixture construction, submission/publication, flush, queue dequeue and Trace append. It is not the separate receive-worker-to-batch-publish target, and this single synthetic Linux run is not reference-host acceptance.

For context, the earlier queue-32-default diagnostic at histogram revision `b112d8f` used the same nominal 53,000 events/s, 30-minute catch-up schedule and reported 212 receiver-overflow losses; its executable and source revision differ. These two runs are separate diagnostics, not a controlled queue-size comparison and do not establish that queue capacity caused the outcome. The 64-queue run used PR #67 benchmark code, now merged in main; this benchmark-only option does not change production defaults.

## Receiver queue capacity diagnostic

The benchmark accepts an optional fourth positional `QUEUE_BATCHES` value after the pacing mode. The receiver limit remains 32 by default, with a validated range of 1–1,024; existing no-argument and three-position invocations keep their behavior. The value configures both the session ingest ceiling and each benchmark subscription. Shared batch budgeting includes the configured number of queued batches plus one staging batch per source, using checked arithmetic. This switch is confined to the synthetic benchmark and does not change Core production defaults or claim an acceptance target.

Two optimized 5-second `catch-up` samples at 53,000 requested events/s on the pinned Linux x86_64 environment used the same executable build and offered configuration. Each requested, offered and accepted 265,000 events. With queue capacity 32, 265,000 were delivered at 50,649 offered events/s, with zero receiver overflow, producer/shared-budget rejection, stop discard, validation error or sequence loss; the shared batch budget was 34,778,336 bytes. With queue capacity 64, 265,000 were delivered at 49,940 offered events/s with the same zero loss/error counters; the budget was 35,965,152 bytes. These short runs show the configurable path and its accounting; they do not establish that either queue size prevents loss in a longer run or prove a production rate.

A paired 5-minute nominal follow-up used the same existing release executable (SHA-256 `5137ddedf7019986a682e007a7371ef81379ee6441e2fe6a95c115b225768c76`) in sequential queue-32 then queue-64 runs, each requesting 53,000 events/s with `catch-up`. Both runs requested, offered, accepted and delivered 15,900,000 events with zero receiver overflow, known missing events, producer/shared-budget rejection, stop discard, validation error or sequence-order error. Queue 32 observed 50,744 offered events/s, p99 latency upper bound 1.110 ms, and wait4 peak RSS 10,828 KiB. Queue 64 observed 50,520 offered events/s, p99 upper bound 1.120 ms, and wait4 peak RSS 10,612 KiB. These are one ordered pair on a shared Linux host, not evidence of causality, a global no-loss guarantee or an accepted performance target. Full stdout and run metadata (including UTC start, process ID and exit code) are under `/workspace/work/DEV-009-queue-5min/`.

## Opt-in submission-to-publication measurement

The `publication-benchmark` feature adds a second latency measurement to the same executable. It starts at entry to `CaptureInput::submit`, immediately after the synthetic fixture has prepared the observation, and ends after the capture session has offered the batch to its bounded subscriber queues. It includes session lock wait and time awaiting publication. The existing Trace histogram still ends at Trace append. These two measurements report separate distributions.

Each source retains at most one batch of arrival timestamps and a fixed 101-bucket histogram. A batch that is published without successful subscriber delivery still contributes samples. The benchmark separately verifies delivery and fails if the number of publication samples differs from the accepted event count. Timestamp collection is compiled out with the default features. Benchmark instrumentation adds work under the session lock, so the results characterize an instrumented synthetic run.

```sh
cargo build --locked --release -p canexus-core --features publication-benchmark --example capture_trace_latency
target/release/examples/capture_trace_latency 50000 1000 catch-up 64
target/release/examples/capture_trace_latency 1 3000 reset 64
cargo test --locked -p canexus-core --features publication-benchmark --all-targets
```

| Requirement | Implementation | Test and status |
|---|---|---|
| REQ-ARCH-035 (proposed), REQ-ARCH-006/009 (proposed) | Feature-gated [capture instrumentation](../../crates/canexus-core/src/session.rs) covers publication through full batches, timer flush and stop. The [example](../../crates/canexus-core/examples/capture_trace_latency.rs) reports p50/p95/p99 in 100 µs buckets and counts samples at or above 10 ms separately. | Linux feature-enabled Core tests and Clippy passed. Deterministic fixtures verify admission rejection, full and timer publication, stop-tail accounting and histogram bounds. Coverage remains partial. |

A shared Linux x86_64 runner with Rust 1.100.0 and two available logical CPUs delivered all 50,000 accepted frames from the one-second nominal catch-up run. The observed offered rate was 44,924 events/s and the publication p99 bucket's upper bound was 1.1 ms. The nominal 1 event/s run delivered all three accepted frames with a publication p99 upper bound of 1.2 ms. Both runs reconciled all publication samples and delivered checksums, with zero observed capture loss and zero samples in the histogram overflow bucket. The sparse run contains only three observations. The sustained target rate, burst profile, 30-minute duration, desktop and hardware acceptance remain open.

## Instrumented nominal 30-minute diagnostic (2026-12-04)

An optimized Rust 1.100.0 build from [`f09f1d0`](https://github.com/JannisRln/CANexus-Studio/commit/f09f1d057bfaf4a27750559c6256817a904af37a) ran on shared Linux x86_64 (AMD EPYC 9V74, 2 logical CPUs available to the process). Other local integration checks ran during part of the diagnostic. The invocation used `54000 1800000 catch-up 64` with `publication-benchmark`. The executable SHA-256 was `7dd3fcf020b7d2260c299418b732f31293425c5df08d92d29883515b4f73f79b`.

| Metric | Observed |
|---|---|
| Offered / accepted / delivered | 97,200,000 / 97,200,000 / 97,199,393 |
| Actual offered rate | 48,947 events/s |
| Elapsed time and peak process RSS | 1985.82 s and 11,316 KiB via Linux `wait4` |
| Session rejections / receiver overflows / stop discards | 0 / 607 / 0 |
| Missing sequences / validation mismatches / clock anomalies | 607 / 0 / 0 |
| Accepted / delivered checksum | `0x4b564e221de448bd` / `0xf3e157ab2b7c551d` |
| Submission through batch publication p99 | ≤ 1.100 ms over 97,200,000 samples |
| Publication samples at or above 10 ms | 58,806 |
| Separate fixture-to-Trace p99 | ≤ 1.760 ms |
| Executable exit status | 1 |

The run failed the zero-loss check. The 607 receiver overflows matched 607 missing sequences. The measured offered rate was below 50,000 events/s. The 58,806 publication histogram overflow samples count latency observations and have their own measurement boundary.

Publication samples include the `submit` lock wait and bounded batch fan-out. The software diagnostic excludes physical input, GUI rendering, and recording. The shared-host timing and peak process RSS characterize this run. Reference-host, burst, GUI, recorder and hardware acceptance remain open.

## Capture burst reserve

The benchmark defaults to 256 batches per receiver. Its fourth positional
argument still accepts 1–1,024 batches for explicit comparisons. The desktop
preview allocates 128 slots for its single capture subscription. Both paths use
the existing bounded subscriber queues and shared batch allocations.

The benchmark target accounts for up to 32 queued batches per source, one
staging batch, one batch being appended by the reader, and the maximum retained
Trace batch count. The admission ceiling covers the full configured queue.
The prior budget used the larger of the Trace event-byte limit and the maximum
shared charge implied by the batch count. The current charge uses the batch
count directly because every retained allocation occupies one of those slots.
The report includes the target, ceiling, peak, and maximum bytes over target.
These batch bytes and the process RSS are separate measurements.

| Requirement | Implementation | Verification scope |
| --- | --- | --- |
| REQ-ARCH-006/007 (proposed) | Shared staged and retained allocations may cross their soft target. Atomic admission still enforces the ceiling, with the charge released by the last owner. | Core budget unit tests and the deterministic slow-receiver integration test. |
| REQ-ARCH-009 (proposed) | Expand the existing receiver queues with explicit limits and loss counters. Each benchmark reader drains its source independently. | Stalled-receiver comparison, synthetic throughput runs and desktop CI. Production and hardware acceptance remain open. |
| REQ-ARCH-035 (proposed) | Report the configured target and limit and measured peak on the instrumented Linux workload. | Reference-host Windows/Linux, GUI, recorder and hardware performance acceptance remains open. |

### Sequential 64- and 256-slot comparison (2026-12-05)

Built source `f7ab7342cd31f3a05dd897756154593491997a7a` with Rust 1.100.0 on
the shared Linux x86_64 runner using
`cargo build --locked --release -p canexus-core --features publication-benchmark --example capture_trace_latency`.
The executable SHA-256 was
`d649677e0a7963dcb6cd89987e9ffc06efa5f576311380cfa0225400ba43a4a4`.
It ran `54000 60000 catch-up 64` and then `54000 60000 catch-up 256`.
Both runs offered, accepted and delivered 3,240,000 events. Each exited 0 with
matching accepted/delivered checksums and no capture drops, budget rejections or
stop discards. Actual rates use the submission interval. Peak process RSS is
from Linux `wait4`.

| Receiver slots | Actual events/s | Highest pending batches among sources | Batch target / actual peak / ceiling (bytes) | Peak RSS | Publication p99 |
| ---: | ---: | ---: | --- | ---: | ---: |
| 64 | 51,221 | 9 | 10,755,520 / 9,809,776 / 11,942,336 | 11,008 KiB | ≤ 1.100 ms |
| 256 | 51,441 | 11 | 10,755,520 / 9,772,688 / 19,063,232 | 11,008 KiB | ≤ 1.100 ms |

Both short samples remained within the soft target. The measured queue depths
were below 64, so this pair does not quantify the benefit during a prolonged
consumer stall. The deterministic stalled-subscriber test establishes that
difference: the 32-slot queue drops 32 of 64 one-frame batches and the 256-slot
queue admits all 64 in order, exceeds the soft target within the admission
ceiling and releases all batch bytes after drain. Full sample logs and resource
metadata are under `/workspace/canexus-benchmark-evidence/burst-reserve/`.

### Nominal 30-minute diagnostic with 256 slots (2026-12-05)

The same instrumented executable then ran `54000 1800000 catch-up 256` on
the shared Linux x86_64 environment. Integration builds and local test
fixtures ran during parts of the long sample. The pacing duration determines
the event count. Observed throughput uses actual submission time.

| Metric | Observed |
| --- | ---: |
| Offered / accepted / delivered | 97,200,000 / 97,200,000 / 97,200,000 |
| Receiver overflow / shared-budget rejection / stop discard | 0 / 0 / 0 |
| Missing sequences / validation mismatches / clock anomalies | 0 / 0 / 0 |
| Actual offered rate | 47,931 events/s |
| Wall time via Linux `wait4` | 2,027.934 s |
| Peak process RSS | 11,284 KiB |
| Per-source queue peaks | 53 / 36 / 37 / 38 batches |
| Shared batch byte target / peak / ceiling | 10,755,520 / 10,885,328 / 19,063,232 |
| Peak over the soft target | 129,808 bytes |
| Publication p99 bucket upper bound | 1.100 ms |
| Publication samples at or above 10 ms | 90,504 |
| Separate fixture-to-Trace p99 upper bound | 3.190 ms |
| Executable exit status | 0 |

All publication samples and delivered events reconcile. The accepted and
delivered checksums both equal `0x22c6e7bb721c1761`. The peak of 53 batches
exceeds the old 32-slot default. It remains below the earlier 64-slot
diagnostic setting, so this sample cannot attribute its zero drops to
capacity beyond 64. The measured allocation peak exercised the soft-target
reserve. The workload stayed below the 50,000 events/s reference target.
Dedicated reference hardware, repeat trials, concurrent desktop and recorder
coverage, and burst-profile acceptance remain open. The raw counters and
resource metadata are under
`/workspace/canexus-benchmark-evidence/burst-reserve/30min-q256/`.


## Cross-platform diagnostic report runner

The existing paced example has a report orchestrator, not a second capture
implementation. It builds the locked, optimized publication-instrumented
binary and preserves the exact command, clean checkout revision, lockfile,
fixture source and binary SHA-256, toolchain, OS, CPU count and RAM. It retains
stdout/stderr, per-trial JSON, and a 250 ms sampled main-process resource
series (RSS on Linux, working set on Windows, user+system CPU seconds).
Sampled peaks are lower bounds on the lifetime peak; child processes, GPU,
filesystem cache, allocation/copy counts and unsampled CPU tail are not measured.
The reporting-only Python dependency is explicit and does not change the
application or Rust lockfile.

From a clean checkout, on Windows or Linux with the pinned Rust toolchain:

```sh
python -m pip install psutil==7.2.2
python -m unittest discover -s tests -p test_dev009_diagnostics.py -v
python scripts/run_dev009_diagnostics.py --profile smoke --output /path/outside/checkout/smoke
python scripts/run_dev009_diagnostics.py --profile sustained --output /path/outside/checkout/sustained
python scripts/run_dev009_diagnostics.py --profile burst --output /path/outside/checkout/burst
```

Use a new output directory for each invocation (substitute a valid local path
on Windows). Smoke runs the existing 1 event/s, 3-second and 5,000 event/s,
1-second reference workloads, plus a 1.5-second burst-transition workload,
with 256 queue slots. Timing is reported, not used as a CI
threshold; counts, checksums, loss accounting, publication sample counts and
queue/batch limits are checked. The sustained diagnostic runs three nominal
50,000 event/s, 30-minute trials, and also checks the actual offered rate
(unrounded count divided by submission seconds) and instrumented submission
to publication p99 upper bound of 5 ms. It may fail when pacing cannot achieve
the requested rate. An overflow-only percentile cannot pass the p99 check.
The runner never reports product reference qualification. A timeout, missing
or duplicate required evidence, nonzero process exit or known loss fails the
diagnostic. Do not compare sampled memory to an exact OS peak.

The dedicated hosted workflow is a correctness/diagnostic smoke, not a
dedicated reference host. Its reports must not be used as evidence for the
native UI or hardware gates.

| Scope | Existing or next required evidence |
| --- | --- |
| REQ-ARCH-005/006/007/009/010/011/033/035, REQ-CORE-005 | Existing paced ingest plus report runner; actual results required for each revision. The opt-in reference fixture covers 1,024 keys; the historical legacy fixture is unchanged. |
| REQ-ARCH-034 / REQ-NET-014 (DEV-033) | The seeded 1,024-key profile and nominal periodic 100k/s burst share one session. Verify actual ingress schedule, overload and lifecycle with common session contracts. |
| REQ-TRACE-045/047/048/049/050, REQ-UX-027 (DEV-025/032) | Two independent production Trace views, active filters, 10M/100M indexed fixture, cancellation and stale generations, measured input-to-present and live update age; no native evidence from this runner. |
| REQ-PLOT-004/008, REQ-MEAS-006/007/011/012/015/016 (DEV-032) | Concurrent DBC decoding, bounded plot history and graphics while recording, view-independent capture, sampled resource high-water marks and valid gaps. |
| REQ-LOG-001/003/004/005/006, REQ-ARCH-013/031/032 (DEV-030) | Independent durable reader counts, storage fault/overflow and finalization, 8 GiB reference storage run and physical SSD qualification; distinguish retention eviction from loss. |
| REQ-SCR-030/034/036/041, REQ-MEAS-018/019/020/026 | Prepared script worker under load, worker-specific queue/CPU/RSS/loss, repeated start/stop and project/session switch, released budgets and no stale delivery. |

Dedicated Windows and Linux runs still need exact CPU/GPU/driver, power mode,
filesystem/SSD, scaling and display metadata, lifetime peak and steady-state
memory, profiling/allocations, the full workload and three trials per long
profile as specified in the proposed analysis baseline. Physical CAN adapter
qualification is separate. No thresholds, production queue sizes, or
requirement status are changed by this increment.

### Seeded reference and periodic burst workloads

The optional fifth argument of `capture_trace_latency` selects `legacy`
(default, preserving the historical two-ID fixture), `reference` or `burst`.
The latter two use the fixed seed `0x43414e4558555309`. An odd multiplier
permutes 256 distinct (CAN ID, frame format, direction) keys per logical
channel, giving 1,024 distinct keys across four channels with exactly half
Classic CAN (8 bytes) and half CAN FD (64 bytes) per complete cycle. Payloads
vary deterministically by sequence and source. RX/TX are synthetic event
metadata only; no physical transmission occurs. Receiver validation uses the
same declared fixture and checks metadata, ordering and content. A fixed
256-bit bitmap per source counts distinct verified keys without retaining
per-event state; verified Classic/FD totals must reconcile with delivery.
Sparse runs report only the observed keys, not all 1,024 possible keys. Unit tests
check the complete key cycle, mix and deterministic replay. Wall-clock
latency markers and the existing run-local checksums still vary between runs.

```sh
cargo run --locked --release -p canexus-core --features publication-benchmark --example capture_trace_latency -- 50000 1800000 catch-up 256 reference
cargo run --locked --release -p canexus-core --features publication-benchmark --example capture_trace_latency -- 50000 1800000 catch-up 256 burst
```

The burst profile doubles the base rate for the first nominal second of each
60-second cycle and uses the base rate for the other 59 seconds. This means
90,000,000 scheduled events for sustained and 91,500,000 for burst (30 full
burst windows) at the reference settings. It changes pacing inside the same
capture session, with the existing bounded catch-up/rebase policy. Counts,
maximum actual completed burst-window duration and maximum completed cycle
duration are reported. This is a nominal event-index schedule, not a
wall-clock guarantee: a late producer may shift subsequent bursts. The
long-run diagnostic rejects missed average offered rate, burst windows over
one second or cycles over one minute; CI smoke checks counts and evidence
without gating timing. Do not equate this headless measurement with actual
receive-worker ingress, display presentation or reference-host acceptance.

The new profiles need exact-revision CI and dedicated repeat runs; no new
throughput measurement, native or hardware result is asserted here. No
production queue or runtime settings change.

### Manual hosted long diagnostics and sampled memory windows

The existing [DEV-009 diagnostic workflow](../../.github/workflows/dev009-diagnostics.yml)
keeps its short smoke profile on pull requests. A manual Actions dispatch offers
`smoke`, `sustained` or `burst` on both Windows and Linux. Long profiles run the
existing three nominal 30-minute trials, with a 240-minute job timeout to allow
for the runner's per-trial deadlines and build. Reports use attempt-specific
artifact names and output directories. Download the artifacts even on a failed
diagnostic; no rate or loss threshold is relaxed. Shared hosted runners are not
dedicated reference machines, and the long runs are opt-in, not PR gates.

Each trial report also provides sampled RSS/working-set medians for elapsed
[300, 600) and [1500, 1800) seconds (minutes 6–10 and 26–30), sample counts and
first/last timestamps. Signed median growth is reported only when both windows
have samples within one second of both edges; incomplete windows remain visible.
Edge coverage does not guarantee uninterrupted samples. This is diagnostic
main-process memory evidence only: neither the proposed 32 MiB growth target
nor the 350 MiB product peak target is asserted or gated by this headless runner.
No native, hardware, recording or reference-host qualification is implied.
