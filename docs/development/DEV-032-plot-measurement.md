# DEV-032 — retained signal measurement

Status: implementation increment; not full DEV-032 acceptance. Branch `feat/DEV-032-plot-measurement`; based on main `73533d2`. Ownership is limited to the plot and decoded signal store; no changes to open hardware, recorder, ELF explorer or CANopen branches. BACKLOG and STATUS remain In Progress on main.

## Semantics

- Measure visible range initializes two explicit time cursors; both are editable, and panning/zooming does not move them. Clear measurement or Reset view removes them.
- Statistics use each observed signal/bus independently, with an inclusive, order-independent interval on the existing source timeline. No interpolation, rendering neighbours or downsampled points enter the calculation. Mean is arithmetic and sample-weighted, and value difference is the last chronological valid sample minus the first; time delta is B minus A.
- Invalid/nonfinite samples are excluded and counted. No valid samples produces no result. Arithmetic overflow in the endpoint difference is explicit. Series identity and unit are shown. A range outside retained sample extent and decoder loss counters are reported; results are not a claim of continuous or complete history.
- Measurement copies at most one ring of numeric values per series under the existing lock; the Core reduction runs after releasing the lock. The disabled measurement path does not copy additional samples. Native performance at the reference load is unverified.
- A decoded dataset generation changes on reset (including replay seek). Old measurement cursors cannot carry into a different dataset. The existing time-domain rejection behavior is preserved.

## Traceability

| Requirement | Implementation | Evidence | Status |
| --- | --- | --- | --- |
| REQ-PLOT-001 | Explicit time cursor controls and time/value difference | Plot unit tests and pending native validation | Partial |
| REQ-PLOT-004 | Same plot for existing live/replay feed | Existing shared path; new end-to-end fixture not yet run | Partial |
| REQ-PLOT-005 | Retained finite samples and existing Core statistics | `measurement_uses_inclusive_original_range_and_excludes_invalid_samples` | Tests added; execution pending |
| REQ-PLOT-007/008 (Proposed) | Explicit quality and arithmetic semantics, bounded original sample selection | Range test; performance not qualified | Partial |
| REQ-TIME-001 | No new clock correlation; dataset generation invalidation | `new_dataset_invalidates_measurement_and_hover_cursor` | Partial |

## Verification and remaining work

Local checkout, Rustfmt, Clippy, build and test execution are unavailable in this chat. The exact PR-head workspace and native desktop workflows are required before merge. Do not mark requirements Verified or DEV-032 Done from these changes alone.

Remaining: exact raw-frame identity and voluntary linked Trace/Plot/Inspector navigation, byte/decoded-signal differences in Inspector, persisted compatible plot bindings/preferences and restart/missing-resource tests, full recording-to-offline workflow with known fixtures and physical adapters on Windows/Linux, reference-load qualification and outstanding DEV-010/011/031 prerequisites. No cross-clock correlation is claimed.
