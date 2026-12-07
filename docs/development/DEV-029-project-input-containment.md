# DEV-029 — Project input containment

Status: In Progress, branch `feat/DEV-029-project-input-containment`. Owner: this implementation session. Base: `75ff46c2ca767c80f821e1921cc63b2ac62d8da0`. No requirement status promotion.

## Scope and policy

ADR-006, REQ-PATH-007/011/012 and REQ-PROJ-003/007: project-local input paths must not silently resolve to another checkout. The previous loader checked only lexical traversal and used metadata that followed links. This increment conservatively rejects all symbolic links and Windows reparse points below the selected project directory (including links with an internal target); no external-resource policy is introduced. Linked project configuration files are rejected too. Explicitly selected project directories are still resolved by existing CLI/desktop path handling.

- `canexus-project::ProjectInput` preserves project scope and checks every path component at discovery and before/after opening. Open returns a read-only regular-file handle; consumers must not reopen its display path.
- Linked paths have a distinct status and diagnostic; independent resources continue to load.
- CLI project check reports the error and returns 1 for a linked resource. Desktop queued project DBC jobs carry scoped inputs and import from the checked handle on the existing worker. Explicit manual DBC loading is unchanged.
- No new dependencies, no capture hot-path changes, no writes into ECU repositories.

## Limits

This portable safe-Rust inspection is not an atomic security boundary against a hostile concurrent filesystem writer, mount replacement or hard links. Race-resistant handle-relative access on both OSes remains a separate requirement increment, as do an explicit external-resource policy and later resource consumers. Do not expose this type as an unrestricted script/plugin capability. Requirement remains Proposed.

## Verification

Regression coverage: `canexus-project/tests/project_inputs.rs` (regular file, missing, directory, lexical escape, independent roots, Unix external/internal/dangling links and linked project configuration, directory symlink on Unix / actual junction on Windows, replacement after discovery); CLI linked-resource diagnostic and exit code; desktop worker rejects a link substituted after project load without dropping the other valid DBC.

Workspace Windows/Linux formatting, Clippy, build and tests are required on the exact PR head. Native GUI/hardware acceptance and main verification are separate. Local Rust tooling is unavailable in this session. Test evidence is pending; do not mark DEV-029 Done.
