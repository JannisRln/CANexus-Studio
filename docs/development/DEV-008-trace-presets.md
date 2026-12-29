# DEV-008 — Presets of a Trace (2026-12-29)

REQ-TRACE-005, REQ-TRACE-027, REQ-TRACE-057; DEV-DEC-161. No requirement
status is promoted.

**⋯ → Presets** of a Trace lists the presets of the project, applies one with a
click and deletes one with the bin at its end. **Save as preset…** asks for a
name and what the preset holds:

- **Columns and sorting**: view profile (also one of a plugin), columns and
  widths, sorting of both displays, time and number format, message summary,
  pinned signals, observers.
- **Filters**: the column filters of both displays, **Related frames**, the
  hidden XCP frames, the choice of changed rows, and the filter groups that are
  switched on.
- **Colors**: the row colors of messages and the highlight of changes.

What a preset does not hold stays as it is in the Trace. The name of an existing
preset, in upper or lower case, replaces that preset. Up to 32 are possible.

Filter groups may belong to the project, so applying a preset never deletes or
changes one. A group with the same name, channel and rules is switched on;
otherwise a copy is added. All other groups are switched off. If the limit of
groups or rules is reached, nothing changes and the Trace says so.

The presets belong to the user. They are kept per project in
`trace-presets/` of the state directory of the application, never in the
project, with channels by name: they still mean the same channels after others
were added. Two windows of the application do not lose the presets of each
other. An unreadable file is reported in the menu and kept.

They replace the earlier presets of the Classic columns, which a project forgot
when the application ended. A `workspace-layout.json` that still has a
`column_presets` entry is no longer read (DEV-DEC-041).

## Implementation

`trace_presets.rs`. `project_record::Store` reads and writes such a file on a
thread; the favorite signals use it too.

Tests: `only_the_chosen_parts_change`, `a_filter_preset_keeps_the_groups_of_the_view`,
`presets_are_kept_with_the_names_of_their_channels`,
`a_name_is_used_once_and_the_number_is_bounded`.

## Remaining

Sharing a preset with the project (REQ-TRACE-028).
