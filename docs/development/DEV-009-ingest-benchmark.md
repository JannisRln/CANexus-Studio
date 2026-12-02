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

The separate [`capture_trace_latency` example](../../crates/canexus-core/examples/capture_trace_latency.rs) drives four synthetic sources through `CaptureSession`, bounded shared-batch queues, receiver threads and bounded `TraceHistory`. It alternates Classic 8-byte and FD 64-byte frames. Default pacing requests 50,000 aggregate events/s for one second (50,000 events); positional arguments override rate and duration. It reports scheduled submissions, accepted and delivered counts, all visible drop counters, per-source exact sequence/payload/identity validation, a content checksum, and retained/evicted history counts. For each scheduled event, the monotonic latency marker is sampled before fixture construction, after its pacing wait, and stored in the event timestamp. Each receiver samples monotonic time immediately after appending a batch to Trace, so all events in that batch use the same receipt time. The measured interval runs from that marker through Trace append; it includes fixture construction, submission/publication, capture flush, queue dequeue and Trace append. Scheduled pacing, producer and receiver checksums, and post-receipt validation are part of the overall run workload but outside this per-event latency interval. Fixed 1-us histogram buckets report percentile upper bounds through 999 us; values in the overflow bucket are reported as at least 1,000 us. Histogram storage is fixed-size. The example excludes adapter I/O, GUI rendering, recording, and any physical bus.

One optimized run with Rust 1.100.0 on the shared Debian 13 x86_64 runner requested and delivered 50,000 events with zero producer or shared-budget rejection, receiver overflow, stop discard, validation mismatch or clock anomaly. The accepted and delivered checksum both equaled `0x47ed50eda6b03cdf`. Submission elapsed 1.109 s, or 45,097 offered events/s; Trace append latency p50 was at most 583 us, while p95 and p99 were at least 1,000 us (the histogram overflow threshold). Trace admitted all 50,000 events; its bounded histories retained 12,173 and evicted 37,827 across sources. These values describe this single short, synthetic software run. They are not a 30-minute profile or production reference measurement. The 30-minute, GUI, hardware-input, Windows, process-memory and real input-pacing gates remain open.

## Longer nominal pacing sample

`capture_trace_latency` retains its default and positional short-run interface: no arguments still request 50,000 events/s for 1,000 nominal ms, and `[EVENTS_PER_SECOND] [DURATION_MS]` can now request up to 1,800,000 nominal ms (30 minutes). At the configured maximum of 250,000 events/s, the checked event-count bound is 450,000,000. The per-source queues, Trace byte/batch limits and fixed histogram remain bounded; no event-per-duration latency list is retained. The nominal duration determines the requested event count and pacing schedule, not a hard wall-clock cutoff. Event creation, checksums and producer work can make measured submission time exceed the nominal schedule. Reported offered rate uses actual submission elapsed time.

Example Linux reproduction and peak process RSS:

```sh
cargo build --release -p canexus-core --example capture_trace_latency
timeout --signal=TERM --kill-after=10s 120s \
  /usr/bin/time -v target/release/examples/capture_trace_latency 50000 60000
```

For a 30-minute nominal schedule, replace `60000` with `1800000` and set a correspondingly longer external timeout. No 30-minute run is reported here.

The 60-second nominal sample on the pinned Linux x86_64 runner (Rust 1.100.0; two logical CPUs available to the process) requested, offered, accepted and delivered 3,000,000 events. Submission took 69.027 s (43,461 offered events/s); completion including stop/drain was 69.028 s. Producer/session rejections, shared-budget rejection, receiver overflow, stop discard, validation mismatch and clock anomaly were all zero. Accepted and delivered checksums matched at `0x17bfcfb18d0a6aa6`. Trace admitted all 3,000,000 events, retained 11,794 and evicted 2,988,206. The fixed histogram sampled 3,000,000 latencies: p50 was at most 595 us; p95 and p99 were at least 1,000 us (overflow threshold). Peak main-process RSS was 8,576 KiB, read from Linux `wait4` resource usage because `/usr/bin/time` was not installed in the execution image; the command above is the standard reproduction for Linux hosts with GNU time. This is one short synthetic soak, not a 30-minute run or an acceptance result. The duration overrun reflects actual producer/measurement work and must be considered when interpreting nominal target rate.

## 30-minute nominal attempt and loss diagnosis

A release run on Linux x86_64 at commit `ef575d1` requested 50,000 events/s for 1,800,000 nominal ms (90,000,000 events). It offered and accepted all 90,000,000 events, delivered 89,999,928, and reported 72 receiver-overflow events, with no producer rejection, shared-budget rejection or stop discard. Submission elapsed 2,059.551 s (43,699 offered events/s); completion elapsed 2,059.552 s. Peak main-process RSS was 10,564 KiB from Linux `wait4` resource usage. This attempt exited 1 after reporting genuine queue loss and did not pass the zero-loss expectation; it is not acceptance evidence.

That pre-fix run also printed 2,361,531 `validation_mismatches`. The old validator compared each received sequence with the next consecutive expected number, so once events were dropped, later valid events were counted as mismatches. That aggregate is not an independent count of corrupted payloads. The current validator checks each frame against the fixture derived from that event's actual sequence and counts forward-gap observations separately from duplicate/nonmonotone sequence events. It reports an exact missing-sequence count and reconciles it with known loss counters only when every source stream is monotonic; if any order error occurs, the missing count and reconciliation are unavailable rather than an estimate. Any known loss and any order error remain strict failures. Focused tests cover ordered interior/trailing gaps, a reordered stream, a duplicate, a valid post-gap frame and corrupted payload. The corrected validator has not been run over the 90M fixture; no payload-integrity conclusion is inferred from the old cascade. The original full stdout/stderr and binary hash remain in `/workspace/work/DEV-009-soak-ef575d1/run.log`, `run_metadata.txt` and `binary.sha256` for the exact run.
