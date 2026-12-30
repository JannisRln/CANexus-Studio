# DEV-025 — Shared inspector, selection and typed drops

Status: **In progress; draft PR #373; no requirement status promotion.**
Integrated main `81e10718735f26d3d8f561a10004fce4aa37e4bf`, including the shared native Stitch V2 foundation (#371), Craft dependency update (#378), and launcher/page integration (#370).
ADR-013/014 and accepted REQ-UX-015/016/017/019/023/025/026/027 govern the design and lifecycle.

## Implemented

- The existing `builtin.inspector` catalog kind now projects to a stable per-widget runtime slot. Multiple project inspectors use one renderer and one existing Trace selection model; the standalone demo retains its existing static alias.
- Each inspector may follow the page's last-selected Trace or select an explicit local Trace source. The per-widget transient state survives page moves and does not copy on duplication. Removal and project replacement retire state; starting a new session clears pins. Visible inspectors retain only their chosen Trace's view subscription. Unavailable sources are shown explicitly rather than silently substituted.
- Frame pins store the existing `RawEventId`, source widget slot and snapshot epoch; resolution searches the bounded current snapshot, not an aggregate or arbitrary frame with the same CAN ID. Off-page, evicted, or stale frames remain unavailable until explicitly unpinned; no persistent runtime identities.
- Native inspector rows use shared `design_system::native_scope`, `components::property_grid`, toolbar/chrome, combo, button, status, empty-state and tree disclosure. CAN IDs and numeric values use native monospaced roles. Observed frames are read-only; advanced flags and timestamp provenance are behind disclosure. Existing bus-event, DBC-decoded-signal, bookmark, comparison and Plot-navigation functionality remains on the existing renderer path.
- Existing `SourceSelection` remains bounded and per-view. Explorer payloads and staged keyboard selections carry project generation and catalog revision. Graphics/Numeric and Trace-filter receivers reject stale Explorer payloads. Raw frame filter rules remain predicate configuration, not raw object references.
- Existing `Target` and `SignalBinding` carry the typed DBC resource, channel scope, CAN identifier and signal name. Graphics/Numeric drop resolution refuses missing or ambiguous resources and changed message names. The whole batch is validated before any configuration mutation. The existing decoder reconciles the union; no capture or operational engineering actions are invoked.
- Graphics/Numeric use the explicit destination widget, not the Explorer's currently chosen target; the keyboard batch action uses the existing target selector. The new drop zone, status and action use the common native V2 component APIs. Existing portable Graphics configuration capture remains the only persistence route.
- No new global theme, design tokens, docking implementation, storage format or public plugin ABI. #379 owns the actual mandatory Craft-next host/RootEnv cutover. Until that is merged, use the shared native compatibility adapters inside the qualified current host; reconcile the targeted registry/body hunks with #377/#379.

## Frame Difference (2026-12-29)

REQ-TRACE-055, [DEV-DEC-165](DECISIONS.md). The widget **Frame Difference** (`builtin.trace_difference`) compares two frames of the same message: the comparison reference of a Trace and its selected frame. It can be docked, detached and added several times like the Inspector.

- **Source** is the same choice as in the Inspector: the Trace of the last selection on the page, or a fixed one. So it moves with the selection, together with the Inspector.
- The reference is set in the widget, in the row menu of the Trace or in the Inspector, and is the one of the column "vs Reference". In the Fixed view the selected message always shows its newest frame.
- It shows sequence, time and the time between both, the bytes below each other, and the signals with both values and the difference. Changed values are bold and colored. Unchanged rows of bytes and unchanged signals are hidden until **Show unchanged** is on; the headings always give the number of changes.
- Since 2026-12-30 a line below the bytes gives the changed bits as a mask, with old and new state of each bit in its tooltip; the tooltip of a signal value gives the raw value (REQ-TRACE-036, REQ-TRACE-037).
- A signal that only one of the frames has, as with multiplexing, counts as changed; the reason is in the tooltip of the dash.
- Frames of another source, channel, message, direction or format are not compared.
- If both frames belong to messages of several frames, the whole messages are compared, no matter which of their frames is selected ([DEV-DEC-170](DECISIONS.md)):
  - J1939: bytes and signals of two complete transfers with the same PGN, sender and destination. If a transfer is incomplete, only the frames are compared, and the widget says so.
  - Diagnostics (UDS over ISO-TP): request, answer, decoded value, number of "response pending" and total time of two requests to the same ECU, then the bytes of the request and of the answer. The bytes of SecurityAccess and Authentication are not kept and not shown.
  - The column "vs Reference" does the same at the last frame of a message; the other frames of the message show a dash.
- At most 64 rows of bytes are shown; the number of further rows is given.
- The Inspector keeps the comparison as a section with the same display.
- Reference and **Show unchanged** are not saved.

`inspector_diff.rs`; tests `signals_of_both_frames_are_compared_by_name`, `messages_of_several_frames_are_compared_as_a_whole`, `diagnostic_requests_are_compared_with_their_answers`, `widgets_with_their_own_settings_can_be_added_twice_to_a_page`. Open: ISO-TP messages that are not UDS.

## Reference and deviations

Inspected the actual `docs/design/reference-screens/png_live_can_trace_dark/screen.png` (includes a compact Property Inspector) and `png_design_system_showcase/screen.png` and the canonical DESIGN.md/README paths. The current frame property groups retain authoritative observed-frame fields rather than inventing the mockup's cycle/ECU/database values; decoded DBC metadata is still presented through the existing signal section. Full DBC object inspector and editable configuration adapters remain outstanding. Shared component styling is scoped; native visual comparison, keyboard and accessibility qualification are still required. No standalone Inspector-specific reference screen exists in the imported index.

## Traceability

| Requirement | Implementation / test | State |
| --- | --- | --- |
| REQ-UX-016/017 | `inspector_instances_have_distinct_stable_widget_slots`, `inspector_state_survives_move_but_not_duplicate_removal_or_project_replacement`, `independent_inspectors_can_follow_or_pin_without_changing_each_other` | Partial; tests added, exact-head CI pending |
| REQ-UX-025 | Shared read-only frame property grid, explicit source, pin, stale state, `pin_is_exact_and_fenced_by_source_and_epoch` | Partial; other object types and editable property descriptors open |
| REQ-UX-026 | Explorer -> Graphics/Numeric, batch and keyboard action, typed validation, destination feedback; stale Explorer rejection in Trace filters | Partial; other requested targets, generalized event/drag lifecycle and native cancellation checks open |
| REQ-UX-019, REQ-UX-027 | Canonical scoped components, `frame_property_grid_renders_in_both_themes_densities_and_scales` | Partial; native Windows/Linux screenshots and actual DPI/accessibility required |
| REQ-UX-023 / ADR-014 | Existing plot configuration path reused; inspector selection/pin transient per ADR-013 | Partial; unified save/undo integration and reopen test open |

## Integration contracts still open (not approved interfaces)

- #377/#379: reconcile inspector catalog capacity/visibility and renderer body with shell catalog and new Craft host. No competing host or registry.
- Project save/undo owner (#374): checked configuration edit batches, stale generation and revision checks, one undo operation per batch, no runtime effects. Use existing project/workspace commands; never create a second store.
- Module owners: provide authoritative typed object resolution and property descriptors for existing object types only. Observation, hardware state and DBC definitions are read-only unless an accepted edit contract exists. Runtime controls require their existing explicit authorized commands. Drop imports only configure; never start capture, transmit, replay, run a script or write an ECU.
- Plugin owner: version toolkit-neutral selection/property descriptors with capability checks; no new public ABI until lifecycle/SDK compatibility gates.

## Verification

No local checkout or cargo/rustfmt in this session (GitHub DNS unavailable from the shell). Changes made via the GitHub connector. Earlier head `697bf877` passed formatting/project-state but failed compilation in Clippy due to unresolved Explorer payload type; fixed explicitly. The initial new Inspector/V2 integration head `629fa6ae` passed project-state on both OS and reported eleven formatting hunks; applied exact formatter diagnostics in `a8621792`. Subsequent CI is required for the exact latest head. Clippy/build/tests/native acceptance are not claimed. No merge or main status changes. Keep PR draft until dependency and verification gates are met.

## Scoped signal identity continuation (2026-12-12)

Branch `feat/DEV-025-inspector-signal-revision`, base `8e171bc92ede89c943ee5265c5ba3e3f0515b6e0`. The existing inline Trace signal focus now resolves an exact observation, CAN identifier, channel and effective DBC import generation plus channel scope. The existing row-selection revision also includes scope and CAN identifier; changing an effective scope invalidates the previous selection revision. The selected-signal section presents read-only definition metadata (resource, scope, unit, bit length, storage type, declared range and value-label count) using the existing native property grid. Existing decoded values remain in the existing decoded-signal section. No operational commands, new service, persistence schema, ABI or editable DBC path added.

Traceability: REQ-TRACE-014/056, REQ-UX-019/025/026 — partial implementation; `inline_signal_focus_is_exact_and_clears_on_session_reset` extended and `signal_selection_rejects_scope_reload_and_provider_changes` added. Tests are not yet executed; local checkout and Rust tooling unavailable. Exact-head Windows/Linux workspace and native CI required. Native screenshots, keyboard/accessibility, independent signal pins, shared measurement/configuration adapters, undo/redo and other object types remain open. No task or requirement promoted.
