# DWARF type and location catalog

**Ownership:** `feat/xcp-dwarf-types`; dependent on
[#135](https://github.com/JannisRln/CANexus-Studio/pull/135) at `58e8e395`.
This PR targets main so existing Windows/Linux workspace and native manifest
change gates run. Integrate #135 first and recheck the combined candidate.
**State:** implementation in progress; exact-head CI pending.

## Scope

ELF/DWARF plus optional versionable text metadata remains the primary workflow;
A2L is optional interoperability per ADR-007 revision 1.4. No A2L dependency
or new GUI, capture, or worktree mutation is introduced.

Use the established [gimli 0.32.3](https://github.com/gimli-rs/gimli/tree/0.32.3)
read-only library with default features disabled rather than a custom DWARF
binary decoder. The pinned release's `read` feature has no transitive
dependencies. Cargo.lock is prepared from the published checksum; locked
CI must verify the resolution. Both platforms must pass native desktop CI
because a Core manifest and workspace lockfile changed.

The catalog loads linked uncompressed ELF debug sections using the checked
ELF header and section reader. It indexes DIEs, including scopes and raw
unknown tags, with explicit entry, depth, unit, debug-section byte and name
budgets. All retained names borrow the ELF bytes. DIE offsets are artifact
local; references never become persistent aliases. Direct children skip
subtrees without expanding arrays; exact DIE lookup uses binary search.
Type links include unit-relative and debug-info references. Aliases and
qualifiers resolve with a bounded chain; pointers and references are not
dereferenced. Struct/class/union members, arrays, enums, bitfields and
declarations retain actual attributes, with missing and unsupported values
kept distinct. Member offsets are usable only when explicitly represented,
byte-addressable and inside the declared owner. Packed fixed-size array
element offsets use explicit counts/bounds and row/column ordering or the
C/C++ defaults; indices are zero-based ordinals, not language indices.
No host ABI is consulted. Dynamic locations, bitfield access, non-packed
strides, missing/contradictory bounds and unsupported types are not guessed.
A single DW_OP_addr in ET_EXEC is a static candidate only; ET_REL is
rejected before DWARF parsing, and ET_DYN candidates require relocation. These are not validated XCP mappings or permissions.

The initial supported profile does not apply ELF relocations, interpret
general DWARF expressions, load compressed, split/supplementary DWARF or
legacy separate .debug_types graphs, infer union/member offsets, or follow
abstract-origin/specification references. Raw enum constants and bit offsets
are retained; signedness of fixed-width constants and bitfield normalization
require target encoding interpretation before value access. No hardware I/O,
write operation, type fingerprint or full qualified-name resolver yet.
Both referenced string pools are validated once in linear time before gimli
resolves any strings (including CU attributes). Every NUL-terminated run must
fit the configured name cap, including unused compiler strings; malformed pools
and overlong runs fail closed. Resource limits bound retained entries and
section/name input; this is not
a measured performance or fuzz-hardening claim. The parser library may
allocate its own intermediate data.

## Requirements and verification

| Requirement | Implemented subset | Evidence to verify |
|---|---|---|
| REQ-ELF-001/002/004 | Uncompressed DWARF DIE and target layout catalog | Independent DWARF4/5, ELF32/64, both endians; actual compiler fixture on Linux. |
| REQ-ELF-005/006 | Preserve multiple variable matches; bounded alias resolution and pointer type inspection | Duplicate variables, alias cycle, no pointer traversal tests. |
| REQ-XCP-ELF-004/007/009 | Checked member/packed array offsets; unsupported locations distinguished | Padding, bounds, bitfield rejection, dynamic/relocatable locations, no I/O. |
| ADR-007 acceptance 4/5/10/17 | Partial layout and bounded parsing foundations | Malformed input, entry/depth/name budgets; GUI responsiveness and full bitfield support remain open. |

`tests/xcp_dwarf.rs` contains five portable tests with a matrix of independent
wire fixtures and one Linux-only test compiling a small C executable using
`cc` (the workspace CI Linux runner provides it). All existing XCP tests
remain. No status is promoted; local Rust tooling is unavailable. Shared
status/coverage changes belong to coordinated main integration.

Next: full symbol qualification and specification/origin resolution,
bitfield and target scalar codecs, artifact-scoped metadata/aliases,
validated XCP address mapping and read/write lifecycle.
