# DEV-022: Wayland embedded floating layout lifecycle

Scope: partial REQ-UX-004/005/009/013, ADR-012 and ADR-013. This increment extends the existing Weston headless Wayland AT-SPI path, not native cross-window Wayland support. It seeds a standalone v2 fixture; project-owned layouts are being integrated separately by DEV-025/029.

The fixture asserts one process-owned top-level window, a usable floating Inspector, explicit save preserving its ID and panel ownership, redock while virtual capture counters advance, restore while capture remains active, non-destructive file behavior, and a new process restoring the embedded Inspector from the saved layout. The existing native desktop CI already calls this wrapper with `--floating-docking`.

Reproduce with `bash crates/canexus-studio/packaging/run_atspi_wayland.sh /path/to/canexus-studio --floating-docking`. All runtime and config state is isolated. The test only uses virtual capture. This does not demonstrate physical mixed-DPI/hotplug, cross-window drag, screen-reader use or real compositor-specific global coordinates. GitHub Actions execution pending; no acceptance or requirement status promoted.
