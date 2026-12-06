# Passive default SDO transfer reconstruction

Status: implementation in progress on `feat/canopen-passive-sdo-transfer`, following the integrated passive CANopen monitor (#108). Ownership: new `canopen/sdo.rs`, `tests/canopen_sdo.rs`, one child module export and this note. No GUI, session, ingest, manifests, shared backlog or CI changes.

## Scope

- CANopen CC default SDO connection (client 0x600 + node ID, server 0x580 + node ID), explicitly configured per source/channel/server/epoch.
- Expedited uploads/downloads with all indicated lengths and unknown-size wire bytes; normal segmented uploads/downloads with both toggle directions, indicated/unknown length and final acknowledgement. Abort codes are preserved raw, with descriptions for common standardized values; unknown values remain explicit. Short intermediate segments and empty final segments preserve the indicated meaningful byte count.
- Fixed per-monitor payload ceiling, reserved at creation and reused; no allocation during observation. Caller determines total monitor count and memory budget. Payload remains available until a new request or invalidation.
- Monotonic caller time and source sequence; inactivity timeout inclusive. Loss, unexpected protocol frames, unsupported block mode and timeout invalidate the correlation epoch. A new monitor requires a verified new connection/capture epoch. An observed boot-up of the configured server also clears stale state and restores correlation; foreign or older boot-ups cannot do so. No guessing after loss, no stale acknowledgement success. The caller must supply loss notifications in order. The protocol has no transaction ID; even a matching observed response cannot prove that a write persisted or was authorized.
- No active SDO requests, physical bus writes, Object Dictionary type inference, remapped COB-IDs, block transfers, CANopen FD, GUI or automatic capture subscription integration. The decoder enforces CiA 301 required-zero bytes in upload-init requests, download-init responses and segment request/acknowledgement control frames as a strict passive-evidence policy; this makes malformed control frames ineligible to complete a transfer without asserting how every receiver handles them. Unused data padding outside the indicated payload length remains ignored.

## Traceability

| Requirement | Evidence authored | Remaining |
|---|---|---|
| REQ-OPEN-002 (Proposed) | Expedited and segmented wire reconstruction, matching acknowledgements, abort, timeout, size/toggle checks | Active authorized SDO transport, block mode, hardware interoperability |
| REQ-OPEN-007 (Proposed) | Source/channel/node isolation, original request and final response provenance | Node workspace and SDO event presentation |
| REQ-OPEN-008 (Proposed) | Passive-only operation, no transmission API | Authorization and device configuration service |

Protocol references: [CiA SDO overview](https://www.can-cia.org/can-knowledge/sdo-protocol), [CANopenNode SDO message documentation](https://canopennode.github.io/CANopenNode/group__CO__SDOserver.html), [CANopen.nl SDO examples](https://canopen.nl/en/technology/canopen/sdo/). No CiA conformance claim.

## Verification

Fourteen integration tests authored, including 4 KiB of reconstructed segmented upload via the existing virtual CAN adapter, server boot-up recovery and monotonic timeout polling. Initial Linux Rustfmt reported formatting differences, corrected from the exact CI diagnostics. Exact-head locked Windows/Linux workspace formatting, Clippy, build and all-target tests required; local Cargo, Rustfmt and Git shell connectivity unavailable. Core-only PR follows CI.md; no desktop-visible integration is changed. Native workflow still required after integration on main. Requirement statuses remain unchanged.
