# DEV-025 — Design Reference V2 integration

Status: In Progress. Native token/theme/density increment; native acceptance pending.
Base: `b677ec2b41e4f602966803acc4168b3387f9634c` (includes PR #372 original Stitch V2 assets).
Owner direction: 2026-12-11. The owner requested design-system release; integration is authorized subject to technical verification. This does not certify native acceptance, promote proposed requirements, or independently approve the proposed light signal overrides.

## Source and precedence

Read [DESIGN.md](../../DESIGN.md), [design-tokens.json](../design/design-tokens.json) and the resolved [screen and component index](../design/README.md). PR #372 imported 13 PNGs, 13 screen HTML files and five component HTML files. HTML is illustrative only. Accepted requirements and ADR-012/013/014 govern native toolkit, workspace lifecycle and project persistence. Preserve the approval status of all proposed choices.

## Integration API

- `design_system::configure_theme(ctx)` initializes both native theme styles with Compact density without selecting an OS theme. The JSON is embedded and parsed once into typed colors/metrics; no runtime network or external file lookup.
- `Density::{Compact, Comfortable}.metrics()` supplies logical table row, title, global/widget toolbar, control, icon and padding metrics. `configure_density(ctx, density)` updates both theme styles; `density_choices(ui)` is shared by the root theme menu and showcase. Do not multiply by pixels-per-point. Existing table virtualization must explicitly adopt the metrics in the widget owners' increments. The `current_density(ctx)` accessor and `dock_style(ui)` adapter share the configured profile with Craft.
- `success_color(visuals)` and egui's shared visual roles are the native semantic source. The active/focused state uses a 2-point primary outline, a technical mapping decision pending native qualification. The shared `dock_style(ui)` builds on Craft `DockStyle::from_ui`, mapping title/tab heights, icon size and tab surfaces for both main and secondary workspaces and the showcase; no second docking/theme library.
- `toolbar_icon` remains the existing accessible native button/geometry path and now scales to the shared density. Preserve tooltip, accessible name, disabled reason and command semantics.
- `reference_signal_color(slot, light)` returns the V2 hue of a signal, in the light theme with the darker emerald, amber and cyan of `light_signal_overrides`. The production plot uses it in both themes with circle/square markers for the repeated groups, so a signal keeps its hue when the theme changes. The owner accepted this on 2026-12-26 ([DEV-DEC-091](DECISIONS.md)); it replaces the former light palette. Native qualification of the light strokes remains open.
- The standalone showcase now exercises the shared density selector and production toolbar icons alongside existing native controls and a labeled reference-palette preview. A separate interactive Craft docking fixture uses the same production adapter and demonstrates Trace and synthetic plugin tabs; it does not load a plugin or persist layouts. Full native floating and plugin integration qualification is still open.
- PR #370 owns launcher/page strip and proposes REQ-UX-019–027. Coordinate shell, inspector and widget migration through this API. DEV-042 is integrated in the base; no runtime, script behavior, capture or project persistence changes here. Density selection is session-local in this increment; local preference persistence is not implemented.

## Contrast analysis (sRGB relative luminance, white/near-black V2 data canvas)

| Signal | Light original | Light proposed | Dark original |
| --- | ---: | ---: | ---: |
| Blue | 3.68 | unchanged | 5.06 |
| Emerald | 2.54 | 5.48 | 7.33 |
| Amber | 2.15 | 5.02 | 8.66 |
| Magenta | 3.53 | unchanged | 5.27 |
| Violet | 4.23 | unchanged | 4.39 |
| Cyan | 2.43 | 5.36 | 7.66 |

The three proposed replacements pass the 3:1 essential graphics threshold numerically on the specified Light canvas. The owner accepted them on 2026-12-26. Actual composited native strokes, anti-aliasing, color-vision assessment and visual qualification remain pending. The 13 imported PNGs were inspected; they are illustrative, not native screenshots. The light graphics reference has original low-contrast strokes and a misleading mixed-unit axis; retain the existing actual plot axis semantics.

All six projected normal/semantic text colors reach >=4.5:1 on the five tested opaque surfaces (minimum Light 4.67, Dark 4.69). Dark neutral outline drops to 2.89/2.53 on high/highest surfaces; decorative dividers are exempt, essential active/focus edges use the primary accent instead. Disabled-state compositing and selected-state native rendering still require actual interaction tests. Numerical values are not an accessibility conformance claim.

## Deviation register

| Source / state | Native decision | Status / verification |
| --- | --- | --- |
| DESIGN.md typography candidates | Keep bundled egui defaults, project V2 logical font sizes; no downloads or CDN | Font redistribution, coverage, tabular digits, weight/line-height fidelity and owner approval open |
| Light plot corrections | Used in the production light theme since 2026-12-26 | Accepted by the owner ([DEV-DEC-091](DECISIONS.md)), numerical contrast tested; native visual/performance qualification open |
| Native button states | Tonal neutral selection with accent outline, shared egui style and existing vector icons | Mapping and contrast tests added; keyboard focus and disabled composite verification open |
| Density | Common control/icon/font spacing applied in both styles; expose explicit engineering geometry metrics | Production table rows, shell heights, page tab dimensions and local preference persistence still need per-owner migration |
| Craft components | Central Craft DockStyle projection and interactive showcase fixture | Full shared component audit/adaptation, real plugin integration, notifications and DnD qualification open |
| Product mark (`hub` symbol in welcome and title bar) | Own "C" mark shaped like a dominant CAN bit, defined in `app_icon.rs` and used for all windows, executables and packages | Owner decision 2026-12-22; Windows shell check and trademark search open |

## Traceability

| Requirement / task | Evidence | Status |
| --- | --- | --- |
| REQ-UX-007, REQ-UX-014, DEV-025 | Existing native controls and names, shared V2 theme/density mapping, contrast tests | Partial; native keyboard, screen reader and DPI gates open |
| REQ-UX-015/016/017/018, ADR-013/014 | Existing lifecycle and project semantics preserved | No new behavior claim |
| REQ-UX-019–027 (PR #370) | Shared candidate tokens and component handoff | Pending integration/qualification, not promoted |

## Required native acceptance

Capture actual native screenshots with exact commit, OS/backend, scale, logical/physical dimensions, theme, density and fixture state. Compare to the indexed Stitch V2 PNGs and retain separately reviewed native baselines. Verify Windows/Linux X11/Wayland as supported, 100/150/200% DPI, narrow windows, keyboard/focus, AccessKit, disabled/selected/hover states, plot performance, native docking and floating, plugin widgets and measurement responsiveness. Existing native smoke scripts remain the starting point.

Local Git network checkout and Rust toolchain are unavailable in this session. No Rustfmt, Clippy, build, Rust tests, native screenshots or benchmark pass is claimed. Exact-head workspace and native CI must run and be reviewed before merge. DEV-025 remains In Progress.

## Release verification checkpoint

At `c36cbf45`, [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718936947) failed formatting on Linux and Windows; [native desktop CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718936880) failed compilation of a pre-existing plot palette test after the signature change (E0593/E0599). Both reported defects are addressed in the release preparation commit. Re-run the exact-head checks before integration; native qualification remains open.

## Public Rust integration foundation

The production binary, showcase and integration tests now import the same `canexus_studio` library rather than compiling parallel copies of the design modules. Use `canexus_studio::design_system` and `canexus_studio::toolbar_icons`. `theme_tokens`/`theme_for` expose every theme color role, `TypographyRole`, `Spacing`, `Radius`, `MotionRole`, `Density` and `chrome_metrics` expose the complete typed reference metrics. `native_chrome` in the canonical JSON records the fixed menu/page/status/splitter metrics stated in DESIGN.md. Motion values are metadata, not an idle repaint requirement. Font candidates are metadata until qualified; `TypographyRole::font` uses the existing bundled fallback.

`design_system::components` provides native button variants, toggle, labelled text/search/numeric fields, combo, checkbox/radio, menus/context menus, toolbar and page/status chrome, page tabs, widget titles, small grids and property grids, virtualized row sizing, trees, status/notification/empty state, modal dialog and typed egui drag/drop. These are adapters, not another renderer or business state layer. Actual docking uses `dock_style` and Craft. Caller owns stable IDs, commands, data selection, validation, drag/drop authorization and persistence. The native empty Trace remains a normal table without an onboarding message. Production migration and exact-head native qualification remain separate gates.

Validation: `2fdf30f7` passed workspace formatting and project-state on both platforms; Clippy failed on deprecated `Id::new` in the showcase. The Rust library foundation `e3e6fae3` passed project-state but failed formatting. The subsequent correction applies the CI formatter output, updates the showcase to `Id::unique`, and aligns the shared ID and context-menu signatures with the pinned egui 0.37 API. Exact-head tests are required.

## Expanded shared icons and signal styles

The existing vector icon painter now includes project, measurement, search, widget chrome, status and engineering navigation symbols. All remain native and font-independent; the existing accessible name and tooltip contract applies. The geometry is application-owned, not downloaded Material Symbols or CDN data. The normalized 16-unit coordinates are icon path coordinates, scaled once to the configured logical icon size. The former Light plot fallback (`native_light_signal_fallback`) was removed on 2026-12-26. `signal_style` and `signal_style_for` resolve production color and non-color markers. Dark style identity remains distinct across the current 16-signal selection limit. The showcase includes interactive page selection, toggle, menu, modal and typed synthetic drag/drop; no real service or project mutation occurs.

Validation checkpoint: `5f59520a` passed Rustfmt and Clippy on Windows and Linux and workspace build on Linux. Its Linux library tests reported six passing and two failures due to the egui renderer-less harness dropping unconsumed `TexturesDelta`; the correction explicitly clears the output in both harnesses. The icon/signal extension `b1012671` passed project-state checks but required further formatting. The next commit applies the actual formatter diff and harness correction. No exact-head native qualification claim is made.

## DEV-024 / Craft-next integration

PR #378 is merged into main (`7f1c841c`). This branch integrates that main tree, including its locked egui/eframe/winit updates and temporary legacy docking bridge. The opt-in `craft-next` feature now includes the already-resolved `craft-theme` package at the same revision. The lockfile adds only the direct dependency edge to the existing package; locked Cargo CI must verify it. `design_system::craft_next` constructs the actual Craft ThemeDef, AppSizes, UiTokens and RootEnv appearance from the same embedded Stitch V2 source. The adapter exposes actual upstream component families and a real Craft Button variant mapping for a Craft-installed host. No second authored Craft palette; unmapped roles remain framework-derived and need native contrast review. Do not mount new components in the legacy host without installing the new runtime and establishing its root environment; legacy docking remains intact per DEV-024. Follow-up migration should prefer Craft Button/IconButton/ToggleButton, form/edit/choice, Table, tabs, notices, Inspector and dialog patterns over local adapters wherever they meet requirements. No host or persisted-layout cutover is claimed. Previous head `6259f682` passed workspace CI and Windows recovery; Linux virtual desktop failed Trace filters/cell actions on X11, so native acceptance is not complete.

## CI repair checkpoint

`3c79a4b7` passed workspace formatting and legacy Clippy on Windows and Linux but the opt-in Craft check failed on the missing `Props` trait. Import `Props` and pass an owned label to Craft's `Button` (its borrowed label conversion accepts only static strings). The native X11 trace-filter workflow also failed after clicking `Active filters: 2`: the popup's `Clear CAN ID filter` button was not reachable via AT-SPI. Replace that particular transient popup with an inline disclosure in the existing filter editor. Keep the existing action names, per-column clearing semantics, keyboard activation and Escape/focus return; leave the native test unchanged. A headless regression covers activation and cancellation without modifying filter state. This is a presentation correction, not a change to capture/filter semantics. Exact-head feature and native CI must still confirm the fixes.

## Staged foundation merge boundary

The `a0ff783c` run passed Rustfmt, project-state, Windows native desktop/recovery, script engine and hardware ABI. Workspace Clippy rejected the speculative inline-filter regression's default-then-reassign initialization. The unchanged X11 workflow still failed at the same active-filter action despite the inline disclosure. Therefore that unproven UI repair and the legacy-host-wide V2 activation are withdrawn rather than weakening the native acceptance test. The existing pre-V2 application shell, Trace popup and legacy docking geometry from qualified main `7f1c841c` are restored; the baseline palette and its geometry-preservation tests live explicitly under `design_system::legacy_host`. The expanded icon catalog retains the previous 24-point hit-target minimum. The new public V2 token/component APIs, component showcase, shared engineering signal styles, Craft-next theme and component adapter and feature-enabled CI remain intact. This is a staged foundation, not a native production appearance migration. No existing product filter behavior, layout schema or X11 test is changed. The previous native X11 failure has not been proven fixed until exact-head CI succeeds. Follow-up shell and widget migration must apply V2 on the new Craft host, qualify the interactions, and retire the legacy-host projection instead of evolving it as a parallel design system. DEV-025 remains In Progress.

## Shared control qualification increment (2026-12-12)

Baseline main `268b8015a06758eaa706afeea3e1212664a76c9b`. The actual PR metadata confirms #371, #373, #377 and #379 merged; #374 is a separate open draft. The mandatory Craft-next host from #379 supersedes the earlier staged-host descriptions above. The native acceptance gate remains independent of that cutover.

- `control_outline(theme)` / `control_outline_for(visuals)` derive an essential control edge from existing canonical roles: Light uses `outline`, Dark uses `on_surface_variant`. Both egui inactive controls and the Craft `line.control_edge` pin use that projection; the shared typed drop zone uses it too. Decorative borders/dividers retain their original roles. No authored palette value or proposed Light plot replacement is changed.
- Static sRGB contrast on the nine canonical opaque background/surface roles: Light essential edge minimum 3.51:1; Dark previous outline minimum 2.53:1, new essential edge minimum 4.69:1. On the highest Dark surface, the primary focus role is 5.21:1. These are token-level calculations, not captured native/composited contrast. Disabled, hover, pressed, selected and focus visibility still require actual interaction and platform evidence.
- Shared button style uses the error role for the inactive destructive edge instead of the primary accent; invalid field active stroke keeps the error role and the configured focus width. Existing response, command and accessibility ownership remain with callers. The native showcase uses the shared threshold field, button and table, and adds action/disabled/status samples; no actual measurement or plugin activation.
- Regression tests cover neutral edges/focus against all nine surfaces, Craft projection pins and semantic button states. Existing renderer-less theme/density/scale test retained. Tests are authored, not locally executed. CI must check exact head; the Craft pin test does not alone prove upstream rendered states.
- Reference showcase PNG and relevant component HTML headings inspected; the mockup's WCAG AA label is not acceptance evidence. The native showcase still needs full typography and color role views, side-by-side density comparison, comprehensive Craft component coverage, native screenshots and accessibility/keyboard tests.

### Consumer and acceptance handoff

Use existing `components::button`, `text_field`, `table`, `drop_zone` and `craft_next` APIs. No caller signature changes. New essential neutral control edges should use `control_outline_for` rather than copying colors. Do not use the stronger edge for decorative table separators. #374 owns unified save; #383 Trace, #384 TX/sequence/trigger, #385 measurement mapping, #386 signal graphics/numeric/explorer and #387 plugin/J1939 are independent draft scopes. Coordinate shared documentation merges; do not overwrite their renderer changes.

| Requirement | Evidence in this increment | Remaining gate |
| --- | --- | --- |
| REQ-UX-019 (Accepted) | Shared native/Craft edge projection and semantic control states; regression tests authored | Exact-head CI; productive consumer audit and native theme/density/keyboard/accessibility qualification |
| REQ-UX-026 (Accepted) | Existing typed drop target receives shared edge, no command changes | Native drop preview, cancellation and keyboard equivalent evidence |
| REQ-UX-027 (Accepted), ADR-012 | Native showcase expanded, static token contrast computed | Native Windows/Linux/X11/Wayland, 100/150/200% DPI, resize, detached windows, screenshot and performance qualification |

No requirement status changes. Font candidates remain unqualified and no fonts or dependencies are added. Local Git checkout (DNS resolution) and Cargo unavailable; no native GUI screenshots, benchmark or local Rust check claimed. DEV-025 remains In Progress.

### Font candidate provenance (preliminary, no adoption)

| Candidate | Verified upstream license source | Available formats / documented coverage | Native qualification |
| --- | --- | --- | --- |
| Hubot Sans | [GitHub upstream LICENSE](https://github.com/github/hubot-sans/blob/main/LICENSE), SIL OFL 1.1; reserved name Hubot Sans | [Upstream](https://github.com/github/hubot-sans) variable family | Not tested |
| Commissioner | [Google Fonts OFL](https://github.com/google/fonts/blob/main/ofl/commissioner/OFL.txt), SIL OFL 1.1 | [Upstream](https://github.com/kosbarts/Commissioner) static/variable fonts; Latin, Cyrillic and Greek sets; upstream release notes mention tabular figures | Not tested |
| Chivo Mono | [Google Fonts OFL](https://github.com/google/fonts/blob/main/ofl/chivomono/OFL.txt), SIL OFL 1.1 | [Google Fonts metadata](https://github.com/google/fonts/blob/main/ofl/chivomono/METADATA.pb) identifies variable TTF, monospace, Latin/Latin-ext/Vietnamese, upstream Chivo commit `dc61c468d79781eb5183426e88e844af16cdc3e5` | Not tested |

OFL permits application bundling subject to its conditions, including retention of copyright and license; do not sell the font separately or distribute modified fonts under a different license. Observe reserved font names, notably Hubot Sans. Before owner-approved adoption, pin the exact unmodified font binaries and their license files; verify cmap/metrics (ASCII hex, all decimal digits, umlauts, degree, micro/Greek mu, plus/minus, arrows and engineering symbols), equal digit advances and actual toolkit tabular figures/monospace behavior. An upstream feature or coverage claim does not prove that the pinned egui font rasterizer activates it. Inspect the bundled fonts and fallback chain on Windows, X11 and Wayland at 100/150/200% DPI, including missing-glyph fallback, baseline clipping, numeric column alignment, contrast, cold/idle initialization and installer/offline behavior. No font files downloaded into the product, no runtime CDN and no font adoption or full license/asset inventory claim.


## Continuation: reproducible native showcase profiles (2026-12-12)

- Exact previous head `35cd4ae`: [workspace CI 48987775417](https://github.com/JannisRln/CANexus-Studio/actions/runs/48987775417) passed both project-state jobs and failed Rustfmt on Linux and Windows. The actual Linux formatter output in job [150675118217](https://github.com/JannisRln/CANexus-Studio/actions/runs/48987775417/job/150675118217) requires one import wrap in `design_system/components.rs`. Applied that exact change in `1847cbef`; fresh CI is mandatory.
- `1b590d8` expands the native component example with all ten typography roles using the actual shared `TypographyRole::font`, reference metadata and a representative engineering glyph string. Semantic foreground/background pairs and both canonical density metrics are shown using the shared table/tree APIs. The actual active density and effective pixels per point are displayed, without multiplying sizes manually. The reference sections are collapsed initially so they do not displace the existing smoke regions.
- Example profile arguments: `--theme=system|light|dark`, `--density=compact|comfortable`, and existing `--smoke`. Default remains System/Compact; invalid arguments fail explicitly rather than silently mislabeling a capture. Profile parser tests are added. Theme initialization happens once; the selector updates the preference only on change. No idle performance improvement claimed without measurement.
- Example capture command (interactive, not itself screenshot evidence):

  ```sh
  cargo run --locked -p canexus-studio --example component_showcase -- --theme=dark --density=comfortable
  ```

  For a smoke pass append `--smoke`; smoke checks the existing visible regions, not the full token gallery. Run on the native backend and record build SHA, OS, effective theme, density, pixels per point, window dimensions and screenshot digest. Use the existing screenshot-evidence work in #389 rather than introducing a competing capture pipeline. OS scaling must remain native. No screenshots were captured in this connector-only session.

### Static font-binary evidence

[PR evidence](https://github.com/JannisRln/CANexus-Studio/pull/388#issuecomment-7653645410): exact upstream Git blobs were inspected for Unicode cmap coverage, default hmtx advances, GSUB feature tags and the post fixed-pitch flag.

| Candidate | Upstream Git blob | Missing in the engineering sample | Default digit advance |
| --- | --- | --- | --- |
| Hubot Sans | `7a166d728e2eca2d8019998db1487d9630a15f52` | U+00B5, U+03A9, U+21E7, U+0394 | unequal |
| Commissioner | `9ea68baecf0aa88603fd9b8dc0c01fb2cd57fb69` | U+21E7 | unequal |
| Chivo Mono | `4adcb2908841a8eb16a846bba8fac98e67d74d7e` | U+2192, U+2190, U+2194, U+21E7 | all 600 font units |

All three contain the tnum feature tag; only Chivo Mono had equal default advances over printable ASCII. This is bounded static evidence, not proof of egui feature activation, variable-axis metrics or native fallback/rasterization. No font adoption, vendoring or license changes.

### Remaining production integration gap

Current main `268b8015` still imports `legacy_host::configure_theme` in `crates/canexus-studio/src/main.rs`, invokes it at desktop creation and has an explicit legacy success-color call. The mandatory Craft host already uses the canonical root appearance, while migrated egui subtrees use `native_scope`. Therefore the old projection is still consumed in production and cannot be removed merely because #379 merged. Coordinate root and remaining renderer migration with #374 and the integrator before retiring it; preserve native interaction geometry and qualify the resulting combined host on exact revisions. #390 recording/replay and #389 screenshot QA own separate source scopes. The independent package D #386 reported that same-signal multi-bus traces share one palette slot; keep palette values unchanged and coordinate per-series identity/marker assignment with that owner.

DEV-025 and the accepted requirements remain unpromoted; local DNS and Rust toolchain blockers persist. The new reference sections and parser are authored but not executed or natively verified.

### Measurement channel overview (DEV-025 / DEV-029)

The native overview uses wrapped egui controls, a named search field, shared secondary action and text status cues alongside the topology reference. Filters affect the overview only. Local assignment does not imply hardware readiness. Native DPI and keyboard qualification remain open.

### Trace filter editor (REQ-TRACE-059/060, REQ-UX-025)

The Trace funnel opens a resizable editor. It has no tabs: commands on top, then the used column filters, then the filter groups. The four split-pane icons select left, right, top or bottom. Project Trace widgets retain the preferred edge. Below 740 logical points, a side editor temporarily moves above the table. The requested placement extends the compact Trace reference. The native showcase includes the new icons.

Filter a visible column from the funnel in its header (or right-click, Shift+F10); an active funnel is highlighted. The editor lists a column filter only while it is active or being edited. The funnel-plus icon adds one for any column, also a hidden one, or for a signal value. A header context menu offers those without a visible header under Other filter and opens the editor. Captions and fields align in equal cells: one column in a side editor, several above or below the table. A bar marks an active filter, an error colour an invalid one, and × removes it.

Each named group has a Pass and a Stop list with a rule table (ID, Name, Channel), side by side in a wide editor (DEV-DEC-063). Pass rules of all enabled groups combine; Stop applies across groups. Plain ID rules show the DBC name as a reading aid only; they stay ID rules. Rules arrive by

- drag and drop, or Add selection after selecting source rows,
- the entry field: hex ID (`123`, `18FEF100x`), message or `Message.Signal`, comma-separated, with DBC name suggestions; an unresolved entry adds nothing,
- Add to Pass filter / Add to Stop filter in the Trace row menu, for the clicked row or the whole selection. This uses the first enabled group, else an empty one, else a new one, and enables it. A disabled group with rules is never switched on.

The starter group is off until enabled. Bypass suspends all groups without deleting rules or clearing column filters; the text beside it states the current effect. The group menu sets the channel, copies the group for another Trace, duplicates, moves selected rules here or deletes. After Copy each Trace shows Paste beside + Group. The label at the right states the channel and the number of rules. The rule menu moves between Pass and Stop or removes. A group file that cannot be read is listed with the reason; switched on it lets no row pass. A group that is on but no longer there is named until dismissed, also in the collapsed summary (DEV-DEC-139). The display filter never changes recording.

### Icon-led action buttons (2026-12-16)

Most panel actions were text-only egui buttons, while only the global and Trace toolbars used the shared vector icons. `toolbar_icons::icon_button`/`small_icon_button` now return a regular `egui::Button` whose leading `icon_atom` paints a shared icon in the widget's own text colour, so hover, selection, destructive/primary styling and the disabled fade follow native state automatically; the visible label remains the accessible name and geometry is unchanged in height. `components::icon_button`, `icon_toggle_button` and `icon_menu` expose the same for design-system controls, and `components::button` resolves a conservative leading-verb mapping (`action_icon`: Copy, Delete/Remove, Start/Run, Stop, Save, Add, Reset, Browse/Open, Export, Edit, …); unrecognised labels stay text-only. About 150 explicit panel buttons were converted. Built-in widget kinds carry a type icon in the Widgets menu and the empty-page quick actions; the page strip, More and Diagnostics controls gained icons. Twenty-four new application-owned symbols (copy, delete, edit, arrows, reset, connect/disconnect, target, reveal, import, send, record, expand/collapse, table, gauge, network, pulse, bolt, bars, shield, code, terminal and a distinct properties symbol) extend the existing 16-unit painter; no font, CDN or Material Symbols dependency was added.

Evidence: Linux local `cargo fmt --all -- --check`, workspace Clippy `-D warnings` and `cargo test -p canexus-studio --all-targets` (1091 + 36 passed) on the branch; Xvfb screenshots of the start screen, an opened project and a Trace page reviewed visually. The legacy `--preview` host keeps its text-only workspace/setup rows (retired with DEV-024 parity). Native Windows, DPI, Light-theme and accessibility qualification remain open; no requirement promotion.

#### Follow-up: owner-requested chrome polish (2026-12-16)

Owner decision (chat): move widget actions into the tab strip, replace the two Trace mode buttons with one toggle (as in established bus analyzers) and apply the other proposed polish items; the legacy `--preview` host stays unchanged.

- Widget actions (drag grip, Maximize, Close) now render in the Craft-next group header after the tabs (`DockPanels::group_header`, `HeaderPlace::end`), so the separate chrome row is gone for docked widgets; a maximized widget, shown without tabs, keeps the old row for Restore. The grip carries the same `PageDrop::Widget` payload as before.
- Trace mode: one icon toggle (`ToolbarIcon::FixedMode`, accessible name "Fixed"/"Comparison Fixed", selected in Fixed mode). The AT-SPI and X11 workflow scripts press it again instead of the removed "Chronological" button.
- Export now draws its arrow leaving the tray (Import enters it), so it is distinct from Live (arrow onto a bar).
- Project-first status strip: measurement state with icon, muted counter names, the accepted count emphasized and loss counters in warning colour only when non-zero; "Loss detected" carries a warning icon. Text and accessible name are unchanged.
- Trace Data cells without payload display a muted `RTR` or em dash; the cell value used for copy, filters and export stays empty.
- The global toolbar labels Stop like Start.

Evidence: local Linux fmt, workspace Clippy and `canexus-studio` tests passed; Xvfb screenshot of a capturing Trace page reviewed. The X11/AT-SPI native jobs only run in CI; native Windows and accessibility qualification remain open.

#### Follow-up: XCP widget redesign (2026-12-16)

Owner request (chat): the XCP Measurement & Monitor widget still looked like a prototype; follow the candidate references in `docs/design/xcp-screens` and `docs/design/xcp-workspace.md`. Presentation only; no XCP state machine, TX authorization, DAQ or identity gate was changed, and accessible names of existing actions are kept.

- New shared components: `section` (titled card with header band, optional step badge or icon and right-aligned status), `card_columns` (side by side when wide enough, otherwise stacked), `property_rows`, `status_chip`, `note`, `check_item`, `empty_state_with_icon` and `icon_page_tab`.
- XCP widget: icon tabs, status chip for the mode, a one-line ECU/channel/route/firmware context, a "CAN route" card with explicit state, "Device and firmware" card, side-by-side "Measurement draft" and "Offline draft check" cards (the check is a semantic checklist with a highlighted next step and a primary "Open ECU session"), cards for the packet monitor (capture facts as property rows), signal preview and physical ECU session, and a two-card Virtual ECU (fixture status/controls and the simulated value).
- Fix: the dock can lay a group header out more than once in one pass; the widget header actions now take a per-repeat id scope, removing the "Second use of widget ID" overlay that appeared on several XCP tabs.

Evidence: local Linux fmt, workspace Clippy and `canexus-studio` tests (1091 + 36 passed) and project-state validation; Xvfb screenshots of all XCP tabs reviewed against the rendered references (dark theme). Not covered: populated ELF/packet states with real firmware, Light theme, DPI, Windows and native accessibility qualification.

#### Follow-up: XCP workflow guidance and on-demand details (2026-12-21)

Owner request (chat): XCP pages showed information permanently that is only needed on demand, and the workflow was not comprehensible. See DEV-DEC-055. The Session Manager shows step pills (done/current/pending, painted with a fixed size so they wrap) and a Next line with at most one primary action. Secondary facts use the shared `hint` icon with hover text and accessible name; configuration groups use collapsing headers whose title carries the summary and that are forced open while incomplete. Not covered: Light theme, DPI, Windows and native accessibility qualification.

#### Follow-up: independent XCP tool widgets and XCP page template (2026-12-16)

Owner request (chat): per REQ-XCP-UX-001 the XCP tabs become independent widgets; the Widgets catalog opens an XCP submenu with the XCP widgets and an XCP Workspace, a page preconfigured for XCP.

| Requirement element (REQ-XCP-UX-001/002) | Implementation | State |
|---|---|---|
| Optional editable XCP page template | Widgets > XCP > "XCP Workspace (new page)" adds an ordinary page `xcp` (`xcp-2`, ...) named "XCP Workspace": Symbol Explorer left, DAQ Configuration centre, Session Manager, Packet Monitor, Signal Preview and Virtual ECU below. Fresh widget IDs, saved, renamed, edited and deleted like any page; nothing connects or transmits on creation. | Implemented |
| Session Manager, Symbol Explorer, DAQ Configuration, Packet Monitor, Virtual ECU widgets in the shared catalog | `builtin.xcp.session`, `.symbols`, `.daq`, `.packets`, `.virtual_ecu`, grouped under the XCP submenu; search across the catalog still finds them and the template. Each is a single-tool view of the existing XCP renderer (no tab bar), usable on any page, movable, duplicable and floatable through the shared docking host. | Implemented; native float/redock/save-reopen acceptance (A01) open |
| Calibration Table, Calibration Dataset | Implemented in one widget, the [Calibration Table](xcp-daq-workspace-ui.md#calibration-table) with parameter sets, for scalars; the XCP Array has the same sets for arrays (DEV-DEC-081, DEV-DEC-089, DEV-DEC-090). | Partial |
| Variable Table, Firmware Comparison, Curve, Map, Calibration Controls | No implementation exists yet; no placeholder widgets are offered. | Gap |
| Existing passive Signal Preview | Offered as "XCP Signal Preview" because the tool already exists; REQ-XCP-UX-006 asks plots to use the shared Graphics consumers, so its long-term place needs an owner decision. | Retained, decision open |
| Combined "XCP Measurement & Monitor" | Removed on owner direction (DEV-DEC-041, no pre-release compatibility); saved instances of `builtin.xcp.monitor` show as unavailable. Every XCP widget now has exactly one fixed tool; the tab bar and tab-switching buttons are gone. | Removed |
| Shared context between widgets (REQ-XCP-UX-002) | XCP widgets on the same page and ECU context share route, firmware, logical channel and measurement draft at runtime (`xcp/link.rs`); each widget still persists the full set, so a widget moved to another page keeps working. A widget whose saved set differs stays independent until "Use page settings" is pressed; a fresh widget joins silently. Session Manager hands a probed PID to linked Signal Preview widgets. Project-owned ECU sessions with stable logical IDs remain open. | Partial |

Evidence: local Linux fmt, workspace Clippy and `canexus-studio` tests (1102 + 36 passed, including template validity, catalog grouping, single-tool kinds, page linking and explicit adoption); Xvfb check of the XCP submenu, template creation and live route sharing between DAQ Configuration and Session Manager. Not covered: save/reopen, float/redock in a native window, Windows, Light theme, DPI and accessibility.

#### Follow-up: persistent widgets, minimize and explicit delete (2026-12-16)

Owner decision [DEV-DEC-045](DECISIONS.md): every created widget keeps its identity and settings until the user explicitly deletes it.

| Element | Implementation | State |
|---|---|---|
| Portable model | `WorkspacePage::minimized` (page file key `minimized = [ids]`) plus `anchors`; every widget is docked exactly once or minimized; anchors must name a minimized widget and another widget of the page. Commands `MinimizeWidget`, `RestoreWidget`; `RemoveWidget` deletes docked or minimized instances; page duplication remaps minimized IDs. | Implemented |
| Tab chrome | Grip, Minimize, Maximize, More (⋯). The maximized chrome row offers the same. No one-click close. | Implemented |
| More menu | Rename… (modal, validated, Enter/Cancel; from draft #493), Duplicate, Delete… (confirmation naming the widget). | Implemented |
| Minimized-widget toolbar | Row below the page strip (root and detached windows), icon plus title per widget; click restores the widget, context menu offers Restore/Rename/Duplicate/Delete. Hidden when empty. | Implemented; flyout preview open |
| No silent loss | A panel removed from the dock without a command is captured as minimized. Minimized widgets get no renderer binding or view subscriptions. | Implemented |
| Restore location | `MinimizeWidget` records a `RestoreAnchor` in the page file (`[[page.anchors]]` with `id`, `peer` and, for a split, `axis`, `ratio_per_mille`, `first`): the widget's tab peer, or the adjacent group of its parent split. `RestoreWidget` docks it back as a tab of the peer or splits beside the peer's group, also after reopening. Deleting or moving the peer drops the anchor; restore then uses the page's first tabs group. Nested splits are approximated by splitting beside the neighbouring leaf group. | Implemented |
| Dialogs in detached windows | Rename and Delete open in the window that shows the widget's page; the main window handles the rest. | Implemented |
| Keyboard-only lifecycle | Minimize, the minimized-toolbar restore, More (⋯) and Delete… are reachable by Tab and activated by Space. The delete confirmation focuses Cancel on open, so Space/Enter and Escape cancel; Escape needs that focus because the Craft runtime keeps a bare Escape when egui has no focused widget. Native AT-SPI check `verify_widget_lifecycle_keyboard` in `test_x11_workflow.py --project-start`; unit test `escape_cancels_widget_dialogs_without_a_command`. | Implemented (Linux X11); Windows UIA and DPI checks open |
| TX-owning widgets | Interactive Generator and Transmit show **Sending (n)** in the minimized-widget toolbar while they have active jobs (REQ-UX-028). | Implemented |

Evidence: `canexus-project` tests (new minimize/restore/delete and persistence/validation tests) and `canexus-studio` tests (minimize/restore identity, capture without loss, duplicate and explicit delete, toolbar rendering) passed locally on Linux; Xvfb check of the tab chrome, More menu, rename, delete confirmation, minimize and restore. Native X11/AT-SPI: `packaging/test_x11_workflow.py --project-start` (restart phase, run in CI's desktop job) minimizes Measurement Configuration through its accessible Minimize action, saves and checks `minimized`/`[[page.anchors]]` in the page file, restores it from the toolbar, cancels and then confirms Delete and checks the saved page file; passed locally on Linux Xvfb. Light theme: Xvfb check of the minimized-widget toolbar, tab chrome, More menu and delete dialog (readable; dialog buttons got a gutter). Not covered: Windows, keyboard-only flow, DPI and accessibility tree. Follow-up evidence: model test for split restore, studio tests for former-position restore and dialog ownership by detached windows; Xvfb check of minimize and restore back into a 60/40 horizontal split.


## Database widget production polish (DEV-025 / DEV-029)

PR #500 replaces the initial form list with the production Database workspace, channel-local priority table, library metadata, shared native chrome, search and status filters, and Inspector integration. UI state belongs to the widget; the project draft and runtime activation remain shared. Unassigned resources are imported for inspection without a decoder slot. Collision indicators use the enabled draft's independent channel priority, keyed by immutable parsed generations; no raw traffic is mutated. File replacement retains assignment priority; reload is explicit and refuses dirty database/channel drafts. All persistent edits still use Save Project. The native X11 evidence fixture runs the production binary with real project/page/DBC files and checks scoped/global activation without manifest writes; the screenshot sidecars record exact build, theme, density, scale, dimensions and fixture state. Native visual review, keyboard/DPI and platform gates must pass before any qualification claim.

### DEV-014 Signal Generator

The Send panel uses shared V2 controls, density, typography and signal colors. The Generator view pairs one signal editor with its requested waveform and encoded bytes. Below 660 logical points the editor stacks above the chart. The generator and Send list share a DBC picker and measurement controls. Compared with the Interactive Generator reference, this waveform editor uses the available panel width and keeps the message list in the adjacent view.

Linux headless egui checks covered 340-point light/comfortable and 820-point dark/compact layouts with the demo DBC. The editor fit both widths. These checks cover component geometry and offline behavior. Native DPI, detached windows and assistive technology still need manual qualification.

### DEV-039 UDS request and selected exchange

The Diagnostics panel uses the existing native widget toolbar, toggles, status
roles and collapsible transport details. The light diagnostics reference
informs the request and response grouping. At 800 logical points the editor
and selection share a row. Narrower docks stack them above the history.
The virtual target stays visible in the header. History actions load a draft
or copy response bytes without changing authorization. The headless rendering
fixture exercises 320 and 1280 points, light and dark themes and both densities.
Native desktop, DPI and assistive technology qualification remain open.

### DEV-032 recording and replay bar

The replay bar is a native widget toolbar with one row: transport, seek slider over the free width, position, state,
speed, loop. Range and source details are toggles that open their own row, so the Trace keeps its height. In narrower
windows the row wraps; a label stays with its field. Record has no ellipsis because it opens no dialog.

Headless checks cover 740 and 1260 points. Xvfb views covered dark compact and light comfortable at 1440×900 and light
comfortable at 760 points. Native Windows, DPI and assistive technology qualification remain open.

### DEV-025 Trace row colors and symbols

`trace_style.rs` maps the typed interpretation of a row to one of 13 kinds, each with its own outline and explanation
on hover. Colors come from the V2 roles: `primary` for requests, `success`, `warning` and `error` for the result of an
exchange and for bus events, `on-surface-variant` for supporting traffic. The background is `surface-container-lowest`
mixed with `error-container` for failures, with `primary` (light) or `primary-container` (dark) for the selection and
with a signal hue for messages the user has colored. The lines of an expanded message share one background, a tree line
and a signal symbol.

A unit test checks a contrast of at least 4.5:1 for every text color on every row background in both themes. Xvfb views
covered dark and light, compact, at 1440×900. Comfortable density, native Windows, DPI and assistive technology
qualification remain open, and color vision was not tested; the symbols and texts do not depend on color.
