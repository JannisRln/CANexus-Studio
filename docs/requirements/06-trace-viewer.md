# Trace Viewer: CANalyzer-like Analysis Workflow

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Revision:** 0.6 · **Status:** Mixed: user-confirmed decisions and proposed details

## Confirmed product decisions

- Provide **chronological** and **fixed-position / overwrite** trace modes, switchable without stopping acquisition.
- Support **sorting and filtering by columns**, with a workflow comparable to CANalyzer.
- Keep the interface responsive under heavy bus load.
- Trace is an analysis *view*, not the storage or capture engine; visualization must never control what is captured unless the user explicitly configures a capture/logging filter.

## Trace table requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-TRACE-001 | P0 | Accepted | A trace panel offers chronological and fixed/overwrite display modes; changing mode does not restart capture. |
| REQ-TRACE-002 | P0 | Accepted | The trace permits sorting and filtering on individual visible columns. |
| REQ-TRACE-003 | P0 | Accepted | Standard CAN columns: timestamp, delta time, network, channel, direction, ID, ID format, type, DLC, actual data length, data bytes, decoded message name and flags. |
| REQ-TRACE-004 | P0 | Accepted | Columns may be shown/hidden, resized, reordered by drag & drop and reset to defaults; layout is reusable. |
| REQ-TRACE-005 | P1 | Accepted | Users can pin columns, save named column presets and apply different presets to different Trace panels. |
| REQ-TRACE-006 | P0 | Accepted | Clicking a column header sorts ascending/descending with a visible indicator and deterministic tie-break; the original event sequence is immutable. |
| REQ-TRACE-007 | P1 | Accepted | Multi-column sorting is supported; sorting large datasets runs in a background query and can be cancelled. |
| REQ-TRACE-008 | P0 | Accepted | Per-column filter popovers support equals/not-equals, ranges, contains, value lists and relevant CAN ID/mask operators. |
| REQ-TRACE-009 | P1 | Accepted | Filters across columns combine with AND by default; an advanced builder supports OR/NOT and parenthesized groups. |
| REQ-TRACE-010 | P1 | Accepted | Users can filter on physical decoded signal values and frame payload bytes, including masked byte patterns. |
| REQ-TRACE-011 | P0 | Accepted | Active filters and resulting match count are visible; clear one or all filters in one action. |
| REQ-TRACE-012 | P1 | Accepted | Right-click frame/cell actions: filter to value, exclude value, copy cell/row, copy selected frames, jump to source and open details. |
| REQ-TRACE-013 | P1 | Accepted | Full-text/hex search supports next/previous matches, match count and a scope of selected columns or all columns. |
| REQ-TRACE-014 | P0 | Accepted | Every decodable CAN message supports direct inline expansion in the Trace; an additional inspector exposes decoded signals, raw payload, scaling, units and DBC origin. |
| REQ-TRACE-015 | P1 | Accepted | Absolute wall-clock, measurement-relative and inter-frame delta timestamps can be selected; time provenance/precision is exposed. |
| REQ-TRACE-016 | P1 | Accepted | Hexadecimal/decimal ID and byte formatting, numeric/symbolic naming, and customizable event highlighting are supported. |
| REQ-TRACE-017 | P1 | Accepted | Users can select rows/ranges and export/copy displayed selections or filtered results, with explicit view-versus-all-data scope. |
| REQ-TRACE-018 | P1 | Accepted | Multiple independent Trace panels can observe the same underlying session with independent modes, filters, sorting and column layouts. |
| REQ-TRACE-019 | P1 | Accepted | Receive, transmit, CAN error, state transition and internal event records are distinguishable; types can be selectively hidden. |
| REQ-TRACE-020 | P1 | Accepted | Bookmarks, annotations and cross-panel jump-to-time are supported in user-local state without modifying ECU source files. |

## Display modes & semantics

### Chronological

- One row per matching event in the sequence as captured; default sort is ascending event time with stable sequence number tie-break.
- Auto-follow is available at the latest event. Manual scroll/search/sort pauses auto-follow **only**, not acquisition or recording.
- User-selected non-time sort is a *sorted analysis view*; show that chronology has been overridden.
- A visible backlog/unseen-event count and 'Jump to Live' control help recover the live end of the stream.

### Fixed position / overwrite

- One row per selected **CAN message identity** (at minimum network + channel + 11/29-bit identifier + direction + frame class) rather than one row per individual event.
- New events update the same row and show last arrival time, current payload, cycle time, count and optional changed-byte highlight.
- Configurable row-order sorting stays stable unless the selected sort key changes; avoid row jumping on every payload update by batching/reordering predictably.
- Switching back to chronological restores a chronological view of the still-retained history, subject to explicit buffer limits.

## Filter scopes (never conflate them)

| Scope | Changes historical data? | Purpose |
|---|---|---|
| View filter | No | Show/hide matching rows for one Trace panel |
| Subscription/processing filter | No | Reduce processing performed by specific consumers |
| Hardware acceptance filter | Can prevent reception | Reduce traffic at device/controller |
| Recording/logging filter | Changes written content | Capture a deliberate subset of events |

The scope of every filter must be visible; changing a view filter must **not** silently change what is recorded.

## UX/performance requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-TRACE-021 | P0 | Accepted | Trace virtualizes rows and fetches visible slices; no UI object is allocated for each stored frame. |
| REQ-TRACE-022 | P0 | Accepted | Rendering is rate-limited/batched independently from acquisition, decoding and recording. |
| REQ-TRACE-023 | P0 | Accepted | 'Pause view' freezes the view only; 'stop acquisition' and 'stop recording' are explicit separate actions. |
| REQ-TRACE-024 | P1 | Accepted | Display buffer limits and eviction/drop status are visible; overflow cannot be silently hidden. |
| REQ-TRACE-025 | P1 | Accepted | A large recording is searchable/sortable without loading all records into the GUI; queries are cancellable. |
| REQ-TRACE-026 | P1 | Accepted | A common trace UI contract allows protocol-specific columns for future Ethernet/DoIP/SOME-IP events without pretending they are CAN frames. |

## Acceptance tests (initial draft)

1. Generate 1,000,000 virtual CAN frames and open them in a virtualized Trace; memory stays bounded by the configured cache and query workload, not one view object per frame.
2. While receiving data, switch Chronological → Fixed → Chronological; recording remains uninterrupted, and retained history stays available.
3. Set filter Channel=CAN1 AND ID in 0x100..0x1FF; verify rows, match count, clear filter and unchanged recording.
4. Sort the fixed view by ID and chronological view by message name; verify the visible order without changing event timestamps or raw capture sequence.
5. Pause display while continuously writing frames; resume with live-follow and verify no capture stop was issued.
6. Reconfigure columns, close/reopen the Trace panel and verify the layout is restored without additional ECU-repository files.

## Owner clarification — 2026-12-09: inline message decoding

The inline portion of REQ-TRACE-014 is accepted: decoding is a permanent Trace capability, not a feature to enable in Columns or through the Inspector. Each message with an applicable interpretation has a disclosure control directly in its row. Rows start collapsed; opening one inserts decoded child rows beneath that message without replacing the raw frame. The Inspector remains an additional detail view. This applies independently to each Trace instance in Chronological and Fixed modes and to Live, Replay and Offline sources. Rows without an interpretation do not offer a misleading disclosure action.

Acceptance evidence remains pending: load a matching DBC and expand/collapse from a new Trace without configuration; check physical values, units, multiplexing and invalid payload handling; verify independent expansion, keyboard access, stable scroll/Jump to Live, matching header alignment and bounded lazy decoding. Verify on Windows and Linux. Preserve the existing raw/symbolic representation requirement (REQ-TRACE-056) and the protocol event hierarchy in ADR-009; plugin-backed interpretations beyond DBC require their own integration evidence. No requirement is promoted to Verified by this clarification.

## Open details

Exact default columns; row identity for protocol-level decoded events; whether regex filtering is needed; maximum view buffer policy; live sorting behavior and stable grouping details.

## v0.6 trace preset decision

| ID | Status | Requirement |
|---|---|---|
| REQ-TRACE-027 | Accepted | Each Trace panel retains independent filters, sorting, columns and reusable named presets. |
| REQ-TRACE-028 | Accepted | Local presets can be explicitly promoted into portable shared project configuration. |

Acceptance: two Trace panels show distinct filters and sorts simultaneously; their project panel configurations round-trip in `canexus.toml` (REQ-PROJ-011); saved reusable presets survive restart; personal preset changes cause no ECU Git diff; unavailable plugin-contributed columns are explicitly reported.


## Drag-and-drop Pass and Stop filters (owner direction 2026-12-08)

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-TRACE-059 | P1 | Accepted | Each Trace provides a dedicated, collapsible Pass/Stop filter area. Users can drag messages or signals from Trace rows, the Inspector or the unified Signal Explorer into it and change filters during a measurement without affecting acquisition, recording or other views. |
| REQ-TRACE-060 | P1 | Accepted | Users can create multiple named filter groups per Trace, each with one Pass and one Stop list, rename or duplicate them and enable or disable each independently. Pass rules of all enabled groups combine; a matching Stop rule of any enabled group hides the frame. Multiple selected message/signal rules can be added in one drag and moved between any lists and groups, including Pass to Stop and Stop to Pass, without losing their conditions or source identities. A group belongs to one Trace and is a file of its own in the project, with an optional channel for its rules; it can be copied to another Trace, in the application or as a file. Which groups are on, and the bypass, are personal with a project default. Revised by [DEV-DEC-063 and DEV-DEC-139](../development/DECISIONS.md). |

This explicit Trace-filter gesture refines REQ-TRACE-010/011/012/018/027 and REQ-SIG-006. It is an exception to the previously undecided assignment gesture in ADR-010 for this specific destination; it does not prescribe gestures for all other widgets. Trace filters are view queries, not Measurement Setup routing blocks, hardware acceptance filters or recorder filters.

### Proposed implementation semantics

- Show separate Pass and Stop sections, each containing user-created, named, collapsible filter groups. Each group is a drop target with an independent enable checkbox, name, rule count, and rename/duplicate/remove actions. Duplicating a group copies its predicates and type with fresh group and rule IDs and a distinct editable display name; the copy starts disabled to avoid an unintended filter change. Provide Add Filter, a type selector (Pass/Stop), editable rules with source, message/signal and condition, individual removal, clear, and an accessible keyboard/context-menu alternative. A global bypass is independent of group enable state; disabling a group never deletes its rules. Collapsing a group does not disable it.
- Support Ctrl/Shift multi-selection in compatible source views and filter groups. Dropping source objects adds rules; dragging existing selected rules within a Trace moves them atomically to the destination group, including across Pass/Stop types. Preserve typed identity and all value predicates; the destination group's type and enable state determine the moved rules' effect. A valid same-group drop is a no-op unless explicitly reordering. Validate the entire move before committing; cancelled, stale or incompatible drops leave all groups unchanged. Merge exact duplicate predicates in a destination without creating duplicates or losing distinct predicates on the same signal. Issue at most one query generation per committed batch operation. Provide a keyboard/context-menu Move to Filter equivalent.
- A dropped CAN message creates an identity rule. A dropped decoded signal creates a signal-presence rule matching parent frames in which that signal is actually present and valid (including multiplexor selection); allow editing to a physical/raw value, range or enum predicate. Do not equate dropping a signal with dropping its entire CAN identifier, and do not redact payload bytes or hide sibling signals in an expanded matching frame.
- Use typed logical identity (network/channel, ID format, message and database interpretation, signal identity, or provider-specific object identity), not display text or pointers. The typed drop payload is toolkit-independent; unsupported plugin object types are rejected until a compatible query implementation exists.
- Initial default: combine all rules of all enabled nonempty Pass groups by OR; with no enabled nonempty Pass group, there is no Pass restriction. Combine rules of all enabled Stop groups by OR; any Stop match overrides Pass. Empty groups are neutral; disabled groups do not contribute. Group order and display names do not affect matching. Existing column and advanced query predicates combine with this result by AND. Global bypass suspends only this Pass/Stop layer and preserves every group's enabled state. An unresolved binding in an enabled group must be visible and must not silently widen the query: mark the filter configuration unresolved and require correction or explicit disable/bypass. Unresolved disabled groups remain visibly diagnosable without affecting valid active groups. Distinguish invalid or unavailable sample values from ordinary nonmatches.
- Compile rules against the active interpretation revision and reuse the existing bounded whole-history query pipeline with generation fencing, cancellation and no per-frame GUI work. Apply the same semantics in chronological and Fixed views and in live, replay and offline history; count matching events separately from context-only rows. Preserve the raw history and recording.
- Save per-instance filter configuration through the project-owned workspace in canexus.toml (REQ-PROJ-011 / ADR-013) on explicit project save: stable group and rule IDs, names, Pass/Stop types, enabled states, order, typed bindings and predicates, and global bypass state. Names are editable display labels, not identifiers. Preserve groups and rule identities across reopen and worktrees; duplicated Trace instances own independent group/rule configuration. Reusable personal presets remain local. Missing providers/resources are reported, not substituted by a same-named signal.
- A future explicit Measurement Setup routing block may reuse compatible predicates but must have a separate, clearly identified scope and independent authorization/configuration; a Trace drop never creates or modifies such a block.

### Acceptance evidence (pending)

1. Native Windows and Linux: create and rename at least two Pass and two Stop groups; duplicate and remove a group, verifying independent identity and a disabled copy; enable and disable each independently; collapse/expand without changing matching. Drag multiple messages and multiplexed signals from Trace and Signal Explorer into a named group; move multiple existing rules between Pass and Stop and between groups of the same type; verify preserved conditions, duplicate handling, correct source removal, keyboard equivalent, cancelled/incompatible drops and single-generation batch updates.
2. Deterministic headless query fixtures: empty/disabled groups, OR across active Pass and Stop groups, independent toggles, Stop precedence, global bypass/restoration, group rename/reorder invariance, existing column filter intersection, repeated names on different logical channels, standard/extended IDs, inactive multiplexed signals, decode failures and changed/missing database identities. Test multi-rule moves as atomic transactions including rejected drops, duplicates and predicate/identity preservation.
3. Two independent Trace instances over the same source: modify one during continuous capture/recording; verify the other view and unfiltered recording contents are unchanged. Verify chronological and Fixed results, live/replay/offline parity, whole-history queries beyond the current page and stale-query suppression.
4. Save/reopen project workspace, relocate worktree, reload or remove a referenced database and verify stable group/rule identities, names, types, enabled states, bypass, predicates, explicit unresolved rules, and no new project runtime files. Duplicate a Trace and confirm group edits and toggles are independent.
5. Exercise the existing large-history performance profile with active rules and rapid edits; report latency, bounded query memory and actual native test results. No promotion to Implemented/Verified or DEV task completion before evidence exists.

Implementation coordination: integrate with DEV-025 instance-keyed Trace and Signal Explorer work, DEV-011 database identity and DEV-029 portable workspace persistence. As of the initial review, PRs #297 and #299 modify shared Trace/query and signal files and #307 modifies project measurement configuration; coordinate after integration instead of duplicating these changes.

## Owner direction — 2026-12-15: semantic-first Trace and programmable views

**Accepted product direction.** Semantic presentation (variant B) is the default for newly created Trace widgets; expanding a message or transaction provides the signal/field-oriented variant C. Classic frame rows remain available as an alternative, including the existing column layout. This refines, not removes, the accepted 2026-12-09 inline expansion decision: raw frames remain immutable and individually accessible, but their payload need not occupy default Semantic columns. Existing saved configurations are not silently replaced. See [design reference](../design/TRACE-SEMANTIC.md), [ADR-009](20-adr-009-high-performance-can-trace.md) and DEV-DEC-036.

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-TRACE-061 | P0 | Accepted | Offer independent Chronological and Fixed modes and Semantic (new-widget default), Combined, Classic, Raw and custom presentation profiles. Changing a profile or mode does not modify capture, recording, event order or another widget. Classic preserves existing frame-row behavior and layout; Combined keeps semantic grouping with independently visible interpretation and raw evidence; Raw exposes source frame rows and bytes (all retained matching occurrences in Chronological, latest matching occurrence per raw identity in Fixed). Preserve existing explicit layouts when reopening older projects. |
| REQ-TRACE-062 | P0 | Accepted | Semantic rows prioritize the symbolic message/operation and compact interpretation, with physical units, enum labels and explicit quality. Fixed emphasizes current value, age and measured cycle where applicable; Chronological emphasizes event time, delta, channel/direction and outcome. Unknown/undecodable data falls back to identifier and raw payload with reason; raw bytes, ID, DLC/length, flags, provenance and alternative interpretations remain accessible. |
| REQ-TRACE-063 | P0 | Accepted | Direct independent expansion exposes typed signals, protocol fields and related source frames inside the same Trace. Collapsed rows support None, Selected and All summary policies; Selected is the default, with a bounded compact preview and explicit overflow. Users may choose summary signals per typed message identity. All remains bounded in the collapsed row, with the full set in expansion. Show actual enum/value transitions and quality; no fabricated changes, ranges or timing expectations. |
| REQ-TRACE-064 | P0 | Accepted | Fixed grouping of interpreted events uses protocol-provider semantic keys scoped to source/session, logical endpoint and interpretation configuration. Distinct UDS services, DIDs, routines and subfunctions remain distinct even on the same CAN ID; equivalent completed operations may update their stable row. Each outstanding transaction retains a unique occurrence identity. Ambiguous, incomplete, negative and unmatched events remain observable; never invent correlation or overwrite unrelated requests. Classic/Raw retain frame identity grouping. |
| REQ-TRACE-065 | P1 | Accepted | In Fixed Semantic/Combined and compatible custom profiles, users may explicitly pin individual typed signal bindings as independently visible rows alongside messages and protocol events, with source, value, unit, quality, age and relevant timing. Unpinning or reordering is view-only. A missing, inactive multiplexed, invalid, stale or unresolved signal is explicit, never replaced by a same-named binding. Chronological continues to represent event occurrences; pins do not create synthetic captured events. |
| REQ-TRACE-066 | P1 | Accepted | Inline interpretation is the ordinary workflow; the shared Property Inspector exposes selected object's metadata/definition. An optional dockable Protocol Inspector supports deeper protocol hierarchy, raw/bit layout, alternate interpretations, provenance and follow-selection/pinned-occurrence inspection. Do not maintain a redundant decoded-value widget as a separate long-term surface; migrate existing instances under REQ-TRACE-071. Preserve independently dockable Difference, Statistics, Numeric and Graphics responsibilities and explicit cross-view navigation. |
| REQ-TRACE-067 | P1 | Accepted | A versioned public Trace View extension contract permits plugins to program custom profiles, typed columns, summaries, hierarchies, grouping policy selections, formatting, typed filter capabilities, settings, status/detail descriptors and checked toolbar/context actions over the shared Trace model. The host owns table rendering, virtualization, filtering, sorting, selection, time navigation, themes, persistence and authorization. Missing/incompatible providers yield an explicit recoverable fallback without discarding settings. No egui types, raw capture mutation, unbounded synchronous UI callbacks or additional TX permission are part of the public contract. See REQ-PLG-012 and the UI plugin specification. |
| REQ-TRACE-068 | P0 | Accepted | Persist per-instance profile, summary preferences, pin bindings and supported column/filter/sort configuration through the existing unified project save; personal presets and transient selection/follow/expansion state remain local. Preserve typed identities, independent duplicated widgets, keyboard equivalents and view/capture isolation across Live, Replay and Offline. Bounded query, grouping, expansion and extension workloads must meet existing performance and native qualification gates; show loss, eviction, stale/invalid values and incomplete decoding separately. Owner change 2026-12-28 ([ADR-015](30-adr-015-versionable-projects.md)): profile, summary preference, columns, sorting and active filters are personal with a project default; pins, filter groups and colors stay in the project. |

### Rationale and acceptance (not yet verified)

- 061/062: Compare a new Trace in both modes and all built-in profiles with the same mixed DBC/unknown/FD/error dataset. Verify default columns, reversible switch, exact raw bytes and metadata, unchanged recording, saved Classic layout and deterministic order. Empty Trace retains its usual empty table.
- 063: With zero, two and many signals, verify None/Selected/All, explicit overflow, keyboard expansion/collapse, per-message selection, units/enums, inactive multiplexing and invalid payload, stable scroll and no implicit all-history decode. Changes compare consecutive compatible observations of the same identity, not merely adjacent table rows.
- 064: Replay interleaved UDS F190/F187/F18C on one response ID, two endpoints and repeated requests. Assert independent stable rows, same-key completion update, pending occurrences, response-pending NRC, unmatched/negative/timeouts, transport loss and correct raw-frame links. Repeat for CAN/DBC (including collision and DBC reload), CANopen and XCP provider fixtures; unsupported protocol keys fall back explicitly. Chronological exposes all retained raw occurrences and anchored derived events with stable tie-breaks.
- 065/068: Pin a signal using context menu/keyboard and typed drag/drop, reorder/unpin, change filters and profile, duplicate Trace, save/reopen/relocate and remove/reload DBC/plugin. Verify no identity substitution, missing/invalid/stale distinctions, independent state, no synthetic event or recorder change; verify transient pin-selection state vs persisted pin configuration. View filters apply to source observations of pinned rows; pins do not bypass filters.
- 066: With measurement running, inspect a selected and then pinned exact occurrence while new data arrives. Verify eviction/unavailable source is explicit, no silent latest-frame substitution, direct raw/bit detail, alternate DBC provenance, and linked Graphics/Inspector navigation without capture side effects.
- 067: Independently package an example Trace View provider that renders a custom typed column and summary, registers a checked action, survives theme/mode changes and save/reopen, rejects unauthorized commands, and recovers after missing/incompatible provider. Test malformed descriptors, cancellation, stale generations, over-budget output and excessive cardinality with bounded memory. This is separate from the arbitrary dockable-panel SDK proof.
- 068: Windows/Linux native keyboard, screen reader, density/theme/DPI, resize, detached-window and active-load regression across profiles; exercise existing 1M-event/overload benchmarks and report exact revision, memory, throughput, query/interaction latency and distinct loss counters. No claim of implementation or verification until evidence is recorded.

## Owner-directed review refinements — 2026-12-15

These refinements complete DEV-DEC-036. Existing accepted behavior remains in force. See [visual contract](../design/TRACE-SEMANTIC.md) and [Trace View SDK](../design/TRACE-VIEW-SDK.md). Optional trends are P2 Proposed, not a release gate.

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-TRACE-069 | P1 | Accepted | Offer per-instance change highlighting (enable/disable and finite duration), previous-compatible-occurrence and pinned-reference comparisons, previous/current/delta columns and optional Changed-only view filtering. Use numeric deltas only for compatible units/definitions, enum transitions for symbolic values and byte/bit differences for compatible raw frames. Missing, invalid, inactive, stale, gap or incompatible observations are Unknown/Unavailable, not unchanged. Changes are not alarms. |
| REQ-TRACE-070 | P1 | Accepted | Trace consumes existing session-owned DEV-032 message timing results before view filtering, including expected/measured cycle, age, jitter, timeout policy and quality as applicable. Never calculate a competing monitor in the renderer; no inferred timeout from nominal period alone. No-data, unsupported, clock/loss gaps, paused replay and sporadic operations are explicit. Reuse shared configuration and time-domain semantics (REQ-TIME-001–003). |
| REQ-TRACE-071 | P1 | Accepted | Consolidate ordinary interpretation in Trace and definition metadata in Property Inspector; deeper protocol analysis in Protocol Inspector. Migrate legacy interpretation widget configurations only after inventory and compatibility tests: preserve instance/page/dock position, supported bindings/settings and unresolved references, retain recoverable compatibility placeholder for unsupported state, do not silently delete or rewrite project files. Stop offering redundant new widget instances only after feature parity. |
| REQ-TRACE-072 | P0 | Accepted | Preserve typed occurrence/source navigation across profile/mode changes; exact source frames of a derived event are discoverable even when not current Fixed rows. Keep independent per-profile layouts and selection intent; never substitute latest or same-name events for selected historical occurrences. Provide consistent context menus, keyboard equivalents, typed drag/drop to Graphics, Numeric, Pass/Stop and supported plugin targets, and explicit view-only search/filter/sort/export scope. Profile changes do not clear filters or mutate other instances. |
| REQ-TRACE-073 | P2 | Accepted | Optional small signal trends in Fixed Semantic/Combined or compatible custom views, off by default, using bounded existing signal-history samples and explicit time range/unit. Preserve gaps, no misleading interpolation or additional history capture, no graph per unbounded row. |
| REQ-TRACE-074 | P1 | Accepted | Everything that describes frames in the Trace, the DBC included, uses one neutral observer contract: name, role (request, response, transport, control, data, message), status (neutral, good, caution, bad), optionally a symbol from a fixed set, and one line of text. Built-in and external protocols use the same contract; an activated plugin receives every CAN frame of the running measurement or replay in order, learns of gaps, never delays the capture, and frames it missed are counted and shown. The host alone draws symbols and chooses colors, and a chosen symbol never hides a status. Each Trace has a side view that switches every observer on or off and sets their order: the topmost that knows a frame names it, by default the DBC; role, status and symbol come from the topmost protocol. The setting is saved with the view and never hides a frame or affects capture and recording. Owner requests 2026-12-27, DEV-DEC-103, DEV-DEC-104. |

### Additional acceptance criteria

- 061/062/072: Combined presents symbolic interpretation and exact raw evidence separately; transactions show contributing-frame counts/links, not invented concatenated payloads. In both modes switch all profiles, including two independent instances with saved columns. Preserve selected occurrence or explicit unavailable/hidden-by-filter state. Navigate to earlier source frame from Fixed via retained history without clearing filters silently. Classic inline decoding remains directly usable; Raw Chronological exposes all retained matching raw occurrences; Raw Fixed has one latest matching row per raw identity. Verify stable sort/tie-break and counts.
- 069: Same-ID compatible numeric/enum changes, unchanged values, payload length changes, loss and incompatible DBC revisions; test reference pin/eviction, clear reference, highlight duration, Changed-only including explicit unknown category, paused view and seek. Compare source occurrences independently of displayed sort/order. No warning color for ordinary changes.
- 070: Compare timing displayed by Trace and Bus Statistics for same route, generation and monitor configuration, including masked view filters, timeout Off, never-seen, unsupported FD/TX identity, loss, silent channel, replay pause/seek and offline history; show unavailable rather than stale fabricated values. View pause freezes displayed snapshot, not monitor.
- 071: Inventory actual catalog/serialized type IDs first; migrate fixtures for each legacy variant and missing decoder, rollback/reopen, unchanged original files until Save Project, independent instance identity, unresolved state, no duplicate catalog item after parity. If no redundant production widget exists, record evidence and no-op migration.
- 067: Test two independent instances and simultaneous different providers, settings validation and schema upgrade/fallback, supported modes, custom typed fields/filter operators, status/detail descriptors, toolbar/context action permission denial, cancellation/timeout/invalid reply, deterministic query/export parity and recoverable unload. See SDK acceptance matrix.
- 072: Native keyboard focus survives disclosure, re-sort, filtering and profile change; existing drag targets get typed bindings, rejection changes nothing. Verify Pass/Stop, Pause/Follow/Jump, column presets, selection and copy/export scope in every built-in profile. Test 64-byte FD, bus error, CANopen/XCP/UDS, incompatible/missing plugins, narrow docks and explicit context-only rows.
- 073 (only if implemented): same sample budget and gap semantics in both themes and replay/seek; benchmark many expanded/pinned rows; turn off with no additional subscription.
