# CANexus Studio — visual design references

## Current candidate: Stitch revision 2 (2026-12-10)

Read [DESIGN.md](../../DESIGN.md) and [design-tokens.json](design-tokens.json) first. These are the shared visual implementation baseline for desktop contributors. Accepted requirements and ADRs override illustrative screen content. The native Rust/Craft component showcase is the executable reference to extend; no HTML frontend or remote assets are required in production.

**Import status:** Revision 2 specification, token JSON and all 32 original reference files are committed. Use the individual repository files linked below: original source Markdown, 13 PNGs, 13 screen HTML files and five component HTML files. The PNGs are design renders, not native test evidence.

Asset directories: [reference-screens](reference-screens/), [html-reference](html-reference/), [components](components/); [original source](stitch-original.md). The original Stitch folder names and file names are preserved within each category. Every extracted member passed ZIP size and CRC-32 verification.

Native Windows/Linux, accessibility, high-DPI, theme/density and performance qualification remain pending. The suggested light plot palette overrides are not yet owner-approved.

### Semantic Trace (owner-approved extension, 2026-12-15)

[Semantic Trace design contract](TRACE-SEMANTIC.md), [Trace View SDK design](TRACE-VIEW-SDK.md) and [interactive HTML reference](html-reference/semantic_trace/code.html) extend revision 2 for Trace only. New Trace widgets default to Semantic; the original Live CAN Trace PNG/HTML below remains the Classic reference. The new reference is self-contained with synthetic data; open the file in a local browser. It is not a native screenshot or implementation evidence. No global palette/token changes.

### Screen references

Each row links directly to the imported PNG and its matching HTML source. Use the PNG for offline visual comparison; GitHub displays the HTML as source. Local browser rendering of the original HTML may require network access to third-party CDNs. These assets must not be loaded by the production Rust application.

| Reference | Visual render | HTML source |
|---|---|---|
| Welcome & recent projects | [PNG](reference-screens/png_welcome_launcher/screen.png) | [HTML](html-reference/welcome_recent_projects/code.html) |
| Empty project & workspace | [PNG](reference-screens/png_empty_workspace/screen.png) | [HTML](html-reference/empty_project_workspace_dark/code.html) |
| Page context & global Widgets menus | [PNG](reference-screens/png_pages_widgets_menus/screen.png) | [HTML](html-reference/page_context_global_widgets_menus/code.html) |
| Empty Trace | [PNG](reference-screens/png_empty_trace/screen.png) | [HTML](html-reference/empty_trace_dark/code.html) |
| Live CAN Trace (Classic, original revision 2) | [PNG](reference-screens/png_live_can_trace_dark/screen.png) | [HTML](html-reference/live_can_trace_workspace_dark/code.html) |
| Graphics & signal plotting (Light) | [PNG](reference-screens/png_signal_graphics_light/screen.png) | [HTML](html-reference/graphics_signal_plotting_light/code.html) |
| Measurement configuration topology | [PNG](reference-screens/png_measurement_topology/screen.png) | [HTML](html-reference/measurement_configuration_topology/code.html) |
| Interactive Generator (CAN / CAN FD) | [PNG](reference-screens/png_interactive_generator/screen.png) | [HTML](html-reference/interactive_generator_can_can_fd/code.html) |
| Python Script Manager & Test Runner | [PNG](reference-screens/png_python_test_runner/screen.png) | [HTML](html-reference/python_script_manager_test_runner/code.html) |
| Diagnostics, recording & replay (Light) | [PNG](reference-screens/png_diagnostics_replay_light/screen.png) | [HTML](html-reference/diagnostics_recording_replay_light/code.html) |
| Detached pages & floating widgets | [PNG](reference-screens/png_detached_floating_windows/screen.png) | [HTML](html-reference/detached_pages_floating_widgets/code.html) |
| Application settings & plugin manager (Light) | [PNG](reference-screens/png_settings_plugins_light/screen.png) | [HTML](html-reference/application_settings_plugin_manager_light/code.html) |
| Design system component showcase | [PNG](reference-screens/png_design_system_showcase/screen.png) | [HTML](html-reference/design_system_component_showcase/code.html) |

### Component sticker sheets

The original Stitch Markdown is preserved unchanged for provenance. Its `@components/...` aliases are export-time names, not repository paths. Use the following resolved paths instead. Component identifiers refer to the original illustrative HTML markers; native implementations must use shared Rust/Craft components.

| Component | Original Stitch alias | Repository source | Component identifiers |
|---|---|---|---|
| Button | `@components/button.html` | [HTML](components/component_button/code.html) | `button-primary`, `button-icon`, `button-with-icon` |
| Input field | `@components/input-field.html` | [HTML](components/component_input_field/code.html) | `input-field-text`, `input-field-icon` |
| Table | `@components/table.html` | [HTML](components/component_table/code.html) | `table-standard`, `table-interactive`, `table-selectable` |
| Tabs | `@components/tabs.html` | [HTML](components/component_tabs/code.html) | `tabs-horizontal`, `tabs-with-icon` |
| Typography | `@components/typography.html` | [HTML](components/component_typography/code.html) | `typography-display`, `typography-body`, `typography-label` |

## Historical design concept (v0.1)

The following earlier concept is retained for historical context and existing prototype tooling. Where visual styling or navigation differs, use the revision 2 candidate instead; do not treat the old token palette as a competing source of truth.

**Status:** Proposed; not an accepted product or implementation baseline. **Date:** 2026-11-08.

This folder contains the original visual design and the target [egui workspace and component catalog](EGUI-WORKSPACE.md). Use the HTML concept as an interaction reference. The retired Slint concept remains available in Git history. Product requirements live in [../requirements/](../requirements/).

## Contents

- [EGUI-WORKSPACE.md](EGUI-WORKSPACE.md) — target native workspace, design tokens, component catalog and showcase acceptance.

- [DESIGN-SYSTEM.md](DESIGN-SYSTEM.md) — UX principles, components, patterns, implementation constraints and open decisions.
- [tokens.json](tokens.json) — machine-readable proposed theme and spacing tokens.
- [PROTOTYPE.html](PROTOTYPE.html) — standalone interactive HTML/CSS/JavaScript concept with synthetic data; open directly in a modern browser.

### Mockups

Four 1600×960 prototype screenshots were produced: **CAN Analyzer**, **Measurement & Calibration**, **UDS Diagnostics**, and **Design System gallery**. They are available in the original UX design package, but the PNG binary assets have **not yet been committed** to this repository. To reproduce screenshots, run `python -m pip install playwright`, `python -m playwright install chromium`, then `python docs/design/render_mockups.py` from the repository root. The script generates all four PNGs locally from the committed prototype at 1600×960. Do not mistake concept screenshots for product implementation evidence.

## Interaction boundaries

The HTML prototype simulates UI state only. It does **not** connect to hardware, transmit frames, access ECUs, perform XCP writes, capture data or create recordings.

UX decisions in this package do not silently supersede requirements. In particular:
- Capture, recording and display pause are separate actions.
- View-level filters never implicitly change captured or recorded data.
- XCP draft editing cannot implicitly write to an ECU.
- Docking/view state is distinct from long-lived session or measurement state.
- User-local UI state must not generate extra files in ECU source repositories.

## Next

Use DEV-024/025 to verify egui/Craft behavior on Windows and Linux and build the interactive native showcase. The [GUI migration plan](../development/GUI-MIGRATION.md) defines the evidence required before cutover.

## XCP workspace extension (2026-12-15)

[Owner-approved UX direction and candidate native design specification](xcp-workspace.md) · [Self-contained HTML wireframes](html-reference/xcp_workspace/code.html). Locally authored supplement, not part of the original 13 Stitch PNG/HTML pairs. Covers shared widgets, searchable/collapsible Explorer, calibration, mixed capture and unavailable ECU, DAQ, firmware impact, symbol repair and modular project collaboration. [Accepted requirements](../requirements/xcp-workspace.md) take precedence; native screenshots and platform qualification remain open.

## XCP detailed screen supplement

[Standalone XCP Design V2 screen catalog](xcp-screens/README.md) extends the #455 overview with dedicated static HTML and scalable SVG reference states; no external assets, no native or hardware qualification implied.

## Integrated J1939 (owner-confirmed 2026-12-16)

[Integrated J1939 design](j1939-integrated.md) and [four HTML/SVG reference states](j1939-screens/README.md) replace the broader J1939 design exploration. Only Network Explorer and Diagnostics are specialized widgets; ordinary Trace and Interactive Generator are extended. Synthetic examples, no native or hardware evidence.
