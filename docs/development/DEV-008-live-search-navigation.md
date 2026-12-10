# DEV-008 / DEV-025: live Trace Find navigation

Base reviewed: `de2bab66bbd97f2825fbbd94330a343874074ad3` (main, 2026-12-09).

## Scope

The Trace search works on loaded, filtered display rows, not all retained or recorded events. A row-only refresh is normally throttled to 250 ms. Navigation must use the current displayed rows even during that throttle interval. Pending scroll requests must follow a matching row key, not the index of a changing match list. A changed query/configuration invalidates pending navigation. The search signature includes source identity, display zone and ordered DBC generations, enablement and channel scopes, instead of only the DBC count. This avoids stale matches after interpretation changes. The Find controls wrap in narrow widgets and keep existing accessible names and keyboard commands.

No capture, recording, workspace, project schema, TX or DBC decoding code is changed. All view state remains instance-local. The existing per-view row key contract is unchanged. This is a targeted follow-up to DEV-008 (historically Done), not completion of DEV-024/025 or the full Trace requirements.

## Traceability

| Requirement | Increment | Verification |
| --- | --- | --- |
| REQ-TRACE-013 | Current-page Find navigation, stable pending scroll, cancellation on query change | Three new search-state regressions; egui F3 regression; execution pending |
| REQ-TRACE-018, 027 | Independent search/navigation state | Two independent TraceTools instances in egui regression; execution pending |
| REQ-TRACE-021/022, REQ-UX-003/008 | Keep idle search throttled; explicit navigation refreshes only loaded rows | Existing throttle regression and new deterministic throttle-bypass regression; large-history performance not measured |
| REQ-UX-016 | Wrap Find controls at small widths | Native narrow-window, theme and DPI interaction pending |

## Coordination and gates

PR #344 changes the Export toolbar button in trace_tools.rs; its reviewed hunk is disjoint from Find. PR #345 owns inline signal expansion and main.rs. PRs #342/#343/#346/#347 and Interactive Generator work own shared workspace/measurement integration. Reconcile this branch with their actual final heads, not just historical snapshots. No new dependency or public ABI is introduced.

No local checkout/network or Rust toolchain is available in this execution environment. Rustfmt, Clippy, workspace build/test, native Windows/Linux acceptance and independent review remain required on the exact PR head. No test success or requirement status promotion is claimed. Native acceptance: open two Trace widgets, start virtual measurement, search a recurring payload, allow retained rows to be replaced, press F3 and Shift+F3; check the current match, displayed scroll target, unchanged other view and continuing measurement. Repeat with DBC enable/disable, replacement, priority and channel-scope changes; test UTC/local, narrow width, light/dark and HiDPI. Run the existing million-frame benchmark and capture continuity tests before claiming broad Trace acceptance.

Remaining scope: whole-history search and query-result jump, column-specific search scope, changed-byte/signal highlighting and timing semantics, full native filter/bookmark acceptance, portable instance-state round trips, signal-explorer/Interactive Generator handoffs, cross-window and mixed-DPI acceptance, and performance qualification. Some of these may already be implemented elsewhere; they are not verified by this increment. Shared STATUS/BACKLOG reconciliation belongs to integration, to avoid overwriting concurrent edits.
