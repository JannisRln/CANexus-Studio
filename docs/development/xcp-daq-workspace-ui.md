# XCP workspace — DAQ draft, link check and packet inspection

Owner branch: `feat/xcp-daq-workspace-ui`. DEV-025/029, REQ-XCP-003/007/008,
REQ-XCP-ELF-006, REQ-WORK-002/009 and ADR-007/010/013. This increment
extends the project-owned XCP widget. Only the explicit physical link check uses the capture worker for XCP transmission.

## Workflow

1. Open a project with an ELF resource. The XCP page offers DAQ setup and
   Packet monitor tabs. The existing `builtin.xcp.monitor` configuration
   remains compatible; old saved titles are preserved. Specify CAN IDs,
   channel and optional source ID. Source is mandatory for an exact route;
   an empty source is explicitly a passive multi-source monitor only. Choose
   from observed source/channel pairs. Source IDs remain runtime-only; a
   portable logical project channel is selected separately and does not imply
   a verified hardware mapping.
2. Select a present project ELF and inspect a case-sensitive search page.
   Indexing uses the existing bounded project ELF snapshot, DWARF parser
   and exact qualified selector resolver on a resource worker, with no GUI
   filesystem access. Two concurrent inspections maximum, 64 results per
   page, 32 draft selections, 12 KiB widget configuration. Missing,
   unsupported, ambiguous and non-UTF-8 selections are diagnosed.
   Results remain offline artifact facts, never verified ECU bindings.
3. Add supported static scalar roots, reorder/remove, validate persisted
   selectors against the selected firmware. Unknown selections stay visible.
   No pointer dereference, address export or inferred event period.
4. Enter explicit event/list IDs, prescaler and hypothetical MAX_DTO/clock
   width. Inspect estimated absolute-PID ODT placement and logical offsets,
   with no split scalar and explicit failure when the timestamp prevents the
   first entry from fitting. The preview is not an ECU's predefined layout
   and must never be supplied to the DAQ decoder as such.
5. Save layout stores only the portable selection and assumptions in the
   existing project manifest widget configuration. No target commands,
   permission, build addresses, cache, measured values or runtime state
   are saved. The packet view keeps source-local sequence and timestamps,
   labels possible CTO/event/service/DTO packets without claiming decoded
   samples, and reports capture loss and bounded current-page coverage.

## Remaining production gates

Persistent multi-ECU capture worker / XCP host integration, confirmed ECU identity,
negotiated DAQ/event discovery, dynamic allocation and WRITE_DAQ, exact
predefined layout ownership, verified live sample delivery and shared
Graphics/Numeric/recording subscriptions are not implemented here.
Nested member/array selection, optional A2L, shared per-ECU configuration
and physical ECU qualification remain open. No new requirement status.

## Verification

Desktop unit tests cover actual portable DWARF fixture inspection, resource
replacement refusal/reload, runtime-only source IDs and duplicate isolation,
legacy JSON, source-qualified route validation,
ODT byte-budget preview, unverified packet classifications and portable
selection round-trip/duplicate rejection, plus egui rendering of empty,
loaded and packet states in both themes with the actual resource worker.
Windows/Linux workspace and
native desktop CI required. Manual/native feature-specific accessibility
and large-ELF response-time qualification remain separate gates.

## Troubleshooting the offline workspace

- Packet monitor works without firmware. Enter distinct hexadecimal master and
  slave IDs (0–7FF or 0–1FFFFFFF with Extended ID). Capture source is decimal.
  A blank source includes all sources on the selected channel.
- If the table is empty, check the current raw page first. Observed routes
  selects a source and channel together. The monitor checks ID format and then
  the two identifiers within that selection. These hints describe the page
  only and cannot establish whether the ECU is online.
- In DAQ setup, search for a case-sensitive part of a variable name. Press
  Enter or choose Inspect ELF to start at the first page. Editing the filter
  keeps previous results visible and pauses pagination. Show all clears the
  filter and reloads the first page without clearing the DAQ draft.

## Virtual ECU exercise

The offline draft check points to the first missing input or packing problem.
A complete draft does not establish a physical connection. Open **Virtual ECU**
from the check or the widget tabs. No project, ELF or CAN route is required.

1. Choose **Connect virtual ECU**. Confirm that the virtual connection is
   identified in the toolbar and the virtual MAX_CTO and MAX_DTO are 8 B.
2. Choose **Read sample**. The built-in read-only example returns 1500 rpm
   through a single XCP SHORT_UPLOAD. It is a fixed fixture, independent of
   selected project variables and live DAQ.
3. Expand **Test connection loss** and choose **Simulate lost reply**. The
   GET_STATUS response is dropped. Verify the stale sample disappears.
4. Choose **Reset simulation**, reconnect and read again. **Disconnect**
   clears the sample. Duplicating or reloading a widget starts disconnected.

This exercise uses the core VirtualLink entirely in memory. It sends no
CAN traffic and cannot qualify a hardware connection, mapping or timing.

## Passive signal preview

Use **Signal preview** with an existing capture or replay and a known
absolute-PID layout. Choose a single observed source and channel, enter the
master and slave IDs and select the correct ID format. Set CAN FD for FD
traffic. Only received data frames from the slave endpoint are considered.
The preview sends no commands and does not start DAQ.

Enter the PID (00 through FB), byte offset from the start of the packet,
scalar representation and byte order. Offset zero is the PID. Include any
timestamp bytes in the offset. Verify the field against the actual layout
because padding cannot be distinguished from data. For example, a Classic
CAN payload of 07 01 02 with PID 07, offset 1 and U16 shows 513 in
little-endian order and 258 in big-endian order.

The plot uses up to 256 matching packets on the current raw page. Hover for
the source sequence and raw value. Gaps represent short packets or non-finite
values. Packet spacing is ordinal. No sample rate, ECU identity, engineering
unit or negotiated layout is inferred. Preview settings are temporary per widget.

## Physical connection test

**Bench feature awaiting hardware qualification.** The Connection test tab
requests one temporary Classic CAN session. It sends CONNECT and, after
a valid positive reply, DISCONNECT. It does not configure DAQ, read memory,
verify a firmware identity or grant calibration permissions.

- Use a fresh measurement on one exclusive TX-enabled physical channel
  with controller health reports and hardware TX echo. Choose the exact
  source, channel, master ID, slave ID and 11-bit or 29-bit format. Confirm
  exclusive access and check the displayed route before pressing Test.
  Other active TX jobs or preceding transmissions prevent the check.
- The capture worker checks the generation and exact diagnostic operation
  against the application service, waits for 250 ms of route silence and
  requires a fresh driver drain. Both commands use the central scheduler.
  Each exchange requires adapter acceptance, the matching hardware TX echo,
  a single matching RX reply and a drained receive queue. The check times
  out after two seconds per phase. It never retries.
- Stop all transmissions also cancels this check. On missing echo, loss,
  ambiguous traffic, timeout or cancellation the ECU may still be connected.
  Verify the device state independently before starting another capture.
  A frame already handed to a driver cannot be recalled.
- A successful result reports the negotiated protocol and payload limits
  for the recorded route. The session has ended. The grant, result and
  confirmation are excluded from project layout persistence.
