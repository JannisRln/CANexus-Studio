# XCP workspace — Design V2 extension

**Status:** Owner-approved UX direction, candidate visual reference; native qualification pending. 2026-12-15.
[Requirements](../requirements/xcp-workspace.md) · [Self-contained HTML reference](html-reference/xcp_workspace/code.html) · [Shared tokens](design-tokens.json) · [DESIGN.md](../../DESIGN.md).

## Layout and catalog

Use the existing application chrome, PageStrip, global Widgets menu, native Craft dock tree, shared Inspector, table and status components. The XCP template is an ordinary page, not a new application shell. Suggested wide layout: left 25% Symbol Explorer, middle upper Graphics/lower Measurement Table, right 24% Inspector or Calibration Table. Session Manager and DAQ as dockable tabs; each item independently available globally, including Variable Table, Calibration Controls, Curve, Map, Datasets, Firmware Comparison, Symbol Resolution Manager, Packet Monitor, Virtual ECU. At narrow widths tab panes or collapse using shared host, preserve keyboard access. No mandatory fixed sidebar or redundant XCP plotting engine.

Session context header: ECU selector (Inherited / Explicit / Multiple), transport, connection, identity, DAQ and capability status. Page default changes browsing/new selections, not previously bound signals or drafts. Tooltip/Inspector exposes logical ID, artifact generation and physical route. Shared runtime owns session and acquisition; widget chrome actions affect only view state.

## Explorer and search

Compact input with Search icon, Aa, underlined ab, .*, ≈ (active by default). Case independent; other modes exclusive. Tooltip and accessible label for every toggle, focus and selected state beyond color. Invalid regex inline; no modal. Search all discoverable nested members independently of visible expansions. Normal browse tree; nonempty search defaults to ranked result list; explicit tree/list override. Highlight matched spans with theme focus/highlight token; show leaf, qualified parent, type and capability; ambiguity and unavailable reason accessible. Clear returns to previous tree state; Reveal in Tree expands ancestors. Show indexing/progress/incomplete states distinct from zero results. Lazy arrays and virtual rows; no pointer memory access during browse. Context menu: Add to Measurement, Graphics, Numeric, Calibration; target picker includes existing widgets across pages or create compatible widget; multi-select/keyboard equivalent, favorites, Create stable alias, copy qualified path/address, Inspector.

Collapse leaves a labeled narrow rail with expand/pin, restores prior extent and local state. Optional auto-hide and float use common docking. No changes to subscriptions, ECU state or shared project files from temporary collapse.

## Measurement, calibration and DAQ

Reuse same configurable grid for Measurement (symbol, source, value, unit, event/rate, quality/age), Calibration (parameter, ECU value, draft, unit, status, write/readback), Variable (combined, mode/filter, source). Stable row identity; multi-select, keyboard editing, columns, sort, filter. Staged Write selected by default with Read/Write N changes/Discard; direct per-row explicit Write. Live Tuning visibly enabled only after explicit activation of the control and valid capability, bounded writes; never enabled on restore. Separate pending/ack/readback/failed/mismatch, retain draft on error. Use independent typed control widgets (numeric, slider, knob, switch, enum, step, bitfield, explicit supported action). Dataset compare columns reference/candidate/delta/compatibility; explicit apply and per-item outcome. Curve/Map table, heatmap/2D, optional 3D only with declared axes. Offline draft is visually distinct, no implicit write.

DAQ view groups configured signals by available event; display requested/configured/observed rate, capacity/estimated load, validation reason; expandable advanced ODT/PID/offset. No guessed event from ELF, no claim of ECU configuration from draft. Manual/predefined/polling only when supported.

## Connection and measurement

Global Start/Stop unchanged. Session Manager per ECU: Manual connect (default), opted-in Auto-connect, optional required XCP workflow, passive/active/hybrid detection, reconnect/backoff and health check, configured DAQ start. Suggested retry defaults 1 s initial / 10 s cap are illustrative, qualify bounds; no active probing in passive/listen-only or without current permission. CONNECT is stateful, GET_STATUS only when appropriate in session. Stop cancels active/pending protocol TX, probes and live tuning; do not promise post-stop writes. Show waiting/connecting/connected/DAQ running/lost/unavailable, firmware verified/unverified/mismatch independently. Normal capture remains running on ECU absence. Data gap, last timestamp and stale label; never zero-fill. Record source discontinuity; recovery revalidates generation and never replays write drafts or protected-operation consent.

## Firmware and parallel work

Default impact summary: compatible count, used missing/ambiguous/type change; address-only changes hidden, optional advanced filter. New ELF available ≠ ECU flashed. Async index, safe configurable auto-reload, no stale addresses. Missing rows stay in every widget with Resolve action, no destructive config change. Resolution Manager shows affected uses, candidates with type/path/evidence and explicit scope: keep unresolved, rebind one, update shared alias (preview affected references and file diff). Alias optional, raw qualified selectors supported. No automatic fuzzy replacement.

Project Explorer logical tree for ECU/resource/symbol/metadata/page/dataset/profile/script/test, actual file provenance, open external editor/reveal, explicit create/rename. Shared versus Personal selection on create; shared file ID/name and collision validation, personal data outside checkout, publish preview with dependency checks. Optional read-only Git context (branch/commit/worktree) separate from build compatibility; no Git operations. External edits: baseline/draft/disk conflict view with per-field outcomes, reload/keep draft/resolve; preserve dirty objects and no-op bytes. See ADR-014 extension. No automatic file writes on connect, rebuild, missing symbol, navigation or discovery.

## Reference state coverage and acceptance

HTML reference is a locally authored static design supplement, not an imported Stitch asset or executable hardware UI. It demonstrates main workspace, collapsed rail, mixed capture/waiting ECU, calibration, impact/resolution, project discovery and external conflict states. Use existing V2 colors, density, typography and icons; no external dependencies. Native implementation must cover Light/Dark/System, Compact/Comfortable, 1280×720 through 2560×1440, 100/150/200% scaling, keyboard, screen reader, detached/multi-instance and measured large-catalog responsiveness. Capture real native screenshots separately; illustrative values do not prove capabilities. See requirement acceptance matrix.

## Detailed reference states (review follow-up 2026-12-15)

See the [screen catalog](xcp-screens/README.md) for standalone HTML and scalable SVG visual references covering all previously missing design states. [Lifecycle](../requirements/xcp-session-lifecycle.md), [storage](../requirements/xcp-project-storage-contract.md) and [acceptance](../requirements/xcp-acceptance.md) define normative behaviors. Native V2 tokens and shared egui/Craft components remain authoritative. SVG/HTML are authored reference states, not native screenshots or proof of hardware/runtime capability.
