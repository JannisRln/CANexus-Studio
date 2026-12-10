# DEV-029 — Measurement channel overview and undo history

Status: partial implementation on a branch stacked on #346 (base f1b7703d).
Coordination: #346 conversation. No catalog, workspace, runtime or schema edits.

- The overview projects the existing portable channel draft and saved local
  assignment resolution. A saved mapping is not evidence of device presence,
  active acquisition, or TX readiness. New channels and changed CAN/FD types
  require saving before resolving assignments.
- Selecting a logical channel narrows the existing portable properties editor.
  Selection is transient, view-local and scoped to the open project generation.
  The existing mapping editor remains available for actual reassignment.
- Undo/redo is shared by all views, bounded to 32 draft snapshots, and records
  changes per render pass, not per pointer gesture. New edits invalidate redo.
  Successful saves, discard, open and close reset the history. No mapping-store
  writes or runtime commands are introduced; existing edit restrictions apply.
- The existing validator and explicit save worker remain authoritative.

| Requirement | Evidence | Status |
| --- | --- | --- |
| REQ-PROJ-012, REQ-HAL-008 | Actual draft/assignment projection, existing mapping editor | Partial; native interaction pending |
| REQ-MEAS-010/019 | Existing edit lock and physical-start draft gate retained; shared-draft regression inherited from #346 | Partial; CI/native pending |
| ADR-013, REQ-UX-015/016/017/018 | View-local selection, project-wide history, no new session | Partial; stacked integration pending |

New unit test covers no-op recording, undo/redo, branching history and bound.
No local checkout or Rust toolchain is available; formatting, Clippy, build,
tests and native acceptance require CI and/or native execution. No requirement
or task status is promoted. The overview is not a general executable graph:
typed routes, component CRUD, active snapshots, TX readiness, resource recovery,
persistent canvas layout, multi-selection and full keyboard/HiDPI/theme checks
remain open. Coordinate these with the engine, plugin, generator and workspace
owners; do not infer missing runtime contracts from a visual connection.
