# Passive ISO-TP decoding and bounded receive reassembly

Historical handoff for the original passive implementation (#107). The current
source and tests have moved to `crates/canexus-plugin-isotp`; see
[standalone plugin migration](isotp-protocol-plugin.md) for the current boundary.

## Scope and ownership

Independent headless CAN transport increment. The branch owns only
`crates/canexus-core/src/can.rs` (module declaration),
`crates/canexus-core/src/can/isotp.rs`, `crates/canexus-core/tests/isotp.rs`,
and this handoff. No change to session, event, HAL, GUI, DBC, statistics,
workspace manifests, lockfile, shared backlog or status. No existing DEV task
or product requirement is marked Done/Verified.

The passive observer recognizes the four PCI types, normal or explicitly
prefixed addressing, Classic CAN and CAN FD length encodings, 12-bit and 32-bit
first-frame lengths, modulo-16 sequence numbers and flow control metadata.
It preserves reserved separation-time codes rather than assigning a timing
policy. The original CAN frame remains immutable. Padding bytes are excluded
from completed application messages; padding content is not validated.

A caller-owned slice limits each reassembler's memory; no heap allocation
occurs in either decoding or reassembly. An untrusted announced length is
checked before copying. The caller must route by source, channel, direction and
session generation; the receiver additionally checks the full typed CAN ID and
optional address byte. Incomplete messages are explicitly discarded on
malformed routed frames, sequence/length/format errors or caller reset. A
valid new start reports replacement of an incomplete message. A borrowed
completed message cannot outlive mutable access to the receiver.

## Traceability

| Requirement | Implemented evidence | Remaining scope |
|---|---|---|
| REQ-DIAG-001 (Proposed) | Borrowed PCI decoder and bounded passive reassembly; integration tests cover Classic/FD, addresses, sequence rollover, malformed input, capacity and interruption. | Active sender, timeout scheduling, flow control generation and session integration; independent conformance tests. |
| REQ-DIAG-004 (Proposed) | Typed PCI/flow-control metadata with unmodified input frames. | Correlated raw and interpreted diagnostic service views. |
| REQ-DIAG-007 (Accepted) | Read-only application bytes for a future raw service view. | UDS interpretation, service browser, authorization and native acceptance. |

Protocol reference: [Linux ISO-TP documentation](https://docs.kernel.org/networking/iso15765-2.html).
No claim of ISO 15765-2 compliance or hardware validation is made.

## Verification

Twelve integration tests are provided, including a complete 4096-byte transfer
and rejection of a consecutive CAN FD frame exceeding the first wire length. Local Rust/Cargo/Rustfmt are unavailable
in the implementing environment; GitHub Actions on the exact PR head must
verify formatting, Clippy, build and tests on Windows and Linux. The receiver
does not send frames or access hardware. Active timing and padding-policy
validation belong to a future transport/session integration. Do not mark the
requirements complete based on these tests alone.

After integration, reconcile this handoff with the then-current shared
BACKLOG.md and STATUS.md rather than overwriting concurrent updates.
