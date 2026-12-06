# Stable XCP symbol references and JSON metadata

**Ownership:** `feat/xcp-symbol-metadata`. In progress.
**Dependencies:** [#135](https://github.com/JannisRln/CANexus-Studio/pull/135)
then [#166](https://github.com/JannisRln/CANexus-Studio/pull/166), based on
verified DWARF revision `e673c413550e514c1c23c2819e8700c2fc30fbbf`.
Both preceding PRs remain independently reviewable; integrate in order and
refresh this branch against the integrated base. This PR targets main so
the existing manifest-change native desktop gates run.

## Implemented format (initial version 1 profile, not a final schema decision)

ELF/DWARF remains authoritative for addresses and target type facts. A2L
remains optional and is not required by this feature. JSON is selected for
the first optional symbol/semantic file profile; the existing TOML project
manifest and optional future TOML support are unaffected. File loading and
project-relative resolution belong to the ADR-006 resource owner; this
module receives the already resolved source labels and immutable bytes.
No files or caches are generated in ECU worktrees.

Example alias file (e.g. `symbols/motor.json`):

```json
{
  "schema_version": 1,
  "namespace": "motor",
  "symbols": [
    {
      "id": "speed",
      "selector": {
        "root": "motor",
        "unit": "motor.c",
        "scope": [],
        "steps": [
          {"kind": "member", "name": "speed"}
        ]
      },
      "expected": {"byte_size": 4, "encoding": 7}
    }
  ]
}
```

`motor.speed` is a stable alias. Namespace and ID segments permit ASCII
letters, digits, underscore and hyphen; namespaces may have several
dot-separated segments. Selectors contain exact DWARF UTF-8 names, optional
compilation-unit name and optional exact named ancestor path (empty means
compilation-unit level, omitted means unrestricted). Members and array
ordinals are separate structured steps rather than a delimiter-based path
language. Array step example: `{"kind":"element","ordinals":[1,2]}`.
Ordinals are zero-based, not language-level subscripts. No pointer-follow
step, address, DIE offset or wire mapping is accepted. Optional expected
size and numeric DWARF base encoding detect a subset of type changes, not
a full structural fingerprint. Unknown/ambiguous targets stay unresolved.

Example semantic file (e.g. `metadata/motor.json`):

```json
{
  "schema_version": 1,
  "symbols": [
    {
      "symbol": {"kind": "alias", "id": "motor.speed"},
      "metadata": {
        "display_name": "Motor speed",
        "unit": "rpm",
        "min": 0.0,
        "max": 10000.0,
        "conversion": {"kind": "linear", "scale": 0.5, "offset": 0.0}
      }
    }
  ]
}
```

A direct reference is also supported:
`{"kind":"direct","selector":{"root":"temperature"}}`.
Direct selectors do not require any alias or metadata document. Metadata
is keyed by exact logical reference, not merged by resolved address;
different aliases may intentionally have different semantics. The supported
fields are display name, unit, description, physical min/max and identity
(default) or linear conversion. Raw observations outside limits remain
visible. Inverse conversion rejects nonfinite inputs/results and physical
limit violations. This f64 conversion is not an integer representation
codec: exact 64-bit integer representation, quantization policy and
write-time target validation remain separate. Metadata never grants access.

## Determinism and lifecycle

- Strict deserialization rejects unknown fields, duplicate object fields,
  unsupported versions and malformed values, including attempted structural
  overrides. Files are sorted by supplied source label before validation;
  duplicate source identities and duplicate aliases/metadata keys are
  rejected with both source labels and zero-based record positions where
  applicable. JSON syntax diagnostics retain line and column.
- Configurable file count, per-file byte count, total bytes and record
  count limits; bounded selector paths, string lengths and dimensions.
  Load returns no partial definition set on failure. JSON's parser owns
  intermediate allocations; no hostile-input fuzz/performance guarantee.
- Named DWARF variables are indexed once by raw name and DIE ID. Exact-name
  lookup uses binary searches and only scans matching candidates for scope
  qualification; a 1024-unit fixture checks ordering and complete matches.
  This is an algorithmic bound, not a measured latency claim.
- Definitions are instance-local immutable maps. References to absent
  aliases/symbols survive loading. Each resolution borrows the current
  DWARF catalog, repeats exact lookup, checks explicit type expectations,
  owner/member/element bounds and target pointer-width address overflow.
  No previous-build address is reused. The result is a static ELF
  byte-address candidate, not an XCP address mapping/session permission.
- Packed array total sizes can now be inferred from explicit dimensions
  even when the compiler omits DW_AT_byte_size, with checked products,
  depth limit and rejection of inconsistent or unsupported strides.
- The module never rewrites input bytes. A project-file save/editor and
  round-trip serializer are not implemented. Source labels are supplied by
  the resource owner; this is not the ADR-006 path security service.

## Requirements / tests

| Requirement | Implemented subset | Evidence |
|---|---|---|
| REQ-ELF-003/005, REQ-SYM-001/002/003 | Logical selectors, stable aliases, exact matching and limited expected type contract | Rebuild, explicit rename, duplicate names in different units, wrong scope and changed size. |
| REQ-META-009/010/011 | Separate optional JSON metadata, deterministic validation and provenance | Six portable JSON tests: separate inputs, conflicts, schema, semantic validation, limits, conversions. |
| REQ-ELF-004, REQ-XCP-ELF-002/004/007/009 | Nested static member/array resolution with bounds; no implicit pointer dereference | Four new DWARF integration tests and extended Linux compiled C fixture. |
| REQ-XCP-ELF-005 | Identity/linear raw/physical numerical conversion | Negative scale, physical bounds, nonfinite values; target representation still open. |

No A2L implementation, GUI, ECU I/O, project-relative file loader,
full type fingerprint or session-scoped binding in this increment. Shared
status and requirement promotion are deferred to coordinated integration.
Workspace and native CI must verify the exact head; local Rust tools are
unavailable. The serde and serde_json packages already existed in the
workspace lockfile; only the Core dependency list changes here.
Coordinate Cargo.lock with hardware PR #165 and later main changes.
