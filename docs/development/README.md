# Chat-driven implementation

The repository, not chat history, is the durable source of truth. No GitHub Issues for implementation tracking. Use short-lived branches and pull requests when parallelism, integration risk or review benefits justify them; direct pushes to main remain allowed for small independent changes.

See [implementation roles](IMPLEMENTATION-ROLES.md) for ownership boundaries, expected handoffs and verification evidence for the current analysis work.

The [GUI migration plan](GUI-MIGRATION.md) lists the egui/Craft proof gates, branch boundaries, benchmark procedures and companion ecosystem assessment.

## Every new chat

1. Read AGENTS.md, docs/development/STATUS.md, BACKLOG.md, DECISIONS.md, and relevant docs/requirements files.
2. Inspect current code and latest main commit; do not assume previous chat statements are current.
3. Follow the [standing development mandate](../../AGENTS.md#standing-development-mandate): independently select a high-value, non-overlapping task or verifiable increment if none was assigned. Check current ownership, branches and open PRs; record In Progress and the owned scope in branch-local STATUS before work and in the PR when opened. Open parent-task acceptance gates do not block independently executable increments.
4. Implement a small verifiable increment, add tests, run available checks.
5. Commit changes on a task branch or main, as appropriate. Update STATUS.md and BACKLOG.md when integrating into main; avoid concurrent conflicting edits to shared status files.
6. Integrate eligible PRs under the standing authorization below, verify main and reconcile project state. Report commit SHA, changed files, checks actually run, known failures and next task. For open-ended assignments, continue with the next Ready task without routine confirmation.

## Autonomous integration

The owner delegates integration of authorized work to the Integrator and implementation agents acting in that role (see [AGENTS.md](../../AGENTS.md)). A PR is an intermediate checkpoint, not the normal endpoint. Merge completed, non-draft, dependency-ready PRs within authorized scope without additional routine owner confirmation once required reviews/approvals, branch protection, exact-revision CI and applicable acceptance gates are satisfied. Respect ownership and explicit holds; do not merge other agents' unfinished work. Recheck the merge candidate, confirm the merge result, verify main and reconcile task state. Do not waive CI or other gates; product/architecture changes outside delegated authority, security/safety policy changes and destructive operations still require explicit approval. When required candidate CI or implementation dependencies are pending, continue independent authorized work where possible. Continue running post-merge main CI, but do not wait solely for it before merging another otherwise eligible PR, including one whose dependency has already landed. Record and investigate actual relevant main failures before further affected merges; keep all current-revision PR checks and branch protection intact. Record exact-head/base evidence and readiness in the PR, use configured auto-merge or a merge queue only when all applicable gates are enforced, and leave an explicit resumable handoff if the runtime ends. No routine owner approval is required to resume an eligible, explicitly handed-off PR. See [CI continuation and integration handoff](../../AGENTS.md#ci-continuation-and-integration-handoff).

## Task lifecycle

Planned -> Ready -> In Progress -> Done; Blocked when dependencies or decisions prevent progress. Done requires committed work and documented acceptance evidence. A failed or unrun test must never be reported as passed. Reopen regressed tasks.

## Source ownership

- STATUS.md: current reality, active task, latest verification, blockers and next action.
- BACKLOG.md: stable DEV task IDs, dependencies, priorities and acceptance criteria.
- DECISIONS.md: dated implementation decisions and supersessions.
- docs/requirements/: product scope and architecture decisions; task Done does not automatically mean requirement Verified.
- Git history and CI runs: implementation evidence.

## Definition of Done

Appropriate tests, documented errors/limitations, relevant platform builds where available, bounded resource behavior when applicable, committed code and updated project state. Never mark requirements Verified without evidence.

## CI

Run project-state validation and locked workspace formatting, Clippy, build and all-target tests on Windows and Linux. Native GUI and hardware verification need separate evidence.

See [CI feedback and distribution policy](CI.md) for PR versus main coverage, cache behavior, and when to dispatch native desktop checks before merging.

To render the current open-task dependency graph as Mermaid while validating project state, run:

```sh
python scripts/check_project_state.py --dependency-graph
```

Each arrow points from a task to one of its prerequisites. Both the normal validation and graph modes reject references to unknown DEV task IDs and dependency cycles (including self-dependencies and completed tasks). Named external prerequisites remain supported. Invalid dependency graphs produce an error on stderr, exit with status 1 and do not render a misleading partial graph.

## Rust formatting pre-commit hook

Git does not activate version-controlled hooks automatically. After cloning, enable this repository's hook once per clone from the repository root:

```sh
git config --local core.hooksPath .githooks
```

This setting also applies to linked Git worktrees. The hook requires Git with POSIX shell support (provided by Git for Windows), Rust, and the pinned rustfmt component from `rust-toolchain.toml`.

Before each commit, the hook runs `cargo fmt --all` followed by the same formatting check as CI. If rustfmt modifies files or there are unstaged Rust edits (including partially staged changes), the hook stops the commit. Review and stage the intended files with `git add`, then commit again. The hook **never stages files automatically**. CI continues to enforce formatting even when hooks are disabled or bypassed.

To run the hook integration tests manually on Linux: `python -m unittest discover -s tests -p 'test_git_hooks.py' -v`.

## Branching, PRs and parallel work

- **Direct main:** documentation, CI fixes and small isolated changes with low merge risk. Verify applicable checks; do not bypass failing CI silently.
- **Task branch + PR:** larger features, risky refactors, shared interfaces, changes needing CI validation, or work parallel to another task. Branch naming: `feat/DEV-###-short-name`, `fix/DEV-###-short-name` or `chore/DEV-###-short-name`.
- Multiple independent tasks may be In Progress simultaneously when dependencies are satisfied and files/interfaces do not overlap. Record task ID, branch, owner/session, and integration dependencies in STATUS.md.
- Agree on interface contracts before parallel implementation; use small PRs and merge frequently. Rebase or update against main before merging; resolve conflicts and confirm CI.
- A PR task is not Done merely because a PR exists. Mark Done after merge to main and verification. Do not mark unmerged work as implemented on main.
- Shared BACKLOG.md/STATUS.md updates should be reconciled on main after merges, with no lost concurrent changes. Never force-push main.
- New chats must inspect open PRs, active branches and latest main before starting work; do not duplicate active tasks.
