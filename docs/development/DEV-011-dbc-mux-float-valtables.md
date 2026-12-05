# DEV-011 DBC float signals, multiplexing, value tables, encoding and diagnostics

This increment extends the [integer text import](DEV-011-dbc-text-import.md), [integer decoding](DEV-011-dbc-integer-decoding.md) and [physical values](DEV-011-dbc-physical-values.md). Requirement statuses are unchanged: REQ-DBC-002 and REQ-DBC-004 remain Proposed.

| Requirement | Implementation | Tests (`crates/canexus-core/tests/dbc_mux_float_valtables.rs` unless noted) |
|---|---|---|
| REQ-DBC-002 float signals | `SIG_VALTYPE_` 1/2 map to `DbcValueType::Float32/Float64` in [`signal.rs`](../../crates/canexus-core/src/dbc/signal.rs); Intel and Motorola; 32/64 bit width enforced; non-finite payloads are `NonFiniteResult`. | `float_little_and_big_endian_decode_and_encode`, `float_non_finite_payloads_and_values_are_typed_errors`, `float_width_mismatch_is_reported_and_isolated` |
| REQ-DBC-002 multiplexing | `M`, `mNN`, `mNNM` and `SG_MUL_VAL_` ranges with nested multiplexors resolve to `DbcMultiplexCondition`; `DbcMessage::decode` in [`codec.rs`](../../crates/canexus-core/src/dbc/codec.rs) returns only active signals. | `simple_multiplexing_selects_only_active_signals`, `extended_multiplexing_supports_ranges_and_nesting` |
| REQ-DBC-002 value tables | `VAL_` (per signal, may span lines) and `VAL_TABLE_` (named, in `DbcImport::value_tables`); `DbcDecodedSignal::label` and `DbcSignal::label`. Counts and label length are bounded. | `value_tables_label_raw_values`, `resource_limits_are_enforced` |
| REQ-DBC-002 scaling, sign, bit order, encoding | Inverse scaling with round-to-nearest, raw range check (`DbcEncodeError::OutOfRange`), two's complement, Motorola placement, automatic multiplexor values; `encode_payload`/`encode_frame` for Classic CAN and CAN FD. | `encode_decode_round_trip_over_all_values`, `round_trip_across_many_geometries_leaves_other_bits_clear` (about 7000 deterministic round trips), `encoding_rejects_unrepresentable_inputs`, `encoding_sets_the_multiplexor_automatically_and_detects_conflicts`, `can_fd_message_with_64_bytes_round_trips` |
| REQ-DBC-004 diagnostics | `import_dbc` returns `DbcDiagnostic` entries bound to a message: overlapping bits within the same mux group (mutually exclusive mux values do not conflict), signal beyond DLC, duplicate value entries or tables, unknown message or signal in `VAL_`, `SIG_VALTYPE_`, `SG_MUL_VAL_`, and multiplex errors (no multiplexor, several `M`, cycles, invalid multiplexor). Other messages remain usable. | `overlap_and_dlc_diagnostics_do_not_block_other_messages`, `unknown_references_are_reported_per_directive`, `multiplex_definition_errors_are_reported_per_message`, `diagnostics_are_bounded` |
| REQ-DBC-004 malformed input | Syntax errors, unterminated statements and exceeded limits return `DbcImportError` with a line. | `malformed_inputs_are_typed_errors_with_lines`, `namespace_symbols_and_remote_frames_are_not_declarations`; updated `dbc_text_import.rs` |

## Behaviour notes

- `parse_dbc_source` stays source-compatible and fails closed on every error-severity diagnostic (`InconsistentDefinition` for kinds without a legacy equivalent); use `import_dbc` for diagnostics and named tables. `DbcImportErrorKind::MultiplexedSignal` and `NonIntegerSignal` remain in the enum but are no longer produced.
- A signal with an error diagnostic is excluded from the message instead of being decoded ambiguously. Overlapping signals are kept (warning) and encoded in definition order.
- The DBC `[min|max]` range is exposed but not enforced; encoding rejects only values the raw width, sign or float type cannot hold. Unsupplied signals are written as raw zero.
- `DbcMessage::decode_signals` reports failures per signal (`DbcSignalOutcome`); `decode` is the strict wrapper. The CLI marks such signals `unavailable:<error>` with physical `nan` and exits non-zero when the import has error diagnostics.
- `SG_MUL_VAL_` ranges are sorted and merged at import, so exclusivity checks are linear; overlap analysis has a fixed work budget and stops at the diagnostics limit (`diagnostics_truncated`). Oversized `VAL_`/`VAL_TABLE_`/`SG_MUL_VAL_` statements and invalid packed IDs there are per-statement diagnostics, not import errors.
- API stability: `DbcSignal`, `DbcDiagnosticKind`, `DbcSeverity`, `DbcImportErrorKind`, `DbcDecodeError`, `DbcEncodeError` and `DbcMessageEncodeError` are `#[non_exhaustive]`.
- Limits: 16 MiB text, 16384 messages, 512 signals per message, 4096 named tables, 4096 entries per table, 256-byte labels, 256 multiplex ranges per signal, 1024 retained diagnostics.
- The CLI `virtual-signals` path now decodes through `DbcMessage::decode` and prints diagnostics on stderr; its TSV columns are unchanged.

Not covered: attribute definitions (`BA_`), signal groups, `SG_MUL_VAL_` over float multiplexors, and project-file loading. The checks run for this increment are recorded in the delivery report, not claimed as CI results.
