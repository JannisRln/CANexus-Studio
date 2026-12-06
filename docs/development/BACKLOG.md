# Development backlog

Canonical implementation tasks. Statuses: Planned, Ready, In Progress, Blocked, Done. Every Done task needs committed work and verification evidence in STATUS.md. Product requirement statuses remain independent.

| ID | Milestone | Priority | Status | Dependencies | Acceptance criteria |
|---|---|---|---|---|---|
| DEV-001 | M0 | P0 | Done | None | Workflow docs and CI committed; first CI run verified |
| DEV-002 | M0 | P0 | Done | DEV-001 scaffolding | Rust workspace, pinned toolchain, formatting, Clippy, build and tests in CI |
| DEV-003 | M0 | P0 | Done | DEV-002 | Single-window Slint/pbSlintDock feasibility spike: three panels, docking/tab/splitter callbacks, layout snapshot and engine-level float tests; Windows/Linux Rust CI evidence. Native floating windows remain DEV-022. |
| DEV-004 | M1 | P0 | Done | DEV-002 | Tested typed CAN/CAN FD frame and timestamp model |
| DEV-005 | M1 | P0 | Done | DEV-004 | Deterministic virtual CAN adapter and fixtures |
| DEV-006 | M1 | P0 | Done | DEV-005 | Bounded event ingestion and shared batches, overload/shutdown tests |
| DEV-007 | M1 | P0 | Done | DEV-006 | Bounded trace history, query API and loss provenance tests |
| DEV-008 | M1 | P0 | Planned | DEV-007, DEV-023, DEV-025, DEV-028 | egui Trace from virtual CAN with bounded visible rows, independent chronological/Fixed filter and sort state, keyboard and loss evidence |
| DEV-009 | M1 | P0 | Planned | DEV-008 | End-to-end smoke test and repeatable benchmark harness |
| DEV-010 | M2 | P1 | Planned | DEV-009, DEV-029 | First hardware adapter behind HAL, documented platform support |
| DEV-011 | M2 | P1 | Planned | DEV-009 | DBC import and signal decoding with fixtures |
| DEV-012 | M2 | P1 | In Progress | DEV-010, DEV-017 | Authorized manual transmission through shared scheduler. Headless scheduler (#149) and desktop Send panel on virtual channels (#154) merged; real-adapter TX, persisted send lists and sequences open. |
| DEV-013 | M2 | P1 | Planned | DEV-009 | Recording format decision and failure-tested recorder prototype |
| DEV-014 | Later | P2 | Planned | DEV-011, DEV-012 | CAN Signal Generator, not v1 |
| DEV-015 | Later | P2 | Planned | XCP prerequisites | XCP-driven signal generation, not v1 |
| DEV-016 | M0 | P1 | Done | DEV-002 | Optional rustfmt pre-commit hook, safe handling of staged files, documented installation and hook tests in CI |
| DEV-017 | M2 | P1 | Planned | DEV-007, DEV-028, command permission decision | Versioned app-service/capability contracts and unified authorization; virtual fixture and stale-handle tests |
| DEV-018 | M2 | P1 | Planned | DEV-017 | Opt-in local stdio MCP read-only project/trace/health tools; bounded queries and independent-client tests on Windows/Linux |
| DEV-019 | Later | P1 | Planned | DEV-017; project schema decision | AI/MCP project create/validate/update with preview, atomic single-file persistence and separate-worktree tests |
| DEV-020 | Later | P1 | Planned | DEV-017, DEV-025; workspace/dashboard model | AI/MCP dashboard/widget/signal-binding CRUD, preview and local/shared persistence with toolkit-neutral panel lifecycle tests |
| DEV-021 | Later | P2 | Planned | DEV-018, DEV-019, DEV-020 | Optional in-app assistant sharing guarded service APIs; provider-choice, privacy, permissions and offline-mode tests |
| DEV-022 | M1 | P1 | Planned | DEV-024 | Isolated egui/Craft native float/redock proof, stable panel state, actual Windows/Linux interaction, scale/monitor recovery and explicit Wayland capability report. Maintain an independent example. |
| DEV-023 | M1 | P1 | Done | DEV-006, DEV-007 | Prototype bounded global pinned shared-batch byte accounting and deterministic admission/overload/shutdown tests; preserve typed no-copy delivery and nonblocking capture. |
| DEV-024 | M1 | P0 | In Progress | DEV-003 baseline, ADR-012 | Isolated egui/Craft proof on the pinned toolchain with pinned single egui source, dependency/license audit, native launch and representative workspace/Trace/Plot sample on Windows and Linux |
| DEV-025 | M1 | P0 | In Progress | DEV-024 | Native shell and component showcase, verified single-window parity, keyboard/accessibility evidence, locked builds and synchronized GUI/CI cutover |
| DEV-026 | Later | P1 | Planned | DEV-022, DEV-025 | Independently built dockable panel proof, versioned schema/manifest, state restore, missing/incompatible provider recovery and authorization |
| DEV-027 | Later | P2 | Planned | DEV-025 | Standalone contributor and build guide, license/asset inventory, Craft upstream candidates and documented affiliation decision path |
| DEV-028 | M1 | P0 | Done | DEV-006, DEV-007, DEV-023 | Runtime session host with scoped generations, timed sparse flush, ordered subscribe/detach, bounded stop/drain and out-of-band health. Reject late results and expose repeated overflow in deterministic tests. Coordinate byte admission with DEV-023. |
| DEV-029 | M2 | P1 | Planned | DEV-028, project schema decision | Portable loader, resource revision and local channel mappings. Verify relocation, missing resources and distinct worktrees without writing runtime state into ECU projects. |
| DEV-030 | M2 | P1 | Planned | DEV-013, DEV-023, DEV-028 | Verify all four REQ-LOG-006 combinations of optional durable recording and optional Trace spill, including RAM-only capture and filtered logging. Exercise two-session budgets, concurrent cache I/O, rollover, process interruption, full volume and independent reading of at least 8 GiB. |
| DEV-031 | M2 | P1 | Planned | DEV-030 | Indexed offline pages and virtual replay with seek, pause and speed. Verify stale-index rebuild, cancellation, bounded memory and stable position at segment boundaries. |
| DEV-032 | M2 | P1 | Planned | DEV-008, DEV-010, DEV-011, DEV-031 | Integrate Signal Explorer, linked Plot/Inspector, differences, channel statistics and persisted layout. Verify the complete live-to-offline workflow on Windows and Linux against the analysis baseline. |
| DEV-033 | M2 | P0 | Planned | DEV-017, DEV-023, DEV-028 | REQ-NET-014: deterministic synthetic Ethernet provider alongside virtual CAN; verify common capability/session contracts, typed variable-length payloads, generic queries and recording-contract sink, byte-budget/loss isolation, independent clocks and CAN regressions on Windows/Linux. Mandatory before public transport/plugin SDK stabilization; no physical Ethernet scope. |
| DEV-034 | M2 | P1 | Done | DEV-002 | Independent finite-sample numeric statistics foundation for REQ-PLOT-005: minimum, maximum, arithmetic mean and endpoint difference, explicit numeric errors and deterministic tests. No measurement schema or GUI integration. |
| DEV-035 | M2 | P1 | In Progress | DEV-004 | Headless DBC interpretation priority foundation: source-qualified, channel-scoped matching with standard/extended ID distinction, independent enable and reorder, duplicate rejection and immutable raw observations. Does not implement DBC parsing or decoding. |
| DEV-036 | M2 | P1 | In Progress | DEV-004, DEV-028 | Isolated clock-correlation foundation for REQ-TIME-001: validated epoch and calibration, bounded uncertainty and validity, preserved raw timestamps and deterministic tests. |
| DEV-037 | M2 | P1 | In Progress | DEV-004, ISO-TP active TX/RX (#122, #132) | REQ-DIAG-002/003/004/006 headless UDS service framework: typed codec, NRC handling, P2/P2* and responsePending deadlines, authorized request production, TesterPresent planning, virtual UDS server and client↔server tests over virtual ISO-TP. No GUI or hardware scope. |
| DEV-038 | M2 | P2 | In Progress | #128, #131, #136 reviews | Review follow-ups: #128 visible "waiting for memory release" capture state and #134 Ethernet payload copy outside the session lock (done in #140); #131 pin CiA 306 octal/leading-zero number behavior with tests (done in #152); #136 authorized SDO abort proposal on client protocol errors before merge. |
| DEV-040 | M2 | P2 | Done | DEV-031 reader | REQ-CAN-014 increment: ASC import/export, CSV export and `canexus-cli convert` with bounded streaming, typed line errors and safe output handling (#148). BLF/MDF4 remain open. |
| DEV-039 | M2 | P1 | In Progress | DEV-037 | REQ-DIAG-007 desktop Diagnostics panel: forms and raw mode on one request model, authorization, virtual ECU over ISO-TP, bounded history with transport frames (#143 integrated). Remaining: real adapter transport on a worker thread, SecurityAccess UI, manual accessibility checks. |
| DEV-041 | M2 | P1 | In Progress | DEV-011, DEV-031 | Trigger engine: headless typed conditions, pre/post-trigger capture and bounded actions merged (#151); GUI, logging/TX actions and text syntax open. |

## Integration evidence checkpoint — 2026-12-04

Verified main at `3a7540c` includes DBC import [#105](https://github.com/JannisRln/CANexus-Studio/pull/105), Trace Jump to Live [#113](https://github.com/JannisRln/CANexus-Studio/pull/113), keyboard fixture [#114](https://github.com/JannisRln/CANexus-Studio/pull/114), Ethernet [#109](https://github.com/JannisRln/CANexus-Studio/pull/109), read-only XCP [#110](https://github.com/JannisRln/CANexus-Studio/pull/110), #111 and #112: [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47307754162) and [desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47307754156) succeeded on Windows and Linux. See [integration status](STATUS.md#integration-checkpoint-2026-12-04) and [requirement traceability](ARCHITECTURE-COVERAGE.md#december-4-integrated-evidence). The later [ordered branch integration](STATUS.md#ordered-branch-integration) verifies the four Core PRs and both follow-up branches. Lifecycle values and prerequisites above remain unchanged: early isolated work is not full task acceptance.

- DEV-024/025/022: native viewport probe and Clipboard fixture integrated, but manual accessibility, native float/redock, production cutover and related acceptance remain open.
- DEV-009: headless filter and publication benchmark increments integrated; full end-to-end desktop/reference benchmark acceptance remains open.
- DEV-011/035: priority, integer extraction, physical scaling and plain integer text import [#105](https://github.com/JannisRln/CANexus-Studio/pull/105) on main; namespace/comment regressions, refreshed-head workspace CI and exact-main native verification passed. The headless virtual workflow [#117](https://github.com/JannisRln/CANexus-Studio/pull/117) is also integrated. Full DBC workflow and desktop signal views remain open.
- DEV-029/032/036: lexical project paths, bounded channel counts and session-scoped calibration foundations on main; full loader, live/offline workflow and clock validation remain open.
- DEV-013: recorder worker [#106](https://github.com/JannisRln/CANexus-Studio/pull/106) is integrated and verified as a format-independent worker. Format selection, production routing and DEV-030 acceptance remain open.
- DEV-033: [#99](https://github.com/JannisRln/CANexus-Studio/pull/99) and [#109](https://github.com/JannisRln/CANexus-Studio/pull/109) are partial independent increments, not the synthetic Ethernet/capability/session gate. DEV-017 remains a prerequisite.
- ISO-TP and CANopen increments [#107](https://github.com/JannisRln/CANexus-Studio/pull/107) and [#108](https://github.com/JannisRln/CANexus-Studio/pull/108) are integrated and verified for their passive scope. Read-only XCP [#110](https://github.com/JannisRln/CANexus-Studio/pull/110) is integrated and verified on main for its limited scope; transport, authorization, A2L/ECU identity and symbol integration remain open. DEV-015 remains post-v1.
- DEV-008/025: Jump to Live [#113](https://github.com/JannisRln/CANexus-Studio/pull/113) is integrated at `9562e83`; all six exact-head checks passed. Exact-main workspace and native desktop passed. Shared display freeze, unseen-event counts, automatic pause and full production Trace remain open.

Start with the earliest Ready task whose dependencies are satisfied. Update this backlog and STATUS.md after every delivery. M0/M1 are an initial vertical slice, not the entire v1 feature matrix. Optional AI/MCP backlog items DEV-018..021 are proposed planning placeholders; they are not Ready until the corresponding requirements, security and schema decisions are accepted. Do not silently remove existing product requirements.
