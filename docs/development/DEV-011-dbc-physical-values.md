# DEV-011 integer signal scaling

This increment builds on the [integer decoder](DEV-011-dbc-integer-decoding.md). DEV-011 remains open pending import and decoding integration.

| Requirement | Implementation | Test and status |
|---|---|---|
| REQ-DBC-002 (proposed) | [DbcPhysicalConversion](../../crates/canexus-core/src/dbc/signal.rs) validates finite factor and offset, applies affine scaling and retains the original signed or unsigned integer. Values rounded during conversion to f64 remain exact in the raw field. | Local Linux signal tests passed with Rust 1.100.0. They cover signed factors and offsets, constant-valued signals, rejected non-finite definitions/results, and rounding of 64-bit raw values. Coverage remains partial. |
| REQ-DBC-006/007 (accepted), REQ-DBC-008 (proposed) | The existing channel and DBC priority catalog chooses the definition before scaling. The raw CAN observation stays unchanged. | The [virtual capture integration fixture](../../crates/canexus-core/tests/dbc_decode_pipeline.rs) delivered a CAN FD frame and decoded independent physical values from two definitions. The local fixture passed. Product integration remains partial. |

A zero factor yields a constant physical value. The conversion computes only decoding and applies no validity range or unit policy. Import, multiplicity of signals, multiplexing, value tables, physical-to-raw encoding and GUI integration are separate.
