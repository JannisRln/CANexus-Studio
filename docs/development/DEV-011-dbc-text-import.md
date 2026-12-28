# DEV-011 integer DBC text import

The importer accepts caller-owned UTF-8 text and produces a read-only source for the existing priority catalog. It builds on the [integer decoder](DEV-011-dbc-integer-decoding.md) and [physical conversion](DEV-011-dbc-physical-values.md).

| Requirements | Implementation | Test and status |
|---|---|---|
| REQ-DBC-001/004 (proposed), REQ-DBC-005 (accepted) | [Text importer](../../crates/canexus-core/src/dbc/import.rs) reads plain integer message and signal declarations. It reports one-based source lines for malformed or duplicate declarations and skips comment content. | Ten [import integration tests](../../crates/canexus-core/tests/dbc_text_import.rs) passed on Linux with Rust 1.100.0. They exercise packed CAN IDs, geometry and scaling validation, typed rejection of float or multiplexed signals, and malformed, multiline and unterminated comments. Coverage remains partial. |
| REQ-DBC-002/008 (proposed), REQ-DBC-006/007 (accepted) | Imported geometry and conversion use the existing typed CAN model. The ordered catalog selects a source before decoding. | The virtual capture fixture selects an imported definition and computes a physical value from a delivered CAN frame. The raw integer and CAN observation are preserved. The local fixture and Core Clippy passed. Coverage remains partial. |

Callers that load files own path resolution, input size and encoding policy. The importer supports plain integer decoding and preserves units. Multiplexing, floating-point signal types, value tables, encoding, GUI integration and project-file loading remain open.

Review follow-up: recognize global multiline `CM_` comments and targeted comments
with tab or repeated-space separators without treating the bare `CM_` namespace
symbol as a declaration. Two regression tests cover fabricated message/signal
lines and an unterminated global comment. The PR now targets `main` after #102;
require fresh exact-head Windows/Linux checks before integration.

Integration re-review: a bare `SIG_VALTYPE_` in the `NS_` symbol list is not
an actual value-type declaration. The parser now distinguishes this header
context from malformed declarations outside it. The virtual capture fixture
includes the namespace symbol; a new regression covers the real integer
value-type declaration and rejects the bare directive after `BS_`. Fresh CI
is required; no new local test execution is claimed.

Integration checkpoint (2026-12-04): [#105](https://github.com/JannisRln/CANexus-Studio/pull/105) merged as [`3a7540c`](https://github.com/JannisRln/CANexus-Studio/commit/3a7540c57e3c2239ca6eb9d26e6ba4df16601fa1) after [exact-head workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306942545) passed on Windows and Linux. The merge tree matches the tested head `9b90e64`; exact-main [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47307754162) and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47307754156) also passed. The comment-parser review thread is resolved. No full DEV-011 acceptance or additional local test execution is claimed.

## Files written by Vector tools (2026-12-22)

Owner report: five DBC files open in CANalyzer; two failed here and three showed import diagnostics.

| Construct | Handling |
|---|---|
| Pseudo message `VECTOR__INDEPENDENT_SIG_MSG` (`0xC0000000`) | Skipped with its signals and all statements about them, without a diagnostic. Another message with this ID remains an error. |
| Windows-1252 text | Decoded exactly (desktop and CLI). Only bytes without a Windows-1252 character are reported as an unknown encoding. |
| `BA_DEF_DEF_` with `""` for an `ENUM` | The attribute has no default; no diagnostic. |
| Signal name repeated in a message (long names cut to 32 characters) | All signals are kept. Later ones are named `<name>_bit<start bit>`, with a `DuplicateSignalName` warning. Comments and value tables apply to the first signal, because the file does not say which one is meant. |
| Signal beyond 64 bytes (J1939 transport-protocol messages) | Only this signal is excluded, with `SignalOutOfMessage`. |

The CLI accepts DBC files up to 16 MiB like the desktop (was 1 MiB). Tests: [`dbc_vector_files.rs`](../../crates/canexus-core/tests/dbc_vector_files.rs).

## Declarations that cannot be used (2026-12-28)

One declaration that cannot be used no longer rejects the file (REQ-DBC-004). It is reported with its line, and everything else stays usable:

| Declaration | What is left out |
|---|---|
| Message with an invalid identifier, malformed, or longer than 1785 bytes | The message and its signals |
| Second message with the same identifier | The second message; the first one is used |
| Malformed signal, or a signal wider than 64 bits | The signal, and signals it selects as a multiplexor |
| `SIG_VALTYPE_` or `SG_MUL_VAL_` that cannot be read | The signal it belongs to, because its value could be wrong |
| Malformed `VAL_` or `VAL_TABLE_`, or one without its semicolon | Its labels |
| Label of a fraction or of a value beyond 64-bit signed integers | The label |

- Messages up to 1785 bytes (J1939 transport protocol) are used; their signals in the first 64 bytes are decoded. They cannot be sent as one CAN frame, so the generator does not offer them.
- `SIG_VALTYPE_` works with and without a colon. Labels may write whole numbers as `1.0`. A byte order mark is ignored.
- The import still stops at an unterminated string or comment, a signal without a message, a value type or multiplexing without a readable target, and the resource limits. A file in which every message is invalid is rejected.

Tests: [`dbc_unusual_files.rs`](../../crates/canexus-core/tests/dbc_unusual_files.rs).

Since 2026-12-23 the Trace matches messages of a J1939 DBC by PGN for any source address; see [DEV-046](DEV-046-j1939-integration.md#pgn-matching-in-trace-2026-12-23). Graphics and Numeric show each sender as its own series.
