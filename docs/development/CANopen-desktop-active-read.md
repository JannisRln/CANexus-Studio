# Active CANopen SDO reads from the desktop

**Status:** In progress; first dedicated physical bench scope, not full CANopen acceptance.
**Owner:** `feat/canopen-desktop-active-read`. Depends on #275 (physical evidence gate)
and the integrated #244, #247, #249 and #265. No independent adapter or scheduler.

## Workflow

1. Open a physical Vector channel in Receive + Transmit mode on a
   dedicated, terminated CANopen bench. No other SDO master, known default
   SDO server and heartbeat configuration are required. No scanning.
2. Start capture. Arm transmission explicitly through the existing Send panel.
   No preceding local TX or observed SDO traffic on the selected route is allowed.
3. In CANopen > Live CANopen > Active SDO read (bench), choose the node and a
   nonzero hexadecimal object index/subindex, or use the selected readable
   EDS/DCF entry. Press Read live SDO; the click is the
   approval (DEV-DEC-065).
4. The nonblocking command enters the existing TX owner. It binds the plan to
   the actual capture generation, waits for a new driver-empty observation
   and matching original subscriber sequence, a fresh operational or
   pre-operational heartbeat, exclusive controller initialization and known
   ErrorActive bus state. A 250 ms observation window and 3 s preflight
   deadline are intentionally conservative. No automatic retry.
5. The same scheduler and hardware bridge dispatch ordinary SDO requests;
   all owned reports route to the physical evidence gate (driver acceptance
   alone does not confirm). Original TX echoes and RX observations pass
   through the normal capture/Trace pipeline. A provisional upload is not
   shown as verified until a new driver-empty observation is delivered through
   the subscriber boundary, without loss, permission revocation or conflicting
   traffic. A final drain is bounded to 1 s; per-frame confirmation and response
   timeouts are 750 ms, whole transfer timeout 30 s, payload cap 4096 bytes.
6. View raw bytes, typed interpretation when available, original final
   response and TX echo sequence, clock domain and ticks. The scheduler records
   host-monotonic confirmation processing time, not the hardware clock; raw
   hardware evidence is preserved separately. The verified payload is shared
   immutably across snapshots. A stopped capture
   retains its final result until a new capture starts. No permission persists.

Stop All, disarm, faults and capture stop cancel outstanding work. Adapter
withdrawal is authoritative for unclaimed queued requests; already claimed
or accepted frames cannot be recalled. Rows, sequences, NMT and XCP may send
before and during the transfer (DEV-DEC-083). No ID is reserved: a frame of
another sender on the SDO channel of the node ends the transfer with an error.
One operation runs at a time; the next one may follow in the same measurement
and starts once the SDO channel has been quiet for 250 ms. An answer later than
that cannot be told from the new one if it names the same object.
In a multi-channel measurement the evidence is that of the selected channel;
frame loss anywhere in the shared capture still ends the operation.
This does not claim automatic configuration,
writes, or unrestricted hardware support.

## Traceability

| Requirement | Implementation | Evidence |
|---|---|---|
| REQ-OPEN-002/008 | Shared read-only SDO host; explicit consent, heartbeat and healthy channel, immutable route and EDS selection | Desktop bridge integration fixtures; #275 core evidence tests |
| REQ-OPEN-006/007 | Live Explorer controls and raw/typed response presentation | X11 existing passive/virtual CANopen regression; dedicated active control interaction outstanding |
| REQ-TX-001/007/008/009/010 | Existing TxEngine, TxBridge, capture owner, central stop/disarm, hardware provenance | Mock bridge verifies driver report is not confirmation, preflight/final drain, queue withdrawal, reserved route, loss and shutdown |
| ADR-012 | Worker-owned operation; nonblocking UI command and bounded snapshots | Windows/Linux workspace and native desktop checks required |

Six synthetic bridge tests plus input validation test are added. No claim
of passed tests before exact-head CI. No local Rust toolchain or independent
review available. Real Vector/ECU qualification, dedicated native active-read
interaction, multi-channel and safe repeat-read support remain open.
