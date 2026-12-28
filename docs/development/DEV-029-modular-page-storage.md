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

## Text form for version control (2026-12-28)

REQ-GIT-003, REQ-GIT-006 and REQ-GIT-008; DEV-DEC-127.

- **Widget settings:** the JSON configuration of a widget is a multi-line literal string. One setting is one line, one entry of a list of objects is one line, a list of plain values is one line. Field order and spelling of numbers are not changed. `widget_payload::encode` is the only writer; widgets must not call `serde_json::to_string` for a page. A text that a literal string cannot hold is written with escapes.
- **Signals of a plot or value display:** the display settings of a signal are part of its line (`"display": {...}`). An index into the list is not saved, because a merge that removes another line would move the settings to another signal.
- **Lists in `canexus.toml`:** a changed `dbc` or `scripts` list has one entry per line. Comments stay with their entry. An unchanged list keeps its form.
- **Dock nodes (DEV-DEC-128):** a node keeps its name in the file for as long as the page has a similar node: a group with common widgets, or a split with common widgets on both sides. A new node is named after a widget (`tabs-<widget>`, `split-<widget>`). The desktop still numbers its nodes on every capture; `page_order::arrange` assigns the saved names. A numbered file (`node-3`) gets the new names with the next change of its dock tree, not when a splitter is moved.
- **Order (DEV-DEC-128):** new widgets, dock nodes, channels, DBC library entries, scripts, DAQ rates, metadata entries and calibration values are inserted before the first greater name instead of at the end. Existing entries are not sorted again. The DBC list of a channel is a priority and dock tabs have a visible order; both stay as they are.
- **Line endings:** page files, object files and `canexus.toml` keep uniform Windows line endings.
- **Two sessions on one checkout:** independent settings of one widget are combined. The same setting, or two changes of one list, is refused with the name of the setting.
- An existing one-line configuration opens as before and changes its form when a setting of this widget is saved. A plot saved with the former `binding_display` list is shown as unavailable and is not converted (DEV-DEC-041).

What Git still asks about: entries both sides add at the same place, such as two neighbouring channels or two signals at the end of a list. Keeping both sides is valid for lists that already had one entry per line. About half of the concurrent layout changes on one page still conflict:

| Two random changes of one page (600 pairs, real storage routines and `git merge`) | Conflicts before | Conflicts now |
|---|---|---|
| each docks a widget | 100 % | 49 % |
| each docks, moves or removes a widget | 71 % | 47 % |
| one changes the layout, one moves a splitter | 26 % | 26 % |

1 to 2 % of the pairs of the second row merge without a conflict into a page that does not open, before and now.

Tests: `canexus-project/tests/version_control.rs` with real Git merges, `widget_payload.rs`, `page_order.rs`, `objects.rs`, `plot.rs`, `project_navigation.rs`.
