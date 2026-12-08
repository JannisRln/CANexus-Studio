# J1939 passive protocol plugin — first increment

Branch: feat/j1939-passive-plugin. Status: implemented on branch, verification
pending. Not integrated into the desktop or public native ABI.

The explicit internal factory org.canexus.j1939 is registered by the owner
using Registry::register::<J1939>(). It consumes typed Observed<CanFrame>
on a single capture source/channel, with caller-supplied monotonic elapsed
time and loss watermark. Do not select this decoder implicitly on all CAN
channels. Destroy instances at capture-generation boundaries.

The monitor decodes canonical PGNs and preserves single-frame payloads by
borrowing input. For BAM and directed transport, it allocates at most 1785 payload bytes per
admitted address pair (1–254 configured concurrent transfers, plus map overhead),
rejects over-limit transfers, invalidates malformed/incomplete transfers,
and moves the completed buffer to the caller. The caller must bound retention
of completed messages separately. Expiration uses 750 ms of inactivity; this
is a passive receiver deadline, not proof of strict sender timing compliance.
The first and last observations retain original timestamps and event IDs;
the transported message's priority is unknown. A capture-loss notification
invalidates all partial transfers; raw sequence gaps alone cannot imply loss
because other channels may share a source. No hardware handles, TX grants,
workers, new dependencies or external ABI changes.

## Traceability

| Proposed requirement | Branch evidence | Remaining |
|---|---|---|
| REQ-J1939-001 | Header/Pgn validation and round-trip fixtures | Windows/Linux CI |
| REQ-J1939-002 | Interleaved and 1785-byte BAM, malformed sequence, resource cap, timeout/loss fixtures | CI, throughput and wire interoperability |
| REQ-J1939-003 | Address Claimed NAME, Request PGN, DM1 DTC/lamp fixtures | CI, NAME inventory, additional DM messages |
| REQ-J1939-004 | Typed factory, explicit registration, lifecycle and isolated instances | CI, actual project/session subscription |
| REQ-J1939-005 | Not implemented | Project config, Trace/live/replay, DBC/SPN definitions, UI |
| REQ-J1939-006 | Not implemented | Authorized active operations, RTS/CTS, hardware qualification |

Related partial architecture evidence: REQ-CORE-001/004, REQ-PLG-001/002/005,
REQ-NET-005/009/010. No existing requirement status is promoted. The public
SDK gate REQ-NET-014 and permission decision DEV-DEC-021 are unchanged.

Technical references: Linux kernel J1939 documentation
(https://docs.kernel.org/networking/j1939.html) for PGN and TP concepts;
SAE J1939-73 diagnostic structure as reproduced in UNECE WP.29-140-06e
(https://unece.org/fileadmin/DAM/trans/doc/2006/wp29/WP29-140-06e.pdf).
No licensed SAE Digital Annex tables are bundled. Legacy DTC conversion,
J1939-22, ETP, active TP, address arbitration, full diagnostics and
SPN signal definitions are out of scope.

## Verification

Focused: cargo test --locked -p canexus-core --test j1939_plugin.
Required: locked workspace rustfmt, Clippy, build, tests on Windows/Linux
and project-state CI. Local Rust and GitHub network access are unavailable
in this session. CI must verify the exact PR head before integration.
No completed/Done claim. Reconcile shared BACKLOG/STATUS on main integration
to avoid collisions with existing parallel PRs.

## Directed transport increment

Passive RTS/CTS follows the forward source/destination pair, validates CTS
blocks and waits for matching EOM ACK before publishing the payload. Abort,
loss and invalid sequence discard partial state. CTS hold is supported;
retransmission requests are rejected (strict sequential monitor profile).
The 750/1250 ms deadlines are passive inactivity bounds, not a complete
SAE timing conformance claim. No automatic CTS, ACK or abort is sent.
The directed success/hold and rejection/abort fixtures extend REQ-J1939-006
partially. See Linux J1939 transport documentation for the transport model.

## NAME inventory increment

A fixed 254-address inventory retains the latest observed NAME and event
provenance, records competing claims, removes a NAME's previous address
association when it moves, and records the last Cannot Claim separately.
Loss marks all retained claims uncertain. The inventory is not proof of
presence or a complete arbitration engine; it does not transmit claims.
The NAME field fixture and conflict/move/loss fixture cover part of
REQ-J1939-003/006. No requirement status promoted.

## PGN-based DBC interpretation

Explicitly supplied J1939 DBC sources are indexed by canonical PGN, preserving
source priority, disabled sources, original DBC identifier and observation
provenance. Multiple definitions for one PGN within a single source fail
closed. Standard CAN IDs and extended data pages are rejected. The existing
exact-ID catalog remains unchanged. Shared DBC extraction now supports a
logical byte slice, so multiplexing/scaling can decode reassembled payloads
without inventing a frame, CAN FD DLC or timestamp. Existing DBC parser
limits (64 addressable bytes) remain; full 1785-byte signal definitions and
SAE SPN-specific validity/metadata require further work. Three new fixtures
cover PDU1 lookup, ordering, foreign routes, BAM beyond byte seven and
ambiguous definitions. REQ-J1939-005 remains partial.
