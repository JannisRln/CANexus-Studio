# Trace Jump to Live increment

Scope: partial DEV-025 single-window parity / DEV-008 navigation; no task closure.

Baseline: main `d48d23d87f27f0ec0d60fc97f6b495005d20f1f6`. Workspace and desktop runs 47299076426 and 47299076593 completed successfully on that baseline only. Open PRs #99, #103, #105–#110 did not modify the desktop source at inspection.

| Requirement | Implementation | Evidence / status |
|---|---|---|
| REQ-TRACE-054 (Proposed), ADR-009 live navigation | Each Trace panel exposes Jump to Live. Switches that panel to ascending chronological sequence and requests a one-shot scroll to the latest matching row. Retains filters and Fixed-mode settings. Resumes the current shared frozen display without restarting capture. | Two Rust state/integration tests and native X11/Windows keyboard assertions passed at exact head `00cfa0a`. Partial only. |
| REQ-TRACE-018, REQ-ARCH-028 | Other Trace panel's mode, sort, filter and selection are not changed. The existing display freeze is shared. | State test and X11 simultaneous-view navigation assertion passed in exact-head CI. Partial. |
| REQ-UX-007 | Standard focusable egui button with distinct comparison accessibility name. | Windows keyboard/UIA and X11 AT-SPI preference workflows passed at exact head. |

The operation is view-only. A retained filter may exclude the latest captured frame; Jump to Live follows the latest matching frame, not an unfiltered stream. The button restores chronological ascending sort on the selected panel; its Fixed settings are preserved. The current global freeze resumes both views, which is an existing architectural limitation. No changes to Core, capture lifecycle, shared backlog or CI configuration.

Initial exact-head CI (47302765475) failed Rustfmt on the new capture assertion; both project-state jobs passed. The reported formatting correction is committed. Desktop run 47302765375 was cancelled by subsequent pushes. Exact-head `00cfa0a` passed [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306152395) and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306152759) on Windows and Linux after the #114 fixture reconciliation. Windows logged “Jump to Live resumed the view without stopping capture.” Merged as `9562e83` with the same tested tree; exact-main [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306855881) and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306855932) passed.

Remaining gates: full native scroll and focus acceptance on Windows/X11/Wayland beyond the automated fixtures, manual scroll/search/sort auto-follow pause, unseen count, independent display pause, native floating lifecycle (DEV-022), full screen-reader/scale acceptance, large bounded asynchronous queries and performance profile (DEV-008/009), and full DEV-024/025 cutover. No local Rust compiler, rustfmt or subagent available in this session. Do not mark requirements Verified or tasks Done before exact-head and main evidence.

## Per-view freeze and native acceptance (DEV-008 open items)

Freeze is now per Trace view (REQ-TRACE-023/054, REQ-TRACE-018): the desktop keeps one frozen snapshot slot per view. The toolbar "Freeze view" / "Resume view" button keeps its accessible name and freezes the primary view; the Comparison header adds "Freeze comparison view" / "Resume comparison view". Freezing never stops capture, recording or the other view; Jump to Live resumes only its own view (the earlier shared-freeze limitation above no longer applies); a new session clears both. Unseen counts remain per view. Pure unit tests: `freeze_is_independent_per_view_and_never_touches_capture`, the updated Jump to Live tests.

Test-only knob: `CANEXUS_TEST_RETENTION_BATCHES=N` caps Trace retention to N ingest batches (never raises it; zero or invalid values are ignored). It is not product UI and exists to make eviction deterministic (`apply_retention_test_cap`, unit tested).

New native phases (not run in the authoring environment; they run only in CI, so they are unverified until a run confirms them):

| Step | Proves |
|---|---|
| X11 `--trace-live`, phase trace-live | Per-view freeze: primary frozen shows an unseen count while the comparison does not; both frozen and capture keeps accepting; resuming one leaves the other frozen. Scroll-away on the Comparison pauses only its Follow, accepted grows, its unseen count appears, the primary keeps following. "Comparison Jump to Live" resumes Follow, clears the count and returns to live rows. |
| X11 trace-live, keyboard part | Tab to the Sequence header, Space sorts descending, pauses that view only and shows an unseen count; keyboard Jump to Live restores ascending sort, Follow and clears the count. |
| X11 `--trace-live`, phase trace-loss (retention cap 4 batches) | The status line shows a non-zero "Trace evicted" counter and the frozen view's unseen label ends with "some evicted". Queue loss ("N lost") cannot be forced deterministically and stays covered by trace_unseen unit tests. |
| Windows UIA `-KeyboardOnly` additions | A frozen view shows "N new since pause" while accepted events keep growing; Space on the Sequence header sorts descending and back; Jump to Live clears the unseen label. Existing steps still cover Tab to headers, Shift+F10 filter editor, Space row selection and Inspector. |
| Existing X11 trace-preferences step | Updated: Comparison Jump to Live no longer resumes a frozen primary view; the script resumes it explicitly. |

Open: Windows native scroll-away (needs wheel injection), Wayland, screen-reader review. No requirement status is changed.
