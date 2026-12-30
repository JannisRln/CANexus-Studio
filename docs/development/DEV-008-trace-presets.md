# DEV-008 — Presets of a Trace (2026-12-29)

REQ-TRACE-005, REQ-TRACE-027, REQ-TRACE-028, REQ-TRACE-057; DEV-DEC-161,
DEV-DEC-164. No requirement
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

A new preset belongs to the user. Such presets are kept per project in
`trace-presets/` of the state directory of the application, outside the
project, with channels by name: they still mean the same channels after others
were added. Two windows of the application do not lose the presets of each
other. An unreadable file is reported in the menu and kept.

They replace the earlier presets of the Classic columns, which a project forgot
when the application ended. A `workspace-layout.json` that still has a
`column_presets` entry is no longer read (DEV-DEC-041).

## Shared with the project

The arrow behind an own preset puts a copy into the project, or replaces the
one of the project with the same name. The menu then lists **In the project**
and **On this computer** separately. Like every change of the project, it is
written with **Save Project**, also during a measurement, and undone by
discarding the changes. Nothing is shared without this click.

Each shared preset is one file, `canexus/trace-presets/<id>.toml`. `[discovery]`
can name other folders with the key `trace-presets`. Example:

```toml
id = "motor-8202cdf3"
name = "Motor"
schema_version = 1

[classic]

[parts]
colors = false
columns = true
filters = true

[view]
hide_xcp = true
profile = "combined"

[view.chronological]
data = "22 57 30"

[[groups]]
name = "Engine"
channel = "motor"

[[groups.pass]]
id = "0x100"
dbc = "db/motor.dbc"
message = "Engine"
```

- Only settings that differ from the default are in the file. `[view]` has the
  names of the settings of a Trace, `[classic]` the columns of the Classic
  profile, `[[groups]]` the form of the [filter group files](DEV-029-modular-page-storage.md#objects-of-a-widget-2026-12-29).
- Channels have their names, databases a path relative to the project. A preset
  whose filters use a DBC outside the project cannot be shared.
- A file that cannot be used stays in the menu, grey and with the reason. It
  does not keep the project from opening. Without a name or with more than 64
  files, the project reports an error like for other objects.
- Files changed outside are read when the project is opened again, like all
  objects of a project.

## Implementation

`trace_presets.rs`. `project_record::Store` reads and writes such a file on a
thread; the favorite signals use it too. `trace_presets/shared.rs` reads and
writes the files of the project.

Tests: `only_the_chosen_parts_change`, `a_filter_preset_keeps_the_groups_of_the_view`,
`presets_are_kept_with_the_names_of_their_channels`,
`a_name_is_used_once_and_the_number_is_bounded`,
`a_shared_preset_means_the_same_in_another_checkout`,
`what_cannot_be_shared_or_read_says_why`.
