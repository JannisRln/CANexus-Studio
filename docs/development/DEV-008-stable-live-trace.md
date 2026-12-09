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

The append-only RAM fast path targets 30 Hz with measured-work backoff. It consumes only the new suffix of an existing bounded published page, verifies unchanged oldest sequence and exact retained-event accounting, reuses Fixed aggregate state (up to 4096 identities) or a following chronological index (up to 200000 entries, no Delta or time filter), and materialises the active page directly when its frames are available. Filters and Fixed cycle/count use the same semantics as the full query. Eviction, spill, large bursts, cap limits, clock-dependent time filtering or changed query specifications use the original full scan with its slower backoff; no approximate counts are substituted. The incremental-vs-full equivalence test covers both modes, truncation and rejection of an invalid suffix. It has not yet been run.

Remaining: incremental eviction/spill maintenance, configurable refresh rate, chronological Delta/time-filter continuation, native GUI frame-time/input/capture-to-visible benchmarks, and actual renderer damage-region isolation (not supplied by egui's standard immediate-mode API). Profile reference hardware before claiming 60 FPS or 50 ms p95. No requirement or DEV task is promoted.

Local Rust toolchain and native GUI are unavailable in the chat environment. Exact-head workspace, format, Clippy, build, tests and native CI on Windows/Linux are required before merge. Reconcile documentation after integration. Concurrent PRs #334 (virtual row geometry) and #335 (startup) touch main.rs in separate areas; verify synthetic merge and review before integration.
