# DEV-029/025 — Modular named page storage

Implementation PR: [#331](https://github.com/JannisRln/CANexus-Studio/pull/331). Owner correction: user-defined page file names, not generated UUIDs. No migration from inline prototype data. The root manifest remains mandatory; only explicit saves create the page directory.

| Requirement | Implementation | Evidence / limitation |
|---|---|---|
| REQ-GIT-001/004 | page_storage, lib, definition, parse | Independent files, root-only project, no inventory; Git addition fixture. |
| REQ-GIT-002 | workspace::valid_page_name; page_storage order_keys; desktop project_pages | Required unique named page stems, sparse order and deterministic tie-breaker; explicit name, collision, rename and reorder tests. Whole-page duplication not implemented. |
| REQ-GIT-003 | page_storage edit_page/patch_table | No-op bytes, scalar and existing widget field decoration; collection edits retain matching decorated tables. Mixed newline styles and arbitrary structural edits need additional evidence. |
| REQ-GIT-005 | page_storage read/decode/validate; workspace validation | Bounded discovery, no links under page directory, file name agreement, topology, global widget identities; additional limit/reparse tests needed. |
| REQ-GIT-006 | page_storage merge_stores/merge_value; project_ui/main | Independent page and field merges, conflict refusal, draft protection, retry; ambiguous order edits refused. External clean refresh on explicit save/reload; continuous clean-object refresh and conflict UX remain open. |
| REQ-GIT-007 | page_storage writer_lock/publish/save_with | Cooperating writer lock outside checkout, synced temporary file, no-clobber creation, prefix outcome and in-session retry. Injected failure and lock fixtures; process-interruption and filesystem durability qualification remain open. |
| REQ-GIT-008 | canexus-project tests/page_storage.rs | Real Git independent branch additions and staged diff; broader distinct-page edit/merge fixtures and exact-head Windows/Linux test runs required. No runtime Git dependency. |
| REQ-GIT-009 | project_navigation; workspace portable comparison | User-local active page and tab identity; remaining transient view/filter/zoom policy and native monitor evidence open. |
| REQ-GIT-010 | parse_definition | Reject obsolete inline prototype layout; never convert or delete on open. |

Local compiler/formatter unavailable. Earlier head ce13b950 Linux formatting, Clippy, build and tests succeeded. Subsequent code changes invalidate that evidence for the final head. Rustfmt corrections applied from CI output. Current PR is draft, no merge. DEV-025/029 stay In Progress.
