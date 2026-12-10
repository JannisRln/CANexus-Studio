# DEV-017 protocol migration: passive CANopen and ISO-TP increment

Status: In Progress, dependent on PR #342 (reviewed head
`086118e8ecde2918877e6a5b770830601a1e870b`). This stacked branch is limited
to the standalone protocol crates and this handoff. Do not merge before the
shared host dependency is integrated and the resulting head is verified.
The draft targets main solely to trigger the repository's main-only PR CI;
the owned delta is relative to the reviewed #342 head.

## Implemented scope

- CANopen: register the existing typed network monitor with the shared
  functional host manifest and Runtime contract. One adapter owns an exact
  SessionHandle, source, channel, subscription identity and monotonic clock.
  Source-wide ordering precedes channel filtering. A reported loss invalidates
  presence evidence and fences older queued observations. Contract violations
  close local state; shutdown clears all network evidence. The synchronous
  typed sink exposes the original observation, decoded network event and
  updated inventory; owners can reuse PDO/SDO decoders without a second feed.
- ISO-TP: passive stream storage is typed directly inside the existing monitor;
  no per-frame registry lookup or Any downcast. Existing payload budgets and
  configuration checks remain. Subscriber loss watermarks fence queued
  observations and reset incomplete transfers. The existing authorized host
  test now uses the measurement-bound open path.
- No new application service, capture runtime, scheduler, public ABI,
  dependency, workspace/UI change or active operation grant.

## Traceability (partial, pending verification)

| Requirement | Code | Test/evidence |
|---|---|---|
| REQ-PLG-002/004/007, REQ-MEAS-002 | CANopen runtime manifest, shared host, session/feed/sequence fence | canopen tests/runtime.rs: two channel instances, missing grant, loss, stop/reap and restart |
| REQ-OPEN-001/007 | Existing typed NetworkMonitor and borrowed sink | CANopen heartbeat inventory and freshness, existing network-monitor regression tests |
| REQ-DIAG-001, REQ-CORE-002/003/004 | ISO-TP typed streams and queue loss fence | isotp tests/monitor.rs: existing multi-channel/routing/timeouts; scoped real capture fixture rejects queued old single-frame output |
| REQ-CORE-005 | Typed inner loop, no new frame copy or serialization | Throughput/latency benchmark not run; no quantitative claim |

## Integration contracts and remaining work

Agent 2 / DEV-017: PR #342 exposes read-only Capabilities and Context only.
Its factory is Fn() with no per-instance configuration argument, and runtime
callbacks cover commands, batches and shutdown, not idle ticks, producer
loss or disconnect. A production owner needs a typed per-instance
configuration binding, timer/health/loss notifications and exact active
TX/command-service contracts. Do not grant TX indirectly or recreate a
scheduler; preserve DEV-DEC-021/027. Tests select preplanned routes in the
factory solely to exercise independent instances.

Agent 4 / DEV-026 and integration owner: consume the existing typed sink
on a worker and publish bounded measurement-qualified snapshots/events.
Do not start a subscription on widget creation or expose raw service handles.
No production desktop/CLI wiring, signal publication, DBC/EDS/DCF/A2L
binding, replay routing or workspace changes are in this increment.

J1939 already has a read-only host adapter on main; #342 adopts
measurement-scoped ownership. Its active requests, logical resource binding,
replay and idle expiry still require verification. XCP has a typed factory
and CAN/FD scheduler transport/session host, but no production common
functional-host integration. Preserve guarded calibration and ELF-first
identity checks; active integration must await the shared authorized TX and
command services. CANopen SDO/NMT and ISO-TP active RX/TX remain on existing
paths. Physical-device, CAN FD replay, benchmark and full multi-protocol
acceptance are not claimed.

## Verification

No local Git checkout, Rust toolchain or GitHub DNS access in the execution
environment. Changes are committed through the GitHub API. Rustfmt, Clippy,
build, all-target tests, Windows/Linux workflows and actual integration
must be checked for the exact PR head. No requirement or DEV task is
promoted to Done; shared STATUS/BACKLOG changes belong to main integration.
