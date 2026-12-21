# DEV-012 — Interactive Generator runtime handoff

Status: implementation in progress; draft PR #359. Verification and integration are not complete.

## Ownership and boundary

The capture worker owns one `InteractiveRuntime` and the existing shared
`TxScheduler` per measurement. There are no widget-owned timers or transmit
threads. The portable configuration and stable widget/message/group IDs belong
to the configuration/UI agents. Never persist `Generation`, `RunId`, scheduler
job/request IDs, counters, authorizations or pending commands.

## Typed integration surface

Import `canexus_core::transmit::interactive`. The desktop sends
`TxCommand::Interactive(Box<InteractiveRequest>)` through the existing
`TxLink::send` bounded worker queue; read `TxLink::status().interactive`.
The optional snapshot is present after the capture worker binds its generation.

- `MessageKey { generator: GeneratorId, message: MessageId }` identifies a
  configured message; widget IDs must be project-unique, message IDs
  generator-local. `GroupId` is generator-local.
- `InteractiveRequest { generation, serial, action }`: take the generation
  from the current live snapshot, not from disk. Use a unique caller serial
  to correlate the latest command result. The latest result is a bounded
  single slot, not a durable acknowledgement stream; it can be superseded.
  Queue-full/closed errors must be handled by the caller.
- `StartMessage { key, group, enabled, plan }`: construct
  `MessagePlan::Scheduled(TxJobSpec::OneShot / Cyclic / SignalDriven)`,
  `MessagePlan::OnChange { channel, baseline }`, or
  `MessagePlan::Waveform { program, run }`.
- `StartGroup(Vec<StartMessage>)` is atomic with respect to dispatch.
  Supply only enabled selected members. A duplicate, disabled entry,
  unauthorized endpoint or invalid job rejects the entire start. Already
  running or still pending messages cannot be restarted implicitly.
- `Stop(key)`, `StopGroup { generator, group }`, `StopGenerator(id)`,
  `SetEnabled { key, enabled }` and `Remove(key)` do not require TX permission.
  Disabling withdraws jobs and unaccepted requests; enabling does not send.
  Use the existing central safety Stop All path for emergency stop, not the
  ordinary bounded command queue.
- `UpdateFrame { run, frame }` transmits no configuration. The validated
  encoded frame must retain CAN ID, flags and DLC. For on-change plans,
  DBC values are encoded by the signal editor before sending this update.
  `UpdateSignal { run, name, value }` updates one active DBC signal;
  `ReplaceSignals { run, values }` atomically replaces the active signal set
  (including multiplexor selection) without replacing the DBC definition.
  Invalid updates retain the previous state. Previously issued requests
  retain their immutable frames. Routing/timing changes require explicit
  stop and restart. Waveform plans are immutable compiled patterns.
- `MessageStatus.run` supplies the exact current run identity for live edits.
  Never reuse a previous generation or run ID when restarting a message.

## Scheduling and overload decisions

The common scheduler orders competing jobs by scheduled deadline then JobId
(admission order for equal deadlines). Identical CAN IDs on the same channel
are allowed as separate intentional jobs; this is not physical CAN arbitration.
Group start follows supplied order. A failed group withdraws any tentatively
admitted work before the worker polls the scheduler.

On-change starts idle, with no initial transmission. Changed encoded frames
schedule one request; multiple updates before polling coalesce to the latest
payload and keep the first change deadline. Repeated identical updates are
ignored. Already-issued requests are not rewritten. No guarantee of delivering
every intermediate signal value is made under overload.

Shared defaults: 32 active jobs, 16 requests per poll, 256 pending requests,
1024 queued scheduler events with reserved safety slots. Registry limits:
512 retained message identities per measurement, 32 entries per group start.
The desktop command queue holds 64 commands. Stop/Remove frees work;
Remove frees retained message identity. The scheduler poll batch and desktop
outbox are preallocated/reused; pending maps and reporting still allocate.
There is no claim of an allocation-free hot path or hard real-time behavior.

## Authorization and shutdown

Existing measurement-bound TX readiness (REQ-TX-020) is established only
after successful capture startup, through the existing TxGate/AppService.
Starts and live updates check the exact endpoint grants at worker dispatch,
and scheduler admission checks channel authorization again. No configuration
load, widget creation, enable toggle or readiness transition transmits.
The existing protected CANopen ownership restrictions remain in force.
Compiled waveforms use the same authorized TX endpoints as other jobs (DEV-014). Physical bench qualification remains open.

Central Stop All withdraws work across producers without revoking readiness.
Disarm, session disposal, project change, adapter loss and bus-off use the
existing shared safety lifecycle. The desktop currently conservatively
disarms all TX on an endpoint fault. Queued interactive commands may be
discarded by central safety processing; inspect live state before retrying,
and never retry a start automatically. Already accepted hardware frames
cannot be recalled.

## Outcome semantics

A successful command means admission/update, not successful wire TX.
Requested, host-accepted, hardware-confirmed, synthetic-confirmed, failed,
cancelled and missed slots are distinct counters. Existing physical adapter
reports are host acceptance; Tx-direction observations are not automatically
correlated to a specific scheduler request. Exact hardware per-job
confirmation requires a qualified correlation path. Do not label host
acceptance as bus transmission.

Deadline misses use the scheduler lateness tolerance; max lateness and
maximum change of consecutive request lateness measure host scheduling
jitter, not physical bus timing. Missing events mark evidence incomplete;
lost terminal evidence is not fabricated as successful completion.

## Verification

Deterministic core regression fixtures in `tests/interactive_tx.rs` cover
literal and multiplexed DBC updates, finite slot counts, missed slots,
CAN FD change mode, coalescing, overload, competing jobs, group rollback,
independent identities, authorization, generation changes, disable/re-enable,
shutdown and separated confirmation origins. Existing desktop send-engine
multiplex tests retain the same job identity.

No local Rust toolchain is available in this implementation environment.
Do not mark DEV-012 complete or merge without the repository CI gates and
review. Physical per-request correlation, real adapter timing qualification
and UI/persistence integration are not claimed here. Shared backlog/status
files are left to integration to avoid conflicts with parallel agents.
