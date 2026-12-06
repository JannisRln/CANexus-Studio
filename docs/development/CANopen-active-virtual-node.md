# Active SDO transaction planning and virtual CANopen node

In progress on feat/canopen-active-sdo-virtual-node. Passive SDO #123, scalar OD/PDO #130 and EDS/DCF #131 are merged into main. No physical adapter, GUI, session/ingest, manifest, central status or workflow changes. Refresh against main before merge.

## Supported workflow

- One exclusive default CiA 301 SDO connection per operation. Expedited, ordinary segmented and block upload/download, including empty and 4 KiB payloads; exact object/toggle/size validation and original final-response/abort provenance.
- Explicit caller-provided permission, connection epoch, known pre-operational/operational state and resource/timeout bounds. Every proposal/confirmation/response is checked; only actual TX confirmation advances to response wait. Wrong tokens/foreign routes cannot complete an operation. Revocation, loss, timeout, reset and cancellation fail closed. No implicit operation retry or automatic physical abort transmission. Block mode supports explicitly bounded partial-sub-block retransmission.
- The owner of a future production transmission service must verify capabilities and fresh state, enforce exclusive connection ownership and generation synchronization, and cancel queued TX on revocation. These enums are an explicit interface to that owner, not a security boundary or proof of authorization. SDO has no wire transaction ID. An ACK is not proof of persistent configuration.
- Pure NMT planning requires exact destination authorization; broadcast requires a separate explicit broadcast grant. NMT commands are proposals, not evidence of state changes.
- Virtual nodes have bounded, caller-defined wire-byte objects, independent access/length policies, preallocated value and staging buffers, boot-up/heartbeat, targeted/broadcast NMT, read/write/abort handling and deterministic monotonic time. No real I/O. Segmented writes commit atomically on final valid segment. Lost acknowledgement may leave changed device data, while client reports failure. Disconnect clears partial writes; reconnect emits boot-up. ResetNode restores fixture values; ResetCommunication restores communication range 0x1000–0x1FFF. These are explicit simulator policies.
- Block SDO separates control and data-phase decoding, supports 1–127 seven-byte segments per sub-block, explicit CRC policy (CRC-16/CCITT, initial zero), validated size/padding, actual TX confirmation, contiguous-prefix acknowledgements and bounded retransmission. Optional virtual block support reserves a separate maximum-payload-plus-seven-byte receive buffer within the node budget. Block writes commit only after End validation; uploads remain private until EndAck TX is confirmed. No automatic fallback; client requests threshold zero. Simulator scheduling emits at most one upload frame or timeout ACK per poll.
- Test scenarios use explicit virtual delivery between client and server, plus original passive network monitor for two nodes. They do not prove physical timing, hardware interoperability, GUI workflow or actual centralized authorization.

## Requirements

Partial REQ-OPEN-002/005/006/007/008/009, REQ-TX-007/008/009/010/019. Seventeen active integration tests and nine independent block codec/engine tests authored. No full requirement status promoted. Passive block reconstruction, remapped SDO connections, typed OD/EDS-to-simulator binding, physical transmission service, device profiles, configuration persistence and graphical network workspace remain open.

Exact-head locked Windows/Linux workspace checks and review required. Core-only per CI.md; native suite after integration. No local Rust toolchain.
