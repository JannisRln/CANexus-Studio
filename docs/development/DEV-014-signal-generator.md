# DEV-014: bounded CAN signal generation

Status: In Progress, virtual desktop qualification pending. Owner requested TX signal generation on 2026-12-08; post-v1 scope (DEV-DEC-005) is unchanged. No requirement status promotion.

## Design

- Core and existing desktop Send panel, no new dependencies, no second timer/scheduler or plugin API changes. The caller resolves the channel, CAN ID and DBC revision before compilation; runtime admission must still be bound to the current capture session.
- Compile up to 4096 slots and 64 waveform columns into one cycle of validated CAN/CAN FD frames. Physical input values and requested bytes can be previewed without a scheduler. The DBC encoder handles signedness, byte order, quantization and multiplexors; unspecified bits remain zero. Enforce inclusive declared ranges except [0|0] (treated as unspecified). Reject any invalid sample before start. No counter/checksum synthesis.
- Waveform phase is an integer slot advance; constant, step, inclusive-endpoint ramp, sine, triangle, square and sampled patterns share a caller-supplied uniform interval and cycle length. Waveform parameters are in the DBC unit. Sine uses ordinary floating-point math (not bit-identical across every platform); encoded samples near quantization boundaries require tolerance-aware tests. A finite run repeats whole cycles; continuous runs repeat until stopped.
- The scheduler admits the pattern as a cyclic job and owns its immutable encoded frames. No waveform evaluation, DBC encoding or per-sample allocation on scheduler poll. The scheduler's existing catch-up policy skips old slots; phase follows the scheduled slot rather than the number of frames actually sent. Shared request/confirm/fail, pending limits, cancellation, dispose and dispatch authorization apply. Existing deterministic (due time, job ID) ordering arbitrates simultaneous jobs; no exclusive frame ownership yet. A job ID and active is_generator query identify generator jobs; existing events refer to job IDs. This is not dedicated Trace/recording provenance.
- Preview is not hardware I/O and does not arm TX. The physical authorization path remains the existing scheduler contract; the desktop worker explicitly refuses generator commands for physical targets. A host must revalidate dispatch and reconcile withdrawn adapter requests. No real-time guarantee or automatic start.
- Limits and waveform semantics are implementation choices pending owner review. Desktop integration is in the existing Send panel: select a DBC-bound row, configure each active invertible signal, compile one preview off the UI thread, inspect slot values/bytes, then start explicitly via the standard row command. The DBC revision must still be loaded, enabled and channel-scoped. The editor uses a single-flight preview worker and discards stale results; edits are not persisted. Waveform edits are session-local. Physical generation and live XCP parameter writes remain outside this increment.

## Using the generator

1. Add a DBC message to the Send list. In **Signal generator**, select its row and set the sample interval, samples per cycle, initial delay and cycles. Zero cycles repeats until stopped.
2. Select waveforms and build the preview. Choose a signal, then click or drag across the chart or edit the slot number to inspect the requested physical values, offset and encoded payload. Preview never transmits.
3. Start a Virtual CAN measurement, enable the row and start explicitly. Compare the Send log request ID, generator job ID and zero-based absolute slot with confirmations or failures. Slot numbers include skipped slots across cycles.
4. Pause removes the deadline and withdraws pending requests. Issued slots remain consumed. Resume checks the original job and endpoint, then shifts the timeline by the pause duration. Edits take effect on the next start. Stop or measurement shutdown ends the run.

One job owns a Send row, including while paused. Different rows may target the same CAN ID. The shared scheduler issues each due frame separately, earliest deadline first and then lowest job ID. It never merges payloads. Use separate identifiers when a receiver needs a single writer.

## Traceability

| Requirement | Evidence added in transmit/generator.rs | Status |
| --- | --- | --- |
| REQ-GEN-001 | CompiledGenerator and explicit start_generator API | Partial; Send-panel editor added, native acceptance pending |
| REQ-GEN-002 | waveform, phase and invalid input tests | See verification below |
| REQ-GEN-003 | known signed/scaled frame bytes; FD multiplex selector and conflict regression | Partial; CI/native acceptance pending |
| REQ-GEN-004 | scheduler admission, physical refusal, repeat, withdrawal and skipped-slot tests | Partial; standard desktop row lifecycle added, native acceptance pending |
| REQ-GEN-005 | pure preview and virtual scheduler fixture | Partial; desktop engine and capture-worker virtual fixtures added, CI/native acceptance pending |
| REQ-GEN-006 | existing request/job IDs and missed-slot reporting | Partial; active generator status and counters added, dedicated Trace/recording provenance absent |
| REQ-GEN-007 | transmit_scheduler.rs mixed same-ID ordering test | Shared scheduling, no exclusive ID lock |
| REQ-GEN-008/009 | WaveformCycle, OutputTarget and mock parameter dispatch in generator/output.rs | Session disconnect and replacement tested without ECU I/O |
| REQ-TX-001/005/006/007/008/009/010 | reuse shared scheduler and codec; no requirement status change | Partial increment |

## Verification

See the branch evidence in STATUS.md. Native Windows/Linux qualification, persistent Trace and recording provenance, and hardware acceptance remain open.
