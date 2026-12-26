# DEV-025 — Page tab transfers

Status: implementation increment; acceptance pending. Related owner UX proposal: [#339](https://github.com/JannisRln/CANexus-Studio/pull/339). This is DEV-025/022 scope, not DEV-030 (disk history).

| Requirement | Implementation | Evidence / status |
|---|---|---|
| REQ-UX-015, #339 §2 | Reorder Page tabs by dragging onto another Page tab, or by right-click Move page left/right. The existing Manage page menu remains the keyboard alternative. | Unit test: `page_tab_reorder_uses_stable_ids_and_preserves_selection`; pending execution. |
| REQ-UX-016, #339 §§5–6 | Optional Move widgets strip on projects with multiple Pages. Drag a Widget handle to a destination Page tab. Reuse the existing validated MoveWidget command and renderer capacity checks. Same-page, missing, stale and full targets do not generate moves. The destination Page is not automatically selected. | Unit tests: `widget_tab_move_preserves_identity_and_rejects_stale_or_invalid_drops`, `widget_transfer_respects_renderer_capacity`; pending execution. |
| REQ-UX-017, #339 §10 | No changes to acquisition, recording, protocol or project storage services. Existing capture-before-command and stable renderer slot lifecycle are reused. | Existing `project_trace_runtime_survives_page_switch_move_and_duplicate` regression; native live-capture acceptance remains pending. |
| REQ-UX-007, #339 §§11,13 | Keep Manage page and Manage widget keyboard alternatives; transfer strip is optional and scrollable. | Existing width smoke test extended to render the transfer strip; pending execution and native accessibility review. |

## Update 2026-12-26

The Move widgets strip and the Manage widget form were removed ([DEV-DEC-091](DECISIONS.md)). A widget is moved or copied with **Move to page…** in its More menu. Each page strip has one **Page actions** menu (⋯), which replaces Manage page; the same entries are in the context menu of a page tab. The rows above and the checklist below describe the first version.

## Boundaries

No native detached Page windows, cross-OS-window drag/drop, direct Craft title-bar drag transfer, maximize/restore, mixed-DPI or monitor recovery changes are included. Page/Widget removal and explicit save/conflict behavior remain unchanged. No shared configuration schema changes. Trace toolbar work is separate (#337/#338). A transfer changes the draft model and uses the existing explicit project save path; it does not introduce automatic filesystem writes.

## Verification

The chat runtime cannot resolve github.com for a local checkout and has no Cargo on PATH. Rustfmt, Clippy, workspace build and tests have not run locally. Require exact-head Windows/Linux workspace and native desktop checks before integration. No requirement or task is promoted.

Native acceptance checklist: create two named pages, add a Trace, set a filter and Freeze, open Move widgets, drag its handle onto the other Page tab, and select the target Page. Verify only one instance, same view state, and unchanged measurement session. Reorder tabs in both directions. Drop on the same Page and outside all targets (no change). Repeat with keyboard through Manage page/Manage widget, and at narrow/wide sizes. Save explicitly, reopen, and check independent page files and their order. Capture screenshots on both platforms.
