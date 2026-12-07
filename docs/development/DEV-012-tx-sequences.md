# DEV-012 — Headless TX sequence engine (increment 2)

**Branch:** `feat/DEV-012-tx-sequences` · **Scope:** `canexus_core::transmit::sequence`, virtual targets. No GUI, CLI, script binding or persistence.

## Design

Sans-IO. `SequenceDefinition::new(steps, &SequenceLimits)` validates a bounded step list; `SequenceRunner` executes it, driven by `start`, `on_time(now)`, `on_frame(&Observed<CanFrame>, now)` and `cancel`. The runner owns no clock, thread or I/O; the host passes the `TxScheduler` and `TxAuthorization` to each call.

Steps: `Send`, `Wait(d)`, `WaitFor{condition, timeout, on_timeout}`, `Goto{target, max_iterations}`, `Stop`. `on_timeout` is `Fail`, `Continue` or `Goto{target, max_retries}` (retries exhausted fails: the error branch).

- **Conditions:** `WaitFor` reuses the typed `trigger::Condition` tree (frame and DBC signal conditions, DEV-DEC-017: typed only, no text syntax). Each wait uses a fresh single-trigger `TriggerEngine`, so earlier traffic never satisfies it; frames stamped before the wait began are ignored. Time conditions are rejected (`TimeConditionNotAllowed`); the step timeout covers time. Frames need a representable elapsed time, in one clock domain, aligned with the host `now`.
- **Authorization:** `Send` calls `TxScheduler::start(OneShot)`, so registration, channel coverage and `allow_physical` are checked per send; nothing is sent before `start`. A denial fails the sequence with `SequenceFailure::Unauthorized` and a `Failed` event (the scheduler also emits `Rejected`). Not pre-flighted: a later unauthorized send fails when reached, after earlier sends already went out.
- **Cancel/failure:** `cancel` is immediate and idempotent and stops this sequence's still-active scheduler jobs (queued, unpolled sends are withdrawn). Failure does the same. Hosts must poll the scheduler between ticks to release requests.
- **Time:** monotonic, regressions clamped; a step's timeline starts at the `now` of the call that entered it (no catch-up bursts). A frame in the same call as a deadline loses to the timeout.
- **Events:** `SequenceEvent{seq, at, kind}` with gap-detectable `seq`, bounded queue, `events_dropped()`; kinds Started, Sent, WaitElapsed, ConditionMet, TimedOut, Jumped, Completed, Failed, Cancelled. Mirrors `TxEvent`; not merged into the scheduler stream yet.

## Limits (`SequenceLimits` defaults)

| Limit | Default |
|---|---|
| steps per definition | 256 |
| loop/retry count | 1..=10 000 |
| steps processed per call | 64 (rest resumes next call) |
| queued events | 256 |

Validation errors (typed): `Empty`, `TooManySteps`, `TargetOutOfRange`, `ZeroDuration`, `BadIterations`, `LoopWithoutWait` (any control-flow cycle, including timeout edges, that never passes a `Wait`/`WaitFor`), `Condition`, `TimeConditionNotAllowed`. Backward jumps reset counters of the loop body so nested loops re-arm.

## Traceability

| Requirement | Status | Implementation | Tests (`tests/transmit_sequence.rs`) |
|---|---|---|---|
| REQ-TX-001 (Accepted) | sequence-based transmissions, partial: no persistence/UI | `SequenceDefinition`, `SequenceRunner` | send_wait_send_*, goto_loop_*, nested_loops_*, request_then_response_* |
| REQ-TX-004 (Proposed) | timer, frame, signal waits with timeout/error branch; protocol-response waits only via frame match | `WaitFor`, `SequenceTimeout` | wait_for_frame_*, timeout_*, signal_condition_wait |
| REQ-TX-007/009 | cancel, failure cleanup | `cancel`, `SequenceStatus` | cancel_mid_wait_* |
| REQ-TX-008/017 | scheduler authorization path | `Send` via `TxScheduler::start` | unauthorized_*, physical_channel_* |
| REQ-TX-010 | sequence event stream | `SequenceEvent` | event_queue_is_bounded_*, timeout_fail_* |

Requirement statuses are unchanged.

## Open / follow-ups

Persistence format and project storage; GUI editor; script bindings; adapter-failure feedback into the runner; ISO-TP/UDS/XCP response waits as typed conditions; merging events into `TxEvent`; authorization pre-flight and policy (open decision).
