# Semantic Trace — interaction and visual contract

**Owner-approved direction:** 2026-12-15, DEV-DEC-036. **Status:** design, native implementation and qualification pending. Normative behavior: [REQ-TRACE-061–068](../requirements/06-trace-viewer.md#owner-direction--2026-12-15-semantic-first-trace-and-programmable-views). Shared visual system: [DESIGN.md](../../DESIGN.md), [tokens](design-tokens.json). [Interactive HTML reference](html-reference/semantic_trace/code.html); [original Classic](html-reference/live_can_trace_workspace_dark/code.html).

## Information architecture

The primary question is what occurred or what the current state means, then what changed, then the evidence. Semantic is the default for new widgets; opening a row transforms it into a signal/field-oriented view. Combined preserves semantic grouping and adds independent raw-evidence columns; Classic preserves existing frame-row presentation, Raw exposes source frames, and custom profiles extend the same model. Keep the two mode controls separate from the profile selector. No third runtime, capture store, or interpretation engine.

| Mode | Default leading columns | Secondary/on-demand |
|---|---|---|
| Fixed / Semantic | Message / Signal, Interpretation, Cycle, Age, Channel, Dir, Status | Count, expected cycle, delta, ID, protocol, payload, DLC/length, flags, source |
| Chronological / Semantic | Time, Delta, Message / Event, Interpretation, Channel, Dir, Status | Duration, ID, payload, provenance, source sequence |
| Combined | Semantic leading columns (mode-specific), ID, Data / Source frames | Raw evidence separate; transactions show source count and links |
| Classic | Existing frame columns and independent saved layouts | Inline expansion and inspector remain available |
| Raw | Time/last time, Channel, Dir, ID, Type, DLC, Length, Data | Sequence, flags, timing and provenance |

Use a single-line default parent row with a short summary, stable height, elision and full accessible text/tooltip. At narrow widths retain disclosure, message and interpretation; horizontal scroll or configurable column visibility for the rest. No hiding active filters or quality/loss status. Use existing 1 px dividers, native compact toolbar, semantic glyph + text, mono tabular numeric columns and shared focus indicators. Use Light/Dark, Compact/Comfortable and DPI without introducing a competing palette. No card-per-frame layout.

## Interaction

- Mode and profile selectors, search, column controls, existing collapsible Pass/Stop sidebar and visible active-filter summary, independent Pause View/Jump to Live, copy/export scopes and status counts. No capture or recorder controls implied by view actions.
- Parent row disclosure inserts virtualized, indented signal/field rows under the same headers; open multiple parents. Signal value, unit and optional change column align with parent interpretation. Clicking selects an exact observation; disclosure and selection are separate. Keyboard Left/Right collapse/expand, Up/Down navigate, context menu and keyboard alternative for all gestures. No automatic expansion or reorder on value change.
- Summary policy: None, Selected (default), All (bounded preview). Selected: explicit per-message bindings override the deterministic first two valid defined signals when no selection exists; label names and units. For many signals, ellipsis plus hidden-count affordance; full values via expansion. User-selected summary fields that are unavailable show reason, not silent substitution. All does not imply unlimited row height or work. Context actions Show/Hide in Summary, Pin/Unpin Signal, Add to Graphics/Numeric, Filter by Signal, Show Definition, Compare. Changes compare previous compatible observation; enum transitions and numeric delta are optional, not persistent warning colors. Initial/invalid/stale samples explicitly distinct. Only real timing violations with configured expectation produce warning status; measured cycles for sporadic transactions show not applicable.
- Fixed pins are explicitly identifiable rows, user-reorderable, independent of parent expansion, source-aware and persisted as bindings. Retain normal message rows. Pin is not an implicit filter, subscription side effect, or Numeric widget; apply the current view filter to candidate source events. Missing bindings remain recoverable. Chronological never manufactures pin events.
- UDS transaction row: operation + DID/routine/subfunction, endpoint, actual outcome and duration; expand request/response, fields, nested ISO-TP source frames. Distinct operations on shared ID stay distinct in Fixed; pending occurrences coexist. Chronological anchors derived events by provider time and deterministic sequence, shows context-only source counts, and keeps raw sequence available through Classic/Raw. Do not collapse unrelated traffic or invent association. See ADR-009 for identity/generation fencing.
- Property Inspector is optional shared metadata/definition surface. Protocol Inspector is optional deep analysis, selection-follow or explicit pinned occurrence, alternate interpretation, bit layout, provenance and source navigation. No duplicate always-open decoded-values panel. Difference, Statistics, Numeric and Graphics remain separate. Pins/selections do not silently substitute new observations after eviction or provider reload.

## Extension and persistence

A Trace View provider contributes schema-versioned namespaced view descriptors (columns, typed field references, summaries, hierarchy projections, supported modes, formatting, checked commands). A protocol provider supplies immutable derived occurrences, correlation evidence and typed grouping keys. The host owns query generations, sorting, filters, source identity, selection, virtual rows, theme, accessibility and persistence. Bound per-view cardinality, field/text sizes, pending work and snapshots; cancel obsolete work, reject malformed descriptors, never run extension callbacks on the acquisition or UI hot path. Missing/incompatible provider keeps configuration and a visible recoverable Classic/Raw fallback. Public ABI, execution isolation/trust and numeric budgets remain subject to DEV-026 evidence; no security policy expansion. No public toolkit types.

Persist per-instance mode/profile ID, supported columns, filters, summary choices and pin bindings with existing unified Save Project; use stable resource/channel/provider identity and versioned settings. Older configurations with existing explicit column layouts open as Classic unless user chooses otherwise. Personal reusable presets remain local; transient expansion, selection, scrolling and pinned inspector occurrence are not portable project settings. Duplicating a widget copies configuration with fresh instance identity. Local monitor state and measurement lifetime remain independent.

## Implementation sequence and qualification

| Increment | Owner coordination | Required evidence |
|---|---|---|
| Native profiles and inline summary | DEV-025, DEV-011/035, DEV-029 | Both modes, existing filters, stable keyboard identities, old layout round-trip, 64-byte/unknown/error rows, empty table |
| Semantic grouping and transaction expansion | DEV-032, DEV-039 and existing XCP/CANopen owners | Typed key/correlation fixtures; pending, negative, timeout and loss; raw provenance; no recorder mutation |
| Pinned signal rows / deep inspector | DEV-025, DEV-032, DEV-029 | Exact binding, two independent instances, filtered/pinned/reload/eviction and cross-widget navigation |
| Programmable view extension | DEV-026, DEV-017 | Separately built provider, schema/version, bounded/invalid input, permission-denied actions, missing provider recovery |
| End-to-end | DEV-009, DEV-025, DEV-032 | Windows/Linux, light/dark, density, 100/150/200% DPI, narrow/wide and detached, keyboard/screen reader, large history, sustained/burst and explicit loss evidence |

Use the existing workload and CI gates; record exact revision, real results and open limitations. The HTML reference is synthetic, intentionally local and independent of hardware, not evidence of native implementation, performance or accessibility. No source modification implied by a design interaction.

## Review refinements — complete interaction contract

Five profiles: Semantic, Combined, Classic, Raw, Custom (user or plugin preset). Keep independent mode/profile layout state; switching never discards filters, widths, selections or saved presets. Combined has semantic rows plus actual hex bytes for frames and “N source frames” with exact source links for transactions. Classic retains inline expansion and original frame layout. Raw Fixed updates one row per full raw identity; Raw Chronological lists all retained matching occurrences. On switching resolve source refs; if not visible show selection hidden/unavailable and offer Jump to source (in retained Chronological history) and explicit filter changes. Keep stable focus and no unsolicited reordering.

| Surface | Standard actions / states |
|---|---|
| Toolbar | Mode, profile, summary, search next/previous, columns/preset, filter drawer, Pause View/Follow/Jump to Live, copy/export, optional Inspector; accessible overflow |
| Filter drawer | Existing named Pass/Stop groups, enabled/bypass, drop rules, active chips, clear scope, matching/context counts; never acquisition or recorder filters |
| Header | Sort, filter, hide/pin/resize/reorder/reset column, explicit missing-field state; semantic values typed and sortable/filterable where supported |
| Message/transaction | Expand/collapse, inspect, source frames/jump, filter include/exclude, compare previous/reference, copy/export selection, bookmark |
| Signal/field | Show/hide summary, pin/unpin/reorder (Fixed), show definition, compare, filter by value/presence, Add to Graphics/Numeric, typed drag to supported targets with keyboard equivalent |
| Pinned signal | Select source occurrence, move up/down, unpin, inspect, compare, missing/filtered/unavailable state |
| Inspector | Follow selection / pin occurrence, raw/bit evidence, alternate interpretation and source navigation; no automatic replacement after eviction |

Use existing checked command dispatcher. Buttons may be unavailable with reason; no implicit transmit, connection, capture, recorder or ECU writes. Narrow docks preserve disclosure, message and interpretation via pinned leading region and horizontal scroll; overflow actions, not hidden active status. Keyboard Left/Right for hierarchy, Up/Down visible rows, Enter selects, context-menu key for actions; restore focus by stable row/control identity after render, use nearest visible parent or header when removed, never trap focus. Counts distinguish matching/context, raw/derived and pins. Pause freezes displayed snapshot; Follow/Jump restore live end; acquisition separate.

### Changes and timing

Subtle, finite configurable highlighting; ordinary changes not errors. Previous, Current, Delta (or Enum transition) optional columns/inspector; Previous compatible occurrence default, Pin reference / Clear reference explicit. Changed-only uses typed comparison; explicit Unknown category. Loss/seek/revision/clock boundaries fence comparisons. Frozen display never silently advances pinned reference. Highlight duration uses presentation time only, not measurement timestamp. Suggested preference Off/250/750/1500 ms (default 750 ms), subject to usability testing.

Fixed shows Cycle (measured), Age and Status, optional Expected, Jitter, Last time and Count. Reuse DEV-032 session TimingCollector/MessageTimingMonitor snapshot used by Bus Statistics; no second monitor. Source timestamp/clock quality governs age and timeout; fully silent channel currently has no advancing comparable timestamp, expose last evaluation/unknown rather than promise silence detection. Timeout Off remains default; no implicit threshold; sporadic transactions show duration instead of cycle. Offline/replay seek resets generations; unavailable or truncated keys and losses show reason. P2 sparklines optional/off, bounded samples, gaps visible, no new capture path.

### Legacy migration

Inventory production catalog and persisted widget types before removing anything. Preserve feature parity, workspace instance identity/docking and user bindings. Ordinary decoded data migrates to appropriate Trace/Property Inspector; deep analysis to Protocol Inspector. Mixed/unsupported state remains recoverable compatibility placeholder with original configuration until explicit resolution; never silently drop/duplicate state or write until unified Save. If no redundant production type exists, document no-op. No parallel renderer or inspector architecture.

See [Trace View SDK](TRACE-VIEW-SDK.md) for descriptor, extension lifecycle, query contracts, migration, budgets and qualification matrix. HTML example is host-rendered synthetic illustration, not loaded external executable code.
