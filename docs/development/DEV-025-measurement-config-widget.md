# DEV-025/029 — Measurement Configuration widget

Owner clarification 2026-12-09; [ADR-013](../requirements/28-adr-013-project-pages-widgets.md), REQ-UX-015/016/017, REQ-PROJ-011, REQ-MEAS-010/019.

> Layout and hardware choice are superseded by [DEV-DEC-068](DECISIONS.md) (2026-12-22): one row per channel, also in Measurement setup → **Channels**.

## Scope

- Built-in `builtin.measurement_configuration`, configuration version 1, empty instance payload. Each widget has its own dock identity and can be added/moved/duplicated through the common workspace catalog.
- Render existing ProjectUi portable channel draft, validation, explicit save/discard and machine-local channel mapping controls; no new configuration owner or measurement session. Widget layout files contain placement only. The project-first shell retains navigation and directs users to the catalog; legacy demo fixtures retain their editor.
- Disable edits while capture, recording or offline replay is open, including a stopping capture. Preserve existing workspace/channel save and mapping restrictions.

## Evidence and remaining gates

- Regression tests cover distinct slots, stable keys, duplicate capacity, move/duplicate/close/restore and rejecting unsupported per-instance configuration. Two headless egui views render the same dirty draft with and without the measurement lock, asserting no implicit project writes or save worker.
- Existing ProjectUi tests cover draft validation and explicit saves. Native interaction for two visible instances, dirty-draft retention across move/close, live lockout, layout reopen and Windows/Linux acceptance remains required.
- Local checkout and Rust tooling unavailable; exact-head CI and native validation required before integration. No requirement or task status promoted.
- Coordinate shared main.rs/project_pages.rs/project_ui.rs changes with integration PR #344 and retest the combined code before merging.
