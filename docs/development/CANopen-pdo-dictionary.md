# CANopen scalar Object Dictionary and passive PDO mapping

Status: implementation in progress on `feat/canopen-pdo-object-dictionary`. Independent follow-up to #108 and parallel to #123. No change to active SDO state machines. Ownership: `canopen/dictionary.rs`, `canopen/pdo.rs`, `tests/canopen_pdo.rs`, separated module exports in `canopen.rs`, and this note.

## Design and supported profile

- Immutable sorted scalar entry metadata indexed by the exact 16-bit index / 8-bit subindex. Caller supplies an entry count bound. Duplicate addresses and index zero are rejected. SDO access metadata and directional PDO eligibility are separate and do not authorize any physical operation.
- Fixed-size Boolean (one byte), signed and unsigned 8/16/24/32/40/48/56/64-bit integers, REAL32/REAL64. Scalar decoding/encoding is exact little-endian, rejects wrong lengths, type mismatches and integer truncation, and preserves all floating-point wire bits including NaNs.
- Explicit source/channel/device/direction/ordinal and COB-ID. Predefined identifiers for PDOs 1–4; explicit typed CAN identifiers for other/remapped PDOs. A device's TPDO and another device's RPDO may share an identifier; the caller can decode both routes independently. Adapter Rx/Tx is only provenance.
- Compile active 32-bit mapping words against the immutable dictionary once. Only complete byte-aligned scalar mappings up to 8 bytes are supported. Validate mapping size, direction, referenced subentry and cumulative length. Supported RPDO dummy indices 0x0001–0x0007 with subindex zero consume space but do not produce values. Partial-width, bit-level, other dummy forms and unknown types are rejected rather than guessed. Empty maps are not active decoders.
- Exact payload length required. Unrelated identifiers, disabled routes, CAN FD and remote frames are ignored. Fixed arrays hold the mapping and decoded values. No per-frame heap allocation or dictionary lookup. Preserve source, channel, node, slot, mapping revision and original event identity/timestamp. No partial results on malformed payload. An observed RPDO does not prove that the target accepted/applied it.
- Caller owns device description selection, runtime mapping revision changes, loss/epoch policy and resource budgets across devices. Do not infer a mapping from the default CAN identifier or automatically modify it from observed SDO writes.
- This is not a full OD/EDS/DCF implementation. Variable-length types, arrays/records as compound objects, labels, limits/defaults, device-specific granularity, dynamic mapping negotiation, SYNC timing, actual PDO transmission, GUI and physical hardware acceptance remain separate.

## Requirements

| Requirement | Evidence | Remaining |
|---|---|---|
| REQ-OPEN-003 (Proposed) | Typed scalar dictionary, compiled PDO mapping and immutable frame decoding | Full device descriptions and application integration |
| REQ-OPEN-007 (Proposed) | Source/channel/node/slot/revision provenance and independently configured routes | Network workspace and runtime mapping updates |
| REQ-OPEN-004 (Proposed) | Scalar schema suitable for a later importer | EDS/DCF parsing, profile and file interoperability |
| REQ-OPEN-008 (Proposed) | Passive-only PDO analysis and pure scalar serialization | Authorized live configuration |

References: [CiA PDO protocol](https://www.can-cia.org/can-knowledge/pdo-protocol), [CANopenNode Object Dictionary types](https://canopennode.github.io/CANopenNode/md_doc_2objectDictionary.html), [CANopenDemo PDO tutorial](https://github.com/CANopenNode/CANopenDemo/blob/master/tutorial/PDO.md). These document the selected profile, not a conformance claim.

## Verification

Thirteen focused integration tests cover scalar wire vectors, all supported integer widths, signed extension, bounds, floating point bits, dictionary validation, predefined and remapped routes, multiple node interpretations, malformed mappings/frames, dummy offsets, full eight-slot and 64-bit PDOs, atomic malformed-value rejection and virtual adapter observations. Initial hosted Rustfmt differences were corrected from the exact diagnostics. Core-only scope under CI.md; Windows/Linux locked workspace checks required. No local Rust toolchain. Requirement statuses remain unchanged. No shared BACKLOG/STATUS edits while integration documentation is active.
