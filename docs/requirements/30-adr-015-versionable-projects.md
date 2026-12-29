# ADR-015 — Projects that several people can version

**Date:** 2026-12-28 · **Status:** Accepted by the owner 2026-12-28, including the [changes to accepted requirements](#changes-to-accepted-requirements) and stages 1 and 2 ([DEV-DEC-129](../development/DECISIONS.md)). Owner direction of the same day: strategy before single measures; a shared default layout that a personal layout overrides, saved separately; personal data inside the project folder but not in Git; plugins must not bring conflicts back.

Extends [ADR-014](29-adr-014-modular-project-storage.md). The clauses it changes are listed under [Changes to accepted requirements](#changes-to-accepted-requirements).

## Problem

A page file mixes three things with different owners: content (which signals), arrangement (a dock tree) and personal view (sorting, column widths, splitters). Everybody who looks at a page changes it. The dock tree is one shared object, so two independent layout changes touch the same lines. A native plugin has no rule for its data at all.

## Principles

1. **One owner per value.** Every stored value belongs to exactly one level: project, person or computer.
2. **A change writes only the object that was changed.** No tree, index, counter or inventory that a second object has to follow.
3. **Every combination of valid files is a valid project.** A reference to something missing is a diagnostic with a defined fallback, never a reason to refuse a page or project.
4. **Override, do not copy.** A personal setting stores only the difference. Everything else keeps following the team.
5. **The host writes files, never a provider.** Built-in widgets and plugins use the same contract.
6. **It is measured.** Conflict rates are tests with a limit, not an opinion.

## Levels

| Level | Holds | Place | Git |
|---|---|---|---|
| Project | ECUs, channels, DBC, limits, triggers, measurement lists, pages, widgets and their signals, default layout, default view | `canexus.toml`, `canexus/…` | yes |
| Person in this checkout | Own layout, splitters, column widths, sorting, active filters, active measurement lists, personal pages, own firmware folder | `canexus/local/` | no, ignores itself |
| Person on this computer | Text size, theme, density, shortcuts | user profile | no |
| Computer | Hardware mapping, selected page and tab, windows, monitor positions, plugin trust, TX permission, credentials, caches | user profile | no |

The value shown is the first one found: personal, then selected layout profile, then project default, then default of the widget kind. The adaptation to the window comes last and is never stored.

## Files

```text
canexus.toml
canexus/
  pages/
    engine/
      page.toml                 title, order
      trace-5149205b.toml       one widget: content, default view, default place
      trace-5149205b/
        filters/
          motor-5c1e0b7a.toml   one object of this widget, such as a filter group
      graphics-0b7f4d2e.toml
  measurements/boost.toml       one measurement list, one line per variable
  layouts/                      optional shared profiles, stage 5
  plugins/<plugin>/<kind>/      one file per plugin object
  local/                        personal, not in Git
    .gitignore                  contains "*"
    pages/engine.toml           differences from the default
```

The file name of a widget comes from its kind and ID and stays when the title changes. Objects of a widget are in a folder with the name of its file ([format](../development/DEV-029-modular-page-storage.md#objects-of-a-widget-2026-12-29)).

## Layout without a tree

Each widget says beside whom it is. The dock tree is calculated when the page is opened.

```toml
[place]
beside = "0b7f4d2e-…"   # absent for the first widget
side = "right"          # left, right, top, bottom or tab
share = 280             # thousandths for the first side
order = 1000            # several widgets at one neighbour, outermost first
```

- Docking a widget adds one file and changes no other one. A splitter changes one number.
- Any dock tree can be written this way. When a tree is saved again, neighbours that still hold are kept.
- Repair is defined and gives the same result on each computer: a missing neighbour, a second first widget or a circle puts the widget beside the first one. A personal place whose neighbour is gone is ignored; the default place counts.

## Default and personal layout

- Dragging, resizing, sorting and column widths change the personal level. They are kept at once, need no save and never show up in Git.
- **Save view as project default** in the page menu is a separate action. It lists what will change for everybody and then saves the project.
- **Reset to project default** exists for a widget and for a page.
- Adding or removing a widget and changing its signals are content and belong to **Save Project**. A new widget is saved with the place it has, so the author of a page does not have to publish its layout.
- A page only for oneself is a personal page. Sharing it is explicit (REQ-GIT-013).
- Profiles, such as "Laptop" and "Test bench", are named differences of the same form. They come later, because the adaptation below covers most of the need.

## Other screens and larger text

A large screen with large text has as little room as a small screen. One size covers both: the width and height of the page in characters.

1. Shares are relative; pixels are never saved in a project.
2. Each widget kind states the smallest useful size in characters and lines. A kind that states none gets 28 characters by 6 lines.
3. A splitter is limited so that both sides keep that size.
4. If there is still not enough room, the least important neighbour becomes a tab beside its neighbour. On a larger window it returns to its place.
5. The adaptation is not stored and never becomes a personal or project change.

The least important neighbour is the one with the smallest area: the person who arranged the page has already said by size what matters. A divider moved or a widget moved in the adapted view is a change by the user and applies to the full layout ([rules](../development/DEV-029-modular-page-storage.md#adaptation-to-the-room-2026-12-28)).

## Personal folder

`canexus/local/` holds a `.gitignore` with `*`. Git then ignores the folder including that file, without a change to the `.gitignore` of the ECU project. Checked with Git: `status` and `add -A` do not list it, a branch switch and `stash -u` keep it, `git archive` leaves it out.

- It is created with the first personal change. Opening a project still creates no file.
- A new clone or worktree starts with the project default. Copying the folder `canexus/local` takes the personal settings over; an action for it is open.
- `git clean -fdx` deletes it, also what is ignored. The user documentation has to say so.
- If the project folder is read-only, the personal level goes to the user profile. Several people on one writable network folder still share it; a choice for that case is open.
- **Nothing with permission or safety meaning is read from it.** A project folder can come from someone else. Hardware mapping, plugin trust, TX permission and credentials stay in the user profile.
- One entry there names a file with technical meaning: where this computer has the firmware of an ECU ([rules](xcp-project-storage-contract.md#firmware-path-of-one-computer-2026-12-29-dev-dec-146)). It cannot loosen a check. The ECU must match the file that is really read, and whether and where something may be written is only in the project.
- If its files were added to Git by force, `canexus-cli project check` reports it.

## Contract for widgets and plugins

A provider hands over typed values and never writes text or files. For each setting it declares:

| Declaration | Meaning |
|---|---|
| `scope` | `project` or `personal`; computer and session state is not accepted here |
| `value` | One value, one line |
| `map` | Entries with a stable key and no order; the host sorts them |
| `sequence` | Entries with a stable key and an order the user can see; the host adds sparse order numbers |
| `object` | Something that has a name, is edited alone or can become numerous; one file each |
| `atomic` | Data that cannot be merged, such as an image. Needs a reason and is reported as a conflict as a whole |

The host is responsible for form, order, limits, file names, merging and unknown fields. It refuses absolute paths, time stamps, positions used as references, and saving that changes a file without a change by the user. A plugin that is not installed keeps its files; they still merge, because the form does not depend on the plugin.

**Test for providers:** the SDK contains a test that takes sample edits of a provider, applies them in pairs on two Git branches and merges them. It fails when independent edits conflict, a result does not load or an edit is lost. The built-in widgets run the same test in CI.

## Merging in four stages

1. The structure avoids most conflicts.
2. What Git merges always loads.
3. Two sessions on one checkout merge by field, as today.
4. For long branches an optional Git merge driver (`canexus-cli project merge`) uses the same rules. It has to be set up once per clone, so nothing may depend on it.

`canexus-cli project check` reports duplicate or missing references and added personal files, for CI and hooks.

## Measurements

Prototype of 2026-12-28, not product code. Synthetic pages with 6 widgets, `git merge-file`, fixed seeds. The mix of actions is an assumption, so the figures compare designs and do not predict a real team.

| Two people change the same page | Before | Dock nodes with lasting names (DEV-DEC-128) | This design |
|---|---|---|---|
| each docks a widget | 100 % | 45 % | 0 % |
| each docks, moves, removes or resizes | 71 % without resizing | 44 to 50 % without resizing | 13 % |
| result does not open | 1.4 % | 1.0 % | 0 % |

| Mixed work, conflicts per merge | 3 actions per person | 10 actions per person |
|---|---|---|
| Before | 65 % | 100 % |
| Current branch | 41 % | 96 % |
| This design, everything shared | 28 % | 90 % |
| This design with the personal level | 5 % | 44 % |
| of these real contradictions | 4 % | 20 % |

Measured with the product code and real `git merge`, 400 pairs each, random pages with 4 to 10 widgets (stage 3, 2026-12-28):

| Two people change the same page, everything shared | Conflicts | Opens with a reported fallback |
|---|---|---|
| each docks a widget | 0 % | 0 % |
| each docks, moves, removes, resizes, hides or detaches | 15 % | 3 % |
| one of them, the other renames a widget | 3.5 % | 0 % |

All merged pages opened, with all widgets. CI repeats this with 40 pairs each and a limit (`few_layout_changes_of_two_people_conflict`).

The personal level has the largest effect. The difference in the last two lines is what the merge driver was expected to solve. Measured with the product, it solves conflicts between neighbouring entries of lists, but none in page layouts, where only real contradictions are left ([figures](../development/DEV-029-project-loader.md#cli-canexus-cli-project-merge-2026-12-29)).

| Plugin data, 12 objects | Each adds an object | Each changes another object |
|---|---|---|
| One text block | 100 % | 100 % |
| Sorted entries in one file | 11 % | 0 % |
| One file per object | 0 % | 0 % |

- Personal level after up to four team changes of the default: 1500 of 1500 layouts complete, all new team widgets visible.
- Adaptation, 500 random layouts, assumed smallest size 28 characters by 8 lines: at 200 × 48 characters 83 % of the layouts had an area that is too small, with adaptation none and no widget as a tab. At 133 × 32 characters it was 97 % and none, with 0.7 widgets as a tab on average.

## Rejected

| Alternative | Reason |
|---|---|
| Keep the dock tree, only with lasting names | Half of the layout changes still conflict and some results do not open |
| Layout in a file of its own beside the widgets | 23 % conflicts when both dock, against 0 % with the place in the widget file |
| Personal copy of the whole page | Does not follow the team; new widgets stay unseen |
| One layout per screen size in the project | Several layouts have to be maintained for each change |
| Personal files per user name in Git | Noise in every history. Possible later as a choice |
| `merge=union` in `.gitattributes` | Keeps both versions of a changed line and creates invalid files |
| Data base or binary format | Not readable in a review |

## Costs

- More and smaller files; a page is a folder. Deleting a page deletes a folder.
- Saving a page can write several files. An interruption leaves a valid page, because each subset of files is valid.
- Pages saved before have to be created again or converted once by hand (DEV-DEC-041). The bundled demo project is converted.

## Changes to accepted requirements

Approved by the owner together with this ADR. The first line applies since stage 3, the last one with stage 5.

| Requirement | Change |
|---|---|
| ADR-014, REQ-GIT-001, REQ-GIT-002, REQ-PROJ-011 | A page is a folder with one file per widget; the dock topology is stored as places |
| REQ-PROJ-005, REQ-GIT-009, REQ-GIT-013 | Personal view and pages may be stored in the project folder if Git ignores them |
| REQ-UX-023 | The default layout has its own save action; personal layout is no unsaved change |
| REQ-TRACE-060 | A filter group is a file of its Trace, with an optional channel; which groups are on is personal (stage 5, [DEV-DEC-140](../development/DECISIONS.md)) |
| REQ-TRACE-068 | Column widths, sorting and active filters are personal with a project default |
| REQ-PLG-013 | State serialization follows the contract above |

New:

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-GIT-016 | P0 | Accepted | Every setting declares its level. Personal changes never change a file that Git tracks. |
| REQ-GIT-017 | P0 | Accepted | Any combination of individually valid project files opens. Missing or contradictory references have a defined, reported fallback. |
| REQ-GIT-018 | P0 | Accepted | A page has a project default layout, saved by an explicit action, and a personal layout that stores only differences. |
| REQ-GIT-019 | P1 | Accepted | A layout adapts to the available room in characters without storing the adaptation. |
| REQ-GIT-020 | P0 | Accepted | Built-in widgets and plugins store state only through the declared contract and pass the shared merge test. |
| REQ-GIT-021 | P1 | Accepted | CI measures the conflict rate of independent changes with real Git merges and fails above a set limit. |
| REQ-GIT-022 | P2 | Accepted | An optional Git merge driver and a project check use the merge rules of the application. |

## Stages

Each stage is usable alone. The state of the work is in [STATUS](../development/STATUS.md).

1. **Contract and measurement:** declarations for settings, the merge test for all built-in widgets, conflict limits in CI.
2. **Personal level:** `canexus/local/`, separate default layout, reset. Largest effect on daily work.
3. **Page as folder, places instead of the tree:** always opens, docking without conflicts.
4. **Adaptation** to screen and text size.
5. **Objects, plugins, profiles, merge driver and project check.** Objects as files exist since 2026-12-29, first for the filter groups of a Trace; the project check reports personal files in Git and the [merge driver](../development/DEV-029-project-loader.md#cli-canexus-cli-project-merge-2026-12-29) exists since the same day. The contract has to be in the public plugin SDK before its first release.
