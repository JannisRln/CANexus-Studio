# CANopen protocol plugin migration

Status: In Progress. Owner-directed extraction, branch
`feat/canopen-protocol-plugin`, based on `a1aa68cc`.

Move the complete CANopen CC protocol engine, EDS/DCF parser, dictionary,
PDO codec, virtual nodes, SDO clients, block transfer engines, scheduler
bridge, and protocol factory into `canexus-plugin-canopen`. The plugin
depends on the existing generic Core types and scheduler; the Core must
not depend on the plugin. Retain the original module hierarchy and behavior,
including permissions, loss fences and bounded storage. Do not retain a
duplicate engine or a Core compatibility implementation. Migrate the
original integration tests and fixture; desktop, CLI and bench consumers
depend on the new crate. Preserve the existing manifest ID and internal
contract revision. No external ABI or permission boundary is claimed.

Requirements: REQ-CORE-001/002/003/004, REQ-PLG-001/002/004,
REQ-OPEN-001..009. The extraction does not promote requirement status.
The host owns the adapter, capture and authorization, and renders native
widgets. Public SDK widgets, dynamic loading and project-wide activation
are separate integration gates. Exact-head workspace, native desktop and
CANopen bench probe CI required. Local Rust tooling and clone network
unavailable.

Coordination: #303 touches the desktop capture path and protocol registry;
#168 touches the hardware manifest and Cargo.lock. Reconcile against current
main before integration, do not overwrite concurrent changes.

## Monitor functionality in this branch

| Requirement | Implementation | Evidence to verify |
| --- | --- | --- |
| REQ-PLG-001/002, REQ-CORE-001 | One standalone protocol crate, preserved manifest ID and typed factory; migrated protocol tests and consumers | Workspace dependency-direction regression; original registry lifecycle tests in plugin |
| REQ-OPEN-001/002/007 | Existing heartbeat/EMCY and SDO status remain; bounded SDO reconstruction/preview now plugin-owned | Original core and desktop regression fixtures |
| REQ-OPEN-003/004/007 | Store latest original observation for each of the eight standard PDO slots per node; explicit imported mapping in the Network Explorer, names, values, direction, sequence and timestamp | Two new PDO tests plus extended EDS integration fixture; malformed/custom routes rejected |
| REQ-OPEN-006/007 | Widget-local Node-ID and presence filters and ascending/descending node order | New filter regression; native multi-widget interaction acceptance still required |

No additional hardware connection or TX path. Per-node PDO slots use bounded
storage allocated during channel setup; no per-frame heap allocation. One
snapshot per 100 ms as before; mapping compilation only on explicit apply.
The last retained observation may be local TX and is identified as such.
After capture uncertainty, the inspector marks retained interpretation as
potentially stale; it does not claim that EDS defaults are live device values.
Changing source/route, starting a new capture or importing another description
requires an explicit new mapping application. The inspector currently belongs
to the Network Explorer, not every separate Monitor widget. Filtering is
transient per UI widget, not yet portable project configuration.

Remaining: custom COB-IDs, multiple device-description bindings and common
signal-provider integration, virtual/replay inputs, bounded EMCY/SDO history,
portable filters and native widget-provider registration. The static plugin
factory is available through the internal registry; production activation,
public SDK/dynamic loading and plugin-owned native widget lifecycle are not
complete. Active repeated/multi-channel SDO, commissioning, physical ECU
validation and performance qualification remain separate gates. No full
requirement status promoted.
