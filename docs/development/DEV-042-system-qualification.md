# DEV-042 — independent system qualification

Status: In Progress. Owner: system qualification session. Branch: `feat/DEV-042-system-qualification`.
Baseline: `de2bab66bbd97f2825fbbd94330a343874074ad3` (main, inspected 2026-12-09).
No requirement status changes. A test definition, a successful build, and a
passing isolated fixture are not equivalent to full product acceptance.

## Ownership and integration

- PR [#347](https://github.com/JannisRln/CANexus-Studio/pull/347) owns the desktop
  Script Manager. Its inspected head is `c61137d7a44394924ebe673968196a3a162aba63`.
  Coordination request: [PR discussion](https://github.com/JannisRln/CANexus-Studio/pull/347#issuecomment-7564094985).
  GUI changes and ownership transfers require a confirmed handoff from Agent 1.
- The active DEV-042 native engineering jobs, event delivery, runtime
  qualification, and script service integration branches are separate owners.
  Do not duplicate their interfaces or claim their work is integrated.
- This increment only adds independent tests to
  `crates/canexus-cli/tests/script_tests.rs`. Existing Script engine CI
  runs this integration target on Windows and Linux with CPython 3.12.
  No desktop, workflow, runtime or dependency changes are required.
- The direct core path mirrors the shared test runner used by the desktop;
  it is **not** a GUI execution or full GUI/CLI acceptance result.

## Acceptance matrix

All new tests below are **not run** at the time of this document's creation.
Historical test references indicate existing source coverage, not new results.
Keep evidence tied to the exact commit, OS, CPython build, test name and
workflow/job link; record failures and untested cases explicitly.

| ID / requirements | Scenario and measurable acceptance | Evidence / status |
|---|---|---|
| SQ-01 REQ-TEST-001/002/004, REQ-SCR-011/012/020/021/023/027 | Check two independent project roots without execution; inert discovery; reverse case selection still runs in source order; repeated fresh executions preserve relative file, function, line, outcome and exit status; no stale module state or service clients. | New `qualification_core_cli_parity_across_checkouts_and_repeated_runs`; direct core/CLI only; GUI still open. |
| SQ-02 REQ-SCR-015/021/024, REQ-TEST-003/004/005 | A worker that calls os._exit(0) mid-test cannot pass; timeout returns 3; missing import returns 2 with dependency diagnostic; pending cases become not_run; JUnit counters and XML parse are consistent. | New `qualification_cli_reports_crash_timeout_and_missing_dependency`. |
| SQ-03 REQ-SCR-002/008/014/022/024/030, REQ-TEST-005 | Three managed workers share a virtual capture. One terminates mid-capture, one stops consuming and observes overflow, one receives each of 12 mixed Classic/FD observations; real PCAPNG recorder accepts/writes all 12 with zero upstream loss and rejection, readback verifies sequences, payloads and format. Workers release scoped clients. | New `qualification_worker_crash_and_slow_consumer_do_not_interrupt_recording`. Controlled functional workload, not a throughput or real hardware benchmark. |
| SQ-04 REQ-SCR-028/030 | First eligible event after measurement start reaches all ready scripts, with no startup/compile on capture path. Required preparation failure fences start. | Existing `prepared_worker_initializes_before_capture_and_activates_existing_process`; full measurement-wide barrier open (PR #347 explicitly excludes automatic startup). |
| SQ-05 REQ-SCR-006/009/010/025/029/031, REQ-TEST-005 | Revoke permission or kill worker with active native cyclic jobs; no TX after revocation/fence, independent recording stays active, job registry and grants cleaned. | Blocked on native engineering jobs and service integration. No physical TX in this suite. |
| SQ-06 REQ-SCR-009/024/028/029 | Stop-all terminates blocked workers and native jobs, even if ordinary queue is full. | Existing core cancellation tests cover individual workers; project-wide GUI and native job stop-all not qualified. |
| SQ-07 REQ-SCR-009/024/028/030 | Measurement restart rejects old session generation, disconnect and project close cancel workers, subscriptions and jobs. | Existing `managed_workers_follow_exact_session_project_and_lease_lifetime`; full restart/device-disconnect/job/recorder combination open. |
| SQ-08 REQ-SCR-004/005/006/010/029 | Interactive Generator and scripts use shared native scheduler; correct authorization, no duplicate ownership; advertised plugin services work and missing services return typed denial. | Blocked on native jobs, Interactive Generator and plugin namespace integration. |
| SQ-09 REQ-SCR-028/035/036 | Compile/discovery no top-level execution; missing dependency prevents Ready; source/dependency/config changes invalidate Ready; no stale revision activation. | Existing preparation fixtures; SQ-02 covers test-mode missing dependency, not full prepare gate. Full environment/cache qualification open. |
| SQ-10 REQ-SCR-014/015/017, REQ-TEST-003/005 | Deterministic virtual CAN/FD, DBC, replay, measurement and available protocol fixtures; deterministic virtual time; assertions, source/trace references and cleanup. | Existing CLI mixed CAN fixture and core DBC callbacks; declared reusable protocol/replay/clock fixtures and trace-linked reports open. |
| SQ-11 REQ-SCR-034/037/038/039/040/041 | Qualify all three effective runtime/performance profiles, capability fallback, preparation latency, IPC throughput/latency, bounded queue/loss/CPU/RSS, cancellation and recording under load. | Runtime/event-delivery agents own contracts. No benchmark results in this increment; SQ-03 is functional only. |
| SQ-12 REQ-SCR-001/007/011/020/023/024/026/028, REQ-TEST-001/004 | Two docked/floating views share a project service, no auto-run on project open, independent view selections, matching GUI/CLI reports, explicit trust, lifecycle actions and diagnostics, external editor opens resolved source. | Manual desktop acceptance and actual GUI/CLI parity blocked on #347 integration/coordination; direct core/CLI is SQ-01 only. |
| SQ-13 REQ-SCR-007/015/021/024, REQ-TEST-003/004 | Per-case structured logs, stable source/trace references, JSON and JUnit semantics, explicit timeout/cancellation/skip/error. | Current reports contain file/function/line, detail and elapsed wall time; logs remain separate bounded streams. SQ-02 covers selected terminal paths. Structured log/trace contracts and CLI cancellation delivery open. |
| SQ-14 REQ-SCR-010/025/029/034/041, REQ-TEST-005 | Real hardware on Windows/Linux: disconnect, sustained recording and native scheduling under load with explicit permission; measure loss/jitter/cleanup. | Hardware not available; no hardware acceptance claim. OS process-tree containment and resource limit enforcement remain separate gates. |

## Reproduction and evidence

Run from the repository root with the pinned Rust toolchain and CPython
3.12 available as `python` on PATH. Use temporary fixture directories only.
The tests deliberately perform no physical bus operations or implicit installs.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked --workspace
cargo test --locked --workspace --all-targets
cargo test --locked -p canexus-cli --test script_tests -- --include-ignored
cargo test --locked -p canexus-core --lib script_ -- --include-ignored
```

| Evidence type | Initial result |
|---|---|
| Local Rustfmt, Clippy, build, Rust tests | Not run: this session has no local Rust toolchain or reachable Git remote. |
| Windows/Linux GitHub Actions | Pending exact-head CI after PR creation. |
| Performance measurements | Not run; no thresholds inferred from functional fixtures. |
| Manual desktop GUI | Not run; no GUI files changed. |
| Physical hardware | Not run; no physical adapters selected. |

After integration, reconcile shared STATUS/BACKLOG with current main and
rerun required checks on the actual merge commit. DEV-042 remains In Progress.
