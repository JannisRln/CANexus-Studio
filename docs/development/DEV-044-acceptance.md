# DEV-044 acceptance audit, 2026-12-18

Base 775fa7e80d2d45ea58e37d3ce7d6f830184fc64c, PR #507 integrated.
DEV-028 session foundation is present. DEV-011 remains In Progress. DEV-017,
026 and 033 remain open. No SDK freeze. Coordinate Studio changes with #514
and replay with #515. All requirements remain Accepted pending integration.
Paths below abbreviate crates/canexus-core/src/measurement and test names
use unique substrings. Results refer to local Linux runs on source 31a9164,
not native platform acceptance.

| ID | Accepted requirement | Implementation | Test / criterion | Local result | Source | Gap |
|---|---|---|---|---|---|---|
| REQ-MEAS-001 | Provide a central measurement engine independent of Slint and usable headlessly. | service.rs | independent_delivery_rates | GUI-free routing passes | 31a9164 | Desktop and Python migration |
| REQ-MEAS-002 | Measurement source identity includes project instance, session and relevant artifact/generation scope. | measurement.rs | qualified_samples_reject_foreign | Cross-session rejection passes | 31a9164 | All provider bindings |
| REQ-MEAS-003 | Samples are typed, timestamped and preserve source and quality provenance. | measurement.rs + external.rs | measurement_preview | Typed samples pass | 31a9164 | Full provider coverage |
| REQ-MEAS-004 | Subscriptions have stable owner IDs and subscription IDs. | subscriptions.rs | compatible_consumers | Stable IDs pass | 31a9164 | Project owner integration |
| REQ-MEAS-005 | Compatible consumers share physical acquisition rather than duplicating ECU requests. | subscriptions.rs | independent_delivery_rates | One simulated apply passes | 31a9164 | Instrument real ECU scheduling |
| REQ-MEAS-006 | Acquisition rate and per-consumer delivery rate are independently represented. | service.rs | independent_delivery_rates | 20/5 Hz consumers pass | 31a9164 | Native rate controls |
| REQ-MEAS-007 | Expose configured and observed rates, not only the consumer-requested rate. | service.rs | route_status | 1000 Hz simulated arrivals pass | 31a9164 | Provider diagnostics UI |
| REQ-MEAS-008 | Validate provider capabilities and feasible acquisition plans before enabling. | subscriptions.rs | rejects_impossible_rate | Unsupported plan rejected | 31a9164 | Aggregate ECU admission |
| REQ-MEAS-009 | Prefer supported XCP DAQ; use XCP polling as an allowed fallback. | subscriptions.rs | rejects_impossible_rate | Explicit fallback passes | 31a9164 | Physical XCP polling integration |
| REQ-MEAS-010 | Apply acquisition-plan updates with explicit success/failure and actual active configuration. | service.rs | failed_plan_is_transactional | Rejected apply preserves routes | 31a9164 | Partial ECU rollback |
| REQ-MEAS-011 | Maintain a bounded latest-value cache per active measurement object. | history.rs | bounded_history_keeps_latest | Latest slot passes | 31a9164 | All production routes |
| REQ-MEAS-012 | Maintain a bounded live sample history independently from latest-value cache. | history.rs | equal_reservations | History bounded in fixture | 31a9164 | Full process limits |
| REQ-MEAS-013 | Recording uses an independent path and is not controlled by GUI update frequency or live-history retention. | service.rs | independent_delivery_rates | Recorder input drains independently | 31a9164 | Durable measurement writer |
| REQ-MEAS-014 | Recorder sample loss is never silent; queue overflow follows ADR-011 failure policy. | service.rs + recording.rs | recorder_input_overflow / recording_worker | Separate overflow tests pass | 31a9164 | Connect sticky failure to durable writer |
| REQ-MEAS-015 | View/Latest delivery can coalesce intermediate UI updates without claiming recorded sample loss. | service.rs | independent_delivery_rates | Coalescing passes | 31a9164 | Native cadence |
| REQ-MEAS-016 | Use a global live-history memory budget plus per-signal fairness/retention controls. | history.rs | equal_reservations | Fair inline quota passes | 31a9164 | Metadata and transient replacement memory |
| REQ-MEAS-017 | Distinguish sample history eviction from underlying capture/recording loss. | service.rs | independent_delivery_rates | 997 evictions with intact recorder input | 31a9164 | Capture counter correlation |
| REQ-MEAS-018 | Panel lifecycle and physical acquisition/session lifetime are independently managed. | service.rs | independent_delivery_rates | Removing one owner passes | 31a9164 | Native panel lifecycle |
| REQ-MEAS-019 | Closing a project stops its project-bound measurement sessions and finalizes dependent recordings. | recording.rs | ordered_drain_finalizes_once | Worker drain passes | 31a9164 | Project close under load |
| REQ-MEAS-020 | Artifact/session generation changes invalidate stale measurement and XCP address bindings. | measurement.rs + service.rs | failed_plan_is_transactional | Old route rejected | 31a9164 | Full firmware reload |
| REQ-MEAS-021 | Never blend measurements from distinct worktrees, ECUs or sessions without an explicit compatible correlation. | measurement.rs | qualified_samples_reject_foreign | Distinct project handles pass | 31a9164 | Two native worktrees |
| REQ-MEAS-022 | Apply units and conversions via shared metadata service without changing raw samples. | external.rs | measurement_preview | Raw precision passes | 31a9164 | Shared metadata conversions |
| REQ-MEAS-023 | Preserve clock-domain provenance and uncertainty through measurement delivery. | external.rs | measurement_preview | Clock and uncertainty retained | 31a9164 | Real drift correlation |
| REQ-MEAS-024 | Expose valid, stale, invalid, unavailable and gap semantics with explicit derivation. | measurement.rs | quality_states_never_invent | Quality representation passes | 31a9164 | Automatic disconnect and decode recovery |
| REQ-MEAS-025 | Expose provider capacity, overload, errors and actual supported rates. | external_wire.rs | rejects_incompatible | Capacity validation passes | 31a9164 | Live provider diagnostics |
| REQ-MEAS-026 | Use bounded queues and explicit overload policies for measurement consumers. | service.rs | recorder_input_overflow | Independent bounded queues pass | 31a9164 | Worker admission and retirement |
| REQ-MEAS-027 | Expose a versioned external measurement-provider API distinct from internal Rust traits. | external_wire.rs + plugin-native/src/measurement.rs | measurement_preview | Linux C fixture passes | 31a9164 | Windows and production host lifecycle |
| REQ-MEAS-028 | Replay/offline sources can provide measurements via the common data model without implicit hardware I/O. | measurement.rs + Studio signal_store.rs | replay_sessions_never_reuse | Replay IDs distinct | 31a9164 | Native offline no-I/O audit |
| REQ-MEAS-029 | Expose structured measurement throughput, latency, subscription and memory metrics. | examples/measurement_scale.rs | release sample below | Routing metrics measured | 31a9164 | Full pipeline latency and allocations |
| REQ-MEAS-030 | Provide deterministic virtual measurement providers and failure-injection tests. | sdk/native/examples/measurement_fixture.h | measurement_preview / bad_tail | Virtual C and malformed input pass | 31a9164 | Multi-provider fault matrix |

## ADR-008 acceptance cases

1–4 and 18: independent_delivery_rates_and_dashboard_churn_preserve_acquisition_and_recording_input
uses two Numeric owners, a stalled plot and a draining recorder input. One
simulated apply, 20/5 deliveries, 1000 recorder reads. Real XCP and UI open.
5–7: rejects_impossible_rate_and_only_uses_explicit_polling_fallback and
failed_plan_is_transactional_and_generations_are_isolated cover control
decisions. Physical execution open.
8–9: bounded_history_keeps_latest_and_counts_evictions_separately and the
dashboard test exercise the direct latest slot and eviction.
10: recorder_input_overflow_is_sticky_and_never_starves_other_consumers and
recording_worker test separate paths. End-to-end writer failure open.
11–13: external gap, uncertainty and revocation tested. Stateful CAN decoder
recovery, drift and live ECU quality transition remain open.
14–15: generation and project identity tests pass. Native firmware replacement
and independent worktrees remain open.
16: recording_worker drain and timeout pass. Native loaded close open.
17: separate replay identity tested. Hardware spy and native reopen open.

## Local evidence

Rust 1.100.0 Linux x86_64, shared AMD EPYC 9V74. Core library 279 passed,
22 ignored including optional environments. Measurement subset 18 passed.
recording_worker 9 passed. xcp_daq, xcp_sessions, xcp_supervised and
xcp_virtual_ecu 47 passed. Core and native plugin all-target Clippy passed.
The independent measurement C package built with GCC C11 shared PIC and
the SDK descriptor generator, then passed the actual native loader test.
See [wire preview](../../sdk/native/MEASUREMENT.md).

Run cargo run --release --locked -p canexus-core --example measurement_scale.
Unpaced 1000 virtual ticks at mixed 10/100/1000 Hz. One draining recorder
input, one stalled EverySample and one coalescing client per object.
Four owner changes. One Linux execution observed the following values.

| Objects | Samples/s | Plan ms | Four changes ms | p50/p95/p99 upper ns | Slow loss | Evictions |
|---|---:|---:|---:|---|---:|---:|
|100|4578555|0.302|0.824|200/200/200|35840|35244|
|1000|4533700|2.645|10.080|200/300/300|361640|355644|
|10000|2163436|23.487|145.906|300/700/900|3619640|3559644|

Linux getrusage child CPU 1.993 s, wall 2.001 s, peak RSS 53344 KiB
across the executable. Histogram spans publish through immediate take
with 100 ns bins, final bin >=409500 ns (111 at 10k). Slow peak 8,
recorder input loss zero. Host arrival rates for first three objects at
10k were 7.08/58.32/584.61 Hz. Unpaced synthetic scalar observations do
not establish configured device rates. No hardware, capture-loss telemetry,
durable I/O, allocation counts, full provider utilization or reference SLA.
DEV-009 reference qualification and full native acceptance remain open.

## Review correction following 02c9663

Independent review identified transient double reservation during full
replanning. Obsolete histories and queues now drop before replacement
reservations. full_generation_churn_retires_old_queues_and_preserves_quotas
tests 32 complete generations. closing_with_undrained_recorder_input_cannot_report_success
verifies that discarded EverySample input counts as loss and marks
fail-closed delivery incomplete. Core library rerun 281 passed, 22 ignored.
The benchmark above predates this correction. Allocator peak during
replacement still needs instrumentation. Production durable writer
finalization and controlled native project close remain open.
