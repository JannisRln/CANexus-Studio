# Trace Jump to Live increment

Scope: partial DEV-025 single-window parity / DEV-008 navigation; no task closure.

Baseline: main `d48d23d87f27f0ec0d60fc97f6b495005d20f1f6`. Workspace and desktop runs 47299076426 and 47299076593 completed successfully on that baseline only. Open PRs #99, #103, #105–#110 did not modify the desktop source at inspection.

| Requirement | Implementation | Evidence / status |
|---|---|---|
| REQ-TRACE-054 (Proposed), ADR-009 live navigation | Each Trace panel exposes Jump to Live. Switches that panel to ascending chronological sequence and requests a one-shot scroll to the latest matching row. Retains filters and Fixed-mode settings. Resumes the current shared frozen display without restarting capture. | Two Rust state/integration tests and native X11/Windows keyboard assertions passed at exact head `00cfa0a`. Partial only. |
| REQ-TRACE-018, REQ-ARCH-028 | Other Trace panel's mode, sort, filter and selection are not changed. The existing display freeze is shared. | State test and X11 simultaneous-view navigation assertion passed in exact-head CI. Partial. |
| REQ-UX-007 | Standard focusable egui button with distinct comparison accessibility name. | Windows keyboard/UIA and X11 AT-SPI preference workflows passed at exact head. |

The operation is view-only. A retained filter may exclude the latest captured frame; Jump to Live follows the latest matching frame, not an unfiltered stream. The button restores chronological ascending sort on the selected panel; its Fixed settings are preserved. The current global freeze resumes both views, which is an existing architectural limitation. No changes to Core, capture lifecycle, shared backlog or CI configuration.

Initial exact-head CI (47302765475) failed Rustfmt on the new capture assertion; both project-state jobs passed. The reported formatting correction is committed. Desktop run 47302765375 was cancelled by subsequent pushes. Exact-head `00cfa0a` passed [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306152395) and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306152759) on Windows and Linux after the #114 fixture reconciliation. Windows logged “Jump to Live resumed the view without stopping capture.” Merged as `9562e83` with the same tested tree; exact-main [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306855881) passed and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306855932) pending at this checkpoint.

Remaining gates: full native scroll and focus acceptance on Windows/X11/Wayland beyond the automated fixtures, manual scroll/search/sort auto-follow pause, unseen count, independent display pause, native floating lifecycle (DEV-022), full screen-reader/scale acceptance, large bounded asynchronous queries and performance profile (DEV-008/009), and full DEV-024/025 cutover. No local Rust compiler, rustfmt or subagent available in this session. Do not mark requirements Verified or tasks Done before exact-head and main evidence.
