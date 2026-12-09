# DEV-012 — Interactive Generator UI increment

Status: implementation branch, integration and acceptance **open**.

The owner assigned the independent renderer to this branch; Agent 5 owns
`main.rs`, `project_pages.rs` and the shared widget catalog. Agents 1, 3 and 4
own the final TX contract, DBC signal editor and portable configuration.
This increment does not change those files or replace the existing Send panel,
job registry or TX scheduler. The existing design system and egui component
showcase remain the visual baseline; Craft docking is supplied by the host.

## Integration boundary

`crates/canexus-studio/src/interactive_generator_ui.rs` is an egui renderer.
Instantiate `GeneratorUi::default()` for each stable widget ID. Pass that same
ID in `View.widget_key` across docking, redocking and page moves. Do not copy
transient selection when duplicating a widget. The input snapshot is a UI
projection, not a new storage or service contract.

The renderer is independently buildable on main; the actual provider APIs
below are on parallel branches. Do not substitute a second scheduler or
persist this projection to work around an unmerged dependency.

### Portable configuration — PR #349

- Project `GeneratorConfig`, `MessageConfig`, `MessageGroup` and logical
  channels to `View`, preserving stable **string** row and group IDs.
  Project payload bytes as uppercase hex, DLC from payload length, and
  `SendMode` as `Mode`. The current 64-message/group view capacity matches
  the provider limit; the provider's 16 KiB encoding limit still applies.
- `DbcKey` contains relative resource path, message name, CAN ID and
  extended flag. The host resolves current resources without silently
  substituting raw payload or another channel. Preserve the waveform
  definition unchanged; this renderer displays existing Waveform mode
  read-only and does not start it. The optional waveform editor is separate.
- Keep invalid text edits in an in-memory draft, separate from the last
  validated portable configuration. Validate before `update_widget` and
  use ADR-014 explicit workspace saves only. No saves during rendering.
- `AddManual`, `AddDbc`, `Duplicate`, `CreateGroup`, `SetGroup` and
  `Delete` map to typed config edits; allocate fresh IDs via the provider
  and preserve IDs across sort/move. Sort is view-only. A delete must refuse
  active or pending jobs or await safe cancellation and reference fencing.
- `Copy(ids)` requests a lossless, versioned subset of `GeneratorConfig`
  with relevant group and DBC definitions. Host calls `ctx.copy_text`
  after validated encoding; `Paste(text)` carries bounded clipboard text
  to the provider decoder, validates the entire candidate and remaps IDs,
  groups and references. No new UI-specific clipboard schema, no flattening
  DBC bindings or dropping waveforms. The native Paste button requests the
  viewport clipboard; focus-scoped keyboard events emit the same intent.
  Legacy Send-list import/export remains Agent 4's explicit adapter.
- Registry discrepancy to resolve with Agent 5: #348 proposes consolidating
  `builtin.send`, while #349 currently declares
  `builtin.interactive_generator`. The renderer chooses neither key and
  adds no catalog entry.

### Measurement runtime — PR #359

- Agent 1 uses `MessageKey { generator: GeneratorId(u64), message:
  MessageId(u64) }` plus generation-scoped `RunId`. Map portable string
  identities through a collision-free, measurement-owned registry. Do not
  hash/truncate strings into runtime IDs or reuse them while stale results
  exist. Group runtime IDs need the same mapping. UI uses only stable strings.
- Send `TxCommand::Interactive(Box<InteractiveRequest>)` through the
  existing nonblocking `TxLink`; the host supplies the live measurement
  generation, serial correlation and validated `MessagePlan`.
  Single start maps to `InteractiveAction::Start`; selected start maps to
  `StartGroup` after validating every member and runtime capacity.
  The renderer limits atomic group starts to 32 enabled, valid and idle
  rows, matching the runtime. Never silently split a larger group start.
  Use `Stop` for explicitly selected message keys; do not rely on a stale
  runtime group if its portable membership changed. `SetEnabled(false)`
  withdraws active/pending work; enabling never starts. Stop must remain
  usable for invalid or unresolved drafts. Global Stop all remains host-owned.
- `Edit` and `SignalValue` do not mean Send. Validate the complete
  candidate frame against current DBC resource revision and exact run.
  Use `UpdateFrame`, `UpdateSignal` or atomic `ReplaceSignals` as
  applicable. Route/identifier/format/DLC/period/mode controls are locked
  while work is active or pending; payload and signals remain interactive.
  For on-change use `MessagePlan::OnChange`, never a render-time send loop.
  Apply command results only to the same generation and row/run. A rejected
  edit leaves the previous effective payload installed and error visible.
- Map `MessageStatus` and `MessageCounters` to `Status`. Keep requested,
  host accepted, hardware/synthetic/other confirmations, failed, cancelled,
  missed slots and incomplete evidence distinct. The combined confirmation
  counter excludes host acceptance. Display scheduler lateness as host
  lateness, not measured bus jitter; show timestamp provenance. Track pending
  command serials in the host, do not infer success from button presses.
  The current runtime snapshot does not contain effective payload/revision;
  the host must retain the last acknowledged effective payload and distinguish
  it from a draft. Do not imply that an update acknowledgement proves a
  transmitted frame. Clear all runtime projection state on session end.
- Apply intents once per committed GUI pass and revalidate at dispatch.
  Do not dispatch on discarded egui layout passes. No permission, active
  status or runtime ID is persisted.

### DBC editor — Agent 3

`GeneratorUi::show(ui, View, signal_editor)` calls the injected one-line
editor only for visible expanded signals. The callback receives the owning
`Message` and `Signal` so it can resolve the exact resource/message/signal
and return a changed physical value, without I/O. Use the actual Agent 3
component for raw/physical editing, enum, multiplexing and range validation.
DBC payload edits require the same authoritative decoder/encoder and revision
fence; invalid values stay visibly editable without replacing effective bytes.
The callback contract is not a substitute for integrating that component.

## Traceability (not acceptance)

| Requirement | Implementation / test | State |
| --- | --- | --- |
| REQ-TX-002/003, REQ-TX-021 | Editable literal frame projection, CAN Classic/FD/BRS/ID/DLC checks, selection/group operations/sort, copy/paste intents | Partial; portable adapter and legacy Send consolidation open |
| REQ-TX-001/020/022/023 | Explicit scoped start/stop, mode/readiness gates, atomic group limit, payload/signal edit intents, click regression | Partial; #359 adapter and real on-change/live TX acceptance open |
| REQ-TX-005/023/025 | Inline virtual signal rows and DBC picker; injected editor callback, resource identity and invalid draft validation | Partial; Agent 3 encoder/editor integration open |
| REQ-TX-006/007/010/027 | Status projection distinguishes confirmation provenance, error, scheduler lateness and requested/effective data | Partial; actual snapshot mapping and bus acceptance open |
| REQ-UX-001/003/007/012 | No bus/file I/O in renderer, fixed clipped cells and prefix-index virtual rows; keyboard selection/navigation/context menu; viewport and geometry regression tests | Partial; actual test execution, latency, accessibility and native evidence open |
| REQ-UX-015/016/017, REQ-TX-024/026/028 | Separate state per stable instance, no implicit TX on render | Partial; Agent 5 catalog, move/floating, cancellation and two-IG journey open |
| REQ-PROJ-011 / ADR-013/014, REQ-TX-025 | Projection only; no storage or session persistence | Agent 4 integration open |

The standalone integration-test target compiles the module even before the
shell registers it. Headless regression fixtures cover validation,
selection/sort, explicit click Start/Stop, readiness/pending state, invalid
drafts remaining inert, command geometry under changing TX counters,
viewport-bounded expanded signal rendering and confirmation provenance.
The integration smoke fixture exercises narrow/wide two-dock layouts,
Light/Dark and multiple requested scale factors. These are not native docking,
physical TX, accessibility, measured latency or actual monitor DPI acceptance.

No local Rust toolchain or formatter was available in the authoring
environment. Exact-head CI and native acceptance remain required before
merging. Do not mark DEV-012 or associated requirements Done based on this
increment.
