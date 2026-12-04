# DEV-009 — Headless Trace display filters

This independent CLI increment uses the existing virtual CAN capture and bounded RAM Trace. It does not configure a physical device or change capture/recording admission.

```sh
cargo run --locked -p canexus-cli -- virtual-trace --channel 0 --format classic --direction tx
```

Options are optional, combined with AND, and accept a decimal u32 logical channel, `classic|fd` and `rx|tx`. Invalid or repeated options fail before capture. The unfiltered TSV output is unchanged. Filtered output retains its unfiltered capture summary and adds a `selection` line with the number of matching fixture rows, including zero. The query operates on the four-event bundled fixture, not an arbitrary live or offline recording.

| Requirement | Implementation | Regression tests | Status |
|---|---|---|---|
| REQ-TRACE-002 (Accepted), REQ-CAN-005 (Proposed) | Typed channel, format and direction predicates applied only to the Trace page | `filters_only_the_trace_projection_and_preserves_capture_counts`, `individual_filters_and_empty_results_are_supported` | Partial; branch verification pending |
| REQ-TRACE-011 (Proposed) | Explicit selection count distinct from capture/retention totals | Same tests | Partial; not GUI filter controls |
| REQ-ARCH-001/009 (Proposed) | Existing headless capture path preserved; filter applied after capture | Existing unfiltered fixture test and new combined-filter test | Partial; no throughput claim |
| Input validation | Reject missing, invalid, duplicate and unsupported options before capture | `invalid_filter_options_fail_before_capture` | Branch verification pending |

No dependencies, Core interfaces, GUI files or common project-state files are changed. DEV-009 remains Planned; full release benchmarks and GUI acceptance are outside this increment. Local Rust verification is unavailable in this session; required CI and independent review remain mandatory.
