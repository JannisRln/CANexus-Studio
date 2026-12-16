# Transmission, Triggers, Logging and Replay

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Revision:** 0.6 · **Status:** Mixed: send modes confirmed, details proposed

## Confirmed decisions

The CAN Analyzer supports **one-shot messages**, **cyclic transmission**, **multi-step sequences**, **sending by signal values** and **triggered operations**. These actions share a controlled transmission engine across GUI, scripts and protocol plugins rather than duplicating scheduling logic.

## TX readiness (owner decision, 2026-12-08)

Measurement Start is sufficient to enable ordinary trusted application TX on configured transmit-capable channels. The host establishes the required endpoint/session authorization internally, only for successfully opened channels. This readiness does not itself enqueue any frame or start a job. Manual send, configured cyclic/sequence/trigger operations and built-in protocol requests use the same scheduler without an additional global Arm TX action. Existing explicit job start conditions remain in effect; opening or loading a project alone never transmits. A deliberately configured measurement-start job can run at measurement start. A distinct confirmation for real-bus replay (REQ-TX-017), operation-specific approvals (e.g. calibration writes or flashing), and client-specific permissions for scripts, external plugins and AI/MCP remain separate from channel readiness and must not be bypassed.

Stop all remains available independently of permissions; it cancels running/pending jobs without requiring a new TX-arm step for a subsequent explicitly requested send. Measurement stop, disconnect, bus-off, project close or invalid session generation revoke affected TX readiness and cancel pending jobs; never restore stale jobs or implicitly retry after a fault. Frames already accepted by a driver may not be recallable. This decision supersedes the manual session-arming and separate physical-channel confirmation defaults of DEV-DEC-016 and the corresponding global arming clauses of DEV-DEC-021. Internal authorization, auditing and scheduler/adapter validation remain mandatory.

Rationale: ordinary CAN analysis and diagnostics should not require redundant interaction after starting a correctly configured measurement; retain explicit transmission intent, read-only operation and ownership boundaries.

## Requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-TX-001 | P0 | Accepted | Send one-shot, cyclic, sequence-based, signal-value-driven and trigger-initiated CAN transmissions. |
| REQ-TX-002 | P1 | Accepted | A Send panel has an editable frame list with channel, ID, CAN/FD flags, DLC/data, enable state and descriptive name. |
| REQ-TX-003 | P1 | Accepted | Configure cyclic interval, initial delay, repetition count, start/stop conditions and scheduling status. |
| REQ-TX-004 | P1 | Accepted | Sequence steps may wait for a timer, matching RX frame, decoded signal expression or protocol response, with timeout/error branch. |
| REQ-TX-005 | P1 | Accepted | Users can edit a DBC signal's physical/raw value and see resulting encoded payload, range checks and DLC/endianness before send. |
| REQ-TX-006 | P1 | Accepted | Scheduler orders jobs predictably with documented timing limits; it never promises real-time guarantees beyond OS/adapter capability. |
| REQ-TX-007 | P0 | Accepted | Distinguish read-only observation from active bus transmission. Active jobs are visible and can be stopped centrally. |
| REQ-TX-008 | P1 | Accepted | Project open does not implicitly start transmissions; explicit enable/start required for automated sending. |
| REQ-TX-009 | P1 | Accepted | TX jobs are stopped or safely disposed on project close, adapter disconnect, script cancellation and ownership loss. |
| REQ-TX-010 | P1 | Accepted | All send operations emit observable TX request/result/error events for Trace and log; display whether timestamp reflects request or hardware confirmation. |
| REQ-TX-011 | P1 | Accepted | Trigger builder combines time, frame, signal, bus error and logical AND/OR conditions. |
| REQ-TX-012 | P1 | Accepted | Trigger actions may bookmark, notify, start/stop logging, start/stop a TX sequence or invoke permitted scripts. Owner change 2026-12-14 (DEV-DEC-034): a trigger may start a project script under the same gates as a manual script start; triggers may also evaluate the frames of an offline replay, but only after the user explicitly enables it (default off), and a replay firing never transmits or records. |
| REQ-TX-013 | P1 | Accepted | Pre-trigger ring buffers preserve configured history and reveal truncation/drop conditions. |
| REQ-TX-014 | P1 | Accepted | Logging and display filters have separately visible and independently configured scopes. |
| REQ-TX-015 | P1 | Accepted | Recorder exposes file path, written events, dropped events, rate and storage errors; writes asynchronously. |
| REQ-TX-016 | P1 | Accepted | Replay offers play/pause/seek/speed and loop over a time range; source timestamps are preserved. |
| REQ-TX-017 | P1 | Accepted | Replay targets a virtual channel by default; transmission to real hardware requires a distinct user-confirmed action. |
| REQ-TX-018 | P2 | Accepted | Users can export selected or filtered trace sections and import supported recording formats (at least the REQ-CAN-014 set: ASC, BLF, CSV, MDF4). |
| REQ-TX-019 | P2 | Accepted | Automation can inject deterministic virtual traffic into a simulation session and capture machine-readable test evidence. |
| REQ-TX-020 | P0 | Accepted | Starting a measurement makes each successfully opened transmit-capable channel ready for ordinary authorized TX without a separate user-visible arm action or per-session physical-channel confirmation. Listen-only, capture-only, unavailable and faulted channels remain unable to transmit. |
| REQ-TX-021 | P0 | Accepted | Interactive Generator (IG) is a normal built-in widget in the common catalog. Add, duplicate, move, float, maximize, redock and restore multiple independently configured instances on arbitrary pages and supported native windows. The legacy Send panel is consolidated into this widget, preserving manual, cyclic, trigger and sequence workflows and existing send-list import/export. |
| REQ-TX-022 | P0 | Accepted | Each IG has a stable project widget identity and independently identified rows/sequence definitions. Use one measurement-owned TX service for IG, triggers, sequences and authorized protocol clients. Runtime identities and statuses cannot collide across widgets or measurement generations. No widget or window owns a scheduler, hardware connection or permission. |
| REQ-TX-023 | P0 | Accepted | Manual CAN/CAN FD frames and DBC-backed rows support explicit one-shot/cyclic start and stop. A validated live signal edit updates a running cyclic job at a defined future dispatch boundary without restarting it, changing other jobs, or emitting partially encoded values. Reject invalid or stale resource revisions visibly; disclose requested versus effective payload and errors. |
| REQ-TX-024 | P0 | Accepted | Moving, docking, floating, maximizing, changing tabs and hiding an IG preserve configuration, identities and running jobs. Removing or explicitly closing an IG instance cancels its owned jobs and invalidates pending starts/references before deletion. Duplication copies only portable definitions with fresh identity and never starts transmission or copies a runtime permission. |
| REQ-TX-025 | P0 | Accepted | Project opening, widget creation, duplication and layout restore are passive. Persist versioned portable manual/DBC definitions, logical channels, signal values and scheduling parameters without runtime handles, running state, readiness or queued commands. Missing or changed DBC resources remain recoverable and cannot transmit by stale or silently substituted bindings. |
| REQ-TX-026 | P0 | Accepted | Measurement Start establishes ordinary authorized TX readiness per REQ-TX-020 without implicitly starting IG jobs. Measurement Stop and global Stop all work independently of widget visibility and queue pressure; cancel active and pending TX across IG, sequence, trigger and authorized protocol producers and prevent stale-generation dispatch. Reconnect or restore must not silently restart jobs. Preserve distinct protected-operation and physical replay authorization. |
| REQ-TX-027 | P1 | Accepted | TX uses the common capture observation, Trace, recording, Signal Explorer and Bus Statistics paths with direction, channel, payload, timestamp quality and request/confirmation/error distinction. Replay of recorded TX remains passive/virtual by default, never a new physical send. No duplicate event injection or counting. |
| REQ-TX-028 | P0 | Accepted | Verify the complete two-IG virtual project journey and fault paths on Windows and Linux with native GUI and deterministic runtime tests. Test overload, disconnect, invalid DBC and cancellation races; report physical hardware, mock and virtual results separately. |

## Interactive Generator integration scope (owner direction 2026-12-09)

IG consolidates the existing interactive Transmit/Send editor, not a second waveform or timer engine. Existing REQ-TX-001–020 remain applicable. REQ-TX-002's Send-panel terminology refers to the IG editor after consolidation. The separate post-v1 waveform generator and XCP-driven generation scope in specification 27 is unchanged. See [integration contract and acceptance matrix](../development/DEV-012-interactive-generator-integration.md).

## Acceptance tests

1. Send a manual frame, start a cyclic frame job, then stop it; verify no later TX jobs execute.
2. Encode a signed/multiplexed DBC signal using defined scaling; verify resulting bytes against known test vectors.
3. Run a sequence that waits on a matching response then times out cleanly on missing response.
4. Apply a display filter; recording remains unchanged until a separately labeled recording filter is enabled.
5. Generate a trigger with 5s pre-trigger history and verify pre-trigger events are present in the file, subject to documented buffer limits.
6. Replay through Virtual CAN without transmitting on any physical interface.
7. Close a project while a script-owned sequence is active and verify its jobs are cancelled.
8. Start a virtual or transmit-capable physical measurement and send a manual frame, cyclic job and built-in protocol request without a separate Arm TX action; verify only the requested traffic is emitted. Starting an idle measurement and opening a project must emit no application-requested frames.
9. In a mixed channel measurement, verify listen-only and capture-only endpoints reject TX while transmit-capable endpoints accept authorized requests. Verify stop, disconnect, bus-off and stale generation reject new TX and cancel pending work; Stop all remains available and a later deliberate send on a healthy running channel needs no re-arm.
10. Verify an unapproved client cannot inherit trusted owner TX permission; physical replay and separately protected operations retain their own approvals. Exercise the same policy in GUI, headless/CLI, scheduler and hardware fixtures on Windows and Linux; qualify real adapters separately.

## Open decisions

Selection and validation of direct-write standard format, send scheduler jitter budgets, trigger expression syntax, and export format order. TX readiness is decided above; implementation and verification are pending.

## v0.6 accepted direct-to-standard recording

| ID | Status | Requirement |
|---|---|---|
| REQ-LOG-001 | Accepted | Recording writes directly to an interoperable standard format, without mandatory conversion from a proprietary native format. |
| REQ-LOG-002 | Accepted | Evaluate MDF4 against CAN/CAN FD data, stream writing, metadata, seek, replay, independent-reader compatibility and future network support. |
| REQ-LOG-003 | Accepted | Bounded asynchronous recorder buffering reports drops/disk errors and keeps memory bounded across long recordings. |
| REQ-LOG-004 | Accepted | Once started, the recorder writes a continuous stream of format-native chunks to the chosen destination. A recording may exceed the configured RAM budget and span multiple GiB. |
| REQ-LOG-005 | Accepted | Users select a recording destination and may configure time- or size-based rollover. Recording storage settings are independent of the temporary Trace cache and its eviction policy. |
| REQ-LOG-006 | Accepted | Starting a measurement supports RAM-only analysis. Temporary disk-backed Trace history and durable file logging are independently optional. Either, both or neither can be enabled. |

Acceptance: record sustained synthetic CAN FD traffic directly to the selected standard; reopen in CANexus and independent compatible software; compare IDs, payloads, flags and timestamps; interrupt recording and verify explicit recovery/error status; filtering only the display does not filter recorded frames. The specific standard and recovery strategy are still open.

## Configurable resource budgets and long recordings

- Provide a machine-local resource profile and show the effective RAM limits for recent history, shared batches and writer buffers. Offer sizing controls and show estimated memory use. Validate combinations against the application-managed budget, with reserved capacity for capture and writing. Apply changes at the next measurement start initially, and show both the requested and active settings while a measurement is running.
- Send recorder batches to a dedicated writer as soon as recording starts. Bound staging by bytes, with a time-based flush for sparse traffic. Track bytes buffered and bytes written separately. Document the selected format's behavior on orderly finalization, abrupt termination and partial files. OS write completion, file-system sync and a finalized recording are distinct states.
- Keep persisted recordings at the selected destination. A separate optional Trace cache spills evicted recent data to disk in the background, under its own byte quota. Removing cache segments leaves durable recordings intact. Show where data is written and why a range is unavailable.
- Verify an 8 GiB or larger recording under a smaller RAM profile. Confirm that the destination grows before Stop, accounted pools stay within their configured limits, and an independent reader can recover every expected record from the finalized output. Exercise optional rollover and verify continuity across segment boundaries.
- Inject destination quota exhaustion, a stalled or failed writer and interrupted finalization. Show the last successfully written range and the incomplete or failed state, preserve completed segments, and keep capture operating within its own limits. Validate recovery against each supported format. Inject temporary cache exhaustion separately and retain bounded RAM history with a visible diagnostic.

## Live capture storage modes (REQ-LOG-006)

Use separate controls for **Trace history** (RAM budget, optional temporary disk quota) and **File logging** (off, manual start/stop, or configured trigger with destination and recording filter). Default a new measurement setup to RAM only with file logging off. Allow multi-GiB RAM budgets. Show the effective settings before Start. An armed trigger waits for its condition before creating output. Keep pre-trigger events in bounded history and report truncation.

| Temporary disk history | File logging | Expected measurement data on disk |
|---|---|---|
| Off | Off | None. Older events expire when bounded RAM history fills. |
| On | Off | Evicted history may spill into the temporary cache. Cache cleanup and quota eviction may discard these ranges. |
| Off | On | Only the user recording and its required metadata. Recent Trace stays in RAM. |
| On | On | Cache extends Trace retention. The recorder writes its selected stream at its own destination with its own retention policy. |

Verify all four modes using isolated cache and recording directories, a fixture larger than the RAM retention limit, and an inventory of files, captured IDs and recorded IDs. With only a trigger armed, verify zero log files before firing. With both features on, filter recording to a subset of IDs and verify the Trace still contains other retained IDs. Stop the recorder during capture, clear the cache and confirm the finalized recording remains readable. Inject a failure at each destination independently and expose the affected service's status. An explicit export of available Trace history records the selected range once and leaves ongoing file logging off if it was off.
