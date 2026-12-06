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

Next: integrate the refreshed dependency chain, then transport adapters and DAQ.

## Integrated calibration session (follow-up on the same PR)

The refreshed #166/#169 branches are explicit predecessors of this PR.
`xcp::calibration::CalibrationSession` owns the parsed DWARF catalog,
immutable definition set, artifact build ID, logical endpoint, immutable
mapping configuration and exclusive CTO session. No persistent mapped
symbol handle is exposed; each read or write resolves the supplied logical
reference anew. Replacing the artifact or maps requires a new owner and
the host's synchronized routing boundary. Multiple owners have independent
state. Mapping ranges must be nonoverlapping in ELF and in the same XCP
extension; explicit map read/write policy is distinct from ECU protection.
Only supported base types are accessed. Const qualifiers on a selected or
enclosing type block writes; pointers, dynamic locations, bitfields and
unsupported address-class/endianity overrides are rejected. Float and bool
access require an explicitly configured target ABI profile.

Every outgoing command checks the caller's live endpoint/TX context;
incoming packets must match the logical endpoint. This is a sans-I/O
routing/authorization contract, not physical TX scheduler integration.
The host supplies a revision and changes it whenever an applicable
binding/arm is replaced. Writes recheck that revision at DOWNLOAD.

The owner extracts the ELF build ID and collects GET_ID (inline or bounded
deferred UPLOAD) without exposing a partial identity as complete. During a
deferred transfer memory commands are blocked. Only complete identity
evidence establishes a match/mismatch. A failed refresh cannot erase a
confirmed mismatch on the current connection; mismatch acknowledgement
is cleared on refresh and disconnect/recovery. The caller drives the
identity request and subsequent chunks; automatic transport scheduling,
warning UI and hardware consent remain external. Unknown compatibility
is observable and not a special operating mode.

Reads return a lossless raw observation and a separate physical
conversion result; large integers and nonfinite floats are not silently
rounded. Writes validate map permission, const qualification, exact
representation, finite float values and configured physical limits.
Physical writes use the strict exact numeric conversion policy, not
implicit rounding or saturation. Raw integers remain exact when no
physical bound requires conversion. DOWNLOAD acknowledgement is not
readback; uncertain delivery invalidates the session and no retry is
issued. Explicit readback is separate.

Four portable integration tests exercise ELF GNU notes and real DWARF
fixtures, deferred identity completion, mismatch/failed-refresh behavior,
exact raw/physical calibration against the virtual ECU, route mismatch,
independent owners, const and map permissions, and recovery. No A2L
required. Applicable workspace and native CI must validate the refreshed
candidate; no full requirements promotion.
