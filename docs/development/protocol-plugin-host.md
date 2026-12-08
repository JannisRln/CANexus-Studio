# Internal protocol plugin host — DEV-017 / DEV-033 extension proof

Status: in progress on `feat/protocol-plugin-host`. Not a public SDK or
acceptance of the external plugin system. No requirement status promoted.

## Scope and implementation decision

The existing capture provider registry and application dispatcher are distinct
from protocol state. This increment adds a bounded, owner-side, statically
linked protocol registry with stable IDs, version compatibility checks,
enable/disable, typed factory configuration and state, non-reused handles,
and explicit close. State is boxed once per instance, not per event.
A project owner can create a registry and borrow a typed instance for a batch;
no hot-path change, dependency, OS device access, UI type or TX permission
is introduced. Registration is generic, not a closed enum of protocol names.
The independent test plugin proves a new compiled implementation can register
without editing the host. This is not a security sandbox: trusted Rust code
may bypass conventions, and no dynamic loading is provided.

The built-in CANopen adapter constructs the existing passive network monitor
per source/channel/epoch. It retains typed observations and capture loss.
The XCP adapter constructs an independent transport-neutral CTO state machine;
it does not implement route reservation, transport lifecycle or actual TX.
Tests exercise real protocol logic, including a virtual ECU read, rather than
mocking the implementations. No files belonging to XCP/CANopen PRs #225,
#239 or #240 are changed. Their transport owners remain authoritative.

## Traceability (partial)

| Requirement | Evidence in this increment | Remaining |
|---|---|---|
| REQ-PLG-001/002/005/010 | Internal manifest, revision rejection, discovery, missing/disabled and duplicate rejection, independent factory test | Public SDK, manifest files, dynamic ABI and external compatibility |
| REQ-NET-005/009/010 | Typed protocol instances, explicit input contract, no injected device/scheduler, disable lifecycle | Actual host subscription/command wiring, protocol inspectors and disabled-module GUI/CLI acceptance |
| REQ-XCP-007/008 | Independent XCP CTO instances; virtual CONNECT/read | Production ECU/artifact binding, calibration owner, XCP CAN lifecycle/routing, DAQ, Ethernet, GUI |
| REQ-OPEN-006/007/008 | Independent source/channel-scoped passive monitors with loss evidence | SDO/PDO/EDS/NMT management integration, permissions, GUI |

## Integration boundaries and open gates

- Public SDK stabilization is blocked by accepted REQ-NET-014 (DEV-033).
  Do not freeze the Rust traits or export Rust trait objects across a DLL/SO
  boundary. Native loading, ABI and trust/discovery policy remain open.
- No plugin grants itself authority. Active XCP reads and writes and CANopen
  SDO/NMT require exact live project/session/target/payload permission and
  scheduler authorization via DEV-017/DEV-012. Stop/drain before dropping
  protocol state; this registry cannot itself cancel transport operations.
- The XCP packet interface can serve CAN and future Ethernet framing without
  changing the XCP state machine. No XCP-on-Ethernet transport is implemented.
- CANopen CC needs CAN. CANopen FD is a separate profile. No implicit
  interpretation of every CAN channel is allowed.
- Future protocol hosts must bind registered instance handles to actual
  capture generations, typed batches and loss/deadline notifications. No
  production GUI, CLI, project manifest or app-service entry point is migrated
  by this increment.
- Proposed external native ABI: explicit versioned C ABI with opaque handles
  and host-owned buffers or isolated worker protocol. The choice is not
  accepted; native code is not sandboxed. Keep toolkit types out of public
  panel contracts. REQ-PLG-003/004/006/007/008/009/011/012..014 remain open.

## Verification

Run `cargo fmt --all -- --check`, locked workspace Clippy/build/all-target
tests on Windows and Linux; `cargo test --locked -p canexus-core --test
protocol_plugin` is the focused suite. Local Rust and Git clone are unavailable
in this session; no local check is claimed. Record exact-head CI before merge.
Shared BACKLOG/STATUS reconciliation belongs to main integration, not this
parallel branch. No acceptance or Done claim.
