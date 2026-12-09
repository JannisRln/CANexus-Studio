# DEV-026 — Native widget provider registry

Status: implementation increment, not accepted or merged. Branch `feat/DEV-026-plugin-widget-registry`, stacked on PR #342 head `086118e8ecde2918877e6a5b770830601a1e870b`. Main at review: `de2bab66bbd97f2825fbbd94330a343874074ad3`.

## Ownership and design

- The desktop controller now owns an ordered registry of active native providers keyed by the exact approved plugin ID. Each provider owns its own existing Session, measurement binding, snapshot, pending request and view replies. The existing native session limit of eight (including blocked teardown) and single outstanding operation per provider remain in force. No new threads, dependency, native ABI or service permission model introduced.
- The existing shared Add Widget catalog consumes the union of validated descriptors. Route a docked widget only to its referenced provider, scope egui IDs by stable widget identity and prune orphan dock views only for that provider. Project and measurement changes retire all active controllers without joining native callbacks. Activation remains explicit and consent is not persisted.
- Keep the existing Craft layout and portable plugin.native configuration from #342; no edits to main.rs or project_pages.rs. Coordinate their integration exclusively with Agent 1; reconcile with #344 native Page windows and #346–351 measurement configuration, Script Manager and Interactive Generator. The common runtime agent retains ownership of service/host contracts. Shared STATUS/BACKLOG changes deferred until integration.
- Retain the current experimental C ABI plus versioned JSON panel schema, not a Rust or egui binary ABI. Only approved command-only panels can activate through this path; the existing authorization rules and limits remain unchanged. Trusted in-process code can crash the host or hang its own worker, and the OS cannot forcibly cancel native calls safely. Do not equate independent workers with process isolation.

## Traceability and evidence

| Requirement | Increment | Test / remaining evidence | Status |
|---|---|---|---|
| REQ-UX-016/017, REQ-PLG-012 | Provider-keyed catalog, routing and separate worker slots | Desktop native fixture test builds two separately identified libraries, activates both, submits to both, verifies independent responses and one-provider shutdown | Partial, test not yet run |
| REQ-PLG-013/014, REQ-PLG-005 | Retain portable reference, placeholder and local save path; renderer identities scoped by widget | Existing multi-view test extended with wrong-provider token rejection, save/restart, stale-token rejection, fresh-token invocation | Partial, test not yet run |
| REQ-UX-001/006/012, REQ-CORE-006 | Poll and submit existing bounded per-provider nonblocking worker channels | Both providers accept requests before polling; real blocked-callback stress, latency and large dataset acceptance remain outstanding | Partial |
| REQ-UX-004/009/013/015, REQ-PROJ-011, ADR-013/014 | Preserve #342 workspace interfaces | Native Windows/Linux docking, cross-window transfer, keyboard, DPI, accessibility and Git portability acceptance with integrated workspace still required | Partial |
| REQ-PLG-003/004, REQ-CMD-001/006 | No ABI or authorization expansion | Existing host/service tests must pass on integrated head; dispatcher and public SDK not completed | Partial |

## Open work and acceptance

The existing schema only supports text, buttons and readouts. Rich tables, forms, tree views, plots, efficient delta snapshots, per-view command scheduling/state editing and general internal typed renderer registration need a coordinated host-contract extension. No claim of independent execution of two widgets within a single blocked provider; they share its single worker. Fault/timeout isolation across processes requires the runtime architecture decision. Existing view tokens survive ordinary layout moves; invalidation on renderer replacement and cross-native-window lifecycle must be verified with Agent 1. Portable provider reference is not yet a complete per-widget configuration model. Native package discovery/approval and the eight-worker limit remain explicit.

Local checkout/network access and cargo/rustfmt are unavailable. Changes were made through the GitHub API; formatting, Clippy, build, unit and integration test outcomes are unverified until exact-head GitHub Actions complete. No independent review or manual native Windows/Linux acceptance performed. Do not merge this draft before dependency integration, exact-head CI and acceptance evidence. No requirement or DEV task promoted.

CI trigger: repository workflows filter pull requests to main. The draft targets main solely for exact-head validation; its ancestry includes #342, whose shared-file changes are inherited, not owned by this increment. Review this increment against `086118e8ecde2918877e6a5b770830601a1e870b`; do not merge before #342 and Agent 1 reconciliation.

Additional renderer increment: the host control rendering function consumes only validated descriptors and cached replies, returning a command intent. Reply state is indexed by view and control; view-specific command errors do not overwrite another view's presentation. Cached replies are discarded when the snapshot no longer contains the same bound token. The restore regression asserts a stale-token error is local to the requesting dock view and a successful fresh-token command clears it. These tests are authored, not executed locally.
