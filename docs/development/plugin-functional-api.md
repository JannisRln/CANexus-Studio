# Functional plugin API — typed capture and command contributions

In progress on feat/protocol-plugin-host / PR #242. Internal host revision 2
adds explicit receive_capture capability and borrowed batch callbacks. No
XCP or CANopen implementation or adapter changes. This is not a stable
public SDK or native DLL ABI.

## Functional flow

Register a Runtime and manifest, enable and open one project instance.
The owner grants Permission::ReceiveCapture(source) at Scope::Session
(exact generation), then calls subscribe_capture with the existing
session and bounded queue size. Poll_capture takes at most one batch and
calls Runtime::on_capture with typed borrowed CAN or Ethernet observations,
source, session and cumulative subscription counters (including overflow).
No producer handle or raw subscription is passed to plugin code. The same
Runtime receives invoke_command calls; commands() exposes qualified
instance bindings for GUI/CLI/automation callers. All action bounds and
service permission checks remain in the existing Host::invoke path.

The owner drives the worker; no plugin callback runs on capture ingestion.
The queue limits of the existing session apply, plus eight subscriptions
per plugin instance. An empty poll does not wait. Callback error detaches
only that feed, records a bounded diagnostic and leaves other consumers
and the capture running. Host revocation and close immediately detach
matching queues; externally revoked, stopped or expired feeds are rejected
on next poll or removed by prune_capture, which the owner must run regularly.
No per-frame serialization, new event model or unbounded queue. Trusted
Rust code can still allocate, retain clones or block its owner worker;
no sandbox or hard callback time limit is claimed.

## Evidence and gaps

Generic counter fixture consumes real virtual CAN and synthetic Ethernet
observations through AppService-owned sessions, verifies independent exact
source grants, empty polls, queue loss, command-visible state, revocation,
stop and stale command binding. Failure fixture verifies feed isolation.
REQ-CORE-002/003/004, REQ-NET-005/014, REQ-PLG-001/004/007 and REQ-CMD-001/002/006
are partially covered. Production worker wiring, unified built-in/plugin
command dispatcher, configurable shortcuts, panels, TX scheduler API,
resource handles, external ABI and independent SDK acceptance remain open.
REQ-NET-014 remains the public SDK freeze gate. No Done claim.
