# DEV-029 / DEV-025 — Unified project save

Status: In Progress, isolated core increment; not integrated or qualified.
Base: b677ec2b41e4f602966803acc4168b3387f9634c (Stitch V2 asset import #372).
Branch: feat/DEV-029-unified-project-save.

## Scope and contract

ADR-013 and ADR-014 are authoritative. Reuse `WorkspaceEdit`, the existing
format-preserving manifest editors and `PageStore`; no new storage layout.
The existing user-local mapping/navigation stores are outside this operation.
No plugin format or additional measurement-fragment schema is invented.

- One `ProjectSaveDraft` contains a full workspace and optional logical
  channel and Python-reference edits. `saved_draft` returns the retained
  baseline; `dirty_state` reports changed page and channel identities,
  page order and the script-reference list. Active page/tab selection is
  excluded.
- `save_project` is synchronous headless worker API, not a GUI-thread
  operation. Reuses one cooperating lock across root and page edits, prepares
  both changed manifest sections and preflights page changes before publishing.
  Root writes precede deterministic page publication. No global atomicity.
- An outer error is a preflight or manifest-publication error. A returned
  report includes the manifest outcome and the page outcome; the latter can
  be a partial failure. Retain the mutated editor and submitted page draft
  on every result. Never retry using a pre-save editor clone.
- `discard_draft` reloads the current disk baseline; failed reload preserves
  the editor. It cannot undo files published in an earlier partial save.
- Root-manifest conflicts are conservatively refused by exact byte comparison;
  existing page three-way merge and partial-retry behavior are reused.
  Unknown fields in an edited section that cannot be safely patched remain
  a refusal rather than data loss. No-op does not create project directories.

## Desktop integration handoff (open)

PR #370 owns project_ui.rs and page navigation; coordinate the single worker
with that PR. The application-shell owner routes File > Save Project, Ctrl+S
and toolbar Save to one command. PR #371 owns common native components.
No additional Save Layout control is proposed.

The GUI must retain both editor and draft across error results; reconcile
successfully saved baselines and any merged external pages before re-enabling
editing. Prevent stale worker publication across project switching and retain
existing running-measurement restrictions. Save availability, close guards,
Save/Discard/Cancel, progress, typed per-file outcomes, reversible command
history, widget-level dirty details and native qualification remain open.
The script manager must stage reference changes rather than saving independently;
measurement and plugin owners must use the existing typed configuration
contracts and coordinate any later participants. No implicit engineering action.

## Traceability and evidence

| Requirement | This increment | Evidence |
| --- | --- | --- |
| REQ-PROJ-011 / ADR-013 | Portable pages, no local selection changes | Existing PageStore tests plus combined-save regression; pending execution |
| REQ-GIT-003/004 | Scoped existing TOML patchers and one manifest publication; no-op | Root-only and combined-save regressions; pending execution |
| REQ-GIT-005/006 | Existing page validation/merge; manifest conflict refusal | Invalid participant, page conflict, external root tests; pending execution |
| REQ-GIT-007 | Shared cooperating lock; split publication outcomes; existing page retry | Existing page partial-failure tests; new combined fault-injection tests still needed |
| REQ-GIT-008/009 | Existing worktree isolation and local state separation retained | Existing regressions; combined worktree and native tests outstanding |
| REQ-UX-023 (PR #370) | Headless API foundation only | Menu/toolbar/keyboard/close integration outstanding |

No requirement status changes. No local Git checkout, Rust toolchain or
network access from the execution container. Rustfmt, Clippy, workspace
build, tests and Windows/Linux CI must be checked at the actual PR head.
No native GUI or running-measurement qualification has been performed.
Do not merge until required checks and integration review succeed.
