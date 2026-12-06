# DEV-040: ASC and CSV interchange for CAN/CAN FD logs

Requirement: REQ-CAN-014 (Proposed, P2: import/export of common interchange
formats). Scope here: ASC import/export and CSV export. BLF and MDF4 are out of
scope. This task does not change any requirement status.

## Requirement -> implementation -> tests

| Aspect | Implementation | Tests |
|---|---|---|
| ASC writer (header, classic, FD, remote, Rx/Tx, extended IDs) | `canexus-core/src/interchange/asc.rs` `AscWriter` | `write_then_read_is_identical`, `first_frame_origin_rebases_time` |
| ASC reader (streaming, bounded, tolerant) | `AscReader`, `AscReaderOptions`, `AscStats` | `parses_hex_and_dec_base_fixtures`, `relative_timestamps_accumulate_including_skipped_lines`, `unknown_lines_are_counted_with_line_numbers`, `diagnostics_are_bounded_but_counting_continues`, `malformed_messages_report_line_and_kind`, `oversized_lines_fail_without_buffering_them`, `hostile_input_does_not_panic` |
| CSV export (RFC 4180) | `interchange/csv.rs` `CsvWriter`, `write_row` | `rows_follow_documented_columns`, `fields_are_quoted_per_rfc4180` |
| Channel/time mapping | `interchange.rs` | `channel_mapping_is_one_based_and_bounded`, `seconds_formatting_rounds_and_carries` |
| CLI `convert <input> <output>` | `canexus-cli/src/main.rs` | `canexus-cli/tests/convert.rs` (pcapng->asc->csv, skipped-line report, bad input exit code and partial-output removal, unsupported arguments) |

## Format facts and limitations

* ASC is a de-facto format without an open formal specification. The subset
  implemented follows publicly visible Vector conventions and is documented in
  the module docs of `asc.rs`. Interoperability with every tool version is not
  claimed; verify against your target tool.
* Written: `date`, `base hex  timestamps absolute`, `no internal events
  logged`, classic `d` lines, remote `r <dlc>` lines, `CANFD` lines. FD
  trailing fields (duration, bit length, flags, CRC) are placeholder `0`; no
  symbolic names are written. The `date` line is a fixed placeholder unless
  provided; no wall-clock time is claimed.
* Timestamps: seconds with 6 decimals (rounded to the microsecond), so ASC
  loses sub-microsecond precision. CSV uses 9 decimals (lossless).
* Channels are 1-based in files and zero-based `ChannelId` in the core
  (`file = ChannelId + 1`). Channel 0 on import is an error.
* Imported timestamps are nanosecond ticks, clock domain 0,
  `TimestampOrigin::Imported`, `TimestampQuality::Uncorrelated`. `Imported`
  marks a foreign file time base; `ClockCorrelation::map` rejects it unless the
  mapping is built with the explicit `new_for_imported` calibration constructor.
  PCAPNG packets without `canexus-v1` metadata are also `Imported`. An unknown
  `origin=` name makes that packet a recoverable `InvalidPacket` (skipped, not
  guessed); `recover` likewise treats such a comment as invalid, so a file from a
  newer build with a new origin name looks partially corrupt to older builds.
* Classic DLC 9..15 lines are skipped with a reason; negative or overflowing timestamps on message-like lines are typed errors.
* The model has no error frames, so ASC `ErrorFrame` lines (and statistics,
  `TxRq`, system events) are skipped, counted and reported with line numbers.
  Malformed CAN message lines abort the read with a typed error and line
  number. Lines above 4096 bytes abort the read; at most 64 skipped-line
  diagnostics are kept (the count is exact).
* Reader memory is bounded: one line, 160 fields examined per line, bounded
  diagnostics.
* An FD symbolic name is detected as "token after the id that is not `0`/`1`".
* CSV columns (stable): `time_s, channel, id_hex, extended, format, dir, dlc,
  len, brs, esi, remote, data_hex` (the `remote` column is added to keep
  remote frames lossless). CSV is export-only.

## CLI

`canexus-cli convert <INPUT> <OUTPUT>` selects formats by extension.

* Input: `.pcapng`, `.asc`. Output: `.asc`, `.csv`.
* PCAPNG output is not offered: `PcapNgWriter` needs the complete interface
  table before the first frame, which would require a pre-scan of the input
  (or buffering) and conflicts with bounded streaming. Follow-up if needed.
* PCAPNG input times are rebased to start at 0 s (they are Unix-epoch based);
  ASC input times are kept as read.
* Output is created with `create_new` (never overwrites). On any error the
  partial output is removed and the exit code is non-zero. Counts and skipped
  lines are reported on stderr; an input without CAN frames is an error.
