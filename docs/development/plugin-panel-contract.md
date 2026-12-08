# Experimental host-rendered panel contract

In progress in stacked PR #260. DEV-026 is still planned; this is a
headless foundation for REQ-PLG-012/013/014 and REQ-CMD-001/006,
not native docking acceptance or a stable public SDK.

An explicitly selected live Kind::Panel plugin can contribute panel types
through its existing bounded command named panel.describe. The action
declares zero request bytes and a nonzero bounded reply. The reply is
UTF-8 JSON with schema_version=1:

```json
{"schema_version":1,"panels":[
  {"id":"counter","title":"Native counter","state_version":1,"controls":[
    {"kind":"text","id":"heading","text":"Shared plugin counter"},
    {"kind":"button","id":"increment","label":"Add three","action":"add","request":[3]},
    {"kind":"readout","id":"value","label":"Value","action":"read","request":[]}
  ]}
]}
```

The host validates the complete response, rejects unknown fields,
incompatible schema, duplicate panel/control identities, invalid IDs,
unbounded text, and undeclared action IDs. A control cannot invoke
panel.describe recursively. Each action must accept the fixed request
and have a bounded reply. The host renders text/buttons/readouts; a
readout is explicitly requested, not an automatic refresh or query loop,
and requires UTF-8 reply without control characters. Buttons return
bounded opaque reply bytes. No widget toolkit or raw pointer crosses
the ABI, no new native symbol is required. Native ABI 1 and 2 can
supply panel commands using the same metadata/authorization handshake.
No implicit load or grant. Calls are synchronous owner-worker calls;
the GUI must not invoke foreign code on the event loop.

## Ownership and lifecycle

A Workspace is tied to one runtime project identity. Each stable local
view ID stores plugin ID, panel type ID, view-state schema version,
opaque view-state bytes, desired placement, and visibility. Binding
requires an explicitly queried compatible Catalog from an exact live
instance of the same project; no automatic instance selection or open.
A catalog is unforgeable through the public safe API and cannot be
persisted or shared across projects. View state and runtime state are
separate. Two views can share one runtime and retain independent state.

Recreate (dock/float/recreate), hide (close), rebind and reload fence
old rendering tokens. A stale token cannot dispatch an action or change
state. Close/reopen does not close or restart the plugin instance or
change its capture subscriptions. Runtime close, expiry or project
close is detected by prune or the next invocation; only the view
binding disappears. Rendering can show a placeholder with reason.
The persisted panel ID/state remains. A disabled or missing plugin
is not started during restore. Rebinding requires the same stable IDs
and state schema; incompatible state is retained until explicit reset.
No implicit state migration. All controls use Host::invoke_command;
ordinary runtime capabilities and live service grants still apply.
The owner drives lifecycle transitions; plugin-side lifecycle
notifications and actual egui/Craft window lifecycle are future work.

## Limits and persistence

A schema is bounded by the 64 KiB command ceiling; at most 8 panel
types, 32 controls per panel, 4 KiB command request and reply per control,
32 view records per workspace, 4 KiB opaque state per view, and 640 KiB
encoded local snapshot. All IDs use package portable ID rules. Snapshot
schema 1 is strict JSON, sorted by stable view ID, includes no runtime
handles or executable descriptors, no paths, approvals or grants.
Decode is transactional and restores visible placeholders, not plugins.
The owner supplies protected local storage outside the ECU checkout.
Atomic persistence and the desktop adapter are not implemented here.

## Evidence

Core tests exercise independent views, shared runtime, stale actions,
live service grant/revocation, missing/incompatible state restore,
cross-project isolation, invalid schemas, snapshot limits and project
closure. An independently rustc-built native ABI-1 library contributes
a counter panel, executes commands over the real runtime bridge and
survives simulated float/redock, hide/show, snapshot and rebind; trust
revocation fences subsequent native commands. No actual OS window,
accessibility, keyboard, automatic repaint or crash-isolation claim.
Windows/Linux exact-head CI is required; REQ-NET-014 remains the public
SDK freeze gate. XCP/CANopen and the concurrent GUI/TX PRs are untouched.
