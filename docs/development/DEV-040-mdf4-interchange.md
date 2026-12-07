# DEV-040: MDF4 bus-logging interchange for CAN/CAN FD logs

Requirement: REQ-CAN-014 (Proposed, P2: import/export of common interchange
formats). This increment adds ASAM MDF 4.1 (`.mf4`) import and export of
CAN/CAN FD frames next to ASC/CSV
([DEV-040-asc-csv-interchange.md](DEV-040-asc-csv-interchange.md)) and BLF
([DEV-040-blf-interchange.md](DEV-040-blf-interchange.md)), following the
"ASAM MDF bus logging" `CAN_DataFrame` / `CAN_RemoteFrame` convention so
asammdf/CANape-class tools can open CANexus logs. This task does not change
any requirement status; no dependency was added (std only).

## Requirement -> implementation -> tests

| Aspect | Implementation | Tests |
|---|---|---|
| MDF4 writer (ID/HD/FH/SI/DG/CG/CN/CC, one `##DT`, streaming with bounded buffer, final patch of lengths and cycle counts) | `canexus-core/src/interchange/mdf4.rs` `Mdf4Writer`, `Mdf4WriterOptions`, `Mdf4TimeEncoding` | `write_then_read_is_identical_for_all_frame_kinds` (both time encodings), `header_and_block_fields_are_final`, `buffer_size_does_not_change_the_output` (buffers 1..4096), `data_only_files_unlink_the_remote_group`, `first_frame_origin_rebases_time`, `writer_rejects_unrepresentable_input` |
| Time precision | f64 seconds (default) or u64 ns with linear conversion | `nanosecond_precision_is_documented_and_exact_where_claimed` |
| MDF4 reader (sorted/unsorted groups, `##DT`, `##DL`, `##HL`; f64/f32/uint+linear time; foreign member widths) | `Mdf4Reader`, `Mdf4ReaderOptions`, `Mdf4Stats`, `SkippedGroup`, `SkippedRecord` | `asammdf_style_layouts_are_read` (single DT, lists of 1..333-byte blocks splitting records, header list, record id sizes 1 and 4, three time encodings), `non_frame_groups_are_skipped_and_reported`, `unrepresentable_records_are_skipped_with_a_reason`, `diagnostics_are_bounded_but_counting_continues` |
| Typed errors with file offsets, bounded memory, no panics | `Mdf4Error`, `Mdf4ErrorKind`, `MalformedKind` | `malformed_records_are_typed_errors`, `unfinalized_and_unsupported_files_fail_with_typed_errors` (unfinalized, version, `##DZ`, unknown block type, VLSD `DataBytes`), `structure_errors_report_offsets`, `cyclic_and_oversized_structures_hit_limits`, `truncation_at_every_length_is_an_error_or_a_clean_prefix` (every cut of a CANexus file and of a foreign file), `hostile_input_does_not_panic` (deterministic mutation of four valid files, 3000 rounds) |
| CLI `convert` with `.mf4` input and output | `canexus-cli/src/main.rs` | `canexus-cli/tests/convert.rs`: `pcapng_converts_to_mf4_and_back_losslessly`, `asc_to_mf4_to_asc_round_trips_including_remote_frames`, `bad_or_truncated_mf4_fails_and_leaves_no_output` |
| Independent verification | `scripts/mdf4_interop.py`, `scripts/mdf4-interop-requirements.txt`, CI job `mdf4-third-party-interop` | see "Third-party verification" |

## Format facts

Written layout (MDF 4.10, little-endian, every block 8-byte aligned, no
compression):

```
##ID (64 B)  "MDF     " "4.10    " "CANexus ", version 410,
             unfinalized flags 0b11 until finish
##HD         start time 0 (epoch placeholder), -> ##FH(+##MD), ##MD, ##DG
##DG         record id size 1 (unsorted)  -> ##DT
##CG rid 1   "CAN_DataFrame", flags 0x6 (bus event + plain bus event),
             path separator '.', 85 data bytes, ##SI (type bus, bus type CAN)
  Timestamp (master, time)  f64 s @0   [or u64 ns @0 + ##CC linear 1e-9]
  CAN_DataFrame (byte array @8, 77 B) composed of
    .BusChannel u16 @8   .ID u32 @10 (bit 31 = extended)  .IDE u8 @14
    .DLC u8 @15          .DataLength u8 @16               .DataBytes [u8;64] @17
    .Dir u8 @81 (0 Rx, 1 Tx)  .EDL u8 @82  .BRS u8 @83  .ESI u8 @84
##CG rid 2   "CAN_RemoteFrame", 18 data bytes: Timestamp,
             .BusChannel u16 @8 .ID u32 @10 .IDE @14 .DLC @15 .DataLength @16
             (= DLC) .Dir @17     (unlinked at finish if no remote frame)
##DT         records [record id u8][record data], one block, no padding
```

* **Why two groups.** The bus-logging convention puts remote frames in their
  own `CAN_RemoteFrame` channel group. One unsorted data group with record ids
  keeps data and remote frames in capture order in a single stream. The remote
  group is unlinked when unused, so a data-only file has exactly one group
  (its blocks stay as unreferenced bytes; they are never read).
* **Why fixed `DataBytes`.** A fixed 64-byte array with `DataLength` instead of
  a variable-length (VLSD) channel needs no signal-data blocks, gives constant
  record size and is read by asammdf as an `(n, 64)` array. Cost: 86 bytes per
  record. The reader does not support VLSD `DataBytes` (typed error).
* **Names and offsets.** Children carry full names (`CAN_DataFrame.ID`) and
  byte offsets relative to the record start, exactly as asammdf reads and
  writes them; the reader also accepts short child names. Flag fields use a
  whole byte (value 0/1) rather than single bits; fields are wider than the
  minimum so every common reader handles them.
* **Time.** Master channel `Timestamp`, sync type time, unit `s`, relative to
  the measurement start. `HD` start time is 0 (1970-01-01; a documented
  placeholder, no wall-clock time is invented) and is not added on import.
  `Mdf4TimeEncoding::Float64Seconds` (default, what asammdf and Vector tools
  write) is exact for nanosecond values below 10^15 ns (11.5 days;
  verified on 2000 random values) and can be off by a few ns beyond.
  `Uint64Nanoseconds` stores u64 ns with a linear conversion (factor 1e-9): exact
  for the whole range, but a tool that ignores the master conversion would
  show nanoseconds. The CLI uses the f64 default. Imported times are ns in
  clock domain 0, `TimestampOrigin::Imported`,
  `TimestampQuality::Uncorrelated`.
* **Finalization.** The writer streams, then seeks back to patch the DT length,
  both cycle counts and finally clears the `##ID` unfinalized flags. A file
  whose writer never finished (or with file id `UnFinMF `) is rejected with
  `Unfinalized`; recovery is not implemented.
* Source: public ASAM MDF 4.1 block layouts and the layouts produced by
  asammdf 8.8.35, checked by dumping its files. The ASAM documents themselves
  were not available; compatibility with CANape or other vendor tools is
  unverified.

## Reader scope and limits

* Accepted: MDF 4.x identification (400..499), `##HD`, `##DG` chain, `##CG`
  chain, `##CN` chains with `##CN` compositions (depth 4), `##CC` identity or
  linear conversion on the time channel, data in `##DT`, `##DL` (chained)
  and `##HL`. Sorted groups (cycle count authoritative) and unsorted groups
  (record id 1/2/4/8; VLSD groups are skipped; per-group counts are checked
  against the declared cycle counts). Members are looked up by name
  (`CAN_DataFrame.X` or `X` below the structure); `IDE`, `Dir`, `EDL`, `BRS`,
  `ESI` are optional, `BusChannel`, `ID`, `DLC`, `DataLength`, `DataBytes` and
  a time master are mandatory (`MissingMember`). Integer members may have any
  width up to 64 bits with a bit offset; only unsigned little-endian is
  supported.
* Not supported (typed `Unsupported`, offset of the block): `##DZ` compressed
  data, `##DV`/`##LD`, VLSD `DataBytes`, big-endian/signed/float members,
  non-linear time conversions, non-time master. Invalidation bits are ignored.
* Skipped and reported (counted, bounded diagnostics, never silent): groups
  without `CAN_DataFrame`/`CAN_RemoteFrame` (`CAN_ErrorFrame`,
  `CAN_OverloadFrame`, other buses, signal groups), classic DLC 9..15 and
  remote DLC 9..15 records.
* Order: data groups are delivered one after the other; frames of different
  data groups are not merged by time (asammdf writes one group per kind, so
  its three groups come out group by group).
* ID: bit 31 or `IDE` marks a 29-bit identifier; bits 29/30 are ignored
  (asammdf behaviour). Bus channel 0 is an error (`Channel`), as for BLF.
  Classic frames need `DataLength == DLC`; FD frames need the FD length of the
  DLC code.
* Writer: channels above 65535 are `InvalidInput`. Remote frames are lossless
  for DLC 0..8; FD remote frames do not exist in the model.
* Limits (typed errors, nothing is allocated beyond them): metadata block
  1 MiB, name text 4096 B, record 64 KiB, 65 536 data groups, 256 channel
  groups per data group, 1024 channels per group, 2^20 data blocks per data
  group; every address must lie inside the file. Peak memory: one metadata
  block, the channel list of one group and a data window of about 64 KiB plus
  one record. Record-level errors report the offset of the channel group.

## CLI

`canexus-cli convert <INPUT> <OUTPUT>` accepts `.mf4` as input and as output
(`.pcapng`/`.asc`/`.blf` input and `.asc`/`.blf`/`.csv` output unchanged). Same
safety as the other formats: `create_new` (existing outputs and the input
itself are never overwritten), partial output removed on any error, non-zero
exit, an input without frames is an error. MF4 output is streaming and needs a
seekable file; PCAPNG input is rebased to start at 0 s, ASC/BLF/MF4 keep their
times. Group and record counts and skipped items go to stderr.

## Third-party verification (asammdf)

`scripts/mdf4_interop.py` (CI job `mdf4-third-party-interop`) installs
`scripts/mdf4-interop-requirements.txt` with `--require-hashes --no-deps`:
asammdf 8.8.35 and all of its Linux runtime dependencies, plus python-can
(imported by the shared `scripts/asc_interop.py` frame set). The file lists
sha256 hashes of the pure wheels and the manylinux x86_64 wheels for CPython
3.12 and 3.13 taken from PyPI metadata; other platforms are not covered.

* A (CANexus -> asammdf): 900 deterministic frames (classic std/ext, DLC 0..8,
  remote, FD with all DLC codes, BRS/ESI, three channels, Rx/Tx, same-
  microsecond neighbours, times up to 10^6 s) are converted ASC -> MF4 and
  opened with `asammdf.MDF`; `BusChannel`, `ID`, `IDE`, `DLC`, `DataLength`,
  `DataBytes`, `Dir`, `EDL`, `BRS`, `ESI` and the nanosecond timestamp are
  compared for each frame (data and remote groups). asammdf's
  `extract_bus_logging` with a one-message DBC decodes 100 signal values that
  match. The virtual PCAPNG capture is converted to MF4 and CSV and compared.
* B (asammdf -> CANexus): the same frames are written by asammdf as
  bus-logging files (classic, FD and remote groups; MDF 4.10 single `##DT`,
  MDF 4.10 and 4.20 with `##DL` fragments of 4096 bytes) and converted to CSV
  by `canexus-cli`; all fields and exact nanosecond times are compared. A
  `compression=2` file (`##DZ`) must fail with the typed
  `compressed data block (##DZ)` error and leave no output.
* Result (run locally, Python 3.13, asammdf 8.8.35 installed from the hashed
  file): PASS, no incompatibility found. The CI job and Python 3.12 were not
  run here; the 3.12 hashes were only verified with `pip download
  --require-hashes --python-version 3.12`.
* Not covered: CANape and other vendor tools, files with VLSD `DataBytes` or
  `##DZ`, error frames, unfinalized recovery, `Uint64Nanoseconds` through
  asammdf (covered by Rust round-trip tests only; asammdf applies master
  conversions in general but this was not exercised), real captures.
* `recording-format.yml` path filters were not extended (task scope: add the
  job only), so edits to only the new script or requirements file do not
  trigger the workflow; core/CLI changes do.
