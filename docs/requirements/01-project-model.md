# Project Model & Portability

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Owner clarification 2026-12-09:** [ADR-014](29-adr-014-modular-project-storage.md) supersedes the single-file layout constraint. No migration or compatibility converter for old prototype files is required.

**Status:** Accepted (owner review 2026-12-16) · **Revision:** 0.6

## Confirmed product behavior

CANexus-Studio itself is installed independently from ECU projects. In an existing ECU repository, the user wants **one mandatory root manifest, `canexus.toml`**, with optional modular configuration files; existing DBC, ELF build artifacts, optional A2L, EDS, scripts, diagnostic descriptions and source files remain in their existing locations. CANexus does not impose its own folder layout.

For example:

```text
ECU/
├── src/
├── config/network.dbc
├── build/firmware.elf
├── diagnostics/uds.yaml
└── canexus.toml
```

```toml
schema_version = 1

[project]
name = "My ECU"

[resources]
dbc = ["config/network.dbc", "config/body.dbc"]
elf = ["build/firmware.elf"]
diagnostics = ["diagnostics/uds.yaml"]

# The channel-local order defines interpretation priority (DEV-DEC-048).
# Unassigned library resources never decode frames.
[channels.CAN1]
type = "can"
bitrate = 500000
dbc = ["config/network.dbc"]

[channels.CAN2]
type = "can"
bitrate = 500000
dbc = ["config/body.dbc", "config/network.dbc"]
```

DBC files directly in the project folder and in its optional `dbc/` and `canexus/dbc/` folders are found automatically and need no `resources.dbc` entry until they are assigned to a channel ([DEV-DEC-074](../development/DECISIONS.md)).

The root filename is decided by DEV-DEC-015; the modular format follows [ADR-014](29-adr-014-modular-project-storage.md).

## Requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-PROJ-001 | P0 | Accepted | All internal resource paths resolve relative to the CANexus project file, never the process working directory. |
| REQ-PROJ-002 | P0 | Accepted | Moving or copying an ECU directory with its existing resources must not require path edits. |
| REQ-PROJ-003 | P0 | Accepted | An ECU Git checkout/worktree must load resources belonging to that checkout, not another copy. |
| REQ-PROJ-004 | P0 | Accepted | Only the root manifest is mandatory; optional page files are automatically discovered without a central include list. |
| REQ-PROJ-005 | P0 | Accepted | CANexus binaries, plugins, caches, logs, trace recordings and personal settings live outside ECU repositories by default. Exception (owner change 2026-12-14, DEV-DEC-033): a user-initiated Trace export defaults to the open project's folder; the target is shown and can be changed before writing. Exception (owner change 2026-12-28, [ADR-015](30-adr-015-versionable-projects.md)): the personal view of pages may be stored in `canexus/local/` of the project folder, which Git ignores; it is created with the first personal change. |
| REQ-PROJ-006 | P0 | Accepted | Shared project files are human-readable, independently versioned, deterministic to serialize, and Git-diff-friendly (ADR-014). |
| REQ-PROJ-007 | P1 | Accepted | Missing files are reported individually with clear path and resolution actions; no fallback to files in other clones. |
| REQ-PROJ-008 | P1 | Accepted | External file dependencies, when permitted, are explicitly identified as non-portable. |
| REQ-PROJ-009 | P1 | Accepted | Project settings can be opened and edited without changing ECU source files. |
| REQ-PROJ-010 | P1 | Accepted | Optional resource discovery suggests existing resources without silently copying or modifying them. |
| REQ-PROJ-015 | P1 | Accepted | Creating a project also creates standard folders for project resources (such as DBC files and scripts) and the folders registered by plugins (REQ-PLG-015). The user can switch this off. Folders stay optional: a missing folder is never an error, and existing files are never changed (owner request 2026-12-22, DEV-DEC-075). |

## Acceptance scenarios

1. Open `ECU-A/canexus.toml`; load `ECU-A/config/network.dbc`.
2. Clone to `ECU-B` and change B's DBC; opening B must use B's changed DBC.
3. Launch CANexus with process working directory outside both copies; resolution is unaffected.
4. Open and close without changes: no extra files or modifications in the ECU repository.
5. Delete a configured resource: clear validation error, no implicit lookup in A or global directories.
6. Open the same project configuration on supported Windows and Linux machines.

## Project resources for automation

Script files may already exist in the ECU repository, or may be referenced through an explicit external source; no CANexus-specific `scripts/` directory is mandatory. All project-local script paths follow the same project-file-relative resolution rules, and opening a project never implicitly executes its scripts. See [Scripting & Automation](08-scripting-automation.md).

## Open decisions

- Exact precedence and explicit promotion of personal presets into shared project configuration.
- Permitted references outside the project directory.
- Handling of OS-specific hardware aliases without saving machine-specific paths.

## v0.6 accepted decisions

| ID | Status | Requirement |
|---|---|---|
| REQ-PROJ-011 | Accepted | Each shared workspace page is stored in an independently discovered folder with one file per widget (owner change 2026-12-28, [ADR-015](30-adr-015-versionable-projects.md)), including the place of each widget, stable panel instances, floating intent and portable configuration. Personal presets, transient state and monitor placement remain local. See ADR-014. |
| REQ-PROJ-012 | Accepted | ECU project references portable logical channels; physical device mappings are machine-local. |

Acceptance: two checkouts resolve distinct DBCs and restore their own project layouts; saving a changed layout modifies only affected page files; personal preset edits and opening/closing an unchanged project leave Git clean; same logical channel can map to SocketCAN on Linux and PCAN on Windows; unresolved mappings may be completed automatically only from unambiguous supported discovery results; ambiguous or unavailable endpoints remain unresolved. Mapping never starts measurement or authorizes transmission.

Local mapping identity and store: see DEV-DEC-020 and its automatic-assignment amendment in DEV-DEC-038 in [DECISIONS.md](../development/DECISIONS.md) (key = canonical absolute project file path; moved or cloned projects initially have no inherited mappings).

Open: named personal preset sharing/override schema (not project layout precedence).

### Project layout persistence (owner direction, 2026-12-08)

- Use independently versioned, toolkit-neutral page files per [ADR-014](29-adr-014-modular-project-storage.md); stable IDs, independent order keys, dock topology, floating intent and explicitly shared view defaults are project configuration. Current page/tab, focus and transient navigation are local. Refer to separately defined dashboards by stable ID; do not duplicate their definitions.
- Restore the project layout on open or switch. Owner clarification 2026-12-09: normal desktop startup requires explicit project creation or opening, including recent projects. A root-only project has no pages or widgets; the user creates the first named page and adds widgets explicitly. On explicit creation, unambiguous supported hardware discovery may seed logical channels in the root manifest and save local assignments. Without an unambiguous result, creation stays empty; existing project manifests are not modified by discovery. No production standalone workspace fallback. Explicit demo/preview fixtures remain available for qualification. Do not silently override an existing project layout with local state.
- Persist on explicit project Save/Save As, with dirty-state tracking and save/discard/cancel on close/switch. Do not write during dragging or resizing; opening without edits is read-only. Save atomically, preserve unrelated TOML keys/comments, detect external edits, and refuse destructive writes to unsupported/malformed data. No implicit modification on monitor recovery.
- Physical monitor identity, DPI-specific absolute geometry, physical channel mappings, recent files, theme, credentials, capture data and active-operation grants are not shared. Reconcile floating windows to a visible display when a saved monitor is unavailable; preserve logical layout and unavailable plugin placeholders.
- Acceptance: round-trip a split/tab workspace with two independent Trace panels and floating windows; restore it in a second checkout and on Windows/Linux with different monitors; save project A without changing project B or unrelated project files; verify no-op saves, empty page directories, unknown panel types and unsupported schema versions. Never arm TX or execute scripts on restore. Implementation and native evidence are tracked by DEV-025/029/022.
