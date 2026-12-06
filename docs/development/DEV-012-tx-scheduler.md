# DEV-012 — Headless CAN transmission scheduler (increment 1)

**Branch:** `feat/DEV-012-tx-scheduler` · **Scope:** `canexus_core::transmit`, virtual targets only. No GUI, CLI, script binding or real hardware path.

## Design

Sans-IO: the host passes monotonic `Duration` time to `start`, `poll` and `on_rx`; `poll` returns `TxRequest`s (bounded by `max_batch`) that an adapter executes and reports via `confirm` / `fail`. No threads, sleeps or clocks.

- Jobs: `OneShot`, `Cyclic` (initial delay, period, optional repetitions), `Sequence` (`SendFrame`, `Wait`, `WaitForRx` with id/mask, optional data mask, timeout, `Fail`/`Continue`), `SignalDriven` (existing `DbcMessage::encode_frame`; `update_signal` re-encodes, failures keep the last good frame).
- Ordering: due time, then job id. Equal-time work is deterministic.
- Timing (REQ-TX-006): lateness is measured and counted (`late`, `max_late_ns`, `late_tolerance`). After a stall, a cyclic job sends at most `max_catch_up` (default 1) late slots; the rest are skipped, counted in `missed_slots` and reported as `SlotsSkipped`. The final repetition is never skipped. No real-time guarantee beyond host loop and adapter.
- Bounds: `max_jobs`, `max_sequence_steps`, `max_batch`, `max_events`, `max_pending` (polling stalls with `backpressure_polls` until the adapter confirms/fails), `max_channels`.
- Events: `TxEvent { seq, at, timestamp, kind }`. `timestamp` is `Request` (scheduler time, not bus proof), `Confirmation(origin)` (adapter time, hardware/host/synthetic) or `Report`. Queue overflow drops the newest event, increments `events_dropped`, and the `seq` gap exposes it.
- `on_rx` precondition: call `poll(now)` for the same instant first. Frames before the wait began, or after its deadline, never match.

## Cancellation, expiry, resync, safety events

- `stop`, `stop_all` and `dispose` cancel requests already returned by `poll` (ids via `drain_cancelled()` and `Cancelled` events). Adapters must discard unexecuted cancelled requests; `confirm`/`fail` of a cancelled or unknown id is rejected with a `Rejected` event.
- `expire_pending(now)` fails requests unreported for `max_pending_age` (`Failed{AdapterTimeout}`), so backpressure cannot stall forever.
- A sequence behind its timeline by more than `max_sequence_lag` is re-anchored to now (`SequenceResync`), not replayed in a burst.
- `safety_reserve` queue slots are usable only by JobStopped, Cancelled, Rejected and Disposed events. Durations saturate at u64 nanoseconds.

## Authorization (OPEN decision, conservative default)

TX authorization defaults are an open decision in `10-transmission-trigger-replay.md`. Implemented behaviour: no jobs exist on load; `start(spec, &TxAuthorization, now)` is the only way to run one; every transmit channel must be registered (`Virtual`/`Physical`), covered by the token, and physical channels need `with_allow_physical(true)`. A denied job is not created and emits `Rejected`. A channel kind cannot change after registration. Making defaults configurable (for example an authorization policy provider, project-level pre-approval) is deferred until the decision is made; the check is isolated in `TxScheduler::start`.

## Traceability

| Requirement | Status | Implementation | Tests (`tests/transmit_scheduler.rs`, `transmit_virtual.rs`) |
|---|---|---|---|
| REQ-TX-001 (Accepted) | partial: trigger-initiated not included | `TxJobSpec` | one_shot_*, cyclic_*, sequence_*, signal_driven_* |
| REQ-TX-003 | partial: no start/stop conditions | cyclic parameters | cyclic_honours_initial_delay_period_and_repetitions |
| REQ-TX-004 | partial: timer and RX frame waits only | `TxStep::WaitForRx` | sequence_continues_*, sequence_timeout_* |
| REQ-TX-005 | partial: encoding only, no UI | `SignalDriven`, `update_signal` | signal_driven_job_encodes_and_re_encodes_on_update |
| REQ-TX-006 | partial | ordering, lateness, skip policy | simultaneous_jobs_*, missed_deadlines_*, skipping_never_* |
| REQ-TX-007/008 | partial | authorization, `active_jobs`, `stop_all` | authorization_denies_*, per_job_stop_and_stop_all_* , nothing_transmits_without_explicit_start |
| REQ-TX-009 | partial | `dispose(reason)` | dispose_stops_jobs_* |
| REQ-TX-010 | partial: no Trace/log sink | `TxEvent` | confirmation_and_failure_events_*, event_queue_is_bounded_* |
| REQ-TX-017 | partial: scheduler side only | physical confirmation flag | authorization_denies_* |
| REQ-HAL-002/REQ-TX-019 context | virtual loopback | test helper | transmit_virtual |

Requirement statuses are unchanged.

## Follow-ups

Trigger-initiated jobs (REQ-TX-011/012), signal-expression and protocol-response waits, Send panel/CLI/script bindings, real adapter ownership signals, authorization policy configuration, and jitter budgets (open decision).
