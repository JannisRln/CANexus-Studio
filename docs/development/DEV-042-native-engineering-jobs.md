# DEV-042 native engineering jobs — ownership bridge increment

> 2026-12-27: Cyclic messages of scripts do not use this bridge. They run in the
> transmit engine of the measurement ([DEV-DEC-108](DECISIONS.md),
> [rules](DEV-042-script-engine.md#scripts-as-measurement-nodes-2026-12-22)).
> The bridge stays without a caller; it covers prepared batches, sequences and
> deadlines, which scripts cannot submit yet.

Status: implementation candidate, not integrated and not verified. Base main
`de2bab66bbd97f2825fbbd94330a343874074ad3`. Branch
`feat/DEV-042-native-engineering-jobs`. No changes to the scheduler,
desktop TX engine, existing Python IPC/SDK or shared status documents.

## Contract and safety

The bridge borrows the measurement's existing `TxScheduler` and uses
the existing `AppService` operation registry for bounded asynchronous
admission and results. The script's service client is its non-reused worker
identity; the operation ID is its job correlation ID. A trusted host resolves
logical channels and supplies the exact runtime channel/endpoint route.
The inert Rust-only PreparedTxBatch validates declaration IDs, logical names
and bounded scheduler shape before activation. It resolves all routes before
start and rolls back already admitted jobs if later admission fails, under
the host's existing activation barrier (no polling during the transaction).
The preparation batch is consumed on activation; source/configuration
revision checks still belong to the existing preparation supervisor.
One transmit endpoint per job in this increment; no implicit approval,
arming, launch, acquisition or protocol implementation. A virtual binding
must name the corresponding endpoint index. Physical route resolution is
the trusted measurement host's responsibility, not a script input.

The following order is mandatory for integration:

1. At authorized activation create exactly one bridge per measurement
   scheduler and assign each worker a fresh service client. Do not copy
   approvals from a GUI client. Prepare definitions are inert.
2. On the existing native worker call reconcile before polling the shared
   scheduler, processing pending confirmations and before handing requests to
   the adapter; include next_deadline
   in its wake calculation. Validate each script-owned request again at
   the final dispatch fence under the established service/TX lock order.
   Existing scheduler and adapter checks still apply to all requests.
3. On worker exit/cancellation fence new commands, cancel_worker and
   disconnect the client. A disconnected/expired/revoked operation is also
   detected by reconcile even with no Python traffic. Reconcile central
   Stop all and generation changes; withdraw unclaimed adapter requests
   via the existing pending-set/adapter-queue fence. A withdrawn request must
   never bypass dispatch checks merely because its registry entry no longer exists. Driver-accepted frames
   cannot be recalled. Do not restore jobs on reconnect.
4. Fan out each drained scheduler event exactly once to the bridge in
   addition to existing consumers. After reconcile and complete event fanout,
   call finish. A completed schedule is not confirmation; wait for pending
   requests to settle. Results distinguish request lateness, hardware versus
   other confirmation provenance, failures, deadline, cancellation, skipped
   slots and conservative global event loss and duplicate/out-of-order fanout. Service Done means result
   delivery, not successful transmission. Revoked clients cannot obtain results.

The registry cannot enforce its contract if the host bypasses these hooks;
do not expose it to Python until the integration and queue-race tests pass.
Never create a private scheduler per worker. No claims of hard real-time
execution or hardware timing qualification.

## Coordination and traceability

| Requirement | Candidate evidence | Status |
| --- | --- | --- |
| REQ-SCR-006 / 029, REQ-TX-001 | One-shot/cyclic/sequence via borrowed scheduler, signal update via existing encoder; native periods fixture | Partial, no SDK/host integration |
| REQ-SCR-028 / 030 | Inert validated logical declarations, batch activation rollback; exact live client/endpoint/generation check | Partial; prepare declaration IPC and activation barrier pending |
| REQ-TX-009 / 020, DEV-DEC-021 / 027 | Shared service grants, operation fence, pending withdrawal, disconnect/revoke/stop/stale-generation fixtures | Partial; actual worker crash, final adapter fence and concurrent host integration pending; lease and project-close fixtures authored |
| REQ-TX-010 / SCR-034 | Aggregate evidence and release microbenchmark target | Partial, unexecuted |
| REQ-SCR-031 | No execution plan introduced | Proposed, pending integration decision |

Remaining: agree SDK contracts with Agent 6 and lifecycle/activation with
Agents 1/4; coordinate native worker command, event fanout and final TX fence
with Interactive Generator integrator (#348) and Script Manager (#347).
Payload updates require central scheduler support, not a duplicate cyclic
engine. RX waits require an independent source grant; the bridge rejects
them for now. Signal-trigger conditions, standalone timers, protocol operations,
stored prepared declarations in IPC, DBC resource binding during preparation and public SDK remain open.
Do not promote DEV-042 or any requirement to Done.

## Verification

Run the existing locked Windows/Linux workspace and script-engine workflows
on the exact candidate head. Local git clone/network and Rust toolchain are
unavailable in the authoring environment. No formatter, Clippy, build, test
or benchmark execution is claimed locally.

Reproducible virtual-time microbenchmark (no hardware, no CPython):

```sh
cargo test --locked -p canexus-core --release --test native_script_jobs benchmark_native_periods_without_worker_ipc -- --ignored --nocapture
```

Record CPU, OS, compiler, release profile, elapsed time and periods/s. This
is a scheduler/ownership bridge throughput measurement, not a bus timing,
worker suspend or actual hardware confirmation benchmark.
