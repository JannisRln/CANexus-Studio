# DEV-017 — Application service and authorization foundation

Status: In Progress, branch `feat/DEV-017-app-service-contract`.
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

Desktop (`examples/craft-desktop/src/tx_service.rs`, `capture.rs`):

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

## Known gaps (independent review)

- `QueryTrace` has a provider and a CLI demo but no GUI surface; the
  ProjectInfo facts are a process-global published by the project UI.
- The SDO gate keeps its own internal service and session; it is not the
  capture worker's service, so its approvals are not listed with the worker's
  and the capture worker's Stop all does not revoke the CANopen explorer's
  virtual SDO approval (its own disarm/revoke does).
- Per-start checks use the read-only `verify_approval` and are not audited.
- Scripts and macros have no transmit entry points yet; plugins receive no
  active permissions. The plugin manager and host were not touched.
- Hardware discovery is not a service command.
- No MCP transport exists; `Authenticator` is only the contract hook. The
  async registry has no worker pool: the host runs workers and delivers
  results. Rate limiting is per client, not global.
- Audit is volatile and in-process; the rejected ring can still lose old
  rejected entries under a flood (counted, not hidden).
- Expired clients are purged lazily on `connect`; dispatch already denies them.

## Remaining DEV-017 acceptance

Done in this increment: desktop Arm/Disarm/Stop all, sequences, trigger TX and
SDO through the service, service-owned driver handle, desktop providers and a
CLI entry point. Still open: script, macro and plugin entry points; a GUI
surface for trace and project queries; unifying the SDO gate with the worker's
service; DEV-018..021 remain separate and no full requirement is marked
Verified. Real-bus behavior is not verified here (mock driver only).
