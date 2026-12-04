# CANexus-Studio — Architecture Entry Point

**Source inspection baseline:** integrated `main` at [`a22fa79`](https://github.com/JannisRln/CANexus-Studio/commit/a22fa790567eaaf80944d3aab187a8317df33534). See [STATUS.md](STATUS.md) for subsequent integrations and exact CI evidence.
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
| `crates/canexus-core` | Headless typed CAN/CAN-FD models, timestamp/source/event primitives, deterministic virtual CAN, bounded generic batch ingress and bounded source-local RAM Trace history/query, virtual capture sessions, DBC interpretation priority, numeric sample statistics and clock correlation |
| `crates/canexus-cli` | Headless `virtual-trace` command runs virtual capture through bounded RAM Trace and reports accepted, received and retained frames plus loss counters. Other capture and analysis command paths remain open. [CLI usage](../../README.md#headless-virtual-trace) |
| `examples/craft-desktop` (`canexus-studio`) | Native egui/eframe host with Craft workspace integration, virtual capture controls, Trace and Inspector. The desktop preview is built and packaged from the root workspace. |

The current source code does not include a physical HAL, production recorder, protocol engines, central measurement engine, general application service facade or stable external plugin ABI. Successful Rust CI must not be confused with interactive GUI/hardware validation.

## Architectural dependency direction

`GUI / CLI / scripts / optional AI adapters` → **application services** → **headless domain/runtime services** → **typed core and HAL contracts** → vendor/device implementations.

The application remains a **modular in-process Rust monolith**. The desktop host consumes bounded projections outside the capture hot path. External IPC is reserved for isolation or integration. The project owner confirmed the [ADR-012](../requirements/26-adr-012-egui-craft-ui.md) direction of egui/eframe with Craft as the preferred docking candidate. DEV-DEC-013 makes this preview the sole active desktop host and preserves the former Slint/pbSlintDock baseline at `98e73db` in Git history. DEV-024/025 still track native-platform acceptance and production cutover. The current three-crate workspace need not be split into many crates before responsibilities have been prototyped and verified.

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
