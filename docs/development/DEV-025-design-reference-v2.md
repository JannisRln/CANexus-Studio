# DEV-025 — Design Reference V2 integration

Status: In Progress (native token foundation); original V2 asset integration and visual acceptance blocked.
Baseline: `6a10bea704e5e3d2c43512fbe70c429de6eddeeb` (includes quiet Trace status PR #369).
Owner direction: 2026-12-10.

## Source and precedence

Import the owner-supplied root `DESIGN.md`, design token files, component sticker sheets, reference PNGs and HTML/CSS unchanged with their provenance once supplied. The HTML/CSS is reference material only; never ship a web frontend. No original V2 assets were available to this integration session; do not treat the current Rust palette or this handoff as V2.

The canonical functional requirements remain under docs/requirements. ADR-012 governs the native toolkit, ADR-013 the workspace/catalog and instance lifecycle, and ADR-014 explicit portable project persistence. If a mockup conflicts with those contracts or the latest owner direction, preserve the functional and safety contract and record a deviation below. Do not invent runtime states or engineering features from visual examples.

## Shared implementation and coordination

- `crates/canexus-studio/src/design_system.rs` remains the single native theme entry point for the application and showcase. This increment names the existing Light/Dark colors as semantic tokens and shares success color with the same palette. No palette value, layout metric or dependency changed.
- PR #370 owns launcher/page-strip work and introduces REQ-UX-019–027; PR #364 owns script service and measurement orchestration. Do not duplicate these changes. PR #369 is integrated in the baseline. Coordinate shell/persistence changes with DEV-029 and native docking with DEV-022/024.
- Add shared spacing, typography, density, icon and component APIs to the existing design system after the actual V2 values are available. Migrate the native showcase and engineering widgets against that common contract, not widget-local theme implementations.
- Preserve empty projects/pages, normal empty Trace tables, explicitly requested native file/folder selection and display-safe paths. Save Project must persist all dirty portable configuration through the authoritative save services; local geometry and preferences remain local.
- Measurement Configuration is a registered ordinary widget sharing the existing project-wide draft. No implicit measurement, connection, transmission or script activation; no integrated Python editor.

## Requirement traceability

| Requirement / task | Evidence / dependency | Status |
| --- | --- | --- |
| REQ-UX-019 / DEV-025 | Shared semantic palettes, existing contrast checks, new token projection and interactive-surface contrast tests | Partial implementation; CI and V2 reference comparison pending |
| REQ-UX-020/021 / DEV-025 | PR #370; native file/folder dialog and native acceptance still required | Pending integration |
| REQ-UX-022/023 / DEV-025/029 | Common widget catalog/active window routing, unified Save Project, ADR-013/014 | Open |
| REQ-UX-024/025/026 / DEV-025 | Classic shell, command/toolbar, notifications, inspector, empty Trace, typed DnD | Open for complete V2 acceptance; preserve integrated features |
| REQ-UX-027 / DEV-024/025 | Native screenshot and functional gates below | Blocked for visual comparison; qualification open |

REQ-UX-019–027 are read from PR #370, not asserted to have been integrated into the baseline. No requirement or DEV task is promoted to Done/Verified.

## Central deviation register

No V2-specific technical deviation can be assessed without the original reference. Record each discovered deviation here with source asset/version, component/state, conflicting requirement or ADR, native implementation decision, owner review and verification evidence. Do not silently substitute new design tokens or alter product behavior.

## Required native acceptance

Capture real application screenshots, not HTML renders, with recorded commit, OS/window backend, scale factor, logical/physical dimensions, theme, density and deterministic fixture state. Compare to the supplied PNG references and retain separately reviewed native regression baselines. Do not hide deviations behind a global tolerance.

Cover Windows and Linux X11/Wayland as supported, Light/Dark, Compact/Comfortable, multiple resolutions and high/mixed DPI, keyboard/focus and AccessKit/platform accessibility, docking and native floating/redocking, page/widget operations, explicit save/reopen, error/cancel, idle and active virtual measurement responsiveness. Use existing platform proof scripts and report unsupported combinations explicitly.

Required Rust/CI checks: cargo fmt --all, cargo fmt --all -- --check, locked workspace Clippy with -D warnings, build and all-target tests, project-state validation and native desktop checks. This session has no local Rust toolchain, network Git checkout or display-backed native harness. CI must qualify the exact PR head; no local checks are claimed. Do not merge before required gates and review.

