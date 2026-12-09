# User Experience & Performance

**Status:** Proposed · **Revision:** 0.7

## Principle

Performance includes both high-throughput CAN processing **and perceived responsiveness**. The application must not make the user wait for whole-project scans, giant traces, or synchronous hardware timeouts before the interface becomes usable.

**GUI architecture:** egui with an eframe desktop host candidate and Craft UI workspace components, subject to [ADR-012](26-adr-012-egui-craft-ui.md) proof gates. Stateful application models live outside transient panel instances.

## Requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-UX-001 | P0 | Proposed | The UI event thread does not perform blocking hardware I/O, file indexing or protocol operations. |
| REQ-UX-002 | P0 | Proposed | Main window becomes interactive before optional project scans complete. |
| REQ-UX-003 | P0 | Proposed | Trace displays use virtualization, view-level batching and demand-driven data access. |
| REQ-UX-004 | P0 | Proposed | Dock panels, split views and tabs support saved/restored layouts. |
| REQ-UX-005 | P1 | Proposed | The user can switch workspaces without restarting recordings or protocol sessions. |
| REQ-UX-006 | P1 | Proposed | Long operations expose progress, error and cancellation when safe. |
| REQ-UX-007 | P1 | Proposed | Common operations are keyboard accessible, discoverable and reversible where appropriate. |
| REQ-UX-008 | P1 | Proposed | Search, filtering and sorting large traces must not freeze unrelated panels. |
| REQ-UX-009 | P1 | Proposed | Floating/multi-monitor window behavior is validated on both supported OSes. |
| REQ-UX-010 | P1 | Proposed | UI performance is continuously measured with repeatable representative datasets. |
| REQ-UX-012 | P0 | Proposed | Visible desktop views repaint on input, timers or new view data within configured update budgets. Idle and hidden views avoid recurring rendering work without a source of change. |
| REQ-UX-013 | P1 | Proposed | The desktop restores versioned project workspace layouts from discovered page files (ADR-014) (application-local layouts are explicit demo fixtures only), across viewport changes, and reports a recoverable state for unavailable monitors or panels. Machine-specific monitor placement remains local. See REQ-PROJ-011. |
| REQ-UX-015 | P0 | Accepted | Projects contain ordered, user-created named pages, each with its own dock tree and independently identified widget instances. New or root-only projects start without pages or widgets; any future standard templates must be opt-in, not special fixed views. |
| REQ-UX-016 | P0 | Accepted | Built-in and plugin widgets use one catalog and instance lifecycle. Users can add, rename, duplicate, move between pages, dock, maximize, close, and restore widgets independently; eligible widgets and pages may float subject to native platform capability. |
| REQ-UX-017 | P0 | Accepted | Page/widget lifecycle is independent from capture, protocol sessions and recorders. Invisible widgets do not request regular rendering; optional links synchronize time cursor or selection without coupling widget lifetimes. |
| REQ-UX-018 | P0 | Accepted | Normal desktop startup shows project creation, opening and user-local recent projects. Create only the root manifest without clobbering existing files; require an explicit named page and widget selection for an empty project. No capture starts implicitly. Close returns to the project chooser, and dirty layouts must be saved or discarded before switching. |
| REQ-UX-014 | P1 | Accepted | The desktop exposes a top menu and About dialog with its embedded MAJOR.MINOR.PATCH.BUILD, build channel, and Git commit (when known). Main CI desktop builds use an increasing build number shared by both OS distributions; local and validation builds are identifiable separately. Installer and executable versions agree. |

The Trace must support per-column filter/sort operations and both chronological and fixed-position modes; the corresponding accepted product decisions and proposed measurable detail requirements reside in [Trace Viewer](06-trace-viewer.md). Shared signal browsing and module-specific panels are specified in [Signal Workspace](07-signal-workspace.md).

See [ADR-013 — Project pages and widget instances](28-adr-013-project-pages-widgets.md) for the architecture and measurable acceptance scenarios.

## Proposed release acceptance profiles

The [analysis release baseline](25-analysis-release-baseline.md#ux-acceptance-profiles) defines first-run, Trace, keyboard, accessibility, layout and offline usability checks for these requirements. Its [reference workload and measurement procedure](25-analysis-release-baseline.md#proposed-performance-and-memory-acceptance-gates) ties the targets below to a repeatable Windows/Linux test.

The [migration benchmark profiles](../development/GUI-MIGRATION.md#benchmarks-and-measurement) add native startup, idle resource and interaction targets for the new host while retaining the comparison workload.

## Initial targets (not yet accepted)

- UI visible feedback: p95 < 50 ms.
- Main window interactive on cold start: p95 < 2 seconds, defined reference hardware.
- Switching already loaded panels: p95 < 100 ms.
- Trace scrolling: target 60 FPS under representative benchmark load.
- Background indexing and recording must not block navigation.

These are measurement hypotheses, not current guarantees. Define reference systems, dataset sizes, instrumentation and percentile windows before acceptance.

## Open decisions

Command palette presentation, global search, keyboard-first details, plugin-panel ABI/lifecycle, layout schema details, accessibility, light/dark themes and high-DPI behavior. The configurable command system and dockable external panels are now accepted product requirements.

## v0.6 accepted decisions

| ID | Status | Requirement |
|---|---|---|
| REQ-UX-011 | Accepted | Opening large ECU projects shows an interactive UI immediately and loads resources asynchronously, exposing per-resource status. |

Acceptance: opening a large DBC/ELF-DWARF project (with or without optional A2L) never blocks UI interactions; unrelated trace panels remain usable; cancellation and switching projects cannot apply stale background results; no new files appear inside the ECU checkout.

## v0.7 commands and extension UX

A fully configurable command dispatcher and third-party dock panels are Accepted. Their lifecycle, keyboard conflict resolution and persistent local/shared configuration remain open design tasks. See [UI Plugins and Commands](16-ui-plugins-commands.md). Actions requiring transmit or flash permissions must be validated by the same dispatcher irrespective of whether invoked by a button, hotkey, macro or Python.
