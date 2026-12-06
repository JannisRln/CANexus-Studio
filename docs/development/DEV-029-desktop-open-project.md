# DEV-029 — Desktop "Open project" (first increment)

Status: implemented on branch `feat/DEV-029-desktop-open-project`; not yet integrated. Requirement statuses in doc 18 are unchanged. Builds on [DEV-029 project loader](DEV-029-project-loader.md).

## Scope

The egui/Craft desktop (`canexus-studio`, `examples/craft-desktop`) gets a "Project" row in the top bar (after the recording toolbar): text field "Project file", button "Open project", and a status line with project name, project directory, diagnostic count and number of loaded project DBCs. A collapsible "Project details" lists diagnostics (severity, code, key path, message), per-file DBC import failures, and resolved resources with status.

## Design

- `src/project_ui.rs`: `ProjectUi` owns the path text and a background `ProjectJob` that calls `canexus_project::load` on its own thread; the UI only polls. A relative text path is made absolute against the process CWD at this UI boundary (the loader requires absolute locations). Path text is capped at 4096 bytes.
- On success the present `dbc` resources are handed to `SignalWorkspace::apply_project_dbcs`, which queues them and imports them one at a time through the existing `DbcLoadJob` (same limits, diagnostics and `MAX_DBC_FILES`). Failures of single files are collected in `project_notes` and shown; they do not stop the other files (REQ-PATH-012).
- DBCs that came from a project are tracked by identity. Opening another project removes exactly those and keeps manually loaded DBCs (including the demo DBC). A still-running import of the previous project is discarded by a generation counter. Opening the same file manually and via a project yields two entries (no de-duplication).
- A failed open (I/O error, malformed TOML, newer schema) shows the error only; the previously open project and its DBCs stay.
- Other resource kinds (`a2l`, `eds`, `diagnostics`, `scripts`, `elf`) and channels are listed or ignored, not applied. Resources that are missing are not loaded and appear in the loader diagnostics.
- Read-only: nothing is written into the project directory, and the project path is not persisted (neither in the project nor in app preferences).
- Accessible names: field "Project file" (label-linked), button "Open project"; existing control names are unchanged.

## Tests

`cargo test -p canexus-studio project_ui` (headless): one present plus one missing DBC (one loaded, one diagnostic, project dir holds only its own files); reopen replaces project DBCs and keeps a manual one; malformed and missing project files change no state; overlong path rejected. No panel was added, so no layout compat test.

`Cargo.lock` gains only the `canexus-project` entry under `canexus-studio`.
