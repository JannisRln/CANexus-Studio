# DEV-029/025 — Modular named page storage

Implementation PR: [#331](https://github.com/JannisRln/CANexus-Studio/pull/331). Owner correction: user-defined page file names, not generated UUIDs. No migration from inline prototype data. The root manifest remains mandatory; only explicit saves create the page directory.

| Requirement | Implementation | Evidence / limitation |
|---|---|---|
| REQ-GIT-001/004 | page_storage, lib, definition, parse | Independent files, root-only project, no inventory; Git addition fixture. |
| REQ-GIT-002 | workspace::valid_page_name; page_storage order_keys; desktop project_pages | Required unique named page stems, sparse order and deterministic tie-breaker; explicit name, collision, rename and reorder tests. Whole-page duplication not implemented. |
| REQ-GIT-003 | page_storage edit_file/patch_table | No-op bytes, scalar and existing widget field decoration; collection edits retain matching decorated tables. Mixed newline styles and arbitrary structural edits need additional evidence. |
| REQ-GIT-005 | page_storage read/decode/validate; workspace validation | Bounded discovery, no links under page directory, folder name, places, global widget identities; additional limit/reparse tests needed. |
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
- **Dock nodes:** no longer stored, see [Page as a folder](#page-as-a-folder-2026-12-28).
- **Order (DEV-DEC-128):** new channels, DBC library entries, scripts, DAQ rates, metadata entries and calibration values are inserted before the first greater name instead of at the end. Existing entries are not sorted again. The DBC list of a channel is a priority and dock tabs have a visible order; both stay as they are.
- **Line endings:** page files, object files and `canexus.toml` keep uniform Windows line endings.
- **Two sessions on one checkout:** independent settings of one widget are combined. The same setting, or two changes of one list, is refused with the name of the setting.
- An existing one-line configuration opens as before and changes its form when a setting of this widget is saved. A plot saved with the former `binding_display` list is shown as unavailable and is not converted (DEV-DEC-041).

What Git still asks about: entries both sides add at the same place, such as two neighbouring channels or two signals at the end of a list. Keeping both sides is valid for lists that already had one entry per line.

Tests: `canexus-project/tests/version_control.rs` with real Git merges, `widget_payload.rs`, `objects.rs`, `plot.rs`, `project_navigation.rs`.

## Page as a folder (2026-12-28)

[ADR-015](../requirements/30-adr-015-versionable-projects.md), stage 3; REQ-GIT-001, REQ-GIT-002, REQ-GIT-017, REQ-GIT-021, DEV-DEC-130.

```text
canexus/pages/engine/
  page.toml               schema_version, name, order, floating
  trace-5149205b.toml     one widget with its settings and its place
```

```toml
schema_version = 1
id = "5149205b-6f90-42a8-b11a-d4ca7ebfca1a"
type = "builtin.trace"
title = "Trace"
configuration_version = 1
configuration = '''…'''

[place]                   # absent for the first widget
beside = "0b7f4d2e-…"
side = "right"            # left, right, top, bottom or tab
share = 280               # thousandths of the first side
order = 1000              # several widgets at one neighbour, outermost first
window = [640, 400]       # a window of its own instead of a side
minimized = true
```

- The name of the folder is the page. The name of a widget file is made once from kind and ID; its content counts, so a file renamed by hand is accepted.
- Docking, hiding or resizing a widget writes the file of this widget. If others were arranged around it, their files follow only where their neighbour does not fit any more.
- Saving writes new files first and deletes last, `page.toml` of a new page first. After an interruption the page still opens, and the next save finishes it.

Any combination of valid files opens. What does not fit together is shown as a problem of the project, and no file is deleted for it:

| Files | Shown |
|---|---|
| Neighbour is missing, second first widget, circle | Widget beside the first one |
| Too many levels of splits | Widgets as tabs |
| Same widget on two pages or twice on one | The first one; the other file stays until the widget is deleted |
| `page.toml` is missing | Page with the name of its folder |
| TOML file directly in `canexus/pages`, such as a page of an earlier version | Not used |
| Folder name that is no page name, or a page in two page directories | Not used |
| More than 32 pages or 256 widgets | The first ones; saving is refused until some are deleted |

A file that is damaged by itself, such as one with conflict markers, still stops the project from opening and is named in the message.

Pages of an earlier version are not converted (DEV-DEC-041). The bundled demo project is version 11.

Tests: `page_storage_tests.rs` (200 random layouts saved and opened, 300 random mixtures of file versions, limits, interruptions, conflict limits with real Git merges), `tests/version_control.rs`, `tests/page_storage.rs`.

## Adaptation to the room (2026-12-28)

[ADR-015](../requirements/30-adr-015-versionable-projects.md), stage 4; REQ-GIT-019, DEV-DEC-131. Implemented in Studio `area_fit.rs`, used by `craft_next_host.rs` for the main window, further page windows and floating groups.

**Room.** A page needs the sum of what its widgets need: each kind states characters and lines (`Builtin::least` in `project_pages.rs`), a line is a table row of the chosen density. Larger text, a denser page and a smaller window are therefore the same case.

**Adapting.**

1. A divider stops where one side would get less than its widgets need.
2. If the sides do not fit beside each other, one of them becomes tabs of the neighbour it touches. Of all folds that help, the one that hides the least area is taken, and again until the page fits.
3. The larger of both is in front. A tab the user selects stays in front until the program ends; a widget that is added or opened by a command comes to the front.
4. With enough room the page is shown exactly as stored.

**What a change in the adapted view means.** The stored layout stays complete in memory; the shown one is derived from it. After each change the folds are undone in reverse order:

| Action in the adapted view | Result in the full layout |
|---|---|
| Select another tab | none |
| Move a divider | the same divider |
| Drag a folded tab out | the widget stays where it was dropped |
| Drop a widget on the group | it joins the widget that stayed at its place |

**Text size.** `View > Text size`, the application settings, and Ctrl with `+`, `-` and `0` offer 90 to 200 %. It scales text and controls and is kept with the other appearance settings of the user, not in the project.

**Tests.** 2000 random pages in five window sizes: every group has room, or only one is left; undoing gives the stored layout exactly. 2000 random moves in an adapted view lose no widget. The X11 workflow of CI enlarges the text and shrinks the window, saves, returns, and compares the project files and the personal view. Time to adapt in a debug build, worst of 20: 0.2 ms for 12 widgets, 21 ms for 64, 246 ms for the limit of 256; it runs only when the page, the window or the text size changes.

**Not covered.** Widgets with wide toolbars still cut off their content below the size they need for it; the stated sizes are chosen for the main content. The menu bar and status bar are not part of the page.

## Personal view (2026-12-28)

[ADR-015](../requirements/30-adr-015-versionable-projects.md), stages 1 and 2; REQ-GIT-016, REQ-GIT-018, DEV-DEC-129.

- Moving, resizing, minimizing or floating widgets, a page in its own window, columns, sorting, filters and similar view settings are personal. They are no unsaved change and are kept without a save command.
- They are stored as differences in `canexus/local/pages/<page>.toml`. The folder has its own `.gitignore`, so Git shows nothing. If the project folder is read-only, the user profile is used.
- Signals, filter groups, colors, pins, routes and everything else that decides what is shown or sent belong to the project and to **Save Project**. A new widget is saved with its place.
- Page menu: **Save view as project default** lists the changes and saves them for everybody. **Reset page to project default** discards the own view. The menu of a widget has **Reset to project default**.
- **`git clean -fdx` deletes the personal view**, like every ignored file. A new clone or worktree starts with the project default; copying `canexus/local` takes the view over.
- Two running programs on one checkout share the personal view; the last change of a page wins.

A widget kind declares its settings in `project_pages/contracts.rs`. Two tests hold this in place: each field a widget reads has to be declared, and sample changes of every built-in widget are merged in pairs with Git. The number of conflicts has a limit, and no merged result may lose a change or fail to open.
