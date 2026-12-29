# DEV-029 — Modular project persistence

A project needs only `canexus.toml`. Existing explicit resources keep their order and meaning. The optional discovery settings below replace the default directories for the listed kinds. Each list has 1–16 distinct project-relative directories. New files go to the first directory. Existing files, including renamed pages, stay in their original directory.

```toml
schema_version = 1
[project]
name = "Powertrain"

[discovery]
ecus = ["config/controllers", "supplier/controllers"]
pages = ["views"]
```

Omit `[discovery]` for the defaults. Each directory is scanned directly for regular lowercase `.toml` files. Paths use forward slashes and portable ASCII components. No recursion, linked directories, drive prefixes, parent traversal or Git internals. All resource expressions resolve against the manifest directory. Opening a project creates no files. The loader never runs scripts or activates a connection.

| Kind | Default directory | Contents |
| --- | --- | --- |
| pages | canexus/pages | [Named pages](DEV-029-modular-page-storage.md#page-as-a-folder-2026-12-28), one folder each |
| ecus | canexus/ecus | One logical ECU with optional `elf` and `a2l` resource expressions |
| symbols | canexus/symbols | An ECU and an `[aliases]` table mapping aliases to symbolic paths |
| metadata | canexus/metadata | An ECU and a `[metadata]` table with one subtable per symbolic path |
| calibration | canexus/calibration | An ECU and a `[values]` table of finite numbers or booleans |
| measurements | canexus/measurements | A [measurement list](../requirements/xcp-project-storage-contract.md#measurement-lists-2026-12-29-dev-dec-156): an ECU and a `[signals]` table with one line per variable |

## Examples

Save each block in its own file under the corresponding default directory. The non-page schema uses `schema_version = 1` and an `id` equal to the portable filename stem. The same naming rules apply as for pages. Within one scope, a kind and ID identify a single file across all roots.

```toml
# ecus/engine.toml
schema_version = 1
id = "engine"
elf = "build/engine.elf"
```

```toml
# symbols/speed.toml
schema_version = 1
id = "speed"
ecu = "engine"
[aliases]
rpm = "Controller.speed"
```

```toml
# metadata/units.toml
schema_version = 1
id = "units"
ecu = "engine"
[metadata."Controller.speed"]
unit = "rpm"
```

```toml
# calibration/idle.toml
schema_version = 1
id = "idle"
ecu = "engine"
[values]
"Controller.target" = 800
```

```toml
# measurements/slow.toml
schema_version = 1
id = "slow"
ecu = "engine"
[signals]
"Controller.speed" = true
```

Aliases and metadata can be partitioned freely. A given ECU and alias or ECU and metadata path can have only one owner. Missing builds and unresolved symbolic paths leave the saved configuration intact. The resource list resolves explicit entries first, then additional ECU artifact expressions in ECU ID order. Several ECUs can refer to the same artifact. No resolved addresses or generated inventories are written. Run `canexus-cli project check /path/to/canexus.toml` to validate the checkout.

## Editing and recovery

- `LoadedProject.objects` exposes the shared catalog. `ObjectEdit::shared` keeps the baseline bytes. Stage a complete TOML table, including compatible extension fields, or stage `None` to delete an object. `preview` validates the merged disk and draft state without writing. `discard` drops a single draft.
- `save` takes the existing project writer lock and rechecks discovery settings, file identity, references and merged contents. Independent changes merge by field. A conflicting creation, edit or deletion leaves the draft available. Reload and resolve overlapping changes explicitly. A clean save refreshes the catalog.
- Publication uses synced same-directory temporary files and no-clobber creation. Each successful operation advances only its own baseline. On error inspect `outcomes()` and `drafts()`, remedy the failure and retry. Atomicity is per file. An unrelated process can still race the final filesystem operation.
- `ObjectEdit::personal` takes an existing private configuration directory outside the checkout. The canonical project key scopes the user's page, dataset and profile directories. Personal and shared catalogs stay separate even after export. `personal_pages()` reuses page validation, ordering and publication. Dataset and profile export stages only the defined payload and identity in the shared editor. Save explicitly to publish. Page export publishes a validated layout and refuses opaque widget configurations requiring provider checks.
- Discovery is bounded to 8,192 entries, 1,024 objects and 16 MiB across non-page roots, with a 1 MiB per-file limit. Existing page count and byte limits apply across page roots. No Git executable is required at runtime.

## Evidence and boundaries

REQ-GIT-011–015 are exercised in `crates/canexus-project/tests/modular.rs` and the partial-publication unit test in `objects.rs`. The real Git fixture adds and edits six kinds in separate worktrees and merges the branches. Local and CI results belong in STATUS and the PR. DEV-025 owns native editing and conflict presentation. Offline storage grants no transmission or calibration authority. Provider-specific export validation and full calibration value semantics belong to their consuming modules.
