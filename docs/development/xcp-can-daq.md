# XCP CAN/CAN FD predefined DAQ lists

**Owner:** `feat/xcp-can-daq`. Requirements-first headless increment;
REQ-XCP-003, REQ-XCP-001/007/008, REQ-XCP-ELF-006 and REQ-TIME-001.
Ethernet is deliberately outside this task.

## Supported workflow

1. CONNECT must advertise the DAQ resource. Discover processor and
   resolution properties; validate the immutable predefined ODT layout
   against the ECU's actual configuration (not inferred from ELF).
2. The decoder accepts only byte-address-granularity, absolute ODT PID,
   dense scalar-entry lists, explicit negotiated entry widths and a
   supported timestamp profile. Validate list/ODT counts and DTO size
   before transmission. Construct it from trusted matching resource
   snapshots. Start needs a current GET_DAQ_PROCESSOR_INFO reply and an
   immediately preceding matching GET_DAQ_LIST_MODE reply: predefined,
   acquisition rather than STIM, PID present, inactive, not selected,
   expected event, prescaler and timestamp mode.
3. START_STOP_DAQ_LIST (start or stop) uses the same CalibrationSession,
   CanCalibration, CanHost, central TX scheduler, live arm revision,
   adapter-report and timeout path as ordinary XCP commands. Negative
   ECU replies retain the exact command and NRC; no retry or fallback.
   No target memory is written by these commands.
4. After the confirmed start reply, install FIRST_PID plus ODT index,
   checking collisions and reserved PID range. The decoder consumes the
   original CanHost notices. DTOs never satisfy a pending CTO. Frames
   received before the start ACK or after the corresponding stop ACK
   do not publish samples. Unknown PIDs are explicit diagnostics, not
   inferred measurements; another list may be awaiting a start reply.
5. Every accepted DTO retains the original CAN observation, source,
   channel, raw timestamp, list/event/ODT identity and any first-ODT ECU
   clock counter, width, timestamp unit code and ticks. Typed sample
   iteration is allocation-free. Raw values preserve exact integer and
   float bits; physical conversion uses existing metadata semantics and
   reports nonfinite/inexact values separately. CAN padding is ignored
   only past the validated logical data extent.

The ECU clock remains a raw wrapping counter, not a synchronized host
clock. There is no cross-ODT cycle assembly or interpolation. Overload
PID MSB/event, malformed matching frame, truncation, session termination,
and explicit capture/artifact invalidation fence all samples. PIDs are
not reused within the decoder. Caller must invalidate on all CanHost
failures, capture gaps, scheduler stop, resource or route replacement;
a new decoder requires a drained, synchronized transport boundary.
A host stop/timeout does not prove that the ECU stopped streaming.
The worker must report uncertain ECU state and arrange explicit recovery.

## Traceability

| Requirement | Implemented evidence | Status |
|---|---|---|
| REQ-XCP-003 | Predefined list discovery/start/stop, typed CAN/FD DTO and ECU timestamp | Partial; CI pending |
| REQ-XCP-001/007/008 | Shared scheduler/route integration, multi-list collision checks, exact source/channel and endpoint | Partial; CI pending |
| REQ-XCP-ELF-006 | ECU capability/entry/timestamp validation before activation; no inferred addresses or implicit pointer DAQ | Partial; static layout supplied externally, CI pending |
| REQ-TIME-001 | Raw ECU clock separated from preserved CAN timestamp | Partial; no clock correlation |

Eight dedicated integration tests plus one actual CanHost/scheduler
fixture cover command evidence, negative/malformed replies, endianness,
Classic/FD payload/padding, independent list IDs, capture loss and
overload, and verified start/stop with early DTO and buffered ACK.
Use exact-head Windows/Linux workspace formatting, Clippy, build and
all-target tests; no local Rust toolchain available. Native desktop
verification and hardware qualification remain separate gates.

Protocol reference: ASAM MCD-1 XCP protocol layer, GET_DAQ_PROCESSOR_INFO,
GET_DAQ_RESOLUTION_INFO, GET_DAQ_LIST_MODE, START_STOP_DAQ_LIST,
absolute ODT identification and DAQ timestamp/overload fields.
See https://www.asam.net/standards/detail/mcd-1-xcp/wiki/.
No external code copied; no dependencies added.

## Remaining work

Dynamic DAQ allocation and WRITE_DAQ configuration from resolved
ELF/DWARF measurements, event discovery, additional identification modes,
timestamps synchronized with other signals, multi-ODT cycle semantics,
actual desktop capture worker integration, measurement selection, Graphics
and recording integration, project persistence and physical ECU tests.
No requirement status promotion; reconcile shared status/backlog only
after verified main integration.
