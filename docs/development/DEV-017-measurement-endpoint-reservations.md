# DEV-017 — Exclusive physical measurement endpoint reservations

Status: implementation increment, not verified or integrated. Owner: measurement
runtime session. Based on main `de2bab66bbd97f2825fbbd94330a343874074ad3`.

## Existing contracts and decision

ADR-008 recommends shared physical acquisition; ADR-011 and DEV-028 already
provide generation-fenced typed capture sessions, shared batches and bounded
delivery. ADR-013 keeps measurement state outside widgets; ADR-014 separates
portable configuration from local mappings. REQ-TX-020 changes readiness, not
physical resource identity or the need for explicit authorization.

The existing application service checked full endpoint equality (including the
transmit-capable flag) inside a selection and did not check overlapping active
physical sessions before calling the backend. A different opening mode does not
make a second physical resource. Use the existing service-owned session endpoint
registry as the reservation ledger rather than creating a second lifecycle or
capture pipeline.

Within one AppService, the exclusive mutable dispatch call checks the complete
selection before any backend hook and records ownership only after successful
provider initialization. The resource key is the backend's device, channel and
controller identity; the opening mode is excluded. Permission checks still use
the exact endpoint including opening mode. Duplicate selections return
`InvalidSources`; active conflicts return the audited `ResourceBusy` category.
A conflicting multi-endpoint request opens none of its endpoints. Stop and
project close release the existing reservation through the existing stop path.
A failed start registers no ownership. Different endpoints remain independent.

This does not establish process-wide exclusion across separate AppService
instances or backend aliases, nor cross-process exclusion. HAL drivers must
still enforce ownership and clean up partially opened devices on failure.
A backend release hook is assumed to honor its existing no-failure contract.
The change does not add TX readiness, authorize replay, or alter job scheduling.

## Traceability and regression evidence

| Requirement / direction | Implementation and authored test | Evidence status |
| --- | --- | --- |
| REQ-HAL-006 (Proposed), exclusive configuration | PhysicalSelection and service admission; `physical_selection_rejects_the_same_resource_in_different_opening_modes` | Tests authored; execution pending |
| REQ-HAL-006, ADR-008 | `physical_reservations_are_exclusive_across_projects_and_reusable_after_stop` — same-project and cross-project conflict, mixed selection, no backend invocation, independent start, stop, close, restart and audit | Tests authored; execution pending |
| REQ-HAL-001 (Proposed), failure handling | Extend `physical_start_failure_is_a_provider_failure_and_leaves_no_session` with retry | Test authored; execution pending |
| REQ-TX-020 (Accepted) | Exact grant checks unchanged; no additional transmission paths | Readiness integration and regression acceptance remain open |

No requirement or backlog status is promoted. This session cannot clone the
repository or run a local Rust toolchain. Exact-head workspace CI, native
hardware acceptance, concurrency review and integration with parallel changes
remain required.

## Coordination and remaining scope

PRs #342 and #352 own application-service/plugin lifecycle changes. Preserve
their measurement binding and capture authorization fences when integrating this
increment. #346 owns the configuration widget; #349 and #351 own generator
configuration and UI. The TX readiness and scheduler owners must retain the
existing authorization checks and use one service-owned physical session.
The new error category is a Rust control-plane contract addition; downstream
exhaustive matches must be reviewed before integration.

The complete measurement model, resource/capability preflight, service-owned
driver handles, transactional multi-backend initialization, plugin lifecycle,
replay and logging orchestration, unified health, TX readiness, modular
measurement storage and end-to-end performance evidence remain open. No new
executable graph schema is introduced while ADR-014 leaves non-page schemas
open. Use existing subscriptions for view consumers; do not make widgets
executable acquisition nodes.
