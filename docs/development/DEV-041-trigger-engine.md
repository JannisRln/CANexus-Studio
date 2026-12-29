# DEV-041 — Headless trigger engine with pre-trigger history

**Branch:** `feat/DEV-041-trigger-engine` · **Scope:** `canexus_core::trigger` (`trigger.rs`, `trigger/{action,capture,condition,node}.rs`). No GUI, CLI, script runtime, logging or TX dispatch.

## Design

Sans-IO: `TriggerEngine::on_frame(&Observed<CanFrame>)` and `on_time(Duration)` return `Vec<TriggerOutput>` (`Fired(TriggerFiring)`, `Snapshot(TriggerSnapshot)`). The engine performs no side effect; the caller dispatches actions.

- **Typed builder only.** Conditions are `Condition` values (`Condition::and/or/not/count/within`, `FrameCondition`, `SignalCondition`, `TimeCondition`), triggers are made with `TriggerBuilder`. The textual expression syntax is an OPEN decision; none is implemented or parsed.
- **Level vs pulse.** Each node yields a level and a pulse. Pulses: frame match, signal Rising/Falling/Crossing/Change, periodic tick, count. Levels: absolute/after-start time, signal Compare (latest decoded value), `within`. A trigger fires on a root pulse or a false-to-true root level transition (edge-triggered). A level already true when the trigger is added fires on the first evaluation. `And` of two distinct frame pulses never coincides; use `within(frameA, window)` AND frameB. `Not` is accepted only over pure-level subtrees.
- **Re-arm:** `Once` (until `rearm`), `Every`, `Holdoff(d)`; suppressed edges are counted per trigger.
- **Order:** triggers evaluate in insertion order; all `And`/`Or` children are evaluated (no short circuit) so state stays deterministic. Within one event, snapshot completions of a trigger precede its firing.
- **Clock:** engine time is a monotonic `Duration`: the first frame with a representable `elapsed_ns()` locks the clock domain; frames of other domains are skipped entirely (not evaluated, no history, no effect on time or epoch) and counted in `foreign_clock_frames`; regressions are clamped and counted. `start(now)` sets the epoch, otherwise the first observed time is the epoch.
- **Bus events (2026-12-27):** `Condition::Bus` is a pulse for an error frame or for entering a controller error state, on one or every channel. The host feeds them with `on_bus_event`. An event with the clock of the frames counts at its own time, but never before the last frame; one with another clock counts at the host's current engine time, so it is never skipped. Without any frame, the first bus event starts a provisional clock; when the first frame brings another clock, holdoffs, windows and deadlines move with it. The firing and its snapshot name the bus event as the cause; it is not one of the frames in the snapshot. `transmit::sequence` refuses these conditions, because a sequence sees frames only.
- **Measured values (2026-12-29):** `Condition::Value` tests a signal of the measurement store. The host watches the signals named by `Condition::measured_signals` with `SignalFeed::watch` and hands the values to `on_value`. Each bus has its own state; one that matches is enough. The firing has the time and the frame of the value, which can lie before the newest frame. `None` invalidates the remembered value like a decode error. `transmit::sequence` never gets values.
- **Signals:** physical value via `DbcMessage::decode_signals`; the message is cloned at build time. A decode error, non-finite value or multiplexed-out signal invalidates the remembered sample: `Compare` is false and the next valid sample forms no edge (no spurious Rising/Crossing on recovery or mux reactivation). Failures are counted (`signal_decode_errors`). A message is decoded once per frame (shared via `SignalCondition::new_shared`). Thresholds must be finite.
- **Actions (REQ-TX-012):** `TriggerAction` = Bookmark, Notify, StartLogging/StopLogging, StartTx/StopTx, InvokeScript. `StartTx` and `InvokeScript` carry `requires: RequiredAuthorization` (`TxStart`, `ScriptInvocation`); `required_authorization()` exposes it, and `add` rejects forged mismatches. The dispatcher must check `transmit::TxAuthorization` / script permission. `StopTx` is ungated. `TxJobRef` and `ScriptId` are host-assigned references, not scheduler `JobId`s.
- **Capture (REQ-TX-013):** per-trigger ring (frames and optional payload-byte bound). On fire, `TriggerSnapshot` holds up to N frames before the trigger frame (`trigger_frame` is separate and absent for time-driven firings) and M after. Flags: `pre_history_short` (fewer frames observed than requested), `pre_byte_limited` (byte bound evicted), `pre_missing_events` / `post_missing_events`, `post_incomplete` (timeout or `flush`). Disabling a trigger completes its pending snapshots as incomplete and drops the ring; after re-enable snapshots report `pre_history_short` until it refills. Concurrent collecting snapshots are bounded by `max_pending`; excess firings report `SnapshotDisposition::Suppressed`.
- **Loss information:** observations carry no gap events. Missing events are inferred from per-source `RawEventId::sequence` gaps; this is a heuristic that also counts events the caller filtered out before feeding. Feed the unfiltered source stream for meaningful values.
- **Bounds (`EngineLimits`):** triggers 64, depth 8, nodes 64, actions 16, text 256 B, pre/post frames 65 536, pending 8, total buffered frames 262 144 (counted as `pre*(max_pending+1) + post*max_pending` per trigger), depth ceiling 32, tracked sources 1 024, count n at most 256, data matcher 64 B. Violations are typed errors at `add`.

## Traceability

| Requirement | Status | Implementation | Tests |
|---|---|---|---|
| REQ-TX-011 (Accepted) | time, frame, signal, measured value, bus error, AND/OR; no text syntax | `condition`, `node`, `TriggerBuilder` | `tests/trigger_conditions.rs`: frame_condition_*, time_conditions_*, and_or_not_*, level_conditions_*, count_in_window_*, signal_level_compare_*, condition_bounds_*; `tests/trigger_bus_events.rs` (all); `tests/trigger_values.rs` (all) |
| REQ-TX-012 (Proposed) | partial: emission only, no dispatch | `action` | actions_are_emitted_*, forged_authorization_*, trigger_count_and_action_bounds_* |
| REQ-TX-013 (Proposed) | partial: CAN frames; loss is inferred | `capture` | `tests/trigger_capture.rs` (all) |
| Re-arm/determinism | | `RearmPolicy`, insertion order | once_holdoff_*, evaluation_order_* |

Requirement statuses are unchanged.

## Lifecycle increment (2026-12-14)

`TriggerEngine::remove` frees a trigger's slot and reserved capture budget and keeps the evaluation order of the others. `TriggerEngine::replace` validates the new definition as if the old one were gone (so a full engine can still replace) and swaps it in place; on error the engine is unchanged. Both complete the retired trigger's collecting snapshots as incomplete. `len`, `is_empty` and `reserved_buffer_frames` expose the occupancy. Tests: `tests/trigger_lifecycle.rs`.

## Open decisions and follow-ups

- Trigger expression text syntax (builder API only for now).
- Explicit upstream-loss events to replace the sequence-gap heuristic.
- Dispatcher with TX authorization/script policy, logging targets, UI; engine wiring to capture sessions.
- Non-CAN transports (Ethernet) need their own frame conditions; the engine currently takes `Observed<CanFrame>`.
- Byte accounting counts payload bytes only, not envelope overhead.
