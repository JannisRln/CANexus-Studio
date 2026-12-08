# DEV-014: bounded CAN signal generation

Status: implementation branch, not accepted or integrated. Owner requested TX signal generation on 2026-12-08; post-v1 scope (DEV-DEC-005) is unchanged. No requirement status promotion.

## Design

- Core and existing desktop Send panel, no new dependencies, no second timer/scheduler or plugin API changes. The caller resolves the channel, CAN ID and DBC revision before compilation; runtime admission must still be bound to the current capture session.
- Compile up to 4096 slots and 64 waveform columns into one cycle of validated CAN/CAN FD frames. Physical input values and requested bytes can be previewed without a scheduler. The DBC encoder handles signedness, byte order, quantization and multiplexors; unspecified bits remain zero. Enforce inclusive declared ranges except [0|0] (treated as unspecified). Reject any invalid sample before start. No counter/checksum synthesis.
- Waveform phase is an integer slot advance; constant, step, inclusive-endpoint ramp, sine, triangle, square and sampled patterns share a caller-supplied uniform interval and cycle length. Waveform parameters are in the DBC unit. Sine uses ordinary floating-point math (not bit-identical across every platform); encoded samples near quantization boundaries require tolerance-aware tests. A finite run repeats whole cycles; continuous runs repeat until stopped.
- The scheduler admits the pattern as a cyclic job and owns its immutable encoded frames. No waveform evaluation, DBC encoding or per-sample allocation on scheduler poll. The scheduler's existing catch-up policy skips old slots; phase follows the scheduled slot rather than the number of frames actually sent. Shared request/confirm/fail, pending limits, cancellation, dispose and dispatch authorization apply. Existing deterministic (due time, job ID) ordering arbitrates simultaneous jobs; no exclusive frame ownership yet. A job ID and active is_generator query identify generator jobs; existing events refer to job IDs. This is not dedicated Trace/recording provenance.
- Preview is not hardware I/O and does not arm TX. The physical authorization path remains the existing scheduler contract; the desktop worker explicitly refuses generator commands for physical targets. A host must revalidate dispatch and reconcile withdrawn adapter requests. No real-time guarantee or automatic start.
- Limits and waveform semantics are implementation choices pending owner review. Desktop integration is in the existing Send panel: select a DBC-bound row, configure each active invertible signal, compile one preview off the UI thread, inspect slot values/bytes, then start explicitly via the standard row command. The DBC revision must still be loaded, enabled and channel-scoped. The editor uses a single-flight preview worker and discards stale results; edits are not persisted. No project schema, XCP target, persistence, pause/resume, dedicated generator plot, or platform hardware acceptance in this increment.

## Traceability

| Requirement | Evidence added in transmit/generator.rs | Status |
| --- | --- | --- |
| REQ-GEN-001 | CompiledGenerator and explicit start_generator API | Partial; Send-panel editor added, native acceptance pending |
| REQ-GEN-002 | waveform, phase and invalid input tests | Partial; test execution pending |
| REQ-GEN-003 | known signed/scaled frame bytes; FD multiplex selector and conflict regression | Partial; CI/native acceptance pending |
| REQ-GEN-004 | scheduler admission, physical refusal, repeat, withdrawal and skipped-slot tests | Partial; standard desktop row lifecycle added, native acceptance pending |
| REQ-GEN-005 | pure preview and virtual scheduler fixture | Partial; desktop engine and capture-worker virtual fixtures added, CI/native acceptance pending |
| REQ-GEN-006 | existing request/job IDs and missed-slot reporting | Partial; active generator status and counters added, dedicated Trace/recording provenance absent |
| REQ-GEN-007 | existing deterministic scheduler ordering | Partial; exclusive target policy open |
| REQ-GEN-008/009 | waveform independent of CAN encoding; no public SDK change | Partial; mock/XCP target contract not delivered |
| REQ-TX-001/005/006/007/008/009/010 | reuse shared scheduler and codec; no requirement status change | Partial increment |

## Verification

Local clone, Rust toolchain, formatting, Clippy, build and test execution are unavailable in the connector-only environment. PR CI on Windows/Linux must verify the exact head. No merge or Done status before acceptance. Reconcile BACKLOG/STATUS and architecture coverage upon integration, as required by the development workflow.
