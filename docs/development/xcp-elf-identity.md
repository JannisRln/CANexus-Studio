# ELF-first XCP build identity

**Ownership:** `feat/xcp-elf-identity`.
**Base:** `e740863967b30b76220fe25ecb7e73ec3ad4a922` with
[#110](https://github.com/JannisRln/CANexus-Studio/pull/110) and
[#121](https://github.com/JannisRln/CANexus-Studio/pull/121) integrated.
**State:** implementation in progress; exact-head CI and integration pending.

## Owner decision (2026-12-05)

The application prioritizes ELF/DWARF and optional Git-friendly text metadata.
A2L import/export and standalone A2L sessions are optional interoperability
goals, not prerequisites. No implicit A2L generation on build or load.
[ADR-007](../requirements/19-adr-007-elf-dwarf-symbol-calibration.md) revision
1.4 supersedes the earlier same-day ELF-only decision. Stable requirement IDs
remain, including REQ-XCP-002 and REQ-XCP-007. The existing TOML examples
are illustrative, not a final schema decision; JSON is not ruled out.
The metadata contains semantic definitions, transport/event configuration and
an explicit identity contract, never a generated list of build addresses.
The ELF remains the source of target symbol/type/location information.
Do not generate runtime caches or address lists in ECU worktrees.

## Implemented subset

- GET_ID (0xFA) type 0 or user-defined 128..255. A2L/reserved types are
  not implemented in this identity subset and are rejected before transmission.
  Mode 1 inline data and mode 0 deferred
  transfer via single-CTO UPLOAD (0xF5). Length is in bytes, upload count
  is in negotiated addressable elements. Reject unsupported modes,
  misaligned deferred lengths and more than 4096 identity bytes. Other
  commands, rejected uploads, timeout, malformed response or disconnect
  clear the identity cursor; no arbitrary MTA read is exposed.
- Virtual ECU fixture supports one configured identity and both transfer
  modes. Each endpoint owns its cursor. No hardware I/O or write operation.
- ELF GNU build ID extraction from ELF32/ELF64 section and program notes
  in both byte orders. Checked bounds and arithmetic; bounded header/note
  counts; no allocations or dependency additions. Missing IDs are reported
  separately from malformed ELF, conflicting notes and unsupported extended
  numbering. This is not a general ELF/DWARF symbol/type parser.
- ELF symbol catalog (`xcp::symbols::Catalog`) uses the same checked
  ELF header reader. Prefer static symbols; fall back to dynamic symbols
  if no static table exists. Preserve raw names, kinds, bindings, visibility,
  values, sizes and artifact-local entry IDs. Exact-name lookup is binary
  search, and duplicate matches are reported, never selected by order.
  Named static objects in allocated, non-TLS executable sections are
  address candidates only after size, section and target-width validation.
  Undefined, special, TLS, relocation-dependent and other unsupported
  locations remain distinguishable. Configurable entry/name budgets and
  checked allocations bound index construction. No DWARF data types,
  relocation application, XCP memory mapping or write permission is inferred.
- Explicit `BuildIdContract` selects a vendor-specific GET_ID type whose
  value is the ELF GNU build ID encoded as hexadecimal ASCII. The type
  number is configured by the ECU integration, not standardized by CANexus.
  A descriptive ECU name, absent ID, wrong ID type or malformed identifier
  does not establish a match. Comparison consumes completed observations
  only; the endpoint owner must not pass partial or stale identities.
  Matching a linker identifier does not authenticate firmware, establish
  memory mapping, or grant access. The ordinary ECU access checks and
  mismatch acknowledgement rule in ADR-007 remain applicable to future writes.

Wire layouts checked against
[pyXCP types](https://github.com/christoph2/pyxcp/blob/master/pyxcp/types.py)
and the [ASAM XCP known-issues list](https://www.asam.net/fileadmin/Standards/MCD-1_XCP/LOKI_ASAM_MCD-1_XCP_1-5-0.pdf)
regarding multi-command identification uploads. No conformance claim.

## Requirements traceability

| Requirement | Implementation | Evidence / remaining work |
|---|---|---|
| REQ-XCP-002 (Proposed), REQ-ELF-001 (Proposed) | GNU build-ID extraction from ELF | Four-format program/section note fixtures, malformed/missing/conflicting ID tests; general DWARF catalog and metadata loader remain open. |
| REQ-ELF-002/003/005, REQ-SYM-002 (Proposed) | Bounded ELF symbol-table catalog with exact-name resolution and duplicate diagnostics | ELF32/64 and endian fixtures, real Linux artifact, rebuild-address change; hierarchical DWARF catalog, aliases and type comparison remain open. |
| REQ-XCP-ELF-002 (Proposed) | Static ELF object address candidate and simulated read | A2L-free fixture with explicitly mapped XCP address; production mapping, type resolution and authorization remain open. |
| REQ-XCP-007 (Accepted), REQ-XCP-008/009 (Proposed) | Configured GET_ID contract and compatibility comparison | Two virtual endpoint results, matching/mismatched/unknown cases; production endpoint/artifact association and UI remain open. |
| REQ-XCP-ELF-001/007 (Proposed) | Bounded identity transfer and invalidation | Golden wire fixtures, padding, length, ECU rejection, recovery; production binding lifecycle still open. |
| REQ-XCP-ELF-008 (Proposed) | Explicit Match/Mismatch/Unknown result | No write commands or UI acknowledgement yet; no special development mode. |

The integration suite `tests/xcp_identity.rs` adds independent ELF and
wire fixtures as well as a simulated ELF-to-ECU compatibility flow.
The suite `tests/xcp_elf_symbols.rs` adds symbol-table fixtures for both ELF
classes and byte orders, ambiguous and unsuitable symbols, dynamic fallback,
stripped artifacts, malformed bounds, name/index limits, target-width overflow,
address-only rebuild changes and a complete simulated read of an ELF object
without A2L. Linux also indexes the actual test executable.
Existing virtual ECU negative-command tests are adjusted for newly
supported GET_ID/UPLOAD. Local Rust tooling is unavailable; the current
Core-only PR requires exact-head workspace CI on both Windows and Linux.
No native desktop change, no requirement implementation/verification
status promoted. Shared development status will be reconciled after
integration.

Next: DWARF type/location resolution and hierarchy, stable qualified selectors,
artifact-scoped bindings and explicit metadata overlay, then production XCP transport
routing and guarded scalar reads/writes. Keep any future A2L parser optional
and independent of the primary ELF workflow.
