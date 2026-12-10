# DEV-017 / DEV-026 plugin integration review and remaining gates

Status: partial implementation, not accepted or Done. This integration
candidate extends #342 at 086118e8, without modifying that active branch.
The baseline main examined was de2bab66 (#340 merged). The combined #344
snapshot 670f8335 used older #342 e029a491 and failed workspace formatting
on Windows/Linux and the Linux Wayland AT-SPI floating-panel check. Do not
merge or freeze the SDK on that evidence.

## Review corrections

- Generic Host::open now routes through open_measurement when the service
  declares a bound measurement, rather than silently opening a project-wide
  runtime. An unavailable or stale binding fails closed.
- The legacy desktop LiveService connection also binds the service client
  to the exact generation. Stop removes it before provider teardown.
- AppService rejects capture-control grants to project-scoped plugin clients
  as well as measurement-bound clients. Exact read grants and DEV-DEC-021/027
  emergency TX safety operations are unchanged.

These are internal Rust contract changes, not a C-ABI change. Unbound
project-scoped, explicitly authorized read-only clients still work, including
the existing multi-session fixtures. A trusted in-process native binary is
not sandboxed. Package approval is not permission or runtime qualification.

## Traceability and acceptance

| Requirement | Implementation / test | Evidence / status |
|---|---|---|
| REQ-PLG-001/002/003 | #342 common metadata and collision tests; existing typed Rust and experimental C-ABI contracts | Partial; all provider kinds and external ABI migration gates outstanding |
| REQ-PLG-004/007, REQ-CMD-001/006 | plugin_host.rs, app_service.rs, service_link.rs; generic_open_inherits_the_service_measurement_and_retires_on_stop, project_scoped_plugin_cannot_get_capture_control_grants, plugin_worker_binding_uses_the_capture_service_and_fences_stop | New exact-head CI required; partial |
| REQ-PLG-005/006 | Existing portable requirements, trust pins, missing provider placeholders, #340 read-only integrity check | Partial; dependency graph and recovery for all provider kinds outstanding |
| REQ-PLG-008/009/010/011 | Existing experimental native fixture and SDK docs | No isolation or SDK freeze; DEV-033 synthetic Ethernet qualification required |
| REQ-PLG-012/013/014, ADR-012/013/014 | #342 host-rendered widgets and stable portable references; #344 combined detached-window regression | Partial; actual native cross-window interactions, state recovery and multiple active plugins not accepted |
| REQ-TX-020, DEV-DEC-021/027 | Existing command authorization remains separate from measurement readiness | Plugin corrections do not implement shared TX readiness or grant protected operations |

## Integration ownership and proposed handoff

The integration candidate is not a second registry or runtime. The current
Rust protocol registry, functional host, package catalog and AppService
remain in place until their production callers are reconciled. Preserve
typed CAN hot paths and independent bounded subscribers.

- Runtime: DEV-017 central service ownership, exact-generation activation,
  bounded callbacks, dependency-ordered prepare/start and reverse teardown,
  failure rollback, multiple independent native instances; no raw hardware
  or scheduler handles exposed to plugins. Do not create a second service.
- Protocol migration: reuse actual CANopen, ISO-TP, J1939 and XCP factories;
  migrate transport, HAL and format owners and CLI discovery, not parallel
  implementations of protocol engines.
- Widget integration: reconcile #342/#352 with #343/#344 and #345/#346/#347
  and IG #348-351. Only the joint integration owner should resolve main.rs
  and project_pages.rs. Preserve stable instance identities, independent
  view state and a single project-wide service; restoration executes nothing.
- Package/dependencies: use the existing bounded manifest/catalog/trust
  machinery. Proposed next increment: validate a bounded deterministic
  dependency DAG before activation; report missing, version-incompatible,
  duplicate and cyclic dependencies, never automatically approve a dependency.
  Portable project settings contain logical IDs and versions, not machine
  package paths, consent or live handles.
- SDK: continue separate typed Rust and versioned C contracts, with explicit
  ownership, size/version compatibility, callbacks and teardown rules; no
  toolkit types across the ABI. Qualify separately built examples on Windows
  and Linux, including negative ABI cases and synthetic Ethernet (DEV-033),
  before making any stable SDK claim. Isolation policy remains an open gate.

The above handoffs are proposed implementation ordering, not new accepted
requirements. Update shared BACKLOG/STATUS/ARCHITECTURE-COVERAGE only after
integration and verified evidence, preserving concurrent edits.

## Validation request

Local checkout, cargo/rustfmt and native desktop execution are unavailable.
This task explicitly opts in to full desktop CI because it changes the
measurement/plugin service binding. Verify the exact candidate revision
on both operating systems (format, Clippy, build, all-target tests, native
packaging/smoke/accessibility), independent review, then real native
interaction and hardware acceptance as applicable. A green CI result is not
manual native acceptance. No task or requirement status is promoted.

CI routing: #352 targets main for the existing pull_request workflows.
It is a combined validation candidate, not an instruction to merge both
#342 and #352. Reconcile this candidate with #344 after exact-head checks;
never replace newer GUI work or reuse stale CI evidence.
