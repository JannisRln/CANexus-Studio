# DEV-035 — DBC interpretation priority foundation

**Status:** Implemented and previously workspace-verified on the feature branch; re-verification of the updated branch pending. Parent DEV-011 remains Planned.

## Scope and design

The catalog consumes already-loaded, caller-owned message definitions. It is
independent of file syntax, project configuration and acquisition. A runtime
(source, channel) pair bounds the priority domain; a resource ID is independent
of its list position. The caller must rebuild the catalog when runtime source
identity or resource revision changes. This is not a persistent project schema.

Each resource indexes definitions by the validated standard/extended CAN ID.
The default selects the first enabled match, and the same lazy iterator
returns all enabled matches in priority order. The caller can filter matches
by resource ID without decoding others. Duplicate definitions within one
resource and duplicate resource identities within a catalog fail explicitly.
Remote frames are not eligible for data interpretation. Frame length and
signal validity are decoder responsibilities.

The lookup is allocation-free and copies neither raw payloads nor definitions.
For N configured sources, it visits at most N entries, with one expected
constant-time hash lookup per visited enabled source. The default stops after
the first match. Index construction allocates outside the capture hot path.
No throughput target is claimed without a measured collision-fan-out benchmark.

## Traceability

| Requirement | Evidence fixture | Scope |
|---|---|---|
| REQ-DBC-006 | collision_default_alternatives_and_raw_provenance; enabling_and_priority_are_independent_and_reversible | Ordered default, priority and fallback |
| REQ-DBC-007 | collision_default_alternatives_and_raw_provenance; enabling_and_priority_are_independent_and_reversible | Lazy alternatives, identity filtering and independent toggles |
| REQ-DBC-008 (Proposed) | channel_and_capture_source_prevent_cross_network_fallback; typed_ids_missing_messages_fd_and_remote_frames | Runtime source/channel, typed CAN ID and DBC-resource provenance; no persistent source revision contract |
| REQ-DBC-004 (Proposed) | duplicate_resources_and_messages_are_rejected; invalid_edits_do_not_mutate_catalog_and_empty_is_valid | Explicit configuration rejection only |
| REQ-DBC-005 | collision_default_alternatives_and_raw_provenance | Borrowed definitions and unchanged raw event; no file operations |

All six public-API fixtures are in
[dbc_priority.rs](../../crates/canexus-core/tests/dbc_priority.rs).
They use synthetic definitions, not real DBC files. The full DBC collision
fixture, parser/decoder, GUI filters, per-project persistence and performance
benchmark remain open. No product requirement is marked Verified.

## Verification

Previous feature head `4f31875`: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/47272653178) passed on Windows and Ubuntu, including all six DBC integration tests. [Desktop CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/47272653197) passed on Ubuntu but failed the installed Windows Trace clipboard check. The feature branch now includes main `32564d9` (PR #82, Windows clipboard/UI Automation fixture stabilization). Head `08bf83a` subsequently passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/47277876392) and [desktop CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/47277876415) on Windows and Ubuntu. The branch now incorporates main `081cd59`, retaining the integrated statistics module and showcase keyboard test. Re-run all checks on the new head; no production DBC code changes are included in this sync.

The local environment has no Rust toolchain or direct GitHub network access.
No local Rustfmt, Clippy, build or test result is claimed. Verify the exact
PR head through the existing Windows/Linux workspace workflow; native GUI
checks remain a separate integration gate. Do not mark Done before integration
and recorded evidence on main.
