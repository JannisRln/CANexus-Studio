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
