# DEV-012 — Interactive Generator UI increment

Status: implementation branch, integration and acceptance **open**.

The owner assigned the independent renderer to this branch; Agent 5 owns
`main.rs`, `project_pages.rs` and the shared widget catalog. Agents 1, 3 and 4
own the final TX contract, DBC signal editor and portable configuration,
respectively. This increment does not change those files or replace the existing
Send panel, job registry or TX scheduler.

## Integration boundary

`crates/canexus-studio/src/interactive_generator_ui.rs` is an egui renderer
that inherits the existing shared theme in a Craft dock. Instantiate
`GeneratorUi::default()` for each stable widget ID. Pass that same ID to
`show` across docking, redocking and page moves. Do not copy its transient
selection when duplicating a widget. The input snapshot is a UI projection,
not a new storage or service contract.

- Build `Message` projections from the portable configuration and the
  authoritative, generation-fenced TX snapshot. Use stable IDs scoped to the
  instance, never row position, and do not reuse IDs while stale results exist.
- Supply logical channels with actual session readiness and a loaded DBC
  catalog. Keep missing resources visible as a problem, retaining their keys.
- Forward the signal callback to Agent 3's editor. It receives visible signals
  only; apply physical-value edits through the authoritative DBC encoder.
  DBC payload changes must be decoded/validated by the same component, never
  permit inconsistent raw and signal definitions. Invalid drafts must remain
  editable. The current callback does not replace Agent 3's richer editor.
- Process returned actions in order without I/O on the UI thread. Revalidate
  the complete candidate, readiness, instance/session identity and permissions
  before dispatch. Map Start/Stop to Agent 1's bounded service commands;
  edits of running jobs require its atomic update semantics. Do not implement
  on-change with a render-time Send action. Opening/restoring never starts TX.
  Stop must remain available for pending/active jobs even when the draft is
  invalid. A group start must preflight all members or explicitly report
  per-member outcomes; no unreported partial execution.
- Add/Duplicate/Paste allocate new configuration identities; delete must refuse
  active or pending jobs (or use an explicitly confirmed safe stop transaction).
  Copy/paste currently supports literal frames only; resource-aware DBC copy,
  waveform and existing Send-list interchange depend on Agent 4.
- Report actual confirmations, not submitted commands, and actual scheduler
  timing deviation (not GUI timestamps). On session stop, clear runtime
  snapshot through the host, never serialize it. For errors/queue refusal,
  update the authoritative status; do not infer success from the UI action.
- Do not persist the draft projection as an independent page schema. Agent 4
  owns versioning, resource keys, file conflict handling and shared saves.

## Traceability (not acceptance)

| Requirement | Implementation / test | State |
| --- | --- | --- |
| REQ-TX-002/003 | Editable literal frame projection; core DLC/ID checks; selection, grouping and sort; component tests | Partial; host configuration and runtime adapter open |
| REQ-TX-001/020 | Explicit Start/Stop intents and mode selector; readiness gate; no implicit dispatch on render | Partial; Agent 1 adapter and actual on-change behavior open |
| REQ-TX-005 | Inline virtual signal rows and DBC picker; injected signal editor callback | Partial; Agent 3 encoder/editor integration open |
| REQ-TX-006/007/010 | Authoritative status projection with confirmation count, error and timing deviation; separate Start/Stop | Partial; TX status mapping and real bus acceptance open |
| REQ-UX-001/003/007/012 | No I/O in renderer, virtual rows and prefix index, selection/context menu/clipboard intents; standalone headless test target | Partial; interaction, latency and accessibility evidence open |
| REQ-UX-015/016/017 | Separate state per instance and stable widget ID scope; instance-state test | Partial; Agent 5 catalog, move/floating and lifecycle acceptance open |
| REQ-PROJ-011 / ADR-013/014 | Projection only; no storage or session persistence | Agent 4 integration open |

The standalone integration-test target compiles the module even before the
shell registers it. Its smoke test exercises narrow/wide viewports, Light/Dark,
multiple requested scale factors, two instance IDs and changing TX counters.
It is not a native docking, physical TX, accessibility or measured latency test.
No local Rust toolchain or formatter was available in the authoring environment.
Exact-head CI and native acceptance remain required before merging. Do not mark
DEV-012 or associated requirements Done based on this increment.
