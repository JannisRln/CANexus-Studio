# DEV-042 — Integration contract and ownership

Status: In Progress, integration branch `feat/DEV-042-script-service-integration`. Base inspected: `de2bab66bbd97f2825fbbd94330a343874074ad3`. This is an internal contract, not a released SDK or verification claim. The canonical product requirements remain unchanged.

## Ownership and dependencies

| Workstream | File ownership / interface | Integration dependency |
|---|---|---|
| Integration | script_engine/service.rs, project-wide orchestration, group activation contract, this document; coordinate changes to script_engine.rs | DEV-017, DEV-028, DEV-029 |
| Worker lifecycle | script_engine/preparation.rs, prepare_worker.py, worker process containment and readiness; coordinate shared supervisor changes | REQ-SCR-022/028/038 |
| IPC | script_ipc.rs and its submodules, worker.py; preserve existing scoped control and data streams; coordinate staged binding changes with integration | REQ-SCR-030/032/036/037 |
| Native jobs | existing transmit/trigger/protocol services and app-service dispatch; no second scheduler; publish typed operation descriptors and owned cancellation handles | DEV-012, DEV-017, REQ-TX-020; #348/#349/#351 |
| Runtime/performance | runtime qualification, resource profiles/metrics and reproducible benchmarks; no alternative interpreter | REQ-SCR-033/034/039–041 |
| Plugin API | existing application service and capability catalog; versioned script namespace descriptors; no raw hardware access | #342/#352, #344 |
| Test automation | existing script_engine/test_runner.rs, test_worker.py and CLI test entry point, fixtures; coordinate CLI main.rs with #344 | REQ-TEST-001–005 |
| Desktop | #347 owns script_ui, widget registration, external editor and controller; migrate existing controller to shared service, not a second GUI | #343/#344/#346, ADR-013 |
| Portable configuration | DEV-029 project schema/edit/save, logical references and explicit resource discovery; coordinate project lib.rs with #349 | ADR-014 |

Do not merge overlapping app_service.rs, service_link.rs or desktop main.rs edits independently. Inspect #352/#342/#344 and #343/#346/#347 at integration time; reconcile against latest main. #345 is unrelated trace functionality but shares desktop main.rs. Use this document and PR comments for handoffs, not GitHub issues. Shared BACKLOG/STATUS edits must be reconciled, notably #348.

## Shared runtime contract

- One long-lived script service per project instance, on a control worker, owns the existing ScriptEngine and its bounded worker slots. GUI, CLI and tests are clients, not runtime owners. Use the existing ProjectHandle, SessionHandle (project plus generation), Origin::Script and host-owned PreparationRevision. Runtime worker IDs are not portable configuration IDs; never reuse an active or draining slot.
- Discover/compile without executing untrusted source; Prepare only with explicit trust, no active operations; optional authorized warm-up; freeze source/environment/configuration revisions at Ready. Required failure blocks start; optional failure also blocks until the owner explicitly disables that script. No silent skipping or stale revision fallback.
- Measurement host opens the existing service session with ingress/publication held before the first applicable event (including synthetic, replay and physical sources); installs recorder and script subscriptions while held. Stage exact session-bound read grants/subscriptions for every enabled Ready worker; validate all required bindings and native job permissions. Only then commit activation and release the existing measurement ingress gate. If any stage fails, cancel staged workers/jobs and abandon the unopened measurement transaction. A Python-side wait alone is not the first-event barrier. The current provider APIs do not yet establish this end-to-end guarantee.
- Native jobs are declarations during Prepare; active operations become eligible only after activation and an explicit exact client/session/endpoint grant. REQ-TX-020 ordinary trusted application readiness is not script authorization. Use the existing scheduler/trigger/service; job ownership is attached to client and generation, and revoked on stop, expiry, disconnect or worker failure. No auto-arm, inherited grant or persisted permission.
- Stop/Restart/Project Close/Device Disconnect: fence ingress and new commands for the affected scope, revoke/cancel native jobs, release subscriptions and stop/reap affected workers outside service mutex. Report incomplete work and drain bounded results; never route an old-generation event/result/command to a new run. Stop-all remains available; post-activation worker fault must not stop recorder, capture or other workers.
- ADR-014: portable script paths/logical bindings/enablement and required policy may be shared; exact schema belongs to DEV-029 and must preserve independent file edits, unknown data and external-change detection. Interpreter, trust, credentials, approvals, caches and runtime state are local; no automatic execution on open.

## Verification gates

| Requirements | Evidence required before acceptance |
|---|---|
| SCR-001–015, 017–026 | Shared GUI/CLI service, portable resources, independent workers, bounded events, scoped permission denial, structured outcomes and external editor |
| SCR-027/028/030/035/036/038 | Ordinary CPython, prepared revision invalidation, explicit opt-in, required/optional paths, first-event delivery in all supported sources, no startup on hot path |
| SCR-029/031 | Native jobs through existing services, activation and cancellation with exact ownership, no worker callback per period, no unauthorized TX |
| SCR-032/033/034/037/039–041 | Qualified transport/runtime/profiles and reproducible CPU/RSS/latency/loss results; no extra recorder loss at reference load |
| TEST-001–005 | GUI/CLI matching test identities and outcomes, deterministic virtual fixtures and hardware guards |

SCR-016 remains superseded. Proposed requirements are not promoted. All gates need exact-head Windows/Linux evidence plus post-merge main evidence; do not mark DEV-042 Done merely on PR creation. Subagent delegation is not available in this integration session; coordinate through repository artifacts.

## Integration increment on this branch

- `script_engine::service::ScriptService` owns the existing bounded `ScriptEngine`, a strong reference to the existing application service, and one registered preparation set for its project instance. Required workers cannot be disabled through the optional-policy operation; pending/failed optional workers must be explicitly excluded. Stop-all and reset use existing supervisor lifecycle and slot limits. No duplicate acquisition service.
- `PreparedActivation` carries a host-selected worker ID, revision and exact `ScriptAccess`. The service checks that the complete enabled set is Ready, the application service and project match, and all bindings target one existing capture generation. The supervisor stages all read-only subscriptions behind one closed atomic latch; no prepared worker can receive the activation response or live data until all bindings succeed. Failure stops every requested worker and reports cleanup errors. The pre-existing single-worker activation API remains for compatibility.
- The new Python fixture holds its synthetic producer until activation returns, checks the initial frame in both workers, checks that a mismatched revision prevents both start callbacks, and checks required/optional behavior. This establishes only the test's manually held producer contract. It does not prove a desktop/physical/replay ingress barrier or a live recorder under crash load.
- The existing headless function-test entry point now constructs the shared ScriptService and uses its manual/test launch and poll APIs; all workers and pending registrations share one bounded capacity. The GUI controller must use these same APIs, including read-only diagnostics through engine(), stop(), and remove_manual(). Existing CLI JSON/JUnit and virtual fixture semantics are retained; exact-head tests pending.
- Not yet wired: the #347 controller, project manifest enablement, GUI/CLI parity acceptance, host-level ingress gating, native-job declarations/authorization and revocation, project-close/device-disconnect orchestration, process-tree limits and runtime metrics. Existing worker supervision still applies. Readiness is an internal control-thread snapshot, not an immutable persisted configuration.
- Local environment has no Rust toolchain or Git checkout connectivity; Rustfmt, Clippy, build and test execution are not claimed. Exact-head workspace and script workflow results are required before merge. The added regression is included by the existing script-engine workflow's `script_` test filter.

### Updated parallel handoffs

During this increment #360 (worker lifecycle; overlaps supervisor/IPC), #363 (native TX jobs; overlaps supervisor module declaration), #359 (interactive generator scheduler/capture), #362 (plugin transaction, stacked on #342), #358 (endpoint reservations), #357 (protocol runtime) and #356 (Measurement Configuration follow-up) opened. Coordinate their reviewed deltas, not entire competing modules. PR #364 tracks this increment; comments on #347/#352/#359/#360/#363 communicate the handoffs. No agent PR is considered integrated merely because its interfaces are documented.

| Requirement | Implemented increment | Test / remaining |
|---|---|---|
| REQ-SCR-028/030/038 | Project readiness set, shared worker activation latch, exact revision and session checks | Group held-virtual-producer success/failure regression; actual host ingress and native-job staging open |
| REQ-SCR-001/007/009/011/024 | Project scope and shared capacity, explicit optional disable, independent stop and reset; manual/test APIs | Wrong-scope, denied preparation, required failure and capacity regression; full automatic stop/close/disconnect and GUI open |
| REQ-SCR-020, REQ-TEST-001/004 | Headless CLI uses ScriptService for existing test runner | Existing CLI fixture CI; GUI adoption and matching outcomes open |

Evidence status: authored only, not verified. All other product requirement statuses remain unchanged.

## Continuation: manual measurement scope fencing (2026-12-12)

The grouped activation and desktop adoption work was integrated in #364; the V2 renderer was integrated in #382. The historical branch descriptions above are not current acceptance claims. This follow-up owns only ScriptService and its supervisor tests. Manual live launches (ordinary scripts and function tests) are refused while a registered preparation plan has not activated. Successful manual live launches reserve the exact project, application-service identity and session generation until their slots are reclaimed, even on the primary application service. Offline workers remain independent; a conflicting live scope cannot replace draining workers. No permission grants, ingress barrier, scheduler or portable schema changes are introduced. REQ-SCR-028/030: partial lifecycle regression only; the virtual CPython fixture checks pending preparation, stop, new generation and reclamation. Exact-head Windows/Linux workspace and script workflow required; local Cargo and checkout unavailable. DEV-042 remains In Progress.
