# XCP Calibration and CANopen Network Management

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Revision:** 0.7 · **Status:** Accepted long-term product scope, proposed detail

## Accepted requirements

| ID | Proposed priority | Status | Requirement |
|---|---|---|---|
| REQ-XCP-006 | P2 | Accepted | Provide automated XCP calibration workflows in addition to a professional interactive calibration workspace. |
| REQ-XCP-007 | P1 | Accepted | Manage multiple XCP ECU sessions, ELF/DWARF artifacts and optional A2L descriptions. ELF-based sessions use automatic ELF-build-to-ECU identity compatibility checking and can run without A2L. Optional versionable metadata supplies semantic and protocol facts. Multiple independently configured A2L-only sessions remain supported (owner clarification 2026-12-05). |
| REQ-OPEN-006 | P2 | Accepted | Provide a graphical CANopen network-management workspace for discovering, monitoring and configuring nodes. |

## Proposed requirements

| ID | Status | Requirement |
|---|---|---|
| REQ-XCP-008 | Accepted | Each XCP session is linked to a specific logical transport endpoint, ELF artifact and/or optional A2L description, optional metadata and identity-matching status. |
| REQ-XCP-009 | Accepted | Compatibility checking uses available ECU identification/fingerprint and ELF build identity or applicable optional A2L version metadata under an explicitly configured identity contract; inconclusive results are distinguished from confirmed mismatches. |
| REQ-XCP-010 | Accepted | Automated calibration has limits, validation, progress reporting, write permissions, dry-run/simulation where feasible and rollback only when supported by the ECU. |
| REQ-XCP-011 | Accepted | Calibration objects, curves and maps expose raw and physical representation, conversion and write/compare status. |
| REQ-OPEN-007 | Accepted | CANopen nodes are discovered and shown by Node-ID with NMT state, Heartbeat, PDO/SDO activity, EMCY and available EDS/DCF mapping. |
| REQ-OPEN-008 | Accepted | Configuration changes via SDO/NMT are gated by explicit transmission authorization, device capabilities and known operational state. |
| REQ-OPEN-009 | Accepted | Network management supports save/restore configuration only when supported by the device; changed settings and errors are auditable. |

## Acceptance criteria

- [ ] Open two different ELF artifacts with independent optional metadata and two XCP sessions; bind each to its own ECU and retain independent measurements/calibrations.
- [ ] Validate matching, mismatched and unknown ECU/ELF build identities; unknown never masquerades as verified-compatible.
- [ ] Exercise optional A2L import independently and alongside ELF; report conflicting structural facts, without requiring A2L or generating it on build.
- [ ] Run a simulated calibration script with range checks, traceable changes and failed-write handling; a failed validation blocks unsafe writes.
- [ ] Display a simulated CANopen network with at least two nodes, NMT states, Heartbeat and EMCY details.
- [ ] Configure an Object Dictionary value through authorized SDO, observe the result, and test timeout/abort handling.
- [ ] Disconnect a node during configuration; no false success state is displayed.

## Scope and open decisions

- Which ECU identity mechanisms and ELF fingerprint contracts are authoritative; which optional metadata naming/conversion/version features are supported, and what to do when metadata is missing.
- Automatic optimization/calibration strategy, deterministic results, simulation support and safe write sequencing.
- CANopen CiA 301 versus future CANopen FD/profiles, node scanning policy and commissioning workflows.

## CANopen management follow-up (owner direction 2026-12-09)

The management workflow shall distinguish virtual and physical networks;
allow an explicit node target or a channel-wide NMT broadcast; bind EDS/DCF
descriptions to logical channel and Node-ID; persist portable references in
the project; and present searchable typed OD read/write controls. Apply
REQ-OPEN-006/007/008/009 without weakening host authorization, known device
state, readback and persistence evidence. No TX consent is project-persistent.
Implementation acceptance remains open for real-bus broadcast, multi-channel
SDO and end-to-end project restore. See the CANopen plugin development notes.

## Owner-approved XCP workspace follow-up (2026-12-15)

See [REQ-XCP-UX-001–019 and REQ-GIT-011–015](xcp-workspace.md) for accepted modular widget, hierarchical search, calibration, mixed measurement, recovery and Git-friendly configuration requirements. Existing XCP requirements and CANopen scope remain intact.
