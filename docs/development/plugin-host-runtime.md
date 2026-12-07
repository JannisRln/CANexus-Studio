# Generic project-scoped plugin runtime (internal)

Status: in progress on `feat/protocol-plugin-host` (PR #242), follow-up
to the typed protocol registry. This increment deliberately does not
modify any XCP or CANopen implementation, adapter, or existing fixture.

## Design

- `plugin_host::Host<'project>` is the project-local control-plane
  catalog and runtime. The previous `protocol_plugin::Registry` is a
  typed, static-state data-plane helper; it is not the public SDK.
  A scoped runtime/factory can borrow project-owned resources without
  copying them, unsafe lifetime extension or leaking them to static.
  A generic fixture exercises this with a borrowed byte slice.
- The manifest identifies a plugin, primary kind, semantic version,
  internal contract revision, declared read-only service capabilities
  and bounded action descriptors. Project requirements can be resolved
  by explicit version interval before factory execution. Registration
  does not execute a factory, and plugins default to disabled. The
  manifest is compiled metadata, not an external manifest-file parser.
- Each instance opens an independent expiring AppService client bound
  to the project and Origin::Plugin. It has no initial grants. Plugin
  code receives only a restricted Context, never the service owner or
  client token. The host can explicitly grant/revoke declared read
  capabilities using existing project/session scopes. Context checks
  the declared capability and dispatches through the same AppService,
  which enforces the real grant. Only capture discovery and capture
  health are exposed through Context; typed RX is delivered separately
  through the owner-bound capture API. Start/stop/physical/TX/resource writes are denied;
  capability declarations are not authorizations. The internal
  preflight also fences pure local actions on project close or expiry.
- Plugin local actions are distinct from AppService operations. They
  have stable qualified identities (plugin ID, action ID); registration
  is not yet a shared command palette or shortcut binding. Bounded
  request/reply byte slices are only a control-plane proof; there is no
  per-frame serialization, copying or routing change.
- Host ceilings: 128 plugins, 128 live instances, 64 actions/plugin,
  64 KiB/action buffer in each direction and 256 diagnostic records
  per plugin. Lower defaults apply. Actual AppService client capacity
  also applies; lifetime is positive and at most one hour. Up to 32
  service dispatch attempts per action, including denied attempts.
  One-time instance allocation and per-invocation bounded borrowed buffers.
  These limits bound host-owned registries and buffers, not arbitrary
  trusted plugin memory or execution time.
- Shutdown removes the instance, disconnects its client before the
  callback, records failures, and closes all other instances even if
  one callback fails. Handles never recycle. The owner must call
  close_all with the same AppService before disposing the host to run
  shutdown and audit disconnects. Implicit disposal drops a strong
  revocation lease before plugin state, so the service denies subsequent
  use immediately and lazily purges the client on the next connection.
  No automatic I/O teardown, panic containment or untrusted native code
  execution.
- Per-plugin diagnostic ring (with overwrite count) and per-instance
  success/failure counters carry bounded error codes. AppService audit
  remains authoritative for service actions; diagnostic logs are not
  durable security audit logs.

## Traceability (partial)

| Requirement | Implemented evidence | Remaining |
|---|---|---|
| REQ-PLG-001/002/005 | Internal manifest validation, duplicate IDs, versions, disabled/missing/incompatible requirement resolution | External manifest format, loader and ABI |
| REQ-PLG-004; REQ-CMD-001/006 | Restricted Context, no self-grant, exact project/client permissions, live revoke, project-close fence, AppService audit | Real RX subscriptions, resource capability handles, active/TX approval, production command wiring |
| REQ-PLG-006 | In-memory version-range dependency resolution | Project TOML schema, project-loader integration |
| REQ-PLG-007 | Bounded per-plugin lifecycle/error diagnostics and per-instance counters | GUI/log persistence and worker failure reporting |
| REQ-PLG-009/012/013/014 | Toolkit-neutral role and action descriptors; project state independent of UI | Panel contracts, persistence and Windows/Linux native dockable plugin acceptance |
| REQ-PLG-010/011 | Independent generic compiled test factory and lifecycle fixtures | Separate packaged SDK and external compatibility harness |
| REQ-NET-005/009/010/014 | Transport-neutral control plane, no CAN hot-path changes | DEV-033 remains the mandatory public SDK gate; typed subscriber integration |

## Verification and follow-up

Tests in `crates/canexus-core/tests/plugin_host.rs` use no concrete protocol.
They cover metadata and dependency rejection without factory execution,
borrowed resources and independent instances, input/output bounds,
diagnostic overwrite, real AppService permission/denial/revoke/audit,
project close, failed factory cleanup, implicit disposal, bounded service
attempts, exact generation-scoped health grants across virtual CAN and
synthetic Ethernet, and shutdown errors. A service unit test proves dropped and expired
lease denial without time-dependent sleeps. Run the
locked Windows/Linux workspace CI; no local Rust toolchain is available.
No task or requirement is marked Done/Verified.

Future work: real project loader/worker ownership with resource leases,
shared command and panel contribution registration, a separate example
plugin, discovery/trust/ABI decisions, fault-isolated workers. Do not
stabilize or load an external native ABI before REQ-NET-014 and the
security decision. No protocol-specific production changes are part of
this follow-up.
