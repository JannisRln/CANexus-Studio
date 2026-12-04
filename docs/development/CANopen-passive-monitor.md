# Passive CANopen CC network monitor

Status: implementation in progress on `feat/canopen-passive-network-monitor`. This is an independent protocol foundation, not a new numbered backlog task or completed network-management release.

## Ownership and scope

- `crates/canexus-core/src/canopen.rs`, `crates/canexus-core/tests/canopen_monitor.rs` and one separate module declaration in `lib.rs`.
- No GUI, session, ingestion, DBC, HAL, manifest or shared status changes. The export is placed outside the existing module declaration block to minimize overlap with project-path and other active branches.
- Source-qualified, channel-scoped monitor for explicitly configured CANopen CC heartbeat networks, predefined COB-IDs only. No automatic CANopen detection on arbitrary CAN traffic.
- Boot-up, periodic heartbeat, all five NMT commands and eight-byte EMCY payloads. NMT requests never replace observed state. The latest EMCY is not a complete active-fault inventory.
- Fixed storage for 127 node snapshots and latest requests; no heap allocation in decoding or observation. The caller owns monitor lifetime, selects channel and supplies a monotonic measurement timeline. Presence is unknown without a report; timeout is inclusive and means missing observations, not proof of device failure. Callers can report a source-local loss boundary, making earlier presence reports uncertain until each node reports again beyond that boundary.
- Keep original event identity, timestamp, direction, and separate observation time. No implicit clock correlation.

## Traceability

| Requirement | Evidence in this change | Remaining |
|---|---|---|
| REQ-OPEN-001 (Proposed) | Wire vectors, malformed inputs, state transitions, NMT command observation, timeout and recovery | Active NMT, configuration, guarding, capture integration |
| REQ-OPEN-003 (Proposed) | EMCY little-endian code, raw register and manufacturer bytes | PDO and Object Dictionary, configurable EMCY COB-ID |
| REQ-OPEN-006 (Accepted), REQ-OPEN-007 (Proposed) | Two-node and 127-node discovery, independent channel instances, immutable provenance | GUI, PDO/SDO, EDS/DCF and simulated integration |

All canonical requirement statuses remain unchanged. No claim of CiA conformance. CANopen FD, remapped COB-IDs, node guarding, automatic capture-loss propagation, epoch management, authorized transmission, SDO/PDO and GUI integration are excluded. Node-guarding responses with a zero toggle bit cannot be distinguished from heartbeat by a stateless decoder; enable this monitor only on a known heartbeat-based network.

References: [CiA error control](https://www.can-cia.org/can-knowledge/error-control-protocols), [CiA network management](https://can-cia.org/can-knowledge/network-management), [CiA special function protocols](https://www.can-cia.org/can-knowledge/special-function-protocols).

## Verification

Nine integration tests cover independent wire vectors, all supported states/commands, invalid data lengths and types, unrelated traffic, node discovery, provenance, timeout boundaries, rejection without mutation, and fixed capacity, and explicit loss uncertainty with per-node recovery. The virtual capture-session fixture additionally exercises two independent subscribers, checks shared backing and raw observation equality, and checks session shutdown and released batch budget. Initial Linux Rustfmt failed on formatting differences; those were corrected from the CI output. Local Rust toolchain and GitHub shell connectivity are unavailable. Exact-head Windows/Linux Rustfmt, Clippy, build and test CI must pass before integration. Shared BACKLOG/STATUS reconciliation belongs to the integration step.
