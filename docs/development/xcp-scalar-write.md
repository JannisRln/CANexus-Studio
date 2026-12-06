# XCP typed scalar calibration and one-shot writes

**Ownership:** `feat/xcp-scalar-write` (in progress).
**Base:** main `10dcda0ecd988985152b9490bf94a61051f7d9ed` contains merged
ELF identity/symbol PR #135. The scalar increment was initially independent; this branch now includes
refreshed DWARF #166 and metadata #169 as explicit predecessors, so the
integrated runtime path can be validated. No further Cargo dependencies or
shared status/requirements edits in this increment.

## Supported profile

- Exact target integer widths 8/16/32/64 bits, signed and unsigned; IEEE
  binary32/binary64 raw bits; canonical one-byte boolean. Encode/decode
  little/big endian independently of the negotiated CTO address byte
  order. Raw float bits preserve NaNs, signed zeros and subnormals.
  Numeric conversion is finite-only and rejects inexact f64 integer
  conversion, fractional integers, nonrepresentable float32 values,
  saturation and clipping. An explicit rounded physical-write policy
  is future work. DWARF encoding/size can select the codec only for
  supported base types and a caller-validated target representation;
  an ELF symbol-table size alone does not determine type.
- Explicit element-addressed range maps ELF byte addresses into a wire
  extension/address with checked range, alignment, target-address and
  scalar-size bounds. Each wire increment corresponds to one negotiated
  element **in this mapping profile**. Other real ECU mapping conventions
  need explicit adapters; no implicit pointer dereference or address
  inference. Mapped scalar is not a persistent session binding.
- A single outstanding command: prepare a write by sending SET_MTA,
  await its positive response, and explicitly commit one DOWNLOAD.
  The write data (1–8 bytes) is captured before sending SET_MTA and
  checked against the negotiated CTO capacity and address granularity.
  In particular an 8-byte scalar cannot be written in one classic
  8-byte CTO; no hidden fragmentation or block mode.
- Wire layouts: SET_MTA PID 0xf6, two reserved bytes, address extension,
  four address bytes in negotiated CTO order. DOWNLOAD PID 0xf0,
  element count, reserved alignment bytes up to max(2, AG), then
  exact raw target bytes. Positive responses use PID 0xff and no logical
  payload; the existing transport-selected padding policy applies.
  Layouts cross-checked against the independent
  [Scapy CTO command definitions](https://github.com/secdev/scapy/blob/master/scapy/contrib/automotive/xcp/cto_commands_master.py)
  and [pyXCP master SET_MTA/DOWNLOAD implementations](https://github.com/christoph2/pyxcp/blob/master/pyxcp/master/master.py);
  these are interoperability references, not formal ASAM conformance evidence.

## Safety and lifecycle

A write is not permitted by metadata, ELF identity or an address candidate
alone. Caller owns live TX arbitration and mapping/endpoint authorization.
`WriteAccess` requires armed TX and, for confirmed mismatch, explicit
acknowledgement; unknown identity is not silently treated as a match and
does not impose a new special mode. Both phases check current access,
compatibility and the host-supplied context revision (changed on relevant
endpoint/artifact/map/arm replacement). CAL/PAG resource capability is
required before SET_MTA; target protection and raw ECU errors remain
authoritative. This is a typed contract, not integration with the physical
TX scheduler, seed/key, or UI warning/acknowledgement service.

A negative response, intervening command, explicit discard, session
termination or loss of correlation removes the staged write. A failed
replacement preparation cannot leave a previous scalar staged. The
prepared data is consumed exactly once, including when authorization is
revoked. On missing/late/malformed acknowledgement the client invalidates
the session, never retries automatically. A lost DOWNLOAD reply can mean
the bytes **were written**; recovery is not rollback. Re-establish the
transport boundary and observe memory before deciding on another write.
Unknown outcomes must be shown as such by future UI/integration.

## Virtual calibration fixture

Existing immutable regions remain read-only by default. Explicit selection
of region indices plus a total byte budget enables independent owned copies
only for those regions. Duplicate/invalid selections and exhausted budgets
fail during configuration. Read and write permissions remain distinct.
A write requires a fresh valid MTA, an exact packet, a whole supported
range in one selected region and an unlocked CAL/PAG resource. All checks
precede mutation. No host memory, physical transport, seed/key, DAQ,
programming or automatic retry. Writes persist across simulated connection
recovery; original input bytes never change. The simulator deliberately
requires a new SET_MTA for every DOWNLOAD and clears that MTA on every
intervening command; it does not claim general continuous-MTA semantics.

## Requirements and acceptance evidence

| Requirement | Implemented subset | Automated evidence |
| --- | --- | --- |
| REQ-XCP-ELF-001/008 | Per-session staged transaction invalidation, explicit host revision and mismatch/arm check | Busy, cancel, revocation, changed context, rejection, termination, timeout and no retry; full binding owner/UI remains open. |
| REQ-XCP-ELF-002/003/004/007 | Exact supported scalar codec, explicit range mapping, bounded SET_MTA/DOWNLOAD and virtual typed read/write | Wire golden packets, all AG/endian combinations, malformed/oversize requests, permissions and cross-range rejection, uncertain-write recovery. |
| REQ-XCP-ELF-005 | Exact numerical boundary between semantic f64 conversion and target scalar representation | Full integer boundaries, IEEE raw bits, finite/exact numeric tests; metadata integration and rounding policy remain open. |
| ADR-007 acceptance 8/10 | A2L-free ELF symbol candidate mapped and calibrated in virtual ECU | Explicit target type in the ELF fixture (not inferred from symbol size); typed read/write/readback and unchanged input bytes. |
| REQ-XCP-006 | Headless bounded calibration primitive | No automation integration, physical I/O or general calibration acceptance yet. |

`tests/xcp_scalar_write.rs` adds twelve portable tests; the existing ELF
suite adds a further end-to-end typed calibration test. Existing read-only
session and virtual ECU tests remain. Workspace Windows/Linux CI must
verify exact head. Local Rust tooling unavailable. Native desktop validation
on integrated main remains required by CI policy; this source-only PR
does not change desktop-visible workflows.

Next: refresh and integrate #166/#169, connect DWARF type facts and metadata
to a scoped runtime binding owner, then transport adapters and DAQ.
