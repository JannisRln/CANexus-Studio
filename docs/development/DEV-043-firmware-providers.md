# DEV-043 — Firmware type engine and compiler/provider support

**Status:** Planned implementation; owner-directed product requirements recorded in [firmware providers](../requirements/firmware-providers.md), REQ-FW-001–020. No runtime or SDK implementation claimed. The existing DEV-029 artifact/resource store, DEV-017 authorization/measurement service and DEV-025 native views remain authoritative. DEV-026/DEV-033 public SDK gates are not waived. Independent increments can proceed under AGENTS.md while unrelated parent gates remain open.

## Starting evidence and boundaries

- #491 merged on main as `09789a2`; exact PR head `33a5305` workspace and native desktop workflows succeeded. This fixes offline indexing being blocked by InvalidNote; owner firmware native acceptance remains open. Actual local ELF inspection with readelf confirmed ELF32 little-endian TriCore and nonstandard textual .version_info SHT_NOTE; do not publish owner firmware.
- Existing DWARF catalog records enum/enumerator, bit-size and legacy/data bit offsets; existing metadata resolution, scalar codec, calibration and native scalar projection refuse several non-base/bitfield types. Semantic comparisons already cover some enum/bitfield changes (#264), not end-to-end typed access. Reuse those modules and tests; no competing parser or type projection.
- Core read/DAQ/write eligibility and authorization must remain independent; do not implement unconditional read-modify-write or reinterpret unknown ABI data.

## Ordered independently verifiable increments

| Increment | Owner / coordination | Deliverable | Requirements / gates |
|---|---|---|---|
| 1 — Canonical graph | DEV-043 Core, DEV-029 resource owner | Shared raw/canonical type and provenance contracts, generic provider, independently validated layout and exact integer representations; use existing DWARF and symbol selectors. | 001/004/005/006/007/010, F01/F03/F04/F05 |
| 2 — Detection/registry | DEV-043 Core, DEV-029 | Per-unit compiler/ABI detection, deterministic registry/selection, conflict diagnostics, generation fingerprints, declarative profile candidate. | 002/003/010/013/015, F02/F10/F11 |
| 3 — Runtime integration | DEV-017/012 and DEV-043 | Prepared enum/bitfield codecs for read, polling and DAQ; safe conditional writes, typed failures and authorization; virtual ECU evidence. | 008/009/012/015/018, F06/F07/F11 |
| 4 — External provider SDK | DEV-043 with DEV-017/026/033 | Versioned manifest and capability contracts, isolated worker/other qualified isolation, bounded artifact view, output validation and independently installed example. Do not freeze external ABI prematurely. | 011/012/013/018/020, F08/F09 |
| 5 — Project & UX | DEV-029/025/042 | Optional typed provider config, generation-safe save/reload, existing plugin inventory, compatibility Inspector and shared enum/bitfield controls; CLI/script parity. | 014/015/016/017, F06/F10/F11 |
| 6 — Toolchain qualification | DEV-043 with DEV-009, owner test bench | Golden fixtures, generic GCC/Clang and TriCore candidate provider qualification; compatibility matrix; actual memory/ABI oracle, Windows/Linux native and performance evidence. | 019/020, F01–F12 |

Each increment records exact base/head, owned interfaces, tests and remaining gaps. Requirements remain Accepted until evidenced; parent tasks remain open. No schema or permission change without coordinated implementation. Follow cargo fmt, locked Clippy/build/workspace tests, applicable native CI and independent review as required. Real hardware and proprietary compiler/firmware qualification may require an owner-side bench and cannot be inferred from synthetic CI.

## Definition of done

All applicable F01–F12 scenarios have traceability from requirement through implementation and reproducible test at the integrated revision; a third party can install a provider after host build, unsupported variants fail explicitly, generic parsing and unrelated capture/save remain available, and no existing identity/authorization gate is weakened. Claims are limited to the tested compiler/target/options/capability matrix. Release placement and external SDK freeze remain governed by existing decisions.
