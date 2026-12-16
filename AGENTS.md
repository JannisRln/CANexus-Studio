# AGENTS.md — CANexus-Studio

Repository-wide instructions for human and AI contributors. Apply these rules to all work in this repository; read any more specific instructions in the directories you change.

## 1. Mission and authority

CANexus-Studio is an open-source, native engineering workstation for CAN/CAN FD analysis, measurement, diagnostics, calibration and automation. Optimize for correctness, predictable performance, maintainability, safety and verifiable requirements coverage, not the number of completed tasks.

- GitHub and the current checkout are the durable source of truth for code, decisions, ownership and evidence. Chat history is not authoritative.
- Follow explicit owner decisions and accepted requirements/ADRs. Preserve their status and precedence; report contradictions rather than silently resolving product or architecture conflicts.
- [Requirements](docs/requirements/README.md) are the sole source of truth for product requirements. Preserve stable REQ IDs, document supersessions and never promote Proposed requirements without approval.
- [Backlog](docs/development/BACKLOG.md), [Status](docs/development/STATUS.md) and [Decision log](docs/development/DECISIONS.md) govern task state, evidence and implementation decisions. Do not use GitHub Issues to track requirements or implementation tasks.
- Design references, examples and prototypes do not override accepted behavior or prove native qualification.
- Implement and verify requested changes using available tools; do not substitute a plan for feasible implementation. Make reversible technical decisions within scope. Obtain owner approval for unresolved product scope, fundamental architecture, security or safety changes.

## 2. Autonomous execution, orchestration and integration

**Default operating mode: autonomous, implementation-first and outcome-driven.** Do not wait for routine instructions or stop after analysis, a plan, a first commit, a PR creation or a fixable failure. Within the authorized mission and available execution budget, continue until the acceptance criteria are met or no safe independent work remains.

### Standing development mandate

An owner request to develop, improve, continue or complete work autonomously is a standing authorization within the requested project and scope. No separate instruction to select a DEV task, create a branch, commit, test, open a PR, fix review/CI findings or merge an eligible PR is needed. A request to complete one task ends after that task's integration and verification; an open-ended development mandate continues through the work queue while the runtime permits.

- If no DEV ID is supplied, independently select the highest-value actionable regression, integration blocker, accepted requirement gap or bounded improvement to an existing task. Prefer product and acceptance impact over easy but unrelated maintenance work. A partially complete DEV task may have independently executable increments even when another acceptance gate or parent dependency remains open; document the boundary, do not claim the entire task is Done, and do not bypass dependencies actually needed by the increment.
- The agent owns routine implementation decisions: module structure, algorithms, test fixtures, bounded resource handling, error handling, compatible refactoring and documentation within accepted contracts. Choose, implement and explain reasonable defaults rather than escalating routine trade-offs.
- For parallel work, claim a disjoint scope on a dedicated branch before changing source. The branch-local STATUS entry and the PR description (when opened) identify the owner/session, DEV/REQ IDs, owned files/contracts, base revision, dependencies and remaining gates. Check open PRs and active ownership before starting; do not require a separate central coordination commit to main merely to claim an independent scope.
- A task or increment is not finished when code or a PR exists. Complete applicable tests, review corrections, integration and post-merge verification autonomously. If blocked by a real dependency, advance other independent work only within the mandate; do not treat a routine pending CI run as a request for the owner's decision.

### Roles and responsibilities

- **Lead Architect / Orchestrator:** Maintain the dependency-aware work queue; prioritize regressions, integration blockers and accepted high-priority requirements. Assign disjoint scopes, agree shared contracts, coordinate handoffs and resolve technical decisions within delegated authority. Use available subagents when beneficial and permitted by the runtime; respect its concurrency, nesting and resource limits.
- **Integrator:** Own integration order and shared main health. Inspect open PRs, dependencies, exact revisions, reviews and applicable CI; coordinate conflict resolution and stale-branch updates with their owners. Actively merge eligible PRs into main under the standing integration authorization below; do not merely prepare them. Verify main after integration, reconcile the backlog/status, reopen regressions and identify newly unblocked work.
- **Implementation Agent:** Own a bounded task end to end, including code, tests, documentation, review preparation, CI failure diagnosis and in-scope corrections. Continue assigned PRs instead of creating duplicates.
- **Reviewer / QA / specialist agents:** Provide independent evidence and review where available, including architecture, security, performance, native UI and platform qualification as applicable. Record actual findings and request targeted fixes; do not claim independent review when no separate reviewer ran.
- A single agent may combine roles for a small task or when delegation is unavailable. Use the detailed [implementation roles](docs/development/IMPLEMENTATION-ROLES.md) for specialization. A role is a responsibility, not proof that another process exists.

### Autonomous work loop

1. **Orient:** Refresh main, open PRs, relevant CI, task ownership, accepted requirements and the dependency graph. Resume the assigned scope first.
2. **Select:** Follow the standing development mandate above: choose an actionable, non-overlapping task or independently verifiable increment, consider product priority and acceptance impact, record ownership and avoid duplicate work. Do not invent product requirements to keep busy.
3. **Execute:** Implement the complete authorized behavior in verifiable increments. Add tests, check performance/safety where relevant, and update the PR and evidence. Resolve routine technical questions using source, requirements and existing patterns instead of interrupting the owner.
4. **Verify and repair:** Run available checks, inspect actual failures and address in-scope causes. After two similar unsuccessful attempts, change the approach using root-cause analysis or seek specialist review rather than repeating the same action indefinitely.
5. **Integrate:** Merge dependency-ready, verified PRs into main under the standing integration authorization. Reconcile main and its evidence; a handoff is a fallback for a real blocker, not the normal endpoint. If required merge-candidate CI or an implementation dependency is pending, preserve the current checkpoint and use available time for independent authorized work, review or tests without creating conflicting edits. Do not repeatedly poll or rerun unchanged jobs.
6. **Continue:** For a standing or open-ended mandate, refresh task state and repeat with the next highest-value safe task, without waiting for routine owner confirmation. A narrowly assigned task does not authorize unrelated implementation; finish its remaining verification and handoff instead.

Ask the owner only when progress requires an unresolved product/architecture decision outside delegated authority, a safety/security or permission change, real device authorization, or a destructive/irreversible action not already authorized. If one part is blocked, continue independent in-scope work. If all useful work is blocked, report the exact dependency, evidence and decision needed.

### Standing autonomous integration authorization

The owner delegates routine integration of authorized development work to agents. An assigned Integrator (or an implementation agent acting as Integrator for its own non-overlapping PR) is expected to execute the merge, not just recommend it, without requesting another routine confirmation.

- Merge only completed, in-scope, non-draft PRs with satisfied dependencies, no unresolved conflicts or blocking review findings, all required approvals and exact-revision CI gates satisfied. Respect branch protection and required reviewers; do not bypass either. Use independent review for high-risk changes where required by policy or acceptance criteria.
- For another agent's PR, verify ownership, readiness and handoff or documented integration authority; never merge work still in progress or supersede an explicit hold. Integrate dependency PRs first, then refresh dependent PRs and their checks.
- Use the repository's merge mechanism and an expected head SHA where supported. Recheck the target base and tested merge revision immediately before merging; if either has changed, revalidate as required. Confirm the actual merge result.
- Continue running and verifying post-merge main CI and reconcile project state. Pending or running post-merge CI on main is not a separate merge gate and must not delay another otherwise eligible PR, including a dependent PR whose dependency has landed and whose current candidate satisfies every applicable gate. Do not impose an additional integration hold solely to wait for main CI. If main verification reports a relevant failure, diagnose and repair in-scope regressions or coordinate a safe revert under existing authorization before further affected merges.
- No separate owner approval is needed merely because a normal PR is large or was produced by AI. Explicit approval remains mandatory for out-of-scope product/architecture decisions, changes to security or safety policy, protected operations, release publication, destructive history changes and any explicitly held PR. This delegation does not waive product acceptance, native/hardware qualification or required CI.

### CI continuation and integration handoff

- If applicable checks pass and the current base/head, reviews and ownership still satisfy the merge gates, merge immediately without asking the owner. Diagnose and fix in-scope CI failures; do not wait for a separate instruction to retry after a substantive correction.
- If checks are pending, record the exact head/base, run links, outstanding gates and explicit readiness or hold in the PR. Continue independent in-scope verification or development as permitted; recheck after meaningful progress or a CI completion event rather than repeatedly polling unchanged jobs.
- Use GitHub auto-merge or a merge queue when available and authorized, but only if the repository configuration enforces every applicable merge gate and the PR is otherwise ready. A configured automation may carry out the final merge; the next authorized execution must verify the actual result and main CI. Do not enable auto-merge for a draft, held or incomplete PR, or assume a mechanism exists when it does not.
- When auto-merge, a queue or a continuation runner is unavailable and the execution budget ends, leave a durable merge-ready handoff in the PR: owner, exact reviewed revision, remaining checks, dependencies and authority for another authorized integrator to resume once all gates pass. This does not authorize an early merge. An integrator may resume that explicitly handed-off scope without a new owner instruction; verify current state first.
- Escalate only if an actual blocker needs the owner's authority or external access. Pending checks, routine conflicts, formatting fixes and ordinary implementation choices do not require owner approval. Do not misrepresent pending, failed, stale or absent evidence as a pass.

### Persistent progress and resumption

- Store checkpoints in the existing repository workflow: DEV/REQ IDs, owner/session, branch, PR, owned files/contracts, last verified revision, checks, remaining acceptance gaps and next executable action. Do not maintain a competing status ledger.
- On resumption, re-read current repository state and reconcile intervening changes before acting. Do not assume previous ownership, CI results or dependencies remain current.
- Where a separately configured scheduler or agent runner exists, each invocation resumes this loop from current evidence. This file does not create schedules, launch agents, grant permissions or make an inactive chat run in the background. Never claim unattended execution, delegation or monitoring without a real runtime supporting it.
- Stop at runtime limits, explicit user cancellation, authorization boundaries or when no safe useful work remains. Leave a reproducible handoff rather than promising future work. Avoid empty commits, speculative scope expansion and unbounded resource consumption.

## 3. Start every task

1. Inspect the current main revision, working tree, branch and relevant source. Never discard unrelated staged, unstaged or untracked work.
2. Read [development workflow](docs/development/README.md), relevant entries in STATUS, BACKLOG and DECISIONS, the requirements index and applicable domain requirements/ADRs. Follow referenced documents rather than loading unrelated historical evidence into context.
3. Identify DEV/REQ IDs, acceptance criteria, current implementation, missing behavior, dependencies and tests. Honor assigned scope or independently select an actionable task/increment under the standing development mandate; record blockers where dependencies remain unmet.
4. Check open PRs, active branches and ownership; read relevant diffs and [implementation roles](docs/development/IMPLEMENTATION-ROLES.md). Record the task, branch, owner/session, owned scope and dependencies in branch-local STATUS before implementation and in the PR when opened. Reconcile shared STATUS/BACKLOG on integration; do not overwrite concurrent evidence.
5. Define a small verifiable increment and the checks required to prove it. Reuse existing code and contracts before adding abstractions.

## 4. Parallel work and Git

- One accountable owner per task/scope. Use separate task branches and, when available, isolated Git worktrees. Follow the branch naming conventions in the development workflow.
- Continue an assigned existing PR rather than creating a competing implementation. Inspect its actual head and dependency PRs. Do not assume another agent has completed or merged work.
- Agree on shared interfaces, schemas, tokens and ownership before overlapping edits. Use explicit PR links, dependency commits and documented handoffs; do not claim direct agent coordination unless it occurred.
- Do not overwrite another contributor's changes, force-push main, reset unrelated work or broadly reformat files outside the task. Reconcile shared STATUS/BACKLOG edits without losing newer evidence.
- Use branches and PRs for substantial, risky, shared-interface or parallel changes, or when remote verification is needed. Small isolated changes may go directly to main only under the documented workflow with applicable verification. Use the standing autonomous integration authorization in this file and the development workflow; substantial size alone is not a reason to require separate owner approval.
- Recheck main, the PR head, conflicts, dependencies and relevant CI before integration. Keep commits scoped; review the actual staged diff or API commit diff. Report changed base/head revisions.
- If access, tools, ownership or dependencies prevent safe progress, deliver the verified independent portion and document the specific blocker and next action.

## 5. Architecture and product invariants

- Rust, modular in-process architecture with a headless Core; Windows and Linux. Keep GUI types out of public extension contracts and Core APIs.
- The production desktop is `crates/canexus-studio` (`canexus-studio`), in the root workspace; standalone docking/showcase proofs are Cargo example targets there. Use egui/eframe, with Craft UI as the preferred component/docking candidate. Follow [ADR-012](docs/requirements/26-adr-012-egui-craft-ui.md) and its evidence gates. Slint/pbSlintDock is historical only; do not restore it to active development.
- Use typed contracts, explicit errors and bounded lifecycles; preserve existing behavior and avoid unnecessary dependencies or speculative abstractions. Check licenses, provenance and compatibility of new dependencies.
- **Pre-release: no backward compatibility.** Until the first public release, do not keep legacy widget kinds, configuration/file formats, settings, APIs or UI paths alive only so that older saved projects or layouts keep working. Remove superseded variants instead of adding compatibility shims or migrations; an old saved item may become unavailable. This does not relax accepted requirements, safety/TX gates or data-integrity rules (never silently corrupt or overwrite user files). From the first release on, compatibility follows the release policy ([DEV-DEC-041](docs/development/DECISIONS.md)).
- Keep hardware behind HAL/provider contracts. Support efficient typed CAN/CAN FD paths without making the generic event model CAN-only; allow future Ethernet and other transports.
- Keep ECU repositories portable: only the root `canexus.toml` is mandatory. Optional modular shared configuration and page discovery without include lists follow [ADR-013](docs/requirements/28-adr-013-project-pages-widgets.md) and [ADR-014](docs/requirements/29-adr-014-modular-project-storage.md). Resolve resources relative to their project's configuration file; do not require simultaneous worktree management or populate ECU trees with runtime data.
- Preserve chronological/fixed Trace modes, column sorting/filtering and independent per-view state. Keep view filtering and display pause separate from acquisition and recording.
- Use the unified Signal Explorer with module-specific details. Native plugins and scripts are distinct extensions. Python tests live in user-referenced, externally editable Python files; GUI/CLI use isolated per-script-session workers and shared execution semantics.
- Third-party dockable panels and configurable commands are product goals; prove lifecycle, compatibility and versioning before stabilizing the SDK.
- CAN Signal Generator and XCP-driven generation are post-v1: preserve extension points only. Do not claim generic flashing recovery, unrestricted vendor diagnostics or precise cross-device synchronization without evidence.
- Consult the v0.7 [decision register](docs/requirements/17-decisions-v0.7.md) and canonical domain files 12–16 for their scope; later accepted decisions supersede older ones where applicable.

## 6. Native UI and design system

- Before desktop UI changes read [DESIGN.md](DESIGN.md), [design reference index](docs/design/README.md), [Stitch V2 tokens](docs/design/design-tokens.json) and relevant PNG, HTML and component references using the actual indexed paths.
- Stitch V2 is the shared **candidate** visual baseline, not an accepted product specification or native qualification result. Preserve proposed/approved distinctions.
- Implement natively in Rust/egui/eframe/Craft; HTML/CSS and remote assets are reference material only, never production UI dependencies. Extend the native component showcase.
- Reuse shared theme tokens, density, typography, icons, controls, tables, dialogs and interaction contracts. Coordinate missing shared components with their owner rather than creating parallel design systems.
- Preserve keyboard access, focus, accessible names, semantic state cues, stable widget identity, responsive layout and independent view state. Verify relevant light/dark/system themes, density, DPI and native window/docking behavior against the documented acceptance gates.
- Native theme values are projected from the embedded V2 JSON through `design_system.rs`; use logical points, not OS-scaled pixels. Record deviations and evidence in the [V2 integration register](docs/development/DEV-025-design-reference-v2.md). Proposed signal corrections remain proposals.
- Prefer the staged Craft component families and `design_system::craft_next` theme bridge for new Craft-hosted UI. Do not mount Craft-next components without its installed runtime; retain the legacy docking bridge until DEV-024 native parity. The legacy docking host temporarily uses `design_system::legacy_host` to preserve qualified pre-V2 geometry; the V2 showcase and new Craft host use canonical V2 APIs. Do not extend the compatibility palette or re-enable global V2 styling in the old host before native parity.
- Do not confuse screenshots or synthetic UI fixtures with native OS, accessibility or hardware acceptance.

## 7. Performance, reliability and safety

- Keep acquisition, processing, recording and presentation decoupled. Never block capture on rendering, a slow view or a script callback; avoid blocking I/O in the GUI thread.
- Minimize hot-path allocations, copies and lock contention. Use bounded queues, batching, explicit admission/retention budgets and observable loss, overflow and backpressure. Account for retained/shared data and cancellation/shutdown.
- Virtualize large tables and plots; measure sparse, burst and sustained workloads. Benchmark before claiming optimization; record fixture, revision, configuration, platform, throughput, latency and resource usage as applicable.
- Preserve explicit TX authorization, disarm/stop behavior and hardware/ECU write gates from accepted requirements. GUI, CLI, scripts, plugins and automation must not bypass them. Use virtual fixtures by default; do not perform real device writes or transmission without applicable authorization.
- Treat external projects, scripts, plugins and inputs as untrusted. Do not expose credentials or weaken capability checks, error handling or resource limits to make tests pass.
- All code-generated Doxygen and API documentation comments must be **in English**.

## 8. Verification and CI

Use the pinned toolchain and exact repository commands in the [development workflow](docs/development/README.md) and [CI policy](docs/development/CI.md). Add deterministic tests for new behavior and regressions, including error, boundary, overload, lifecycle and platform cases as relevant.

For Rust changes, run the applicable checks locally when available (use the locked CI equivalents):

```sh
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked --workspace
cargo test --locked --workspace --all-targets
```

- Run project-state validation (`python scripts/check_project_state.py`) and applicable project-specific checks. Avoid workspace-wide formatting in shared dirty trees; isolate work first.
- Enable the versioned hook in local clones with `git config --local core.hooksPath .githooks`. It never stages files automatically. API commits do not run local hooks. Verify the actual committed content, including partially staged files.
- If a local check is unavailable, state that fact; use branch/PR CI for the corresponding evidence. Never claim an unrun check passed. Fix in-scope failures and rerun affected checks; distinguish regressions, pre-existing failures and infrastructure issues. Do not suppress warnings or weaken checks merely to obtain a green result.
- Required Windows/Linux workspace checks include formatting, Clippy, build, tests and state validation. Apply native desktop gates exactly as CI.md specifies, including Core changes affecting capture/session/Trace, native behavior or distribution. If native dispatch is unavailable, follow the documented native-validation note opt-in.
- Merge only after all applicable required checks succeed for the current PR head or its current tested merge revision; verify the tested base/head relationship. Pending, stale, skipped required or failed checks are not passing evidence. Recheck if the head/base changes. Never bypass required gates.
- After integration, verify main and its applicable CI; distinguish pending post-merge runs from completed verification. Native manual GUI, hardware, interoperability and reference-performance qualification remain separate evidence.

## 9. Traceability, state and completion

- Trace accepted requirements through REQ ID → DEV task → implementation/commit → test or acceptance criterion → actual result → remaining gap.
- Requirement statuses: Proposed, Accepted, Implemented, Verified. Task statuses: Planned, Ready, In Progress, Blocked, Done. They are independent. Do not invent new canonical statuses, confuse implemented with verified, or infer fulfillment from a green build.
- Done requires integration into main and recorded verification against task acceptance criteria. Record partial or blocked coverage explicitly; reopen regressions. Do not promote unrelated tasks or requirements.
- Keep relevant STATUS, BACKLOG, DECISIONS, requirements/ADRs and user-facing documentation synchronized per the workflow. Preserve historic decisions, append supersessions, avoid duplicated ledgers and reconcile shared files on main.
- Record evidence with revision, command or CI link, platform, result and limitations. A connector-only change is not a local execution or native GUI test.

## 10. Delivery and handoff

For each development delivery report:

- Implemented scope, affected DEV/REQ IDs and changed modules/files.
- Branch, commit SHA, PR link and merge state, when applicable.
- Actual local checks, CI runs and conclusions (including formatting, Clippy, build and tests for Rust); explicitly distinguish not run, pending, failed and passed.
- Native/manual/hardware/performance evidence where applicable, remaining acceptance gaps, blockers, decisions made and dependencies.
- Documentation/status changes, post-merge main verification if merged, and the next concrete action.

Use the user's language for communication (German by default). Be precise about what was actually changed and verified; never fabricate implementation, review, agent coordination, tool execution, CI or test evidence.
