# DEV-022/024/025 — Next Craft docking migration

Status: **In Progress**. The owner requested full migration to the new Craft docking API. Branch `feat/DEV-022-craft-next-docking`; independent proof first, in coordination with #370, #371, #373, #374, #375, #376 and #377.

The prerequisite #378 was merged at `7f1c841c61b5747a6c07b16e27fb194a7a1a83d7`. All five exact-head workflows passed (workspace, desktop, layout recovery, script engine, native hardware ABI). This does not qualify the new dock renderer.

## Implementation increment

- Direct optional imports of the already locked craft-behavior, craft-host and craft-window at the exact same Craft revision as the next facade.
- `craft_next_layout.rs`: validated import/export between the toolkit-neutral project page and Craft workspace; stable widget IDs, existing provider payloads, deterministic node allocation and no-op node order retained. Native monitor coordinates are never serialized to the project. Errors fail closed, without editing the input.
- `craft_next_dock_proof`: actual next Craft DockArea with host bodies, runtime install and frame hooks. Actions are applied to a candidate copy and committed to an in-memory page only if the portable projection validates. No physical bus, project writes or production renderer changes.
- Adapter unit tests and opt-in Clippy/locked build plus X11/Windows smoke steps. The lockfile's desktop dependency list references three already resolved packages; no checksums or external versions changed. CI must verify the locked graph.

## Production-host preview

`cargo run --locked -p canexus-studio --features craft-next -- --craft-next-docking` opts into the actual next Craft DockArea for compatible project pages, including detached page windows. The real engineering widget bodies are reused through the old DockContent trait; the existing catalog and project save transaction remain authoritative. Per-area Arc workspaces and tracked labels persist across passes. Incompatible legacy shapes render through the existing dock with an explicit diagnostic; a new action without a lossless legacy projection is refused. Standalone native windows remain legacy. The preview does not qualify the new Craft chrome against Design V2, or change the default production renderer.

## Outstanding cutover gates

- Current portable schema permits arbitrary floating split trees, while the new Craft window is a single vertical column. Multi-group floats, fixed split sizes, dock-column/accordion nodes, minimized/iconic states need a lossless mapping or an accepted schema decision. The initial adapter explicitly rejects unsupported states rather than flattening or losing widgets.
- Integrate the runtime, stable per-page Arc workspace, catalog and provider views into the production App; coordinate with the shell, project save and design-system owners. Use the CANexus project service for commands, save/conflicts and missing-provider policy; do not make Craft's workspace schema the portable file format.
- Implement monitor listing, DPI/placement policy, cross-page/window drags, keyboard commands and full native lifecycle; verify Windows/X11/Wayland and mixed DPI, accessibility and performance.
- Remove old Craft source and feature bridge only after equivalence and exact-head CI; keep the project/trace/measurement and plugin contracts intact.

No local Cargo or rustfmt is available; network checkout is blocked. Initial [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48725766983) passed both project-state jobs, but both Rust jobs failed formatting on a multiline import. The import has been corrected from the exact Linux rustfmt diff; the revised head requires a fresh check. Added action-level float/redock and tab-move regression tests; results pending. This increment is not a full production migration, and does not change requirement status.

## Owner direction: full split trees in detached engineering windows (2026-12-11)

Do not remove horizontal/vertical nested splits from detached engineering windows. The Craft column float is not the application window model: each existing floating group is mounted as its own immediate eframe viewport with a complete root DockArea. The root and each detached tree project separately, and changes reassemble the owning page's forest. Close/Dock workspace preserves the subtree, merging it beside the current root; floating the last group retires the empty window. No project schema change or implicit save. The existing monitor tracker is reused, and local placement is never part of the portable graph. Stitch V2 root appearance comes from the merged design-system adapter (#371); the obsolete Context::style API is removed. Native cross-DockArea drag, complete local placement persistence and native acceptance remain outstanding; the opt-in flag and legacy default remain until qualified.

Native mixed-split CI smoke now exercises the real desktop binary with virtual CAN only, a root Trace and an independent native window containing three visible widget bodies in a nested horizontal/vertical tree. It fails on embedded-only rendering, missing widget bodies, or timeout. Unit tests cover nested split resize and exactly-once placement after redocking. Results pending.

Cross-DockArea tab and group drop adapter: uses Craft's public drag arbitration and actual dock spots, with a foreign-area-only target and one checked transfer on the complete owning page forest. Existing group-side and tab insertion targets are supported, plus an empty main root. Copies, foreign page IDs, stale targets and unsupported column/root-edge targets are refused. New tests cover root-to-float moves, return to an empty root, and atomic stale-target rejection. Native physical drag delivery across distinct DockAreas remains to be verified on each backend.

## Owner-directed cutover (2026-12-11)

The owner explicitly requests immediate availability in normal builds and removal of the alternative renderer. The production binary now installs the new Craft runtime unconditionally and mounts only the new DockArea, including detached widget/page windows. No launch switch and no feature opt-in. The former renderer is not an error fallback. The build compatibility feature name is a no-op; the dependency and theme bridge are mandatory even with no default features. Existing old-Craft model types, serializer/command bridge, other components and historical independent proof remain temporarily as compatibility code; this is not yet a single-revision dependency graph. This distinction prevents loss of layouts and unrelated component regressions during migration. The user authorizes the default change, not a bypass of CI gates.

The previous exact-head `af8de273` passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48743113437), [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48743113449), [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48743113479), script engine and hardware ABI. All these results predate the default cutover. Main advanced to `8c3db8b00cc02b38462ed233cc43bab9225157bd`; reconciled its changes without overriding the new contributor workflow. The new host retains floats while monitor enumeration is pending, uses widget titles for native windows, preserves fixed-point split sizes, and uses the same DockArea in embedded fallback. Previously minimized native windows are restored expanded. Production native qualification and removal of remaining legacy model/component dependencies are open. No task marked Done until integration and verification.

The old independent proof is replaced by the new Craft proof at the existing `dock_proof` example target. The shared component showcase now mounts the new DockArea through its installed runtime; the old crate's `native-windows` feature is disabled. Prior proof test coverage remains in the new example and the actual production native smoke. Legacy model/command and component types still link the old crate; removing that dependency is separate from removing the legacy renderer.

Native automation now addresses Craft's actual `Float` menu item (upstream `DockCommandNames::Short`, access role `MENU_ITEM`) instead of the old `Float Panel` button. The underlying real OS pointer/automation action, separate window detection, layout persistence and redocking assertions remain required. Fixed the reported showcase rustfmt diff.

Native observation now also replaces stale monitor metadata and updates parent-relative placement, preserving window identity and the full split tree. Added a regression test for a missing saved monitor and a different effective scale. Native CI remains required.
