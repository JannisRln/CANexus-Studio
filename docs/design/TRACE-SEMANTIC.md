# Semantic Trace — interaction and visual contract

**Owner-approved direction:** 2026-12-15, DEV-DEC-036. **Status:** design, native implementation and qualification pending. Normative behavior: [REQ-TRACE-061–068](../requirements/06-trace-viewer.md#owner-direction--2026-12-15-semantic-first-trace-and-programmable-views). Shared visual system: [DESIGN.md](../../DESIGN.md), [tokens](design-tokens.json). [Interactive HTML reference](html-reference/semantic_trace/code.html); [original Classic](html-reference/live_can_trace_workspace_dark/code.html).

## Information architecture

The primary question is what occurred or what the current state means, then what changed, then the evidence. Semantic is the default for new widgets; opening a row transforms it into a signal/field-oriented view. Classic preserves existing frame-row presentation, Raw exposes source frames, and custom profiles extend the same model. Keep the two mode controls separate from the profile selector. No third runtime, capture store, or interpretation engine.

| Mode | Default leading columns | Secondary/on-demand |
|---|---|---|
| Fixed / Semantic | Message / Signal, Interpretation, Cycle, Age, Channel, Dir, Status | Count, expected cycle, delta, ID, protocol, payload, DLC/length, flags, source |
| Chronological / Semantic | Time, Delta, Message / Event, Interpretation, Channel, Dir, Status | Duration, ID, payload, provenance, source sequence |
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
