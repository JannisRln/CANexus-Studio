# DEV-025 Trace usability in small desktop windows

Status: implemented on branch `fix/desktop-trace-small-window`.

## Problem

At 1260x760 (and 1440x900 at scale 1) the stacked primary and Comparison Trace
spent almost all panel height on controls; only about 3 frame rows were visible
in the primary Trace.

## Change (examples/craft-desktop)

- Paging controls, mode switch and "Jump to Live" now share one wrapping row.
- The "View filters" and "Data filter" rows are a single wrapping flow, so
  filter fields wrap only when the panel is narrow.
- The gap above the column headers is smaller.
- The default layout gives the primary Trace 64 percent of the left column
  (was 50). Saved layouts keep their stored ratio; a test loads a 0.5 split.
- No control was hidden or renamed, so accessible names used by
  `packaging/check_atspi.py` and `test_x11_workflow.py` are unchanged. Each
  view keeps its own independent controls state.

## Verification

Manual X11 check at 1260x760 with `--preview`: 3 visible rows before, 8 after.
Remaining options if more room is needed: a collapsible filter section that
keeps "Active filters: N" visible (requires updating the packaging scripts).
