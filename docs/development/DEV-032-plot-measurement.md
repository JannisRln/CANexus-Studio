# DEV-032 — retained signal measurement

Status: implementation increment; not full DEV-032 acceptance. Branch `feat/DEV-032-plot-measurement`; based on main `73533d2`. Ownership is limited to analysis views, decoded signal store and machine-local layout preferences; no changes to open hardware, recorder, ELF explorer or CANopen branches. BACKLOG and STATUS remain In Progress on main.

## Semantics

- Measure visible range initializes two explicit time cursors; both are editable, and panning/zooming does not move them. Clear measurement or Reset view removes them.
- Statistics use each observed signal/bus independently, with an inclusive, order-independent interval on the existing source timeline. No interpolation, rendering neighbours or downsampled points enter the calculation. Mean is arithmetic and sample-weighted, and value difference is the last chronological valid sample minus the first; time delta is B minus A.
- Invalid/nonfinite samples are excluded and counted. No valid samples produces no result. Arithmetic overflow in the endpoint difference is explicit. Series identity and unit are shown. A range outside retained sample extent and decoder loss counters are reported; results are not a claim of continuous or complete history.
- Measurement copies at most one ring of numeric values per series under the existing lock; the Core reduction runs after releasing the lock. The disabled measurement path does not copy additional samples. Native performance at the reference load is unverified.
- A decoded dataset generation changes on reset (including replay seek). Old measurement cursors cannot carry into a different dataset. The existing time-domain rejection behavior is preserved.

## Linked inspection and differences

- Plot samples retain the exact raw event identity. Explicit Plot-to-Inspector navigation pages an available, unfiltered chronological Trace to the exact source/sequence in retained RAM, spill or replay-window history. The pending request is cancelled on dataset or view changes and never selects a different source with the same sequence. Already loaded exact frames can also be inspected without changing a frozen or filtered view. Inspector-to-Plot navigation pins the exact retained sample identity as well as its timestamp, including coincident timestamps. No nearest-time guess or Fixed aggregate substitution is allowed.
- Each Trace view has its own optional immutable comparison reference, cleared on session change or replay seek. Byte comparisons distinguish replacement, addition and removal. Decoded differences use the same current DBC interpretation of both compatible frames; unavailable or inactive signals are reported explicitly.
- Plot lane mode, follow mode and follow window are saved in the existing machine-local workspace JSON, with backwards-compatible defaults and range validation. Cursor, measurement, event identity and comparison reference are session-specific and are not serialized. Signal bindings use absolute machine-local DBC resource paths (or bundled demo), channel scope, typed CAN identifier and signal name rather than ephemeral import IDs. Missing/ambiguous bindings remain pending, are visible and survive saving; they resolve when the matching DBC is imported or the project is opened. No files are automatically opened from the layout. Relocated resources require explicit re-selection.

## Traceability

| Requirement | Implementation | Evidence | Status |
| --- | --- | --- | --- |
| REQ-PLOT-001 | Explicit time cursor controls and time/value difference | Plot unit tests and pending native validation | Partial |
| REQ-PLOT-004 | Same plot for existing live/replay feed | `live_and_recorded_replay_have_identical_measurements_and_raw_identity` uses the real PCAPNG writer/reader and shared decoder; execution pending | Partial |
| REQ-PLOT-005 | Retained finite samples and existing Core statistics | `measurement_uses_inclusive_original_range_and_excludes_invalid_samples` | Tests added; execution pending |
| REQ-PLOT-007/008 (Proposed) | Explicit quality and arithmetic semantics, bounded original sample selection | Range test; performance not qualified | Partial |
| REQ-TIME-001 | No new clock correlation; dataset generation invalidation | `new_dataset_invalidates_measurement_and_hover_cursor` | Partial |
| `REQ-TRACE-020` / `REQ-CAN-012` | Exact source/sequence identity and explicit navigation | `plot_link_selects_exact_raw_id_and_never_a_fixed_aggregate`, `plot_jump_waits_for_exact_page_and_preserves_other_view`, `plot_jump_rejects_foreign_source_and_cancels_on_generation_change`; execution pending | Partial (retained history only) |
| Byte and decoded-signal differences | Per-view reference with compatible frame check | `compares_changed_added_removed_and_equal_payload_bytes`, `physical_difference_preserves_sign_and_rejects_nonfinite_results`; execution pending | Partial |
| Analysis configuration persistence | Validated optional plot preferences in existing workspace layout | `plot_preferences_round_trip_and_reject_invalid_windows`, `plot_session_reset_preserves_preferences_but_not_cursors`, `saved_binding_restores_after_import_id_changes_and_missing_resources`, `binding_never_guesses_between_duplicate_dbc_resources_or_channel_scopes`; execution pending | Partial |

## Verification and remaining work

Local checkout, Rustfmt, Clippy, build and test execution are unavailable in this chat. The exact PR-head workspace and native desktop workflows are required before merge. Do not mark requirements Verified or DEV-032 Done from these changes alone.

The intermediate workspace run [47993844722](https://github.com/JannisRln/CANexus-Studio/actions/runs/47993844722) passed both project-state jobs but failed Rustfmt on Linux and Windows before Clippy/build/tests. The reported formatting differences have been applied; the final head must pass fresh CI.

Remaining: verify native GUI interaction and restart on Windows/Linux, full live-to-offline workflow with physical adapters and independent reference recordings, reference-load qualification, and DEV-010/011/031 prerequisite gates. Navigation outside retained replay-window history requires seek and replay; no arbitrary full-file sample index or cross-clock correlation is claimed. No task is marked Done.
