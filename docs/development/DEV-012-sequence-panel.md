# DEV-012 — Desktop Sequences section (Send panel)

**Branch:** `feat/DEV-012-sequence-panel` · **Scope:** `examples/craft-desktop` only; virtual channels only (REQ-TX-017). Integrates the headless engine of `docs/development/DEV-012-tx-sequences.md` into the Send panel. Requirement statuses are unchanged (REQ-TX-001 Accepted; REQ-TX-004/007/009/010 Proposed).

## Design

- `sequence_host.rs` (toolkit independent): owns one core `SequenceRunner` per running sequence and borrows the `TxEngine` scheduler per call, so every Send step uses the scheduler's channel registration and `TxAuthorization` (virtual channels 0/1). Bounded: 16 running sequences, 64 retained status entries, 64 log entries, 64 events drained per runner call. Status per sequence: state, current step, loop iterations (Goto jumps), timeout retries, frames sent, last failure, refusal message.
- `send_engine.rs`: `TxCommand::SeqStart { id, def }` / `SeqStop(id)`. A start while disarmed (or after dispose) is refused before a runner exists and shown as `Refused: Transmission is not armed`. Disarm, Stop all and dispose cancel every runner first (so no further send is issued) and then stop the scheduler jobs; queued requests are withdrawn by the existing `drain_cancelled` purge. `TxEngine::step` advances runner time; `feed_frames` feeds delivered frames to waiting runners.
- `capture.rs`: the worker feeds each delivered batch (the same unfiltered stream the trigger host sees) to `TxEngine::feed_frames`. The never-lost safety flags (disarm, Stop all) also discard queued `SeqStart` commands. Nothing blocks the UI: commands use the bounded `try_send` link; status is the published `TxStatus` snapshot (extended with `sequences` and `sequence_log`).
- `sequence_model.rs`: editor model. `SequenceDraft::build` snapshots Send-row frames (or inline frames) into a core `SequenceDefinition`; per-step errors and the `SequenceDefinition::new` error (empty, loop without wait, bad target, ...) are shown inline and keep Start disabled. Moving or removing steps re-points Goto and timeout-Goto targets. Step numbers are one-based in the UI.
- `sequence_panel.rs`: the "Sequences" collapsing section of the Send panel: create/delete sequences, add/move/remove steps (Send row or inline frame, Wait ms, Wait for with timeout and Fail/Continue/Go to step + retries, Goto + count, Stop), Start/Stop, status line and a bounded "Sequence events" list. WaitFor conditions reuse `trigger_model::LeafDraft` and `trigger_panel::leaf_ui` (frame and signal leaves; time conditions are not offered, the step timeout is the time mechanism). Every new widget has an accessible name.

## Traceability

| Requirement | Coverage | Tests |
|---|---|---|
| REQ-TX-001 | sequences from the GUI | `sequence_host::tests::steps_run_in_order_*`, `capture::tests::sequence_request_response_over_the_virtual_channel` |
| REQ-TX-004 | send, wait, wait-for, goto/loop, stop, retries on timeout | `sequence_model::tests::*`, `request_response_continues_*`, `timeout_retries_resend_*`, `loops_count_iterations_*` |
| REQ-TX-007 | per-sequence Start/Stop, Stop all cancels sequences | `disarm_and_stop_all_cancel_*`, `capture::tests::stop_all_cancels_a_waiting_sequence` |
| REQ-TX-008/009 | no start while disarmed; disarm/dispose cancel | `a_disarmed_start_is_refused_*`, `capture::tests::disarmed_sequence_start_is_refused_*`, `disarm_cancels_a_looping_sequence_*`, `dispose_cancels_sequences_*` |
| REQ-TX-010 | state, step, counters, failure, bounded event list | `sequence_panel::tests::*` |

## Known limits and follow-ups

- Sequences are session state and are not persisted (project/layout files unchanged). Persistence is a follow-up.
- A Send step snapshots its frame at Start; DBC rows use the preview frame of that moment. Edits to rows or the sequence while running do not affect the running instance.
- Frames reach waiting sequences with the capture publish cadence (at most about 20 to 75 ms behind), so response timing has that granularity. Sequence time and frame timestamps share the capture worker clock (virtual synthetic domain).
- Wait-for supports frame and signal conditions only; count-in-window and time-after-start leaves are not offered.
- A full command queue turns a sequence Stop into the never-lost Stop all flag (fail-safe, stops everything).
- Sequence job rows do not appear in the Send panel active-job list (they are scheduler one-shots owned by the runner); their frames show in Trace as Tx and in the TX event log without a row name.
- WaitFor latency: frames are handed to sequences when the worker delivers a batch, which is scheduled `PUBLISH_DELAY` (20 ms) after the first new frame (and at most about 75 ms when idle publishing applies). A reply is therefore noticed up to roughly that much late, and a following Send is issued at that point. Timeouts and Wait steps are polled every 10 ms (`SEQUENCE_POLL`) independent of traffic.
- Frame WaitFor conditions default to direction Rx (the editor shows Rx), so a sequence's own looped-back Tx request cannot satisfy its wait; Tx can still be chosen explicitly. A condition built without a direction is treated as Rx.
