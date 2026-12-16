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

## Increment — explicit curve and map declarations (REQ-XCP-UX-009 partial, 2026-12-16)

Module `canexus_core::xcp::characteristic` adds an optional `metadata.characteristic` field to a metadata record. An array is never inferred as a curve or map: only a declaration with explicit axes turns it into one.

- **`Curve { x }` and `Map { x, y, order }`.** For a map, `order` (`x_major` = `values[x][y]`, `y_major` = `values[y][x]`) is a required fact and is never guessed from DWARF.
- **Axes are one of two kinds:**
  - `Fixed { points, name?, unit? }`: 2–1024 finite, strictly increasing breakpoints in physical units.
  - `Symbol { symbol }`: a one-dimensional array in the same artifact. Its unit and conversion come from its own metadata.
- **Checks when loading:**
  - Axis validity.
  - No axis may refer to its own value symbol.
  - The two map axes may not share a symbol.
  - Fixed maps have at most 65 536 cells.
  - Unknown fields are rejected.

  A failed check reports `InvalidMetadata`; an unknown field is reported as a JSON error. Existing metadata files without the field are unchanged.
- **`Characteristic::resolve_shape`** re-resolves against the current artifact and compares the declared rank, order and axis lengths with `Catalog::array_extents`. A mismatch is reported (`ValueRank`, `AxisRank`, `LengthMismatch`, `AxisSymbol`, `TooLarge`) and never padded, truncated or transposed. No target memory is read and nothing is cached across builds.
- **`Shape::ordinals(x, y)`** returns the DWARF ordinals of a breakpoint's value in the declared storage order.

| Test | Scenario |
|---|---|
| 4 unit tests in `xcp::characteristic` | Fixed-axis bounds, monotonicity, NaN/∞ rejection, self-reference and shared axis refused, oversized fixed maps, storage-order ordinals |
| `xcp_characteristic::declared_curves_and_maps_match_the_compiled_extents` | Linux `cc -gdwarf-4` firmware: curve with symbol axis, y-major map with symbol and fixed axis, undeclared array stays plain |
| `…::mismatched_declarations_fail_closed_instead_of_being_reshaped` | Wrong order, wrong rank, wrong axis length, two-dimensional and missing axis symbols |
| `…::invalid_declarations_are_rejected_when_loading` | Non-increasing points, self-reference, missing map order, unknown field |

Open gaps:

- A2L import of curves and maps (`AXIS_PTS`, `COM_AXIS`).
- Curve and map editors and the Graphics integration.
- Dataset payloads for arrays, curves and maps.
- ~~Batch write with readback through the calibration owner.~~ See *Explicit apply of a value set* below.
- The storage contract's typed dataset schema (DEV-029).

### Element writes of declared characteristics (2026-12-16)

Before this change, the calibration owner looked up conversion and limits only for the exact symbol reference. An element selector of a curve or map (`table[1, 2]`) therefore had identity conversion and no physical limits, and could be written with a raw value outside the characteristic's range. `Definitions::effective_metadata` closes this gap:

- An exact record still wins.
- A direct element selector without its own record inherits the record of a declared curve or map on its parent selector, or on aliases of it.
- Differing declarations are refused (`calibration::Error::AmbiguousMetadata`).
- An undeclared array still gives its elements no semantics.

`Definitions::element(symbol, ordinals)` builds the element selector of one breakpoint value, expanding an alias. Combined with `Shape::ordinals`, editors and dataset apply can address each value through the ordinary single-value write path, including authorization, identity, write-map and readback rules.

Tests:

- `calibration_tests::characteristic_elements_are_written_with_the_declared_conversion_and_limits` (virtual ECU, 2×3 fixture map). It fails without the fix with `Codec(Inexact)` instead of `OutsidePhysicalLimits`.
- `xcp_characteristic::elements_inherit_the_declared_characteristic_semantics`
- `xcp_characteristic::alias_declarations_are_inherited_and_conflicts_are_refused`

Local Linux, Rust 1.100.0: fmt and Clippy (`-D warnings`) passed; workspace tests 2631 passed, 0 failed, 57 ignored.

### Explicit apply of a value set (2026-12-16)

`canexus_core::xcp::characteristic::apply::Apply` applies a complete curve or map value set explicitly (REQ-XCP-UX-009). It is a sans-I/O sequence: it emits `Request::{Prepare, Commit, Read}` and the caller maps each request to the calibration owner's ordinary single-value operations. TX authorization, identity gates, write maps, conversion and limits are therefore not duplicated or bypassed.

- **Value order.** Values are passed with x varying fastest (`values[y * x_len + x]`). `Shape::ordinals` maps each breakpoint to the declared storage order, so a y-major map is never transposed.
- **All or nothing before the first write.** Every value is checked (finite, effective metadata unambiguous, physical-to-raw conversion within limits). If any value fails, the plan is finished immediately: invalid values are `Rejected`, all others `NotAttempted`, and nothing is sent.
- **Verified per value.** A value is `Verified` only after its readback equals the requested physical value exactly. Otherwise it is `Mismatch`.
- **Stop at the first failure.** The following all end the sequence: a mismatch, an ECU negative response (`EcuRejected`), a local refusal by the owner (`Refused`), or a transport or session interruption (`Interrupted`). An explicit stop ends it too. Values not reached become `NotAttempted`. A value that was committed but not verified is never reported as not attempted.
- **No automatic recovery.** There is no retry, no rollback and no re-apply after reconnect.

Tests:

- Four unit tests in `xcp::characteristic::apply`:
  - Request order.
  - Ignored foreign events.
  - Mismatch stop.
  - Refusal, interruption and stop after commit.
  - ECU rejection.
- `calibration_tests::characteristic_value_set_is_applied_and_verified_element_by_element` (virtual ECU, 2×3 y-major fixture map):
  - All six values are verified, and element (x=2, y=1) holds raw 200.
  - An invalid set (above the limit and NaN) is withheld completely.
  - A wrong length is refused.
  - An explicit stop after two values leaves the rest not attempted.
  - An ECU without writable memory rejects the first download, and the sequence stops.

Open gaps:

- The dataset storage schema for arrays (DEV-029).
- The desktop binding of the sequence and the editor UI.
- A2L import.

Local Linux, Rust 1.100.0: fmt and Clippy (`-D warnings`) passed; workspace tests 2636 passed, 0 failed, 57 ignored.

### Scalar value sets (2026-12-16)

`Apply::scalars(definitions, &[(SymbolRef, physical)])` applies an independent scalar value set, such as the current scalar calibration dataset baseline (`[values]`). It uses the same all-or-nothing validation, verified readback and stop rules as a characteristic.

- **Order.** Values are applied in the given order. The entry's `x` is the list index and `y` is 0.
- **References.** The caller's reference is kept for the request, so an alias's expected-type contract and its metadata still apply.
- **Duplicates.** Duplicates are compared canonically, with aliases expanded: the same object named by alias and by path is refused (`PlanError::Duplicate`).
- **Unknown aliases.** An unknown alias is refused (`InvalidSymbol`).
- **Size limit.** At most `MAX_SCALAR_VALUES` (65 536) values are accepted (`TooMany`).
- **Empty set.** An empty set is finished immediately.

Mapping the stored text keys of a dataset to `SymbolRef` is not defined yet; it belongs to the dataset schema owner (DEV-029).

Tests:

- Two unit tests: order and caller reference, alias limits withholding the set, duplicates by alias and path, unknown alias, oversize, empty set.
- The virtual-ECU apply test also runs a two-value scalar set through the owner, and both values are verified.

### Read-only comparison with the ECU (2026-12-16)

`canexus_core::xcp::characteristic::compare::Compare` compares a stored curve, map or scalar value set with the values the ECU holds. It uses the same value order and planning rules as `Apply`, but it only issues the owner's ordinary `read`, one value at a time. Nothing is written.

Each value gets one result:

| Result | Meaning |
|---|---|
| `Equal` | The exact physical value matches. |
| `Differs { ecu }` | The ECU holds a different value, which is reported. |
| `Unconvertible` | The ECU raw value has no physical value under the current metadata. |
| `EcuRejected` | The ECU rejected the read of this value. The comparison continues with the next value. |
| `Refused` | The calibration owner refused the read locally. The comparison stops. |
| `Interrupted` | Transport or session loss. The comparison stops. |
| `NotRead` | Not reached after a stop. |

Stored values are compared even when they fall outside the current limits, so an offline set shows its actual difference. `summary()` counts the equal, differing, unknown and pending values.

Tests:

- Two unit tests in `xcp::characteristic::compare`:
  - Order and classification.
  - Rejection continues; refusal, interruption and stop end the comparison.
- The virtual-ECU apply test now also compares:
  - After the apply, the set reads as six equal values.
  - A changed set reports `Differs { ecu: 10.5 }` for the changed value, with the other five equal.
