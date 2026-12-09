# Standalone ISO-TP protocol plugin

Branch: `feat/isotp-protocol-plugin`. In progress; no requirement status is promoted.

## Design

`org.canexus.isotp` uses the existing internal `ProtocolPlugin` contract
(version 1), with CAN observation input and request-planning capability.
It is a trusted built-in factory, not a dynamically loaded native plugin.
The virtual application transport explicitly registers it and opens independent
handles. A live host must additionally fence source, logical channel,
observation direction, capture epoch and transfer.
Passive monitoring is reusable; active RX/TX instances are single-transfer.

The complete ISO-TP implementation lives in `crates/canexus-plugin-isotp`.
For ISO-TP, the Core supplies typed CAN frames and the generic protocol registry;
it neither depends on nor re-exports the ISO-TP crate. The desktop depends
on the plugin and UDS continues to consume complete transport messages.
The passive reassembler, confirmed sender and active receiver support
owned or borrowed storage through the same implementations.
The original borrowed API names remain available as type aliases.
The plugin owns a bounded buffer (up to 1 MiB per instance), allocated at
creation; TX takes ownership of an already allocated boxed payload.
The owner also bounds concurrent instances through Registry. No per-frame
heap allocation or additional complete-message copy is introduced.
Completed data borrows the instance until the next mutable operation.

The host provides monotonic scheduler time, capture loss and epoch
notifications. A capture gap discards partial passive state and cancels
active transfers. The host must withdraw outstanding queued frames,
fence confirmations by handle and epoch, and close old instances.
Passive timeouts are owner-driven via reset/cancel. Active deadlines
are evaluated by observation and poll. The plugin cannot open a device,
authorize TX or send a frame; proposals are submitted only by the owner
through the existing service and scheduler authorization gates.
DEV-DEC-021 remains unchanged.

## Requirement traceability

| Requirement | Implementation | Evidence planned | Status |
| --- | --- | --- | --- |
| REQ-DIAG-001 | Standalone passive/active factory; explicit CAN IDs, addressing and FC settings | Registry round trip, FD/prefix and capacity tests; existing ISO-TP codec/transfer regression tests | Partial, pending CI |
| REQ-DIAG-004 | Borrowed complete payload and typed PCI/transfer outcomes | Passive and active registry fixtures | Partial; existing virtual UDS history migrated, no general Trace/Inspector binding |
| REQ-DIAG-006 | Proposal/confirmation boundary, cancellation and no hardware handles | Duplicate proposal, wrong confirmation, gap and timeout tests | Partial; central live authorization binding not added |
| REQ-PLG-001/002/010 | Existing internal versioned registry and immutable manifest | Discovery, disable and stale-handle tests | Partial; no public SDK or external ABI |

All four ISO-TP suites (codec/reassembly, active receive, active transmit,
registry), the migrated UDS/ISO-TP loop regression suite and the new
registered virtual transport tests now live in
`crates/canexus-plugin-isotp/tests/`. They are workspace all-target tests.
Run them independently with `cargo test --locked -p canexus-plugin-isotp`.
The existing project-state workspace guard now checks the manifest and lockfile
dependency direction, migrated files and absence of ISO-TP modules in Core.
Local Rust tooling and repository clone access were unavailable in this
session. Exact-head Windows/Linux workspace formatting, Clippy, build
and tests must be confirmed before merge. Existing borrowed ISO-TP API names
remain available in the new crate;
imports move from `canexus_core::can::isotp` to `canexus_plugin_isotp`.
The virtual desktop diagnostic path uses the new crate's registered
`virtual_link::Link` transport. Each message opens isolated TX/RX plugin
handles and drives the existing state machines via typed observations and
confirmed proposals. Frame and validated First Frame callbacks preserve the
existing UDS history and P2/P2* timing without a PCI parser in the desktop.
The virtual path owns one message copy at transfer setup, not per CAN frame.
Live desktop/CLI integration, persisted plugin
configuration, multi-channel orchestration, real adapter qualification
and a public SDK are separate follow-ups. The workspace lockfile and desktop
manifest reference the new internal crate; no third-party dependency is added.
No GUI layout or rendering changes are included. Shared STATUS/BACKLOG updates are deferred until
integration to avoid overwriting concurrent development.
