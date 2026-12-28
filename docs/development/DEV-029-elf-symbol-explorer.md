# DEV-029 — Offline project ELF symbol explorer

Owner: `feat/DEV-029-elf-symbol-explorer`. #236 is merged (`9bca0ab`); this branch is reconciled against main `8431085`, retaining only the five explorer-specific paths. #257 and #264 semantic comparison are integrated. Reverify the exact updated candidate before merge.

## Commands

```sh
canexus-cli project --help
canexus-cli project elf-list ./canexus.toml 0 --filter motor --limit 50 --offset 0
canexus-cli project elf-list ./canexus.toml 0 --table elf
canexus-cli project elf-info ./canexus.toml 0
canexus-cli project elf-resolve ./canexus.toml 0 motor --unit motor.c --root-scope --member speed
canexus-cli project elf-resolve ./canexus.toml 0 table --element 1,2
canexus-cli project elf-compare ./before/canexus.toml 0 ./after/canexus.toml 0 motor --root-scope --member speed
```

The ELF index is zero-based in the configured `[resources].elf` array. The same project-relative containment and load-time revision checks as #236 apply; no A2L, hardware, cache writes or generated files. The selected immutable snapshot uses the existing ordinary uncapped project resource policy and the respective checked DWARF/ELF parser. The report verifies the bytes against the current scoped file before emitting output. This is snapshot evidence, not an atomic filesystem lock or ECU identity. The build ID is reported as hexadecimal or unavailable, never as proof of ECU compatibility.

- DWARF listing returns named variables in DIE order, including duplicates and unavailable locations. It shows CU/scope, artifact-local DIE offset, raw location/type/size facts and declaration state. ELF symbol listing is separately selected, works without DWARF, and explicitly reports absent type information. No silent fallback after a parser error. Names are losslessly escaped; long scope display is explicitly omitted, not truncated to another selector.
- Case-sensitive substring matching operates on raw name bytes. Pagination counts all matched entries but formats only up to 1000 rows (default 100). Each command parses once and streams the report without accumulating all formatted rows. The offset is artifact-local and not a persistent identity. No performance qualification is claimed for repeated CLI invocations.
- Exact resolution uses the existing logical selector and structural rules (qualified CU and named scope, ordered member/array steps). An omitted scope matches any; `--root-scope` selects the empty named scope. Missing, ambiguous, unsupported and invalid selectors are explicit errors. Addresses are ELF byte-address candidates, never validated XCP addresses. No implicit pointer dereference, no TX or physical permission.
- Exit 0: report emitted (including zero matches); 1: resource/catalog/resolution failure; 2: usage, project load or output failure. Help is available through `project --help` without editing the shared CLI entry point currently owned by other PRs.

## Traceability

| Requirement | Implementation | Evidence |
|---|---|---|
| REQ-ELF-001 | Explicit DWARF and ELF table inspection; missing DWARF reported | Stripped ELF fixture and malformed artifact rejection |
| REQ-ELF-002 | Bounded filtered listing with scope/type/location facts | Paging, duplicate and dynamic variable fixture |
| REQ-ELF-003/005 | Direct logical selector, no persisted build addresses | Two independent project copies, missing/ambiguous failure |
| REQ-XCP-ELF-004/007/009 | Offline exact member/array resolution through checked layout code; no pointer traversal | Member and packed-array resolution, bounds, CU/scope disambiguation and unavailable location regressions; existing Core pointer tests |
| REQ-PATH-003/007/012 | Scoped ELF snapshot, no external fallback | Independent worktree and Unix link rejection |
| REQ-UX-011 | CLI only, no GUI or capture thread I/O | No native GUI claim |

All requirement statuses remain unchanged. Actual XCP capture worker integration still depends on #244; this is a read-only user-facing increment. No full hierarchical GUI explorer, full catalog comparison, optional metadata-file configuration, A2L parser or physical calibration acceptance. No new dependencies. Local Rust tooling unavailable; exact-head hosted Windows/Linux checks required.

## Offline semantic comparison

`elf-compare <BEFORE_PROJECT> <BEFORE_INDEX> <AFTER_PROJECT> <AFTER_INDEX> <ROOT>` accepts the same selector options as `elf-resolve`. The two project paths and indices are independent, including different worktrees or two resources in one project. It calls the merged semantic comparison API (#257/#264) and emits both build identities, resolved address candidates, relative offsets, size/type facts or typed resolution errors, and the outcome. Both snapshots are verified before any report is emitted; there is no atomic two-file filesystem transaction. Each ELF uses immutable snapshot storage and a checked parser catalog; the ordinary workflow no longer imposes a fixed byte ceiling. Actual memory requirements depend on the input. No hidden build lookup, hardware access, or file writes.

Exit 0 means unchanged supported facts or address-only relocation. Exit 1 means a known type/layout/context change, unresolved or indeterminate comparison, or resource/catalog failure; inspect the outcome for the distinction. Exit 2 means invalid usage, project load or output failure. A successful comparison report is not ECU compatibility evidence. Scope remains selected symbols, not a complete catalog diff. Three new CLI regressions cover independent worktrees, same-project indices, changes, ambiguity, one-sided resolution, malformed second input and usage errors. REQ-ELF-008 remains partially covered.
