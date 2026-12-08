# DEV-011: DBC collision filters and importer coverage

Status: In Progress; draft PR #277, not merged.

## Delivered on this branch

- Trace filters accept an explicit source qualifier, e.g. `@Powertrain.dbc::Engine.Speed > 100`. The unqualified syntax keeps the existing priority behavior. Explicit selection uses the enabled source's generation and channel scope; duplicate labels, disabled or unknown sources, and ambiguous message names within a selected source are rejected.
- The core importer retains message/signal declaration lines and CM_ descriptions, including forward references and multiline descriptions. Unknown, malformed and duplicate descriptions produce diagnostics.
- The first error is retained independently of the bounded diagnostic list, so the strict importer cannot accept invalid input merely because warnings exhausted that list.
- Import accepts whitespace around message/SG_ punctuation and SIG_VALTYPE_ syntax, escaped units, and multiline quoted value labels. Malformed physical ranges are rejected instead of silently substituted.
- The core exposes direct message lookup and enumeration without creating probe frames.

## Requirement traceability

| Requirement | Evidence / boundary |
|---|---|
| REQ-DBC-001 | Existing project loading unchanged. |
| REQ-DBC-002 | Parser extensions and existing decoding; not a claim of full grammar coverage. |
| REQ-DBC-003 | Core description and source-line metadata; desktop presentation pending. |
| REQ-DBC-004 | Error preservation and malformed range regression tests. |
| REQ-DBC-005 | Read-only import and access; no editor. |
| REQ-DBC-006 | Default priority preserved; imported collision test. |
| REQ-DBC-007 | Explicit alternative interpretation in Trace filters; other views pending. |
| REQ-DBC-008 | Collision tests cover source/channel provenance and typed IDs. |

Regression tests are in core `dbc_priority.rs`, `dbc_text_import.rs` and desktop `trace_signal_filter/tests.rs`. They cover three conflicting imported DBC texts, priority/reordering/enable state, standard vs extended IDs, channel scope, label ambiguity, stale source generation, metadata, multiline labels and diagnostic exhaustion.

## Verification and remaining work

Local Rust toolchain is unavailable. Initial Windows/Linux CI runs reported rustfmt differences; the reported differences have been applied. Fresh CI on the final head is required before merge. No tests are claimed as passed on the final head until verified.

The qualifier uses the exact display label; duplicate labels are rejected and labels containing the separator `::` cannot be addressed. Re-parsing a saved filter after resource reload resolves the current matching label, not a persistent historical revision. No global selection change or raw frame mutation is performed.

Full DBC grammar (including attributes and node/environment metadata), desktop consumption of description/line metadata, alternative decoding in Signal Explorer/Plot/Inspector, CLI handling of truncated diagnostics, and native end-to-end acceptance remain open. Parallel PRs #251, #273 and #272 touch relevant shared desktop or CLI files; this increment deliberately avoids those files. Shared project status stays In Progress until integration and verification.
