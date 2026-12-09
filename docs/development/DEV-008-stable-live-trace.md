# DEV-008/009/025: stable live Trace chrome

Status: implementation in progress on `fix/DEV-008-stable-live-trace-chrome`; not verified or merged.

Owner-reported regression: controls and Trace visibly flicker during capture; filtered and Fixed results appear to update only every few seconds.

## Scope of this increment

- Keep interactive Trace toolbar controls separate from all live paging, count, gap, loss, export and bookmark feedback. A one-line horizontally scrollable status strip reserves its geometry even when text grows. Keep the manual refresh button in a stable slot (disabled when not applicable). Preserve the names of existing status labels for accessibility.
- Keep the filter scope label width fixed and move the search match counter after search buttons.
- Use the same non-wrapping status strip for measurement and hardware counters above the docking workspace. Keep capture loss and recording state early in that line; other status text remains available by horizontal scrolling.
- Publish a complete query page with its own counts, gaps and freshness metadata. During automatic tail-page rollover, keep the old page visible until the replacement is ready; never show new counts beside old rows. User-selected page changes and new query specifications retain their existing semantics.
- egui is immediate-mode: this is stable layout and atomic data presentation, not a claim of independent framebuffer damage-region rendering.

## Acceptance and evidence

| Requirement | Implementation | Evidence |
| --- | --- | --- |
| REQ-UX-012 / ADR-012 | Stable interactive layout, separate status | Headless egui geometry regression at 340 and 900 points (added, not run); native Windows/Linux acceptance pending |
| REQ-TRACE-001/021/022 / ADR-009 | Atomic display of bounded query pages | Deterministic rollover test (added, not run); existing query, keyboard and accessibility tests must pass |
| REQ-UX-017 | No new hidden-view workers | Existing lifecycle unchanged; native multi-view verification pending |

## Remaining performance work

Whole-history queries still use a one-second minimum refresh and scan-time backoff. Do not simply increase the frequency of full scans. A bounded incremental live projection must preserve filter, Fixed count/cycle, eviction, spill, generation, replay, freeze and independent-view semantics. Profile native GUI frame times, input response and capture-to-visible latency on reference hardware before claiming 60 FPS or 50 ms p95. No requirement or DEV task is promoted.

Local Rust toolchain and native GUI are unavailable in the chat environment. Exact-head workspace, format, Clippy, build, tests and native CI on Windows/Linux are required before merge. Reconcile documentation after integration. Concurrent PRs #334 (virtual row geometry) and #335 (startup) touch main.rs in separate areas; verify synthetic merge and review before integration.
