# DEV-025: native Windows layout recovery acceptance

**Status:** test implementation; native results must be recorded from the exact workflow head before claiming acceptance.

## Traceability

| Requirement | Test evidence requested | Status |
|---|---|---|
| REQ-UX-004 / REQ-UX-013 (proposed) | Invalid JSON, unsupported future version and unknown panel ID fall back to default Trace/Inspector with a visible startup error; original bytes remain unchanged on load/restore. Explicit save repairs the docked workspace, followed by a fresh native process and successful Restore. | Pending native execution |
| REQ-UX-005 (proposed) | Failed restore while virtual capture is active leaves capture running and accepted event count progressing. | Pending native execution |

This supplements PR #116's deterministic Rust recovery regression and PR #46's X11 recovery evidence, rather than replacing them. Each case starts with a separate temporary LOCALAPPDATA and never loads actual user layouts. UIA queries are bound to the launched process and its main HWND. The test only uses virtual capture.

## Reproduction

Run in an interactive Windows desktop session with the locked release executable:

```powershell
powershell -NoProfile -File examples/craft-desktop/packaging/test_windows_layout_recovery.ps1 path/to/canexus-studio.exe
```

The dedicated `Windows layout recovery` Actions workflow builds the locked native Windows release with the existing static CRT settings and runs the script. It also permits manual dispatch. This separate workflow avoids changing the existing desktop packaging workflow while parallel desktop PRs touch that file. It can later be folded into the shared native workflow after integration. The test is not a clean-VM installation test, a real Narrator test, a monitor/DPI recovery test or a reference performance measurement. Unknown panel IDs are currently rejected with fallback, not represented by individual recoverable plugin placeholders (DEV-026). No product requirement or DEV-025 status is promoted by this patch alone.
