# DEV-029 — Project measurement setup (Vector capture)

Status: implementation increment, not yet accepted. Base: `0ea1816`.

## Operator workflow

Open the project's `canexus.toml`, select Vector (XL), discover channels and
choose the hardware of every logical channel in Measurement setup → **Channels**
or the Measurement Configuration widget. A choice is stored at once; manual
backend/device/channel entry remains available as **Other device…**.
For manual entry use backend `vector`, the decimal device serial and a tagged channel
identifier `controller:<number>` for the physical controller printed by
discovery. This is XL `hwChannel`, not the global XL `channelIndex`, which
may shift when devices are attached. Older untagged values are refused,
not silently interpreted as controller numbers. Select and save again;
there is no safe automatic migration. Device-wide selectors and
noncanonical decimal aliases are not accepted by this backend. The preview
shows logical channel names, assigned desktop channel IDs and configured
nominal/data bitrates. Start uses exactly that validated plan. The project
controls are locked during a physical capture; stop before changing the
project or mapping. Close project clears the active project, project DBCs,
mapping view and service project facts without modifying the saved mapping
store. With no open project the existing manual setup remains.

The current Vector capture implementation supports at most eight channels on
one adapter. The deterministic logical-name order maps to CAN 1..CAN 8.
A missing mapping, ambiguous or stale selector for a declared channel,
unsupported backend, invalid channel definition, missing FD data bitrate,
unsupported FD device, timing failure, duplicate endpoint or multiple adapter
clocks blocks start. No partial plan or manual fallback is used. Mapping
resolution and project key canonicalization run on the mapping worker.
The UI uses the loaded/saved local state, not unsaved editor drafts;
reload the project to read an external change to the mapping store.

Project-bound channels default to listen-only. For the next capture only,
the operator may explicitly select Receive + Transmit for each logical channel.
Choices are revision-bound, cleared on rediscovery, source change and start,
and never persisted. Opening a TX-capable channel is not arming: the explicit
Send-panel arm still goes through DEV-017's application service. The established
endpoint authorization, rediscovery, capture worker and rollback remain in use.
No new portable schema, vendor dependency or ECU project file is introduced.

## Requirements traceability

| Requirement | Evidence in this branch | Status |
| --- | --- | --- |
| REQ-PROJ-012, REQ-HAL-008 | `hardware_source::project_channels`, `HardwareUi::project_request`, desktop capture start and project mapping readiness; mock discovery and saved store isolation tests | Partial implementation; CI/bench pending |
| REQ-HAL-005 | Classic/FD timing from portable definition, no fallback timing for missing FD data rate; capability and timing tests | Partial, driver acceptance pending |
| REQ-HAL-006, DEV-DEC-016 | Listen-only default, explicit per-channel one-shot mode, existing service authorization; tests reject inherited manual TX and stale choices | Partial; bench evidence pending |
| REQ-PATH-003/005, DEV-DEC-020 | Project location scoped mapping; isolated worktree/corrupt store test; no ECU state writes | Regression evidence authored; CI pending |
| REQ-MEAS-010/019/021 | All-or-nothing validated start, locked project editing during physical capture, no mixed adapters | Partial, native lifecycle and actual hardware evidence pending |

## Acceptance and remaining work

- Workspace and native desktop CI must pass on the exact PR head.
- Native GUI test should exercise discovery, mapping save, invalid mapping,
  start, stop and project switch, using a driver fixture where practical.
- Bench verification on the owner's Vector hardware: compare actual traffic
  and channel identity against the project, including disconnect and rollback.
- Verify the per-channel explicit next-capture TX choice and separate service
  arming against the hardware bench. Other backends, multiple unsynchronized
  adapters, and stable logical names throughout all downstream panels remain
  separate integration work.
- ELF/DWARF, XCP and non-DBC resource workflows are outside this increment.
- Local Rust toolchain/checkout unavailable in this session. No local
  rustfmt, Clippy, build, tests or hardware runs are claimed. Do not mark
  DEV-029 Done or promote requirements without verification.
