# J1939 passive protocol plugin

> Historical implementation evidence. The owner-confirmed target scope is now [REQ-J1939-007–010](../requirements/04-protocols.md) and [DEV-046](DEV-046-j1939-integration.md). The private window/traffic/history UI is not the target; preserve applicable bounded Core evidence and passive authorization. Active operations belong to the separate checked service.

Branch: feat/j1939-passive-plugin. Status: partial implementation on branch.
Core baseline verified on Windows/Linux at 47b9dfc; subsequent changes
require exact-head CI. Offline CLI implemented; no desktop or public ABI.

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
| REQ-J1939-001 | Header/Pgn validation and round-trip fixtures; baseline CI passed | Latest-head CI, formal acceptance |
| REQ-J1939-002 | Interleaved and 1785-byte BAM, malformed sequence, resource cap, timeout/loss fixtures; baseline CI passed | Latest-head CI, throughput and wire interoperability |
| REQ-J1939-003 | NAME inventory, Request PGN, DM1/DM2 lists and bounded diagnostic snapshots | Latest-head CI, additional DM messages |
| REQ-J1939-004 | Typed factory, lifecycle, offline CLI and authorized live-feed bridge | Latest-head CI, production owner registration and session lifecycle |
| REQ-J1939-005 | PGN-aware DBC, logical payload decode, offline CLI reports | Latest-head CI, project config, Trace/live/replay, SPN validity, UI |
| REQ-J1939-006 | Passive RTS/CTS, CTS hold/rewind, EOM ACK, abort and NAME evidence | Latest-head CI, authorized active operations, hardware qualification |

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
loss and invalid sequence discard partial state. CTS hold and explicit receiver-requested retransmission of an already
observed packet range are supported.
The 750/1250 ms deadlines are passive inactivity bounds, not a complete
SAE timing conformance claim. No automatic CTS, ACK or abort is sent.
The directed success/hold, rewind and rejection/abort fixtures extend REQ-J1939-006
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

## Offline application integration

The previous head 47b9dfc passed all Windows/Linux CI jobs (run 48153933943).
The new CLI command j1939 monitor LOG --source N --channel N [--dbc FILE]
opens an explicit registry instance, streams decoded PGNs and DM1/DM2 DTCs,
optional PGN DBC signals, and final NAME observations. Uses existing ASC,
BLF, MF4 and PCAPNG readers, without writing input or starting a device.
Reader skips invalidate partial transports before the next returned frame;
end-of-file skips mark retained claims uncertain. Invalid, expired or
incomplete evidence returns nonzero. No capture-loss guarantee is implied
for file formats without loss metadata. Four process fixtures exercise ASC,
route selection, DBC, DM1/DM2, incomplete transport and reader skips.
DM2 uses PGN 65227 and the existing modern DTC layout (see MicroControl
J1939 diagnostic documentation https://microcontrol-germany.github.io/j1939-stack/j1939__diag_8h.html).
REQ-J1939-003/005 partial; no live capture, desktop, active TX or requirement
promotion. New head CI pending.

## Diagnostic inventory increment

The monitor retains at most two complete lists (DM1/DM2) per legal source
address, with original NAME association when unambiguous, wire order,
provenance, observation age, lamps and DTCs. Empty DM1 replaces only the
active list; DM2 never clears DM1. Capture loss, address moves/conflicts,
invalid list and failed/expired transport mark evidence uncertain rather
than inventing a state transition. The CLI outputs end-of-log snapshots.
The ASC skip fixture now uses a supported reader skip (classic DLC 9),
while a separate fatal malformed-ID fixture verifies nonzero exit and no
partial transport output. This distinguishes reader errors from skipped
items without changing the existing ASC reader contract.

Two core fixtures exercise list independence, loss, revalidation, malformed
DM and NAME reassignment. REQ-J1939-003 remains partial: no active diagnostic
requests, time-based liveness or SAE Digital Annex metadata. CI pending.

## Directed transport retransmission

An explicit CTS rewind at a block or ACK boundary discards the previously
buffered suffix and replaces it with the newly granted DT packets. No
forward skip, unsolicited duplicate, excessive CTS window or mid-block
rewind is accepted. A complete replacement still requires EOM ACK.
Two focused fixtures cover a corrected retransmission and a rejected gap.
Full SAE retry-count and timing conformance remain unqualified.

## Authorized live-feed adapter

The J1939 functional host adapter declares only ReceiveCapture and uses
borrowed typed CAN batches bound to one exact service session and source.
The owner registers a factory, grants the source via Host, subscribes and
polls on a worker. Queue loss watermarks fence queued older frames; source
sequence gaps conservatively invalidate state. A foreign route does not
publish messages. Clock discontinuities or regressing sequence fail closed.
The sink receives complete borrowed messages and one bounded inventory view
per delivery; it owns any presentation retention. Explicit close invalidates
evidence. The adapter starts no worker, capture or transmission itself.
The real AppService/Host test covers permission refusal, grant, foreign
channel, queue overflow and stale subscription after revocation. Desktop
registration and measurement configuration remain open; the owner must close
instances on stop/reconnect, poll out-of-band health and forward producer
loss even when no batch arrives. REQ-J1939-004/005 partial, CI pending.

## Desktop integration increment

Historical: the window of this section was removed on 2026-12-26. The [J1939 widgets](DEV-046-j1939-integration.md#j1939-widgets-2026-12-26) replace it.

Plugin Manager exposes a separate built-in J1939 Network & Diagnostics
window. The user explicitly selects a source/channel and activates a
read-only subscription to the current capture generation. A dedicated
worker registers the functional plugin, obtains only ReceiveCapture and
polls bounded batches. No native callback executes in the service lock;
only the trusted built-in decoder and its bounded snapshot sink run there.
The GUI receives immutable views and shares unchanged DTC arrays. It can
inspect NAME/address, active and previous lists, lamps, SPN, FMI and
occurrence without reading capture queues. The capture config reserves a
second source consumer and 16 queued plus one in-flight batch of headroom.
Producer loss or a loss not represented in the last callback ends the monitor
conservatively. Close, project change, capture stop and generation changes
retire the worker; no automatic reconnect or transmission. The window is
not a Craft dockable instance; project persistence, native GUI acceptance
and throughput qualification remain open. No requirement promoted.

Two desktop worker tests exercise immutable DTC-array reuse and loss,
real authorized virtual capture alongside the primary Trace subscriber,
and immediate old-view clearing/consumer retirement on capture replacement.
Transport timeout counters represent the last observed timestamp; idle bus
liveness or deadlines are not inferred by the desktop view. The optional
worker lease is bounded to the existing one-hour host limit and must be
explicitly reactivated after expiry. No physical hardware test is claimed.
