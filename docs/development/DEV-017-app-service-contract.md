# DEV-017 — Application service and authorization foundation

Status: In Progress. Completion increment on `feat/DEV-017-completion` (see below); the earlier increments merged in #227, #245, #248 and #282.
Base: `d507a29` (main merged into the branch). DEV-007 and DEV-028 are done. The broader command
permission decision is still open; this increment uses a conservative internal
contract without promoting Proposed product requirements.

## Contract v1 (internal Rust, not a frozen external SDK)

- `AppService` is a single-owner, toolkit-neutral control boundary. The owner
  binds an authenticated client to a runtime project instance and origin; the
  client cannot choose its authority from an input payload. Project and client
  IDs are process-local, monotonically allocated and never reused. The owner
  must bind each opened worktree to a separate project instance.
- Deny by default, explicit ephemeral grants, no permission inheritance.
  Discovery is project-scoped; start is additionally provider-specific; health and stop are exact capture
  generation-scoped. Client bindings expire according to trusted monotonic
  host time; disconnect and project close invalidate them. Stop invalidates
  session handles and removes grants; reopening never reuses IDs.
- The dispatcher accepts typed arguments, checks its own contract revision,
  checks scope and permission before dispatch, and returns typed replies and
  error categories. A disabled provider is unavailable, not an advertised
  capability. The internal provider version is separate from the app version.
- Built-in virtual CAN, explicitly enabled synthetic Ethernet and host-registered
  physical capture start are exposed. No physical transmission, arming, physical active read, file edit,
  calibration, flash, script execution or approval endpoint is exposed.
  Future commands need distinct action-specific permissions and owner-approved
  target/payload semantics; no blanket active-operation permission.
- The owner retains unconditional individual session stop and project cleanup; client expiry and
  disconnection revoke access without disrupting another consumer's capture.
  Trusted producers/subscribers use the existing typed session APIs.
  Native in-process code is trusted, not sandboxed. External adapters must not
  expose owner APIs or raw session references.
- Bounds: 32 projects, 128 clients, 32 sessions, 32 sources per project;
  host-selected ingest configuration and shared BatchBudget; grants are
  bounded by these registries; audit retains 1024 entries and reports
  overwrite. Commands are synchronous owner operations, not hot-path work.
  Stop may wait for the configured drain grace and belongs on a worker.
- No new dependencies, no changes to CAN frame layout or ingest paths, no
  project files or persistent grants. The normal CLI virtual-trace/signals/
  record fixture capture and discovery use the dispatcher with explicit
  local CLI intent. The desktop virtual capture worker uses the same start
  boundary and owner stop while preserving ordered drain and final health.
  Desktop physical Vector capture start/stop also uses it (see below). CLI file
  recording remains an existing separate path.

## Traceability (increment, not full requirement acceptance)

| Requirement | Implementation / fixture | Status |
|---|---|---|
| REQ-CMD-001; proposed REQ-CMD-002/006 | typed command descriptor, dispatcher, same denial across GUI/CLI/script/plugin/macro/MCP/assistant origin bindings | Partial; virtual desktop and CLI migrated, other entry points open |
| Proposed REQ-AI-002/005/006 | independent version, provider descriptors, typed errors, enabled-only provider discovery | Partial; external schemas and additional services open |
| Proposed REQ-AI-027/029/030 | explicit scoped grants, no self-approval command, denied/outcome audit ring | Partial; durable audit, active-effect decisions and auth adapter open |
| Proposed REQ-AI-031, REQ-ARCH-019/030; accepted REQ-NET-014 | project/transport-neutral session handles, independent clients/worktree fixture, stop/restart stale tests, virtual CAN health fixture | Partial; actual project loader and remaining network gate open |
| Proposed REQ-AI-032 | bounded registries, shared byte budget, audit overwrite test | Partial; query pages, rate limits, operation budgets open |

## Verification

`cargo test --locked -p canexus-core --test app_service` covers the new
fixtures; existing CLI and network tests are regression coverage. Initial Linux CI identified formatting differences; the follow-up applies
those exact corrections. After merging main (`d507a29`, including the desktop
Vector hardware source) the integrating session ran locally on Linux:
`cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked
-- -D warnings` and `cargo test --workspace --locked` (1205 passed, 0 failed).
Exact-head workspace CI on Windows/Linux is required before integration; main
must be verified separately.

## Physical capture routing and audit (follow-up)

- Physical capture is a distinct typed command, `StartPhysical`, over a
  bounded (at most 8) selection of `PhysicalEndpoint`s of one backend and
  transport. The identity is transport-neutral (backend name, device,
  channel, controller, and whether the endpoint is opened transmit-capable).
  Each endpoint needs its own explicit project-scoped `StartPhysical` grant;
  a listen-only grant never authorizes a transmit-capable open and no grant
  implies another. Grants for unregistered/disabled backends or providers are
  rejected at grant time (`Unavailable`).
- The service owns no driver handle or toolkit type. The host registers a
  `PhysicalStarter` hook per backend (`canexus-core` stays free of
  `canexus-hardware`). Discovery does not probe devices: device enumeration
  stays an explicit worker action in the desktop and only produces grant
  targets. The Vector hook creates only the typed capture session; the driver
  is loaded and channels are opened afterwards by the desktop worker, strictly
  after authorization and audit. The desktop start/stop (single and
  multi-channel) uses an owner `Gui` client, one grant per endpoint, the
  dispatcher start, and the owner `stop_capture` safety stop. Ordering is
  unchanged: TX is disarmed and hardware workers are joined before the session
  stops, off the UI thread, with relay merge, bus statistics and recording tap.
- The service gains no arm, transmit or active-diagnostic command. TX
  arming stays governed by DEV-DEC-016 in the scheduler and hardware bridge.
- Audit is three bounded rings of 1024: a control ring (every owner mutation
  `grant`, `revoke`, `disconnect`, `stop_capture`, `close_project`, including
  failed ones, plus accepted mutating commands such as start/stop), a routine
  ring for accepted read-only commands (health, discovery) and a rejected ring
  for denied/unknown/failing client commands. Polling or a denied-client flood
  cannot evict grant, start or stop records. Entries carry a global sequence
  number; overwrite is counted per ring and in total.
- `Command::descriptor` for `StartPhysical` is a summary naming the first
  endpoint; dispatch requires a grant for every selected endpoint. Endpoint
  identity includes `transmit_capable`, so a listen-only and a transmit-capable
  open of one device channel need separate grants.

## Contract v2 (core, DEV-DEC-021)

Additive over v1; `SERVICE_VERSION` stays 1 because every v1 command, grant and
reply is unchanged and plugin-host code compiles unchanged. The one
behavioural change is that `connect` refuses the external kinds `Mcp` and
`Assistant` (see adapters below).

- **Permission classes.** Read (discover, health, receive, `QueryTrace`,
  `ProjectInfo`), capture control (start, stop) and active operations
  (`ArmTransmit`, `Transmit`, `DiagnosticRequest`, `CalibrationWrite`, each
  per `TxEndpoint` and session). `Permission::SafetyStop` only labels the
  descriptor of disarm and stop-all; it can never be granted.
- **TX authority.** `Command::ArmTransmit`, `DisarmTransmit` and `StopAllTx`
  (plus owner `stop_all_tx`). Arming needs an exact, session-generation-bound
  `ArmTransmit(endpoint)` approval granted by the owner; the host applies it
  through the `TxAuthority` hook (like `PhysicalStarter`), so the service is
  the only arming path for entry points that adopt it. Existing scheduler and
  hardware-bridge checks remain a second gate. Disarm and stop-all need no
  grant, work for every live client of the project, are never rate limited and
  disarm idempotently, even for a stopped session. A disarm also drops the
  endpoint's approvals, so re-arming needs a new owner approval. Active
  operations (`begin_operation` with an active permission) additionally need the
  endpoint to be armed. Listen-only physical endpoints cannot be approved.
- **Approvals.** `active_approvals()` lists client, origin, session,
  generation, endpoint, permission, `since` and whether it is armed. They live
  in memory only and are never persisted or inherited. They are revoked on
  session stop, project close, client expiry/disconnect/lease loss
  (`sweep_expired`, also run by dispatch and connect), stale generation, explicit
  revoke and disarm; automatic revocations are audited as `ApprovalRevoked`.
  Arm, disarm, stop-all and every refusal use the existing three audit rings.
- **Client kinds.** Gui, Cli, Script and Macro may hold active approvals when
  the owner grants them; Plugin, Mcp and Assistant are refused at grant time and
  at dispatch.
- **Async operations.** `begin_operation`, `start_operation`,
  `complete_operation`/`fail_operation`, `cancel_operation`,
  `operation_status`. States are pending, running, done, failed, cancelled.
  Authorization (live client, exact scope generation, exact grant, armed
  endpoint) is re-checked at begin, at dispatch and at delivery; a revoked
  approval rejects dispatch, and a result tagged with another scope, delivered
  after session stop, revocation or cancellation is rejected and dropped.
  The registry keeps at most 256 records and 16 KiB per result.
- **Queries.** `QueryTrace` (range, after/before anchor, newest; page capped at
  256 rows, row data capped at 64 bytes, `next_after` cursor) and `ProjectInfo`
  (at most 256 resources, bounded strings, live session handles). Both are
  served by host `TraceProvider` and `ProjectInfoProvider`, without desktop
  dependencies, and are tagged with the session generation.
- **Adapters and limits.** `Authenticator` is called by
  `connect_authenticated` for `Mcp`/`Assistant`; without an installed
  authenticator, with bad or oversize (over 4 KiB) credentials, or via plain
  `connect`, the client is denied with `Unauthenticated` and a `ConnectDenied`
  audit entry. Each client has `ClientLimits` (in-flight operations and a
  fixed-window command cap; stricter defaults for external kinds, hard
  ceilings 64 operations and 10000 commands per 10 ms to 60 s window), set only
  by the owner.
- **Hardening after review.**
  - Hook ordering: the service clears `armed`, approvals and affected
    operations before calling the `TxAuthority` hook. Hook calls are wrapped in
    `catch_unwind`; a panic is contained, audited as `HostFault` and reported
    as a host error, never unwinding through the service. A failed `arm` is
    compensated with a `disarm` call, so the host cannot stay half armed.
  - A physical approval must name an endpoint the exact session was opened with,
    including `transmit_capable`; otherwise `InvalidScope`.
  - Audit routing: no-op disarm/stop-all and per-operation lifecycle events
    (begin, dispatch, complete, fail, cancel) go to the routine ring; failures
    and refused or failed cancels go to the rejected ring; repeated identical
    no-op safety commands are counted (`audit_deduped`) instead of recorded.
    Floods therefore cannot evict grant or arm records. Successful connects are
    routine records; explicit disarm and stop-all emit one `ApprovalRevoked`
    per approval dropped.
  - `operation_status` and `cancel_operation` need a live client. Results are
    dropped on revoke, expiry and disconnect.
  - Each client holds at most 16 operation records (it evicts its own finished
    results first, then refuses with `LimitReached`), so a few clients cannot
    exhaust the 256-record registry; 16 clients can still fill it.
  - Authentication runs before project and expiry checks and is limited to 10
    attempts per second service wide (excess attempts are `Unauthenticated`).
  - The command rate cap is a fixed window: a client can burst up to twice its
    cap across a window boundary. The bound is still finite and per client.
  - `HostError` text is for the owner and the log. Adapters must map
    `ServiceError::kind()` and never forward it to an external client.
- **Acceptance fixtures** (`crates/canexus-core/tests/app_service.rs`, virtual
  fixture): equivalent arm from Gui and Cli with equal audit trails, stale
  async results, revocation at dispatch and delivery, disarm and stop-all
  always allowed, plugin/MCP denied, unauthenticated MCP denied, limits,
  approvals listing and no persistence across a restart.

## Desktop and CLI migration (DEV-017 migration increment)

Additive core APIs: `PhysicalStarter::release(session)` (default no-op; called
once per started session after the service removed it and before the typed
session stops, on authorized stop, owner stop and project close) and
`AppService::verify_approval(client, session, permission)` (read-only,
unaudited check used at dispatch time by hosts).

Desktop (`crates/canexus-studio/src/tx_service.rs`, `capture.rs`):

- A desktop `TxAuthority` and `TxGate` live in the service on the capture
  worker thread. Send panel Arm, Vector "Arm TX (real bus)" (all channels,
  all-or-nothing), Disarm and Stop all are translated by the worker into
  `ArmTransmit`, `DisarmTransmit` and `StopAllTx` dispatches of a GUI client.
  The scheduler/`TxHandle` checks remain a second gate. DEV-DEC-016 holds:
  never auto-armed, never persisted; engine fault, bus-off and disconnect
  disarm the engine and revoke the service approvals, and a service disarm or
  revocation disarms the engine and stops sequences. The 24 h GUI lease is
  renewed by the worker; it is a host session lease, not a persisted grant.
- Stop all now also disarms (service semantics). The pre-existing safety flag
  path stays as the fallback and still works when the service rejects every
  other command; the authority tolerates a disarm for an endpoint it never or
  only partly armed.
- Sequences, trigger TX starts and CANopen SDO check the service approval at
  dispatch (`StartGate`, `SdoGate`). SDO uses the operation registry with a
  scope-pinned ticket, so a response after revoke, session change or disarm is
  rejected.
- The Vector driver handle is owned by the service session: the
  `PhysicalStarter` creates it (fail-closed `HardwareRequest::bind` kept),
  `release` closes it on stop. The worker only borrows it and must not hold it
  across a service stop.
- `DesktopTraceProvider` serves bounded pages from the retained Trace history;
  `DesktopProjectInfoProvider` reports project facts published by the project
  UI.
- Test `gui_and_cli_clients_get_equivalent_results_and_audit` shows GUI-kind
  and CLI-kind clients obtain equivalent results and audit (after normalizing
  the connect origin).

CLI: `canexus-cli service demo` connects as `Origin::Cli`, starts a virtual
capture, arms a virtual endpoint through a demo `TxAuthority`, transmits via
the operation registry, queries the trace through a `TraceProvider`, disarms
and shows the refused transmit (`crates/canexus-cli/tests/service_demo.rs`).

Script and macro TX: no script or macro transmit entry points exist in the
repository yet, so nothing was routed; they must use `Origin::Script` /
`Origin::Macro` clients when they appear.

## Completion increment (SDO gate, discovery, dispatcher, panel, runners)

Additive over contract v2; `SERVICE_VERSION` stays 1.

- **SDO gate on the worker's service.** `SdoGate` no longer owns a service. The
  capture worker owns the `AppService` behind a `SharedService`
  (`Arc<Mutex<_>>`, `service_link.rs`) and publishes a `LiveService` (project,
  session, virtual endpoint, weak handle) while a capture runs. A click on
  an NMT or SDO action in the simulation (DEV-DEC-064) connects a GUI client to that service,
  grants `ArmTransmit`, `Transmit` and `DiagnosticRequest` for the session's
  virtual endpoint and arms it; each SDO request is an operation under
  `DiagnosticRequest`. The approvals appear in `active_approvals()`; the
  worker's Stop all and disarm (and the panel's revoke, session stop and
  project close) revoke them, and a late response is rejected
  (`StaleHandle`). Without a running capture, or with a hardware capture, the
  approval fails with a readable reason (the explorer simulates a virtual node
  and never arms a real bus). Calls made for one user action
  wait at most 20 ms for a service the worker is using, then fail explicitly
  with `Unavailable`; display queries never wait, and
  `is_approved` then shows the last known answer while `begin`/`complete` stay
  authoritative. Revoking the SDO approval disarms the endpoint only if this
  approval armed it and no other client holds an approval on it.
- **Hardware discovery as a command.** `Command::DiscoverHardware(project)`
  (id `hardware.discover`, `Permission::Discover`, read-only, routine ring) is
  served by a host `HardwareDiscovery` provider (`Unavailable` without one;
  panics are contained and audited as `HostFault`). The reply is bounded: at
  most `MAX_DISCOVERED_ENDPOINTS` (64) endpoints, text capped at
  `MAX_DISCOVERED_TEXT` (128 bytes), `truncated` set when anything was cut. It
  opens no channel, starts no session and carries no TX capability; a capture
  still needs the exact `StartPhysical` grant. The desktop Vector Discover
  button runs on its existing worker thread as a GUI client of a short-lived
  service (explicit `Discover` grant, `DiscoverHardware`, bounded reply).
  That discovery service is separate from the capture's, so its audit is not
  shown in the Access & Audit panel.
- **Shared dispatcher.** The palette (Ctrl+K) and the buttons both call
  `App::execute_command`; start and stop capture were already one path. New
  palette commands "Arm transmission", "Disarm transmission", "Stop all
  transmission" call the same `SendPanel::set_armed` / `stop_all` as the
  checkbox and button, so the worker translates them into the same
  `ArmTransmit`, `DisarmTransmit` and `StopAllTx` dispatches. Arm from the
  palette is refused for a real bus (it needs the Send panel's explicit
  confirmation); disarm and Stop all are available whenever a capture runs.
  Existing command ids and labels are unchanged. Test
  `palette_and_buttons_reach_the_same_service_with_the_same_audit` compares the
  audit rings of both paths (handle numbers normalized). The plugin host and
  manager were not touched; plugins still cannot dispatch the new command
  (`Context::dispatch` allows only `Discover` and `ReadHealth`).
- **Access & Audit panel** (`access_panel.rs`, `Panel::AccessAudit`), hidden by
  default: absent from the default layout and from the toolbar (so the Tab
  order and accessible names of the default workspace are unchanged); the
  palette command "Show Access & Audit" opens it and only then does a "Hide
  Access & Audit" button appear. It lists active approvals (client kind and
  handle, permission, endpoint, session generation, age, armed) with a Revoke
  button each (revoking an arm approval also ends that client's dependent
  transmit approvals on the endpoint), the client limits, the newest 32 records
  of the control, routine and rejected rings with the overwritten and
  de-duplicated counters, and a paged trace query (newest rows, next page) and
  project query through `QueryTrace` and `ProjectInfo`. The UI thread only
  enqueues bounded requests (queue of 16) and reads an immutable snapshot; the
  capture worker executes revokes and queries, and publishes the snapshot
  every 250 ms only while the panel is drawn. Variable-length lists are in
  `ui.scope`. New core read-only owner views: `audit_tail(ring, max)`,
  `client_summaries()` and the public `AuditRing`.
- **Script and macro entry points.** No script, Python or macro runner with
  transmit or capture capability exists in the repository (a search of all
  crates and the desktop found none; the Send panel sequence runner is a
  built-in TX engine already gated through `StartGate`). Nothing was invented.
  Future runners must follow this contract:
  1. Connect through `AppService::connect` with `Origin::Script` or
     `Origin::Macro`; never reuse a GUI or CLI client and never choose the
     origin from a payload.
  2. Defaults (tested): no grants, the same limits as GUI/CLI
     (`ClientLimits::for_origin`: 8 operations in flight, 200 commands per
     second), no authentication step (not an external kind), `may_hold_active_approval`
     true. Capture start, query and every active operation need exact grants
     that the owner (a user confirmation in the entry point) adds per session
     and endpoint (DEV-DEC-016, DEV-DEC-021); there is no project-level
     pre-approval and nothing is inherited from the starting GUI or CLI.
  3. Transmit, arm and diagnostic work goes through `ArmTransmit` and
     `begin_operation` with `Transmit` / `DiagnosticRequest`; results are
     delivered under the scope the operation started in. Stop all and disarm
     are always available to the runner and the runner must call them when its
     script ends, fails or is cancelled.
  4. Python tests run in isolated per-script-session worker processes; the
     worker process gets no raw session, input or driver handle, and the
     owner-side adapter, not the worker, holds the `AppService` client and
     maps `ServiceError::kind()` (never `HostError` text) to the script.
  5. Hardware arming from a script needs the same per-channel confirmation as
     the GUI (DEV-DEC-016); the adapter must refuse without it.
  The defaults are covered by the core test
  `script_and_macro_clients_have_the_documented_defaults`.

## Known gaps (independent review)

- No MCP transport exists (DEV-018): `Authenticator` is only the contract
  hook, and MCP/assistant clients are refused or read-oriented by design.
- Real-bus behavior is not verified: everything here is tested with virtual
  captures, fake adapters and the mock driver. Owner hardware verification of
  arm, disarm, Stop all and revocation on a real Vector adapter is outstanding.
- Per-start checks use the read-only `verify_approval` and are not audited.
- No script or macro runner exists, so those entry points are a documented
  contract with core tests only; nothing is routed. Plugins receive no active
  permissions and no discovery; the plugin host/manager (PR #272) was not
  touched.
- The service is in-process and synchronous. The async operation registry has
  no worker pool: the host runs workers and delivers results. Rate limiting is
  per client, not global. The SDO gate and the Access & Audit panel share the
  worker's service through a mutex; a long worker operation (a stop that drains
  for the grace period) makes the SDO gate fail with `Unavailable` and delays
  panel actions until the worker's next pass.
- Hardware discovery is audited only in its own short-lived service (the Access
  & Audit panel shows the capture's service); its result is not cached.
- Audit is volatile and in-process; the rejected ring can still lose old
  rejected entries under a flood (counted, not hidden). Nothing persists.
- The ProjectInfo facts are still a process-global published by the project UI.
- The trace query reads the retained in-memory history only; it does not page
  the spilled disk history.
- Expired clients are purged lazily on `connect`; dispatch already denies them.
- No Windows UI Automation run of the new panel was possible in this
  environment (it is hidden by default; the default panel set and accessible
  names are unchanged and checked by the X11 workflow on Linux).

## Remaining DEV-017 acceptance

Backlog definition: versioned app-service/capability contracts and unified
authorization with virtual fixture and stale-handle tests. Met in code and
tests: contract v1/v2, deny-by-default grants, generation-scoped stale-handle
rejection, TX authority, SDO, discovery, sequences, trigger TX and Stop all
through one service, plus a GUI surface for approvals, audit and queries.
Still outside this task and not claimed: DEV-018 (MCP stdio transport and
authentication), DEV-019 and DEV-020 (AI project and dashboard edits), DEV-021,
a real script or macro runner (documented contract only), and owner real-bus
verification. No full requirement is marked Verified.


## Endpoint and operation-result fencing (2026-12-12)

The accepted DEV-DEC-027 / REQ-TX-020 supersedes the manual TX arming
clauses in the historical increments above. Measurement Start establishes
ordinary trusted application TX readiness for opened transmit-capable
endpoints, without sending or granting protected operations. Exact client,
session and endpoint authorization, fault/stop fences and the external
client restrictions in DEV-DEC-021 remain mandatory.

This narrow hardening increment leaves the existing service and scheduler
architecture unchanged:

- Physical CAN captures reject all virtual active-operation permissions
  before inserting grants; the exact opened physical endpoint remains the
  only physical target. Synthetic Ethernet remains capture-only.
- Stopping a session clears retained result payloads of all operations
  scoped to that generation (including completed read operations). Terminal
  status remains inspectable by the live owning client; operations of
  another live session are unaffected.

Regression fixtures in `crates/canexus-core/tests/app_service.rs`:
`physical_session_rejects_all_virtual_active_permissions` and
`session_stop_drops_completed_read_results_without_affecting_other_sessions`.
These are additions to the DEV-017 authorization evidence, not full
REQ-TX-020, REQ-NET-014 or REQ-SCR-030 acceptance. Local Rust verification is
unavailable; exact-revision CI and review are pending.

Broader migration remains coordinated with DEV-012 (measurement readiness
and owner-scoped TX), DEV-033 (transport-neutral capabilities and identity),
DEV-039 (protected diagnostics) and DEV-042 (isolated script-session
adapters). No new public contract, MCP operation or permission class is
introduced; no requirement status is promoted.

### Readiness-owner and stale safety-command follow-up

- An expired readiness owner fences every dependent active operation even
  before the worker sweeps its clients. Read-only result status retains
  metadata but suppresses unauthorized payloads.
- Revoking the readiness owner's arm grant cancels all clients' pending and
  running active operations on the affected endpoint and drops their stored
  results. Other clients' independent grants are not expanded or inherited;
  a later authorized readiness transition cannot resurrect old operation IDs.
- A stale generation's disarm remains a successful idempotent no-op, without
  notifying the host hook for an endpoint that may have been reopened. Live
  disarm and project Stop all retain their unconditional safety behavior.

New regression tests: `expired_readiness_owner_fences_other_client_before_sweep`
(Core unit test with deterministic expiry),
`readiness_owner_revocation_fences_other_clients_across_rearm`, and
`stale_disarm_does_not_notify_reopened_endpoint` (service fixtures).
No new user-visible arm action, capability, permission class or external
operation is introduced. Exact-revision CI and review remain required.

### Windows mock capture publication regression

PR revision `262ff2c` passed Linux workspace CI, project-state on both
platforms, Script engine and Native SDK, but Windows mock ABI capture
failed in `two_channels_round_trip_with_measurement_readiness` with
"timed out waiting for an echo on each channel" ([job 150806304331](https://github.com/JannisRln/CANexus-Studio/actions/runs/49028397901/job/150806304331)).
The inspected worker scheduled publication from driver health progress;
relay and main-session flush timers can deliver after that deadline has
already drained an empty queue. With no subsequent driver progress the
late batch could remain unpublished. The existing hardware status tick
now also observes pending main subscription deliveries and schedules the
same bounded publication deadline without resetting an existing deadline.
This changes no TX grant, queue capacity, timeout or test acceptance gate.
The deterministic `late_relay_delivery_reschedules_publication_without_driver_progress`
fixture covers the empty initial publication, late batch, unchanged
existing deadline and idle queue after consumption. The actual Windows
mock test must pass again on the current revision; causal diagnosis is
source-based and has not been reproduced locally.
