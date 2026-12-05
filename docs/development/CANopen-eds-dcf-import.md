# CANopen EDS/DCF import

In progress on feat/canopen-eds-dcf-import, stacked on #130 (scalar dictionary/PDO mapping). Do not merge before the dependency is integrated and the final combined tree passes required checks. No GUI, session, ingest, manifests, shared project-state or CI changes.

## Supported scope

- Bounded UTF-8/ASCII INI input, expanded metadata byte ceiling (including BOM and CRLF), case-insensitive keys, source line diagnostics, duplicate rejection and preserved raw sections.
- Explicit scalar VARs, ARRAY/RECORD subobjects and compact ARRAY leaf expansion. Unsupported leaf type numbers remain visible as raw metadata; scalar dictionary contains supported types only.
- Names, access, PDO eligibility, defaults, configured values and limits preserved. Scalar evaluation rejects overflow/type errors, supports decimal/octal/hex, signed wire patterns and checked $NODEID+offset expressions. DCF ParameterValue takes precedence; invalid configured values do not fall back. DCF commissioning node checked against explicit selection.
- Compiles explicit RPDO/TPDO communication and active mapping values using #130. Disabled or zero-entry maps yield no active decoder; missing or invalid values are errors. Preserve standard versus extended ID and bound route to source/channel/node/revision.
- Project-relative lexical resolution via ProjectPathContext; bounded reader supplied by an authorized resource owner. No implicit file access, external upload/download files, writes or automatic hardware configuration. EDS defaults are not proof of actual live mappings.

## Traceability and limitations

Partial REQ-OPEN-004/003/007/008. This is a read-only selected CiA 306 text profile, not full CiA conformance. CompactPDO synthesis, vendor encodings, compound/variable typed values, full mandatory-object/profile conformance, project schema and GUI integration remain open. A separate semantic validation pass reports invalid scalar defaults/configured values, limits and inconsistent explicit object lists, while unsupported scalar types remain visible. The raw sections retain unsupported metadata. No status promotion.

Reference: CiA 306 series (https://can-cia.org/can-knowledge/cia-306-series-electronic-device-description-edd). No copied implementation.

## Verification

Fourteen focused tests, including compact text amplification and semantic diagnostics. Initial formatting differences corrected from hosted Rustfmt. Locked Windows/Linux workspace CI required; no native desktop integration changed. Native suite required after merge on main. No local Rust toolchain.
