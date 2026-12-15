# DEV-025 — Semantic Trace implementation register

Native implementation of the owner-approved semantic Trace (DEV-DEC-036, [REQ-TRACE-061–068](../requirements/06-trace-viewer.md), [design contract](../design/TRACE-SEMANTIC.md)). This register records what each increment implements, how it is verified and which acceptance gaps remain. No requirement status is promoted.

## Increment 1 — profiles and inline summary (2026-12-15)

Branch `claude/dev-025-semantic-trace-profiles`, stacked on the design PR #450 (`073558c7`).

| REQ | Implemented | Not yet |
|---|---|---|
| REQ-TRACE-061 | Per-view profile Semantic/Classic/Raw (`trace_profile::TraceProfile`), separate from the Chronological/Fixed buttons, in both modes of every Trace view (primary, Comparison, extra/project Trace widgets). Classic uses the view's own column layout unchanged; Semantic and Raw use fixed column sets per mode with the layout's widths; only Classic columns can be rearranged by drag. Switching a profile changes neither capture, recording, event order, filters, sort, the column layout nor another view. Command palette: **Trace: Semantic / Classic / Raw profile** for the Trace the Inspector follows. | Semantic as the **default for new widgets** (see below); custom profiles (REQ-TRACE-067). |
| REQ-TRACE-062 | Semantic rows lead with the message name (the identifier when no enabled DBC defines the frame) and an **Interpretation** column: decoded values with units and value-table labels, or the reason (`No DBC definition; data …`, `Undecodable: …`, `No signals defined`, per-signal `unavailable`). ID, DLC/length, flags and bytes stay in Raw/Classic and the existing Inspector; alternative interpretations remain in the Inspector (REQ-DBC-007). | Explicit stale/initial quality (Fixed Age and Status: see below). |
| REQ-TRACE-063 | Summary policy None / Selected (default: first two defined signals) / All (at most eight), with explicit `… +N more` overflow, one bounded line (240 characters, 8 quoted payload bytes), decoded only for drawn rows. Existing per-row expansion lists every signal. | Per-message user-chosen summary signals and the context actions (Show/Hide in Summary, Pin, Compare); value-change column. |
| REQ-TRACE-068 | Profile and summary are part of `TracePreferences`, so they persist per view/widget instance with the existing layout and project-page save. Files saved before profiles open as Classic; unknown profile values are rejected. The Interpretation width is serialized only when changed, so existing layouts keep their saved form. | Pin bindings; performance evidence for the Interpretation column on large pages. |

Interim default: new views still open in **Classic**. DEV-DEC-036 makes Semantic the new-widget default; switching it changes the first impression and the column set of every new Trace and would break the native X11/Windows workflow tests, which address Classic headers. The switch is planned once Semantic has the Fixed Age/Status columns, pinned rows and migrated native workflow checks. This is an implementation sequencing gap, not a change of the accepted requirement.

The Interpretation column is not sortable or filterable (no total order over the history; use Name, the signal filter or Pass/Stop groups). Search covers the drawn interpretation text of the current page like any other visible column.

### Fixed Age and Status (same branch, 2026-12-15)

Fixed Semantic adds **Age (s)** and **Status** (column order: Sequence, Name, Interpretation, Cycle, Age, Channel, Dir, Status, Count, CAN ID).

- Age is the time from the row's newest frame to the newest drawn frame of the same clock (domain and resolution, `trace_profile::AgeReference`, at most 16 clocks per view). Discontinuous clocks, unknown clocks and frames newer than the reference show "—"; ages of different clocks are never compared. It needs no wall clock, so it is identical in Live, Replay and Offline views.
- Status shows the DEV-032 message timing state of the row's stream (channel, identifier, frame format): **Timeout**, **OK** or **Unknown (gap)**, only when a timeout is configured in Bus Statistics → Message timing. Without a configured timeout, for unknown streams, and while the view is frozen or paged back (the timing reflects the live position), it shows "—". Measured cycles alone never raise a warning (REQ-TRACE-063). Text carries the state; error and warning colors only reinforce it.
- Both are Fixed-only, presentation columns: neither sortable nor filterable. Widths persist like other columns and are serialized only when changed.

Tests: `trace_profile::tests::ages_compare_only_within_one_continuous_clock`, `status_reports_only_configured_timing`, and the extended cell and column tests below.

### Verification

- Unit tests: `trace_profile::tests` (summary policies, unknown/empty/undecodable frames, 64-byte FD fallback elision, profile column sets per mode), `trace_controls::tests::profile_and_summary_persist_and_older_files_open_as_classic`, `tests::new_columns_render_direction_dlc_length_flags_and_dbc_names` (extended: Semantic name fallback, decoded and bounded FD interpretation), `tests::profiles_choose_columns_and_commands_switch_the_followed_trace`, and the synthetic egui render `tests::every_profile_mode_and_summary_renders_the_trace_table` (3 profiles × 3 summaries × 2 modes; the column layout is unchanged).
- No native GUI walkthrough, screen reader, DPI or performance measurement for this increment.

### Next increments

1. Migrate the native workflow checks and switch the new-widget default to Semantic.
2. Per-message summary bindings and the row context actions; pinned signal rows in Fixed (REQ-TRACE-065).
3. Protocol-provider semantic grouping (UDS transactions, REQ-TRACE-064) with DEV-039.
4. Host-rendered Trace View descriptors for plugins (REQ-TRACE-067) with DEV-026.
