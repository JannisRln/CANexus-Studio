# DEV-009: bounded multi-reader Trace query hand-off

Status: In Progress, branch `fix/DEV-009-bounded-trace-query-handoff`.
Base: `de2bab66bbd97f2825fbbd94330a343874074ad3`. This is a scoped Core increment, not a new Trace engine or a completed release gate.
Owner: Core/performance session. Parallel PRs #342–#352 were checked for overlapping paths; shared STATUS/BACKLOG and workspace files remain untouched for integration reconciliation.

## Findings and design

- The existing CaptureSession/BoundedIngest/TraceHistory path publishes immutable shared batches. The BatchBudget tracks backing allocations until the last reference is released. TraceSpill is optional and separate from durable recording.
- Before this change, each whole-history response cloned a complete vector of batch handles on the capture worker, even for requests arriving together. The whole-history request queue was unbounded. The existing sequence-page bound counted queued requests but not delivered unread replies, and abandoned tickets could consume queue slots and trigger unnecessary page work.
- Share the immutable snapshot's handle vector through an Arc. One snapshot construction per service pass copies handles, not events. Snapshot clones are constant-sized; the existing consuming scanner API moves the vector if unique or clones handles on the reader thread. Event identity, ordering, retained counts and page contents are unchanged.
- Limit each probe to 32 outstanding whole-history requests and 32 outstanding sequence-page requests, including unread replies. Busy is a retryable admission failure, not a capture drop or an empty result. Tickets release admission on reply consumption or drop; abandoned work is pruned. A timeout/cancellation of a wait does not destroy a ticket that the caller may retry. The desktop query adapter maps Busy to a recoverable source error.
- This limits request/reply mailboxes, **not** arbitrary views retained by clients after consuming their replies. BatchBudget still charges their backing storage; a stalled full-history scanner can hold evicted batches and cause capture pressure. Per-query pin lifetime/byte quotas and incremental eviction-aware queries remain open. No claim that capture cannot lose data under arbitrary reader stalls.
- The capture-side request service uses a nonblocking try_lock; a preempted requester leaves its pending flag set for the next worker pass. Reader-side admission still uses the short bounded mutex. A unit regression holds the request lock while serving both query types.
- No GUI renderer, acquisition policy, recorder, disk format or persistent workspace schema changes. The UI agent may continue using the existing query/page contracts and must handle Busy as a recoverable query failure; no changes to capture state or recording are implied.

## Traceability (pending execution)

| Requirement | Implementation | Evidence planned | State |
| --- | --- | --- | --- |
| REQ-ARCH-005 / REQ-TRACE-051 / REQ-TRACE-018 | Shared batch-handle list for simultaneous readers | simultaneous_readers_share_the_snapshot_handle_list | Partial, test not run |
| REQ-ARCH-010 / REQ-TRACE-047 | Bounded pending and unread query/page tickets | retained_requests_bound_pending_and_unread_replies; unread_sequence_pages_consume_admission_slots_until_read_or_dropped | Partial, test not run |
| REQ-ARCH-009/016 / REQ-TRACE-048 | Nonblocking capture-side request lock; skip abandoned requests before materialization | capture_service_does_not_wait_for_request_lock; abandoned_requests_do_not_exhaust_slots_or_trigger_page_work; existing cancel/timeout/close tests | Partial, test not run |
| REQ-ARCH-007 / REQ-TRACE-045 | Preserve existing backing-budget accounting; no unbounded mailbox | Existing budget tests; new snapshot tests | Partial; consumed-view pin pressure remains |
| REQ-ARCH-035 | Opt-in 1M/10M retained-history query fixture; small correctness fixture in normal CI | scale_fixture_small; scale_1m; scale_10m; existing DEV-009 ingest/latency/soak fixtures | Implemented fixture; measurements not run |

## Verification and remaining acceptance

No local Rust toolchain or direct repository clone is available in this session. Rustfmt, Clippy, build, tests and Windows/Linux CI must be checked against the exact PR head before merge. No performance results are claimed.

Use the proposed [analysis release reference gates](../requirements/25-analysis-release-baseline.md#proposed-performance-and-memory-acceptance-gates): four synthetic logical channels at 50k events/s for 30 minutes, periodic 100k/s bursts, zero observed supported-profile ingress/recorder loss, ingress-to-publish p99 <=5 ms, UI input p95 <50 ms, live age p95 <=150 ms, bounded pools, and separate 10M offline indexed seek p95 <=250 ms. These are proposed gates, not newly accepted requirements. Existing measurements in [DEV-009](DEV-009-ingest-benchmark.md) do not prove this increment or desktop acceptance.

Remaining work includes execution of 1M/10M query scaling, real paced multi-source capture with independent filtering and paused consumers, incremental eviction/spill and Delta/time-filter maintenance, bounded decoded caches, consumed-view pin policy, cross-clock ordering, separate 8 GiB spill/recording and native/reference hardware measurements. Do not mark DEV-009 or any requirement complete based on this PR.

## Reproducible retained-query measurements

Run the following on the same host, pinned toolchain and release profile for the baseline and candidate. The tests are ignored in routine CI to avoid allocating multi-GiB history on shared runners. The small fixture runs normally and checks the same invariants.

```sh
cargo test --locked -p canexus-core --test trace_query_scale scale_fixture_small
cargo test --locked --release -p canexus-core --test trace_query_scale scale_1m -- --ignored --nocapture --test-threads=1
cargo test --locked --release -p canexus-core --test trace_query_scale scale_10m -- --ignored --nocapture --test-threads=1
```

The versioned deterministic pattern has one ordered synthetic source, four logical channels, mixed Classic 8-byte and FD 64-byte data, 64 standard IDs, both directions, 256-frame batches, and 1024 possible identity keys. It uses actual bounded ingest, shared-batch accounting and RAM history; verifies offered/accepted/retained counts, no rejections or queue drops, deterministic filter counts and sequence lookups, and release of the batch charge after the last owner drops. 100 samples at each scale report p50/p95/p99 for capture-side snapshot handoff and request/reply roundtrip for 1, 2, 8 and 32 readers, and seeded indexed sequence seek. Separate wall times cover concurrent independent filters for 1, 2 and 8 readers. Batch backing charge and inline observation size are reported separately from whole-process memory. The fixture does not pace input, run queries during capture, measure DBC or time-indexed sorting, actual adapters, GUI feedback, spool or logging.

For a comparative baseline, copy the new standalone fixture unchanged to the base revision, run the same commands and compare three independent trials per scale on the same host. Record CPU, RAM, OS, power mode, Rust toolchain, commit, test output and external process peak RSS/working set. No wall-clock threshold is asserted in ordinary CI. The structural regression ensures concurrent readers receive one common batch-handle list, but does not substitute for measured performance. No timings have been collected in this session.
