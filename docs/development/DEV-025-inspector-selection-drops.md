# DEV-025 — Shared inspector, selection and typed drops

Status: **In progress; draft PR #373; no requirement status promotion.**
Base inspected: `b677ec2b41e4f602966803acc4168b3387f9634c`.
REQ-UX-025/026/027 are the owner-accepted direction recorded on PR #370; ADR-013/014 and accepted REQ-UX-015/016/017 govern widget lifecycle and persistence. DESIGN.md and the V2 tokens are a candidate visual baseline; PR #371 owns shared native components. No new visual palette or toolkit.

## First implementation increment

- Existing `trace_filter_ui::SourceSelection` remains the bounded per-view selection. Explorer payloads add project generation and catalog revision. Scope changes invalidate the local selection without changing another view.
- Existing `trace_filter_groups::Target` and `plot::SignalBinding` carry the typed DBC resource, channel scope, CAN identifier and signal name. Drop resolution refuses missing or ambiguous resources and changed message names.
- Graphics and Numeric use the explicit destination widget, not the Explorer's currently chosen target; keyboard batch add uses the existing target selector. The whole batch is validated before any configuration mutation. The existing shared decoder reconciles the union; no capture or operational engineering actions are invoked.
- Existing portable Graphics configuration capture remains the only persistence route. External-resource path validation remains with the project configuration service. No new persistence format or public plugin contract.
- Legacy Trace filter Add/Move and keyboard staging remain available. Trace filter receivers do not yet validate the new Explorer generation/revision fence; the new Graphics/Numeric receiver does. General shared-selection and cancellation lifecycle remain open.

## Traceability

| Requirement | Implementation / test | State |
| --- | --- | --- |
| REQ-UX-017 | `explorer_scope_change_invalidates_local_selection`, `explorer_drop_is_atomic_and_scoped_to_the_destination` | Partial; tests added, not yet verified |
| REQ-UX-025 | Existing Trace inspector only; no replacement introduced | Open |
| REQ-UX-026 | Explorer -> Graphics/Numeric, batch and keyboard action, typed validation, destination feedback | Partial; other requested targets, unified drag lifecycle and native cancellation checks open |
| REQ-UX-019, REQ-UX-027 | Existing egui theme inherited; no custom tokens | Open; shared components and native Windows/Linux evidence required |
| REQ-UX-023 / ADR-014 | Existing plot configuration path reused | Partial; unified save/undo integration and reopen test open |

## Integration contracts to coordinate (not approved interfaces)

- #371: shared property rows/editors (including mixed, read-only, unit, range and validation states), toolbar, status and drop feedback. Use DESIGN.md and the component paths in docs/design/README.md. There is no dedicated full Inspector screen in the imported screen index; inspect the Live Trace, Measurement Configuration, Graphics, Interactive Generator and component showcase references before qualifying the native inspector.
- Shell/registry (#370 and shell owner): currently `Panel::Inspector` is a single static slot per page following a page-scoped source. Replace that slot through the existing widget registry and stable widget IDs, with per-instance follow/pin state. Do not copy transient selection on duplication; resolve exact raw identities rather than a current Fixed aggregate when pinned.
- Project save/undo owner: checked configuration edit batches, stale generation and revision checks, one undo operation per batch, no runtime effects. Use existing project/workspace commands; never create a second store.
- Module owners: provide authoritative typed object resolution and property descriptors for existing object types only. Observation, hardware state and DBC definitions are read-only unless an accepted edit contract exists. Runtime controls require their existing explicit authorized commands. Drop imports only configure; never start capture, transmit, replay, run a script or write an ECU.
- Plugin owner: version toolkit-neutral selection/property descriptors with capability checks; no new public ABI until lifecycle/SDK compatibility gates.

## Verification

No local checkout or cargo/rustfmt in this session (GitHub DNS unavailable from the shell). Changes made via the GitHub connector. First PR-head Windows/Linux project-state jobs passed; both Rust jobs failed formatting. Corrections applied from CI output. Exact latest head CI is required; Clippy/build/tests/native acceptance are not claimed. No merge or main status changes. Keep PR draft until dependency and verification gates are met.
