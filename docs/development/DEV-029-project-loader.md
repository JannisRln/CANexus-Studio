# DEV-029 — Portable project loader (first increment)

Status: implemented on branch `feat/DEV-029-project-loader`; not yet integrated. Requirement statuses in doc 18 are unchanged (all remain Proposed). Builds on [DEV-029 project-relative paths](DEV-029-project-relative-paths.md).

## Scope

New crate `crates/canexus-project` (headless, no GUI types) loads `canexus.toml` schema v1 per DEV-DEC-015: `schema_version = 1`, `[project] name`, `[resources]` (`dbc`, `a2l`, `eds`, `diagnostics`, `scripts`, `elf`) and `[channels.<name>]` (`type`, `bitrate`, optional `data_bitrate`). `canexus-core` stays dependency-free; the loader reuses `ProjectPathContext::resolve_literal` and adds only expression handling.

Not in this increment: local channel-to-adapter mappings, resource revision tracking, `ExternalInput`/`UserOutput` classes, other `${...}` variables, symlink checks, a `canexus-cli project check` subcommand (follow-up).

## Design

- `ProjectDefinition`: portable schema, resource expressions kept exactly as written; never holds absolute paths. `ProjectInstance`: absolute project file plus `ProjectPathContext`. `load(path)` requires an absolute path (a relative one is `LoadError::InvalidLocation`; callers convert explicitly at their boundary).
- Hard failures (`LoadError`): invalid location, I/O, file over 1 MiB, non-UTF-8, TOML syntax (1-based line/column), `schema_version` newer than 1 (refused, nothing is rewritten), structurally invalid document (missing or mistyped `schema_version`, `[project]`, `name`, resource arrays, too many entries). Schema 1 is the oldest version, so in-memory migration has no steps yet; `schema_version < 1` is invalid.
- Diagnostics (`Diagnostic { severity, code, key_path, message }`): unknown keys (warning, key path), unknown/malformed variables, invalid path, escape, missing / not-a-file / unreadable resource, unsupported channel type, bad bitrate or channel value (errors). Failing resources and channels are skipped individually.
- Expressions: only a leading `${workspaceFolder}/` is supported (REQ-PATH-002); every other `${name}` is `UnknownVariable { name }`; unterminated or misplaced expressions are `MalformedExpression`. `${projectDir}` and other ADR-006 variables are intentionally not accepted yet (DEV-DEC-015 limits the variable set).
- Channel ranges (conservative, proposed): nominal 10000..=1000000 bit/s; `data_bitrate` only for `canfd`, 10000..=12000000 and not below `bitrate`. Channel names: 1-64 ASCII letters, digits, `_`, `-`. Invalid channels are dropped from the in-memory definition, as are unknown keys and skipped resource entries. `to_toml_string` therefore writes only the validated model; `LoadedProject::can_save_without_dropping_data()` is false whenever anything was dropped, and callers must not overwrite a loaded file unless it is true (verbatim retention of unknown content is a follow-up).
- Resource entries (non-string, over 1024 bytes, beyond 256 per kind, or a non-array kind) are per-entry `InvalidValue` diagnostics and skipped (REQ-PATH-012), not load failures.
- `load_str(project_file, text)` shares the same path for unsaved buffers; `load` checks for a regular file first. `ProjectDefinition` is `#[non_exhaustive]`; use `ProjectDefinition::new`.
- Bounds: 256 entries per resource kind, 32 channels, 1024 bytes per path, 256 bytes name.
- Read-only: only `File::open`/`metadata`; no CWD, no Git, no writes.

## Dependency choice

`toml` 1.x with `default-features = false, features = ["parse", "serde", "std"]` (serde is needed for `toml::Table`/`Value`; no derive and no `display` feature). The document is walked as a generic table so unknown keys can be reported with key paths, which `serde(deny_unknown_fields)` cannot do. `toml_edit` was not needed: the schema is small, so `ProjectDefinition::to_toml_string` writes a fixed canonical layout itself (deterministic order, LF, escaped strings), which is simpler than preserving arbitrary user formatting. Consequence: serialization is byte-identical only for serializer-written files, which is what REQ-PATH-010 is tested against here; hand-formatted files are not preserved (comments are lost) — a format-preserving save would need `toml_edit` later. `Cargo.lock` gains `toml`, `toml_writer`, `serde_spanned` and `toml_parser` moves 1.1.6 to 1.1.7 (transitive).

## Traceability

| ID | Implementation | Tests (`crates/canexus-project/tests/loader.rs`) |
|---|---|---|
| REQ-PATH-001 | `ProjectInstance::new`, `expression::resolve`; relative locations rejected | `relative_project_location_is_rejected_not_completed_from_cwd`, `copy_to_b_resolves_only_within_b`, `relocation_keeps_the_definition_and_rebases_paths` |
| REQ-PATH-002 | `expression.rs` leading `${workspaceFolder}/` | `loads_the_adr_example_cleanly`, `unknown_and_misplaced_variables_*` |
| REQ-PATH-003 | one `ProjectInstance` per load, no shared state | `simultaneously_open_projects_are_independent`, `copy_to_b_*` |
| REQ-PATH-004 | no Git use anywhere | all tests run in plain tempdirs without `.git` |
| REQ-PATH-005 | `ProjectDefinition` holds expressions only; `to_toml_string` | `serialization_is_deterministic_portable_*` |
| REQ-PATH-006 | `DiagnosticCode::UnknownVariable`/`MalformedExpression` with key path | `unknown_and_misplaced_variables_*` |
| REQ-PATH-007 | lexical escape check (`EscapesProject`); symlinks NOT checked here | `traversal_escape_fails_only_that_resource` |
| REQ-PATH-010 | canonical serializer | `serialization_is_deterministic_*`, `serializer_escapes_*`, `loading_writes_nothing_*` |
| REQ-PATH-011 | `/`-only literals, drive/UNC/backslash/device names rejected identically on all hosts | `rooted_drive_and_backslash_paths_are_invalid_on_every_host` (host-independent; Windows CI run still pending) |
| REQ-PATH-012 | per-resource resolution loop | `missing_resource_*`, `traversal_escape_*`, `directory_in_place_of_file_is_reported` |
| REQ-PATH-008/009 | not implemented (original expression is retained in `ResolvedResource` for later UI) | none |

Other tests: unknown keys, newer schema, structural errors, oversize, non-UTF-8, malformed TOML line/column, BOM, per-channel validation. Doc 18 scenarios 1, 2, 3 (partial: the process CWD is not changed in tests since they run in parallel; tests assert that relative locations are rejected and that results depend only on the project directory), 4, 5, 6, 7 and 8 (lexical part) are covered; 9 needs a Windows CI run; 10 and 11 belong to later increments.

## CLI: `canexus-cli project check <path>`

Loads one `canexus.toml` and reports on stdout: one line per diagnostic (`severity code key_path: message`, sorted by key path, code and message), then one line per resolved resource (`kind expression -> absolute path [present|missing|not-a-file|unreadable]`), then a `summary:` line. Exit codes: 0 no Error diagnostics (warnings allowed), 1 Error diagnostics present (a missing resource is an Error in the loader), 2 load failure (I/O, syntax with line/column, schema) or usage error; stderr carries usage and load errors. The path argument may be relative: the CLI joins it with its current directory and canonicalizes the parent directory of the final component (OS-correct `..` and symlinked directories; the Windows `\\?\` prefix is stripped only for drive-letter paths), keeping the file name as typed so a symlinked project file is not followed. A nonexistent parent is a load error (exit 2). A closed stdout pipe is also exit 2. This is the only use of the process working directory; it completes the user's argument, and project resources are still resolved against the project file only. `--json` is not implemented. Tests: `crates/canexus-cli/tests/project_check.rs`.

Since 2026-12-29 (REQ-GIT-016, REQ-GIT-022):

- `personal-file-in-git` is an Error for each file below `canexus/local` in the index of Git. It can only get there with `git add --force`, and everybody who pulls would get this personal view. The check asks an installed Git (`ls-files`, read-only). Without Git, or outside a repository, nothing is reported.
- `--strict` after the path returns 1 for a warning, too, such as a page whose widgets lost their neighbour in a merge.

Example for `.git/hooks/pre-commit` or a CI step:

```sh
#!/bin/sh
exec canexus-cli project check canexus.toml
```

## CLI: `canexus-cli project merge` (2026-12-29)

REQ-GIT-022; DEV-DEC-169. An optional merge driver for Git with the merge rules of the application. Set it up once per clone, in the project folder:

```sh
canexus-cli project merge --setup canexus.toml
```

This sets `merge.canexus.driver` in the configuration of the clone, with the path of this program, and adds the project files to `.gitattributes` beside the project file. Commit `.gitattributes`. A clone without the setup ignores it and merges line by line as before. Repeat the command if the program moves. To undo it: `git config --remove-section merge.canexus`.

For a file that both sides changed:

1. What Git merges line by line stays as it is, if the result is valid TOML.
2. Otherwise the values are merged. Comments and order come from the own side.
3. A value that both sides changed differently is marked like any Git conflict, but only that value: everything else is already merged. The names of these values go to the error output.
4. If a comment would be lost, a version is not valid, or both sides added the file, Git's own marks stay.

If the driver itself fails, it returns 129 and Git stops the merge.

What it changes: `merge-file` of Git against the driver, 200 pairs of changes to different entries of a list with 12 entries, fixed seed (`different_entries_of_a_list_always_merge`):

| Two people | Conflicts without the driver | With it |
|---|---|---|
| each change another entry | 16 % | 0 % |
| each add an entry | 6.5 % | 0 % |

It does **not** help with the layout of pages. Of 400 pairs of layout changes, 61 conflicted, and 14 of 400 where one person changed the layout and the other renamed a widget. The driver solved none of these 75, because all of them were real contradictions: a widget deleted on one side and changed on the other, or placed by both.

Tests: `crates/canexus-cli/tests/project_merge.rs` with real repositories.
