# DEV-025 — Semantic Trace implementation register

Native implementation of the owner-approved semantic Trace (DEV-DEC-036, [REQ-TRACE-061–068](../requirements/06-trace-viewer.md), [design contract](../design/TRACE-SEMANTIC.md)). This register records what each increment implements, how it is verified and which acceptance gaps remain. No requirement status is promoted.

## Increment 1 — profiles and inline summary (2026-12-15)

Branch `claude/dev-025-semantic-trace-profiles`, stacked on the design PR #450 (`073558c7`).

| REQ | Implemented | Not yet |
|---|---|---|
| REQ-TRACE-061 | Per-view profile Semantic/Classic/Raw (`trace_profile::TraceProfile`), separate from the Chronological/Fixed buttons, in both modes of every Trace view (primary, Comparison, extra/project Trace widgets). Classic uses the view's own column layout unchanged; Semantic and Raw use fixed column sets per mode with the layout's widths; only Classic columns can be rearranged by drag. Switching a profile changes neither capture, recording, event order, filters, sort, the column layout nor another view. Command palette: **Trace: Semantic / Classic / Raw profile** for the Trace the Inspector follows. | Semantic as the **default for new widgets** (see below). Plugin-programmed views: increment 2. |
| REQ-TRACE-062 | Semantic rows lead with the message name (the identifier when no enabled DBC defines the frame) and an **Interpretation** column: decoded values with units and value-table labels, or the reason (`No DBC definition; data …`, `Undecodable: …`, `No signals defined`, per-signal `unavailable`). ID, DLC/length, flags and bytes stay in Raw/Classic and the existing Inspector; alternative interpretations remain in the Inspector (REQ-DBC-007). | Explicit stale/initial quality (Fixed Age and Status: see below). |
| REQ-TRACE-063 | Summary policy None / Selected (default: first two defined signals) / All (at most eight), with explicit `… +N more` overflow, one bounded line (240 characters, 8 quoted payload bytes), decoded only for drawn rows. Existing per-row expansion lists every signal. | Per-message user-chosen summary signals and the context actions (Show/Hide in Summary, Pin, Compare); value-change column. |
| REQ-TRACE-068 | Profile and summary are part of `TracePreferences`, so they persist per view/widget instance with the existing layout and project-page save. Files saved before profiles open as Classic; unknown profile values are rejected. The Interpretation width is serialized only when changed, so existing layouts keep their saved form. | Pin bindings; performance evidence for the Interpretation column on large pages. |

Interim default: new views still open in **Classic**. DEV-DEC-036 makes Semantic the new-widget default; switching it changes the first impression and the column set of every new Trace and would break the native X11/Windows workflow tests, which address Classic headers. The switch is planned once Semantic has pinned rows and the native workflow checks are migrated. This is an implementation sequencing gap, not a change of the accepted requirement.

The Interpretation column is not sortable or filterable (no total order over the history; use Name, the signal filter or Pass/Stop groups). Search covers the drawn interpretation text of the current page like any other visible column.

### Fixed Age and Status (same branch, 2026-12-15)

> Since 2026-12-22 (DEV-DEC-071) Age has no column of its own in the built-in profiles; the **Age** button switches the Time column. Its calculation is unchanged.

Fixed Semantic adds **Age (s)** and **Status** (column order: Sequence, Name, Interpretation, Cycle, Age, Channel, Dir, Status, Count, CAN ID).

- Age is the time from the row's newest frame to the newest drawn frame of the same clock (domain and resolution, `trace_profile::AgeReference`, at most 16 clocks per view). Discontinuous clocks, unknown clocks and frames newer than the reference show "—"; ages of different clocks are never compared. It needs no wall clock, so it is identical in Live, Replay and Offline views.
- Status shows the DEV-032 message timing state of the row's stream (channel, identifier, frame format): **Timeout**, **OK** or **Unknown (gap)**, only when a timeout is configured in Bus Statistics → Message timing. Without a configured timeout, for unknown streams, and while the view is frozen or paged back (the timing reflects the live position), it shows "—". Measured cycles alone never raise a warning (REQ-TRACE-063). Text carries the state; error and warning colors only reinforce it.
- Both are Fixed-only, presentation columns: neither sortable nor filterable. Widths persist like other columns and are serialized only when changed.

Tests: `trace_profile::tests::ages_compare_only_within_one_continuous_clock`, `trace_timing::tests::status_reports_only_configured_timing`, and the extended cell and column tests below.

### Verification

- Unit tests: `trace_profile::tests` (summary policies, unknown/empty/undecodable frames, 64-byte FD fallback elision, profile column sets per mode), `trace_controls::tests::profile_and_summary_persist_and_older_files_open_as_classic`, `tests::new_columns_render_direction_dlc_length_flags_and_dbc_names` (extended: Semantic name fallback, decoded and bounded FD interpretation), `tests::profiles_choose_columns_and_commands_switch_the_followed_trace`, and the synthetic egui render `tests::every_profile_mode_and_summary_renders_the_trace_table` (3 profiles × 3 summaries × 2 modes; the column layout is unchanged).
- No native GUI walkthrough, screen reader, DPI or performance measurement for this increment.

## Increment 2 — programmable Trace View extension (2026-12-15)

Same branch, on top of increment 1. Experimental; not a frozen SDK/ABI (REQ-TRACE-067, REQ-PLG-012, [UI plugin specification](../requirements/16-ui-plugins-commands.md#trace-view-providers--accepted-extension-direction-2026-12-15)).

| Area | Implemented | Not yet |
|---|---|---|
| Core contract | `canexus_core::plugin_host::trace_view`: schema version 1 with a namespaced view ID and title, settings revision, declared modes, typed references to 17 host fields (`Field`), summary policy and checked context actions. Bounds: 8 views, 24 columns, 8 actions, 16 KiB descriptor, 4 KiB action request/reply, 4 KiB opaque settings. `deny_unknown_fields`, so no toolkit or layout data is accepted. A context action must name a declared, bounded plugin action other than a describe action; its request bytes are fixed by the descriptor and no row or capture data is sent. The descriptor is read through the existing command dispatcher (`trace_view.describe`, no request), only from an explicitly activated instance; a plugin without the action contributes nothing; an invalid descriptor is rejected without affecting the plugin's panels. `Binding` + `resolve` give `Ready`, `MissingProvider`, `MissingView` or `IncompatibleSettings`; the binding and its settings are never altered by resolution. | Signal and protocol-identity field references, hierarchies, grouping-policy selection and provider-specific formatting; settings editing UI; resource budgets beyond the size bounds. |
| Native session | `panel_session::Snapshot::trace_views` and `Operation::TraceAction` for the explicitly activated native panel plugin; actions use the same owner worker and trust refresh as panel commands. The independently compiled panel fixture now also describes a Trace View. | Trace Views from non-panel plugin kinds; descriptor reload while active. |
| Desktop | Each Trace's profile selector lists the active plugins' views under *Plugin views*; **Trace: Next plugin view** cycles the followed Trace through them and back to its built-in profile, and the built-in profile commands leave a plugin view. The host draws the field columns with its own formatting, widths, sort/filter rules, selection, search and export; Sequence appears only when the view declares it (DEV-DEC-060) and Fixed-only fields are omitted in Chronological. Header titles may be overridden. Plugin views use the semantic name fallback, Age reference and the descriptor's summary. Checked actions appear in the row context menu and run only on that explicit request; the reply or error is shown beside the selector. The binding is per Trace instance in `TracePreferences` (project page save), validated on load; while unresolved, the view draws its stored built-in profile and shows **Plugin view unavailable** with the reason, keeping the binding. | Native GUI walkthrough; keyboard path to the context actions beyond the existing row context menu; settings migration between revisions. |

Verification: `canexus-core/tests/plugin_trace_views.rs` (dispatcher query, absent/unbounded describe action, invalid/incompatible/over-budget descriptors, binding fallback and settings round trip, checked actions and detached catalogs); `canexus-plugin-native` `asynchronous_panel_owner_runs_real_native_commands_and_preserves_view_state` (real cdylib Trace View and action, undeclared action rejected); `plugin_ui::tests::desktop_manager_activates_independent_native_panel_and_fences_project_switch` (desktop activation, catalog and action reply through the worker); `tests::plugin_views_are_host_rendered_and_fall_back_without_losing_the_binding` (columns, fallback, persistence, egui render in both modes with and without the provider); `tests::the_plugin_view_command_cycles_views_and_returns_to_the_profile`; `trace_profile::tests::every_descriptor_field_has_a_host_column_and_unresolved_views_explain_why`; `trace_controls::tests::profile_and_summary_persist_and_older_files_open_as_classic` (binding persistence, invalid binding dropped).

## Increment 3 — pinned signal rows (2026-12-15)

Same branch (REQ-TRACE-065 partial, REQ-TRACE-068 pin persistence).

- **Pin signal** submenu in the row context menu of Fixed semantic views (built-in Semantic profile or a plugin view) lists the signals the row's DBC message defines. A pin is an exact binding: channel, identifier, frame format, message name and signal name (`trace_pins::SignalPin`).
- Pinned rows are drawn above the Fixed rows (*Pinned signals (N)*). Each resolves against the rows the view already draws, so the view filter applies, at most one frame is decoded per pin, and no history is scanned. The row shows value and unit (with value-table label), Age against the view's age reference, channel and identifier.
- Every unavailable state is explicit and never substituted: *No frame in this view* (filtered, not yet seen or outside the drawn page), *No DBC definition*, *Message is now …* (DBC reload renamed the message), *Signal not defined*, *Inactive (multiplexed)*, *Invalid: …*.
- ↑/↓ reorder and **Unpin** are view-only; clicking the pin name selects its source frame for the Inspector. Pins never create events, filters or subscriptions, and Chronological shows no pin rows.
- Pins persist per view in `TracePreferences` (project page save), at most 16, deduplicated and validated on load. Palette: **Trace: Clear pinned signals** for the followed Trace.

Tests: `trace_pins::tests::pins_resolve_exact_bindings_and_name_every_unavailable_state` (channel-exact binding, value-table label, multiplexed inactive/active, undefined, renamed after reload, no definition, short payload), `trace_pins::tests::pin_lists_are_bounded_unique_and_reorder_without_loss`, `tests::pinned_signals_render_in_fixed_semantic_and_clear_per_view` (egui render in both profiles and modes, per-view clear command, persistence).

Not yet: source/DBC-resource qualification of the binding beyond the message name, quality/stale indication and relevant timing per pin, keyboard reordering beyond the buttons, drag reorder, pins outside the drawn page, native GUI walkthrough.

## Increment 4 — per-message summary selection (2026-12-15)

Same branch (REQ-TRACE-063 partial).

- **Show in summary** in the row context menu of semantic views lists the signals of the row's DBC message as check boxes. Up to eight signals per exact message identity (channel, identifier, frame format, message name), in the order chosen; at most 64 messages per view (`trace_profile::SummaryChoice`).
- Applies to the **Selected** policy only: a chosen message shows its chosen signals instead of the first two defined ones. None and All are unchanged.
- No silent substitution: a chosen signal that is no longer defined shows `Name = not defined`, an inactive multiplexed one `Name = inactive (multiplexed)`, and a selection whose message was renamed by a DBC reload reports `Summary selection was for X; message is now Y`. Toggling on a renamed selection starts a new one.
- **Default summary** (or unchecking the last signal) returns the message to the default. Choices persist per view as `summary_signals` in `TracePreferences`, validated on load.

Tests: `trace_profile::tests::chosen_summary_signals_override_defaults_and_report_unavailable_choices`, `trace_controls::tests::profile_and_summary_persist_and_older_files_open_as_classic` (choice persistence and validation).

**Filter by signal value** (same menu): each signal's decoded physical value becomes the view's signal filter (`Message.Signal = value`) through the existing per-view filter grammar and query path; unavailable signals are disabled. Test: `trace_profile::tests::filter_by_signal_uses_the_decoded_physical_value_and_resolves`.

Not yet: Compare and Add to Graphics/Numeric context actions; value-change indication.

## Increment 5 — Combined profile (2026-12-15)

Branch `claude/dev-025-combined-profile` on main `34580409`, after #454. Implements the Combined profile of the owner-directed review refinement in PR #457 (REQ-TRACE-061/062/065 as refined there; #457 is integrated together with this increment).

- `TraceProfile::Combined`, selector order Semantic, Combined, Classic, Raw; command **Trace: Combined profile**; persisted per view as `"combined"`.
- Columns: the Semantic columns of the mode, unchanged and in order, followed by separate raw-evidence columns ID, Length and Data (exact source frame of the row). The Interpretation stays symbolic; bytes are never folded into it.
- Combined shares semantic row behaviour through `TraceProfile::is_semantic`: identifier name fallback, summary policy and per-message choices, Fixed Age/Status, pinned signal rows (REQ-TRACE-065 "Fixed Semantic/Combined") and the Show in summary / Pin signal / Filter by signal value menus. Only Classic remains reorderable by drag.
- Fixed rows are single CAN frames, so the Data column is the latest frame of the row; derived transactions with contributing-frame counts/links arrive with protocol grouping (REQ-TRACE-064/072).

Tests: `trace_profile::tests::combined_keeps_semantic_rows_and_adds_separate_raw_evidence`, `tests::every_profile_mode_and_summary_renders_the_trace_table` (now including Combined in both modes and every summary policy).

Not yet from #457: change highlighting and comparisons (REQ-TRACE-069), DEV-032 timing quality beyond Age/Status (070), legacy interpretation widget inventory/migration (071), occurrence/source navigation across profiles and typed drag targets (072), SDK v2 descriptors (067 refinement), optional trends (073, Proposed).

## Increment 6 — exact occurrence selection and source-frame navigation (2026-12-15)

Branch `claude/dev-025-trace-occurrence-navigation` on main `09484544`, merged via #461 (`baa4ae42`) (REQ-TRACE-072 partial; REQ-TRACE-061 Combined/Raw navigation acceptance partial).

- Selection intent per view (`Trace::selected_in`): a row selected in **Fixed** is the message and follows the frame its row shows; a row selected in **Chronological**, a pinned signal's source frame or a plot jump is one exact occurrence. Previously every selection was replaced by the latest same-identity frame in Fixed; an exact occurrence is now never substituted by a newer or same-named frame.
- Mode change keeps the intent: a Fixed message selection becomes exactly the frame the row last showed when switching to Chronological; an occurrence stays that occurrence in both modes. Profile changes never touched the selection and still do not.
- Explicit states in the Inspector: an exact occurrence stays inspectable while the session's RAM history retains it, also outside the displayed page (`Occurrence #N, outside this page`; in Fixed `Occurrence #N; the Fixed row shows a newer frame`); once evicted the Inspector says `Occurrence #N is no longer retained` instead of showing another frame. Native evidence: the Linux AT-SPI check selects FD frame #1 during capture and switches to Fixed; the first CI run on `54d69b8b` failed there because the page no longer held #1, which led to the retained-history rule.
- **Show source frame** (Fixed row context menu, Inspector button in Fixed, command **Trace: Show source frame** for the followed Trace): switches the view to Chronological, selects that exact frame and pages to its sequence through the existing bookmark jump path (frozen, whole-history filter/sort, eviction and replay-window checks). Filters and sort of both modes are never cleared; a view that cannot page says so with source-frame notices and keeps the selection. Works for the primary, Comparison and project Trace widgets; other views are untouched.

Tests: `tests::selection_intent_survives_mode_changes_without_substitution`, `tests::show_source_frame_opens_the_exact_occurrence_without_clearing_filters`, `trace_bookmarks::tests::source_frame_jumps_use_their_own_notices`; `tests::fixed_overwrite_preserves_tied_order_and_updates_inspector_without_rendering_trace` now states its Fixed selection intent.

Not yet (REQ-TRACE-072): derived-event source sets (with protocol grouping), typed drag/drop to plugin targets, keyboard focus retention evidence, explicit search/filter/sort/export scope labels per profile; native keyboard/UIA walkthrough.

## Increment 7 — row selection kept per mode (2026-12-15)

Branch `claude/dev-025-selection-per-mode` on main `baa4ae42` (REQ-TRACE-072 partial).

- The multi-row selection (copy, filter staging, range anchor) is no longer cleared by a mode switch. Each mode keeps its own selection and anchor and gets it back unchanged when the view returns to it. Chronological keys (occurrence sequences) and Fixed keys (message rows) are never translated into each other, so no occurrence is replaced by a message row or the reverse. A new session drops both (`Selection::reset`); **Clear selection** clears the shown mode. Profile changes never touched the selection.

Test: `trace_tools::tests::click_selects_toggles_and_ranges_in_display_order` (per-mode restore, anchor, reset).

## Increment 8 — per-profile column layouts (2026-12-15)

Branch `claude/dev-025-profile-layouts` on main `7198695b` (REQ-TRACE-072 "independent per-profile layouts", partial).

- Semantic, Combined and Raw each keep their own column layout per mode: a **Columns** menu beside the profile selector shows or hides each column of the profile (check boxes, **Default columns**). Sequence and Delta are off by default (DEV-DEC-060) and one other column always stays shown. Classic keeps the view's existing column editor and layout unchanged; hiding a column of one profile changes no other profile, mode or view.
- Persisted per view as `profile_columns` in `TracePreferences` (omitted when empty, so existing files keep their saved form); on load unknown profiles, Classic entries, duplicates, columns the profile does not have and over-hiding are dropped (`trace_profile::sanitize_layouts`). Column widths stay shared with the view's layout. Column order of these profiles stays fixed.

Tests: `trace_profile::tests::profile_layouts_are_independent_bounded_and_validated`, `trace_controls::tests::profile_and_summary_persist_and_older_files_open_as_classic` (layout persistence/validation), `tests::hidden_profile_columns_leave_classic_and_other_views_unchanged` (drawn columns, Classic and other views untouched, menu render for every profile/mode).

## Increment 9 — typed signal drag from Trace to Graphics and Numeric (2026-12-15)

Branch `claude/dev-025-trace-signal-drag` on main `b80426a4` (REQ-TRACE-072 "typed drag/drop", partial).

- Existing: Trace rows drag frame targets and expanded signal lines drag typed DBC signal targets to Pass/Stop filter groups.
- New: project Graphics and Numeric widgets accept the signal targets of a Trace signal line (single or Ctrl/Shift multi-selection). They name DBC file, message and signal and are validated against the current DBC library by the same `drop_bindings` path as Explorer selections (no Explorer revision fence needed). The binding uses the DBC signal identity and its channel scope, the identity the Signal Explorer offers; for an all-channel DBC the notice says so. Frame targets, empty, unknown or changed signals are refused with a notice and change no binding of any widget; the hover status shows acceptance before release.

Test: `signals::tests::trace_signal_drop_binds_typed_signals_and_refuses_frames_atomically`.

Not yet: drop targets of plugin panels; drag from pinned signal rows; native drag walkthrough.

## Increment 10 — Change column and change highlighting (2026-12-15)

Branch `claude/dev-025-change-highlight` on main `1aeb1d63` (REQ-TRACE-069 partial).

- Fixed rows keep a reference to the previous occurrence of their message on the page (`TraceRow::previous`, set by the Fixed projection; whole-history query rows have none). New **Change** column (Fixed; in Semantic, Combined and Raw, hideable through the Columns menu; not in Classic): `trace_change::compare` names decoded signal transitions within the same DBC message (`Speed 10→12.5 km/h (Δ+2.5)`, value-table text for symbolic values such as `Mode Eco→Sport`), or for frames without a definition the length and changed bytes with their bits (`Byte 1 01→05 (bits 2)`); at most three listed, then `+N more` and the number of values that could not be compared. No previous occurrence, a clock change, an undecodable frame or a changed definition is `Unknown: …`; inactive, invalid or missing signals count as unknown, never as unchanged. Presentation only; not sortable or filterable.
- **Highlight changes** (Fixed, per view, persisted as `change_highlight_s`, Off/1/3/10 s): rows whose newest frame changed from the previous occurrence within that time, measured against the newest drawn frame of the same clock, get a neutral accent (`secondary_container`); selection and search fills keep precedence. No warning color.

Tests: `trace_change::tests::*` (bytes/bits/length, numeric/enum/unknown signals, missing previous and clock change), `tests::fixed_rows_compare_with_the_previous_occurrence_of_their_message`, `trace_controls::tests::profile_and_summary_persist_and_older_files_open_as_classic` (highlight persistence/validation); `tests::profiles_choose_columns_and_commands_switch_the_followed_trace` updated for the new Semantic Fixed column.

Not yet (REQ-TRACE-069): pinned-reference comparison columns in the table (the Inspector already compares with an explicit reference), previous/current/delta as separate columns, Changed-only view filter, comparison across page boundaries/whole-history queries, loss/seek fencing beyond the clock check, Chronological change indication.

## Increment 11 — Changed-only view filter (2026-12-15)

Branch `claude/dev-025-changed-only` on main `d17ee937` (after #467; REQ-TRACE-069 partial).

- **Changed only** (Fixed toolbar checkbox, per view, persisted as `changed_only`, absent when off; command "Trace: Toggle Changed only"): the page projection keeps only Fixed rows whose newest frame differs from the previous occurrence of the same message on the page, using the same `trace_change::compare` as the Change column. Rows without a comparable previous occurrence (first on the page, clock change, undecodable, different definition) are hidden; the tooltip says so. Applied after the column filters and before sorting; Chronological is never narrowed. View-only: acquisition, recording and other views are unaffected. The unseen-event count is marked as an upper bound while it is on.
- A whole-history query keeps no previous frame, so Changed only cannot apply to it: the view shows an explicit message instead of an empty table (turn off Changed only to see the query result).

Tests: `tests::changed_only_keeps_changed_fixed_rows_and_refuses_whole_history_queries` (unchanged/single rows hidden, a changed occurrence kept alone, Chronological unchanged, query refusal, preference round trip), `tests::changed_only_command_toggles_the_followed_trace`.

Not yet (REQ-TRACE-069): pinned-reference comparison columns in the table, previous/current/delta columns, comparison across page boundaries/whole-history queries, loss/seek fencing beyond the clock check, Chronological change indication.

## Increment 12 — Pinned-reference comparison in the table (2026-12-15)

Branch `claude/dev-025-reference-compare` on main `61aa3d7b` (after #468; REQ-TRACE-069 partial).

- The existing per-Trace comparison reference (`Trace::diff_reference`, a stored copy set in the Inspector) now also drives a **vs Reference** column in both modes and every profile, plugin views included. The column is drawn only while a reference is set (after Change when shown, otherwise last) and disappears when it is cleared; it is not part of saved layouts.
- Cells: `Reference` for the reference frame itself, `Other message` for a different source/channel/message/direction/format (not compared), otherwise `trace_change::compare` against the reference (same Unknown rules as the Change column: clock change, undecodable, inactive or missing signals are Unknown, never unchanged). The stored copy stays comparable after the reference leaves retained history. Not sortable or filterable.
- Row context menu: **Set as comparison reference** / **Clear comparison reference**; palette commands "Trace: Set selected frame as comparison reference" and "Trace: Clear comparison reference" for the followed Trace (keyboard path). The reference is cleared with the session, as before.

Tests: `tests::pinned_reference_adds_a_comparison_column_for_its_message` (column presence and position, reference/other/unchanged/changed cells, comparison after eviction, no reference, commands).

Not yet (REQ-TRACE-069): previous/current/delta as separate columns, comparison across page boundaries/whole-history queries, loss/seek fencing beyond the clock check, Chronological change indication.

## Increment 13 — History-gap fence for Fixed comparisons (2026-12-15)

Branch `claude/dev-025-gap-fence` on main `4947bb56` (after #470; REQ-TRACE-069 partial).

- `TraceRow::gap_since_previous`: `trace_projection::fence_gaps` marks Fixed rows whose previous occurrence and newest frame enclose an unavailable range of the page's spill gaps (`Snapshot::gaps`, quota eviction, full queue, write failure). `trace_change::row_change` then reports `Unknown: history gap since the previous occurrence` instead of comparing across the gap; the Change column, Changed only (hidden as not comparable) and change highlighting all use it.
- Seek/replay window changes replace the page, so a previous occurrence never spans a seek. Upstream receiver/relay loss is counted but has no sequence position (lost frames never get a sequence), so it cannot fence one row; this stays an open gap of REQ-TRACE-069 together with the items below.

Tests: `trace_projection::tests::spill_gaps_between_occurrences_fence_the_fixed_comparison` (gap inside, before, after and at the edge of the interval; single occurrence).

Not yet (REQ-TRACE-069): positional loss fencing (needs a loss position from capture), previous/current/delta as separate columns, comparison across page boundaries/whole-history queries, Chronological change indication.

## Increment 14 — Previous/current/delta for pinned signals (2026-12-15)

Branch `claude/dev-025-pin-delta` on main `245f206b` (after #471; REQ-TRACE-069 partial).

- `trace_change::signal_row_change` compares one pinned signal of a Fixed row with the row's previous occurrence on the page: `previous→current unit (Δ±d)` for numeric values, value-table text for symbolic values (`Off→Eco`), `Unchanged`, or `Unknown: …` (no previous occurrence, history gap, clock change, undecodable, DBC definition differs, value invalid, signal inactive or missing). The shared `continuity` check keeps the fences identical to the Change column.
- `trace_pins::PinnedRow::change` carries it; pinned rows show it as neutral small text between the value and the age. No source frame in the view means no change line.

Tests: `trace_pins::tests::pins_show_previous_current_and_delta_since_the_previous_occurrence` (numeric delta, enum transition, unchanged, single occurrence, history gap, inactive multiplexed, no definition, absent source).

Not yet (REQ-TRACE-069): previous/current/delta as separate table columns for expanded signal rows, positional loss fencing (needs a loss position from capture), comparison across page boundaries/whole-history queries, Chronological change indication.

## Increment 15 — Change highlighting and Changed only aligned with the visual contract (2026-12-15)

Branch `claude/dev-025-change-contract` on main `ac2d4cf8` (after #472; REQ-TRACE-069 partial). Supersedes the measurement-time duration of increment 10 and the hidden Unknown rows of increment 11, per [TRACE-SEMANTIC](../design/TRACE-SEMANTIC.md) "Changes and timing".

- **Presentation time:** new `trace_change_marks::ChangeMarks` (one entry per message identity of the page) records when the view first shows a newer, changed frame of a Fixed row at the live page; the row is tinted for the chosen duration of display time, with one scheduled repaint at expiry. First sight, paging back (older frames), frames arriving while paged back and frozen views never flash; redrawing does not restart a highlight; decoding happens once per new frame.
- **Durations** Off/250/750/1500 ms (`change_highlight_ms`). A saved `change_highlight_s` of increment 10 is still read and opens as 750 ms; it is saved only in the new form. Deviation recorded: the contract suggests 750 ms as default; existing and new views stay Off until enabled, because the contract marks the values as subject to usability testing and an implicit default would change existing views.
- **Changed only with an explicit Unknown category:** the toolbar selector offers Rows: All / Changed / Changed + Unknown (`changed_unknown`, absent when off). Changed + Unknown keeps rows that cannot be compared, whose Change cell names the reason; unchanged rows are hidden in both.

Tests: `trace_change_marks::tests::highlights_last_for_presentation_time_after_a_live_change`, `tests::changed_only_keeps_changed_fixed_rows_and_refuses_whole_history_queries` (Unknown category), `trace_controls::tests::profile_and_summary_persist_and_older_files_open_as_classic` (ms durations, legacy seconds, Unknown round trip).

Not yet (REQ-TRACE-069): previous/current/delta as separate table columns for expanded signal rows, positional loss fencing, comparison across page boundaries/whole-history queries, Chronological change indication; native usability check of the durations.

## Increment 16 — Clock continuity in change comparisons (2026-12-16)

Branch `codex/dev-025-trace-clock-continuity`, based on main `2a45bdd7` (REQ-TRACE-069 partial).

- The shared `trace_change::continuity` check now rejects a changed clock resolution, a discontinuous timestamp at either endpoint and a timestamp direction that contradicts capture sequence. It uses the existing core `EventTimestamp::delta_ticks` contract and retains the distinct clock-domain error. Fixed row changes, pinned signal changes and reference comparisons all use this check.
- Reference comparisons in reverse capture order remain valid, and equal ticks remain comparable. Incompatible observations report Unknown rather than a misleading change or unchanged result; no capture or recording semantics change.

Regression fixtures: `comparisons_reject_clock_boundaries_for_rows_pins_and_references` and `comparisons_accept_equal_ticks_and_reverse_reference_order`. Local Rust toolchain/checkout unavailable; CI evidence pending. No requirement or task promotion.

Remaining: positional upstream loss and reference history-gap fencing, DBC revision/stale-value qualification, whole-history and chronological comparisons, separate previous/current/delta columns, native acceptance.

### Next increments

1. Migrate the native workflow checks and switch the new-widget default to Semantic.
2. Remaining row context actions (Compare); pin quality/timing (REQ-TRACE-063/065).
3. Protocol-provider semantic grouping (UDS transactions, REQ-TRACE-064) with DEV-039.
4. Extend the Trace View contract (signal/identity fields, hierarchies, settings UI) and qualify reload/over-budget behaviour natively with DEV-026.

## Chronological Change column increment (2026-12-16)

Branch `codex/dev-025-trace-chronological-change`, based on main `5ca06e9c`. REQ-TRACE-069 partial; coordinate with #477 (clock-boundary comparison safety) before final combined verification.

- Semantic, Combined and Raw Chronological profiles offer the existing Change column; Classic and provider-specific column sets are unchanged. Per-profile visibility controls still apply. The column is not a sortable/filterable key.
- On the bounded page path, only while Change is shown, a single pass associates each occurrence with the preceding observation of its full raw message identity (source, logical channel, identifier/format, direction, CAN frame format and RTR state). This happens before local view filters or display sorting. Existing spill-gap fencing and comparison semantics are reused. First occurrences and unavailable predecessors remain Unknown. The projection uses a page-local map of distinct identities, does not decode in that pass and never reads additional history.
- Whole-history query results still have no predecessor evidence and report Unknown, rather than comparing adjacent sorted/filtered rows. Changed-only and presentation-time highlighting remain Fixed-only. No capture, recording, runtime or persisted-schema changes.

Regression fixtures: `trace_projection::tests::chronological_previous_uses_full_identity_and_survives_display_sort`, `tests::chronological_change_column_uses_capture_order_before_view_filters` and the extended profile column fixture. Local checkout DNS and Rust toolchain unavailable; exact-head CI pending. No requirement or task promotion.

Remaining: bounded predecessor lookup across page boundaries and whole-history queries; explicit upstream loss/revision fences; separate Previous/Current/Delta columns; native and sustained-load qualification.

## Structured signal comparison values (2026-12-16)

Branch `codex/dev-025-trace-signal-comparison-values`, based on main `26172876`. REQ-TRACE-069 partial. Integrate after #477 (clock continuity) and #481 (chronological page comparison).

- `trace_signals::SignalValue` retains the unrounded decoded physical value alongside the existing display strings. Numeric deltas use the decoded floating-point values, not the rounded text. If rounded endpoints would conceal a nonzero delta, the compact transition displays the unrounded endpoints.
- `trace_change::compare_signal_entries` returns borrowed previous/current values, unit, typed numeric or symbolic delta and raw-value change state. Both existing message summaries and signal-pin comparisons consume this model. Differing signal names/units, invalid or nonfinite values, and nonrepresentable numeric deltas are not comparable. Existing frame-continuity checks remain separate and unchanged in this branch.
- Regression fixtures: `signal_comparison_preserves_unrounded_physical_delta` and `signal_comparison_separates_symbolic_and_incompatible_values`; existing comparison/pin tests retained. This prepares separate Previous/Current/Delta cells but does not yet add columns or change the persisted layout. No capture, query, recording or runtime changes.

Verification: static review only; local cargo/rustfmt unavailable and clone DNS failure reproduced. Exact-head workspace, desktop and applicable platform CI required. No requirement or task promotion.

## Combined integration checkpoint (2026-12-16)

The three source heads passed their individual applicable CI checks (see STATUS.md). Candidate #477 combines all three histories against current main `73588082b197873e22641a7c3ef10cb8759d8bb5`; combined CI still required. Separate expanded-row columns and whole-history comparison remain open.

## Expanded signal comparison columns (2026-12-16)

Stacked on combined #477 `660ad5db`, branch `codex/dev-025-trace-expanded-comparison-columns`. REQ-TRACE-069 partial.

- When the built-in profile displays Change, expanded decoded signal rows show a child table with a fixed-height Signal/Previous/Current/Delta header and separate cells. Hiding Change restores the original compact signal lines and skips previous-frame decoding. No new persisted layout field. The minimum child-table width is 480 logical points plus the existing indentation; narrow views use horizontal scrolling.
- Previous means the compatible previous occurrence on the loaded page, not the pinned reference. Reuses the shared clock, identity and known spill-gap fences. Missing/inactive/invalid values and incompatible units remain explicit; symbolic transitions have no numeric delta. Numeric differences use the shared unrounded comparison model. A zero physical delta with different raw value is labelled raw changed.
- The current and predecessor are decoded once per visible expanded block, subject to the existing child-line bounds. Cached data-line counts exclude the optional header; layout reserves exactly one extra virtual line. Existing selection and typed drag/drop remain on the signal-name cell. No acquisition, recording, query or public SDK changes.

Regression fixtures: `trace_signals::tests::separate_comparison_cells_show_numeric_symbolic_and_unknown_values`, `trace_signals::tests::comparison_header_counts_as_one_virtual_line_without_changing_cached_count`. Static source review only; compile, formatting, Clippy, tests, native desktop and layout gates pending. No requirement or task promotion. Cross-page/whole-history comparison, individually configurable comparison columns, reference-based child cells, positional upstream-loss and decoder-revision fencing remain open.

## Fixed whole-history predecessor evidence (2026-12-16)

Branch `codex/dev-025-trace-fixed-history-predecessor` from main `aba67396`, REQ-TRACE-069 partial. The previously independent #477/#481/#483 are integrated through merge `d5a3f596`; #486 is integrated through `92ff3a41`.

- Fixed aggregates retain the immediately preceding observation of the full raw identity, before view filtering or sorting. The immutable query result holds at most one copied predecessor per admitted Fixed identity (at most 65,536, additionally limited by the existing result cap). Materialised row stats carry that evidence with the exact current row, including cached/frozen pages and live RAM append results. No synchronous history read or decoding is added to the renderer. Known spill gaps fence comparisons; a failed disk scan invalidates existing pairs and the next transition from each pre-failure aggregate. Existing clock/identity checks apply. Chronological query results do not acquire predecessors in this increment.
- The added aggregate, retained predecessor map and page-stat payload are bounded; query retained and peak-index estimates include the new aggregate and map storage. No change to capture/recording, query ordering, filter meaning, incremental scan cadence or persisted layout. Changed-only remains explicitly unavailable for whole-history queries until implemented before result pagination.
- Fixtures: Fixed predecessor equivalence across sorted, filtered result pages against brute-force projection; spill-gap rejection; live append/full query predecessor equivalence; desktop query-row propagation and unknown on gap. Exact-revision workspace/native CI required. Manual native acceptance and reference-rate performance remain unverified. No requirement or task promotion.

Remaining: bounded Chronological predecessors across history and plain page boundaries, full-history Changed-only filtering, positional upstream loss and DBC revision fences, individually configurable columns and reference-based expanded cells.

## Table readability and default columns (2026-12-21)

- Sequence and Delta ID+ch are opt-in in every built-in profile and mode (owner direction, DEV-DEC-060). Semantic/Combined/Raw store switched-on columns as `shown_chronological`/`shown_fixed`; Classic stores `sequence`. While Sequence is hidden, the first column is the focusable selection, drag and bookmark cell, and a third click on a sorted header restores sequence order. The standalone `--demo-workspace`/`--preview` fixture keeps Sequence on because its native checks identify rows by it.
- Fixed: Delta ID+ch showed only "—" in Semantic and Combined because the calculation was tied to the Classic layout.
- Quantities are right-aligned, text left-aligned, headers follow their column; bus-event rows use the same alignment. Spare pane width goes to Interpretation and Change. Change and Reference show their full text on hover. Missing and unchanged values are muted.
- Expanded signals use a compact, left-aligned table so Delta stays on screen; unchanged deltas and previous values are muted.
- Combined shows Time, Channel, CAN ID, Name, Dir, (Fixed: Cycle,) DLC and Data by default (DEV-DEC-061); the other columns are opt-in per mode, and Change is opt-in in every profile. The Summary selector appears only with the Interpretation column. Rows have no vertical grid lines.
- Expanded rows are a table with Signal, Value, Raw (exact signal bits in hexadecimal, two's complement for negative values) and Bits (`start|length` in DBC notation). Hovering shows the decimal raw value and byte order. Fixed rows, and chronological rows while Change is shown, replace Value with Previous, Current and Delta.

## Add signals from the context menu (2026-12-21)

- **Add to Graphics/Numeric** lists the measurement widgets docked on the current page. On a message row it then offers each DBC signal or all of them; on an expanded signal it adds that signal, or the whole Ctrl/Shift selection when the click is inside it. The entry is disabled with a reason when the page has no such widget.
- The request uses the same `drop_bindings` validation, limits and result notice as a drag from Trace. It changes only the bindings of the chosen widget.
- Selected signal lines keep their highlight when the pointer leaves them.
- Manual check on Linux/X11 with the demo project: one signal to Graphics, two selected signals to Numeric, values shown while measuring.

Not yet: dragging a whole message or a pinned signal row onto Graphics/Numeric; native drag walkthrough.

## Payload bytes of a clicked signal (2026-12-27)

- A click on any cell of an expanded signal line selects the signal and fills its bytes in the Data column of the message row. The Inspector fills the same bytes under Payload and lists them as **Payload bytes**, counted from 0 as in the DBC. Until now only the signal name could be clicked.
- Whole bytes are filled, also for a signal of a few bits; the Bits column gives the exact position. Intel and Motorola signals over several bytes are filled without a gap.
- In Fixed the selected signal stays selected in newer frames of the message. In Chronological it belongs to the exact frame. Nothing is filled while the multiplexor of the shown frame selects other signals; a short payload fills only the bytes it has.
- A click on a message row or Ctrl+click on the selected signal removes the fill.

Not yet: signals of J1939 multi-frame messages, whose bytes are spread over several frames; single signals in the Interpretation column; the signal list of the Inspector.

## Columns computed by plugins (2026-12-22)

Branch `claude/sleepy-ride-33z2h5`, DEV-026/DEV-025, REQ-TRACE-067 partial, REQ-PLG-004/012. Experimental, no SDK freeze. Until now a plugin view could only choose and rename host fields.

- **Contract:** a column is a host `field` or a typed `value` (boolean, integer, number with unit and decimals, text). At most 8 value columns per view. The action `trace_view.rows` receives the view ID and up to 64 CAN frames as one CXB2 chunk and returns one typed cell per value column; a cell may be not applicable or invalid with a reason. A reply with a wrong count, type or size is rejected as a whole. See the [native SDK README](../../sdk/native/README.md#trace-views).
- **Authorization** ([DEV-DEC-086](DECISIONS.md)): the package must declare `receive_capture`; an activated plugin then receives the displayed frames without a further question. No capture subscription is opened and nothing can be transmitted.
- **Rendering:** only displayed frames without a known value are requested, on the plugin's worker thread, at least 50 ms apart and never while a user command waits. Results are cached (4,096 frames per view) until another command of the plugin runs. A pending cell shows `…`; a Fixed row keeps its previous value muted meanwhile. After three failures in a row the requests stop until the next plugin command or activation. While Follow scrolls faster than values arrive (about 1,000 frames/s in the manual check), Chronological cells stay pending until the Trace is paused or slower.
- Search and copy use computed values. Sorting and filtering by them are not offered; file export contains frames, not columns.
- A plugin with only Trace Views no longer needs `panel.describe`.
- SDK: `canexus_trace_view.h`, C example `trace-view` and `trace_rows` in the Rust helper crate.

Tests: `canexus-core/tests/plugin_trace_views.rs`, `trace_only_plugin_computes_columns_without_further_consent`, `plugin_columns_need_no_extra_consent_and_never_block_user_commands` (real native plugin in the Plugin Manager), `plugin_columns_request_displayed_frames_and_draw_their_values`, `trace_values::tests`, `sdk_trace_view_computes_columns_through_the_panel_session` (separately compiled C package).

Not yet: sorting, filtering and grouping by computed values, hierarchies, settings editor, status/detail descriptors, Ethernet rows, frame access in the access audit, performance measurement, native Windows walkthrough.

## Observers (2026-12-27)

Branch `claude/charming-dijkstra-xjhjuw`, DEV-025/DEV-026, REQ-TRACE-074 partial ([DEV-DEC-103](DECISIONS.md)). Until now the Trace knew the DBC, UDS, J1939 and XCP by their own types and in a fixed order.

- **Contract** (`canexus_core::observer`): `observe` returns name, role, status and optionally a symbol of a frame, `detail` one line of text. Names are copied without heap allocation, because a sort by name asks for every frame of a recording. Text made by an observer is cut to 96 bytes.
- **Built-in observers:** DBC (`dbc_observer.rs`), XCP (`xcp_names.rs`), UDS and ISO-TP (`canexus-plugin-uds/src/observer.rs`), J1939 (`j1939_frames.rs`), CANopen (`canexus-plugin-canopen/src/observer.rs`, see below). `trace_observers.rs` is the only place that lists them and combines their answers.
- **Combination:** the topmost observer that knows a frame gives the name, and the topmost that has a text gives the Interpretation. The DBC only names; role, status and symbol come from the topmost protocol. A second protocol is not asked.
- **Colors:** good is green with a check mark, caution is the warning color, bad is red with a tinted row. A request has the accent color; transport and data are muted. The tooltip of the symbol names the observer. New: the status also applies to a frame that a DBC names.
- **Symbols:** without a choice of the observer the Trace takes the symbol by role and status. An observer can choose one of 15 (`Symbol`); a status that is not neutral is then drawn as a small mark beside it. UDS uses this for SecurityAccess and Authentication (key), TesterPresent (pulse), ECUReset (power) and the services that move memory or flash (memory).
- **Side view:** the eye button in the Trace toolbar opens **Observers** in the place of the filters: left, right, above or below. Each observer can be switched off and moved: an open eye means on, a closed eye with a muted title off. The button counts the ones that are off. The setting applies to both modes of the view, to its name filter, search, sort and export, and is saved with the view.
- Off means: names, symbols, colors and texts of this observer disappear. No row does. Expanding a row, filters by signal, the Change column and the Inspector still use the DBC and show the protocol details.
- The **XCP** button is separate: it leaves out XCP frames (DEV-DEC-091).

Tests: `observer::tests` (Core and UDS), `trace_observers::tests`, `an_observer_chooses_the_symbol_and_the_status_stays_visible`, `without_the_observer_only_the_dbc_describes_a_transfer`. Looked at under Xvfb with an ASC file of UDS frames (dark, 1700 × 950): colors, symbols, tooltip, order, UDS off.

Not yet: native Windows walkthrough. Plugins and CANopen as observers followed on the same day, see below.

## CANopen as an observer (2026-12-27)

Branch `claude/charming-dijkstra-xjhjuw`, DEV-025, REQ-TRACE-074 partial. A positive SDO response is green, an SDO abort and an EMCY are red.

- **When:** CANopen uses ordinary 11-bit IDs, so an ID alone proves nothing. A channel counts as CANopen after two equal heartbeats of a node in a row, a boot-up followed by a heartbeat, or an SDO request with an answer to the same object. Then its earlier frames get names too, and a finished name filter or sort by name runs again. No setting is needed; the side view switches the observer off.
- **Frames** on the usual IDs of CiA 301: NMT commands, SYNC, TIME, EMCY, PDO 1–4, SDO, heartbeat and boot-up. The Interpretation shows the abort code, the EMCY class with the error register, or the data of an expedited transfer.
- **Block transfers:** their data frames start with a counter that looks like a command. The capture worker therefore notes where each block transfer starts and ends; frames in between are named as such and are never green. At most 1024 per node are kept. Older SDO frames of that node are then all shown as block transfer, except aborts.
- UDS and plugins come first in the default order, a DBC still gives the name.

Limits: a block transfer that already runs when the capture starts or that continues after a capture gap is not recognized. PDOs and SDOs on configured IDs, node guarding and PDO contents need the EDS and are not named. The SDO response is not checked against its request; the CANopen Network Explorer does that.

Tests: `observer::tests` in `canexus-plugin-canopen`, `canopen_answers_are_colored_once_the_channel_shows_canopen`, `a_recognized_canopen_channel_updates_a_finished_name_filter`.

## Plugins as observers (2026-12-27)

Branch `claude/charming-dijkstra-xjhjuw`, DEV-025/DEV-026, REQ-TRACE-074 partial ([DEV-DEC-104](DECISIONS.md)). A native plugin can name and judge frames like a built-in protocol, for example show an answer in green only if it belongs to the last request. Experimental, not a frozen SDK.

- **Contract** (`canexus_core::plugin_host::trace_observer`): `trace_observer.describe` returns title and description, `trace_observer.observe` takes up to 64 frames and returns name, role, status, optional symbol and text per known frame. Every reply is checked and rejected as a whole. See the [native SDK README](../../sdk/native/README.md#trace-observer).
- **Way of a frame** (`external_observers.rs`): the capture or replay worker copies it into a ring of 16384 frames, next to the J1939 transfers. The desktop passes up to 1024 frames at a time to the plugin's own worker; displayed plugin columns and clicks of the user go first. Gaps, seeks and loops of a replay reach the plugin as a restart.
- **Answers** are kept per exact frame, at most 131072 per plugin and 16 MiB of text; the oldest go first. Views, name filter, search, sort and export read them like those of a built-in observer. A name filter or a sort by name runs again when answers arrive, at most once per second.
- **Side view:** an active plugin appears under its title and can be switched off and moved. A warning says when it is not active, has stopped after three errors in a row, or missed frames.
- **Fixed mode:** a row keeps the answer to the previous frame of its message until the plugin has judged the new one.

Limits: a plugin activated later starts with the last 16384 frames; play a longer recording again to color it completely. Plugins end with the measurement, so its very last frames can stay without an answer. A minimized window that does not draw passes no frames. A plugin judges a frame once, so it cannot change an earlier one.

SDK: `canexus_trace_observer.h`, C example `trace-observer` and `trace_observe` in the Rust helper crate.

## Message timing of a frame (2026-12-29)

REQ-TRACE-070. The Inspector has a section **Message timing** for the selected frame, and the tooltip of a Status cell shows the same (`trace_timing.rs`):

- cycle time of the DBC, measured mean, shortest and longest period, mean deviation, jitter, timeout state with its limit and rule, received frames and gaps;
- or the reason why there are none: no cycle time in the DBC, a transmitted frame, nothing measured yet, a frozen or paged-back view.

The values are those of the Bus Statistics table (DEV-032), for a measurement and for a replay; the Trace calculates nothing. They describe the message since the start of the measurement, not the selected frame. View filters do not change them. A channel that falls completely silent keeps its last state, as in Bus Statistics.

A transmitted frame no longer takes the state of the received message with the same ID.

Tests: `trace_timing::tests`, `dbc_cycle_times_become_rows_with_period_statistics`.

## Changes of diagnostic messages and in filtered views (2026-12-30)

- A frame of a diagnostic request or answer (UDS over ISO-TP) is compared with the same place in the last such message: an answer with the last answer to the same request, in the fixed and the chronological Trace. Before, it was compared with the frame before it on the same identifier, which carries another part of the message, a flow control frame or another service, so that nearly every byte counted as changed.
- The Change column gives the changed bytes of an answer of several frames at its last frame, counted within the message. The other frames say that the answer is compared there. "the same request was not sent before" means that there is no earlier answer in the history. "Response pending" is no answer.
- A single frame is treated like this only if it belongs to a request with an answer. ISO-TP messages of other protocols still compare frame by frame.
- The Change column of a chronological view with a filter or another sort order compares with the frame that was before on the bus, also if the filter leaves that one out. Hiding XCP counts as a filter. Before, it always said "no previous occurrence". The search reads back at most 262,144 frames of the history in memory; a row whose frame before is older than that or only on disk still says so.
