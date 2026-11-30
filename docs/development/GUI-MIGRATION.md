# GUI migration execution and verification

**Status** Virtual desktop preview integrated; DEV-024 in progress · **Verified `main` baseline** [`9b523da`](https://github.com/JannisRln/CANexus-Studio/commit/9b523da4aa030c5fab9a79901b76d80eac6583a5)

[ADR-012](../requirements/26-adr-012-egui-craft-ui.md) records the direction. [Craft ecosystem assessment](CRAFT-ECOSYSTEM.md) records inspected sources, licensing and adoption gates. The [workspace design](../design/EGUI-WORKSPACE.md) defines the interaction and component showcase. The [backlog](BACKLOG.md) tracks implementation. The [implementation roles](IMPLEMENTATION-ROLES.md) define ownership and handoffs.

## Scope and current evidence

| Area | Observed and affected scope |
|---|---|
| GUI | `crates/canexus-gui` remains the Slint/pbSlintDock single-window comparison baseline through cutover. The isolated egui/Craft desktop preview now includes virtual capture, Trace and Inspector plus a separate native Trace/Plot fixture. This is preview evidence and does not complete production cutover, native floating lifecycle, persistent workspace parity or production engineering Trace. |
| Toolchain and packaging | The workspace and CI pin Rust 1.100.0. The isolated preview uses the same pin and a single locked egui family. DEV-024 continues distribution and accessibility verification. DEV-025 owns the production shell and synchronized workspace, packaging and CI cutover after its gates pass. |
| Core, recorder and clients | DEV-004 through DEV-007 are established. DEV-023 and data-path work own independent budgets and overload behavior. DEV-013 owns record format and streaming. Keep the headless client/provider contract toolkit-independent throughout. Scope analysis and memory settings from [PR #23](https://github.com/JannisRln/CANexus-Studio/pull/23) are tracked separately. |
| Specs and open work | The accepted UI-presentation requirement keeps its stable ID. See the [architecture coverage matrix](ARCHITECTURE-COVERAGE.md) for requirement mappings and the [backlog](BACKLOG.md) for active implementation tasks. |

## Staged delivery

| Phase and owners | Deliverable and exit evidence |
|---|---|
| 1 · Architecture and ecosystem | Review effective source, licenses, requirements, open PRs and platform limits. Merge the ADR and migration plan after review. Product evidence for the old and new stacks remains distinguishable. |
| 2a · DEV-024 native/dependency proof | Use an isolated example or worktree on a short-lived branch. Produce an exact Cargo graph, candidate feature list, matching toolchain, license inventory and launch evidence. Render an empty workspace with Craft tabs/dock, a fixed visible Trace fixture, sampled Plot and theme switch. Exercise snapshot save/load and screen-reader checks on both OSes. Keep the proof independent of production Core and distinguish X11 and Wayland. |
| 2b · DEV-025 shell, catalog and cutover | Port single-window behavior and build the native shell with welcome state, command palette, settings and interactive component showcase. Record release binary startup/memory, verify equivalent behavior and update pinned builds/packaging. After passing, remove Slint dependencies, `build.rs`, native asset checkout and exception if unused. Keep the previous working release reproducible by its commit. |
| 2c · DEV-022 native docking | Verify floating, redock, DPI/focus/monitor removal and launch recovery in an isolated host example. Use native Windows and X11 and report the Wayland path explicitly. A deterministic docking model test is paired with real native evidence. Keep production support claims limited to verified combinations. |
| 3 · DEV-008/009 and engineering views | Integrate virtual CAN → bounded ingest → history → paged Trace. Ship Chronological/Fixed, independent filters/sorts, Inspector, keyboard/status and loss visibility. DEV-009 supplies end-to-end and soak harness. Follow with hardware DEV-010, DBC DEV-011, recorder DEV-013, then plots, measurement commands, diagnostic views and databases per domain acceptance. |
| 4 · DEV-026, DEV-017/018 and automation | Validate an external dockable panel and a second provider. Keep built-in descriptors up front and only freeze a public API after lifecycle/compatibility tests. Introduce optional local read-only runtime MCP with cancellation, audit and fixture contracts. Compare optional Craft development tools separately. |
| 5 · DEV-027 community readiness | Write contributor and release guides, suitable open-source starter tasks, dependency and asset notices, and generic upstream contribution candidates. Document formal association steps as an owner decision. |

## DEV-024 evidence

The project owner confirmed ADR-012's egui/eframe direction with Craft as the preferred docking candidate. Slint/pbSlintDock remains the comparison baseline through cutover. On the integrated baseline `9b523da`, the exact `main` workspace Actions run [46373722652](https://github.com/JannisRln/CANexus-Studio/actions/runs/46373722652) and desktop Actions run [46373722752](https://github.com/JannisRln/CANexus-Studio/actions/runs/46373722752) succeeded. Local verification used Rust 1.100.0 and passed workspace formatting, Clippy, build and 71 Rust tests.

| Check | Result |
|---|---|
| Dependency pins and headless isolation | The [preview lockfile](../../examples/craft-desktop/Cargo.lock) resolves the nine patched egui/eframe packages at `6d518fc799681571963842f95b55a6b68431b15a`, three Craft packages at `249a41bd9306a1b34330ac94e596a1a8b881378a` and winit at `a517b3846ee8457d84ee4975110bfda6797c44dc`. Core has no dependencies and CLI depends only on Core. The preview is a separate Cargo workspace and consumes Core through a path dependency. |
| Toolchain and features | The pinned Craft and egui manifests declare Rust 1.95, and winit declares 1.70.0. Locked builds passed with the project pin Rust 1.100.0. The [preview manifest](../../examples/craft-desktop/Cargo.toml) enables AccessKit and default fonts on both targets, Glow with X11 and Wayland on Linux, and WGPU with DX12 on Windows. |
| Dock fixture | [PR #33](https://github.com/JannisRln/CANexus-Studio/pull/33) added an actual standalone native Trace/Plot fixture. CI exercised it on Windows/DX12, Linux/X11 and Weston headless Wayland. This proves those fixture launches and rendered contents on the tested runners. It does not prove floating-window lifecycle, all display scales or manual screen-reader interaction. |
| Packaged preview | Integrated PRs #32–39 provide a virtual desktop preview with capture, Trace and Inspector plus packaging, headless CLI and Trace history fixes. The headless `virtual-trace` command is shipped. The package verifier matched all 522 staged Ubuntu entries and 374 staged Windows entries to their extracted installed payloads. The Windows installer also has unverified uninstaller extras and the earlier package showed a direct `VCRUNTIME140.dll` import; follow-up packaging evidence is tracked in PR #37 and #40. These checks do not establish native floating, focus or monitor recovery, which remain DEV-022 work. |
| License and assets | The isolated preview lockfile and package notices provide a per-target inventory. PR #37 verified staged-file correspondence for Ubuntu and Windows payloads. PR #40's static CRT follow-up passed its CI, but remains a separate open PR and is not integrated evidence for `main`. Review of uninstaller behavior, shipped asset notices and native library distribution terms remains open. |
| Automated accessibility API | PR #41 is open. Its first CI run failed while locating controls on Linux and Windows. Linux AT-SPI checks were subsequently verified locally using numeric roles. The Windows UIA path has diagnostic coverage but no successful CI proof recorded here. These API checks do not replace manual Narrator or Orca acceptance. |
| Linux clean-host launch | PR #43's Ubuntu 24.04 Xvfb launch passed locally from a clean image with the required X11 libraries. Its CI result was still in progress at this documentation baseline. This is clean-host launch evidence, not a screen-reader or Wayland acceptance result. |
| Multiple Trace panels | PR #44 is an isolated draft with local tests passing for separate panel modes and capture-reset behavior. It is partial REQ-TRACE-018 evidence only. Per-panel column state and production integration remain open; there is no production cutover. |

## Benchmarks and measurement

The new UI targets below extend the [analysis reference profiles](../requirements/25-analysis-release-baseline.md#proposed-performance-and-memory-acceptance-gates). The 50,000 events/s workload remains the reference for comparing the two hosts. The 100,000 events/s figure is a stretch profile. Use the RAM and destination settings active in each run as inputs. Publish actual results separately from the targets.

| Scenario | Proposed workload and decision criterion |
|---|---|
| Hardware and build | One candidate reference box shared between Windows and Linux, a Ryzen 5 5600G-equivalent six-core system, 16 GiB RAM, SSD and fixed 1920×1080 60 Hz display. Reserve at least 128 GiB for the 24-hour recorder test or record an alternate retention policy. Record exact CPU, GPU/driver, OS version, compositor, renderer, Rust version, dependency lock, power mode and fixture hashes. Use release builds. Report Windows plus Linux/X11 and Linux/Wayland separately where the host offers both. |
| Startup and idle | Measure process launch to first input-capable presented frame across at least 20 cold starts. Proposed p95 < 1 s after the baseline gates. After 60 s quiet settle, measure CPU and main-process memory over 5 min. Compute CPU share as aggregate process CPU time divided by the product of elapsed wall time and the number of logical CPUs. Targets < 1% idle host CPU and < 100 MB idle main-process RSS/working set. Publish private bytes, GPU allocation and worker totals separately where available. Verify idle repaint counts. |
| Ingest and interactive Trace | Reuse the 50k events/s, 30-min reference, and test a second 100k events/s stress profile with the same CAN/CAN FD mix, seeded traffic and counts. Compare raw ingest and UI runs with a recorder/test sink. Expect zero GUI-induced acquisition loss and report driver, admission, decoder, recorder, history and view coalescing independently. Test 10M disk-indexed events with capped visible slices and cancellation. |
| Display and panel scale | Two live Trace views, ≥20 dockable panels registered and ≥100 live signals across numeric/plot views in the full engineering profile. Record visible vs hidden panels, update rates and panel counts. Target 60 FPS on the reference display during a sustained scroll/zoom, p95 UI render work ≤ 16.7 ms, and p95 input-to-present ≤ 50 ms over 200 timed inputs. Report presented frame intervals and misses independently of CPU render work. |
| Recording and soak | Run a representative 24-hour virtual session at a fixed 5k events/s plus a separate continuous ≥8 GiB recording with bounded RAM. Record file growth, independent-reader counts, buffer high-water marks and restart behavior. Include destination-full and writer-stall variants. Measure main-process memory and per-pool usage against the selected RAM profile. |
| Failure and recovery | Stall the view, hide a workspace, stop a consumer and drop a display during capture. Verify recording status remains responsive, captured identities agree with the headless run and render state recovers. Inject bad layouts, stale query generations and incompatible extension manifests. |

Compare the isolated GUI hosts using identical synthetic interaction scripts for shell, layout and idle measurements. Retain the Slint spike's actual measured scope when comparing old- and new-host results. Once DEV-008 lands, add the production Trace workflow as a new reference. Record three measured trials for sustained comparable scenarios, percentiles, raw artifacts, settings, observed variance and sampling units. Use ordinary CI for correctness and deterministic bounds. Use dedicated display/hardware hosts for performance, renderer behavior and timing claims.

### Manual screen-reader acceptance, still open

Run this checklist on the native Windows build with Narrator and on Linux with Orca on the target desktop stack. Record OS, screen-reader version, display scale, renderer, commit and observed result for each run. These are human acceptance checks, separate from automated UIA/AT-SPI API tests.

- Start the application and move through the workspace using keyboard navigation only. Confirm focus is visible and follows a sensible order through the main window, dock tabs, Trace controls, rows and Inspector.
- Listen to the accessible names and roles for Start/Stop, mode selection, filters, sort controls, Follow/Freeze and Trace rows. Confirm labels communicate state changes and distinguish selected rows and columns.
- Select a Trace row and verify its CAN ID, frame format, timestamp and payload can be understood and the Inspector reflects the selected frame. Change mode and filters, then confirm the updated state is announced.
- Open and close panels, switch tabs and return focus to the originating control. Confirm keyboard operation remains possible without relying on pointer input.
- Repeat at the supported display scale settings. Check that labels, focused controls, selection indication and status text remain visible and readable.

Record failures with a short reproduction and do not treat an automated accessibility API pass as completion of this manual checklist.

## Implementation and integration rules

- Prepare separate feature branches, owned file sets and PRs using the repository's workflow. The dependency spike owns a standalone example and scratch feature pins. Cutover alone owns the production GUI manifests and shared CI. Keep Core-only and recording tasks parallelizable.
- Use the repository project-state validator plus Rustfmt, Clippy, build and tests for actual Rust changes. Run native and headless checks separately. Save fixture hashes and event counts, platform reports, screen-reader flows and performance run manifests and reference them by commit. See the requirements-to-evidence matrix in ADR-012.
- If an upstream/native gate fails, file the reproduction locally, identify the required fallback and adjust the feature matrix. A reversible in-window docking path keeps analysis usable while native float work continues. Preserve stable command IDs, persisted schema, project resources and existing tests through any fallback or toolkit adapter swap.
