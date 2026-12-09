# DEV-039: passive ISO-TP capture monitor

In progress on `feat/DEV-039-isotp-capture-monitor`. Independent follow-up to merged #304.
No requirement status promotion.

## Contract

- One monitor per actual capture generation and source, using the existing
  typed protocol registry with one passive instance per configured
  channel/direction/full CAN ID/addressing tuple. Up to 128 streams per source;
  an explicit aggregate payload byte budget prevents unbounded allocation.
  Reject normal/prefixed overlap and duplicate routes before opening instances.
- Consume immutable `CaptureBatch` observations, individual raw observations,
  or the application's existing permission-gated `plugin_host::capture::Delivery`.
  The `runtime::MonitorRuntime` adapter declares read-only capture capability,
  binds the first subscription identity and rejects replacement/counter rollback.
  A changed cumulative consumer loss counter invalidates pending transfers.
  No copying of frame batches, no per-frame heap allocation, no TX actions,
  no hardware access, no GUI or global registry modification.
- Retain first/current raw frame identities, generation and original timestamp.
  Emit borrowed application payloads and typed progress, flow control and
  wire errors. The downstream owner chooses bounded retention/presentation.
- Check source-wide raw sequence before route filtering; reject stale events,
  foreign generations, foreign sources and backward owner time. A skipped
  sequence invalidates partial transfers before accepting further frames.
  Explicit source/consumer loss must also call `notify_loss`. Idle deadlines
  are inclusive and use supplied monotonic time; `expire` handles silence.
  Stop closes handles and reports discarded partial data.
- The owner must deliver the entire ordered source stream, including unrelated
  CAN frames; filtered delivery is not a valid input. Batch time is delivery
  time, not hardware timestamp precision. For accurate replay/deadlines use
  individual observations with a correlated capture-relative monotonic clock.
  The owner must fence feed replacement, clock reset and generation changes.
  The existing host checks ReceiveCapture before every callback; its owner must
  close the runtime on revocation/stop, report upstream producer loss and drive
  idle timeout on its worker. The callback runtime itself only receives time
  when a batch arrives; the direct monitor API also supports explicit idle ticks.

## Traceability

| Requirement | Evidence in this increment | Remaining |
| --- | --- | --- |
| REQ-DIAG-001 | Concurrent configured passive streams, aggregate buffer bound, actual capture batch fixture | Active live transport and conformance |
| REQ-DIAG-004 | Original first/current provenance and typed outcomes | Desktop Trace/Inspector and bounded history binding |
| REQ-CORE-002/003/004 | Borrowed typed capture batches, bounded allocations, explicit loss/epoch fences | Production worker integration and throughput measurement |
| REQ-PLG-001/004 | Existing private registry and application host adapter; deny-before-grant, queue loss, revoke/close test | Production desktop/CLI host registration and external SDK |

Tests: actual session batch delivery; channel/direction/ID isolation; prefixed
streams and limits; gap, timeout, loss and close; foreign generation/source
and stale observation/time; actual permission-gated host delivery with
queue overflow, recovery, revoke and shutdown. Existing ISO-TP tests remain intact.
No local Rust toolchain or clone access; exact-head CI is required.
Shared STATUS/BACKLOG reconciliation follows integration.
