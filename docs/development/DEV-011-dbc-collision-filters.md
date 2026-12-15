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
| REQ-DBC-003 | Core description and source-line metadata; desktop presentation in Signal Explorer and Inspector (#439). |
| REQ-DBC-004 | Error preservation and malformed range regression tests. |
| REQ-DBC-005 | Read-only import and access; no editor. |
| REQ-DBC-006 | Default priority preserved; imported collision test. |
| REQ-DBC-007 | Explicit alternative interpretation in Trace filters; read-only alternatives in the Trace Inspector (2026-12-15); Signal Explorer/Plot pending. |
| REQ-DBC-008 | Collision tests cover source/channel provenance and typed IDs. |

Regression tests are in core `dbc_priority.rs`, `dbc_text_import.rs` and desktop `trace_signal_filter/tests.rs`. They cover three conflicting imported DBC texts, priority/reordering/enable state, standard vs extended IDs, channel scope, label ambiguity, stale source generation, metadata, multiline labels and diagnostic exhaustion.

## Verification and remaining work

Local Rust toolchain is unavailable. Initial Windows/Linux CI runs reported rustfmt differences; the reported differences have been applied. Fresh CI on the final head is required before merge. No tests are claimed as passed on the final head until verified.

The qualifier uses the exact display label; duplicate labels are rejected and labels containing the separator `::` cannot be addressed. Re-parsing a saved filter after resource reload resolves the current matching label, not a persistent historical revision. No global selection change or raw frame mutation is performed.

Full DBC grammar (including attributes and node/environment metadata), desktop consumption of description/line metadata, alternative decoding in Signal Explorer/Plot/Inspector, CLI handling of truncated diagnostics, and native end-to-end acceptance remain open. Parallel PRs #251, #273 and #272 touch relevant shared desktop or CLI files; this increment deliberately avoids those files. Shared project status stays In Progress until integration and verification.

## Continuation — authoritative desktop import and typed filter identity (2026-12-12)

#277 and #394 are integrated; the historical draft status above describes the
earlier increment. This continuation is based on main `377048b5`.

- Desktop import now transfers the Core parser's definitions through
  `DbcSource::into_messages`, sorted by typed CAN ID. No second declaration
  scanner, fabricated observation or deep message clone remains. A multiline
  comment containing MAX_MESSAGES fake declarations must not hide a real
  message. The existing DEV-035 catalog remains authoritative.
- The library rejects duplicate resource IDs without replacing the existing
  import generation or changing its scope.
- Source-qualified and exact Trace signal filters retain the typed CAN ID as
  well as the existing import generation. An exact selection cannot match
  another standard or extended ID with identical message/signal names.
  Unqualified text filters retain their established default-priority name
  semantics. Scope/enable filtering and raw event preservation are unchanged.

### Grammar and acceptance boundaries

| Syntax / behavior | Current Core scope |
|---|---|
| BO_, SG_ | Typed standard/extended IDs, bit layout, integer sign, factor/offset, physical range, unit |
| SIG_VALTYPE_ | Integer, IEEE Float32/Float64; non-finite results rejected |
| M, mNN, mNNM, SG_MUL_VAL_ | Simple and extended integer multiplexing, ranges and nested multiplexors; float multiplexors unsupported |
| VAL_, VAL_TABLE_ | Signal labels and named tables; bounded entries and labels |
| CM_ BO_, CM_ SG_ | Source line and message/signal descriptions; global/node/environment descriptions not retained |
| VERSION, NS_, BS_, BU_ | Header/namespace handling; no complete node or bus metadata model |
| BA_DEF_, BA_DEF_DEF_, BA_ | Typed definitions (INT, HEX, FLOAT, STRING, ENUM) of every scope with bounds and defaults; message (`BO_`) values retained, other scopes type-checked only; `GenMsgCycleTime` becomes the validated expected period (2026-12-14). Malformed attributes are warnings, never import errors; relation attributes (`BA_DEF_REL_`, `BA_REL_`) ignored |
| SGTYPE_, SIG_GROUP_, EV_, ENVVAR_DATA_, BO_TX_BU_, relationship directives | No full typed semantic support; unrelated directives currently ignored |

See the Core importer and [float/mux register](DEV-011-dbc-mux-float-valtables.md)
for resource limits and existing fixtures. The above is a scope inventory, not
a full DBC conformance or acceptance claim.

### New evidence and remaining gates

| Requirement | New regression source | Status |
|---|---|---|
| REQ-DBC-004 (Proposed), REQ-DBC-005 (Accepted) | dbc_library::tests::comment_declarations_cannot_exhaust_the_message_limit | Added, not run |
| REQ-DBC-006/007 (Accepted), REQ-DBC-008 (Proposed) | dbc_library::tests::duplicate_library_identity_is_rejected_without_replacing_the_import | Added, not run |
| REQ-DBC-007 (Accepted), REQ-DBC-008 (Proposed) | trace_signal_filter::tests::exact_filter_never_matches_another_typed_id_with_the_same_names | Added, not run |

Local checkout DNS, cargo and rustfmt are unavailable. Windows/Linux exact-head
workspace and native CI are required before merge. DEV-011 remains In Progress;
no requirement status change. Full attribute/grammar scope, metadata presentation,
common typed resolver across all consumers (including Graphics alternatives and
Interactive Generator), persistent identity/reload fencing, performance/property
qualification and end-to-end native acceptance remain open. Coordinate shared
host/TX contracts with DEV-012/025/032, project identities with DEV-029 and load
qualification with DEV-009; no new TX capability or authorization is introduced.

### CI repair — PR #401

Workspace [CI 49029790574](https://github.com/JannisRln/CANexus-Studio/actions/runs/49029790574) at `9207c1a` failed formatting on Windows and Linux (two identical hunks in the exact filter regression); both project-state jobs passed. Clippy/build/workspace tests were skipped. Applied both exact rustfmt hunks in `7d3b05e`; no functional change. Native Linux job passed on the old head; native Windows was still running when inspected. Fresh exact-head workspace and native CI remain mandatory. No local formatter or test execution is claimed.

## Desktop description and line metadata (2026-12-14)

The desktop DBC library keeps, per message, the `BO_` declaration line, the first valid `CM_ BO_` description and the validated cycle time, and per signal the `SG_` line and `CM_ SG_` description (`DbcMessageRef::{line, description, signal_docs}`; shared `Arc<str>`, no per-frame cost). The Signal Explorer shows the first description line inline (60 characters, full text on hover), names the source file and line in the message and signal tooltips, appends the cycle time to the message summary and includes descriptions in the incremental search. The built-in demo DBC carries fabricated example comments. Tests: `signals::tests::dbc_descriptions_lines_and_cycle_times_reach_the_explorer`, `first_line_shortens_long_descriptions_by_characters`. The Trace Inspector's decoded-signal section also lists the DBC cycle time and message description of the matched message (`trace_signals::tests::inspector_lists_dbc_cycle_time_and_description`). Opening the file at the line (external editor) and node/environment metadata remain open; no native GUI walkthrough.

## Inspector alternative interpretations (2026-12-15)

REQ-DBC-007 (Accepted): the Trace Inspector's decoded-signal section adds a collapsed **Alternative interpretations (N)** branch when further enabled DBCs whose scope covers the frame's channel define the same identifier. Each alternative lists message, DBC, priority slot and scope, and its decoded signals (same signal limit and error text as the default). The count needs no decoding; signals are decoded only while the branch is open and only for the selected frame (CR-002, lazy). The default interpretation used by Trace, filters, Signal Explorer and the decoder is unchanged; alternatives are read only (no drag to filters in this increment). Tests: `trace_signals::tests::alternative_interpretations_follow_priority_enable_and_scope` (priority order, disabled DBC, channel scope, promotion when the default is disabled, no-collision case) and `inspector_renders_collapsed_and_open_alternatives` (synthetic egui render, closed and open). No native GUI walkthrough.
