# Python Workers, Test Functions and External Editors

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Revision:** 0.7 · **Status:** Accepted product decisions and proposed execution details

## Accepted requirements

| ID | Proposed priority | Status | Requirement |
|---|---|---|---|
| REQ-SCR-022 | P1 | Accepted | Execute Python scripts in isolated worker processes per script session, rather than one shared in-process interpreter. |
| REQ-SCR-023 | P1 | Accepted | Use external editors such as VS Code for Python editing; a full in-app Python editor is not required. |
| REQ-TEST-001 | P1 | Accepted | Organize automated tests as Python files containing test functions, callable from the GUI or headless CLI. |

## Detailed requirements (accepted 2026-12-16)

| ID | Status | Requirement |
|---|---|---|
| REQ-SCR-024 | Accepted | Each worker has its own process lifecycle, bounded event/command queues, monitored resource use, cancellation and crash reporting. |
| REQ-SCR-025 | Accepted | Permission boundaries cover transmit, diagnostics, calibration, flashing, filesystem and network capabilities; worker separation alone does not provide an OS security sandbox. |
| REQ-SCR-026 | Accepted | An Open-in-External-Editor command opens existing script files by their resolved path, without generating a mandatory project-side editor configuration. |
| REQ-TEST-002 | Accepted | Discover Python test functions by a documented naming/metadata convention; avoid a mandatory CANexus-specific test directory. |
| REQ-TEST-003 | Accepted | Tests receive declared fixtures for virtual transport, protocols, sessions and assertions and yield structured pass/fail/skip/error results. |
| REQ-TEST-004 | Accepted | GUI and CLI use the same discovery/execution engine and return consistent test identities, logs and outcomes. |
| REQ-TEST-005 | Accepted | Timers and resource cleanup are deterministic for virtual-device tests; operations on real hardware use explicit capability guards. |

## Acceptance criteria

- [ ] Run two separate Python script sessions; crash one interpreter and confirm the other worker and CAN recorder remain functional.
- [ ] A deliberately slow handler causes bounded backpressure visibility without stopping frame acquisition.
- [ ] Start Python tests from GUI and CLI; identical fixtures produce matching test case IDs and pass/fail results.
- [ ] Open an ECU-local Python script in the system's configured external editor and resolve its path from the CANexus project file correctly.
- [ ] Stop a worker with outstanding cyclic send jobs and confirm the core revokes its jobs.
- [ ] Deny a script unauthorised access to a protected TX/flash capability; result is explicitly reported.
- [ ] Opening a cloned ECU repository does not automatically execute Python or install packages.

## Conflicts and open decisions

- Worker-per-session increases memory and startup cost. Prepare authorized per-session CPython workers before measurement start; reuse immutable runtime/package artifacts and compiled code, not mutable interpreter state across sessions. Define resource caps, crash isolation and performance budgets.
- Python version and dependency environment: bundled distribution vs user-managed environment; lockfile policy must respect one required CANexus configuration file per ECU repository.
- External editor integration: file associations, VS Code URI/CLI handling and remote containers are platform-specific and optional.
- Existing requirement REQ-SCR-016 (optional in-app editor) is **superseded by REQ-SCR-023** and should not be implemented unless explicitly reconsidered.
- Prior idea of GUI test-sequence editor is **not accepted**. Core test data model may support future extensions, but Python functions are authoritative.


## CPython preparation and activation (owner decision 2026-12-09)

Canonical new requirements REQ-SCR-027–041 and native job ownership are in [Scripting and Automation](08-scripting-automation.md#owner-decision-2026-12-09--cpython-preparation-and-native-execution). This section defines the worker-side lifecycle for REQ-SCR-028; exact cache/IPC formats and worker reuse policy remain implementation details.

| Phase | Contract |
|---|---|
| Discover / Compile | Inspect configured source without executing it or importing project packages; validate syntax and compile source to reusable CPython code objects/bytecode on a bounded background worker. Report diagnostics with original file/line. No auto-run, package installation or generated project-side artifacts. |
| Prepare | Only after explicit script trust/launch approval, start the isolated CPython worker; verify dependencies, execute initialization/imports, register typed callbacks, declare native jobs, allocate bounded buffers and resolve portable logical channel/signal bindings against the configuration. No application active operations during preparation. |
| Warm-up / Bind | Optional, explicitly declared and authorized initialization hooks or supported native compilation of known signatures using local/synthetic inputs; allocate bounded buffers, bind logical references and report effective runtime/transport/profile and readiness. No arbitrary implicit calls, package installs or active application operations. See REQ-SCR-036–041. |
| Ready | Freeze the source/dependency/configuration revision and registered declarations for the upcoming run; expose readiness, diagnostics and preparation time. Changes invalidate readiness. |
| Activate / Running | A start barrier binds exact live project/session/generation/endpoint identities, installs subscriptions before first applicable events and activates only explicitly enabled, authorized jobs. Run prepared callbacks without application-controlled source compilation, startup or lazy imports on the hot path. Report dynamic Python compilation/imports if allowed by the user runtime; they never run in capture/recorder threads or provide native timing guarantees. |
| Stop / Failed | Fence new commands, cancel native jobs, revoke grants, drain/report bounded pending results, release subscriptions and stop/reap workers or reset them to an explicitly clean state. Reject late events and results. Report timeout/crash and incomplete work; process-tree containment and OS resource controls remain required for stronger isolation. |

If a required script cannot prepare or loses its binding before activation, refuse activation with a source-linked diagnostic; optional scripts may be explicitly disabled with a visible status before start. Do not silently run an old compiled revision or automatically start a missing/failed script mid-measurement. Do not force the recorder to stop just because a script fails after activation. Capture-only operation with explicitly disabled scripts remains possible. Prepare and cancel on a control worker, not GUI or capture threads.

A persistent bytecode cache, if used, belongs outside ECU worktrees under the machine-local cache policy. Key it by a cryptographic source content hash, CPython bytecode/runtime compatibility identity, compile flags and relevant source identity; validate environment/dependency and SDK/configuration revisions separately for Ready. Invalidate on any incompatible change, bound size/eviction and write atomically. Treat cached executable bytecode as trusted local derived data; never import project-supplied cache objects as a trust shortcut. Preserve source paths/line numbers for diagnostics. A worker may keep compiled code in memory; no mandatory disk cache format. Preparation must not auto-install dependencies or pre-execute untrusted user code. Imports and module top-level statements can execute arbitrary code, so process separation alone is not a sandbox (REQ-SCR-025).

Acceptance fixtures (DEV-042, Windows and Linux):

1. Compile a script with a top-level sentinel side effect, syntax error and missing dependency. Discovery/compilation never creates the sentinel; explicit authorized Prepare can execute initialization; errors are source-linked and prevent Ready where required.
2. Run an unchanged script twice and instrument compile/start/import counts separately from activation. A compatible compiled artifact is reused; source edits, interpreter/compiler changes and configuration/dependency changes invalidate the appropriate cached or prepared state. Verify no cache artifacts appear in the ECU checkout.
3. Prepare multiple isolated workers, activate with virtual CAN and verify the first eligible event and native job start are correctly ordered, no active command before authorization and no Python startup in the capture path.
4. Cancel during Prepare, stop/restart measurement, disconnect an endpoint and kill a worker with live native jobs. Verify bounded cleanup, job withdrawal, new-generation isolation and uninterrupted independent recording where applicable.
5. Exercise cold/warm preparation, slow callbacks, concurrent workers and control/data-path limits using REQ-SCR-034. GUI and CLI use the same preparation and execution services. No performance target is marked Verified without recorded evidence.
