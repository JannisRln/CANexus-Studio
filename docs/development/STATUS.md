# Implementation status

**Phase:** M1 — PR #46 integrated the virtual workspace preview and PR #59 added a native component showcase; full product cutover remains open.
**Active task:** DEV-024 platform and accessibility acceptance remains In Progress; DEV-009 full GUI end-to-end and benchmark acceptance remains Planned. Current follow-ups are PR #48 per-panel columns, PR #67 benchmark queue calibration, PR #68 showcase accessibility CI integration, PR #69 hosted Windows UIA names, and PR #70 Comparison Trace accessible names.
**Latest verified `main`:** [`c651157`](https://github.com/JannisRln/CANexus-Studio/commit/c651157804b86dfedc9d1f99c8d53926f3083feb). Exact-main workspace CI [47046614974](https://github.com/JannisRln/CANexus-Studio/actions/runs/47046614974) and desktop CI [47046614880](https://github.com/JannisRln/CANexus-Studio/actions/runs/47046614880) passed.
**Integrated evidence:** PR #47 adds independent saved column visibility for Trace panels; PR #57 adds hosted native Windows keyboard and per-user install/uninstall checks; PR #65 extends the bounded histogram and records a long synthetic diagnostic that failed the zero-loss criterion; PR #66 adds an opt-in showcase X11 AT-SPI regression fixture, wired on candidate PR #68; PR #69 adds hosted Windows UIA checks for the showcase names. PR #51's hosted same-install removal evidence covers 385 staged payloads and the uninstaller pair, not clean-Windows lifecycle. See the [Dec. 3 checkpoint](#working-state--2026-12-03), prior [dated evidence](#working-state--2026-12-02), and [distribution audit](DEV-024-distribution.md#follow-up-windows-font-provenance--2026-12-02).
**Open platform acceptance:** Manual Narrator/Orca workflows, human Wayland screen-reader acceptance and fixture robustness, a separate clean Windows installer/uninstaller lifecycle, DEV-022 floating/focus/monitor recovery and full production GUI cutover remain open. DEV-024 is not Done.
**Last updated:** 2026-12-03
**Branch policy:** Hybrid: PRs for substantial/risky/parallel tasks; direct main pushes allowed for small isolated changes

The latest fully verified main is `c651157` above. Earlier checkpoints `cfb3e8f`, `1834bda`, `55519e8`, `92158b5`, `c00e11f` and `635dfb3` remain tied to their exact CI runs or artifact reviews below. [ADR-012](../requirements/26-adr-012-egui-craft-ui.md) is the forward GUI direction. Older DEV-008/022 ownership and Slint host notes below are historical.

## Rust 1.100 and legacy PR reconciliation

- The workspace, local pin and CI use Rust 1.100.0. DEV-024 uses the same toolchain to evaluate the GUI dependency graph.
- The additional coverage from PRs #13 and #14 checks typed non-CAN identity, fractional timestamp conversion and ordered virtual replay of 32,768 frames at one tick. The current timed Virtual CAN adapter and the already integrated DEV-003/004/005 behavior remain the product baseline.
- Local Linux verification with Rust 1.100.0 passed Rustfmt, Core/CLI Clippy, Core/CLI build and 43 tests. Cross-platform workspace results are recorded by the integration PR and GitHub Actions. Native GUI, hardware and performance verification are separate.

## DEV-023 shared-batch budget

- Ownership: Core ingestion on `feat/DEV-023-batch-budget`. [PR #27](https://github.com/JannisRln/CANexus-Studio/pull/27) merged as `0b058dc`; its [main CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/45429678132) passed on Windows and Linux.
- REQ-ARCH-006/007: `BoundedIngest::with_budget` reserves inline batch storage before staging, transfers it to shared immutable handles without a payload copy, and releases the charge on last-owner drop. Producer admission rejection counts and provenance are readable independently of subscriber queues.
- Fixtures: concurrent reservations, two producers with pinned handles, Trace eviction with an external owner, sparse flush, rejected admission and resumption, and storage release on producer drop and shutdown.
- Local verification on Linux with Rust 1.100.0: workspace Rustfmt, Core/CLI Clippy with warnings denied, Core/CLI all-target build, 47 Rust tests and project-state validation passed.
- Runtime handoff: DEV-028 passes one shared budget to its producers and exposes rejection counters. The budget covers inline batch storage and fixed metadata. Other pools, recorder reservations, live profile changes and process memory verification remain open.


## Virtual analyzer desktop preview

The installable virtual desktop preview on `main` connects the headless capture session to bounded RAM Trace history and exposes Start, Stop, frame inspection, ID and format filters, column sorting, follow and independent freezing of the view. PRs #40–43 extend package and automated accessibility evidence; PR #45 records manual acceptance steps. This remains preview scope, not the production GUI. Rust tests cover the worker and Trace projection. The package workflow runs the capture smoke from the installed Windows x64 executable and from the unpacked Ubuntu 24.04 amd64 package under Xvfb.

The preview scope is the virtual desktop workflow. Weston smoke verifies a Wayland launch and capture on the CI compositor; PR #56 adds a passing native Wayland AT-SPI workflow. Human Wayland screen-reader acceptance and fixture robustness remain open, as do native floating, manual Narrator/Orca workflows, clean Windows installer lifecycle, production cutover and simultaneous independent Trace panels. DEV-024, DEV-025 and DEV-009 are not Done. [Desktop preview guide](../../examples/craft-desktop/README.md) · [Distribution evidence](DEV-024-distribution.md#follow-up-windows-font-provenance--2026-12-02)

## DEV-028 headless virtual capture sessions

- Ownership: Core on `feat/DEV-028-capture-session`, based on DEV-023 merge `0b058dc`.
- The host orders intake, flush deadlines, subscription changes and stop. Virtual adapters remain caller-driven in synthetic time. The service owns the live flush timer and uses bounded per-source receiver queues with a drop-newest policy. Stop tracks delivery until the batch is taken from the queue.
- Local Linux verification with Rust 1.100.0 passed workspace Rustfmt, Core/CLI Clippy with warnings denied, Core/CLI all-target build, 58 Core tests, project-state validation and five Git hook tests. Public session acceptance is covered in [capture_session.rs](../../crates/canexus-core/tests/capture_session.rs).

| Acceptance | Integration tests |
|---|---|
| RAM-only virtual CAN/CAN-FD, including idle real-time publication and first-frame deadlines | `running_service_publishes_one_fd_frame_without_follow_up_input`, `manual_clock_flushes_from_the_first_frame_and_not_before_its_deadline` |
| Concurrent timer and stop, receiver drain, idempotent completion and a pinned slow receiver | `timer_and_stop_share_one_publication_and_completion_at_the_deadline`, `stop_allows_a_waiting_receiver_to_drain_the_tail`, `stop_is_bounded_with_a_full_queue_and_a_pinned_external_batch` |
| Dynamic batch boundaries, independent loss counters and observed sequence bounds | `joining_and_leaving_close_the_partial_batch_at_the_documented_boundary`, `repeated_queue_overflow_is_local_and_reports_only_known_sequence_bounds` |
| Reconnect with reused source and sequence identity | `reconnect_rejects_old_results_and_keeps_old_deadlines_generation_local` |
| Shared batch memory, pin lifetime, recovery and 64-bit multi-GiB limits | `shared_budget_accounts_for_two_sources_and_recovers_after_the_last_reference`, `multi_gib_budget_is_representable_without_allocating_it` |

The Core regression test `receiver_winning_the_lock_after_expiry_cannot_take_the_tail` schedules a receiver ahead of the stop waiter at expiry and verifies the frozen loss result.

The follow-up `fix/DEV-028-retain-detached-loss` keeps the last receiver snapshot on each detached handle and maintains per-source detached loss totals in both live and stopped health. The integration test `detached_receiver_losses_survive_replacement_and_stop` verifies two overflows, a queued discard, replacement and final status. The local Linux workspace build, Clippy and all 61 Rust tests passed on Rust 1.100.0.

Latest loss details give the first and last observed sequence plus the actual count. Cumulative counts distinguish budget rejection, per-receiver overflow and queued deliveries discarded during detach or stop. Queue metadata and overall process memory have separate accounting. DEV-009 retains the latency and process-memory benchmark, DEV-010 owns physical adapters, and DEV-013/030 retain optional recording and disk Trace history. No capture latency or process-memory target is claimed here.

## Implemented

- Product requirements and architecture documentation.
- MIT license.
- Chat-driven implementation planning and status tracking.
- Minimal Rust workspace (`canexus-core`, `canexus-cli`), pinned toolchain and cross-platform Rust CI.
- DEV-004 typed CAN/CAN-FD frame and timestamp model (PR #11).
- DEV-005 deterministic virtual CAN fixture source with virtual clock (PR #15, merged).
- DEV-006 bounded, transport-neutral event ingestion with shared immutable batches, explicit overload and shutdown behavior (PR #17, merged).
- DEV-007 bounded, source-local RAM Trace history with versioned paginated queries, CAN filters and separate eviction/ingress-loss diagnostics (PR #18, merged).
- DEV-003 **Done within the documented minimal single-window feasibility scope** (PR #12): Slint/pbSlintDock workspace, dock callbacks, layout snapshot and engine-level float tests. DEV-022 owns the unimplemented native float lifecycle; DEV-008 owns production Trace UI.

## Not implemented

The installed virtual analyzer is a desktop preview; a production Trace GUI, production egui/Craft shell, native floating lifecycle, physical HAL, disk-backed history, real recorder and protocol implementation are not yet delivered. DEV-005 provides a headless virtual fixture source and DEV-006 provides bounded fan-out. The CLI includes `virtual-trace`, which runs virtual capture through bounded RAM Trace and reports accepted, received and retained frames with loss counters. DEV-009's full GUI end-to-end/benchmark acceptance remains Planned. Other capture and analysis command paths remain open. DEV-003 is a limited Slint feasibility spike.

## Verification evidence

DEV-002 PR #10 CI completed successfully on Windows and Linux (four jobs): https://github.com/JannisRln/CANexus-Studio/actions/runs/42499919323 . PR #10 was squash-merged to main at `d3ee9e87`. This verifies the PR head; post-merge main CI should be checked separately. No hardware tests were performed.

DEV-004 PR #11 CI succeeded at head `489f620b`, squash-merged as `e9090748`. DEV-003 PR #12 CI succeeded at head `8f42d11d`, squash-merged as `bef8513d`. Post-merge combined main CI has not yet been confirmed.

## DEV-005 integration and DEV-006 current work

- **DEV-005 Done:** PR [#15](https://github.com/JannisRln/CANexus-Studio/pull/15) was squash-merged on 2026-11-08 as `2ef21cbe87f3a03b5db57fc46efcc5cf2ba08a0f`. Final PR-head CI [run 42517487438](https://github.com/JannisRln/CANexus-Studio/actions/runs/42517487438) passed all Windows/Linux jobs at `4486f4bb`.
- **Post-merge main verification:** [run 42519479786](https://github.com/JannisRln/CANexus-Studio/actions/runs/42519479786) for `2ef21cbe` succeeded: Windows/Linux project-state, Rustfmt, Clippy `-D warnings`, workspace build and all-target tests; Linux Git hook tests passed. No local Cargo/rustfmt were executed. No native GUI/hardware tests performed.
- **DEV-006 In Progress:** branch `feat/DEV-006-bounded-batch-ingestion`, PR [#17](https://github.com/JannisRln/CANexus-Studio/pull/17). The initial head failed rustfmt in the Rust jobs; the formatting was corrected and a new CI run is required before any merge. The branch implements generic, nonblocking shared batches, bounded consumer queues, observable drops/failures and shutdown tests. It is **not yet merged** into main.
- **Parallel conflict:** PR [#14](https://github.com/JannisRln/CANexus-Studio/pull/14) is a duplicate DEV-005 implementation with overlapping files and an unmerged PR #13 dependency. Do not merge #14 unchanged now that #15 is integrated; review any distinct tests separately.

## DEV-006 verified integration and DEV-007 active work (2026-11-09)

- **DEV-006 Done:** [PR #17](https://github.com/JannisRln/CANexus-Studio/pull/17) squash-merged as `72dd5f2223b6071ec8c7b6eb570670c66c79660b` after final-head [CI run 42520106070](https://github.com/JannisRln/CANexus-Studio/actions/runs/42520106070) completed successfully on Windows/Linux: Rustfmt, Clippy `-D warnings`, workspace build, all-target tests and project-state validation (Linux Git-hook tests passed).
- **Main verification:** [run 42564374489](https://github.com/JannisRln/CANexus-Studio/actions/runs/42564374489) completed successfully at merge commit `72dd5f22`. Neither manual native GUI nor hardware tests were run; local Cargo and rustfmt are unavailable.
- **DEV-007 In Progress:** branch `feat/DEV-007-trace-history`, [PR #18](https://github.com/JannisRln/CANexus-Studio/pull/18). Implements source-local typed RAM retention, whole-batch FIFO eviction with independent ingress loss provenance, bounded pages and CAN filters with integration tests. Initial PR CI failed rustfmt; the formatter diagnostics were incorporated, and latest PR head must pass all required checks before merge.
- **Scope limit:** Global memory consumed by batches retained by other Arc owners is not bounded by history alone. Separate admission/credit accounting and durable loss notification are still open.
- **Coordination:** Older PR #14 duplicates DEV-005 and conflicts with already integrated work; PR #13 is stale against the integrated Clippy fix. Do not merge these old branches unchanged.

## DEV-007 verified integration (2026-11-09)

- **DEV-007 Done:** [PR #18](https://github.com/JannisRln/CANexus-Studio/pull/18) squash-merged as `3c53f1eec5956fbee79663e00bfc38622ccbd9fa`. Final PR-head [CI run 42565427749](https://github.com/JannisRln/CANexus-Studio/actions/runs/42565427749), head `28978ae881024684ce4cfb5ee9e4cea6763eaf89`, passed all four Windows/Linux jobs after Rustfmt and Clippy corrections.
- **Main verification:** [run 42566143742](https://github.com/JannisRln/CANexus-Studio/actions/runs/42566143742) completed **successfully** on the exact merge commit `3c53f1ee`: Rustfmt, Clippy `-D warnings`, workspace build, all-target tests and project-state checks on Windows and Linux; Linux pre-commit hook tests passed. Windows native interactive GUI and hardware checks were not run; no local Cargo/rustfmt were run.
- **Evidence:** 10 DEV-007 integration tests passed on Linux (PR job logs), alongside existing workspace tests; Windows all-target tests also passed. Includes bounded whole-batch eviction, source ordering guards, cursor invalidation, CAN filters, input-loss versus RAM-eviction accounting, shared-batch fan-out and virtual CAN replay.
- **Scope boundaries:** `max_event_bytes` counts inline retained observations; external `Arc` pinning, allocator overhead, asynchronous query cancellation, sort indexes, fixed-mode projection and disk history are not covered. `report_input_loss` requires discrete upstream loss reports; the current DEV-006 snapshot only exposes counters and the latest loss report.
- **Requirements remain partial:** DEV-007 task Done does **not** mean REQ-TRACE-045/047/050 or REQ-ARCH-007 fully verified at product level. GUI-dependent DEV-008 remains gated by DEV-003 native Slint dock/float behavior and manual Windows/Linux acceptance.

## DEV-003 acceptance reconciliation and parallel work split (2026-11-09)

- **What is verified:** [PR #12](https://github.com/JannisRln/CANexus-Studio/pull/12) is merged into `main` as `bef8513d8aeb56d4bd1144be21fdfd4f9a73cb17`. Its [CI run 42501580558](https://github.com/JannisRln/CANexus-Studio/actions/runs/42501580558) passed project-state, formatting, Clippy `-D warnings`, build and workspace tests on both Windows and Linux. The current `main` also passed [CI run 42566700153](https://github.com/JannisRln/CANexus-Studio/actions/runs/42566700153), including GUI compilation/tests.
- **Exact DEV-003 scope:** pinned Rust 1.92/Slint 1.17.1 and pbSlintDock engine integration; one native `MainWindow` with three registered built-in panels, dock/split/tab/close/reopen callbacks, in-memory save/restore; engine tests for layout restore and float/redock state. This is a **feasibility spike** and does not claim native floating Slint windows, manual UI interaction or high-performance trace rendering.
- **Unfulfilled native criteria transferred, not waived:** DEV-022 owns creation/disposal and redocking of *actual* native Slint float windows, shared Rust-owned panel state, focus/DPI/multi-monitor behavior and Windows/Linux interaction evidence. REQ-UX-004/009 and REQ-PLG-012..014 remain at their separate product statuses; no third-party dynamic Slint plugin is implemented.
- **Scope decision:** DEV-DEC-009 explicitly closes minimal DEV-003 and makes DEV-008 Ready. DEV-008 can implement a performant single-window Trace against DEV-005/006/007 while DEV-022 explores native floating in isolated examples. DEV-023 separately researches globally pinned `Arc` batch budgets. [Parallel chat tasks](PARALLEL-CHATS.md) document disjoint file ownership and PR sequencing.
- **Evidence limit:** Existing Windows/Linux CI verifies compile, automated Rust tests and engine state transitions; **no native window interaction was executed here**. The task split must not be interpreted as product acceptance for floating/plugin UI.
- **Coordinated next deliverable:** This reconciliation is documentation only, with no GUI, Core, dependency or CI workflow changes.

## Risks and blockers

- DEV-022 native floating-window lifecycle and manual/display-backed Windows/Linux GUI interactions remain unimplemented/unverified.
- Hardware support and recording format are later decisions, not blockers for virtual CAN.

## Parallel work coordination

| Workstream | Branch and owner | Reserved area and verification |
|---|---|---|
| DEV-024 accessibility and distribution | PRs #40, #41, #43, #45, #51, #56, #57 and #60 merged on `main` | #57's hosted Windows keyboard, UI Automation and same-install removal checks pass in current main CI. These do not replace manual Narrator/Orca acceptance or the separate clean-Windows lifecycle gate. Wayland screen-reader acceptance and production GUI acceptance remain open; DEV-024 is not Done. |
| DEV-009 headless smoke and benchmark | Integrated in `0095d90`, `202fa50` and PRs #52, #58 and #65 | PR #65's expanded histogram and queue-32 95.4M-event diagnostic are documented below; 212 events were lost to receiver overflow. The separate queue-capacity-64 sample on open PR #67 delivered all 95.4M events with zero reported loss, but used a different binary and is not a controlled queue-size comparison or reference-host acceptance. Full GUI end-to-end and reference acceptance remain open. [benchmark notes](DEV-009-ingest-benchmark.md#30-minute-nominal-attempt-and-loss-diagnosis) · [queue-capacity-64 evidence](DEV-009-ingest-benchmark.md#queue-capacity-64-30-minute-sample-2026-12-03) |
| DEV-007 Trace history | Integrated in `fd21f04` and `9b523da`, Core | Bounded page allocation and history-scoped pagination. All 12 Trace history tests passed on the local integrated Linux build. [PR #35](https://github.com/JannisRln/CANexus-Studio/pull/35) · [PR #39](https://github.com/JannisRln/CANexus-Studio/pull/39) |
| DEV-025 preview stack | See dated working-state tables below | PR #47 is merged; #48 remains an open per-panel column resize/reorder/reset follow-up. PR #66 adds an opt-in showcase accessibility fixture; PR #68 wires it into the Linux desktop workflow and its exact-head showcase step passed. PR #70 adds distinct Comparison Trace accessible names; hosted builds and native artifact verification are pending. Hosted UI checks do not complete manual screen-reader, clean-install, production shell or cutover acceptance. |

## Working state — 2026-12-03

Exact-main verification on `c651157` passed workspace CI [47046614974](https://github.com/JannisRln/CANexus-Studio/actions/runs/47046614974) and desktop CI [47046614880](https://github.com/JannisRln/CANexus-Studio/actions/runs/47046614880). This checkpoint integrates PRs #47, #57, #65 and #66. It does not mark DEV-024, DEV-025 or DEV-009 Done.

| Integrated evidence | Verified scope and limits |
|---|---|
| [PR #47](https://github.com/JannisRln/CANexus-Studio/pull/47) — independent Trace columns | Each Trace panel can hide/show columns independently and persist that visibility through Save/Restore, with compatibility defaults for older layouts. Exact-main CI passed; separate native X11 QA verified independent visibility, selection/Inspector behavior and restart persistence on the exact artifact ([desktop run 47041789699](https://github.com/JannisRln/CANexus-Studio/actions/runs/47041789699)). Per-panel width/order remains in open PR #48. |
| [PR #57](https://github.com/JannisRln/CANexus-Studio/pull/57) — hosted Windows workflow | Exact-main desktop CI [47046614880](https://github.com/JannisRln/CANexus-Studio/actions/runs/47046614880) passed the native Windows keyboard workflow (start/freeze capture, filter CAN ID `123`, select sequence 68, verify the Inspector frame and stop capture) and the per-user install/uninstall lifecycle on the same hosted runner. This is automated hosted evidence; it does not claim manual Windows acceptance or a separate clean-Windows lifecycle. |
| [PR #65](https://github.com/JannisRln/CANexus-Studio/pull/65) — extended latency histogram | Fixed-size bins now provide 1 µs resolution below 1 ms, 10 µs bins through 10 ms and an explicit `at_least` overflow bucket. Its Linux synthetic diagnostic requested 95.4M events, delivered 95,399,788, and reconciled 212 receiver-overflow gaps; it exited unsuccessfully on known loss. The reported p95 ≤1.050 ms, p99 ≤1.120 ms, 3,913 samples ≥10 ms and peak RSS 11,216 KiB measure fixture-start through Trace append, not the separate ingress-to-publish target. See [benchmark evidence](DEV-009-ingest-benchmark.md#30-minute-nominal-attempt-and-loss-diagnosis). |
| [PR #66](https://github.com/JannisRln/CANexus-Studio/pull/66) — showcase accessible-name fixture | Adds an opt-in X11 AT-SPI check for the standalone showcase's named state selector, threshold field, process identity and keyboard focus. The fixture passed separately against the exact showcase binary. Main at `c651157` does not yet invoke it; open PR #68 adds the Linux desktop step, which passed on its exact head in [desktop run 47047385400](https://github.com/JannisRln/CANexus-Studio/actions/runs/47047385400). It does not exercise the analyzer, capture workflow or human screen-reader use. |
| [PR #69](https://github.com/JannisRln/CANexus-Studio/pull/69) — showcase Windows UIA names | Its hosted Windows desktop run [47048107032](https://github.com/JannisRln/CANexus-Studio/actions/runs/47048107032) passed the standalone showcase UIA step for process ownership, control roles/names and visible bounds; workspace and Ubuntu desktop CI also passed. The PR remains open pending integration. This is automated hosted evidence, not manual Narrator acceptance. |

Open follow-ups: [PR #48](https://github.com/JannisRln/CANexus-Studio/pull/48) adds independent per-panel width, reorder and reset behavior; exact-head CI is pending. [PR #67](https://github.com/JannisRln/CANexus-Studio/pull/67) calibrates benchmark receiver queue capacity without changing production defaults. Its queue-capacity-64 30-minute diagnostic on source revision `7e8391b` delivered all 95.4M events with zero reported loss at 50,445 events/s; full metrics, binary hash and the separate failed queue-32 historical run are in the [benchmark record](DEV-009-ingest-benchmark.md#queue-capacity-64-30-minute-sample-2026-12-03). This is one synthetic Linux run, not reference-host acceptance or a controlled queue-size comparison. [PR #68](https://github.com/JannisRln/CANexus-Studio/pull/68) wires the #66 X11 fixture into Linux desktop CI; the showcase step passed on exact-head run [47047385400](https://github.com/JannisRln/CANexus-Studio/actions/runs/47047385400), while the PR remains open. [PR #69](https://github.com/JannisRln/CANexus-Studio/pull/69) adds the hosted Windows showcase UIA name check; exact-head CI passed, but the PR remains open and manual Narrator acceptance remains separate. [PR #70](https://github.com/JannisRln/CANexus-Studio/pull/70) adds distinct accessible names for Comparison Trace controls; hosted builds and native artifact verification are pending. Manual Narrator/Orca, human Wayland screen-reader acceptance, clean-Windows lifecycle, floating-window recovery and full product cutover remain open.

## Working state — 2026-12-02

PRs #59 and #60 are merged on exact main `55519e8`; workspace [46860032165](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860032165) and desktop [46860032258](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860032258) passed, including the component showcase on X11, Weston/Wayland and Windows plus the Windows font artifact. PR #56 then merged as `1834bda`: workspace [46862406798](https://github.com/JannisRln/CANexus-Studio/actions/runs/46862406798) passed; desktop [46862406829](https://github.com/JannisRln/CANexus-Studio/actions/runs/46862406829) passed on retry after attempt 1 failed on a stale AT-SPI registry reference. Main now includes #58 (`c040aa6`) and #61 (`cfb3e8f`); both exact-head suites passed. #58’s 90M-event run remains an open benchmark gate, and additional Wayland fixture robustness plus human accessibility acceptance remain open. PR #44 has refreshed head `23ad0e3` with checks running; #57’s last proven keyboard head is `fe6a558`, with `6def491` under test. Preview evidence remains separate from full product cutover.

| PR | State | Stack relationship and scope |
|---|---|---|
| [#46](https://github.com/JannisRln/CANexus-Studio/pull/46) | Merged into `main` | Integrates the virtual workspace preview; merge commit `635dfb3` has successful exact-commit workspace and desktop CI. |
| [#51](https://github.com/JannisRln/CANexus-Studio/pull/51) | Merged into `main` | Post-merge workspace and desktop CI passed. Hosted Windows same-install uninstall removed the 385 staged payload files and generated uninstaller pair; separate clean-Windows verification remains open. |
| [#52](https://github.com/JannisRln/CANexus-Studio/pull/52) | Merged into `main` | Main workspace CI and desktop CI passed. Adds one short synthetic 50,000-event capture-to-Trace sample, not the 30-minute benchmark gate. |
| [#44](https://github.com/JannisRln/CANexus-Studio/pull/44) | Open; refreshed head checks running | Refreshed at `23ad0e3`; approval remains pending. Adds an independent Trace panel. |
| [#47](https://github.com/JannisRln/CANexus-Studio/pull/47) | Draft | Stacked on #44; persists independent column visibility. |
| [#48](https://github.com/JannisRln/CANexus-Studio/pull/48) | Draft | Stacked on #47; adds per-panel column resize, reorder and reset. |
| [#49](https://github.com/JannisRln/CANexus-Studio/pull/49) | Draft | Stacked on #48; adds named column presets. |
| [#53](https://github.com/JannisRln/CANexus-Studio/pull/53) | Merged into `main` | Merge `92158b5`; post-main workspace run [46821610800](https://github.com/JannisRln/CANexus-Studio/actions/runs/46821610800) and desktop run [46821610900](https://github.com/JannisRln/CANexus-Studio/actions/runs/46821610900) passed. Adds keyboard-only virtual capture, CAN ID filtering, frame selection and Inspector check; AT-SPI is read-only. |
| [#59](https://github.com/JannisRln/CANexus-Studio/pull/59) | Merged into `main` | Merge `806fe413`; the component showcase smoke passed on Ubuntu X11, Weston/Wayland and Windows in [desktop run 46823925412](https://github.com/JannisRln/CANexus-Studio/actions/runs/46823925412), and again in exact-main run [46860032258](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860032258). |
| [#60](https://github.com/JannisRln/CANexus-Studio/pull/60) | Merged into `main` | Merge `55519e8`; exact-main workspace and desktop CI passed. Windows executable bytes and all five font notice texts are verified in the [hosted report](DEV-024-distribution.md#follow-up-windows-font-provenance--2026-12-02). |
| [#54](https://github.com/JannisRln/CANexus-Studio/pull/54) | Draft; exact-head desktop checks passed | At `f5dcacb`, Ubuntu and Windows desktop CI passed. Earlier unit-test and label-compatibility issues were addressed; native Windows keyboard and human screen-reader acceptance remain open. |
| [#55](https://github.com/JannisRln/CANexus-Studio/pull/55) | Open; review and all six exact-head checks passed | Optional measurements use the exact Ubuntu artifact from historical commit `635dfb3`. Three 2.5-second virtual captures on shared-runner Xvfb had medians of 91.4 ms to visible window, 233.9 ms to native AT-SPI controls, 86,092 KiB idle RSS and 88,140 KiB sampled maximum. The DBus/accessibility client was activated before timing; these are sample values, not production thresholds or Windows results. See the [evidence PR](https://github.com/JannisRln/CANexus-Studio/pull/55) and [historical artifact audit](DEV-024-distribution.md#follow-up-windows-font-provenance--2026-12-02). |
| [#56](https://github.com/JannisRln/CANexus-Studio/pull/56) | Merged at `1834bda` | Exact post-main workspace [46862406798](https://github.com/JannisRln/CANexus-Studio/actions/runs/46862406798) passed. Desktop [46862406829](https://github.com/JannisRln/CANexus-Studio/actions/runs/46862406829) passed on attempt 2; attempt 1 failed because of a stale AT-SPI registry reference. The candidate proof also passed on `15e2664` (workspace [46860458764](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860458764), desktop [46860458751](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860458751)). Human screen-reader acceptance and further fixture robustness remain open. |
| [#57](https://github.com/JannisRln/CANexus-Studio/pull/57) | Open draft; latest head under test | Hosted Windows native keyboard proof passed at `fe6a558` ([run 46860073064](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860073064)). Latest head `6def491` is under test; the earlier `832f1c6` and its checks are historical. |
| [#58](https://github.com/JannisRln/CANexus-Studio/pull/58) | Merged at `c040aa6`; long benchmark gate open | Corrected head `06830cb` workspace [46862007445](https://github.com/JannisRln/CANexus-Studio/actions/runs/46862007445) and desktop [46862007439](https://github.com/JannisRln/CANexus-Studio/actions/runs/46862007439) passed; the base/main `1834bda` checks passed before #58 was merged. The 30-minute diagnostic at `ef575d1` took 2,059.55 s (34m19.55s): 90,000,000 offered/accepted, 89,999,928 delivered, 72 receiver overflows, 43,699 offered events/s, and 10,564 KiB peak RSS; it failed. The validator gap-handling fix passed the 50,000-event short control with zero loss, sequence and payload errors. The 90M run has not been repeated; long-run and reference gates remain open. |
| [#61](https://github.com/JannisRln/CANexus-Studio/pull/61) | Merged at `cfb3e8f` | Isolated showcase viewport fix (1120×660 logical size plus vertical scrolling). X11 QA verified fit at 1680×990 on 1.5× scale and keyboard focus/scroll. Workspace [46860991936](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860991936) and desktop [46860991894](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860991894) passed; X11, Weston and Windows showcase smoke passed. It does not change the production GUI. |
| [#62](https://github.com/JannisRln/CANexus-Studio/pull/62) | Open; optional pacing comparison | Retargeted to `main` at `d826ad2`. One paired 1-second sample at nominal 50,000 events/s offered 39,949 events/s with reset pacing and 47,181 with bounded catch-up; both delivered all 50,000 with zero reported loss and matching checksums. This short synthetic comparison does not close sustained-rate or zero-loss reference gates. |

DEV-025 remains Planned in `BACKLOG.md` at the production level; its open preview stack does not change that task status. DEV-024 remains In Progress and DEV-009 remains Planned. Open acceptance includes Human Narrator/Orca workflows, Wayland accessibility, a separate clean-Windows installer lifecycle, native floating/focus/monitor recovery and full product cutover.

## Next action

1. Complete DEV-024 manual accessibility and Windows installer lifecycle acceptance; test Wayland accessibility separately. Keep the remaining native floating, focus and monitor checks in DEV-022.
2. Review and integrate the open DEV-025 preview stack only after its own gates; it does not mark product cutover complete. DEV-025, DEV-007, DEV-023 and DEV-028 gate production Trace integration in DEV-008. DEV-008 gates full DEV-009 GUI end-to-end and benchmark acceptance.
3. DEV-009 opens DBC (`DEV-011`) and recorder format work (`DEV-013`). The project schema decision and DEV-028 gate the portable loader (`DEV-029`), which joins DEV-009 as a prerequisite for physical HAL (`DEV-010`). Recording verification (`DEV-030`) precedes indexed replay (`DEV-031`) and the live-to-offline analyzer (`DEV-032`).

## DEV-003 original PR evidence (minimal spike complete, native float split to DEV-022)

- Branch: `feat/DEV-003-slint-docking-spike`; owner: this implementation session (2026-11-08).
- Scope: sample Slint GUI using pbSlintDock Rust engine, workspace wiring, tests and cross-platform CI preparation.
- Local Rust builds/tests: not run (Cargo/rustc and external git clone are unavailable in the execution environment).
- CI: **passed** on Windows and Linux in PR #12 run [42501580558](https://github.com/JannisRln/CANexus-Studio/actions/runs/42501580558): project-state validation, `cargo fmt --all -- --check`, Clippy with `-D warnings`, workspace build and all-target tests. This is CI compilation/test evidence, not a native interactive GUI or floating-window test.
- Native floating-window lifecycle in CANexus: not implemented; engine-only float transition tests added.
- The DEV-003 minimal integration task is Done after explicit scope reconciliation (DEV-DEC-009). Native interaction and floating-window lifecycle remain **unverified** under DEV-022; engine-only tests never established native host correctness.

## DEV-016 integrated — rustfmt pre-commit hook

- Status: **Done**. PR [#16](https://github.com/JannisRln/CANexus-Studio/pull/16) squash-merged into main as `878dc7bff2e4c3c6091ad2f29351e23a94691758` on 2026-11-08.
- Scope: optional Git `.githooks/pre-commit` runs `cargo fmt --all` and checks formatting, refuses unstaged or partially staged Rust edits, does not silently stage; documented one-time hook activation and Linux integration tests.
- Verification: PR-head CI [run 42516618789](https://github.com/JannisRln/CANexus-Studio/actions/runs/42516618789) **passed** all four Windows/Linux jobs: project-state checks, formatting, Clippy, workspace build and tests; five hook integration tests passed on Linux. The initial PR run failed due to an existing Core test Clippy warning, fixed by a one-line assertion before merge.
- Post-merge main CI: not yet verified in this record. Manual Git-for-Windows hook execution not performed; the hook test is Linux-only. Rust binaries and automated tests were exercised in CI, not locally.
