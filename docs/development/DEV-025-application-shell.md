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
