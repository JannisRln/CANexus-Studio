# DEV-040: BLF interchange for CAN/CAN FD logs

Requirement: REQ-CAN-014 (Proposed, P2: import/export of common interchange
formats). This increment adds Vector BLF import and export next to the ASC/CSV
work in [DEV-040-asc-csv-interchange.md](DEV-040-asc-csv-interchange.md). MDF4
stays out of scope. This task does not change any requirement status.

## Requirement -> implementation -> tests

| Aspect | Implementation | Tests |
|---|---|---|
| BLF writer (CAN_MESSAGE2 / CAN_FD_MESSAGE_64, ns timestamps, zlib or stored containers, final header) | `canexus-core/src/interchange/blf.rs` `BlfWriter`, `BlfWriterOptions` | `write_then_read_is_identical_for_all_frame_kinds`, `uncompressed_container_uses_method_zero`, `header_statistics_are_final`, `first_frame_origin_rebases_time`, `writer_rejects_unrepresentable_input` |
| Objects spanning containers | writer keeps a tail; reader keeps a bounded object stream | `objects_span_small_container_boundaries` (container sizes 1..1024, compressed and stored) |
| BLF reader (types 1, 86, 100, 101; v1/v2 headers; 10 us and 1 ns units) | `BlfReader`, `BlfReaderOptions`, `BlfStats`, `SkippedObject` | `foreign_objects_versions_and_units_are_handled`, `legacy_fd_message_object_is_read`, `top_level_non_container_objects_are_skipped`, `diagnostics_are_bounded_but_counting_continues` |
| Typed errors with file offsets, bounded memory | `BlfError`, `BlfErrorKind`, `MalformedKind` | `malformed_frames_are_typed_errors`, `fd_object_consistency_is_checked`, `corrupt_headers_and_containers_fail_with_offsets`, `size_limits_are_enforced`, `truncation_at_every_length_is_an_error_or_a_clean_prefix`, `hostile_input_does_not_panic` (deterministic mutation of two valid files, 1500 rounds) |
| CLI `convert` with `.blf` input and output | `canexus-cli/src/main.rs` | `canexus-cli/tests/convert.rs`: `pcapng_converts_to_blf_and_back_losslessly`, `asc_to_blf_to_asc_round_trips_and_blf_skips_are_reported`, `bad_or_truncated_blf_fails_and_leaves_no_output` |
| Independent verification | `scripts/blf_interop.py`, CI job `blf-third-party-interop` | see "Third-party verification" |

## Format facts

BLF is proprietary and has no open specification; the layouts below follow
publicly visible implementations (python-can `blf.py`, `vector_blf`). The code
here is written independently. Interoperability with every Vector tool version
is not claimed; no Vector software was available.

* File header `LOGG`: header size (144 written, 72..4096 accepted), statistics
  (file size, uncompressed size, object count) and start/stop `SYSTEMTIME`.
  Written values: application id 0 (unknown), binary-log version 2.6.8.1 (as
  written by common open-source tools), objects-read 0, start/stop zero unless
  supplied (no wall-clock time is invented). Declared statistics are exposed by
  `BlfReader::header()` and are not validated against the content.
* Objects `LOBJ`: base header (signature, header size, version, size, type),
  then a v1 header (flags = timestamp unit, client index, object version,
  64-bit timestamp; v2 additionally has timestamp status and original
  timestamp, read only). Each object is followed by `size % 4` zero bytes of
  padding (the Vector/python-can convention; this is not alignment to four).
* `LOG_CONTAINER` (type 10): method 2 (zlib) or 0 (stored), declared
  uncompressed size. The concatenated container payloads form the object
  stream; objects may span container boundaries.
* Writer: classic frames as `CAN_MESSAGE2` (body 24 bytes: channel u16, flags,
  DLC, id, 8 data bytes, frame length/bit count zero), FD frames as
  `CAN_FD_MESSAGE_64` (40-byte body plus the valid data bytes), timestamp unit
  1 ns, 128 KiB containers (configurable), zlib level 6. Header
  "uncompressed size" is the file header plus every container's header and
  payload as if stored.
* Reader: `CAN_MESSAGE` (1), `CAN_MESSAGE2` (86), `CAN_FD_MESSAGE` (100),
  `CAN_FD_MESSAGE_64` (101). Others (for example `CAN_ERROR_EXT` 73, markers,
  LIN) are skipped, counted and listed (default 64 diagnostics, exact count)
  with object index, type and container offset.

## Mapping and limitations

* Round trip is lossless for: 11/29-bit id (bit 31 = extended), Rx/Tx, remote
  (classic, DLC 0..8), BRS, ESI, FD DLC code to length (all 16 codes), data,
  channel (1-based in file, `ChannelId + 1`), nanosecond timestamp.
* Not representable in the typed model and therefore skipped with a reason on
  import: classic DLC 9..15, FD remote frames, all error frames/events. BRS/ESI
  without EDL are ignored. Frame length in bits, CRC, bit timing, TX count,
  extended FD fields and symbolic names are not carried; they are written as
  zero.
* Channel 0 on import is an error. FD frames on channels above 255 (one-byte
  field) and classic frames above 65535 are rejected by the writer with
  `InvalidInput` instead of being truncated.
* Direction: flag bit 0 (types 1/86/100) or a non-zero direction byte (101)
  means Tx. Other flag bits are ignored.
* Imported times are nanoseconds relative to the file's measurement start
  (`SYSTEMTIME` is not added), clock domain 0, `TimestampOrigin::Imported`,
  `TimestampQuality::Uncorrelated`; 10 us files convert exactly
  (`ticks * 10_000`, overflow is an error). Unknown timestamp units or header
  versions make the object a skipped diagnostic.
* Limits (typed errors, nothing is allocated beyond them): object <= 1 MiB,
  container uncompressed <= 16 MiB, stored/compressed container payload
  <= 16 MiB + 1/64 + 1 KiB, file header <= 4096 bytes. Peak memory is one
  container plus one partial object. A container that decompresses to a size
  other than declared, an unknown compression method, a bad `LOBJ` signature
  or a truncated file abort the read with the file offset of the structure.
  After an error the reader returns `Ok(None)`.
* Files whose objects are not wrapped in containers: top-level non-container
  objects are skipped, not parsed.

## Dependency and license

`canexus-core` was std-only. BLF containers require zlib, so one dependency was
added: `miniz_oxide` 0.9 (pure Rust, `default-features = false`, feature
`with-alloc` for the `*_to_vec` helpers; no `unsafe` in our code, no C
toolchain). It is licensed MIT OR Zlib OR Apache-2.0, compatible with this
repository's MIT license, and brings only `adler2` (0BSD OR MIT OR Apache-2.0)
in this build; both crates were already in `Cargo.lock` through the desktop
example's dependencies, so no new lock entries appear apart from the edge from
`canexus-core`. Version 0.8.9 is also in the lock file for other crates; the
two resolve independently.

## CLI

`canexus-cli convert <INPUT> <OUTPUT>` now accepts `.blf` as input and as
output (`.pcapng` input, `.asc` input, `.asc`/`.csv` output unchanged).

* BLF output is streaming: the writer needs a seekable file only to rewrite
  the header at the end (`BufWriter<File>`), never the whole input. PCAPNG
  input is rebased to start at 0 s; ASC and BLF input keep their times.
* Same safety as before: `create_new` (existing outputs and the input itself
  are never overwritten), partial output removed on any error, non-zero exit
  code, an input without frames is an error. Container/object counts and
  skipped objects (index, type, container offset, reason) go to stderr.

## Third-party verification (python-can)

`scripts/blf_interop.py` (CI job `blf-third-party-interop` in
`recording-format.yml`) reuses the sha256-pinned
`scripts/asc-interop-requirements.txt` (python-can 4.6.1, `--require-hashes
--no-deps`) and the frame set of `scripts/asc_interop.py`.

* A (CANexus -> python-can): 2700 deterministic frames (classic standard and
  extended, DLC 0..8, remote, FD with all DLC codes, BRS/ESI combinations,
  three channels, Rx/Tx) are converted ASC -> BLF with `canexus-cli` into two
  containers (objects span the boundary) and read with `can.BLFReader`;
  timestamp (< 100 ns), id, extended, FD, BRS, ESI, DLC/length, data, channel
  and direction are asserted per message. The bundled virtual PCAPNG capture is
  converted to BLF and CSV and cross-checked.
* B (python-can -> CANexus): the 90 frames are written with `can.BLFWriter`
  (default zlib, 700-byte containers so objects span containers, and stored
  1500-byte containers), converted to CSV by `canexus-cli` and compared field
  by field. python-can writes `CAN_MESSAGE` (1) and `CAN_FD_MESSAGE` (100), so
  these reader paths are covered; `CAN_FD_MESSAGE_64` and `CAN_MESSAGE2` are
  covered by direction A.
* Result (run locally with python-can 4.6.1): PASS, no incompatibility found.
  Unlike ASC, no python-can behaviour exception is needed. python-can pads
  classic remote frames with zero data bytes; the script ignores their data.
* Not covered: Vector tools themselves, CAN_FD_MESSAGE_64 written by Vector
  hardware (extended-data fields), error frames, other object types, real
  captures. Treat compatibility with Vector software as unverified.
