# ADR-013 — Project pages and widget instances

**Storage update 2026-12-09:** [ADR-014](29-adr-014-modular-project-storage.md) supersedes single-manifest storage, inline workspace schema and shared current-page selection. The page/widget model and lifecycle remain authoritative.

**Widget update 2026-12-22:** the CANopen Monitor widget named below is part of the CANopen Network Explorer ([DEV-DEC-069](../development/DECISIONS.md)).

**Date:** 2026-12-08 · **Status:** Accepted product direction; incremental implementation and native verification pending.

## Decision

A project owns an ordered list of user-defined pages. Each page contains a dock tree and optional floating groups; the same widget type can be instantiated repeatedly with separate identities and configuration. Owner clarification 2026-12-09: new and root-only projects have no pages or widgets. Standard Analysis, Measurement, XCP, CANopen and Diagnostics templates are optional future explicit choices, not automatic defaults. Global menus, capture control and project setup remain in the application shell. Owner clarification 2026-12-09: **Measurement Configuration is a regular built-in dockable widget, not a mandatory or fixed special page or a shell-only dialog.** Project opening/creation and global measurement Start/Stop remain shell actions.

Measurement Configuration, Trace, Inspector, Graphics, Numeric Display, XCP Monitor/Calibration, CANopen Monitor, Diagnostics, Interactive Generator (consolidates Transmit/Send), Bus Statistics, Signal Explorer, Logging/Replay and external widgets use the same registry. Registration describes supported configuration versions, binding types, factory, commands and capabilities. The registry does not own protocol sessions. A plugin cannot acquire active-operation permissions by loading or restoring a widget.

## Model and boundaries

- PageId, WidgetInstanceId, WidgetTypeId and DockNodeId are stable, unrelated to egui IDs.
- The portable project model owns independent page order keys, names, instance configuration, tabs, splits and floating intent. Current active page/tab is local. It validates unique IDs, tree reachability, active tabs and exactly-once placement. A type whose provider is missing is still a valid portable instance.
- A desktop workspace manager translates model transactions to Craft docking. Each instance owns only view state (filters, columns, selected source, bindings, selection and navigation). Shared queries and subscriptions use generation-fenced service APIs. Capture, recording, XCP and CANopen sessions live outside the widget lifecycle.
- Measurement Configuration uses the common widget registry and existing project-wide typed configuration/edit/save service (DEV-029). Instances own only view state; all instances share the same authoritative draft, validation, dirty state and save/conflict handling. Do not copy measurement definitions into page files or allocate per-widget capture sessions. Opening, moving, duplicating, restoring or closing the widget never applies configuration, starts/stops capture, connects hardware or grants permissions. Preserve the existing running-measurement edit restrictions. Any shell shortcut opens/focuses a catalog widget rather than creating a second configuration editor. Amendment 2026-12-22 ([DEV-DEC-070](../development/DECISIONS.md)): Measurement setup → **Channels** shows this same editor over the same shared draft.
- Moves preserve instance ID and state; duplication allocates a fresh ID and copies only portable configuration, never a session, transient selection or permission. Closing an observation-only instance releases only its own view subscriptions. For Interactive Generator, explicit instance removal additionally cancels only its owned TX jobs through the measurement-owned service before disposal (REQ-TX-024); docking/undocking, tab changes and native window reattachment are not removal. No capture, other widget jobs, protocol session or recorder is stopped merely by closing this instance.
- Widgets on inactive pages avoid recurring rendering and unnecessary view projections. An independently floating visible window remains visible even if another page is selected. Closing or switching pages cannot interrupt another consumer or recorder.
- Common Graphics and Numeric widgets accept supported CAN/DBC, XCP, CANopen and future Ethernet signals via logical source bindings. Specialized protocol widgets expose management/diagnostic operations through the same command service. Optional link groups synchronize cursor/selection by logical source and clock quality.
- Persist project-owned configuration in independently discovered page files (REQ-PROJ-011, ADR-014). Native monitor identities and absolute device geometry remain local. Missing providers render placeholders without rewriting their configuration. Separate reusable shared dashboard definitions remain supported by ADR-007.
- Project save is explicit and atomic, must preserve unrelated keys/comments, detect external edits and not rewrite on no-op. Projects with no pages display an empty workspace and require an explicitly named first page; unsupported old prototype layouts are diagnosed without migration or destructive fallback.

## Incremental delivery

1. DEV-029: bounded toolkit-independent project model and parser/canonical serializer. Historical prototype schema: inline [workspace]; replace with independently versioned page files per ADR-014, each containing widgets, dock nodes and floating groups. Stable widget kinds are namespaced strings; versioned widget-specific configuration is opaque to the manifest loader, validated by its provider before application. Splits use integer per-mille ratios, avoiding floating-point serialization instability. This is a schema foundation, not a GUI or atomic-save implementation.
2. DEV-025: replace fixed panel identities and two hard-coded Trace slots with instance-keyed state, bounded dynamic query slots and a shared registry; provide native page tabs, CRUD, widget catalog, drag/move/duplicate, maximize and restore. Preserve existing Trace and native acceptance. Coordinate manifest save with DEV-029.
3. DEV-022/026: floating page/group lifecycle, monitor recovery, missing/incompatible extension placeholders, native acceptance and public extension contract proof.

## Acceptance

- Create, rename, reorder and remove pages; add three Trace widgets with different filters and sources, two CANopen monitors and an XCP widget. Move and duplicate widgets across pages; verify independent configuration, distinct IDs and unchanged shared acquisition.
- Add Measurement Configuration from the catalog to an arbitrary named page alongside Trace; dock, move, float where supported, duplicate, save and reopen it. Verify two instances share one draft and validation state, edits are persisted only through the existing explicit project save path, and closing either instance or switching pages neither changes configuration nor interrupts acquisition. Verify that empty projects remain empty, running-measurement restrictions are unchanged and restoring a layout never applies configuration or starts capture. DEV-025 owns the catalog/renderer/lifecycle integration, coordinated with DEV-029 for configuration state and persistence.
- Mix XCP, CANopen and DBC bindings in common Graphics/Numeric widgets, using virtual sources where possible.
- Switch pages while recording; verify no session restart, no lost recording continuity due to switching, and no periodic rendering or view queries for hidden widgets. Measure page-switch responsiveness using existing benchmark profiles.
- Save/reopen project with tab order, splits, independent instance config, floating intent intact and restore active page from local state; reopen in a second worktree and on Windows/Linux with different monitor topology. No-op save leaves bytes unchanged; saving A cannot modify B.
- Load unknown widget type, missing provider and unsupported version; retain recoverable instance data or refuse unsupported schema safely. Reject duplicate IDs, orphan nodes, cycles, duplicate placement and invalid split/active-tab values.
- Restore layouts with transmit disarmed; no script execution, connection initiation or ECU write is implicit. Validate keyboard-only catalog/page navigation and native floating/redocking on supported backends.

Requirements: REQ-UX-015/016/017, REQ-PROJ-011, REQ-UX-004/005/009/013, REQ-WORK-002/007, REQ-PLG-012/013/014.
