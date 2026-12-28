# User Experience & Performance

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Status:** Accepted (owner review 2026-12-16) · **Revision:** 0.7

## Principle

Performance includes both high-throughput CAN processing **and perceived responsiveness**. The application must not make the user wait for whole-project scans, giant traces, or synchronous hardware timeouts before the interface becomes usable.

**GUI architecture:** egui with an eframe desktop host candidate and Craft UI workspace components, subject to [ADR-012](26-adr-012-egui-craft-ui.md) proof gates. Stateful application models live outside transient panel instances.

## Requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-UX-001 | P0 | Accepted | The UI event thread does not perform blocking hardware I/O, file indexing or protocol operations. |
| REQ-UX-002 | P0 | Accepted | Main window becomes interactive before optional project scans complete. |
| REQ-UX-003 | P0 | Accepted | Trace displays use virtualization, view-level batching and demand-driven data access. |
| REQ-UX-004 | P0 | Accepted | Dock panels, split views and tabs support saved/restored layouts. |
| REQ-UX-005 | P1 | Accepted | The user can switch workspaces without restarting recordings or protocol sessions. |
| REQ-UX-006 | P1 | Accepted | Long operations expose progress, error and cancellation when safe. |
| REQ-UX-007 | P1 | Accepted | Common operations are keyboard accessible, discoverable and reversible where appropriate. |
| REQ-UX-008 | P1 | Accepted | Search, filtering and sorting large traces must not freeze unrelated panels. |
| REQ-UX-009 | P1 | Accepted | Floating/multi-monitor window behavior is validated on both supported OSes. |
| REQ-UX-010 | P1 | Accepted | UI performance is continuously measured with repeatable representative datasets. |
| REQ-UX-012 | P0 | Accepted | Visible desktop views repaint on input, timers or new view data within configured update budgets. Idle and hidden views avoid recurring rendering work without a source of change. |
| REQ-UX-013 | P1 | Accepted | The desktop restores versioned project workspace layouts from discovered page files (ADR-014) (application-local layouts are explicit demo fixtures only), across viewport changes, and reports a recoverable state for unavailable monitors or panels. Machine-specific monitor placement remains local. See REQ-PROJ-011. |
| REQ-UX-015 | P0 | Accepted | Projects contain ordered, user-created named pages, each with its own dock tree and independently identified widget instances. New or root-only projects start without pages or widgets; any future standard templates must be opt-in, not special fixed views. |
| REQ-UX-016 | P0 | Accepted | Built-in and plugin widgets use one catalog and instance lifecycle. Users can add, rename, duplicate, move between pages, dock, maximize, minimize, restore and delete widgets independently; eligible widgets and pages may float subject to native platform capability. Each created widget is a persistent instance with its own identity, title and settings: minimizing parks it in its page's minimized-widget toolbar (saved in the page file) and keeps everything; only an explicit, confirmed Delete removes it. The widget chrome offers no one-click destructive close; Delete lives in the widget's More/context menu. A widget that leaves the dock without an explicit command is minimized, never silently dropped (owner decision 2026-12-16, DEV-DEC-045). |
| REQ-UX-017 | P0 | Accepted | Page/widget lifecycle is independent from capture, protocol sessions and recorders. Invisible widgets do not request regular rendering; optional links synchronize time cursor or selection without coupling widget lifetimes. |
| REQ-UX-018 | P0 | Accepted | Normal desktop startup shows project creation, opening and user-local recent projects. Create only the root manifest, the optional standard folders (REQ-PROJ-015) and the editor information for scripts in them ([DEV-DEC-076](../development/DECISIONS.md)) without clobbering existing files; require an explicit named page and widget selection for an empty project. No capture starts implicitly. Close returns to the project chooser, and dirty layouts must be saved or discarded before switching. |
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


## Owner direction — 2026-12-10: Professional desktop UX

Maintain egui/eframe and the existing Craft UI adapter and shared theme. Use ArtCraft-inspired visual consistency and CANalyzer-style desktop workflows; this is not a request to clone either product or replace the runtime. These requirements extend REQ-UX-014–018 without changing ADR-013/014 storage, stable page file names, or measurement ownership.

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-UX-019 | P0 | Accepted | Use the shared CANexus design system and existing Craft primitives for typography, spacing, iconography, semantic colors, focus, tables, toolbars and widget chrome, including host-rendered plugin widgets. Light/Dark and Compact/Comfortable profiles must remain readable at high DPI. Standard actions use icons with accessible names and tooltips; ambiguous actions retain text. |
| REQ-UX-020 | P0 | Accepted | Project launcher provides prominent New/Open actions and a browsable, searchable recent-project list. Use native OS file/folder dialogs on Windows and Linux; keep manual input and a recoverable fallback. Ordinary Windows extended drive/UNC prefixes must not leak into display paths; original path identity is retained for I/O. Cancel must not change project state. |
| REQ-UX-021 | P0 | Accepted | Separate the menu bar, global toolbar, page strip, widget dock chrome, work area and status bar. Create pages directly at the page strip (+), with rename/duplicate/delete/reorder/window actions on the page context menu. Pages are user-named and start empty. Do not mix page creation with widget creation. |
| REQ-UX-022 | P0 | Accepted | A discoverable Widgets menu uses the common built-in/plugin catalog and adds the chosen widget directly to the active page of the originating window; no page selection dialog. Disable when no page is active and retain type-specific capacity and permission checks. All entry points share the same workspace transactions. |
| REQ-UX-023 | P0 | Accepted | File > Save Project, toolbar Save and Ctrl+S use a single project save action for all dirty portable configuration, including pages, docking, widget defaults and measurement configuration. No separate project layout save in normal workflow. Local navigation, monitor geometry and preferences remain local. Preserve ADR-014 validation, conflict detection, no-op writes and honest partial failure reporting; never imply multi-file atomicity. Owner change 2026-12-28 ([ADR-015](30-adr-015-versionable-projects.md)): the default layout and view of a page have their own save action; a personal layout or view is kept at once and is no unsaved change. |
| REQ-UX-024 | P1 | Accepted | Provide coherent classic menus, configurable grouped toolbars, searchable command palette and context menus using the existing checked command system (REQ-CMD-001/006). Keep operational measurement status and actionable warnings visible, with stable geometry and accessible non-color cues. |
| REQ-UX-025 | P1 | Accepted | Keep ordinary empty Trace tables empty, with normal headers and controls and no onboarding overlay. Other empty states offer context-specific first actions only where helpful. Group advanced settings behind disclosure, provide a shared optional dockable property inspector, and show actual measurement topology from the authoritative model. |
| REQ-UX-026 | P1 | Accepted | Typed drag-and-drop between compatible widgets reuses existing selection/configuration services, with visible drop feedback, keyboard alternatives and no implicit send, connection, script execution or ECU write. Preserve session ownership and independent widget state. |
| REQ-UX-028 | P1 | Accepted | A minimized widget is not rendered and requests no regular repaint (REQ-UX-017); acquisition, recording and protocol sessions continue. A minimized widget that owns active transmission (e.g. a future Interactive Generator widget) must show that state in the minimized-widget toolbar; deleting it cancels only its owned TX jobs (REQ-TX-024), minimizing does not (DEV-DEC-045). |
| REQ-UX-027 | P1 | Accepted | Qualify the desktop design on Windows/Linux with keyboard, accessibility, theme/DPI, resize, screenshot regression and performance tests; verify first-run, page/widget operations, save/reopen, error/cancel and active measurement workflows. |

Implementation details still require verification: the bottom page-strip placement, exact menu grouping, density metrics and theme token values are design proposals rather than frozen pixel specifications. Optional later enhancements: undo/redo for reversible edits, dirty indicator, notification center, opt-in project/widget templates, linked time cursors, inspector pinning, focus/presentation modes, additional project metadata and crash recovery. Do not conflate UX acceptance with completed implementation.

### Acceptance scenarios

- Launch with no project at 1280×720 and high DPI; New and Open are immediately discoverable; choose/cancel a native dialog, open a recent project, create with standard folders and, with that option off, root-only, and reject an existing manifest without overwriting. Verify persistent pin/unpin and removal of recent entries, including an unavailable manifest; removing an entry must not remove project files. Use actual project names, paths and build information; do not activate hardware or invent metadata. Verify local recent data and extended Windows drive/UNC path display without changing I/O identity.
- Create a named page at its strip, activate it, add built-in and plugin widgets from the Widgets menu, repeat in a detached window, reorder/rename/duplicate/delete with safe confirmation and keyboard access. A root-only project remains empty until the explicit actions. Duplicate a page using a new explicit file identity and fresh widget identities, preserve its supported layout and remap references. Verify that renaming a display title does not rename its file, and that explicit file renaming retains detached-window ownership. Verify overflow, keyboard navigation, and deletion of the final page with the unified save service. Switch pages without interrupting capture.
- Save using File, toolbar and shortcut with dirty page and measurement drafts. Reopen and compare; a no-op save leaves Git clean. Inject external conflicts and partial failures; preserve drafts and report per-file outcomes.
- Verify empty Trace stays a regular empty table; check stable toolbar/status geometry during live capture. Compare representative screenshots in Light/Dark and both density profiles at 100%, 150% and 200% where supported. Test focus restoration, tooltips, accessibility names and contrast.
- Drag a signal into Graphics/Numeric and a Trace message into a TX template. Confirm only configuration changes, and rejected drops or cancellation do not mutate the source or start transmission.
