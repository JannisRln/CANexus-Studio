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

## Network Explorer UX and device assignment (owner request)

- Simulation NMT has explicit single-node or broadcast selection, command
  dropdown and separate broadcast confirmation. One COB-ID 0 frame is routed
  to virtual devices. The service transmit grant is checked on dispatch;
  heartbeat evidence remains independent from the requested state.
- Device setup stores up to 16 unique (zero-based logical channel, Node-ID)
  EDS/DCF bindings per Network Explorer widget in the existing project
  workspace configuration. Portable paths only, resolved and opened via
  the project containment API on a background import worker. Saving is the
  existing explicit workspace save; device file contents and TX permissions
  are not serialized. Selecting a saved binding loads one description on
  demand; there is no automatic active command on project open.
- In the live view, load an assigned device, choose an OD object by name or
  address, and use the exact assigned node for an SDO read or typed write.
  Project mode rejects a route mismatch and invalid/missing descriptions.
  The PDO inspector locks to the loaded assignment's logical channel.
  The existing physical SDO admission, scalar bounds, explicit write consent,
  fresh heartbeat and final hardware/subscriber evidence remain unchanged.
- Tests: unauthorized broadcast, single-node independence, portable path
  validation and unique routes, async project-bound description load, mismatch
  and failed load fencing, serialization without local paths or grants.

Scope limits: physical NMT still needs an authorized capture-worker command
and confirmed dispatch evidence; do not route it through a generic raw send
as a shortcut. Physical SDO remains one operation per single-channel capture;
write acknowledgement is not readback or persistence. Project device
assignments are currently per Network Explorer widget, not a global network
inventory. One imported description is active at a time; missing bindings
are retained for repair. No full requirement status promoted. Shared
project_pages.rs has a narrow configuration change; #317/#318 also modify
that file, so integrate with explicit review and without replacing their work.

## Selection-driven NMT toolbar (owner clarification)

Replace the previous command dropdown and separate target toggle with a fixed
NMT toolbar above the scrollable network view. Select a channel heading for
broadcast (node-ID 0); select a node row for a single-node destination. Clicking
the selected node again selects its channel only. With no channel selected,
commands remain disabled. Five labeled vector icons distinguish Start, Stop,
Pre-operational (sliders), Reset Node (circular arrow) and Reset Communication
(opposing arrows). Broadcast requires confirmation of the exact command and
channel; confirmation is discarded on scope change, reset or authorization loss.
The virtual network dispatches through the existing service gate. Physical
network selection and toolbar are visible but dispatch disabled pending a
capture-owned physical NMT implementation; independent passive monitor widgets
remain read-only. Add selection regression and repair malformed binding source
reported by CI. Do not mark requirements complete before verification.

NMT controls additionally require the host's running measurement flag. Stop or
stopping state disables the complete command toolbar and cancels pending
broadcast confirmation even with a valid selection and previously granted
permission. The simulation also releases the stale service binding while
stopped. Changing explorer tabs cancels pending NMT confirmation. A regression
test covers stopped measurement, restart, permission loss and missing target.
