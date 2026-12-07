# DEV-029 — Offline project ELF symbol explorer

Owner: `feat/DEV-029-elf-symbol-explorer`. Depends on PR #236 at `44ced2b` (all required CI green); this follow-up targets main for the existing CI triggers. Integrate #236 first, reconcile the branch against main, and verify the resulting merge candidate again. Do not merge this draft as a substitute for #236.

## Commands

```sh
canexus-cli project --help
canexus-cli project elf-list ./canexus.toml 0 --filter motor --limit 50 --offset 0
canexus-cli project elf-list ./canexus.toml 0 --table elf
canexus-cli project elf-resolve ./canexus.toml 0 motor --unit motor.c --root-scope --member speed
canexus-cli project elf-resolve ./canexus.toml 0 table --element 1,2
```

The ELF index is zero-based in the configured `[resources].elf` array. The same project-relative containment and load-time revision checks as #236 apply; no A2L, hardware, cache writes or generated files. The selected immutable snapshot uses the existing 256 MiB absolute budget and the respective bounded DWARF/ELF parser. The report verifies the bytes against the current scoped file before emitting output. This is snapshot evidence, not an atomic filesystem lock or ECU identity. The build ID is reported as hexadecimal or unavailable, never as proof of ECU compatibility.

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

All requirement statuses remain unchanged. Actual XCP capture worker integration still depends on #244; this is a read-only user-facing increment. No full hierarchical GUI explorer, build comparison, optional metadata-file configuration, A2L parser or physical calibration acceptance. No new dependencies. Local Rust tooling unavailable; exact-head hosted Windows/Linux checks required.
