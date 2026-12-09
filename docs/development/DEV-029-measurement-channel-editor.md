# DEV-029 — Portable measurement channel editor

Status: implementation increment, not yet accepted. Base: `2abaaed`.

## Operator workflow

In Setup → Project, open an existing project and expand Measurement configuration.
Add and remove logical CAN/CAN FD channels, choose nominal/data bitrates, and
explicitly save or discard the draft. The project is not switched with a dirty
channel draft; physical capture starts only with saved settings and current
local mappings. Unsaved drafts are in-memory only, including on application
exit. New CAN channels start at 500 kbit/s as an editable draft, not an
automatically opened adapter. CAN FD defaults to 2 Mbit/s data rate when selected.

The existing project manifest edit session serializes workspace and channel
writes on one worker at a time, verifies the original bytes, validates the
result with the existing schema, preserves unrelated TOML sections, and
atomically replaces the same `canexus.toml`. A changed channel section is
regenerated in deterministic name order; comments within that section can be
lost on an explicit edit. Unknown or invalid existing channel fields block
editing until repaired manually. External edits cause a conflict rather than
silent overwrite. No extra ECU runtime files are introduced.

After a successful save, reload local mappings against the new definitions.
Removed logical names remain stale in the local store; newly added names are
unmapped unless a local mapping already exists. Hardware selection, acquisition
authorization and transmit arming are not persisted by this editor. Existing
Vector capture checks and its revision-bound ephemeral TX choices still apply.
The virtual demo does not consume physical project channel definitions.

## Requirements and evidence

| Requirement | Implementation / authored tests | Status |
| --- | --- | --- |
| REQ-PROJ-004/006/009 | Explicit channel-only save, no-op, invalid data refusal, separate checkout test | Partial; CI pending |
| REQ-PROJ-012, REQ-HAL-008 | Portable draft independent of local mappings; saved channel refresh and unmapped row test | Partial; CI/native hardware pending |
| REQ-MEAS-010/019 | Physical setup fails closed while draft/save is pending; existing capture lock | Partial; native acceptance pending |

No requirement status changes. No local checkout or Rust toolchain is
available; rustfmt, Clippy, build and test execution are not claimed.
Exact-head CI and native GUI/bench acceptance remain required. Protocol-specific
measurement objects, XCP DAQ/polling, recording settings and generalized
measurement pipelines are outside this increment.
