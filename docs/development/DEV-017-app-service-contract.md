# DEV-017 — Application service and authorization foundation

Status: In Progress, branch `feat/DEV-017-app-service-contract`.
Base: `00f8b022`. DEV-007 and DEV-028 are done. The broader command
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
- Only built-in virtual CAN and explicitly enabled synthetic Ethernet capture
  are exposed. No physical transmission, physical active read, file edit,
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
  Physical capture and CLI file recording remain existing separate paths.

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
those exact corrections. Local Git
checkout and Rust toolchain are unavailable in this chat; no local fmt,
Clippy, build or test run is claimed. Exact-head workspace CI on Windows/Linux
is required before integration; main must be verified separately.

## Remaining DEV-017 acceptance

Agree the broader command-permission decision (including inspectable, exact
active-operation approvals), implement bounded Trace/project query services
and async operation handles, and migrate remaining GUI/script/plugin/macro
commands and active TX/diagnostic/calibration entry points to the shared
boundary without replacing existing scheduler checks. Demonstrate equivalent
actions from actual independent entry points, stale async results and revocation
at dispatch; add external adapter authentication and resource limits before
MCP. DEV-018..021 remain separate and no full requirement is marked Verified.
