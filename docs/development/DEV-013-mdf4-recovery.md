# DEV-013 — native MDF4 recovery candidate

Initial base: `b256004`; refreshed on `f6e0e1a` after #237 integration. This branch continues the integrated MDF4 bus-logging
interchange (#206), the recorder and PCAPNG recovery (#139). DEV-013 and
DEV-030 are not Done. The 8 GiB gate, cross-process cache and real volume
tests were handled independently in #237; no cache, desktop, capture,
session, workflow or shared status changes are made here.

## Scope

The native MDF4 writer emits a single unsorted DT stream containing fixed-size
CAN data and remote records and finalizes by backpatching lengths and cycle
counts. Previously every unfinalized file was rejected. The new opt-in
`interchange::mdf4::recovery` API inspects and salvages that exact native
4.10 dialect (both master-channel encodings). The header is matched against
the writer's canonical metadata, rather than following untrusted addresses.
Only the length/count fields and valid next-group link that finish may
already have patched are normalized. The source must have native unfinalized
flags; finalized or foreign files are not repaired.

The scanner retains one record (86 bytes), two fixed-size canonical header
templates, and a 64 KiB input buffer. Salvage also uses a 64 KiB output
buffer. No file-sized allocation or index, offsets/counts are u64. Native
record IDs, channel, arbitration ID/IDE, DLC, data length, direction,
FD/BRS/ESI, padding and representable time are checked. The first invalid
record or torn tail stops recovery, without resynchronization or invented
data. Raw complete record bytes are copied, not re-encoded. The destination
header's DT length and both cycle counts are reconstructed; the remote
group is unlinked if unused. The unfinalized flags are cleared last. File
data is synced before publishing the new name via no-replace hard link.
The original file remains unchanged. Errors may leave an exclusive
`.recovering` file; an empty prefix is not published. Cancellation is
cooperative between records and cannot interrupt blocked OS I/O.

This is structural salvage, not checksum validation, proof of original
input completeness, general-purpose MDF repair, or power-loss directory
durability. The source must be inactive; hard-link-capable storage is
required; concurrent external mutation is unsupported. Recovery buffers
are bounded offline allocations, not charged to the application manager.
The MDF4 interchange writer still does not preserve original source/clock
provenance and is not yet a production live recorder sink. PCAPNG remains
the existing live recording implementation; the format choice is open.

## Opening an interrupted run (2026-12-29)

`RunIndex::build_unfinished` reads a run without a completion marker in place:
its sealed segments, then the valid records of the segment that was being
written, up to the first gap. It uses the same record scan as the salvage and
writes nothing. The provenance companion may have fewer records than there are
frames; frames without a record have no original metadata. `issues()` names
what is missing, and the desktop shows it. A run with a marker that does not
match its files is still refused. An index of an interrupted run is not saved.

## CLI

```sh
canexus-cli recording-inspect-mdf4 interrupted.mf4
canexus-cli recording-recover-mdf4 interrupted.mf4 salvaged.mf4
```

Both commands report original_unfinalized=true and scan stop reason. Inspect
returns nonzero for damaged/empty prefix, and recovery returns success only
after exclusive publication. A successful salvage artifact is not a claim
that the measurement completed.

## Requirements and evidence

- REQ-LOG-001/002/004: native standard-format recovery candidate; both
  master representations, raw byte preservation and reconstructed metadata.
- REQ-LOG-003/006 and REQ-ARCH-031: bounded offline memory, explicit
  incomplete status, no source modification or overwrite, cancellation and
  partial metadata handling. No automatic I/O during measurement.
- DEV-030: partial failure-recovery coverage only. Six new Core tests
  covering all record-byte cuts, malformed records/headers, actual unfinished
  writer output, stale counters, data-only groups, publication failures and a real forcibly terminated
  writer subprocess (with an ignored child fixture).
  The existing asammdf interoperability script additionally opens a
  salvaged prefix and compares every frame field against the fixture.

No local Rust toolchain or asammdf is available in this environment.
Exact-head locked Windows/Linux workspace and independent format CI
are required; no physical interruption, 8 GiB or vendor-tool claim.
