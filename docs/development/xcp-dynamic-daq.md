# XCP CAN/FD dynamic DAQ configuration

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
  no predefined lists, lists numbered from zero, explicit supported event and prescaler.
  Each event has its own GET_DAQ_EVENT_INFO list limit. Fitting keeps
  the fastest nonempty lists within that limit and the global memory limits. Excess signals return in `Fitted.left` for possible polling.
  Direct configuration rejects overbooking before FREE_DAQ.
  Event cycle/unit/priority/name length remain raw ECU facts.
- Caller must have exclusive ownership of all ECU DAQ allocation and a
  drained transport boundary. Explicit exclusive consent is mandatory
  because FREE_DAQ removes all dynamic lists. It is not a TX grant.
  Unknown or mismatched identity is deliberately refused for dynamic
  address programming. All selected symbols are resolved through the
  existing ELF/DWARF catalog, aliases/metadata and readable explicit map.
  No raw address configuration API, implicit pointer traversal or STIM.
- Preflight all scalars before the first CTO: unique signal IDs, target
  ABI/profile, entry granularity/size, negotiated DTO capacity, timestamp and
  reserved PID range. Pack whole scalars, without guessing alignment or
  splitting values. The number of signals has [no limit of its
  own](#as-many-signals-as-the-ecu-takes-2026-12-29).
- Submit FREE_DAQ, ALLOC_DAQ, ALLOC_ODT, every ALLOC_ODT_ENTRY, then
  SET_DAQ_PTR and WRITE_DAQ for each entry, then SET_DAQ_LIST_MODE.
  Each step is advanced explicitly by the owner through the existing
  CanHost scheduler, dispatch, adapter confirmation, ECU response and
  timeout lifecycle. An unsolicited DTO never advances the transaction.
  Any other negative configuration response than [a refused
  allocation](#as-many-signals-as-the-ecu-takes-2026-12-29), and uncertain
  delivery, requires recovery; no automatic retry, implicit stop or rollback.
- When an earlier session of the same measurement and route ended without a
  disconnect (disturbance, Stop all, timeout), the ECU may still send its
  lists. The next requested session first sends CONNECT and DISCONNECT to end
  them, ignores their data until then and connects normally. Lists already
  running in any other case are still refused.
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
frames (requests to the simulated ECU and its responses); background bus
traffic on other IDs never holds the barrier open. Physical-target gates are
unchanged. The simulation is not physical ECU qualification.

## ECU identity modes and TriCore layout (2026-12-21)

Dynamic DAQ now requires one explicit identity mode before FREE_DAQ
(DEV-DEC-051):

- **EPK in flash** (default): the host reads the EPK with bounded
  SHORT_UPLOAD chunks (≤ MAX_CTO − 1 bytes, byte granularity only) and compares
  it byte for byte with the ELF's read-only bytes at the same address
  (`elf_read_only_bytes`, `compare_epk`, 1–128 bytes). No GNU build ID is
  needed, which fits HighTec and Tasking TriCore builds. The link check
  proposes a sized data object whose name contains `epk` from the symbol table
  (`find_epk_candidate`); the address and length can also come from A2L
  `ADDR_EPK`. A mismatch refuses before any allocation.
- **GET_ID build ID**: unchanged vendor GET_ID contract (type 128–255).
- **No check**: measurement only, after a separate acknowledgement checkbox.
  No compatibility is reported and recordings carry no build identity.

`PreparedDaq` stores the identity captured from the ELF when the plan is
prepared (`prepare_daq_with`); `begin` accepts only evidence of the same kind.
EPK and unverified identities are invalid outside dynamic DAQ. The ECU project
schema accepts `[identity] kind = "epk"` with `address`, `length` (1–128) and
optional `extension`. Without address and length, the plan takes them from the
ELF it is made from (`automatic_epk`,
[rules](../requirements/xcp-project-storage-contract.md#values-that-follow-the-firmware-2026-12-29-dev-dec-145)).

The read-only address map accepts up to 64 ranges (for example DSPR of
several cores and LMU). An empty ECU start means identity mapping, and lengths
accept decimal or `0x` hex.

The bundled demo firmware now uses a TriCore TC3xx layout: data in DSPR0 at
`0x7000_0000`, `cal_idle_rpm` and the 32-byte EPK
`CANEXUS-DEMO-TC3XX 1.0.0` in PFLASH at `0x8000_0010`/`0x8000_0014`, DWARF 2,
`EM_TRICORE` and no build ID (built with clang for a 32-bit little-endian
target; machine type patched). The simulated ECU serves the ELF's flash bytes,
so the EPK it reports matches the ELF. This is not a HighTec-compiled image.
Qualification with a physical TriCore ECU and Vector hardware is still open.

## Real TriCore image findings (2026-12-21)

A production HighTec TriCore image (191 MB ELF, DWARF 2, 108 sections, not
part of the repository) exposed three gaps that are now fixed:

- **Read-only memory by section flags.** TriCore linkers merge flash constants
  into `PT_LOAD` segments flagged RW or RWE, so segment flags cannot tell
  flash from RAM. `elf_read_only_bytes` now requires one `SHT_PROGBITS`
  section with `SHF_ALLOC` set and `SHF_WRITE` clear; segment flags are only
  the fallback for images without section headers.
- **EPK length.** Bosch MemLay EPK objects (`MemLay_EpkCode`,
  `MemLay_EpkData`) are 100 bytes, so `MAX_EPK_BYTES` is 128.
- **Malformed notes.** A compiler version note that is not a valid ELF note
  made `elf_build_id` fail and blocked every session. It now only fails
  sessions with a build-ID contract; EPK and unverified sessions proceed, and
  the Symbol Explorer states which EPK it proposes.

Selecting an ECU context in the XCP Session Manager now offers **Use ECU
route**, which copies the ECU object's master/slave CAN IDs into the explicit
route (channel and capture source stay operator choices).

`canexus-core/tests/real_elf.rs` holds two ignored tests that run against a
local image (`CANEXUS_REAL_ELF`, optional `CANEXUS_REAL_ELF_SYMBOLS`): build-ID
and EPK discovery, catalog timing, and a dynamic DAQ plan with EPK identity
for symbols resolved in their defining compilation unit. With the image above
(release build) the catalog parsed in about 2.3 s; the debug Studio indexed
623 137 templates / 95.5 M logical entries in under 75 s and reloads from the
SSD cache.

## As many signals as the ECU takes (2026-12-29)

[DEV-DEC-155](DECISIONS.md): Studio has no fixed number of signals or rates of
its own. Only the protocol, the ECU and the bus limit a measurement.

- **Packets.** With absolute identification XCP can name 252 packets (PID
  `0x00`–`0xFB`), over all lists. A list puts its largest signals first, each
  into the first packet with room. Values of 1, 2 and 4 bytes so fill the 7
  data bytes of Classic CAN.
- **Room.** `PreparedDaq::fit` reduces the lists to what fits: the packet
  identifiers, the entry sizes the ECU reported and what it refused before. The
  effective sampling period is the ECU event period multiplied by the list
  prescaler. A 10 ms event sampled every cycle takes precedence over a 1 ms
  event sampled every 20 cycles. Ties follow request order. Unknown periods
  come last. Surviving lists keep their original order with contiguous IDs.
- **Refused allocation.** If the ECU answers `ALLOC_DAQ`, `ALLOC_ODT` or
  `ALLOC_ODT_ENTRY` with `ERR_MEMORY_OVERFLOW` or `ERR_OUT_OF_RANGE`, the
  session notes how much was accepted and begins again with `FREE_DAQ`. Every
  attempt asks for less, so the attempts end. Any other refusal ends the session
  as before.
- **The rest is polled.** Signals without room are read one after the other with
  SHORT_UPLOAD, like signals without a rate. The recorded decode context names
  them, so a replay has their values too. The state of the ECU says how many
  there are.
- **Values of 8 bytes** (`double`, 64-bit integers) fit neither into a packet nor
  into an answer of Classic CAN. They are left out with this reason; the others
  are measured.

Bounds that remain protect memory, not the measurement: 256 signals per plot or
value display, 1024 different shown signals, 4096 values added in one step and
64 address ranges, 256 named rates and 65,536 signals with their own rate per ECU
file.

Evidence: unit tests of packing, trimming and refused allocations
(`dynamic_daq.rs`); the whole path against the simulated ECU with DAQ memory for
one packet and for none, live and replayed (`virtual_xcp.rs`).

## Remaining scope

Shared sample publication, persisted per-ECU project configuration
including maps, A2L-based EPK import, event name upload, physical ECU
qualification, synchronized clock and common recording/Graphics/Numeric
subscriptions remain open. No requirement promoted.
