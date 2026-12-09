# DEV-017 / DEV-026: common plugin lookup, measurement lifecycle and native widgets

Status: In Progress, branch `feat/DEV-017-unified-plugin-lifecycle`; based on main 270b23ed.
This is a coordinated implementation increment, not a public SDK freeze or
completion of the three P0 product goals. Reconciled with main 64c292fb
including #341: its Page-tab drag, widget transfer and maximize/close chrome
are preserved. Coordinate the narrow main.rs/project_pages.rs changes with
active #343 and #337; no protocol engine or dependency changes.

## Decisions and boundaries

- Preserve the two internal contracts: typed Rust protocol factories and
  the functional host / explicit experimental C ABI. Common metadata
  resolution is not an ABI conversion and never executes code.
- Desktop discovery uses real linked manifests for CANopen, ISO-TP, J1939
  and XCP, plus the installed package catalog. A duplicate identity, even an
  invalid native package shadowing a built-in, fails closed. Native activation
  re-resolves the same provider before preparing its approved artifact.
- Bound functional host instances carry the exact AppService measurement
  session. The service validates generation before and after commands;
  grants and subscriptions cannot target another measurement. The central
  AppService also binds the plugin client itself, refuses capture-control
  grants for it and disconnects it before stopping its measurement.
  Stop/expiry fence commands immediately; owner-worker retire/reap releases only the
  affected instances and subscriptions. J1939 and the native panel controller
  use the measurement-bound path; offline native panels retain the separate
  no-grant offline service.
- Preserve DEV-DEC-021/027. Declared capabilities are not grants. Plugins
  remain read-only clients, and no active operations, raw devices, arbitrary
  resources, or automatic approvals are introduced. No permission is persisted.
- Native panel types enter the existing Add widget catalog only after explicit
  trusted activation and validated schema query. Page files store a
  `plugin.native` widget type with the provider ID, panel ID and schema
  state version; not a package path, consent, runtime handle or private state.
  A widget is a regular Craft panel, using the existing project docking,
  floating, moving, duplication and persistence mechanisms. The stable
  project widget ID maps to an independent local view ID. A missing or
  incompatible provider renders a non-executing placeholder. Bind the view
  explicitly, never load a package just because a page references it.
- Rendering only consumes owned worker snapshots and queues commands; native
  calls stay off the UI thread. Different views share the same active plugin
  instance by design, but have distinct view tokens and last replies.
  Page moves and float/redock do not recreate the instance. Removal releases
  the local view, not the shared runtime. Local view state still uses the
  existing explicit Save operation; no new runtime files in the ECU checkout.

## Requirements traceability

| Requirement | Implementation | Evidence planned for CI | Status |
|---|---|---|---|
| REQ-PLG-001/002/003 | plugin_host::catalog and existing versioned contracts | built-in lookup, native lookup, duplicate/invalid shadow, version mismatch | Partial |
| REQ-PLG-004/007, REQ-CMD-001/006 | scoped functional host, existing AppService grants, J1939 and native controller | cross-generation grant denial, stale invocation, independent stop and reap | Partial |
| REQ-MEAS-002, REQ-NET-014 | measurement-bound host plus typed CAN/Ethernet feeds | simultaneous fixture sessions, stale generation and independent capture | Partial |
| REQ-PLG-012/013/014, ADR-013 | project_pages native reference, PluginUi renderer and worker view IDs | independently built native fixture, distinct tokens/replies, removal, Craft float and page move, restore without activation | Partial |

## Verification and remaining gates

No local Rust toolchain or clone in this execution environment (cargo/rustfmt
unavailable; GitHub DNS unavailable). CI must run workspace formatting,
Clippy, build, tests and both native platform workflows. The automated dock
test checks model/renderer integration, not actual OS dragging or mixed-DPI.

Remaining: migrate every CANopen, ISO-TP and XCP production runtime and the
hardware/format registries to common service ownership; shared persistent
project service; automatic planned activation and teardown at all measurement
entry points; CLI use of the unified lookup (coordinate #340); native capture
and health capabilities in desktop manager; multi-plugin activation; full
cross-window native interaction, independent opaque state editing and SDK
stabilization. The existing native manager still supports only one active
command-only native plugin at a time (up to 32 views), no process isolation.
No product requirement or DEV task is promoted to Done. Shared BACKLOG and
STATUS changes belong to main integration after verification.
