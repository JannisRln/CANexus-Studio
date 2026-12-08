# DEV-025: native Windows layout recovery acceptance

**Status (2026-12-08):** native Windows recovery scenarios passed on the verified PR merge ref; PR #278 integrated into main. All seven post-merge CI jobs passed on the exact squash merge commit (verified 2026-12-08). DEV-025 remains In Progress.

## Traceability

| Requirement | Test evidence requested | Status |
|---|---|---|
| REQ-UX-004 / REQ-UX-013 (proposed) | Invalid JSON, unsupported future version and unknown panel ID fall back to default Trace/Inspector with a visible startup error; original bytes remain unchanged on load/restore. Explicit save repairs the docked workspace, followed by a fresh native process and successful Restore. | Passed on PR #278 merge ref; post-merge CI passed |
| REQ-UX-005 (proposed) | Failed restore while virtual capture is active leaves capture running and accepted event count progressing. | Passed on PR #278 merge ref; post-merge CI passed |

This supplements PR #116's deterministic Rust recovery regression and PR #46's X11 recovery evidence, rather than replacing them. Each case starts with a separate temporary LOCALAPPDATA and never loads actual user layouts. UIA queries are bound to the launched process and its main HWND. The test only uses virtual capture.

## Recorded acceptance evidence (2026-12-08)

- PR [#278](https://github.com/JannisRln/CANexus-Studio/pull/278), head `9a1d6bab37dc21435c06c73abdfbeb3a442588a5`, tested merge ref `e5c7c5480f52fb4c1ee9ad564805848495ee7483` on base `b1c8b716e18205178ad112a784efe36d5a18818b`.
- [Native Windows recovery run 48025223300](https://github.com/JannisRln/CANexus-Studio/actions/runs/48025223300), [job 147336058669](https://github.com/JannisRln/CANexus-Studio/actions/runs/48025223300/job/147336058669): locked release build and native UIA test succeeded. Job logs explicitly report PASS for malformed, future_version and unavailable_panel (fallback, non-destructive failure, continued capture, explicit repair, restart).
- [Workspace CI 48025223277](https://github.com/JannisRln/CANexus-Studio/actions/runs/48025223277): Windows/Linux formatting, Clippy, build, tests and project-state validation succeeded. [Native desktop CI 48025223293](https://github.com/JannisRln/CANexus-Studio/actions/runs/48025223293): Windows and Linux jobs succeeded.
- Squash merge `8b6844100d1204cd16fbe67788c9423f928b888d`. Exact-merge [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48026866232), [native desktop CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48026866270) and [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48026866548) all completed successfully on the exact squash merge commit: four workspace jobs, two native desktop jobs and one Windows layout recovery job (7/7). Verified 2026-12-08.
- This is automated hosted Windows evidence, not a local test or manual accessibility/monitor/DPI acceptance. No requirement lifecycle status is promoted. The wider DEV-025 scope remains open.

## Reproduction

Run in an interactive Windows desktop session with the locked release executable:

```powershell
powershell -NoProfile -File examples/craft-desktop/packaging/test_windows_layout_recovery.ps1 path/to/canexus-studio.exe
```

The dedicated `Windows layout recovery` Actions workflow builds the locked native Windows release with the existing static CRT settings and runs the script. It also permits manual dispatch. This separate workflow avoids changing the existing desktop packaging workflow while parallel desktop PRs touch that file. It can later be folded into the shared native workflow after integration. The test is not a clean-VM installation test, a real Narrator test, a monitor/DPI recovery test or a reference performance measurement. Unknown panel IDs are currently rejected with fallback, not represented by individual recoverable plugin placeholders (DEV-026). No product requirement or DEV-025 status is promoted by this patch alone.
