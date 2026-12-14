# DEV-025 — Launcher V2 layout and form-menu input repair (2026-12-13)

Base: main `a0d571796` (#412). Branch `claude/festive-brahmagupta-yu6xdv`. Scope: project launcher layout (REQ-UX-018/019/020), empty work-area guidance (REQ-UX-025), and a page/widget menu input defect (REQ-UX-021/022). No change to project storage, measurement, capture or command authorization.

## Defect found during native inspection

Under Xvfb with real X11 pointer input, the page-strip **+** popup, the page context/"Manage page" menus and the **Widgets** catalog closed as soon as the user clicked into their text fields (egui default `CloseOnClick`). Creating a page or searching the widget catalog was therefore impossible with the mouse. The existing AT-SPI workflow focuses fields programmatically and did not detect it.

Repair: shared `components::form_menu` / `form_context_menu` use `CloseOnClickOutside`; submenus inherit it through the root menu configuration. Every action in these menus already closes explicitly with `ui.close()`; clicking outside or Escape still dismisses. The **+** form focuses the page file name on opening and accepts Enter. Regression test `form_menu_stays_open_when_its_text_field_is_clicked` fails with the previous `ds::menu` and passes with `form_menu`.

## Launcher

Two-pane layout following `docs/design/reference-screens/png_welcome_launcher` (candidate V2, not an accepted specification): product mark, purpose and version; START section with full-width icon actions *New project* (Ctrl+N) and *Open project* (Ctrl+O) that select the existing form; the existing create/open form in a card; Application Settings and About at the pane bottom; searchable Pinned/All recent rows with monospace path, Pin/Unpin and Remove icon buttons (accessible names unchanged) and an error-tinted *Not found* state. Below 760 logical points the panes stack. A launcher menu bar (File, View with theme/density/settings, Help) and status bar (state, theme · density) replace the two unlabelled stacked buttons. Ctrl+N/Ctrl+O route through the existing checked `NewProject`/`OpenProject` commands; nothing on the launcher starts measurement. Accessible names used by the X11 and Windows UIA workflows are preserved (`New project`/`Open project` toggles, `Project file`, `Search recent projects`, `Pin`/`Unpin`, `Remove from recent`).

Shared chrome rows gained a horizontal GutterSm inset (heights unchanged). The empty main work area shows centered guidance (no pages, all pages detached, or "<page> is empty. Add widgets from the Widgets menu."); the page-strip status text is unchanged.

Not adopted from the reference: detected-interface card, per-project channel/DBC badges, last-opened dates, Plugin Manager and Documentation links — they need data or routes not yet provided by the launcher model.

## Evidence (this container, Linux x86_64, Xvfb 1400×860, software GL)

| Check | Result |
|---|---|
| `cargo fmt --all -- --check` | passed |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | passed |
| `cargo test --locked --workspace --all-targets` | passed, 2302 tests, 0 failed (before final contrast/test additions; affected unit tests re-run) |
| `test_x11_workflow.py --project-start` (release binary, Python 3.12 AT-SPI) | passed |
| `test_x11_workflow.py --setup-workflow`, `--floating-panels` (release binary) | passed; the debug binary timed out on AT-SPI replies in this container, release passed |
| Native screenshots | [dark](DEV-025-launcher-v2/launcher-dark.png), [light](DEV-025-launcher-v2/launcher-light.png), [no pages](DEV-025-launcher-v2/no-pages-hint.png), [empty page](DEV-025-launcher-v2/empty-page-hint.png) |

Light-theme inspection found dark text on the selected primary action; fixed by forcing on-primary-container text/icon colour (white on #1D4ED8 in both themes).

Not verified: Windows UIA/keyboard, Wayland, high DPI, Comfortable density screenshots, screen-reader narration, screenshot regression baselines. Exact-head CI is required. No requirement promoted; DEV-025 remains In Progress.

## Independent review follow-up (2026-12-13)

A separate reviewer agent (read-only, different model) reviewed `569c398`. Fixed in the follow-up commit:

- Launcher Ctrl+N/Ctrl+O no longer act while Application Settings or a plugin confirmation is open, or while a text field has focus.
- "Manage widget" (title field) now uses `form_menu`. Its two ComboBoxes are replaced by bounded inline choice lists: egui keeps one open popup per viewport, so opening a ComboBox inside a menu closed the menu (pre-existing defect, reproduced by a unit test before the change). Regression test `form_menu_keeps_open_while_an_inline_choice_is_selected`.
- Setup-panel precedence restored: a recent-history edit is applied before close/reload, as before.
- Recent entries whose manifest is not a readable file are labelled "Unavailable (retry to open)" again (the cause may be permissions or a disconnected drive, not only absence).

Local: fmt, `cargo clippy -p canexus-studio --all-targets -D warnings`, `cargo test -p canexus-studio --all-targets` (943 passed) and project-state validation passed.

## Dock tab strip theme (2026-12-13)

With the System theme preference, Craft-next resolved its own System mode to Light while egui resolved Dark (no OS theme under Xvfb), so the dock tab strip was near-white inside the dark shell ([before](DEV-025-launcher-v2/dock-tabs-system-before.png), [after](DEV-025-launcher-v2/dock-tabs-system-after.png)). `craft_next::root_appearance` now receives egui's resolved theme each frame. Test `dock_tab_and_title_fill_follow_dark_and_light_tokens`; `cargo test -p canexus-studio --all-targets` 944 passed. Not verified against a real OS system-theme switch on Windows/Linux desktops.

## Workspace chrome round (2026-12-13)

Compared against `png_live_can_trace_dark` / `png_empty_workspace` (candidate V2):

- Global toolbar (REQ-UX-019/024): Save shows "Save Project" and "Save Project*" when dirty; Start shows icon + "Start" and "Running" while capturing (text cue, not colour only); Record… uses secondary styling, Stop recording destructive; command palette entry right-aligned with Ctrl+K. Accessible names unchanged; widths reserved for state labels so neighbours do not shift ([running](DEV-025-launcher-v2/toolbar-running.png)).
- Widget chrome: the redundant "Title  Maximize  Close" text row is replaced by one slim row with a drag handle (accessible name = title) and Maximize/Restore and Close icon buttons (names "Maximize <title>", "Restore <title>", "Close widget <title>"). The Craft-next host exposes no tab-strip action slot, so the icons sit directly below the tab strip.
- Trace (REQ-UX-025): new project-first Trace widgets start with the filter editor collapsed; restored widgets with active filters still open it. With the editor collapsed and filters active, a one-line "N active" chip with Clear filters stays visible. No "Active filters: 0" row ([after](DEV-025-launcher-v2/workspace-trace-after.png)).

Combined local evidence on the integrated branch: workspace Clippy `-D warnings` and fmt passed; `cargo test -p canexus-studio --all-targets` 948 passed; release X11 AT-SPI `--project-start`, `--setup-workflow`, `--floating-panels`, `--trace-filters`, `--trace-live` passed. Not verified: Windows UIA, `test_x11_keyboard.py` (times out waiting for the initial window in this container, also on the unmodified binary), dark/DPI variants of the new chrome, nonzero-loss rendering. Known follow-ups: reserved empty status strip above the Trace header (~28 pt); the page detail row below the page strip ("page | N widgets  Manage page …") has no V2 counterpart; the status bar can still clip long capture diagnostics while running.

## Trace status overlay and minimal status bar (2026-12-13)

Owner direction (2026-12-13): the status bar stays minimal; counters and capture details belong in the Bus Statistics widget; application messages get a dedicated Write Console widget (separate change).

- Trace: the reserved status strip between the Trace toolbar and the table header is removed. Loss, unseen-count, query, gap, selection and bookmark feedback render in a display-only foreground overlay at the right end of the header; it reserves no layout space and pointer input passes through, so sorting and column resizing keep working while feedback is shown. Tests: `live_status_changes_do_not_move_trace_controls_or_table` (zero idle gap at 340/900 pt, geometry unchanged when status appears) and `trace_status_overlay_lets_header_clicks_through` (fails with an interactable overlay). Limitation: while shown, the overlay visually covers the right part of the header text; the loss hover explanation is not reachable through the overlay (the text cue remains).
- Status bar (project-first, REQ-UX-024): state, the accepted/loss counter label (accessible text unchanged for the X11/Windows scripts, fixed-width slot), "Loss detected" cue, nonzero Trace evicted, recording, Diagnostics, theme·density. Receiver queue and shared batch peaks moved to a new "Capture" section in Bus Statistics; Managed RAM moved to the counter tooltip and Diagnostics menu. Clicking the counters opens Bus Statistics. No rate is shown because none is tracked ([running](DEV-025-launcher-v2/trace-strip-status-minimal.png), 1400 pt, nothing clipped).

Not verified: overlay with real loss/search text on screen, the click-to-Bus-Statistics path and the Capture section in a screenshot, Windows scripts.

## Page strip actions in one row (2026-12-13)

The separate detail row below the page strip ("page | N widgets  Manage page  Move widgets  Manage widget") is folded into the page strip row: tabs and "+" on the left, the page summary and actions right-aligned. When the tabs would get less than 240 pt, the actions collapse into one "Page" menu (`form_menu`), so tabs keep priority. Accessible names ("<Page> | N widgets", "No project pages yet", "+") are unchanged ([wide](DEV-025-launcher-v2/page-row-wide.png), [narrow 760 pt with overflow menu open](DEV-025-launcher-v2/page-row-narrow.png); screenshots taken before the status bar change). No new unit test; the existing width-variation render test passes. Not verified: narrow detached-window strip, keyboard/Windows accessibility scripts.

Combined local evidence for this round (Trace overlay, minimal status bar, page strip row): workspace Clippy `-D warnings` and fmt passed; `cargo test -p canexus-studio --all-targets` 950 passed (7 ignored); release X11 AT-SPI `--project-start`, `--setup-workflow`, `--floating-panels`, `--trace-live`, `--trace-filters` passed on the combined build (`--trace-preferences` passed on the build before the page strip change). One of four `--trace-live` runs before the page strip change failed in the keyboard header-sort step (Tab skipped "Sequence ↑"); three reruns passed; not root-caused, recorded as a possible flake to watch in CI.

## Write Console

Owner-directed widget `builtin.write_console` (DEV-DEC-030). Verified on the Linux developer host only; this is not native Windows, accessibility or DPI qualification.

- Model (`write_console.rs`): bounded ring buffer, eviction count, per-severity counts, severity/text filter, clear, copy text; unit tests pass.
- Renderer: headless `Context::run_ui` tests assert the empty state "No messages yet.", row rendering with a severity text cue in light and dark themes, and filtered/empty-filter states.
- Feed: layout messages, application/capture errors, project save feedback and errors, project open/close, measurement start/stop, recording start/stop/failure and acquisition-loss transitions, sampled once per GUI frame; no acquisition-thread access.
- Script output: lines split across chunks, stderr severity, flood summary and bounded outbox covered by unit tests (no real Python run in these tests).
- Screenshot under Xvfb (software GL, debug build, dark, default density; two Info rows after opening a project): `DEV-025-launcher-v2/write-console.png`.
- Integration review: severity and source are now fixed-width, left-aligned, truncating columns (source hover shows the full name), so messages align across rows. Release-like check in the real app (debug build, light): Write Console added from the Widgets menu, measurement start/stop recorded as Info rows ([columns](DEV-025-launcher-v2/write-console-columns.png)). Not verified: a real Python run with mirroring on, recording and loss events on screen.
- `canexus.write` wiring (DEV-DEC-030 path 2): the script controller drains `ScriptEngine::read_messages` (up to 256 per pass) with the output on every pass and once more after the streams finish, maps info/warning/error to the console severities, and adds one Warning note per newly dropped batch. Shown regardless of "Mirror script output". Unit test `explicit_script_messages_ignore_the_mirror_and_report_drops_once`; real CPython test `real_python_write_reaches_the_console_without_mirroring_print` (ignored by default, run locally with `--ignored`: passed) asserts that `canexus.write` lines arrive in order while `print` output is not forwarded with mirroring off. Workspace `cargo test --all-targets`: 2331 passed, 0 failed.

## Folder picker race (2026-12-13)

PR #413 CI (`desktop (ubuntu-24.04)` on `9c8ada18`) failed in X11 `--project-start` with "folder picker did not resolve the selected folder" and the picker showing "No such file or directory": the intermittent local failure seen earlier this round. Root cause: while the picker read its initial folder, the Location field was disabled, so text typed in that window was partly lost, and a finished scan overwrote whatever the field held. Fix: Location stays editable during a scan; a finished scan only replaces the field if it was not edited since the scan started; Go during a scan is queued and started when the scan ends (still one folder worker at a time). Tests `typing_during_a_folder_scan_survives_and_go_is_queued`, `an_unedited_location_follows_the_scanned_folder`. Release X11 `--project-start` passed 4/4 runs with the fix; exact-head CI pending.

## Script Manager and Graphics V2 polish (presentation only)

Revision: branch `ux/scripts-graphics` (base 48ad3e42). Platform: Linux X11 (Xvfb, software GL), release build, light theme, compact density, 1400x860. Synthetic UI fixture, not native OS or accessibility qualification.

- Script Manager (`script-manager-after.png`): the two loose text lines are one compact Warning status line (execution-selection note moved to hover); the reference toolbar keeps its field and buttons, and "Remove selected reference" is Destructive only when it can act, Quiet otherwise; the empty state is a centered call to action explaining how to add an existing Python file. The list/run panel layout is unchanged (no two-column split, to avoid behavior changes).
- Graphics (`graphics-after.png`): the full-width drop box is gone. The whole widget body is a quiet drop area (hairline outline, egui highlights it during a drag; typed payload still revalidated before mutation). The empty plot shows a centered "No signal bindings. Add signals in Signal Explorer." plus the drop hint. The toolbar is one row: Follow live, a touching Overlay/Lanes pair, quiet Fit all / Fit Y axes / Reset view, Measure visible range, and the window width right-aligned with the Wheel/Drag/Click hint as its tooltip (the window value lags one frame because it is measured after the toolbar).
- Not verified: drag highlight with a real Explorer drag, populated plot toolbar screenshot, dark theme screenshots (headless render tests cover both themes), `--project-start` X11 phase (folder picker step fails identically on the unmodified base binary in this environment).
## Measurement Configuration V2 layout (2026-12-13)

Presentation-only restructuring of `builtin.measurement_configuration` toward the V2 candidate topology reference; no new behavior and no new data.

- One `WidgetToolbar` row: title, "Saved configuration" / "Edited configuration · not saved" chip (full text on hover), the add flow (New logical channel + Add channel) when channels exist, and compact Undo / Redo / Discard buttons. The long visible labels were shortened; their accessible names ("Undo channel edit", "Redo channel edit", "Discard channel changes") are unchanged.
- Sections use the launcher's uppercase small section label: LOGICAL CHANNELS (token table with type in MonoSm and a colored assignment status, property editors as tonal cards), HARDWARE / LOCAL ASSIGNMENTS (mapped/unmapped/ambiguous/stale and discovery count as compact status chips, per-channel mapping editors unchanged), VECTOR CAPTURE PLAN.
- The safety statements are one concise line ("Mappings do not authorize transmission. A valid plan does not establish hardware availability, reservation or TX readiness."); "No transmit permission is saved." moved into the status chip hover.
- Empty state: one message plus the unchanged "New logical channel" field and "Add channel" button; the redundant plan/"declares no logical channels" lines are hidden.
- The store path is one MonoSm truncated line with the full path on hover.
- Preserved accessible names: New logical channel, Add channel, Unsaved measurement channels; save or discard before physical capture., Measurement channels saved in canexus.toml, Save mapping, Discard mapping draft, Remove mapping, Remove channel, Set data bitrate, Nominal bit/s, Data bit/s, All channels, Discovered Vector channels, Saved assignment topology.
- Screenshots (Xvfb, software GL, debug build, light, compact): [before](DEV-025-launcher-v2/measurement-config-before.png), [empty after](DEV-025-launcher-v2/measurement-config-after.png), [one unsaved channel after](DEV-025-launcher-v2/measurement-config-channel-after.png) (integrator capture; the agent's two-channel capture showed the launcher and was dropped).
- Checks: `cargo fmt --all -- --check`, workspace Clippy `-D warnings`, `cargo test --locked -p canexus-studio --all-targets` (925 passed, 8 ignored in the main test binary, including the new `measurement_configuration_renders_empty_and_populated_layouts`); release X11 AT-SPI `--setup-workflow` and `--project-start` passed.
- Not verified: dark theme and comfortable density, Windows accessibility scripts, DPI scaling, narrow widget widths, the V2 node-card topology (the existing saved topology collapsing section is kept as is).

## Functional walkthrough fixes (2026-12-13)

- Measurement menu: the frame-source ComboBox closed the menu when opened (egui keeps one popup per viewport), so the capture source could not be changed from the project-first Measurement menu. The menu now lists the sources inline ("Frame source of the next capture", "Virtual CAN / CAN FD (demo)", "Vector (XL)"); the standalone toolbar keeps the ComboBox. Checked under Xvfb: choosing Vector (XL) opens Device setup and starts discovery. No automated regression test (the control is part of the app shell).
- Status bar while recording: the recording line ("Recording: N frames, filtered, KiB, segments, lost (…), unacknowledged → <directory>" plus telemetry) clipped at 1400 pt. It is now "Recording: N frames · X KiB" with " · M lost" only when nonzero; full counters, telemetry and destination are in the hover text. The X11 pattern `Recording: N frames` is unchanged.
- Known follow-ups from the walkthrough: DBC, recording and Python reference inputs need typed paths (in-app file picker in progress); a missing Vector driver message is shown three times in Device setup.

## In-app file picker (branch `ux/file-picker`, base 0043eab3)

Every file input needed a hand-typed path. New dependency-free `file_picker.rs` (no native dialogs) adds a "Browse…" secondary button (accessible names "Browse DBC files…", "Browse recordings…", "Browse Python files…") next to Signal Explorer "DBC file", "Recording path" and Script Manager "Python source". The picker is inline below the field, same layout as the project folder picker: Location + Go (editable during a scan, Go queued, one worker at a time), Up, folder rows navigate, file rows highlight, "Use this file" or double-click confirms. Listing is bounded to 512 entries with a visible notice, read on a background thread, errors shown. Filters are case-insensitive: `.dbc`; `.pcapng/.asc/.blf/.mf4` plus "Use this folder" for segment directories; `.py`. Choosing only fills the text field; Load DBC… / Open recording… / Add reference keep their behavior and validation. Start folder: the field's folder if it exists, else the project folder (scripts; DBC uses the folder of the project's first DBC), else the last used folder, else home (candidates are tried on the worker). Script picks are converted to a slash path relative to canexus.toml using the project's `resolve_literal` rules; a file outside the project shows an error and the field is left unchanged.

- Tests (`file_picker::tests`): extension filtering, bounded listing, directory+file mode, start-location fallback, relative-path conversion inside/outside, queued navigation during a scan, missing-folder error, headless render.
- Screenshot (release build, Xvfb, light, compact): [file-picker.png](DEV-025-launcher-v2/file-picker.png) (DBC picker, `engine.dbc` selected).
- Not verified: Windows, the recording and script pickers on screen, double-click confirm in the real app, screen reader output of the overridden accessible names.

## Device setup, Signal Explorer counters and Graphics overlay cue (2026-12-13)

- Device setup: a failed Vector discovery is shown once; the per-channel mapping section shows "Available after a successful Discover." instead of repeating the driver error.
- Signal Explorer: the decoder counter line is a compact row, "Decoded N" with the full counters on hover, plus a warning chip "N decoder issues" only when queue drops, decode errors, out-of-order or clock-mismatch counts are nonzero (normal ring eviction is not an issue). Test: `decoder_issues_exclude_normal_ring_eviction`.
- Graphics: in Overlay mode the cue "independent Y scales" was drawn as two lines in the 58 pt Y-axis gutter and overflowed into the plot. It is now drawn vertically and centered along the Y axis, with "indep. Y" as the fallback for short plots; it is omitted when even that does not fit. Screenshot (release build, Xvfb, light, compact, demo DBC, Throttle live): [graphics-overlay-y-cue.png](DEV-025-launcher-v2/graphics-overlay-y-cue.png).
- Checks: workspace Clippy `-D warnings`; `cargo test -p canexus-studio --all-targets plot` (24 passed, 1 ignored). Not verified: dark theme, DPI scaling, Windows.

## Live-to-offline walkthrough: last recording and replay slider (2026-12-13)

Walkthrough on the release build (Xvfb, light, compact, virtual demo source): load demo DBC → plot Throttle → Start → Record… → Stop recording → stop capture → File › Open recording setup → Open recording… → Replay → Graphics shows the replayed signal.

- Measurement setup › Recording: after a successful run a "Last recording" button fills "Recording path" with that run's segment directory (hover shows the path). Failed or still running runs are not offered. The path field is 200 pt wide so "Open recording…" no longer wraps in the default setup window. Test: `only_a_completed_run_is_offered_as_the_last_recording`.
- The replay position slider and the Vector sample-point sliders use the new `components::slider`: egui paints the rail with the inactive widget fill, which equals the `surface-container` fill of the replay bar, so the rail was invisible (only the handle showed, like an unlabeled checkbox). The rail now uses the control outline and the played part the primary color. Test: `slider_rail_contrasts_with_chrome_rows_in_both_themes`.
- Screenshots: [recording-open-last.png](DEV-025-launcher-v2/recording-open-last.png), [replay-graphics.png](DEV-025-launcher-v2/replay-graphics.png).
- Checks: workspace Clippy `-D warnings`; `cargo test --locked -p canexus-studio --all-targets` (938 passed, 8 ignored in the main binary). Not verified: dark theme on screen, Windows, DPI scaling, MDF4 recordings in this flow.
- Signal Explorer: the unlabeled measurement-widget target ComboBox is now the labelled `components::combo` "Plot in" (accessible name linked to the label); the explanatory sentence moved into its hover, saving one row. Screenshot: [signal-explorer-plot-in.png](DEV-025-launcher-v2/signal-explorer-plot-in.png).
- Trace: Data and Name cells are drawn left-aligned with a small inset (`left_aligned_cell`). `add_sized` had centered the label's text-sized rect inside the cell, so short Classic payloads ("12 34") floated mid-column while truncated FD payloads started at the edge. The whole cell stays the click target and carries the cell text as its accessible label; the hover still shows the full value. Test: `short_and_long_payload_cells_start_at_the_same_edge`. Screenshot: [trace-data-left-aligned.png](DEV-025-launcher-v2/trace-data-left-aligned.png).
- Page strip summary uses the singular "1 widget" (X11 workflow pattern updated).
- Checks for the two items above: workspace Clippy `-D warnings`; `cargo test -p canexus-studio --all-targets` (938 + new test passed); release X11 AT-SPI `--trace-live`, `--trace-filters`, `--trace-preferences`, `--project-start` passed. `--trace-columns` fails locally ("initial Trace headers should match defaults", no headers observed) with this build and identically with an earlier build from before this round, so it is pre-existing and not part of CI; root cause not investigated yet.

## Trace table fill, bounded inline editors and `--trace-columns` repair (2026-12-14)

- The last visible Trace column (Data by default) widens to fill the pane (`stretch_last_column`). Presentation only: the stored width is unchanged and wins when the columns are wider than the pane, which then scrolls horizontally as before. FD payloads now show about 40 bytes at 1400 pt instead of 10. Test: `last_trace_column_fills_the_pane_without_shrinking`. Screenshot: [trace-data-fills-pane.png](DEV-025-launcher-v2/trace-data-fills-pane.png).
- Inline Trace editors (filters, columns, column widths, when the pane is too narrow for the side editor) scroll within at most half of the pane and always leave 96 pt for the header and rows (`inline_editor_limit`); before, an open Columns editor could push the table out of a short pane. Test: `inline_trace_editors_leave_room_for_the_table`.
- `test_x11_workflow.py --trace-columns` had been failing locally before this round (no Trace headers observed). Root causes, all in the script, none in the app: header and spin-button queries compared the localized AT-SPI role name ("push button" on this AT-SPI version) instead of the existing `normalized_role()`; width spin buttons were ordered by x only although the narrow side editor now wraps them over three rows; the width editors sit below the visible part of each side editor when two Trace panes share the window, so their off-screen coordinates fell into the other pane; a stale node during the spin query aborted the run. The script now uses `normalized_role()`, orders spins in reading order, scrolls each side editor before reading widths (`reveal_trace_width_editors`) and retries a stale query. Result: `--trace-columns` passed locally, including the process-restart half.
- Bus Statistics: "CAPTURE" and "CHANNELS" use the shared uppercase section label; the shared batch peak, soft target and hard ceiling use the largest fitting binary unit ("soft target 6.6 GiB" instead of "6892859.8 KiB"). Test: `byte_sizes_use_the_largest_fitting_binary_unit`. Screenshot: [bus-statistics-sections.png](DEV-025-launcher-v2/bus-statistics-sections.png).
- Checks (release build, Xvfb): `--trace-columns`, `--trace-live`, `--trace-filters`, `--trace-preferences`, `--project-start`, `--setup-workflow`, `--floating-panels` all passed with the Trace fill and inline-editor change; workspace Clippy `-D warnings`; `cargo test -p canexus-studio --all-targets`. Not verified: Windows UIA scripts, DPI scaling, dark theme on screen.
- PR #417 CI `desktop (ubuntu-24.04)` failed once at `--project-start` ("folder picker did not resolve the selected folder", "No such file or directory") on the merge of main into the branch, while main itself and local runs of the same build passed. Cause in the script: `enter()` typed immediately after the AT-SPI `grab_focus()`, which egui applies in its next frame, so Ctrl+A/BackSpace and the start of the path could reach the previously focused "Project name" field and leave only the tail of the path, a nonexistent relative folder, in "Location". `enter()` now waits until the entry reports focus and verifies the entry text equals the typed value (up to three attempts).
