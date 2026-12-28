# CANexus-Studio Requirements

**Revision:** 0.7 draft · **Source of truth:** this repository's Markdown files.

## Rules

- **No GitHub Issues** are used to store or manage requirements.
- Use stable IDs: `REQ-<DOMAIN>-NNN`.
- Status is `Proposed`, `Accepted`, `Implemented`, or `Verified`.
- Priorities are `P0` foundation, `P1` early product, `P2` later, `P3` optional.
- Proposed priorities and targets are not binding until agreed.
- Each accepted requirement needs a rationale and measurable acceptance criteria.
- Preserve IDs when editing; explicitly document superseded requirements.
- The application's own repository contains these specifications. ECU repositories do **not** contain CANexus documentation, binaries, or runtime data: only the root manifest is mandatory; optional shared files follow ADR-014.

## Current specifications

1. [Product Vision & Scope](00-product-vision.md)
2. [Project Model & Portability](01-project-model.md)
3. [User Experience & Performance](02-ux-performance.md)
4. [CAN Analyzer & Data Workflows](03-can-analyzer.md)
5. [Protocols & Data Formats](04-protocols.md)
6. [HAL & Plugin Extensibility](05-hal-plugins.md)
7. [Trace Viewer & Column Filtering](06-trace-viewer.md)
8. [Unified Signal Explorer & Module Views](07-signal-workspace.md)
9. [Scripting & Automation](08-scripting-automation.md)
10. [Future Networks & Ethernet Extensibility](09-network-extensibility.md)
11. [Transmission, Triggers & Replay](10-transmission-trigger-replay.md)
12. [v0.6 Accepted Decisions & Conflict Register](11-decisions-v0.6.md)

13. [Measurement, Dashboards & Time](12-measurement-dashboard-time.md)
14. [Diagnostics, Flashing & UDS Simulation](13-diagnostics-flashing-simulation.md)
15. [XCP & CANopen Management](14-xcp-canopen.md)
16. [Python Workers & Tests](15-python-tests-editor.md)
17. [Dockable UI Plugins & Commands](16-ui-plugins-commands.md)
18. [v0.7 Decisions & Architecture Conflict Register](17-decisions-v0.7.md)
19. [ADR-006 — Project Configuration & Path Resolution (Accepted 2026-12-16)](18-project-configuration-path-resolution.md)
20. [ADR-007 — ELF/DWARF Symbols, Metadata, Dashboards & XCP](19-adr-007-elf-dwarf-symbol-calibration.md)
21. [ADR-009 — High-Performance CAN Trace Viewer (Accepted detail 2026-12-16)](20-adr-009-high-performance-can-trace.md)
22. [ADR-010 — Unified Measurement & Calibration Workspace UX (Accepted detail 2026-12-16)](21-adr-010-measurement-calibration-workspace-ux.md)
23. [ADR-011 — High-Performance Core Architecture & Data Flow (Accepted detail 2026-12-16)](22-adr-011-high-performance-core-architecture.md)
24. [ADR-008 — Central Measurement Engine (Accepted 2026-12-16)](23-adr-008-central-measurement-engine.md)
25. [AI-Native Integration, MCP & Agent-Driven Engineering Workflows (Proposed)](24-ai-native-mcp-integration.md)
26. [CAN Signal Generator & XCP Readiness (Post-v1)](27-can-signal-generator-xcp-readiness.md)

28. [ADR-013 — Project pages and widget instances](28-adr-013-project-pages-widgets.md)
29. [ADR-014 — Modular Git-friendly project storage](29-adr-014-modular-project-storage.md)
30. [ADR-015 — Projects that several people can version (Proposed)](30-adr-015-versionable-projects.md)

## Confirmed requirements since v0.5

- User-defined project pages and independent dockable widgets, stored in independently discovered page files (owner direction 2026-12-09; ADR-013/014).
- A CANalyzer-like Trace Viewer with chronological and fixed/overwrite modes, column sorting and filtering.
- Unified Signal Explorer with protocol/module-specific views.
- Manual, cyclic, sequence-based, signal-value-driven and triggered transmission.
- A scripting layer in addition to native plugins, with module-specific APIs.
- An extensible network architecture which can incorporate future Ethernet without implementing it in the initial CAN MVP.

## Topics requiring decisions

- Exact project file name and configuration schema.
- Exact project-shared vs user-local preference schemas and override precedence.
- MVP hardware adapters and benchmark reference systems.
- Select verified interoperable direct-recording standard format (MDF4 candidate).
- Exact CANopen, UDS and XCP profiles and delivery milestones. CAN Signal Generator and XCP-driven generation are scheduled after v1.
- Security model for plugins, scripts and transmit permissions.
- CPython runtime distribution/version, dependency management, detailed preparation/cache/IPC implementation and permission isolation (runtime and native execution direction decided; see REQ-SCR-027–041).
- Generic event representation, timestamp correlation and Ethernet integration milestones.
- AI/MCP authorization and human approval model, protocol/version selection, project/dashboard authoring schema and model-provider privacy boundary.

## Process

Propose in discussion → write/update Markdown → review contradictions, feasibility and tests → mark `Accepted` → implement → mark `Verified` with test evidence. 

## v0.6 accepted decisions

- DBC collision resolution: ordered default interpretation plus toggleable concurrent interpretations.
- DBC sources initially read-only, editing later.
- Formula and Python-derived signals; professional signal plotting.
- Independent per-panel Trace presets.
- Direct-to-standard-format recording; standard choice TBD (MDF4 candidate).
- Python primary scripting language; external public plugin SDK; GUI and headless CLI testing.
- Logical channels mapped to local hardware; personal UI settings local, project window layout in independently discovered page files (owner clarification 2026-12-09, REQ-PROJ-011).
- Interactive UI first; project resources load in background.

See [v0.6 decisions and conflict register](11-decisions-v0.6.md).

## v0.7 accepted decisions

- Live, Replay and Offline use a shared professional plotter; built-in math starts with basic statistics.
- Custom dashboard widgets and dockable panels may be supplied by external plugins. [ADR-012](26-adr-012-egui-craft-ui.md) updates the toolkit-specific design.
- Prefer hardware timestamps, with explicit clock quality and cross-channel synchronization limits.
- UDS service browser with form and raw mode; long-term ODX/PDX/CDD/vendor import, universal extensible flashing and stateful virtual UDS ECUs.
- Automated XCP calibration with ELF-build/ECU compatibility checks (ELF-first, optional A2L owner clarification, 2026-12-05; see ADR-007); graphical CANopen network management.
- Isolated CPython process per script session; precompiled scripts and authorized preparation before measurement start; native Rust execution of typed engineering jobs (owner direction 2026-12-09, [REQ-SCR-027–041](08-scripting-automation.md#owner-decision-2026-12-09--cpython-preparation-and-native-execution)). Full ordinary Python semantics; optional native plans, event-driven delivery, typed buffer transport, explicit warm-up and qualified runtime/acceleration profiles. Python test files and external script editor instead of built-in editor.
- Fully customizable command system and macros shared across modules.

See [v0.7 decision and conflict register](17-decisions-v0.7.md). Accepted product direction does not imply MVP delivery or completed technical validation.

## Proposed delivery baselines

- [Analysis release baseline](25-analysis-release-baseline.md) defines workflow, architecture and measurable release acceptance profiles grounded in CANExplorer and Vector CANoe. It uses the existing requirement IDs and complements the accepted product decisions.
- [ADR-012 — Migration to egui and Craft UI](26-adr-012-egui-craft-ui.md) records the accepted direction and proposed implementation and verification gates.

## Owner-approved XCP workspace and modular configuration (2026-12-15)

- [XCP workspace and modular project requirements](xcp-workspace.md): REQ-XCP-UX-001–019 and REQ-GIT-011–015. Extends ADR-007/008/010/013/014 without changing release scope or TX authorization.

## Owner-approved firmware provider and target ABI support (2026-12-16)

- [Firmware, compiler and target ABI providers](firmware-providers.md): REQ-FW-001–020, canonical type model, standard enum/bitfield normalization, post-installable provider SDK, per-unit detection, safe access and qualification. Extends ADR-007 and the existing plugin/XCP contracts; no release or authorization scope change.

## Owner-accepted central measurement engine (2026-12-16)

- [ADR-008](23-adr-008-central-measurement-engine.md) and REQ-MEAS-001–030 accepted (DEV-DEC-042): one source-qualified measurement model and provider layer for CAN/DBC, XCP, UDS, CANopen, replay and scripts, consumed by Graphics, Numeric, tables, recording and Python. No implementation or verification status is implied.

## Owner requirement review (2026-12-16)

- [DEV-DEC-043](../development/DECISIONS.md): 360 previously Proposed requirements accepted with their listed priorities, plus the ADR-007 detail requirements (REQ-ELF/SYM/META/DASH/XCP-ELF/PROJ-013/014). References to Slint read as the egui/eframe/Craft desktop. Still Proposed pending discussion: REQ-HAL-003, REQ-CAN-014, REQ-TX-018, REQ-OPEN-005, REQ-PLG-006, REQ-CMD-005, REQ-SCR-031, REQ-DASH-006 and the AI/MCP feature scope (all REQ-AI except the protective REQ-AI-002/027–032/035). Proposed performance targets and the analysis release baseline remain benchmark-gated proposals. No requirement became Implemented or Verified.
- [DEV-DEC-044](../development/DECISIONS.md): discussion outcome. Accepted: REQ-HAL-003 (Vector XL is the first Windows adapter; PCAN optional), REQ-CAN-014/REQ-TX-018 (ASC, BLF, CSV and MDF4 import/export), REQ-PLG-006/REQ-CMD-005/REQ-DASH-006 (reworded from a single project file to the manifest plus ADR-014 discovered files) and REQ-SCR-031 (native bounded execution plan). Still Proposed: REQ-OPEN-005 and the AI/MCP feature scope.


## Integrated J1939 (owner-confirmed 2026-12-16)

[REQ-J1939-001–010](04-protocols.md#j1939-classic-can-accepted-integrated-scope) and DEV-DEC-047 define the reduced UI, PGN-based DBC/Trace, authorized requests and diagnostic resets. Accepted does not imply implementation or verification.
