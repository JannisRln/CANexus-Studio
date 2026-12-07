# Experimental native capture ABI 2

In progress in PR #260. The public SDK is not stabilized. No XCP, CANopen,
TX scheduler or GUI implementation changes in this increment.

ABI 1 command-only modules remain supported. ABI 2 adds exactly one
required symbol for a manifest with receive_capture=true:
cx_plugin_capture(handle, const uint8_t *bytes, uint32_t length).
Discovery/health capabilities remain unsupported in native modules.
A receive declaration is not a grant. Host::grant and subscribe_capture
authorize the exact project/session generation/source; the existing
poll_capture checks the live grant before dequeue. Revocation, stop,
pruning, and callback-failure detachment reuse that host path.

## Wire layout

Every integer is unsigned little-endian, with no C/Rust struct layout
or alignment assumption. All reserved bytes are zero. The complete
header is 120 bytes, followed by count records of 60 bytes plus their
original payload. No pointer may be retained by the plugin.

| Header offset | Field |
|---:|---|
| 0 | 4 ASCII bytes CXB2 |
| 4 | u8 transport (1 CAN, 2 Ethernet), three reserved bytes |
| 8 | u64 process-local session generation |
| 16 | u64 subscription identity within generation |
| 24 | u64 source |
| 32 | u32 total events in original batch |
| 36 | u32 first event index in this chunk |
| 40 | u32 event count in chunk |
| 44 | u32 reserved |
| 48 | u64 overflow events |
| 56 | u64 discarded events |
| 64 | u64 received events |
| 72 | u64 pending events |
| 80 | u64 queued batches |
| 88 | u64 queued events |
| 96 | u64 dropped batches |
| 104 | u64 dropped events |
| 112 | u64 peak pending batches |

Counters are cumulative receiver-side snapshots, identical across chunks
from one original batch; they are not per-chunk deltas.

| Record offset | Field |
|---:|---|
| 0 | u64 sequence (source from header) |
| 8 | u32 channel |
| 12 | u8 direction (0 RX, 1 TX) |
| 13 | u8 timestamp origin (0 hardware, 1 host, 2 synthetic, 3 imported) |
| 14 | u8 quality (0 uncorrelated, 1 estimated, 2 synchronized, 3 discontinuous) |
| 15 | u8 reserved |
| 16 | u64 raw ticks |
| 24 | u64 clock domain |
| 32 | u64 resolution numerator in ns |
| 40 | u64 resolution denominator |
| 48 | u32 payload length |
| 52 | u32 CAN arbitration ID |
| 56 | u8 CAN flags (bit 0 extended, 1 FD, 2 BRS, 3 ESI, 4 RTR) |
| 57 | u8 original CAN DLC |
| 58 | two reserved bytes |
| 60 | original payload bytes, no padding |

For Ethernet, all CAN fields are zero. Payload includes exactly the
captured bytes, without inferring FCS/MTU or normalizing the clock.
Classic remote frames preserve DLC with zero stored data bytes.

## Bounded delivery

Each chunk has at most 256 records and 1 MiB total bytes. Oversized
individual payloads or unrepresentable batch counts are rejected before
any callback for that batch. The owner worker converts one borrowed
batch to bounded chunks, one allocation per chunk, never per frame.
Rendezvous channels retain at most one encoded chunk per native worker;
there is no additional backlog. The capture producer and existing
shared batch storage are unchanged. Extra memory is bounded by the
16-worker ceiling and chunk size, not charged to the capture budget.
Every native callback checks a fresh owner approval snapshot. If a
later chunk fails, earlier callbacks may already have processed data:
the host records a failure and detaches that feed without retry or
pretending the batch was delivered. Other feeds and capture stay live.

Native code is still trusted in-process, not sandboxed. A blocking
callback can block the owner worker. No automatic RX grant or native TX
path; #244 owns concurrent TX scheduler withdrawal changes and DEV-017
service-owned TX authorization remains open. Production worker/UI
wiring and process isolation remain open.

## Evidence

Standalone rustc-built ABI 2 fixture validates the actual encoded CAN,
CAN FD, RTR and Ethernet records and counters, reports results through
the same plugin-local command state, exercises exact source/session
authorization, queue overflow, multi-chunk delivery, trust revocation,
callback failure isolation, legacy ABI rejection for receive and missing
symbol cleanup. Unit fixtures exercise byte limits and oversized-event
rejection. Windows/Linux exact-head CI required.

Partial REQ-PLG-003/004/005/007/011, REQ-NET-005/014. REQ-NET-014 remains
the public SDK freeze gate; no task marked Done or requirement Verified.
