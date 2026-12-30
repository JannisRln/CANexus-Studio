# DEV-025 — Application shell integration

Base main: `b677ec2b41e4f602966803acc4168b3387f9634c` (includes #372).
Branch ownership: central shell (`main.rs`), common widget insertion menu and its originating-window adapter. DEV-025 remains In Progress. No capture, TX, measurement, recording, plugin lifecycle, or Python runtime changes.

## Native delivery

- Classical root menus (File, Edit, View, Measurement, Widgets, Tools, Help). Edit is explicitly disabled until a focused-widget edit-command contract exists. Existing standalone demo fixtures retain their setup/layout/Help access controls.
- Project-mode toolbar retains the existing checked start/stop, recording and command palette actions; source configuration, theme and redundant setup controls move into menus. Project save is **temporarily and explicitly layout-only**, pending unified save; no claim of REQ-UX-023 compliance.
- Common built-in and currently registered native plugin catalog uses existing WorkspaceCommand::AddWidget, type-specific per-page capacity, project cap, fresh instance IDs and the existing selected destination tab. Both root and detached pages resolve their own active page. Existing palette actions for Bus Statistics and Access & Audit use the same insertion path in projects. No second runtime or registry.
- Root page navigation and runtime status use separate bottom panels. Detached page windows expose the same Widgets catalog, a bottom page strip and real capture/loss summary. Existing other native dock behavior remains unchanged.
- Root diagnostic menu exposes current project, capture, spill and resource messages and retains explicit RAM rejection and queue loss counters outside the scrolling detail area. No notification history, acknowledgement or invented telemetry.

## Traceability (implementation only; verification pending)

| Requirement | Implementation | Evidence / status |
|---|---|---|
| REQ-UX-014, REQ-CMD-001/006 | main.rs checked menu actions, project new/open and plugin manager registry entries | Existing palette tests plus new project command discoverability/availability test; Partial |
| REQ-UX-015/016, REQ-UX-022 from #370 | project_pages.rs shared catalog, main.rs root and detached routing | New originating-page, unique ID, active tab and workspace cap test; updated X11 first-run workflow; Partial pending native plugin permissions and multi-window checks |
| REQ-UX-021/024 from #370 | native bottom panels, global toolbar/menu separation, explicit diagnostics and acquisition loss | Native resize, keyboard focus, layout stability and screenshot evidence outstanding; Partial |
| REQ-UX-019/027 from #370 | Existing shared egui/Craft visual components; no competing colors, icons or density metrics | V2 component sizing, both themes/densities, high DPI and native qualification blocked on #371; Open |
| REQ-UX-023 from #370, REQ-PROJ-011 / ADR-014 | Existing checked layout save only; honest temporary label | Unified project save service and Ctrl+S pending; Open |
| REQ-UX-004/009/013/017, ADR-012/013 | Existing workspace transactions and native page viewports retained | Real OS widget floats inside project pages, backend capability and complete detached command/menu parity remain open. Existing embedded fallback not qualified; Partial |

## Integration contracts

- #370 owns launcher/page tab internals and requirement additions. Shared files project_pages.rs and the X11 startup workflow require reconciliation; do not overwrite page navigation changes. This branch removes old Add widget menu blocks and leaves the existing page-control interface available. The branch does not copy #370's requirements or launcher code.
- #371 owns visual token mapping, icons, density metrics and native component qualification. Shell consumes existing shared visuals until those interfaces are available. No palette or token modifications.
- Unified Save owner supplies the shared project service. Replace the temporary layout-only action and its label together with the dispatcher/palette and shortcut bindings. Do not equate layout persistence with saving channel drafts.
- No separate Property Inspector or plugin lifecycle; existing adapters retained.

Design references: DESIGN.md, docs/design/design-tokens.json, docs/design/README.md, html-reference/empty_project_workspace_dark/code.html, html-reference/page_context_global_widgets_menus/code.html, html-reference/live_can_trace_workspace_dark/code.html, html-reference/detached_pages_floating_windows/code.html, components/component_button/code.html and components/component_tabs/code.html. The PNGs are reference renders, not native screenshots. No visual match is claimed.

## Qualification

The connector session can read and write GitHub but has no local clone/network or Rust toolchain/display. Rustfmt, Clippy, locked builds, workspace tests and native GUI checks have not run locally. Check actual branch HEAD CI and correct any failures before review/merge. New tests are authored, not yet executed. Manual native high-DPI, theme/density, accessibility, actual multi-window keyboard, plugin insertion, overflow and capture continuity evidence remain required. Do not merge before the integration dependencies and evidence are resolved. Shared STATUS/BACKLOG updates deferred to integration per development workflow to avoid concurrent overwrite.

## V2 integration continuation (2026-12-11)

- Integrated main `81e10718` (including #370, #371 and #378) into this branch without replacing the launcher, PageStrip component or native Page creation/selection transactions. Previous shell head `d5577d67` passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718587539), [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718587452) and [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718587455) before that integration.
- Root menu, global toolbar, status and detached shell use the shared scoped V2 component adapters. Root project toolbar uses the shared native vector icons and accessible names. The global catalog uses shared menu/button/text-field styling for both window origins. PageStrip uses the already integrated #370 implementation. No independent token file or palette. Standalone fixture controls and default legacy docking remain unchanged pending #379.
- Added user-local `shell-preferences.json`: versioned and bounded, explicit theme/density choice, group order and visibility, responsive overflow. Hidden/overflow groups remain reachable; recording/capture commands still use their existing services. Atomic local file replacement uses one background writer at a time; concurrent changes coalesce; errors surface in diagnostics. No settings are written into ECU projects. Tests cover order/overflow, duplicate group rejection, preference round trip and project-directory protection. A crash or immediate exit before the asynchronous write completes may lose the last preference change; no project data is involved.
- #379 is the active mandatory Craft-next host/docking cutover and owns the real runtime/RootEnv. Do not mount Craft-next components in the legacy host or add another renderer. Reconcile this branch with its final main revision, then adopt the installed host and its shared Craft components. No new dependencies introduced here. Density changes explicitly use the shared preference API; manual theme/DPI and layout stability remain unqualified.
- #374 still owns unified project save; the action remains honestly layout-only. REQ-UX-019/021/022/024 and REQ-CMD-001/006 are further implemented but not fully verified. Native floating, full detached command parity, unified save, notification history and native V2 qualification remain open.
- Intermediate CI on `2ee773b1` and `78a7755c` passed project-state checks but reported Rustfmt differences; applied the actual formatter output from the Windows run [48767017891](https://github.com/JannisRln/CANexus-Studio/actions/runs/48767017891). Exact latest revision still requires full formatting/Clippy/build/tests/native acceptance. No local Rust tooling or network clone available.

## Keyboard shortcuts (2026-12-29)

REQ-CMD-001/003 (partial), REQ-CMD-002 (stable names), REQ-CMD-005; [DEV-DEC-153](DECISIONS.md). View > Application Settings > **Keyboard** lists every registered command with its key. Click the key and press the new one; Delete removes it, Esc keeps it, Default restores it. Apply puts the changes into effect in all windows.

- Possible keys: a function key, or Ctrl with a letter, both also with Shift. Ctrl+Alt is left out because it is AltGr. Digits and signs are left out because they depend on the keyboard layout.
- A key has one meaning. If another command has it, the list names that command and offers **Use it here**. Keys that a view or the UI library handles itself (copy, find, undo, bookmark, command palette, F6, Ctrl+Q) are reserved, with their purpose.
- Menus, tooltips, the command palette and the hint of an empty Trace show the key in effect.
- A key runs the same checked command as the menu. Without effect it says why. Behind a dialog only commands that stop something run. While the user types, a text field keeps its Ctrl keys except those that save or stop.
- The local settings file keeps only the differences, by the stable name of the command, for example `"commands": {"keys": {"recording.start": "Ctrl+Shift+R"}}`. Nothing is written to the project.

Not included: keys for plugin commands and for views, shared presets in the project.

### Commands for pages (2026-12-30)

REQ-CMD-001. **Next page**, **Previous page** and **Page 1** to **Page 9** show a page of the main window. They have no key at first, can get one like every command, and can be steps of a macro. The number is the place in the page strip, so the same keys work in every project; after moving a page, its number is another one. After the last page comes the first. Pages in windows of their own are not counted. The command palette lists the pages by their names, with the key.

Code: `page_for` in `project_pages.rs`. Test: `pages_are_shown_by_place_and_by_direction`.

Code: `keymap.rs`, `keymap/editor.rs`. Tests: `keymap::tests`, `keymap::editor::tests`, `changed_keys_are_kept_with_the_other_settings`, `a_changed_key_runs_its_command_and_the_start_page_only_opens_projects`.

## Macros (2026-12-29)

REQ-CMD-004, REQ-CMD-001 (partial); [DEV-DEC-154](DECISIONS.md). A macro runs commands one after the other, with waiting times between them, for example: start the capture, wait 3 s, start the recording, wait 60 s, stop the capture. View > Application Settings > **Macros** creates and changes them. They start from Tools > Macros, from the command palette or by a key set under **Keyboard**.

- Each step runs the checked command of the menu, so a macro can do nothing that the menu refuses. Commands that ask the user something or change the project (new, open, discard, restore the layout) cannot be steps, and a macro cannot start another one.
- A step whose command is not possible yet waits for it up to 30 s, then the macro ends with the reason. A step whose result already exists, such as Start capture during a capture, is skipped.
- One macro runs at a time. The status bar shows its step and **Stop macro**. A stop command of the user (capture, transmission, recording) and closing the project end it too. What it started keeps running unless the command stops it.
- The Write Console logs the start, every command with its step, skipped steps, the end and the reason for ending early (source "Macro").
- Limits: 32 macros, 64 steps, one hour for one wait. Macros are local settings: `{"name": "Short recording", "steps": [{"run": "measurement.start"}, {"wait_ms": 3000}]}`.

Not included: conditions and repetition (a [Python script](DEV-042-script-engine.md) or a [trigger](DEV-041-desktop-trigger-panel.md) does that), commands with arguments, plugin commands.

Code: `macros.rs`, `macros/editor.rs`, `advance_macro` in `main.rs`. Tests: `macros::tests`, `a_macro_has_a_key_like_a_command`, `a_macro_runs_commands_of_two_modules_in_order_and_logs_them`, `a_stop_by_the_user_also_ends_the_macro`, `a_macro_waits_behind_a_dialog_and_does_not_start_with_an_unknown_command`.

### Macros of the project (2026-12-30)

REQ-CMD-005; [DEV-DEC-171](DECISIONS.md). In Tools > Macros the arrow behind an own macro puts a copy into the project, or replaces the one of the project with the same name. The menu then lists **In the project** and **On this computer** separately. The command palette shows the macros of the project with "(project)".

- A click starts the macro, with the same checks for every step as for an own one. Opening a project never starts one. The tooltip lists the steps.
- A key is never shared. **Copy macro** opens the settings with an own copy, to change it or give it a key.
- Like every change of the project, sharing and deleting are written with **Save Project**, also during a measurement, and undone by discarding the changes.
- A macro that cannot be read stays in the menu with the reason and does not keep the project from opening. One with a command that this version does not have is refused before its first step.

Each macro is one file, `canexus/macros/<id>.toml`, at most 64 per project. `[discovery]` can name other folders with the key `macros`. Example:

```toml
schema_version = 1
id = "short-recording"
name = "Short recording"
steps = [{ run = "measurement.start" }, { wait_ms = 3000 }, { run = "measurement.stop" }]
```

Code: `macros/shared.rs`, `macro_menu` in `main.rs`. Tests: `macros::shared::tests`, `a_macro_of_the_project_runs_with_the_same_checks_and_can_be_copied`.
