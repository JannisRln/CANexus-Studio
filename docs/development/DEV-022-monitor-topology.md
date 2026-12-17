# DEV-022 native monitor topology increment

Scope: partial proposed REQ-UX-004/009/013, REQ-UX-005, WORK-002, ADR-012. DEV-022/024/025 are not complete.

- The eframe 0.37 window exposes winit monitor enumeration. A single bounded asynchronous query is active at a time; docked-only layouts do not start probes. A saved floating layout waits at most 500 ms for the first sample, without blocking the GUI thread.
- Uniform effective scale (native DPI multiplied by egui zoom) gives a common desktop logical coordinate system. Negative origins are retained. The stable sorted monitor list is passed to the existing Craft DockArea and persisted through its SetMonitor action. A topology change with unchanged common scale moves only unreachable native windows onto the root monitor, preserving IDs, trees, minimized state, capture and recording ownership.
- Heterogeneous DPI, empty or invalid monitor data use the previous Craft fallback; this avoids conflating per-window logical desktop coordinates. Work areas are not provided by portable winit. Wayland keeps Craft's embedded floating panels; actual cross-window drag, live physical hotplug and mixed-DPI acceptance are open.
- Deterministic tests cover geometry conversion, negative origins, zoom, invalid/heterogeneous snapshots and simulated removal preserving independent floating trees. The native X11 fixture seeds a v2 layout from a missing display, checks actual client geometry, persists connected-monitor metadata and verifies virtual capture continuity across redock. This is a simulated missing saved display, not a physical hotplug test.

Validation: PR #290 exact head `572b80ea31dcb07c7a6e319bca022da4aa71cb5f` passed all six jobs ([workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48039923114), [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48039923120)). Linux missing-display recovery passed after correcting the native Inspector lookup and selecting a stable row after proving capture continuity; Windows native float/redock passed. The independent replay test now pauses before seeking, avoiding a queued-command race. Merged as `90f202bda1d0b37d79f8404f2137c9e6b22b528d`; exact-main checks were initiated when recorded. Reproduce the isolated X11 case with `/usr/bin/python3 crates/canexus-studio/packaging/test_x11_workflow.py /path/to/canexus-studio --monitor-recovery`. No dependency or persistence-schema change.

## Windows missing-display acceptance increment

The existing Windows layout recovery script now also seeds a valid v2 layout with a native Inspector on a simulated absent display. It checks the process-owned HWND and reachable title area in physical desktop coordinates, explicit persistence of the window ID and panel ownership, capture progress across redock, and a fresh process reopening the saved native window. It does not alter project-owned workspace state or the layout format. The existing malformed/future-version/unavailable-panel tests remain in the same workflow.

Status: implementation of the acceptance fixture only; native Windows execution and CI results must be verified before claiming acceptance. This does not establish mixed-DPI recovery, physical hotplug, Wayland native floating, cross-window drag, or manual accessibility. DEV-022/024/025 remain In Progress. Reproduce in a Windows desktop session with the release executable using `powershell -NoProfile -File crates/canexus-studio/packaging/test_windows_layout_recovery.ps1 path/to/canexus-studio.exe`.

The monitor tracker also retires a pending enumeration when the last native window is docked (or viewports are embedded). Its eventual response is discarded before scheduling the next query, preserving the one-worker bound. An empty sample retains the last comparable topology only for later change detection, never for rendering; mixed-scale or invalid snapshots invalidate it. Deterministic channel-based regression tests cover late responses and disconnected retired probes. Rustfmt, Clippy, build and test execution are pending GitHub Actions; no local Rust toolchain is available in this environment.

## Remaining native coordinate gates (source inspection)

At the pinned egui revision, `egui-winit/src/lib.rs` computes `inner_rect_in_points` and `outer_rect_in_points` by dividing physical global positions by each reporting window's effective DPI. The `OuterPosition` command multiplies its destination by the receiving window's effective DPI. Craft's pinned `docking/desktop.rs`, `placement.rs` and `render/native.rs` assume a single desktop logical coordinate system for hit testing, reachability and placement. Therefore a heterogeneous monitor list expressed in root points cannot safely be passed to that interface. A generic solution must normalize pointer/window/monitor positions into a common physical desktop coordinate space and convert back at the viewport command boundary using the receiving window's scale; content sizes and persisted monitor-relative placement need independent conversion. This requires a reviewed upstream/adapter change, not a new project-owned widget identity or layout schema. The conservative fallback is retained in this increment.

| Backend | Evidence gate still required |
|---|---|
| Windows | Two actual displays at unequal scale, both movement directions, negative origin, resize, keyboard focus, physical unplug/replug, float/redock/restart with capture running; native cross-window tab/split drop. |
| Linux X11 | Equivalent multi-display and DPI exercises on a suitable display server; native cross-window drag and focus. |
| Linux Wayland | Validate embedded fallback on a real compositor, including keyboard, layout reload and capture continuity; report compositor limitations on global positions and cross-window drop explicitly. |

Record the exact build SHA, OS/backend, renderer, monitor rectangles and effective scales for every run. Do not equate simulated missing saved geometry with physical monitor hotplug or per-monitor DPI qualification. The new Windows fixture measures the Craft client title strip (18 logical points, scaled with actual HWND DPI) against the OS monitor work area; it does not certify mixed-scale movement.

The Windows layout recovery workflow now also triggers for native monitor tracking, production shell, workspace/project-page layout and dependency changes, for both pull requests and pushes to main. This ensures subsequent layout integration is subject to the same regression fixture rather than testing only edits to the fixture itself.

## Hosted Windows acceptance — 2026-12-08

Exact PR head `d381fdceacee1c864be3cde9273190171b20148c` passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48132828834), [desktop CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48132829160), and [Windows layout recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48132828800/job/147713306203). The native job explicitly reported PASS for all four cases (malformed, future_version, unavailable_panel, missing_monitor), including the reachable HWND, saved identity, capture continuity, redock and restart. Earlier script parser failures were corrected; the workflow now parses the fixture before compiling. No local execution is claimed. DEV-029/025 PR #295 subsequently merged at `2abaaedf0b43df769b1adc6f96926356b1a1dda0`; its main workflows passed separately. The combined tree requires fresh CI. The physical hotplug, mixed-DPI, Wayland and cross-window native interaction gates remain open.

## Native recovery continuation — 2026-12-12

Baseline main `377048b53c8f3af2c5ada03b568abe9877d12931`; #379 mandatory Craft-next host (`268b8015`) and #374 unified project save are integrated. The #379 exact-head [desktop run](https://github.com/JannisRln/CANexus-Studio/actions/runs/48969201610) and [Windows recovery run](https://github.com/JannisRln/CANexus-Studio/actions/runs/48969201629) passed. This is historical native evidence, not proof for the new head or physical mixed DPI. No second renderer, page schema, measurement ownership or shared persistence changes.

### Implementation and evidence

- `native_monitors.rs`: reject zero/nonfinite window geometry for title-bar reachability; choose a connected display that fits the saved window before considering a smaller display, otherwise maximize visible area while retaining the saved size. Oversized windows may still extend beyond a monitor; the title bar must remain reachable. Added deterministic regression for two comparable monitors including a negative origin, oversized and zero-sized windows. No heterogeneous-scale coordinate conversion is claimed.
- `packaging/test_x11_workflow.py`: save the recovered Inspector layout before redocking, copy that explicit snapshot into a separate state directory, and start a fresh process on the same uniform scale. Require the native client, connected monitor metadata, floating identity, unchanged tree and restored position/size (within two physical pixels), continued virtual capture and redocked Inspector selection in both launches. The original missing-display assertions remain.
- `packaging/screenshot_evidence.py` and its unit tests: capture the process-owned recovered X11 window; bind PNG dimensions/hash, actual X11 client rectangle, persisted monitor/geometry, fixture scale and exact executable commit. The requested scale is not a measured per-monitor DPI; the capture does not certify visual parity. CI collects 100% and 150% recovery/restart PNG/JSON pairs separately from preview screenshots.
- Local `python -m unittest -v test_screenshot_evidence`: **6 passed**. The two local source copies matched Git blob SHAs `9570570711f9d8d1f8f0a55059a6d8b8f156ec9c` and `eb3284f456fea9d27034672a1f8e73a332e1abd1`. A synthetic X11 window opened under Xvfb, but local ImageMagick has no X11 capture delegate; `xdotool`, product binary and Rust toolchain are absent and network checkout fails DNS. No local product screenshot, Rustfmt, Clippy, build, Rust tests or native product execution claimed. Exact-head workspace, desktop and applicable Windows recovery CI are required.

### Current native failure investigation

The two main desktop runs [49016247864](https://github.com/JannisRln/CANexus-Studio/actions/runs/49016247864/job/150766955175) (`9ba85e6e`) and [49022821197](https://github.com/JannisRln/CANexus-Studio/actions/runs/49022821197/job/150788247631) (`8e171bc9`) failed the Windows keyboard step; Linux passed in both. The logs show the frozen Trace still accepting virtual events and a bounded Tab traversal completing 52 transitions in 90 seconds without reaching the expected Sequence ascending header. Recent focus names indicate progress through the Trace filters. Current baseline already uses a 150-second traversal budget with the same 400-transition cap and exact focus assertions. This is an automation timing mitigation, not proof that the actual focus order or interaction latency is correct. Do not remove the Sequence sort, context-menu, filter or Inspector checks. Re-evaluate the exact revision's full Windows results; if failure persists, capture actual focus order and timing, inspect shared Trace/toolbar focus registration with DEV-025, and distinguish slow UIA round trips from application input-to-present latency. No additional Windows test relaxation in this increment.

### Traceability and capability boundaries

| Scope | Existing implementation / evidence | Remaining gate |
|---|---|---|
| REQ-UX-004/009/013 (Proposed), ADR-012 | Full native Craft-next split DockAreas, historical Windows/X11 float/redock/recovery; new comparable-monitor selection and X11 restart fixture | Exact-head CI, physical cross-area drag, mixed DPI and display hotplug |
| REQ-UX-005 (Proposed), ADR-013 | Independent capture and widget identity; virtual continuity assertions | Cross-page/window moves, hidden/visible instance lifetime, recording continuity in production projects |
| REQ-UX-007 (Proposed), REQ-UX-019/024/027 (Accepted) | Prior keyboard float/redock, AT-SPI and UIA tests; current screenshot evidence infrastructure | Complete keyboard navigation/focus restoration, toolbar and Inspector parity, screen-reader and DPI/theme/density manual gates |
| REQ-UX-015/016/017, REQ-PROJ-011, ADR-013/014 | Portable page/widget trees, local geometry and explicit project save from existing services | Verify independently discovered page files and IDs across native transfer, reload and second checkout; no implicit save or local geometry leakage |
| DEV-024 / DEV-025 / DEV-029 | #396 dependency guards, production component/selection work, #400 save regression scope checked for overlap | Preserve one host and existing services; coordinate remaining shared changes through separate PR ownership |

Windows and X11 native floating are supported for the tested comparable-coordinate fixtures. Mixed-scale enumeration deliberately returns no comparable monitor list; it is not mixed-DPI support. Wayland uses the same full DockArea embedded when the window host cannot report global positions (DEV-DEC-029); do not claim native positioned Wayland floats or cross-OS-window drag. Report compositor, capabilities and fallback separately. DEV-022 remains **In Progress**.

### Reproducible owner acceptance procedure (physical display gate)

Use a disposable Git checkout/project and only virtual CAN/CAN FD channels. No physical transmission, recording destination outside the fixture, ECU connection or script execution. Build the exact candidate revision with the pinned toolchain:

```sh
cargo build --locked --release -p canexus-studio --bin canexus-studio
git rev-parse HEAD
git status --porcelain
```

Record binary `--build-info`, OS/version, backend (Windows, X11 or Wayland), compositor/window manager, GPU/renderer, monitor rectangles in physical pixels, OS scale and egui zoom for each monitor, theme and density. Attach PNGs before/after each operation, relevant local layout snapshot, Git diff and observed results. Keep evidence outside the portable project. Use Windows Display Settings and `Get-CimInstance Win32_VideoController` for context (record actual monitor scale separately); on X11 record `xrandr --verbose` and `xrandr --listmonitors`, on Wayland use compositor output configuration and record whether positions are available.

1. Create two named pages through the real application. Add three Trace instances with different filters and sources, Graphics, Inspector and Measurement Configuration. Arrange nested horizontal and vertical splits and tabs. Explicitly save; snapshot the project and its clean Git state (commit the disposable fixture). Start a virtual measurement and recording, capture initial counters and instance configuration. No TX action.
2. On Windows and X11 with two physical displays, run at 100%/150%, then 100%/200% where supported. Place the second monitor left of the primary (negative origin), then right. Float a tab and a whole split group, drag across windows in both directions, reorder tabs, split at each edge, cancel a drag and redock. Move and duplicate across named pages. Require exactly-once widget placement, preserved IDs/state on moves, fresh IDs and independent filters on duplication; no silent drop or duplicate widget. Record unsupported drop target and diagnostic without mutating the source.
3. Move the detached split tree repeatedly across the DPI boundary and resize it on both displays; check title bar reachability, legible controls, correct hit testing and tab/split drop preview. While detached and capturing, physically disconnect the second display; verify the window becomes reachable on a remaining display, not lost or duplicated, and capture/recording counters advance. Reconnect and verify it does not jump to a stale monitor unexpectedly. Repeat with the primary display removed if safely supported. Record before/after actual pixel rectangles and scales. A simulated saved absent display is not this test.
4. Save/reopen the project and restart the app with the second display absent; verify tree/IDs/configuration, accessible title bar, position/size and explicit recoverable diagnostics. Switch theme/density and zoom, repeat at 100/150/200%. Use only keyboard to float, navigate tabs/windows, redock, open commands and restore focus; test Narrator on Windows and Orca on Linux, accessible names/roles, toolbar/Inspector parity, and focus returned to the intended owning widget/root. Record any unavailable command explicitly.
5. On real Wayland repeat the layout, keyboard, capture, resize, reload and recovery cases using the documented embedded DockArea. Verify no unintended top-level float where global positioning is unavailable. Test compositor-supported detached page behavior separately, not as evidence of positioned floating windows. Repeat on at least two supported compositors if available; record actual capabilities rather than promising unsupported global positions.
6. Stop the virtual recording explicitly and confirm output/readback, uninterrupted session identity and counters (record any loss, not an assumed zero). After intentional portable layout edits have been explicitly saved and committed in the disposable repository, repeat only monitor moves, focus, hotplug and reload; require `git status --porcelain` empty and `git diff --exit-code`. Reopen a second checkout; verify local monitor state and project IDs are isolated. Missing provider placeholders must retain recoverable data. No implicit connect, TX, measurement configuration application or project save.
7. For each case record Pass/Fail/Not run, exact revision, backend, physical display setup, actions, before/after values and evidence paths. A failure remains open; a manual gate cannot be replaced by screenshots or synthetic geometry tests.

Hosted reproduction (not physical multi-monitor qualification):

```sh
export CANEXUS_DOCKING_EVIDENCE_DIR="$(mktemp -d)"
/usr/bin/python3 crates/canexus-studio/packaging/test_x11_workflow.py target/release/canexus-studio --monitor-recovery
/usr/bin/python3 crates/canexus-studio/packaging/test_x11_workflow.py target/release/canexus-studio --monitor-recovery --monitor-scale 1.5
bash crates/canexus-studio/packaging/run_atspi_wayland.sh target/release/canexus-studio --floating-docking
```

```powershell
powershell -NoProfile -File crates/canexus-studio/packaging/test_windows_layout_recovery.ps1 target/release/canexus-studio.exe
```

All new native and physical acceptance results remain pending. Only promote DEV-022 after exact-revision integrated verification of applicable accepted requirements and the outstanding owner gates.

## Per-viewport physical recovery — 2026-12-17

The production Craft-next float host and detached page loop now use the same bounded winit physical topology sample, projected into each reporting viewport's own effective points (native DPI times egui zoom). This is separate from the legacy common-scale projection used for initial placement and layout recovery. Live title-bar reachability, recovery commands and parent-relative float observations no longer compare points from different DPI spaces. Recovery publishes observed placement rather than the requested destination. A detached page's existing local position has no saved scale; the common-scale persistence contract is unchanged. Mixed-DPI startup placement, project-owned float placement persistence, and native drag qualification remain open.

Source inspection at pinned Craft `09947505e1f81a1ad7c7be5297ca1de57ae8c405`: [WindowHost](https://github.com/storytold/craft-libs/blob/09947505e1f81a1ad7c7be5297ca1de57ae8c405/crates/ui-contract/src/runtime/windows/host.rs#L554-L632) uses untranslated per-window rectangles in `pointer_in`, `offset_between`, `to_desktop` and `desktop_in`; its separate `desktop_scale_of` helper is not used by that mapping. [Pinned egui-winit](https://github.com/storytold/egui/blob/c81dc5608eb54a4c3ab3894ac1bc4401a1c1befe/crates/egui-winit/src/lib.rs#L3841-L3862) divides desktop positions by the reporting viewport's effective scale, and `OuterPosition` multiplies by the receiver's scale. Native cross-DockArea drag needs a coordinated upstream or dependency-level correction; this recovery change does not claim to fix its pointer mapping.

| Requirement | Implementation | Test and status |
|---|---|---|
| REQ-UX-009/013, ADR-012 | `native_monitors::ViewportGeometry`, per-viewport monitor projection, production float/page recovery | Deterministic mixed-scale 100/125/150/175/200%, zoom and negative-origin tests; simulated removal, invalid snapshot, parent-relative projection; not executed locally, exact-head CI required. |
| REQ-UX-004/016/017, ADR-013/014 | Existing DockArea and layout identities retained; no runtime or portable schema changes | Existing topology/float and native capture/recovery fixtures; new exact-head evidence pending. Full project local geometry and native measurement/recording acceptance remain open. |

No local checkout or Rust toolchain: DNS to github.com fails in the execution container and Cargo/rustfmt are absent. GitHub API source edits require all applicable exact-head checks. Physical mixed-DPI, hotplug, keyboard/screen-reader and complete widget parity have not been executed. DEV-022 remains In Progress.
