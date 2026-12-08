# CANopen live monitor — PDO and SDO activity

Status: In progress on `feat/canopen-live-pdo-monitor`. Baseline main:
`2abaaedf` (project-owned pages). Do not promote requirements before
exact-head CI, native acceptance and integration.

## Implementation and evidence

| Requirement | Implementation | Regression tests / gate |
| --- | --- | --- |
| REQ-OPEN-001/007 | Existing heartbeat, NMT and loss semantics retained; PDO/SDO-only rows remain unknown presence | Existing collector tests and PDO/SDO evidence tests |
| REQ-OPEN-003/007 | Default TPDO1–4/RPDO1–4 counters per source/channel/node and capture direction; latest raw PDO bytes and sequence; raw EMCY manufacturer data | Default COB-ID boundaries, two channels, RX/TX separation, unknown presence |
| REQ-OPEN-002/007 | Latest individual SDO frame and bounded default expedited/segmented reconstruction through the headless decoder and monitor; standardized abort, timeout, sequence and payload preview | Abort fixture, matched upload, loss fence, idle timeout, boot-up and incomplete stop; no write verification claim |
| REQ-OPEN-006 | Both the standalone live explorer and project Monitor widgets use the shared passive snapshot renderer | Windows/Linux workspace and native desktop checks required |

The existing 100 ms immutable snapshot and bounded per-channel node tables
remain in use. No new per-frame heap allocation, hardware handle, TX operation,
session or unbounded history. All counters saturate. PDO IDs are candidates
under the predefined Classic CAN connection set; RPDOs and local TX are not
evidence of a responding node. PDO payloads remain raw: custom COB-IDs and
EDS/DCF mappings are not inferred. The SDO frame and correlation columns are separate. At capture setup, reserve
256 bytes per default server on each monitored channel; the immutable snapshot
retains only the last status and at most 32 payload bytes, with original request
and response provenance. An inactivity timeout of one second is independent of
the heartbeat timeout. The existing Core monitor rejects ambiguous or invalid
sequences; a received boot-up can restore that connection's correlation. Known
cumulative capture loss, malformed/discontinuous network input or channel fault
suppresses correlation for the rest of the capture. A matching observed response
is not proof of readback, authorization or persistent ECU state. Block transfers,
custom SDO COB-IDs, and history are outside this bounded scope.

## Remaining scope

- Bind per-channel EDS/DCF resources and decode actual live PDO mappings;
  add shared signal bindings.
- Qualify passive SDO correlation against real adapter loss reporting and
  capture epochs; add bounded timeout/abort history and custom/block transfers.
- Virtual/replay capture feed integration, independently configurable monitor
  filtering and native multi-widget interaction acceptance.
- Active multi-operation/multi-channel SDO, NMT commissioning and physical
  hardware qualification are separate gates; no change to authorization.

No local Rust toolchain or clone network access in this environment.
Rustfmt, Clippy, build, tests and native gates are required in GitHub Actions
for the exact PR head. No verification result claimed here. Shared STATUS
and BACKLOG reconciliation is deferred to integration to avoid conflicts
with parallel workspace/service PRs.
