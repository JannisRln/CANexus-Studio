# Multi-Network and Protocol Extensibility

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Revision:** 0.7 · **Status:** Mixed: extension goal confirmed, implementation design proposed

## Confirmed direction

CANexus-Studio starts with CAN Classic/CAN FD, but must **not be architecturally locked to CAN**. Later additions may include Ethernet and other networks/protocols. These are extension targets, **not** commitments to ship Ethernet support in the CAN MVP.

## Proposed layering

```text
Workspace / generic event tables / timeline / plots / automation
                           |
           Typed session + event + capability services
                           |
            +--------------+--------------+
            |                             |
       CAN transport                   Ethernet transport (later)
            |                             |
      CAN frames/DBC/ISO-TP        Ethernet frames/TCP/UDP/DoIP (later)
            |                             |
      CANopen / XCP / UDS            SOME/IP, XCP on Ethernet (later)
            |                             |
      CAN adapter plugins              NIC/PCAP adapter plugins
```

Core services own time correlation, session lifecycle, event routing, backpressure and projections for UI consumers. Bus-specific types remain typed; **do not force Ethernet packets into the CAN frame structure**.

## Requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-NET-001 | P0 | Accepted | The architecture shall allow new transport/network types, including future Ethernet, without replacing the entire core or UI framework. |
| REQ-NET-002 | P0 | Accepted | Represent captured data via typed event envelopes containing source, transport type, timestamp provenance, sequence and payload type. |
| REQ-NET-003 | P0 | Accepted | Keep CAN-specific hot-path types efficient; generic abstraction must not force costly per-frame polymorphic allocation. |
| REQ-NET-004 | P0 | Accepted | Transport plugins declare capabilities: capture, transmit, timestamp, filtering, link configuration and errors. |
| REQ-NET-005 | P1 | Accepted | Protocol plugins consume transport/session capabilities via the plugin host and do not directly open OS devices. |
| REQ-NET-006 | P1 | Accepted | Trace, plots, scripts and recording support typed events and protocol-specific columns/decoders without hardcoded CAN-only APIs. |
| REQ-NET-007 | P1 | Accepted | Independent network clock domains expose synchronization state and uncertainty; no false global ordering is implied. |
| REQ-NET-008 | P1 | Accepted | Project config expresses abstract logical networks and mapping to machine-local hardware without embedding machine-specific paths. |
| REQ-NET-009 | P1 | Accepted | Optional modules register protocol-specific inspectors, signal providers, filters, TX tools and scripting namespaces. |
| REQ-NET-010 | P1 | Accepted | Core services and UI remain usable when optional network/protocol plugins are absent. |
| REQ-NET-011 | P2 | Accepted | Add Ethernet interface discovery and PCAP-based packet capture as a separate implementation milestone. |
| REQ-NET-012 | P2 | Accepted | Enable future DoIP, SOME/IP, XCP on Ethernet and TCP/UDP packet inspection via separately scoped plugins. |
| REQ-NET-013 | P2 | Accepted | Support mixed CAN/Ethernet time views when synchronization/provenance is sufficient. |
| REQ-NET-014 | P0 | Accepted | Before stabilizing the public transport/plugin SDK, prove network-independent capture with a deterministic synthetic Ethernet source using the same headless session, capability registration, typed batch routing, bounded memory and consumer contracts as CAN, without requiring physical hardware or changing the CAN frame representation. |

## Synthetic Ethernet architecture gate (REQ-NET-014)

**Decision (2026-12-03):** The synthetic Ethernet source is a mandatory architecture fixture, not a commitment to production Ethernet capture in the CAN MVP. It exposes CAN-specific assumptions early, before external SDK compatibility is promised. DEV-033 owns the proof.

Acceptance criteria (Windows and Linux, deterministic and hardware-free):

- Register and discover the synthetic Ethernet provider using the same host capability contract as virtual CAN. Run both sources concurrently through common start, subscribe, stop and generation-invalidation services.
- Route variable-length Ethernet payloads, including lengths above the 64-byte CAN FD payload limit, without encoding them as CAN frames. Verify exact payload and source/sequence/timestamp provenance through bounded typed batches and a generic paginated event projection.
- Exercise independent consumers including a Trace/query consumer and a recording-contract test sink; verify shared immutable backing without full payload copies per consumer. A test sink is not proof of durable Ethernet recording or file-format interoperability.
- Force overload and a stalled Ethernet consumer; verify byte-based admission includes variable-length backing storage, bounded queues, observable losses and independent CAN progress. Verify memory charges release after the last lease drops and stop/drain is bounded.
- Exercise independent clock domains, preserving uncertainty rather than inventing a synchronized timeline. Verify late results from an old session are rejected.
- Disable the synthetic Ethernet provider; existing CAN capture and queries still work. Existing CAN performance regression fixtures must pass; report comparative throughput, latency and allocation evidence without claiming production Ethernet line rate.

Real NIC/PCAP capture, Ethernet transmission, durable Ethernet recording interoperability and DoIP/SOME/IP/XCP-on-Ethernet remain separately scoped under the relevant requirements. No external ABI or Ethernet packet storage implementation is selected by this gate.

## Architecture verification

1. Implement a synthetic non-CAN event source in tests and route its events through session lifecycle, logging and a generic event view without touching the CAN frame structure.
2. Open an Ethernet-capability-disabled build and verify existing CAN views and project files still work.
3. Confirm that protocol-specific columns are available only for matching event types; unsupported fields display as unavailable, never bogus values.
4. Compare events from two unsynchronized clock domains and verify UI indicates uncertainty.

## Open decisions

Generic event storage/index format, plugin discovery security, priority/order of network types, hardware timestamp sync strategies and future Ethernet licensing dependencies.

## v0.7 timestamp decision

**Accepted REQ-TIME-001:** Use hardware timestamp information when available, with explicit clock-domain and quality metadata. Time correlation must not fabricate a common accurate timeline across unrelated clocks. This governs CAN now and future Ethernet. See [Measurement, Dashboards and Time](12-measurement-dashboard-time.md).
