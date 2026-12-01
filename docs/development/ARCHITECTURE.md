# CANexus-Studio — Architecture Entry Point

**Source inspection baseline:** integrated `main` at [`9b523da`](https://github.com/JannisRln/CANexus-Studio/commit/9b523da4aa030c5fab9a79901b76d80eac6583a5), with the verified PR #32–39 preview and headless increments.
**Target state:** technical proposal, not proof of product requirement acceptance or feature completion.

- [Requirements coverage and delivery gates](ARCHITECTURE-COVERAGE.md) maps the requirement families to owners, contracts, open decisions and acceptance evidence.
- [Target software architecture](TARGET-ARCHITECTURE.md): responsibility boundaries, typed data flow, runtime sessions, workers, memory ownership, application services, HAL, extensibility and implementation gates.
- [Architecture weaknesses and remediation plan](ARCHITECTURE-REMEDIATION.md): source-backed limitations, severity, planned corrections, dependencies, parallel ownership and acceptance tests.
- [Implementation status](STATUS.md) and [development backlog](BACKLOG.md): actual merged work, task state and CI evidence.
- [Requirements index](../requirements/README.md): canonical product requirements and accepted/proposed distinction.
- [ADR-011, core architecture](../requirements/22-adr-011-high-performance-core-architecture.md), [ADR-009, Trace](../requirements/20-adr-009-high-performance-can-trace.md) and [ADR-008, measurement](../requirements/23-adr-008-central-measurement-engine.md): detailed proposed architectural contracts.

## What exists on main

The Rust workspace contains:

| Crate | Actual current role |
|---|---|
| `crates/canexus-core` | Headless typed CAN/CAN-FD models, timestamp/source/event primitives, deterministic virtual CAN, bounded generic batch ingress and bounded source-local RAM Trace history/query |
| `crates/canexus-cli` | Headless `virtual-trace` command runs virtual capture through bounded RAM Trace and reports accepted, received and retained frames plus loss counters. Other capture and analysis command paths remain open. [CLI guide](../../crates/canexus-cli/README.md) |
| `crates/canexus-gui` | Slint + pbSlintDock single-window feasibility host and comparison baseline through cutover; the isolated egui/Craft preview remains separate and is not production GUI integration |

The current source code does not include a physical HAL, production recorder, protocol engines, central measurement engine, general application service facade or stable external plugin ABI. Successful Rust CI must not be confused with interactive GUI/hardware validation.

Fetched `main` at `4c4c69d` includes merged PR #40's static CRT packaging change and PR #42's dependency graph check. PR #40's Windows package job verified absent direct VCRUNTIME/MSVCP imports at its PR head. The exact post-merge desktop run [46426759200](https://github.com/JannisRln/CANexus-Studio/actions/runs/46426759200) and PR #42 dependency graph workspace run [46426804202](https://github.com/JannisRln/CANexus-Studio/actions/runs/46426804202) are still running. The latest fully verified `main` baseline remains `9b523da`. [PR #40](https://github.com/JannisRln/CANexus-Studio/pull/40) · [PR #42](https://github.com/JannisRln/CANexus-Studio/pull/42)

## Architectural dependency direction

`GUI / CLI / scripts / optional AI adapters` → **application services** → **headless domain/runtime services** → **typed core and HAL contracts** → vendor/device implementations.

The application remains a **modular in-process Rust monolith**. The desktop host consumes bounded projections outside the capture hot path. External IPC is reserved for isolation or integration. The project owner confirmed the [ADR-012](../requirements/26-adr-012-egui-craft-ui.md) direction of egui/eframe with Craft as the preferred docking candidate. The isolated desktop preview exercises virtual capture, Trace and Inspector; the headless `virtual-trace` command and bounded Trace history increments are integrated. The preview does not constitute production cutover, and the Slint/pbSlintDock host remains the comparison baseline until DEV-025 passes its gates. The current three-crate workspace need not be split into many crates before responsibilities have been prototyped and verified.

## Implementation and verification rules

Keep existing functional API contracts where sound, fix correctness and bounded-memory limitations before relying on them for hardware workflows, and benchmark before optimizing allocation layout. Document every migration with requirement → implementation → test → CI evidence and unresolved limitations.

The pinned Rust toolchain is described in `rust-toolchain.toml`. On a development machine with Rust installed, run:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --all-targets
cargo test --workspace --all-targets
```

GitHub Actions runs the configured Windows and Linux jobs. Headless tests do not verify native floating windows, actual adapter clocks, bus behavior or full end-to-end performance. Each such claim requires its own reproducible evidence.
