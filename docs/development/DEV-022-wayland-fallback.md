# DEV-022: Wayland embedded floating layout lifecycle

Scope: partial REQ-UX-004/005/009/013, ADR-012 and ADR-013. This increment extends the existing Weston headless Wayland AT-SPI path, not native cross-window Wayland support. It seeds a standalone v2 fixture; project-owned layouts are being integrated separately by DEV-025/029.

The fixture asserts one process-owned top-level window, a usable floating Inspector, explicit save preserving its ID and panel ownership, redock while virtual capture counters advance, restore while capture remains active, non-destructive file behavior, and a new process restoring the embedded Inspector from the saved layout. The existing native desktop CI already calls this wrapper with `--floating-docking`.

Reproduce with `bash crates/canexus-studio/packaging/run_atspi_wayland.sh /path/to/canexus-studio --floating-docking`. All runtime and config state is isolated. The test only uses virtual capture. This does not demonstrate physical mixed-DPI/hotplug, cross-window drag, screen-reader use or real compositor-specific global coordinates. GitHub Actions execution pending; no acceptance or requirement status promoted.

## Uniform high-DPI X11 qualification

The existing native missing-display fixture also runs at 150% effective X11 DPI using an isolated 2160 × 1350 Xvfb screen, retaining the same 1440 × 900 logical desktop. It verifies actual physical window size (480 × 360 logical points scaled to the native client), reachable geometry, persisted monitor scale and logical rectangle, unchanged window ID, redock and capture continuity. The existing 100% scenario remains enabled. The pinned winit RandR adapter explicitly supports the `WINIT_X11_SCALE_FACTOR` override; the test asserts the reported scale rather than trusting the environment variable alone.

Reproduce using `/usr/bin/python3 crates/canexus-studio/packaging/test_x11_workflow.py /path/to/canexus-studio --monitor-recovery --monitor-scale 1.5`. This is a uniform fractional-DPI fixture, not mixed-monitor DPI or a physical display transition. Native execution pending.
