# Protocols & Description Formats

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Status:** Accepted (owner review 2026-12-16) except REQ-OPEN-005 · **Revision:** 0.8

## Shared principles

Transport layers, protocol state machines, configuration models, ECU resources and views are separate modules. Protocols consume shared capability-based transport/session services rather than opening hardware directly. CAN protocol plugins use the CAN transport; future Ethernet-based protocols use an Ethernet transport without being represented as CAN frames. Protocol features are exposed through services that remain testable without the UI.

See [Multi-network Extensibility](09-network-extensibility.md) for future Ethernet and [Unified Signal Explorer](07-signal-workspace.md) for module-specific object semantics. Script APIs per module are specified in [Scripting](08-scripting-automation.md).

## Network descriptions (DBC)

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-DBC-001 | P0 | Accepted | Import DBC files by relative project reference. |
| REQ-DBC-002 | P1 | Accepted | Decode/encode signals including bit order, signedness, scaling, multiplexing and value tables. |
| REQ-DBC-003 | P1 | Accepted | Show message/signal browser, search, description and source file locations. |
| REQ-DBC-004 | P2 | Accepted | Detect/report invalid or conflicting definitions without blocking unrelated networks. |
| REQ-DBC-005 | P2 | Accepted | DBC files are read-only initially; a DBC editor is planned for a later milestone. |

## Diagnostics (ISO-TP and UDS)

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-DIAG-001 | P1 | Accepted | Provide standalone ISO-TP transport handling with configurable addressing and flow control. |
| REQ-DIAG-002 | P1 | Accepted | UDS service framework with request/response handling and configurable timeouts. |
| REQ-DIAG-003 | P1 | Accepted | Diagnostic sessions, Tester Present, Read/WriteDataByIdentifier and DTC operations. |
| REQ-DIAG-004 | P1 | Accepted | Show raw UDS/ISO-TP frames and interpreted service results together. |
| REQ-DIAG-005 | P2 | Accepted | Security Access through a configured authorized provider; sensitive secrets do not enter versioned ECU project files. |
| REQ-DIAG-006 | P2 | Accepted | Reusable diagnostic sequences and automation with explicit bus-transmission authorization. |

## XCP measurement and calibration

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-XCP-001 | P1 | Accepted | XCP on CAN with an independent transport abstraction. |
| REQ-XCP-002 | P1 | Accepted | Load referenced ELF/DWARF and optional versionable symbol/semantic metadata to expose measurement and calibration objects; support optional A2L import for interoperability; no A2L file is required for the ELF workflow (ADR-007). |
| REQ-XCP-003 | P1 | Accepted | DAQ measurement and synchronized visualization with other CAN signals. |
| REQ-XCP-004 | P1 | Accepted | Calibration read/write workflows with visible state, validation and operator safeguards. |
| REQ-XCP-005 | P2 | Accepted | XCP on Ethernet via an additional transport plugin. |

## CANopen

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-OPEN-001 | P1 | Accepted | Provide CiA 301 CANopen node state, NMT, Heartbeat and error monitoring. |
| REQ-OPEN-002 | P1 | Accepted | SDO upload/download with explicit timeout and abort-code diagnostics. |
| REQ-OPEN-003 | P1 | Accepted | PDO and EMCY decoding; expose device Object Dictionary. |
| REQ-OPEN-004 | P1 | Accepted | Parse EDS/DCF resource files referenced from the ECU project. |
| REQ-OPEN-005 | P2 | Proposed | Support active device configuration/commissioning and CANopen profiles to be selected. |

## Open decisions

Precise supported UDS service list, addressing modes and diagnostic database formats; ELF/DWARF and optional A2L coverage, metadata schema and calibration safety; CANopen devices/profiles and CANopen FD; write-access defaults for all active operations.

## v0.6 DBC requirements

| ID | Status | Requirement |
|---|---|---|
| REQ-DBC-005 | Accepted | Initial DBC support is read-only; a DBC editor is planned for a later milestone. |
| REQ-DBC-006 | Accepted | Default interpretation of colliding CAN identifiers follows configurable DBC priority order. |
| REQ-DBC-007 | Accepted | Additional applicable DBC interpretations can be enabled/disabled and filtered independently. |
| REQ-DBC-008 | Accepted | Decoding tracks channel/network, standard/extended ID, DBC source and definition, avoiding ambiguous identity. |

Acceptance: load two DBCs defining CAN 0x123 differently; first wins as default and both interpretations remain available; disable the first to select the next enabled one; reverse order to change default; neither activity alters original frames or DBC files.



## v0.7 protocol feature extensions

- **UDS:** structured service browser with raw mode, long-term ODX/PDX/CDD/vendor descriptions, extensible flashing framework and stateful virtual UDS ECU.
- **XCP:** automated calibration workflows; multiple ELF artifacts and ECU sessions with explicit identity/version compatibility results.
- **CANopen:** graphical node discovery and network-management workspace.

These product features are Accepted; their details and milestone allocations are defined in [Diagnostics/Flashing/Simulation](13-diagnostics-flashing-simulation.md) and [XCP/CANopen](14-xcp-canopen.md). The existing base protocol requirements remain applicable. No unvalidated claim of complete support for arbitrary vendor file versions or ECU flashing recovery is made.


## J1939 Classic CAN (accepted integrated scope)

The existing trusted internal passive protocol plugin remains receive-only. A project must explicitly enable J1939 on a logical CAN channel; arbitrary extended CAN traffic is not automatically classified as J1939. Owner direction 2026-12-16 ([DEV-DEC-046](../development/DECISIONS.md)) limits specialized UI to Network Explorer and Diagnostics and extends the ordinary Trace and Interactive Generator. Active requests and diagnostic resets are separate authorized service operations; DEV-DEC-021/027, REQ-TX-020–028 and REQ-NET-014 remain applicable.

| ID | Priority | Status | Requirement / acceptance |
|---|---|---|---|
| REQ-J1939-001 | P1 | Accepted | Decode and encode 29-bit identifiers with canonical PDU1/PDU2 PGNs, priority, source and destination; verify identifier round trips and reject invalid inputs. |
| REQ-J1939-002 | P1 | Accepted | Provide bounded passive J1939-21 BAM reassembly; verify exact payload, parallel senders, maximum size, timeout, malformed sequence and capture-loss invalidation. |
| REQ-J1939-003 | P1 | Accepted | Decode global Address Claimed NAME, requested PGN and DM1 modern DTCs, retaining original capture provenance and reporting unsupported encodings. |
| REQ-J1939-004 | P1 | Accepted | Expose route-scoped J1939 via the protocol host, with independent lifecycle and no transmit authority; verify discovery, disabled and stale handles and foreign-route exclusion. |
| REQ-J1939-005 | P1 | Accepted | Integrate explicit logical-channel configuration, passive live/replay/Trace inspection, PGN-aware DBC/SPN definitions and diagnostic views; verify independent sessions and Windows/Linux workflows. |
| REQ-J1939-006 | P2 | Accepted | Provide passive destination-specific RTS/CTS analysis, address-management and active requests; active operations only through authorized service and scheduler contracts. Qualify protocol timing and hardware interoperability separately. |

### Integrated desktop and active operations (owner-confirmed 2026-12-16)

| ID | Priority | Status | Requirement / acceptance |
|---|---|---|---|
| REQ-J1939-007 | P1 | Accepted | Offer only J1939 Network Explorer and J1939 Diagnostics as specialized catalog widgets. Network Explorer lists observed route-scoped source addresses (including ordinary PGN traffic without a NAME), known NAME/address claims, moves, conflicts, Cannot Claim, last observation and evidence quality; explicit requests for Address Claimed and selected-ECU PGNs (including VIN and Component ID) use the shared request service. Diagnostics displays independently observed DM1/DM2 lists, lamps/flash, DTC fields, timestamps and quality. No separate workspace, PGN Explorer, Transport Monitor, Diagnostic Timeline UI, protocol-specific Inspector or forced selection coupling. Verify two independent docked/floating instances, save/reopen, minimize/restore and no implicit transmission. |
| REQ-J1939-008 | P1 | Accepted | Interpret J1939 in the ordinary Trace (Semantic/Combined, existing modes); decode protocol headers and known control/diagnostic PGNs in Core, use the common DBC codec with explicit route-scoped canonical PGN lookup and resource priorities for application signals, with raw fallback. Show passive BAM/RTS/CTS interpretation and reassembled payloads inline, linked to exact original retained frames when available; never fabricate CAN frames, priorities or missing telemetry. Verify mixed CAN/J1939, PDU1/PDU2, conflicting resources, capture loss, malformed/incomplete transport, source navigation and live/replay/offline isolation. No separate J1939 Trace profile or capture history. |
| REQ-J1939-009 | P1 | Accepted | Interactive Generator offers J1939 PGN Request (59904/0xEA00) from numeric PGN or applicable DBC definitions, explicit source identity, logical channel and addressed/global destination, encoded-frame preview, one-shot or explicitly started cyclic requests for approved read-only PGNs. Use the existing scheduler/owner identities. Unknown or state-changing requests are not assumed read-only; protected operations require exact current authorization; DM3/DM11/DM22 are never cyclic. Validate canonical PGN/address/priority, source claim and conflicts, stop/revoke, no auto-start on restore/duplicate/reconnect, and virtual request/response cases. |
| REQ-J1939-010 | P1 | Accepted | Diagnostics exposes explicit DM1/DM2 requests, DM3 (65228) and DM11 (65235) list reset via Request, and DM22 (49920) individual active/previously active DTC clear/reset with its own response semantics. Default to selected ECU; global reset only where supported, with explicit scope confirmation and protected authorization. Verify negative/positive acknowledgement, access denial, timeout, malformed/foreign/stale responses and no inferred list clearing; new observed DM1/DM2 evidence alone changes displayed lists. Support active RTS/CTS receiver participation only for an explicitly authorized local endpoint/session, never foreign transfers; common scheduler and Stop all apply. No direct hardware access or ECU reboot implied. |

The scope decisions above refine REQ-J1939-005/006, not the general Trace, Signal Explorer, measurement, DBC or security requirements. Existing generic capabilities may be reused without creating J1939-specific parallel surfaces. New design references are illustrative; implementation and qualification remain separate. See [integration design](../design/j1939-integrated.md) and [DEV-045](../development/DEV-045-j1939-integration.md).

J1939-22/CAN FD, ETP, the full J1939-73 diagnostic catalogue and licensed SAE Digital Annex data remain outside this scope.
