# DEV-044 Central measurement service

In Progress. [ADR-008](../requirements/23-adr-008-central-measurement-engine.md) and DEV-DEC-042 remain authoritative. Base `0c7f4a6e` includes #507 and its predecessors #499 and #503. The indexed planner and initial fan-out are extracted from #516 at `458c8b18`. Its external ABI and qualification scope stay separate. Reconcile those files against this service when resuming #516.

## Ownership and memory

The Core `measurement::runtime::SignalHub` owns one active timeline per context. Use separate contexts for concurrent sessions. A live producer binds its AppService session including project generation. Offline opens allocate distinct replay sessions. A seek fences queued batches. A portable DBC or XCP selector resolves into a catalog object before the actual source, channel, artifact and epoch qualify a series. A route ID identifies the configured acquisition. Neither a route ID nor a symbol address belongs in workspace storage.

The desktop submits passive widget demand to `StoreState::replace_views`. The Core registry resolves demand before bus discovery and a single delivery shard owns each observed bus series. All views share its history. Consumers can inspect the latest slot, poll coalesced notifications or read the retained time range. No paint callback drives capture. The existing active XCP owner still gates all ECU operations.

- Generic service defaults allow 1,024 acquisitions and 4,096 subscriptions. 128 MiB covers inline history and latest slots per context. 64 MiB separately covers delivery slots. Equal history shares rebalance on plan changes. `Service::budget` adds an estimated control allocation including candidate plan overlap and caller-supplied indirect metadata. Hosts must bound their key data, capability lists and externally owned resources. This estimate excludes allocator internals and process-wide dependencies.
- The passive decoder allows 256 objects, 512 observed bus series and 4,096 view bindings, up to 256 owners per series. The 16-binding limit belongs to an individual widget. Geometric bus reservations divide one shared history budget, capped at 16,384 samples per series. The per-series delivery bound is one notification per passive owner. Selection and series metadata have a 64 KiB dynamic allowance each plus validated XCP selectors. Input has 64 chunks of up to 512 CAN frames or 4,096 XCP observations. Account separately for shared DBC resources, derived catalogs and in-flight producer/worker batches.
- Use EverySample with FailClosed for recording. Consume into the bounded Recording worker independently of view reads. Stop acquisition and drain before finalization. A rejected stop preserves the previous plan. Retirement reports lost and pending events. `close_project` checks writer acknowledgement under a shared timeout and reports missing writers, losses and write errors. Per DEV-DEC-049, durable recording uses the raw bus recorders, and replay decodes through this service. A recording must carry the XCP DAQ decode context; that context and its replay decoding are the remaining recording work.

## Requirement evidence

| REQ-MEAS | Core evidence and tests | Remaining qualification |
| --- | --- | --- |
| 001–003, 020–021 | measurement identity tests, runtime catalog replacement, producer and epoch fencing, XCP selector and raw-bit tests | Additional providers and real reconnects |
| 004–010, 018 | subscriptions, service and lifecycle tests for sharing, stable owner changes, unsupported rates, rollback and passive view replacement | Authorized device planning and native widget workflows |
| 011–017 | service tests for rebalance, late samples, sticky loss, generation churn, coalescing and independent recorder delivery | Reference memory and sustained recording runs |
| 019 | lifecycle tests with bounded ingest and Recorder, project isolation, failed stop, incomplete output and successful finalization | File-specific integration and complete host workflows |
| 022–024 | shared metadata, explicit invalid raw readings, independent clock quality and optional uncertainty, three declared DBC cycles for staleness, no implicit aperiodic deadline, paused replay tests | Additional provider freshness and conversion policies |
| 025–026, 029–030 | instrumented virtual provider in service/lifecycle.rs, route rates, queue status, retention and shutdown tests | Reference throughput and latency evidence |
| 027 | Separate #516 scope | External API review and qualification |
| 028 | Replay producer and explicit timeline tests | Further offline record classes |

Run `cargo test --locked -p canexus-core --lib measurement::` and the workspace and native gates in [CI.md](CI.md). Results belong in STATUS and the PR. No requirement status changes.
