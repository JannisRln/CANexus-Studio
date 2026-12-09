# DEV-008/009/025: stable live Trace chrome

Status: integrated in main via [#336](https://github.com/JannisRln/CANexus-Studio/pull/336), merge commit `18bbe2c73e4a7e3507b200f95b57eadba5e0860c`. Exact PR head `1f76f57` and synthetic merge `36efc85` against `aa29c5c` passed all seven CI jobs. Reference-hardware visual and performance acceptance remain open.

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
| REQ-UX-012 / ADR-012 | Stable interactive layout, separate status | Headless egui geometry regression at 340 and 900 points passed; Windows/Linux native desktop workflows passed; owner-reported flicker still requires visual reproduction |
| REQ-TRACE-001/021/022 / ADR-009 | Atomic display of bounded query pages | Deterministic rollover and incremental equivalence tests passed; workspace, native keyboard and accessibility workflows passed |
| REQ-UX-017 | No new hidden-view workers | Existing lifecycle unchanged; native desktop workflows passed; hidden-view performance measurement remains open |

## Remaining performance work

The append-only RAM fast path targets 30 Hz with measured-work backoff. It consumes only the new suffix of an existing bounded published page, verifies unchanged oldest sequence and exact retained-event accounting, reuses Fixed aggregate state (up to 4096 identities) or a following chronological index (up to 200000 entries, no Delta or time filter), and materialises the active page directly when its frames are available. Filters and Fixed cycle/count use the same semantics as the full query. Eviction, spill, large bursts, cap limits, clock-dependent time filtering or changed query specifications use the original full scan with its slower backoff; no approximate counts are substituted. The incremental-vs-full equivalence test covers both modes, truncation and rejection of an invalid suffix. It passed in both Windows and Linux workspace CI.

Remaining: incremental eviction/spill maintenance, configurable refresh rate, chronological Delta/time-filter continuation, native GUI frame-time/input/capture-to-visible benchmarks, and actual renderer damage-region isolation (not supplied by egui's standard immediate-mode API). Profile reference hardware before claiming 60 FPS or 50 ms p95. No requirement or DEV task is promoted.

## Integration evidence — 2026-12-09

- Exact PR head: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48344705771), [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48344705883), [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48344705905): all seven jobs passed.
- Merge commit: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48348886896), [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48348886855), [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48348886998), [script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/48348886862) initiated; final conclusions not recorded at this snapshot.
- #335 was already integrated in the tested base. #334 (row geometry) remains separate. #337 (compact toolbar) was notified of the merge and must reconcile with main. Local Rust/native GUI execution was not performed in the chat environment.
