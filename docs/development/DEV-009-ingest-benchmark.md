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
