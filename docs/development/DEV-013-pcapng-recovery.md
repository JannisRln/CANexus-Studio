# DEV-013 / DEV-030 — offline native PCAPNG recovery inspection

Branch: `feat/DEV-013-pcapng-recovery`. Builds on integrated #125 and #133 PCAPNG writers, with no modification
of the rolling writer's version-one marker/file naming contract. No modifications
to the writer, session, ingest, GUI or shared planning. The headless CLI exposes the recovery operations. The typed capture session refactor #134 is now integrated; live ordered
detach/drain remains a separate follow-up.

## File inspection and salvage

- Scan the native little-endian, single-section PCAPNG 1.0 CAN SocketCAN
  dialect emitted by the current writer. Check block boundaries, lengths,
  matching trailers, supported section/interface ordering, bounded interface
  references, Classic/FD/RTR/BRS/ESI encoding, payload lengths and zero
  padding, direction and native timestamp provenance comments. Unknown
  dialects/blocks stop the scan rather than being guessed or skipped.
  A structural scan cannot detect every bit error, validate calibration,
  prove original input completeness, or serve as a general PCAPNG importer.
- Report the longest contiguous valid prefix (bytes, packets, interfaces)
  and distinguish clean EOF, torn final block, invalid block and unsupported
  content. A structurally clean file is not proof of finalization. A section
  without an interface is not recoverable. Never fabricate missing frames.
- Recovery copies only the verified blocks into a new exclusively created
  sibling `.recovering` file, synchronizes file data, then publishes the
  user-selected salvage path via a no-replace same-directory hard link.
  Original files remain byte-for-byte unchanged. Reserved rolling segment
  and marker destination names are rejected. No overwrite, automatic
  in-place truncation, completion marker, or destructive cleanup. An I/O
  error or cancellation can leave the pending recovery artifact. Destination
  needs hard-link support; directory-entry durability after power loss is
  not guaranteed. Caller must choose a path outside the original run
  directory and fence active writers before inspection. Concurrent external
  path replacement/mutation is unsupported. Symlinks and special files are
  rejected; this is not an adversarial filesystem sandbox.
- Scan uses fixed 512-byte block storage and a 64 KiB input buffer; recovery
  adds a 64 KiB output buffer. No whole-file load, segment list, or per-packet
  retained allocation. These are bounded offline buffers, not currently
  charged to the shared resource manager. Offsets and totals are checked
  u64. Cancellation is checked between blocks and directory entries, not
  guaranteed to interrupt a blocked OS operation. Call from an offline job,
  not from the GUI or capture thread.

## Rolling directory inventory

Recognizes canonical 20-digit segment indices, final and pending file names
and the version-one `recording.complete` marker. Counts valid prefixes in
sealed and pending files separately: pending hard-link artifacts may be
duplicates. Reports missing final indices through the highest observed index,
damaged files, pending marker and unexpected entries without retaining or
sorting paths. A missing marker always means Incomplete, even if all files
end at complete block boundaries. A final marker means Committed only when
its segment/packet/byte totals match a contiguous inventory of structurally
valid nonempty sealed segments, no pending segment or unexpected entry exists,
and any pending marker has identical parsed counts. Otherwise Inconsistent.
Filtered counts are marker metadata only and are not independently verifiable.
No authentication/checksums are implied. No auto-repair or run completion is
performed. The inspection is linear in bytes and files, with fixed memory.

## Headless usage

```sh
canexus-cli recording-inspect capture.pcapng.partial
canexus-cli recording-inspect-run ./stopped-recording
canexus-cli recording-recover capture.pcapng.partial recovered.pcapng
```

Inspection emits tab-separated status and counters. File inspection returns
success for structurally clean native input, not a proof of finalization;
run inspection returns success only for Committed. Incomplete or inconsistent
input produces counters and a nonzero exit code. Recovery returns success
only after the salvage path is published and reports the original scan end,
not a completed recording. Stop any active recording first. Cancellation is
available through the Core API; terminating the CLI may leave a pending
recovery artifact but cannot overwrite the source or existing output.

## Evidence and open acceptance

| Requirement | Evidence authored | Scope |
|---|---|---|
| REQ-LOG-001/004/005 | Native direct-file prefix salvage, separate reader, marker/file reconciliation. | Partial: final format decision, 8 GiB qualification and MDF4 remain open. |
| REQ-LOG-003/006, REQ-ARCH-031/032 | All-byte truncation fixture, malformed data, no overwrite, cancellation, missing marker, damaged/pending segment inventory, actual child-process termination with an active recorder. | Partial: process kill tests at a flushed boundary, not a physical power cut or full disk. |
| REQ-TX-015/018 | Read-only counters, valid prefix and explicit salvage destination. | Partial: UI, indexed offline replay, rate/loss provenance and production routing remain open. |

Ten default integration tests (including the actual rolling writer and
completion marker), three unit tests for I/O fault and mid-scan cancellation,
one independent TShark test and an ignored child-process fixture. Three
CLI process tests exercise the real virtual-record command, inspect/recover,
marker reconciliation and bad syntax. The existing recording-format workflow also checks the
salvaged output with TShark. No local Rust/TShark toolchain; exact-head CI
must establish Windows/Linux build/test and third-party readability.

Next: coordinate live subscription fencing with #134; add full lifecycle and
storage-mode fixtures, sustained large recordings under smaller managed RAM
profiles, and format/recovery decisions for MDF4.
