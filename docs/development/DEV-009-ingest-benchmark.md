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

The separate [`capture_trace_latency` example](../../crates/canexus-core/examples/capture_trace_latency.rs) drives four synthetic sources through `CaptureSession`, bounded shared-batch queues, receiver threads and bounded `TraceHistory`. It alternates Classic 8-byte and FD 64-byte frames. Default pacing requests 50,000 aggregate events/s for one second (50,000 events); positional arguments override rate and duration. It reports scheduled submissions, accepted and delivered counts, all visible drop counters, per-source exact sequence/payload/identity validation, a content checksum, and retained/evicted history counts. For each scheduled event, the monotonic start marker is sampled before fixture construction and stored in the event timestamp. Each receiver samples monotonic time immediately after appending a batch to Trace, so all events in that batch use the same receipt time. The measured interval is therefore pre-fixture-construction through Trace append and includes fixture construction, checksums, validation, scheduled pacing, capture flush and queue delivery. Fixed 1-us histogram buckets report percentile upper bounds through 999 us; values in the overflow bucket are reported as at least 1,000 us. Histogram storage is fixed-size. The example excludes adapter I/O, GUI rendering, recording, and any physical bus.

One optimized run with Rust 1.100.0 on the shared Debian 13 x86_64 runner requested and delivered 50,000 events with zero producer or shared-budget rejection, receiver overflow, stop discard, validation mismatch or clock anomaly. The accepted and delivered checksum both equaled `0x47ed50eda6b03cdf`. Submission elapsed 1.109 s, or 45,097 offered events/s; Trace append latency p50 was at most 583 us, while p95 and p99 were at least 1,000 us (the histogram overflow threshold). Trace admitted all 50,000 events; its bounded histories retained 12,173 and evicted 37,827 across sources. These values describe this single short, synthetic software run. They are not a 30-minute profile or production reference measurement. The 30-minute, GUI, hardware-input, Windows, process-memory and real input-pacing gates remain open.
