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
