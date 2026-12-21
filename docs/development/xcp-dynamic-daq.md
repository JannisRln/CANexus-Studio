# XCP CAN/FD dynamic DAQ configuration — single-list profile

Owner branch `feat/xcp-dynamic-daq`; REQ-XCP-003, REQ-XCP-007/008,
REQ-XCP-ELF-001/006 and REQ-TIME-001. The [Studio workflow](xcp-daq-workspace-ui.md)
uses this host contract on Classic CAN. PreparedDaq owns the resolved
selection across the resource and capture workers. Studio binds the plan
to the ELF revision, capture generation, route, build ID and list settings.
Replacement consent is separate from the exclusive diagnostic grant.

## Contract

- CONNECT, complete configured vendor build-ID identity match, processor,
  resolution, selected event discovery, then fresh GET_STATUS evidence.
  Require byte address granularity, DAQ unprotected and inactive, dynamic
  configuration, absolute PID/default optimization/unrestricted extension,
  no predefined lists, one list 0, explicit supported event and prescaler.
  Event cycle/unit/priority/name length remain raw ECU facts.
- Caller must have exclusive ownership of all ECU DAQ allocation and a
  drained transport boundary. Explicit exclusive consent is mandatory
  because FREE_DAQ removes all dynamic lists. It is not a TX grant.
  Unknown or mismatched identity is deliberately refused for dynamic
  address programming. All selected symbols are resolved through the
  existing ELF/DWARF catalog, aliases/metadata and readable explicit map.
  No raw address configuration API, implicit pointer traversal or STIM.
- Preflight all scalars before the first CTO: unique signal IDs, maximum
  128 selections, target ABI/profile, entry granularity/size, negotiated
  DTO capacity, timestamp and reserved PID range. Preserve order and pack
  whole scalars, without guessing alignment or splitting values.
- Submit FREE_DAQ, ALLOC_DAQ, ALLOC_ODT, every ALLOC_ODT_ENTRY, then
  SET_DAQ_PTR and WRITE_DAQ for each entry, then SET_DAQ_LIST_MODE.
  Each step is advanced explicitly by the owner through the existing
  CanHost scheduler, dispatch, adapter confirmation, ECU response and
  timeout lifecycle. An unsolicited DTO never advances the transaction.
  Any negative configuration response or uncertain delivery requires
  recovery; no automatic retry, implicit stop or rollback.
- A completed layout can be copied from the owning host before start.
  Construct a decoder from that exact layout; generic predefined layout
  construction still refuses dynamic list IDs. GET_DAQ_LIST_MODE must
  verify the configured mode immediately before START_STOP_DAQ_LIST.
  First PID plus all ODTs must fit the supported PID range. No values
  before confirmed start or after stop ACK. Stop must precede disconnect.
  This initial profile intentionally refuses reuse/restart in one session.
- The caller must fence the copied layout/decoder on host failure,
  artifact revocation, source loss, global stop and endpoint replacement.
  A host failure cannot establish that the ECU stopped or rolled back
  its allocation. The worker must report uncertain ECU state and recover
  explicitly before reconnecting.

## Verification

Existing scheduler/host fixtures extended with complete dynamic sequence,
exact mapped ELF member address, early terminal buffering, identity and
protection refusal, duplicate IDs, no interleaving, negative allocation
response, mode check, DTO provenance/conversion and stop fencing.
Windows/Linux workspace CI and opt-in native desktop CI are required.
No local Rust toolchain or hardware qualification available.

Protocol references: ASAM MCD-1 XCP protocol layer (DAQ configuration
sequence); corroborated wire fields against pyXCP's documented
implementation and example command exchange
(https://github.com/christoph2/pyxcp/discussions/172,
https://github.com/christoph2/pyxcp/blob/master/pyxcp/types.py).
No third-party source code copied.

## Simulated ECU (2026-12-20)

`canexus_core::xcp::sim_ecu::SimEcu` is a deterministic slave model for
CONNECT, GET_STATUS, GET_ID (vendor build ID), UPLOAD and the dynamic DAQ
command set with DTO timestamps. The desktop hosts it on virtual channel 0
(`virtual_xcp.rs`, master `7F0`, slave `7F1`) over the bundled Cortex-M4 demo
ELF (`crates/canexus-studio/assets/demo-firmware`). Capture tests run the full
Studio dynamic DAQ path against it, on the plain virtual source and on the busy
virtual vehicle bus. The virtual drain evidence gates only route-relevant
frames (local transmissions and simulated ECU responses); background bus
traffic on other IDs never holds the barrier open. Physical-target gates are
unchanged. The simulation is not physical ECU qualification.

## Remaining scope

Shared sample publication, persisted per-ECU project configuration
including maps/identity contract, multi-list and alternate identification
modes, event name upload, physical ECU
qualification, synchronized clock and common recording/Graphics/Numeric
subscriptions remain open. No requirement promoted.
