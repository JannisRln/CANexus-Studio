# CANopen live monitor — PDO and SDO activity

Status: In progress on `feat/canopen-live-pdo-monitor`. Baseline main:
`2abaaedf` (project-owned pages). Do not promote requirements before
exact-head CI, native acceptance and integration.

## Implementation and evidence

| Requirement | Implementation | Regression tests / gate |
| --- | --- | --- |
| REQ-OPEN-001/007 | Existing heartbeat, NMT and loss semantics retained; PDO/SDO-only rows remain unknown presence | Existing collector tests and PDO/SDO evidence tests |
| REQ-OPEN-003/007 | Default TPDO1–4/RPDO1–4 counters per source/channel/node and capture direction; latest raw PDO bytes and sequence; raw EMCY manufacturer data | Default COB-ID boundaries, two channels, RX/TX separation, unknown presence |
| REQ-OPEN-002/007 | Latest individual SDO frame decoded through the existing headless decoder; standardized abort description with raw code and sequence | SDO abort fixture; no correlation or write success claim |
| REQ-OPEN-006 | Both the standalone live explorer and project Monitor widgets use the shared passive snapshot renderer | Windows/Linux workspace and native desktop checks required |

The existing 100 ms immutable snapshot and bounded per-channel node tables
remain in use. No new per-frame heap allocation, hardware handle, TX operation,
session or unbounded history. All counters saturate. PDO IDs are candidates
under the predefined Classic CAN connection set; RPDOs and local TX are not
evidence of a responding node. PDO payloads remain raw: custom COB-IDs and
EDS/DCF mappings are not inferred. SDO details describe one frame, not a
correlated transfer. Capture loss remains explicit and presence uncertain.

## Remaining scope

- Bind per-channel EDS/DCF resources and decode actual live PDO mappings;
  add shared signal bindings.
- Passive SDO transaction reconstruction with precise loss/epoch fencing,
  timeout and abort history (frame decoding alone is insufficient).
- Virtual/replay capture feed integration, independently configurable monitor
  filtering and native multi-widget interaction acceptance.
- Active multi-operation/multi-channel SDO, NMT commissioning and physical
  hardware qualification are separate gates; no change to authorization.

No local Rust toolchain or clone network access in this environment.
Rustfmt, Clippy, build, tests and native gates are required in GitHub Actions
for the exact PR head. No verification result claimed here. Shared STATUS
and BACKLOG reconciliation is deferred to integration to avoid conflicts
with parallel workspace/service PRs.
