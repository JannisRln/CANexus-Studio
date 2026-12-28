# ADR-014 — Modular Git-friendly project storage

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Date:** 2026-12-09 · **Status:** Accepted owner direction for independently discovered pages and direct prototype cutover; detailed design and verification requirements proposed.

## Decision

Keep one mandatory root `canexus.toml` and store each shared workspace page in its own automatically discovered file. No central include list or page inventory. This supersedes the storage clauses of DEV-DEC-025/026 and ADR-013 only; retain their toolkit-neutral model, explicit save, worktree isolation, local hardware mapping and safety rules.

**No migration, converter, dual-write, backward compatibility or automatic import of old prototype configurations is required.** Owners can discard and recreate obsolete files. Diagnose an unsupported old format; do not automatically delete or overwrite existing files or ECU resources.

## Proposed concrete layout

```text
ECU/
  canexus.toml
  canexus/
    pages/
      engine-analysis/
        page.toml
        trace-5149205b.toml
      diagnostics/
        page.toml
    measurement/
      channels/
      triggers/
      recording/
    plugins/
  src/
  config/network.dbc
```

- Only the root file is mandatory. Create typed directories only on explicit save or, since 2026-12-22 (DEV-DEC-075), as empty standard folders when the user creates a project; existing ECU files stay where they are. Discover the folders directly in `canexus/pages/` and their regular TOML files, without deeper recursion or includes (owner change 2026-12-28, [ADR-015](30-adr-015-versionable-projects.md); before that, a page was one file). Ignore unrelated extensions and temporary files. Bound directory entries, file bytes, aggregate bytes and object counts. Reject link/reparse escapes; resolve paths relative to the root manifest, never fragment directory or process CWD.
- Each page owns a **required user-defined unique folder name** (owner correction 2026-12-09, a folder since 2026-12-28), a separate optional display title, schema version, optional order key, widget instances, dock tree and floating intent. Use the user-chosen portable file stem as the stable page ID; never generate UUIDs or counters for pages. The stem is 1–64 lowercase ASCII letters, digits, hyphens or underscores, starts with a letter, excludes Windows device names, and must match the filename. Reject duplicates without auto-renaming or overwriting. Changing the optional display title never renames the file. An explicit page-file rename changes the technical identity and file name, preserves the page's widgets and formatting, and publishes the new file without clobbering before deleting the old file. The current page selection follows the rename. Page duplication must request a new explicit name and allocate fresh widget IDs/remap internal references; new widget IDs may use UUIDs.
- Sort by per-page order key and page-name tie-breaker independent of filesystem enumeration; omitted keys sort after explicit ones. Reorder only the moved page when possible; no silent global renumbering. No global counter, timestamp or redundant inventory.
- Use stable keys for unordered collections, preserve meaningful ordering (dock tabs, resource precedence, sequences). Newly generated content has deterministic ordering and LF on Windows/Linux. Existing files use field-level edits retaining formatting, comments, line endings and unrelated unknown data; refuse unsafe edits.
- Extend independent ownership to channels, triggers, recording profiles and plugin settings where appropriate; exact non-page schemas remain open. Singleton shared settings may remain in the manifest. No duplicate authoritative definitions or last-writer-wins. PR #325 channel-level edits are complementary. Never discover and execute arbitrary scripts/plugins.
- References use typed stable IDs. Validate cross-file references, duplicate identities, dock topology and schema versions. Missing providers retain opaque data or refuse edits safely. Keep current page/tab, scroll, focus, transient zoom/filter, monitor placement, hardware mapping, credentials and runtime data local; explicitly shared view defaults remain portable.

## Save and conflict contract

Retain baseline bytes and typed model per file. Track dirty objects, save only changed fields/files, and skip no-op writes. Detect external add/change/delete, including branch checkout. Refresh clean objects and preserve dirty drafts. Three-way comparison of baseline, draft and current disk state may combine only provably independent fields, followed by full validation; overlapping changes, delete-versus-edit and ambiguous order require explicit resolution. No runtime Git dependency.

Validate the candidate graph before publishing. Use synced same-directory temporary files, optimistic baseline checks, atomic per-file replacement and no-clobber creation. Coordinate cooperating writers with a lock outside the checkout; no claim of protection against uncooperative external writers racing rename. Multi-file edits need preflight, deterministic write order and explicit per-file outcomes; filesystem rename does not give atomic multi-file transactions. On partial failure preserve drafts and report completed writes with retry/reload/recovery; never blindly roll back a colleague's changes. Ordinary page creation/editing should affect one file. No implicit writes on open, navigation, external refresh or monitor recovery.

## Requirements (accepted detail, owner review 2026-12-16)

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-GIT-001 | P0 | Accepted | Automatically discover independently stored pages; adding a page or a widget changes only its new files. Owner change 2026-12-28 ([ADR-015](30-adr-015-versionable-projects.md)): a page is a folder with one file per widget. |
| REQ-GIT-002 | P0 | Accepted | Required unique user-defined stable page names (no generated UUIDs), independent widget IDs and deterministic order; additions, renames and reorders do not rewrite unrelated objects. A widget file is named after kind and ID and keeps its name ([ADR-015](30-adr-015-versionable-projects.md)). |
| REQ-GIT-003 | P0 | Accepted | Minimal format-preserving field edits; no-op byte identity and deterministic generated text across platforms. |
| REQ-GIT-004 | P0 | Accepted | One authoritative location per object; no global counters, timestamps, absolute checkout paths or redundant inventories. |
| REQ-GIT-005 | P0 | Accepted | Bounded safe discovery and typed cross-file validation; reject duplicates, unsupported schemas and dangling references without destructive writes. |
| REQ-GIT-006 | P0 | Accepted | Detect external changes; protect dirty drafts; merge independent fields only and surface unresolved conflicts. |
| REQ-GIT-007 | P0 | Accepted | Atomic scoped writes, no-clobber creation, honest partial-failure reporting and recovery. |
| REQ-GIT-008 | P0 | Accepted | Real Git diff and three-way merge regression tests on Windows/Linux; application runs without Git. |
| REQ-GIT-009 | P0 | Accepted | Keep transient interaction, physical mapping, credentials and runtime state local; shared defaults explicit. Owner change 2026-12-28: the personal view of a page is stored in the checkout, ignored by Git ([ADR-015](30-adr-015-versionable-projects.md)). |
| REQ-GIT-010 | P0 | Accepted | Direct prototype cutover without migration; unsupported old layouts diagnosed, never silently converted or deleted. |

## Acceptance

1. Add different pages in two Git branches from the same root-only project. Each branch changes one new file; merge cleanly and discover both without editing the manifest.
2. Edit distinct pages and merge cleanly. Change one widget/filter field and assert only intended text changes, comments retained. Open/close and no-op save leave Git clean.
3. Equal order keys sort identically on Windows/Linux; display-title edits preserve file identity; an explicit file rename preserves widget identity, page order, and comments and removes the old file only after the new one is published. Duplicate page requires a new user-defined file name and allocates fresh widget IDs. Reject invalid and duplicate names before writing.
4. External independent field edit merges after validation; conflicting edit or dirty-file deletion preserves draft and reports conflict. External additions refresh without writes.
5. Reject duplicate IDs, filename mismatch, malformed/oversized data, dangling references, unsupported schema and symlink/reparse escape. Missing provider data remains recoverable. No implicit script execution, connect, TX or ECU write.
6. Separate worktrees and a checkout without Git metadata resolve only their own resources. Local navigation/monitor changes leave Git clean.
7. Inject write failure, process interruption and concurrent creation: no corrupted published file, no clobber, honest per-file outcomes and recoverable drafts.
8. Obsolete inline prototype layout is diagnosed without conversion or automatic deletion. Explicitly create a fresh modular project and verify normal operation.

## Delivery

DEV-029 owns storage/discovery, validation, concurrency and headless tests. DEV-025 owns native page operations, explicit save/conflict UX and local state; DEV-022 owns floating recovery. DEV-019 uses the same typed edit API for AI authoring. Existing tasks remain open until tests and native acceptance pass. No Rust implementation is delivered by this ADR.

## Owner extension — modular XCP and project resources (2026-12-15)

[REQ-GIT-011–015](xcp-workspace.md) are accepted: convention-based optional discovery with configurable multiple roots per type, independent ECU/dataset/profile files and freely partitioned symbol/metadata groups, shared/personal storage and real parallel Git merge qualification. The sole mandatory root manifest, page filename IDs, explicit saves, isolation and conflict semantics above remain. Where ADR-007 previously used explicit references, discovered objects do not require per-object include entries; explicit resource references remain supported with duplicate-authority validation. Exact schemas and default paths are implementation details; recommended example: canexus/{ecus,symbols,metadata,pages,calibration,measurements,scripts,tests}. Existing script/test policy governs discovery, never execution on load.

## Detailed discovery and storage contract (2026-12-15)

See [XCP and shared resource storage contract](xcp-project-storage-contract.md) for standard paths, array-of-roots replacement, stable IDs, scope/authority, root-only project, per-object persistence, explicit extraction/publish and conflict handling. Baseline syntax aligned with DEV-029 #456 candidate; provider-specific schema/validation and script/test discovery extension remain coordinated work. No new store or implicit migration.
