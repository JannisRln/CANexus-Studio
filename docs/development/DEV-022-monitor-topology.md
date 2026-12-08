# DEV-022 native monitor topology increment

Scope: partial proposed REQ-UX-004/009/013, REQ-UX-005, WORK-002, ADR-012. DEV-022/024/025 are not complete.

- The eframe 0.37 window exposes winit monitor enumeration. A single bounded asynchronous query is active at a time; docked-only layouts do not start probes. A saved floating layout waits at most 500 ms for the first sample, without blocking the GUI thread.
- Uniform effective scale (native DPI multiplied by egui zoom) gives a common desktop logical coordinate system. Negative origins are retained. The stable sorted monitor list is passed to the existing Craft DockArea and persisted through its SetMonitor action. A topology change with unchanged common scale moves only unreachable native windows onto the root monitor, preserving IDs, trees, minimized state, capture and recording ownership.
- Heterogeneous DPI, empty or invalid monitor data use the previous Craft fallback; this avoids conflating per-window logical desktop coordinates. Work areas are not provided by portable winit. Wayland keeps Craft's embedded floating panels; actual cross-window drag, live physical hotplug and mixed-DPI acceptance are open.
- Deterministic tests cover geometry conversion, negative origins, zoom, invalid/heterogeneous snapshots and simulated removal preserving independent floating trees. The native X11 fixture seeds a v2 layout from a missing display, checks actual client geometry, persists connected-monitor metadata and verifies virtual capture continuity across redock. This is a simulated missing saved display, not a physical hotplug test.

Validation: added tests are not claimed passed until exact-head workspace and native desktop checks finish. Reproduce the isolated X11 case with `/usr/bin/python3 examples/craft-desktop/packaging/test_x11_workflow.py /path/to/canexus-studio --monitor-recovery`. No dependency or persistence-schema change.
