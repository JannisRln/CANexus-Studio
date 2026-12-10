# DEV-017 / DEV-026: functional host lifecycle and native worker deadlines

Status: In Progress; stacked follow-up to #342, pinned parent
`086118e8ecde2918877e6a5b770830601a1e870b`.
Branch: `feat/DEV-017-plugin-runtime-transaction`. Owner: Core runtime
session. Integrate after #342; do not overwrite its catalog, native panel
or desktop changes. No requirement or DEV task is promoted.

## Internal contract

- Owner-supplied dependency order is the order of the measurement group
  requirements. Validate the complete plan, contract, capacity, generation
  and lifetime before calling any factory. Duplicate entries intentionally
  create independent instances. Open each through the existing measurement
  client path and revalidate all clients before returning the handles.
  Registration, initialization and start never grant permission.
- Local lifecycle phases and fallible initialization/start hooks are shared
  by built-in functional runtimes and the native bridge. Native ABI loading
  and creation are still combined by the factory; these are host-observed
  phases, not externally observable native execution phases. Offline
  instances are Ready, measurement instances Running. The phase history is
  independently bounded by the existing per-plugin diagnostic limit; loss
  is counted. State snapshots alone do not prove authorization.
- On failure, rollback newly opened instances only, in reverse creation
  order, preserving the original error and rollback failure count. The
  failing factory/initialization is cleaned up separately and diagnosed.
  Before group shutdown callbacks, remove all target handles, disconnect
  clients, drop their leases and clear feeds. Continue after reported
  shutdown errors. Session retirement leaves offline and other sessions
  alone. AppService closes project sessions and bound clients in reverse
  creation order.
- A terminal runtime fault drops the access lease and all subscriptions,
  suppresses replies and removes the instance from command enumeration.
  A mutable service borrow disconnects the client immediately. Capture
  polling has a read-only service borrow; its lease fences access immediately,
  and the owner calls reap_invalid to remove the client and runtime.
  Reopening allocates a fresh handle and client with no grants. Ordinary
  recoverable callback errors do not permanently disable an instance.
- Native bridge requests/replies have one slot each and only one call in
  flight. Owner waits for startup, response and unload completion have a
  five-second per-phase deadline. An abandoned bridge will not admit more
  requests, signals cancellation to the worker before queued callbacks,
  and never publishes late replies. This deadline is an internal policy,
  not a configurable product setting or guaranteed scheduling latency.
  A callback already executing can continue; its library and process-wide
  worker slot remain until it actually exits. Never forcibly unload or
  terminate a native thread. Normal teardown waits for module destruction;
  timeout is a fault, not proof of successful unload.
- No new native ABI, hardware access, TX permission, resource or signal
  permission. DEV-DEC-021/027 remain binding: plugin clients do not obtain
  active-operation privileges in v1. The native bridge is trusted code in
  the host process, not an OS sandbox; crashes, memory corruption and
  indefinitely running callbacks cannot be contained. A genuinely isolated
  external process requires a separate authenticated IPC and OS isolation
  policy, not a second scheduler or device path.

## Traceability and planned evidence

| Requirement | Implementation / test evidence | Status |
|---|---|---|
| REQ-PLG-004/007; REQ-CMD-001/006 | Existing deny-by-default service gates; terminal fault/reopen regression | Partial, CI pending |
| REQ-MEAS-002; ADR-008/011 | Group preflight, rollback ordering, failed start, generation retirement and concurrent adapter invalidation tests | Partial, CI pending |
| REQ-CORE-003; REQ-MEAS-026 | Bounded existing capture feeds and one-slot native bridge; deterministic zero-duration timeout fixture | Partial, CI pending |
| REQ-TX-020; DEV-DEC-021/027 | Existing restrictions preserved; no new TX route or privilege | No requirement promotion |
| REQ-PLG-008 | Explicit limitation of trusted in-process native execution | Not implemented |

## Integration and verification boundaries

No local checkout or Rust toolchain is available in this session; GitHub
DNS is unavailable from the execution container. Rustfmt, Clippy, build,
tests and platform checks must be verified by exact-head CI before merge.
The regression tests are authored, not yet executed here.

The functional host APIs are not wired into every production measurement
entry point by this follow-up. A single persistent project AppService,
production orchestration of activation and reaping, migration of protocol,
HAL and format owners, resource/signal authorization policy and actual
isolated external processes remain integration/architecture work. No GUI,
protocol implementation, package manager or native ABI changes are included.
Coordinate those interfaces with the integration owner and #342. Shared
BACKLOG/STATUS reconciliation belongs to main integration after verification.
