# DEV-025 — Engineering widget Design Reference V2 migration register

Status: active implementation and native qualification pending; **not a completed visual migration**. Baseline `b677ec2b41e4f602966803acc4168b3387f9634c` (main, PR #372 merge), inspected 2026-12-11. No requirement or backlog status is promoted. This register is a proposed work split and acceptance ledger, not a new product specification.

## Integrated module increment (2026-12-11)

All four scoped PRs merged into main on owner direction following successful checks on the exact refreshed heads. The prior checkpoints below are historical.

| PR | Tested head | Workspace CI | Native desktop CI | Merge commit |
|---|---|---|---|---|
| #376 | `148a9246` | [Passed](https://github.com/JannisRln/CANexus-Studio/actions/runs/48781625868) | [Passed](https://github.com/JannisRln/CANexus-Studio/actions/runs/48781625911) | `3b345c3b9811febe52fdc3d0bf8e9c622c324ca2` |
| #381 | `c982f1b8` | [Passed](https://github.com/JannisRln/CANexus-Studio/actions/runs/48781664091) | [Passed](https://github.com/JannisRln/CANexus-Studio/actions/runs/48781664124) | `44896b6c0096f4dbe2905868909d1b7e3b2323dd` |
| #382 | `cf9b38cc` | [Passed](https://github.com/JannisRln/CANexus-Studio/actions/runs/48781680461) | [Passed](https://github.com/JannisRln/CANexus-Studio/actions/runs/48781680321) | `1e6ea2b8a170de15525b91e3df66620a88595d77` |
| #375 | `9af1bc63` | [Passed](https://github.com/JannisRln/CANexus-Studio/actions/runs/48781782080) | Documentation only | `4cdd6aaffe1fcffc1eb7424cba22f4d66d9a3469` |

The exact tested shell base `885d39a3` also passed its four post-merge workflows. Before each successive squash merge, the target main, expected head and mergeability were rechecked; intervening changes were confined to the already verified disjoint renderer files. No reviewer objections were present. Main `4cdd6aaf` was verified to contain all four tested renderer blobs byte-for-byte. The combined-code revision `1e6ea2b8` has [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48788478073), [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48788477902) and [script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/48788477923) post-merge runs pending at this checkpoint; no successful combined result is claimed yet. #379 is excluded from integration due to the open X11 failure and separate ownership. Full DEV-025 and native Craft-next qualification remain open.

## Merge preparation checkpoint (2026-12-11)

- Owner requested fix and merge if qualified. All four previous exact revisions passed their applicable CI: #375 `cf78dbfd` [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48767642028); #376 `5324e016` [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48766971375) and [desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48766971440); #381 `8bf808ab` [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48767490413) and [desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48767490409); #382 `6964f3c2` [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48767746792) and [desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48767746808). Windows and Linux jobs succeeded. No unresolved reviews were reported.
- Before integration, main advanced to `885d39a355e2c2261f4094571af0f7a933700ab1` with #377 (application shell). Its six changed paths do not overlap the four widget renderer files or these documentation files; its shell behavior is nevertheless relevant to native integration. Incorporated that exact main revision into each owned branch without changing the prior widget source blobs: #376 `148a9246`, #381 `c982f1b8`, #382 `cf9b38cc`. Fresh exact-revision CI required before integration. No earlier result is attributed to the new heads. #377 post-merge CI was in progress at inspection.
- #379 remains separate and open: previous exact-head desktop workflow [48761556368](https://github.com/JannisRln/CANexus-Studio/actions/runs/48761556368) failed the X11 compact measurement setup/recording continuity check. Do not merge it on the basis of its successful workspace or Windows results. #373 and #374 remain separate owners. Full widget-specific native screenshot, DPI and performance acceptance remains open; no DEV/REQ completion claim.

## Current integration checkpoint (2026-12-11)

- Main `81e10718735f26d3d8f561a10004fce4aa37e4bf`: #371 (shared V2 Rust/Craft foundation) and #370 (launcher and accepted REQ-UX-019–027) are integrated. The dependency recorded at the initial inventory below is resolved for the shared native compatibility component API.
- Consume `canexus_studio::design_system::native_scope` and `components::{table, table_header, status, chrome, tree_branch, button, text_field, combo, checkbox, toggle_button}` as appropriate. Density and palette derive from the shared canonical tokens. Do not copy token values or initialize a second Craft runtime. #379 owns the mandatory Craft-next host, root appearance and native docking; use its combined-host tests after integration. The current main still uses the staged legacy host.
- [#376](https://github.com/JannisRln/CANexus-Studio/pull/376) (Bus Statistics and Access & Audit) resumes the original branch and incorporates current main. Scope: `bus_stats_panel.rs`, `access_panel.rs`. Shared V2 toolbar, table/header, warning/error roles, disclosure, buttons and empty states. Preserve existing counters, bounded service requests, explicit Revoke and query semantics. Old head `5d86c168` failed both workspace tests because a renderer-less egui test dropped unconsumed texture deltas; native desktop passed. Fixed the test, then applied the real formatter diff from [run 48766515162](https://github.com/JannisRln/CANexus-Studio/actions/runs/48766515162). Exact head `5324e016`: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48766971375) has passed Formatting and Clippy on Windows/Linux at the checkpoint; build/tests and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48766971440) remain pending. No native acceptance claim.
- [#381](https://github.com/JannisRln/CANexus-Studio/pull/381) (Diagnostics) owns `diagnostics_panel.rs`. V2 target/status toolbar, input and permission controls, form/raw actions, compact selectable TX/RX history and semantic outcomes. Keep full selected bytes and bound list previews to 32 bytes with explicit omitted count. Virtual-only existing controller, no new protocol or real hardware support. Formatting output from [run 48766915070](https://github.com/JannisRln/CANexus-Studio/actions/runs/48766915070) applied in `8bf808ab`; fresh CI pending. Tests added for passive rendering, all profiles, outcome roles and preview bounds.
- [#382](https://github.com/JannisRln/CANexus-Studio/pull/382) (Script Manager/Test Runner) owns `script_ui.rs`. Shared controls, actual outcome table, explicit authorization, existing external editor and report copy actions, visible output reader/loss warnings. Tests cover all outcome variants and passive report rendering without a worker launch. Head `5af482de` fixes grid row structure and retains stable case selection IDs. Fresh exact-head CI pending.
- #373 owns Explorer/Graphics/Numeric selection, #374 unified persistence, #377 application shell and #379 Craft host; all active. Do not overlap their source files. Module changes above are in draft PRs, not integrated. Native screenshots, actual DPI/keyboard/accessibility, live performance and combined Craft-host acceptance are still open.

## Initial inventory sources and historical gate

- [DESIGN.md](../../DESIGN.md), [reference index](../design/README.md), [candidate token JSON](../design/design-tokens.json), [ADR-012](../requirements/26-adr-012-egui-craft-ui.md), [ADR-013](../requirements/28-adr-013-project-pages-widgets.md), [ADR-014](../requirements/29-adr-014-modular-project-storage.md).
- All 13 reference PNGs retrieved and visually inspected. All 13 screen HTML and five component HTML sources retrieved; control structure reviewed. These are mockups, not native screenshots. Full runtime and native acceptance remain open.
- Catalog cross-check: all 15 literal built-in IDs in [project_pages.rs](../../crates/canexus-studio/src/project_pages.rs) plus the dynamic `plugin.native` binding in [plugin_ui.rs](../../crates/canexus-studio/src/plugin_ui.rs). A catalog entry does not imply unrestricted instance capacity or complete renderer support.
- At inspection, open PRs: [#370](https://github.com/JannisRln/CANexus-Studio/pull/370) (launcher/page strip and REQ-UX-019–027 proposed for integration), [#371](https://github.com/JannisRln/CANexus-Studio/pull/371) (shared design system). #372 is integrated; #364 integrated; #347 closed unmerged. Do not treat those older module PRs as active or duplicate their code. Re-check live branches, owners and exact heads before touching a module.
- #371 head `09a64e4d2f9b0e0e5b89dd3329190ea3f55ee545` still maps the legacy native palette and provides theme configuration and success color, not V2 density, shared tables/toolbars/inputs/property grids/icons/plot palette APIs. No competing token or widget design is authorized. Full visual migration is blocked on actual shared interfaces. Any independent preparatory interaction change must reuse existing native controls, introduce no visual overrides and not be counted as V2-complete.
- Current main source [main.rs](../../crates/canexus-studio/src/main.rs) still contains substantial Trace and Inspector render paths, the shell, setup and dispatch. Agent 3 and Agent 5 must coordinate extraction/changes; do not edit main.rs in competing module PRs.

## Exact reference pairs

| Key | Render | Source |
|---|---|---|
| T0 | [PNG](../design/reference-screens/png_empty_trace/screen.png) | [HTML](../design/html-reference/empty_trace_dark/code.html) |
| T1 | [PNG](../design/reference-screens/png_live_can_trace_dark/screen.png) | [HTML](../design/html-reference/live_can_trace_workspace_dark/code.html) |
| G | [PNG](../design/reference-screens/png_signal_graphics_light/screen.png) | [HTML](../design/html-reference/graphics_signal_plotting_light/code.html) |
| M | [PNG](../design/reference-screens/png_measurement_topology/screen.png) | [HTML](../design/html-reference/measurement_configuration_topology/code.html) |
| I | [PNG](../design/reference-screens/png_interactive_generator/screen.png) | [HTML](../design/html-reference/interactive_generator_can_can_fd/code.html) |
| S | [PNG](../design/reference-screens/png_python_test_runner/screen.png) | [HTML](../design/html-reference/python_script_manager_test_runner/code.html) |
| D | [PNG](../design/reference-screens/png_diagnostics_replay_light/screen.png) | [HTML](../design/html-reference/diagnostics_recording_replay_light/code.html) |
| P | [PNG](../design/reference-screens/png_settings_plugins_light/screen.png) | [HTML](../design/html-reference/application_settings_plugin_manager_light/code.html) |
| W | [PNG](../design/reference-screens/png_detached_floating_windows/screen.png) | [HTML](../design/html-reference/detached_pages_floating_widgets/code.html) |
| C | [PNG](../design/reference-screens/png_design_system_showcase/screen.png) | [HTML](../design/html-reference/design_system_component_showcase/code.html) |
| L | [PNG](../design/reference-screens/png_welcome_launcher/screen.png) | [HTML](../design/html-reference/welcome_recent_projects/code.html) |
| E | [PNG](../design/reference-screens/png_empty_workspace/screen.png) | [HTML](../design/html-reference/empty_project_workspace_dark/code.html) |
| N | [PNG](../design/reference-screens/png_pages_widgets_menus/screen.png) | [HTML](../design/html-reference/page_context_global_widgets_menus/code.html) |

Shared component sticker sheets: [button](../design/components/component_button/code.html), [input_field](../design/components/component_input_field/code.html), [table](../design/components/component_table/code.html), [tabs](../design/components/component_tabs/code.html), [typography](../design/components/component_typography/code.html). Use the corresponding shared native Craft/egui implementation, not these HTML files at runtime.

## Registered widget coverage

Direct = dedicated reference; embedded = relevant region in a composite reference; none = no dedicated screen, apply DESIGN.md and the listed shared patterns. Renderer paths are relative to `crates/canexus-studio/src/`. Work packages A–L are proposed ownership boundaries, not claims of assignment, migration or qualification.

| Catalog type | Surface | Reference | Current renderer / adapter | Package | Preservation and target | Requirements (existing or proposed in source) |
|---|---|---|---|---|---|---|
| `builtin.trace` | Trace / comparison / extra instances | T0, T1 — direct | main.rs (Panels::trace), extra_trace.rs, trace_controls.rs, trace_* | A | Preserve stable sequence identity, virtual rows, column presets/filter groups, independent modes and visible acquisition loss; empty table retains normal controls. | REQ-TRACE-001/002/027/059/060 |
| `builtin.measurement_configuration` | Measurement Configuration | M — direct | project_ui.rs, channel_map_ui.rs; main.rs adapter | C | Read authoritative channel draft and actual mappings/session; explicit edits; topology edges only for real relationships; retain measurement/replay lock. | REQ-UX-015/016/017; ADR-013/014 |
| `builtin.inspector` | Inspector | T1, M, G, W — embedded | main.rs (inspector), inspector_diff.rs | B (Agent 5) | Consume shared typed selection and property editor; preserve immutable frame/reference comparison. No competing inspector. | REQ-TRACE-014; REQ-UX-025/026 in #370 |
| `builtin.graphics` | Graphics | G — direct | plot.rs, signals.rs | D | Preserve bounded decimation, units, cursor/zoom/pan and data quality; separate incompatible unit axes or label normalization; actual gaps, no misleading interpolation. | REQ-PLOT-001/004/005; REQ-SIG-007 |
| `builtin.numeric` | Numeric Display | T1 — embedded | signals.rs (show_numeric, numeric_rows) | D | Show selected source, value, unit, validity/age and missing binding; no synthetic values or implicit shared selection. | REQ-SIG-006/009; REQ-UX-016/017 |
| `builtin.signals` | Signal Explorer | T1 — embedded | signals.rs, dbc_library.rs | D | Compact virtualized tree, actual source/message/signal identity and incremental search; typed drag sources with Agent 5; no unsupported protocol objects. | REQ-SIG-001/002/013 |
| `builtin.canopen.monitor` | CANopen Monitor | None — C/T1 patterns | project_pages.rs, canopen_live.rs | E | Bounded observed heartbeat/PDO/EMCY states; no invented online state or writes from observation. | REQ-OPEN-006/007; REQ-UX-017 |
| `builtin.canopen` | CANopen Network Explorer | None — C/M/T1 patterns | canopen_panel.rs, canopen_panel/, canopen_network.rs, canopen_description/ | E | Compact tree/history and permission-gated SDO/NMT commands; distinguish live observations, descriptions and errors. | REQ-OPEN-006/007/008/009 |
| `builtin.xcp.monitor` | XCP Measurement & Monitor | None — C/G patterns | project_pages/xcp.rs | F | Existing endpoint/session and compatibility state only; no implicit ECU writes, calibration or invented A2L/ELF support. | REQ-XCP-006/007/008/009 |
| `builtin.diagnostics` | Diagnostics | D — direct | diagnostics_panel.rs, diagnostics.rs | G | One form/raw request model; actual addressing, outcome, NRC/error/timing; preserve authorization and real supported transport. | REQ-DIAG-007/009 |
| `builtin.send` | Transmit (legacy Send; IG consolidation) | I — direct target | send_panel.rs, send_panel/generator.rs, sequence_panel.rs; interactive_generator_ui.rs exists but is not wired as a module in the inspected main.rs | H | Coordinate IG owner: retain stable widget/row/job identity and one TX service; explicit activation, stop, safety, capacity, DBC revisions; do not make a second IG. | REQ-TX-020–028 |
| `builtin.trigger` | Trigger | None — C/I patterns | trigger_panel.rs, trigger_model.rs | H | Typed conditions/actions and real status; preserve start/stop, queue limits, and authorization. | REQ-TX-011/012/013 |
| `builtin.bus_statistics` | Bus Statistics | None — C/T1 patterns | bus_stats_panel.rs, bus_stats.rs | J | Compact comparison table/narrow view, distinct acquisition loss vs retention, unknown vs zero, bus off/error/overflow visible; progressive explanatory help. | REQ-CAN-013; REQ-UX-007/010 |
| `builtin.access_audit` | Access & Audit | None — C/D/P patterns | access_panel.rs, service_link.rs | J | Keep permission scope, approvals, audit outcomes and errors visible; no automatic authorization or hidden destructive action. | REQ-UX-007/017; REQ-CMD-002 |
| `builtin.scripts` | Script Manager (includes test workflow) | S — direct | script_ui.rs, script_ui/preferences.rs | K | Script list, metadata, actual discovery/run/result/logs; external editor; existing Copy JSON / Copy JUnit XML only when available; no fabricated file export or new worker. | REQ-SCR-022/023; REQ-TEST-001–005 |
| `plugin.native` | Dynamic native provider panels | None universal — C/W/N patterns | plugin_ui.rs, plugin_ui/j1939/ | L | Host-rendered controls and provider identity; preserve capability, trust, lifecycle, missing provider recovery; no public ABI changes before compatibility evidence. | REQ-PLG-012/013/014; REQ-DASH-001 |

All rows were open at initial inventory. See current checkpoint for implementation PRs; native before/after, accessibility, theme/density, performance and exact-head qualification remain open. REQ-UX-019–027 are now accepted and integrated through #370; no requirement is promoted by this register.

## Adjacent surfaces, not new catalog entries

| Surface | Existing route | Reference | Scope decision |
|---|---|---|---|
| Hardware Configuration | ProjectUi hardware setup/channel mapping and main.rs Device setup | M; P | Preserve logical vs local physical mapping, hardware availability and edit lock; coordinate with C/Agent 4/Agent 3. |
| Recording / Replay | recording_ui.rs, recording_controller.rs, offline_source.rs, shell setup and replay bar | D | Package G: migrate existing UI; separate recording/capture/view pause; format and replay controls reflect actual support. Separate catalog registration, if required, is a coordinated product change, not a visual side effect. |
| Sequences | sequence_panel.rs inside existing Send | I; C | Package H with IG owner; no second scheduler, no implicit transmission. |
| ISO-TP | Diagnostics transport and actual service support | D | No distinct built-in ISO-TP widget in inspected catalog. Do not add a fake protocol console or assume physical transport support. |
| Test Runner | script_ui.rs within Script Manager | S | Package K; no independent registered test-runner type. Keep discovery and execution on existing worker/service. |
| Dashboard | Numeric/Graphics, project pages and plugin host | T1, G, N | No distinct dashboard catalog ID in inspected main; no new renderer until product scope is agreed. |
| Application Settings | Existing theme/command/setup controls in main.rs and user preferences | P | Agent 3/1: use actual preferences; no invented density/settings values. |
| Plugin Manager | plugin_ui.rs manager | P; L | Package L: installed/available/authorized distinction; host security and SDK compatibility. |
| J1939-specific views | plugin_ui/j1939.rs and child modules | C; N | Package L: real plugin data and capability; illustrative menu entry does not prove a specific installed provider. |

## Coordination and proposed merge order

1. Agent 1 / #371: token mapping, fonts/licenses, density, accessible icon actions, compact status and warning states, shared table metrics (including virtual row heights), inputs/trees/property grid/disclosure and plot palette per theme. Do not promote proposed light plot colors without approval. Use the shared component showcase as executable proof. Ask for consumer examples and migration API.
2. Agent 3: single widget chrome and toolbar routing; no duplicate title bar. Agent 4: shared Save Project, dirty/conflict and ADR-014 ownership. Agent 5: common selection, inspector, typed drag/drop and keyboard alternatives. No module-local substitutes. Agent 7: qualification harness and evidence convention. A GitHub message is a request for coordination, not proof of agreement.
3. Independent packages J, E, F, G, K, L may prepare module-local interaction changes after checking active branch ownership and shared API availability. Package D (plot/signal/numeric) and A (Trace) must protect hot paths and independent per-instance state. Package H remains with IG/TX owner; C requires authoritative topology/read model; B stays with Agent 5. Separate reviewable PRs per package; no speculative runtime reconstruction.
4. Integration: update the mapping if the catalog changes (including the IG cutover); compare exact native output after common shell and shared components merge, then verify on current main. Do not mark DEV-025 Done based on asset import, preparatory PRs or a green build alone.

## Deliberate departures from illustrative screens

- Root-only project has no default Page 1. Empty Trace has its regular headers and toolbar, zero rows, no start/onboarding action. Keep configurable precision/columns and visible loss, including CAN FD payloads.
- Plot example shows rpm, Nm and temperature on an rpm-labelled scale; use unit-specific axes or clearly labelled normalized scaling, not that literal rendering. Do not adopt unapproved light plot overrides.
- Topology example's filter/Python/recorder blocks and statuses are illustrative. Draw only observed/configured directed connections; mark unavailable/unknown state and preserve one measurement owner.
- IG labels reflect actual measurement authorization, not a new global arm; explicit row/sequence activation remains distinct from measurement start.
- Replace depicted Python editor with external-editor action, metadata, output/results; report only supported formats/actions.
- Diagnostic and plugin screens do not authorize actual hardware, formats, ECU writes, or installation by imitation. Native OS title bar and platform window handling remain authoritative.
- Density uses logical points and native DPI scaling once. Do not copy web CSS or create hard-coded module palettes, icons, font bundles, padding profiles or a competing Inspector.

## Independent native qualification checkpoint (2026-12-12)

- Baseline [268b8015a](https://github.com/JannisRln/CANexus-Studio/commit/268b8015a06758eaa706afeea3e1212664a76c9b), the actual main after #379. #370/#371/#372/#373/#376/#377/#379/#381/#382 are merged; #374 (unified save), #383 (Trace controls) and #384 (TX/sequence/trigger) remain open at inspection. Their implementation scopes are not modified here.
- Exact-main [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48986816520): Linux Rust and both state jobs passed; Windows Rust pending at inspection. [Desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48986816580): Linux native mixed-split smoke passed; full desktop suite pending; no artifacts yet at inspection. [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48986816544) pending. Script engine and hardware ABI workflows passed; neither proves UI qualification.
- Existing X11/Wayland AT-SPI, Windows UIA, keyboard, clipboard, launcher, setup/recording continuity, Trace and native float/redock/recovery tests remain intact. Existing X11 screenshot script captures chronological/fixed and dark/light standalone virtual preview windows at a 1440x900 Xvfb screen, scale requested as 1.0; it is not the complete 13-surface matrix. The preview stops capture after a row-count readiness threshold and is not an exact fixed-frame-count dataset. No baseline/native visual comparison is asserted.
- Evidence increment: `packaging/screenshot_evidence.py` (relative to `crates/canexus-studio`) records embedded binary SHA matched against actual Git checkout, display/window dimensions, image hash, requested scale, theme, mode, fixture and REQ-UX-019/027 association. Effective DPI and density remain explicitly unknown. Existing PNG validation and shell brightness gates are retained. The existing CI artifact now includes JSON sidecars and runs the same capture on main and dispatch as well as PRs. No new native evidence is claimed until this revision runs.
- Four local Python metadata tests passed, with exact Git blob identity verified; these are synthetic parser inputs, never product screenshots. Rust toolchain and network checkout unavailable locally. No new native capture, performance measurement, manual screen reader, physical multi-monitor or mixed-DPI test performed. Native CI and review are required before merging the evidence increment.
- Source-review concern: main still imports `legacy_host::configure_theme` while the Craft-next host is mandatory. The shared V2 Craft appearance and legacy egui visual projection coexist; confirm effective shell/widget roles and density with actual native evidence before declaring REQ-UX-019 verified. This is a review finding, not an observed visual regression. Coordinate any renderer correction with its owner.
- All 13 reference screens and all catalog types above remain unqualified for the combined revision. Existing implemented/functionally tested increments are not invalidated, but historical checks cannot establish exact-main visual, performance or accessibility status. No requirement or DEV task is promoted.

## Qualification ledger (per module PR)

Record actual before and after **native** captures at the same viewport, dataset, theme, density, DPI and state; link reference pair(s) above; describe observable differences and reasons. Use a separate artifact path or CI artifact for each PR head, never present the design PNG as an application screenshot. Agent 7 should agree on naming/storage before adding large image assets.

| Gate | Expected evidence |
|---|---|
| Functional | Exact-head unit/integration and native journeys covering each row's preservation contract. Two independent instances where supported; move/duplicate/close/restore and save/reopen with actual capability limits. |
| Visual | Dark/Light × Compact/Comfortable; normal, empty, selected, running, unavailable, warning and error states as applicable; 100/150/200% DPI; 1280×720 and larger, narrow/wide docks, detached/floating view. Distinguish OS-controlled chrome. |
| Accessibility | Keyboard-only actions and typed drop alternatives, accessible names for icons and inputs, focus order and visible focus, screen reader on Windows UIA and Linux AT-SPI; contrast >=4.5:1 normal text and >=3:1 essential graphical cues against actual backgrounds. |
| Performance | Compare same live/virtual fixture and baseline commit; frame time distribution, visible-row/render query count, bounded allocation/memory, hidden-view repaint behavior and acquisition/recording loss. State workload and machine; no invented threshold or benchmark result. |
| Safety | No implicit TX, script execution, connection, recording, plugin enablement or ECU writes; explicit denial and failures visible. Check stop/cancel, disconnect, capacity/overflow and stale bindings; distinguish eviction from data loss. |
| Build | cargo fmt --all; cargo fmt --all -- --check; cargo clippy --workspace --all-targets -- -D warnings; cargo build --workspace; cargo test --workspace --all-targets; project-specific Windows/Linux and native desktop CI, exact head. |

Current evidence: catalog completeness and 31 PNG/HTML path existence checked against the baseline Git tree; no native runtime, local checkout, Rust toolchain or GUI display available in this session. No Rustfmt, Clippy, build, tests, screenshot comparison or live performance result is asserted by this register. No runtime, project schema, SDK ABI, shared status/backlog or main.rs changed.

## First implementation and coordination (2026-12-11)

- [#376](https://github.com/JannisRln/CANexus-Studio/pull/376) is an isolated Bus Statistics interaction preparation (head `5d86c168ea6a452526047783e1b0596e9ff4e41e`): keep loss, retention, unknown-value legend, errors and counters in the main content; move explanatory methodology into existing native disclosure. A headless regression test checks initial collapse. Shared V2 visual conversion and native qualification remain open. No Rust checks completed at the time of this note.
- [#373](https://github.com/JannisRln/CANexus-Studio/pull/373) now owns the typed Explorer-to-Graphics/Numeric drop increment in signals.rs and trace_filter_ui.rs. [#374](https://github.com/JannisRln/CANexus-Studio/pull/374) now owns the core unified portable save increment. Coordination comments posted in both PRs and [#371](https://github.com/JannisRln/CANexus-Studio/pull/371#issuecomment-7610550185) for shared component consumer requirements. These messages do not imply approval by the owners. No independent shell or UX qualification agent session is accessible here.


### Package G: Recording, Replay and Offline Analysis (2026-12-12)

Branch: `feat/DEV-025-recording-replay-v2`; implementation checkpoint `10a57f812b97c3199b17703756949f2df5a8a85f`. Baseline main `268b8015`. Scope: recording_ui.rs, recording_controller.rs and offline_source.rs; no changes to shared selection, project save or Diagnostics.

| Requirement / contract | Implementation | Evidence / status |
|---|---|---|
| REQ-LOG-001, DEV-DEC-022 | Existing PCAPNG/MDF4 recording format contract retained; ASC/BLF import only | Existing capability; no new format qualification |
| REQ-LOG-006, REQ-TX-027 | Existing passive replay and independent recorder lifecycle preserved | Regression execution pending |
| REQ-TX-016 (proposed), DEV-031 | Shared replay controls, f64 seek, Stop through existing worker, seek to active range start | replay_stop_rewinds_the_active_range_and_invalidates_the_view; execution pending |
| DEV-013, DEV-041 | Recording path syntax validation, actual counters and loss provenance, unavailable distinguished from zero | recording_output_path_syntax_requires_no_filesystem_access; recording_status_distinguishes_startup_and_loss; execution pending |
| ADR-012 / DEV-025 | Shared controls and semantic status, headless theme/density/scale matrix | configuration_renders_across_themes_densities_and_scales; execution pending; not native visual evidence |
| REQ-PLOT-004, ADR-013/014, DEV-032 | Existing replay data and history contracts retained; bookmark metadata moved to existing index worker | Existing job-to-session test extended; execution pending; full multi-source integration and project persistence open |

No requirement status promoted. No local Cargo, native GUI or benchmark execution available in the agent environment. Desktop CI and workspace CI are required on the exact PR head before integration. Reference PNGs are not native before/after screenshots. Full source inventory/restoration, project-owned recording settings (coordinate with #374), authoritative throughput/queue capacity/duration/storage metrics, timestamped gaps, and full independent offline-source workflows are not complete. Existing bounded data-plane and existing control-channel architecture are unchanged. Native screenshots, long-recording and memory/performance comparisons, Windows/Linux platform and DPI verification remain outstanding. Do not mark DEV-025, DEV-013, DEV-031, DEV-032 or DEV-041 Done based on this increment.

#### Continuation — telemetry and source metadata (2026-12-12)

[PR #390](https://github.com/JannisRln/CANexus-Studio/pull/390) remains the sole Package G branch. Exact-head `601461bd` [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48988308719): project-state checks passed on Linux/Windows; Rustfmt failed on both, downstream Rust steps skipped. Applied the reported formatting diff in `3252079a`; subsequent source changes require fresh CI. No local Cargo or native GUI execution (container has neither Cargo nor network access to the repository).

| Contract | Implementation / test | Evidence |
|---|---|---|
| DEV-013 / REQ-LOG-006 | Actual pending-batch queue depth and capacity sampled under existing recorder lock, excluding in-flight batch; existing gated overflow test expanded. | Source increment `ec563724`; execution pending. |
| DEV-013 / DEV-025 | Monotonic active time from recorder install to input fence/failure observation; sampled encoded bytes/s at intervals of at least 500 ms; unknown/reset distinguished from zero. Not a physical disk-write rate or recorded timestamp span. | Deterministic telemetry and status tests; execution pending. |
| DEV-031 / REQ-TRACE-046/047/048 | Source path, format, data-file count/bytes, sparse index points and ordering from existing indexes; import channels from scan; bounded PCAPNG index-table declarations distinguished from observed traffic. Native MDF4 channel inventory unavailable. | Source increment `b9f592a0`; open and import regression tests expanded; execution pending. |
| DEV-013 / DEV-025 | Single-flight, read-only destination check on worker, results bound to exact recording and spill paths; no writes or directories created by check. Existing start still revalidates; no guarantee of write permission or free space. | New destination conflict and stale-result tests; execution pending. |

The queue sampling adds no data-plane enqueue work, no extra capture/recorder worker or payload copies. Interface metadata scan is bounded to 1024 tables, 65536 interface entries and 4096 unique source/channel pairs; UI previews eight pairs and reports truncation as a lower bound. No complete source restoration, timestamped gap timeline, authoritative free-space measurement, portable Save Project integration, independent multi-source replay, or native/performance acceptance claimed. All tasks remain In Progress. Required workspace, native desktop and recording-format/MDF4 checks must pass on final current revision; independent hardware/native screenshot gates remain separate.

#### CI repair and main synchronization (2026-12-12)

- Exact PR head `9b955f94`: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48990689901) failed five Rustfmt hunks in import, recorder controller and recording UI on Linux and Windows; both project-state jobs passed. Clippy/build/all-target tests skipped in workspace CI. [Native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48990689887) passed Windows and failed Linux X11 saved Trace preferences; [recording format](https://github.com/JannisRln/CANexus-Studio/actions/runs/48990689855), [MDF4 qualification](https://github.com/JannisRln/CANexus-Studio/actions/runs/48990689933) and [script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/48990689884) passed.
- Applied all five actual Rustfmt hunks and synchronized main `150d22b8` (#389), preserving its screenshot-evidence changes and asynchronous Jump to Live focus confirmation. The native Trace preferences failure is not established to have the same root cause; rerun the unchanged acceptance gate on the synchronized head. No test disabled, no timeout enlarged. Shared status and migration register entries from both branches retained. No local Cargo or native execution; exact-head requalification required.
