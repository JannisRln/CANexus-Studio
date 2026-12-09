# DEV-025/029 — Project-first desktop startup

Owner direction, 2026-12-09. Normal startup is a project chooser, not an analyzer demo. New project creates only `canexus.toml` in the selected folder with a validated name, atomically and without overwrite. Existing or stale page data is not implicitly adopted by New. Explicit Open may select a manifest or its directory. The folder picker scans on a worker and bounds enumeration. Recent projects are local, bounded, and updated only after successful opening; corrupt local state is not overwritten. No automatic open or measurement.

Root-only projects show no page tabs or widgets. The validated workspace model requires a page, so the desktop uses a private empty sentinel until the first explicit user-named page replaces it. The sentinel never persists or queues navigation. Existing page files restore unchanged. Closing returns to the chooser. Normal mode blocks project switching during capture/recording/replay and blocks measurement during project operations; changed layouts offer save/discard.

| Requirement | Implementation | Evidence planned |
|---|---|---|
| REQ-UX-018, REQ-UX-001/002/006/007 | `project_start.rs`, `project_ui.rs`, desktop startup gate | Root-only creation, no-clobber, local recent bounds and picker unit tests; native X11 creation/recent restart test |
| REQ-UX-015/016, REQ-PROJ-011, REQ-GIT-002 | `project_pages.rs`, first-page sentinel and explicit creation | Blank workspace, explicit first page and Trace, discard regression; existing multi-page renderer fixture |
| REQ-PROJ-004/005/006, REQ-GIT-004/009 | Local recent JSON, root-only creation | File-system regression fixtures; existing ECU files unchanged |
| REQ-UX-017 | Capture/session gate and project identity reset | Startup command guard; existing demo/native capture acceptance retained with explicit `--demo-workspace` |

Legacy standalone demo qualification is explicit via `--demo-workspace`; smoke and preview flags retain their purposes. The folder picker is toolkit-native in-app, not an OS file dialog. Local Rust compiler/formatter unavailable in this session; native tests, CI and exact-head verification are pending. DEV-025/029 remain In Progress.
