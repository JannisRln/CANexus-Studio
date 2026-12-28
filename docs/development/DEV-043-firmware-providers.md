# DEV-043 — Firmware type engine and compiler/provider support

**Status:** In Progress on the canonical type branch; owner-directed product requirements recorded in [firmware providers](../requirements/firmware-providers.md), REQ-FW-001–020. Enums and bitfields can be read live; no provider SDK implementation claimed. The existing DEV-029 artifact/resource store, DEV-017 authorization/measurement service and DEV-025 native views remain authoritative. DEV-026/DEV-033 public SDK gates are not waived. Independent increments can proceed under AGENTS.md while unrelated parent gates remain open.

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

## Canonical type engine increment (2026-12-17)

Branch `feat/DEV-043-canonical-firmware-types`, base `4721ab7d` (#505). The existing `canexus-firmware-debug::dwarf::Catalog` remains the only raw graph. New `types::TypeGraph` provides checked, artifact-local normalized views and by-value validation, retaining DIE and compilation-unit identity and raw facts. No host ABI inference or duplicate parser. Array dimensions remain lazy; pointer targets are not followed. Existing XCP integer scalar encoding/decoding delegates to the same exact integer codec; no change to XCP access, scheduling or write authorization.

| Requirement | Implementation | Evidence / limitation |
|---|---|---|
| REQ-FW-001/006 | Canonical type views, checked size, alignment, member extents, array shape, qualifier chains, by-value recursion/overlap detection; bitfield and union storage differentiated | Independent wire fixture and codec tests added; actual platform results pending |
| REQ-FW-004 | Explicit signed/unsigned enum storage, raw fixed-width forms and SLEB/ULEB values, exact 64-bit values, aliases, unknown discriminants | DWARF2–5 synthetic ELF fixtures; no signedness inference for missing representation |
| REQ-FW-005 | DWARF2 legacy high-order offsets, DWARF4+ data-bit offsets, constant member expressions, cross-byte and 64-bit decode, explicit storage extent where known | Both byte orders and malformed bounds tested in fixtures; vendor ABI and unproved layouts remain unsupported |
| REQ-FW-007/010 | Raw facts retained, normalized type provenance and separate offline access API; no fabricated build identity or permission | Existing identity and live operation gates unchanged |

Unsupported representations (including unknown enum signedness, conflicting layout, dynamic locations, unqualified special float/boolean ABI, unsupported type encodings, vendor-specific offsets, implicit pointer access) remain unavailable. New enum/bitfield codecs were offline in this increment; live reading followed later (see below). No change to external provider SDK/selection or portable schema. Actual compiler-memory oracle, real owner firmware, per-unit producer/profile evidence and remaining F01–F12 qualification are separate open gates.

Local checkout DNS and Cargo/Rustfmt unavailable. Source reviewed; exact-head Windows/Linux workspace and native desktop checks required before integration. No requirement or task completion claimed.

## Bitfields as measurement values (2026-12-28)

Enums and bitfields are read through the same prepared codec as other scalars (REQ-FW-008).

- **Bytes read:** the smallest aligned 1, 2, 4 or 8 bytes that hold the whole field and stay inside its record. A field in a packed record may have only an unaligned unit. A field without any such unit (it spans nine bytes, or the record is too small) is not measurable. The address of the row is the address of these bytes.
- **Value:** the field is cut out and sign-extended; the bits around it do not count. Enum labels are looked up with the value of the field. An enum bitfield whose compiler states no signedness is read as unsigned.
- **Writes are refused** everywhere (`UnsupportedType`), because the neighbours of the field share its bytes. REQ-FW-009 asks for a write that keeps them; that is open.
- **Recording:** the decode context of an XCP recording stores first bit and width of a field. A context with bits outside the integer is refused.
- **Comparison of two builds:** another first bit or width is a changed layout, a moved record only a changed address.
- **DWARF of packed records:** GCC and Clang describe bitfields of packed records in DWARF 2–4 with a container longer than the record or with a negative bit offset. This is accepted for little endian only, where compiled programs prove it. Big endian stays refused.
- **Union members** without an offset start at the union. **DWARF 5 variables of Clang** take their address from `.debug_addr`.
- **Limits:** an ECU with word granularity may refuse the narrow read. No big endian compiler output and no real ECU was tested.

## Compiler and target evidence (2026-12-28)

`toolchain::Toolchain` collects what an artifact says about its build (REQ-FW-002).

- **Per unit:** compiler family, version, language, recorded options that change the data layout (for example `-fshort-enums`), DWARF version and address width. Units that agree in all of them form one group.
- **Families:** the texts of GCC, the GNU assembler and Clang are understood, also from vendor toolchains built on them. Every other text is shown unchanged and nothing is concluded from it.
- **Target:** machine, address width and byte order from the ELF header. An unknown machine is shown with its number.
- **States:** a unit without a compiler name is *missing*, a text that is not UTF-8 is *unreadable*. Different compilers, layout options or address widths are notes. Wider addresses than the ELF file can have are a conflict.
- **No influence on layouts:** a type is always read as the DWARF of its own unit describes it. Neither a compiler name nor an option changes a size, a sign or an address.
- **Where:** Symbol Explorer, Options (target, compilers with most units, notes) and details of the selected variable (compiler of the unit that defines its type); `canexus-cli project elf-info <PROJECT> <ELF_INDEX>`.
- **Limit:** options are only known if the compiler records them. GCC does by default, Clang only with `-grecord-command-line`.

## Definition of done

All applicable F01–F12 scenarios have traceability from requirement through implementation and reproducible test at the integrated revision; a third party can install a provider after host build, unsupported variants fail explicitly, generic parsing and unrelated capture/save remain available, and no existing identity/authorization gate is weakened. Claims are limited to the tested compiler/target/options/capability matrix. Release placement and external SDK freeze remain governed by existing decisions.
