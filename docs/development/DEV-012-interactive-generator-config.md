# Interactive Generator portable configuration — Agent 4 handoff

Branch: feat/DEV-012-interactive-generator-config. Scope: canexus-project, no desktop shell changes.

## Provider contract for Agents 2, 3 and 5

- Import `canexus_project::interactive_generator::{GeneratorConfig, MessageConfig, SendMode, DbcReference, WaveformConfig, WIDGET_KIND, CONFIG_VERSION}`.
- Registry key `builtin.interactive_generator`, provider schema 1. Create with `GeneratorConfig::default().new_widget(title)`; decode with `from_widget`. Treat a failure as a recoverable provider placeholder; never substitute an empty config on decode failure.
- Message identity is (widget instance ID, message ID). Group identity is likewise widget-scoped. Generate new IDs with `canexus_project::new_workspace_id()`. Move preserves identity; duplication creates a new widget namespace and copies only definitions.
- UI edits a typed draft; `update_widget` validates and updates the portable payload, preserving a semantically unchanged payload. The explicit workspace save path is the only project writer. Never save during restore.
- `resource_issues` and `missing_channels` are read-only checks. Resolve the DBC by project-relative path plus exact CAN ID/format and message name; Agent 3 validates signal existence/encoding against the actual DBC. Missing resources or channels block use of affected rows, not display/edit/recovery. Never silently send the stored raw payload instead of a missing DBC binding.
- `enabled` is inclusion in an explicit group operation, not a running flag. One-shot, cyclic, on-change and waveform are configured modes, never active jobs. Waveform slots are discrete and phase is zero-based; period_ms is the inter-sample interval. Runtime must require explicit start and fresh authorization. On-change restore must not schedule an initial change. No auto-start on project open, widget duplication or restore.
- Native export/import is encode/decode; legacy v1 send lists require explicit channel mapping. Legacy sequences, remote frames, DBC bindings and waveforms cannot round-trip via that format; export refuses unsupported content rather than flattening silently. Legacy import allocates fresh IDs.
- The portable model contains no local focus, selection, geometry, hardware paths, permissions, session IDs, scheduler handles or running state. Those are outside this module.

## Traceability and remaining evidence

REQ-TX-002/003/005/008, REQ-PROJ-011, REQ-GIT-002/003/005/006/008/009: typed definitions, strict codec, explicit workspace save integration, resource inspection and regression tests in `crates/canexus-project/tests/interactive_generator.rs`. Existing workspace byte budgets remain enforced (16 KiB per widget, 256 KiB aggregate); large waveform definitions may hit the byte limit before slot limits. Runtime acceptance and GUI integration belong to the other agents. Git merge of conflicting edits is intentionally conservative; concurrent structural reorder/addition within one widget requires resolution. No requirement is promoted to Verified. Local Rust tooling is unavailable in this environment; exact-head CI evidence is required before merge.
