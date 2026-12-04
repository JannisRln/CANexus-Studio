# DEV-032 — Channel traffic statistics foundation

Status: In Progress. Independent foundation only, not the full DEV-032 delivery.
Base: `a22fa790567eaaf80944d3aab187a8317df33534`.
Ownership: `feat/DEV-032-channel-traffic-statistics`; scope is
`crates/canexus-core/src/statistics.rs` and its new `statistics/traffic.rs`
module, `crates/canexus-core/tests/channel_traffic.rs` and this evidence document. No GUI, session, DBC, project schema,
Trace query, or shared backlog changes.

## Scope and traceability

| Requirement | Increment | Verification |
|---|---|---|
| REQ-CAN-013 (Proposed) | Per-source/channel RX/TX observed frame counts, CAN FD and remote-frame counts, payload-byte counts, and frame rates over explicit intervals | Deterministic mixed-format, source/channel isolation, empty/zero-duration, overload/counter and interval reset tests; pending CI |
| REQ-ARCH-005/006 | Fixed configured channel set, no allocations or blocking I/O while updating counters; separate analysis consumer, not capture-thread work | Code inspection and bounded-state stress fixture; performance measurements pending |

The interval is supplied by the analysis caller using an appropriate monotonic
clock. Counts describe delivered observations only, not physical bus utilization,
hardware error counters, or missing traffic. A remote frame has no data bytes.
The caller owns session/generation lifetime, upstream loss reporting and timing.
No device access or transmission is added. A headless integration fixture feeds the bundled virtual CAN script through
`CaptureSession` to independent analysis and Trace subscribers. It checks
shared batch identity, exact channel totals, retained history, health and
budget release. Production scheduling of a dedicated consumer, loss/quality
indication, physical bus/error statistics and the GUI remain part of DEV-032. All existing task dependencies and requirement statuses remain
unchanged.

Local Rust/Codex toolchain and independently executable reviewer are not
available in this session. CI must verify the exact PR head; independent review
and full DEV-032 integration remain open.
