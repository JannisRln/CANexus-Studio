# AI contributor notes

This repository uses Markdown specifications under `docs/requirements/` as the sole source of truth for product requirements. Do not create GitHub Issues for requirements.

## Rules

- Read `docs/requirements/README.md` and relevant domain files before designing or implementing changes.
- Keep requirement IDs stable; document changed/superseded behavior.
- Separate **confirmed decisions** from **proposals**. Do not silently mark Proposed requirements as Accepted.
- All code-generated Doxygen comments must be **in English**.
- Application: headless Rust Core and Windows/Linux desktop. egui and eframe are the target with Craft UI as the preferred component and docking candidate. Follow [ADR-012](docs/requirements/26-adr-012-egui-craft-ui.md) and its evidence gates. The owner directed removal of Slint/pbSlintDock from the active repository; preserve its comparison baseline in Git history only. The egui/Craft production desktop package is `canexus-studio` in `crates/canexus-studio`, a member of the root workspace. Its independent docking/showcase examples are Cargo example targets inside that crate.
- ECU projects must not be reorganized or populated with CANexus runtime files. Only the root `canexus.toml` is mandatory; optional shared configuration is modular per [ADR-014](docs/requirements/29-adr-014-modular-project-storage.md). Pages are discovered without include lists.
- Resolve project resources relative to that project's configuration file; do not require simultaneous worktree management.
- Keep UI responsive and data acquisition independent of display refresh.
- UI/UX work must follow the owner-supplied root `DESIGN.md` (Design Reference V2) as the binding visual reference once imported. Reuse the native shared `design_system` and Craft components; HTML/CSS references are not an application frontend. Until the original assets are available, preserve the existing palette and do not invent replacement design values. Product requirements and ADRs remain authoritative for behavior and safety. Record technical deviations and native qualification evidence in [the V2 integration register](docs/development/DEV-025-design-reference-v2.md).
- Do not implement a CAN-only generic event model: the architecture must allow future Ethernet and other transport plugins, while preserving efficient typed CAN hot paths.
- Trace must support chronological/fixed modes, column sorting/filtering, and independent per-view state.
- The unified Signal Explorer supports module-specific details; native plugins and scripts are distinct extension mechanisms.
- Prefer verifiable acceptance criteria and explicit failure handling.

- v0.7 Accepted decisions live in `docs/requirements/17-decisions-v0.7.md`; the canonical domain files are 12–16.
- Python tests live in user-referenced Python files, editable through external editors, and run through GUI/CLI using isolated per-script-session worker processes.
- Third-party dockable panels and a fully configurable command dispatcher are product goals. Keep GUI toolkit types out of public extension contracts and prove lifecycle and versioning before stabilizing the SDK.
- Do not claim generic flashing recovery, unrestricted vendor diagnostics support, or cross-device precise synchronization without evidence.

## Chat-only implementation workflow (mandatory)

- Before any implementation, read docs/development/README.md, STATUS.md, BACKLOG.md, DECISIONS.md and relevant requirements; inspect the current main commit and code.
- The repository is the only durable progress record across chats; never rely on previous chat memory as the implementation source of truth.
- Choose a Ready task with satisfied dependencies; independent tasks may run in parallel. Check active branches, open PRs and task ownership before starting to avoid duplicate work.
- Use task branches and pull requests for substantial, risky or parallel changes; direct pushes to main are allowed for small isolated changes. Do not use GitHub Issues for task tracking.
- Mark tasks Done only after integration into main and recorded verification. Coordinate STATUS.md and BACKLOG.md updates to avoid overwriting parallel work; never force-push main.
- Every delivery must report commit SHA, actual tests/CI results, failures, remaining tasks and next action. Do not claim CI passed unless a run confirms it.
- Add tests and maintain Windows/Linux CI; Rust checks become active after Cargo.toml exists.
- CAN Signal Generator and XCP-driven generation are not part of v1; retain extension points only.
