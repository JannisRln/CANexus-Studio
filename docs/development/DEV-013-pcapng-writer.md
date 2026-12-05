# DEV-013 — direct PCAPNG CAN/CAN FD writer candidate

Status: independent format evaluation and implementation on
`feat/DEV-013-pcapng-writer`. The existing recorder from #106 remains unchanged
apart from a module registration. No GUI, session, ingest, Cargo, shared
status or decision-log edits. A separate path-filtered recording-format workflow
runs TShark on Linux; the existing workspace and desktop workflows are unchanged. DEV-013 and DEV-030 remain open.

## Format scope and decision

PCAPNG 1.0 with IANA LINKTYPE_CAN_SOCKETCAN (227) is an interoperable raw
network capture candidate, not an accepted replacement for MDF4. ASAM MDF
supports automotive signal/measurement and bus logging in one file and remains
a candidate for the primary measurement format. PCAPNG is attractive for
streaming raw CAN and later Ethernet without an intermediate file or a
backpatch/index requirement. It lacks a standardized CANexus measurement
schema, calibration model, and completion indicator. No physical Ethernet or
MDF4 support is claimed.

Normative reference material and implementation references:
- [PCAPNG Internet-Draft 06](https://datatracker.ietf.org/doc/draft-ietf-opsawg-pcapng/06/)
- [IANA PCAP linktype registry](https://www.iana.org/assignments/pcap)
- [SocketCAN linktype layout](https://www.tcpdump.org/linktypes/LINKTYPE_CAN_SOCKETCAN.html)
- [ASAM MDF](https://www.asam.net/standards/detail/mdf/)

## Behavior

- Write one little-endian section, a bounded preconfigured interface table
  (up to 4096 source/channel pairs), and enhanced packet blocks in input order.
  Interface names encode source and channel. No global sort or implicit
  correlation is introduced.
- SocketCAN uses network-order ID and flag bits, fixed 16/72-byte Classic/FD
  packets, requested RTR length with zero padding, FD FDF/BRS/ESI, and
  standard EPB RX/TX direction. The current CAN model does not expose error
  frames or Classic DLC above eight.
- The owner supplies a continuous clock's raw domain, resolution and explicit
  Unix-nanosecond anchor per interface. Nanosecond projection floors fractional
  offsets; incompatible or discontinuous clocks and range errors fail closed.
  The original sequence, ticks, domain, rational resolution, origin and quality
  are stored in the standard packet comment (`canexus-v1` text). This preserves
  provenance in the file but is not a standardized measurement metadata schema.
  The owner must start a new section/file when a clock epoch changes; anchor
  accuracy and generation tracking remain upstream responsibilities.
- The file path is caller-selected and created exclusively; existing files
  are never overwritten. Configuration is checked before creation. Writer
  headers and each submitted batch are flushed to the OS, including sparse
  batches. Finalization calls file sync_all; a generic Write sink provides
  flush only, not a durability guarantee. The reusable block buffer and 64 KiB
  file buffer do not scale with event count. Interface names allocate only
  during initialization; per-packet metadata uses the reused block buffer.
- Use a pending name such as `capture.pcapng.partial`. PCAPNG has no native
  completion marker; the owner must retain the recorder outcome and only
  publish a final filename after Complete. No automatic rename, directory
  sync, persisted manifest or crash-recovery service is implemented here.
  Writer errors are sticky; a partially written final block may remain.
  Unflushed buffer contents are discarded on drop. A readable prefix does not
  imply complete recording. No file is created by capture unless the owner
  explicitly constructs this writer.

## Traceability and verification

| Requirement | Evidence authored | Status |
|---|---|---|
| REQ-LOG-001 (Accepted) | Direct PCAPNG blocks and real file from virtual session; separate byte-level reader checks structure, IDs, flags, data, channels and time. | Partial: final format decision and third-party reader validation open. |
| REQ-LOG-003/004, REQ-ARCH-013 (Proposed) | Bounded recorder and fixed buffer, sparse batch visible on disk before stop, injected short writes/storage-full and finalization failure. | Partial: multi-GiB, physical full-volume and throughput evidence open. |
| REQ-LOG-006 (Accepted), REQ-TX-014 (Proposed) | Explicit construction and independent shared Trace/recorder routing in the fixture. | Partial: runtime controls, recording filter and four storage modes open. |
| REQ-TIME-001 (Accepted) | Original time provenance plus explicit clock mapping; negative/fractional offsets and overflow checks. | Partial: real clock calibration and persisted epoch lifecycle open. |

Six default integration tests and an opt-in third-party reader test authored under `crates/canexus-core/tests/pcapng_recording.rs`.
Local Rust toolchain and external reader unavailable; exact-head locked
Windows/Linux CI is required. The byte-level test reader is separate test
code, not an independent third-party application. No tests reported passed
until executed. No 8 GiB or independent reader result is claimed.

The isolated recording-format workflow installs TShark from the Ubuntu runner's
package repository and records its version. The same test can be run manually
with TShark on PATH:

```sh
cargo test --locked -p canexus-core --test pcapng_recording third_party_reader -- --ignored --nocapture
```

This test creates the actual writer output and checks TShark's packet count,
interface IDs, timestamps, lengths and CAN dissection. The byte-level tests
independently verify the full ID/flags/payload and comments.

Next: validate with Wireshark/tshark or another independent PCAPNG reader,
compare MDF4 streaming and bus-logging semantics, integrate generation-scoped
recording routing/filter/stop, persisted incomplete outcome and rollover, then
exercise all DEV-030 storage and interruption cases.
