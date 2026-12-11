# DEV-024 — Craft framework update candidate (2026-12-11)

Status: **In Progress / unqualified**. Owner requested an update to reuse the new Craft components. This branch is an isolated transition candidate, not a production cutover. ADR-012, DEV-022/024/025 and all existing native acceptance gates still apply.

## Pins and migration boundary

- Production docking remains on craft-ui `249a41bd9306a1b34330ac94e596a1a8b881378a` with `native-windows`.
- Opt-in `craft-next` enables the new facade as `craft_ui_next` at `09947505e1f81a1ad7c7be5297ca1de57ae8c405` (upstream main inspected 2026-12-11).
- All egui/eframe patches move together to `c81dc5608eb54a4c3ab3894ac1bc4401a1c1befe`; winit moves to `e5ef8d206d4534296b198ea1299011910e785874`, the paired upstream pins. One egui family must remain in the resolved graph.
- The upstream facade has replaced the legacy `DockArea`, `DockStyle`, `DockContent`, `Layout` and `native-windows` surface with new docking components and the craft-behavior dock model. Do not remove the legacy dependency or rewrite persisted layouts before the migration is verified.
- The alias is a temporary bridge for component evaluation, not a second application design system. New framework derives may require a canonical `craft_ui` crate name; full integration must resolve that explicitly.
- Coordinate shared GUI APIs with #371 (design system), #377 (shell), #370 (launcher) and #373/#375/#376 (inspector and engineering widgets). This increment changes no production Rust source, tokens, project schema or layout semantics.

## Verification gates

1. Resolve the real Cargo.lock using Cargo on the pinned Rust 1.100.0 toolchain. Do not hand-edit dependency checksums or claim locked builds before the generated lock is committed.
2. Run `cargo tree --locked -p canexus-studio --features craft-next -d`; verify egui, eframe and winit source unification, license and dependency growth, headless isolation.
3. Run standard Windows/Linux locked workspace Clippy, build and tests plus an explicit `cargo check --locked -p canexus-studio --all-targets --features craft-next` on both platforms.
4. Verify native float/redock, layout persistence/recovery, keyboard/accessibility, X11/Wayland/Windows, DPI and monitor recovery; preserve existing layout format or document a tested migration.
5. Coordinate incremental widget adoption in the shared design system; retire the temporary legacy dependency only after full native parity.

Local Cargo and network checkout are unavailable in this session. [Hosted lock resolution](https://github.com/JannisRln/CANexus-Studio/actions/runs/48721367420) completed successfully using Rust 1.100.0 and `cargo metadata --format-version 1 --all-features`. The generated lockfile was recovered from the job output and SHA-256 verified byte-for-byte (`badd841a6a0801246566378426eb67fa5b95f4f685e9a2a47c2e949d40889649`) before committing. Its 582 resolved packages include one each of egui, eframe and winit at the intended pins; the old and new Craft revisions intentionally coexist. Resolution is not a successful build. Standard locked CI and an opt-in all-targets check on both OSes remain required; native acceptance remains outstanding. Do not merge before the gates pass.
