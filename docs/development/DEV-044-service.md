# DEV-044 Central measurement service

In Progress. [ADR-008](../requirements/23-adr-008-central-measurement-engine.md) and DEV-DEC-042 remain authoritative. Base `0c7f4a6e` includes #507 and its predecessors #499 and #503. The indexed planner and initial fan-out are extracted from #516 at `458c8b18`. Its external ABI and qualification scope stay separate. Reconcile those files against this service when resuming #516.

## Ownership and memory

The Core `measurement::runtime::SignalHub` owns one active timeline per context. Use separate contexts for concurrent sessions. A live producer binds its AppService session including project generation. Offline opens allocate distinct replay sessions. A seek fences queued batches. A portable DBC or XCP selector resolves into a catalog object before the actual source, channel, artifact and epoch qualify a series. A route ID identifies the configured acquisition. Neither a route ID nor a symbol address belongs in workspace storage.

The desktop submits passive widget demand to `StoreState::replace_views`. The Core registry resolves demand before bus discovery and a single delivery shard owns each observed bus series. All views share its history. Consumers can inspect the latest slot, poll coalesced notifications or read the retained time range. No paint callback drives capture. The existing active XCP owner still gates all ECU operations.

- Generic service defaults allow 1,024 acquisitions and 4,096 subscriptions. 128 MiB covers inline history and latest slots per context. 64 MiB separately covers delivery slots. Equal history shares rebalance on plan changes. `Service::budget` adds an estimated control allocation including candidate plan overlap and caller-supplied indirect metadata. Hosts must bound their key data, capability lists and externally owned resources. This estimate excludes allocator internals and process-wide dependencies.
- The passive decoder allows 256 objects, 512 observed bus series and 4,096 view bindings, up to 256 owners per series. The 16-binding limit belongs to an individual widget. Geometric bus reservations divide one shared history budget, capped at 16,384 samples per series. The per-series delivery bound is one notification per passive owner. Selection and series metadata have a 64 KiB dynamic allowance each plus validated XCP selectors. Per DEV-DEC-050 nothing is dropped for an undersized buffer. Live capture batches enter the decode queue as weak handles to the retained Trace history: no copy and no pinned capture memory. The capture raises the queue bound to its retained batch count plus its ingest queue (at most 2,097,152 entries), so the decoder may lag by the whole retained history. Queue storage grows only while the decoder lags and shrinks back to 256 entries afterwards. A batch that retention released before decoding counts in `retention_lost_frames` and becomes a gap. A stopping capture waits up to 5 s for the decoder before releasing its history. Replay chunks (up to 512 frames or 4,096 XCP observations) wait for queue space instead of dropping. Account separately for shared DBC resources, derived catalogs and in-flight producer/worker batches.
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
| 028 | Replay producer and explicit timeline tests; XCP DAQ samples decoded from recorded raw frames with the saved decode context (`measurement::xcp_replay`, Studio round trip and live/replay agreement tests); loop playback with several acquisitions (`loop_playback_decodes_every_pass_of_a_multi_acquisition_recording`) | Further offline record classes |

## CANopen PDO signals

A CANopen Network Explorer assigns EDS/DCF files to a logical channel and node. The desktop loads the assignments of all pages on a worker thread and installs every enabled PDO with mapped objects as a passive `FrameSource`. The Signal Explorer lists the objects under **CANopen PDO signals**; tick or drag them into Graphics or Numeric like DBC signals. Live capture and replay use the same path. Nothing is transmitted.

- **Boundary:** `measurement::frame_source` in the Core defines the trait and the portable identity `CanopenSignalKey` (description path, channel, node, PDO direction and number, object address and name). `canopen::measurement` in `canexus-plugin-canopen` implements it with the existing PDO decoder, so the Core has no CANopen decoder of its own.
- **Not verified:** the layout comes from the file, not the device. A remapped PDO of the same length is decoded with the wrong layout.
- **Quality:** a wrong payload length or an invalid BOOLEAN makes all objects of that PDO invalid. A NaN or infinite float is invalid and keeps its raw bits. Lost frames leave a gap marker.
- **Freshness:** a TPDO of transmission type 254 or 255 with an event timer is stale after three periods. All other PDOs have no deadline.
- **Replacement:** changed assignments replace the whole set atomically and drop the old CANopen samples. DBC and XCP samples stay. A saved signal without a loaded description is shown as unavailable.
- **Limits:** 128 device assignments, 1,024 PDOs and 16,384 objects per context. An unreadable description or unusable PDO is named in the Signal Explorer and does not affect the others. An object mapped twice in one PDO is read from its first slot.
- **Open:** units and scaling, value names, SDO polling, a check against the device's actual mapping, CANopen FD.

## Raw recording and XCP replay

Per DEV-DEC-049 a recording stores raw bus traffic only. A dynamic XCP DAQ acquisition contributes its decode context: route, source and channel, START response sequence, ODT layout, timestamp mode, conversions, logical signal bindings and build identity. The capture worker takes the context once per acquisition and hands it to the `RecordingTap`; no file I/O runs on the capture or GUI thread. The finalizer appends every context to `xcp-daq-contexts.jsonl` in the run directory before the completion marker. If the capture ends before the recording is stopped, the recording keeps the contexts of its capture. A missing or unwritable context fails the recording visibly and leaves it without a completion marker.

On open, the replay loads the contexts of a run directory (at most 256 contexts, 4,096 entries and 8 MiB) and decodes received DTO frames after the START response of the matching route. Each sample keeps its recording-relative timeline time and ECU timestamp. A malformed or rejected context is an explicit open warning; XCP measurements are then not replayed rather than decoded with a guessed layout. Packets that do not match their layout are counted, not decoded. Imported logs carry no context.

A loop wrap is a position jump like a seek: samples and message timing of the finished pass are discarded and the next pass decodes from the range start, beginning with its first XCP acquisition.

Run `cargo test --locked -p canexus-core --lib measurement::` and the workspace and native gates in [CI.md](CI.md). Results belong in STATUS and the PR. No requirement status changes.
