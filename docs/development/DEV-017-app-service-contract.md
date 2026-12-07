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

## Known gaps (independent review)

- The device open still runs in the desktop worker after the service start,
  not inside the service, but it is now bound to the authorization: the start
  hook (`VectorStarter`) binds the hardware request 1:1 to the authorized
  endpoints (`HardwareRequest::bind`, fail closed before any session exists)
  and `start_hardware` accepts only the resulting `AuthorizedHardware`, so a
  different channel or a transmit-capable open under a listen-only grant is
  refused before any driver load or worker spawn. The service itself still
  does not own the driver handle. Hardware discovery and TX arming are not
  service commands.
- Audit is volatile and in-process; the rejected ring can still lose old
  rejected entries under a flood (counted, not hidden).
- Expired clients are purged lazily on `connect`; dispatch already denies them.

## Remaining DEV-017 acceptance

Agree the broader command-permission decision (including inspectable, exact
active-operation approvals), implement bounded Trace/project query services
and async operation handles, and migrate remaining GUI/script/plugin/macro
commands and active TX/diagnostic/calibration entry points to the shared
boundary without replacing existing scheduler checks. Demonstrate equivalent
actions from actual independent entry points, stale async results and revocation
at dispatch; add external adapter authentication and resource limits before
MCP. DEV-018..021 remain separate and no full requirement is marked Verified.
