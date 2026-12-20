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
| 011–017 | service tests for rebalance, late samples, sticky loss, generation churn, coalescing and independent recorder delivery; ADR-008 case 11: lost input frames (decode-queue drop or live sequence jump) store an explicit `Gap` before the next decoded sample (`lost_input_frames_mark_a_gap_and_decoding_recovers`); case 13: capture loss during DAQ retires the acquisition, series become unavailable without later samples (`xcp_dynamic_capture_loss_makes_samples_unavailable`) | Reference memory and sustained recording runs |
| 019 | lifecycle tests with bounded ingest and Recorder, project isolation, failed stop, incomplete output and successful finalization | File-specific integration and complete host workflows |
| 022–024 | shared metadata, explicit invalid raw readings, independent clock quality and optional uncertainty, three declared DBC cycles for staleness, no implicit aperiodic deadline, paused replay tests | Additional provider freshness and conversion policies |
| 025–026, 029–030 | instrumented virtual provider in service/lifecycle.rs, route rates, queue status, retention and shutdown tests | Reference throughput and latency evidence |
| 027 | Separate #516 scope | External API review and qualification |
| 028 | Replay producer and explicit timeline tests; XCP DAQ samples decoded from recorded raw frames with the saved decode context (`measurement::xcp_replay`, Studio round trip and live/replay agreement tests) | Further offline record classes; multi-acquisition recordings in loop playback |

## Raw recording and XCP replay

Per DEV-DEC-049 a recording stores raw bus traffic only. A dynamic XCP DAQ acquisition contributes its decode context: route, source and channel, START response sequence, ODT layout, timestamp mode, conversions, logical signal bindings and build identity. The capture worker takes the context once per acquisition and hands it to the `RecordingTap`; no file I/O runs on the capture or GUI thread. The finalizer appends every context to `xcp-daq-contexts.jsonl` in the run directory before the completion marker. A missing or unwritable context fails the recording visibly and leaves it without a completion marker.

On open, the replay loads the contexts of a run directory (at most 256 contexts, 4,096 entries and 8 MiB) and decodes received DTO frames after the START response of the matching route. Each sample keeps its recording-relative timeline time and ECU timestamp. A malformed or rejected context is an explicit open warning; XCP measurements are then not replayed rather than decoded with a guessed layout. Packets that do not match their layout are counted, not decoded. Imported logs carry no context.

Run `cargo test --locked -p canexus-core --lib measurement::` and the workspace and native gates in [CI.md](CI.md). Results belong in STATUS and the PR. No requirement status changes.
