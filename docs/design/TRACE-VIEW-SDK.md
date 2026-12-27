# Trace View SDK — host-rendered extension contract design

Status: owner-directed review design, not frozen ABI or implementation evidence. Normative: REQ-TRACE-067/068/072, REQ-PLG-012, ADR-009/012/013/014, DEV-017/026. Reuse experimental `plugin_host::trace_view`, `trace_view.describe`, `Binding` and panel-session worker from #454 if integrated; no second plugin runtime. Inspected PR describes v1 (8 views, 24 columns, 8 actions, 16 KiB descriptor, 4 KiB action request/reply/settings), 17 host-owned fields, fixed action payloads, Ready/MissingProvider/MissingView/IncompatibleSettings. Prototype limits, not frozen guarantees. Do not silently relax fixed action payload or expose row data.

> Experimental state since 2026-12-22 ([DEV-DEC-086](../development/DECISIONS.md)): a view may also declare typed value columns that the plugin computes for displayed frames (`trace_view.rows`). The contract as implemented is described in the [native SDK README](../../sdk/native/README.md#trace-views). A plugin can also name and judge frames as an observer (`trace_observer.observe`, [DEV-DEC-104](../development/DECISIONS.md)). Filters, sorting and grouping by such values, hierarchies, settings editing and status/detail descriptors remain design only.

## Roles and descriptors

| Role | Contribution | Host responsibility |
|---|---|---|
| Protocol decoder | Typed derived event/field values, source refs, quality, correlation evidence | Immutable capture, lifecycle, authorization, generation fencing |
| Identity provider | Namespaced typed grouping key, occurrence refs, compatible grouping strategies | Validate keys, bounded aggregation, stable row order, exact selection |
| Trace View provider | Profile descriptor and bounded typed projections | Rendering, query/filter/sort/export, theme, accessibility, persistence, dispatch |
| Widget provider | Independent dockable panel | Common catalog, instance/window lifecycle; separate SDK |

Conceptual descriptor, not ABI: namespaced provider/view ID, schema/version and settings revision; title/description/localized accessible name; required capabilities/protocols and supported modes; typed field declarations (stable ID, type, unit, enum, null/quality semantics, source/decoder provenance, sort/filter/export support); columns (header, field ref, alignment, width hint, format, priority); bounded summary/children projections and hierarchy refs; declared grouping strategies referencing identity providers; status/detail descriptors; checked action refs and settings schema. Stable IDs are not display text. Built-in and plugin profiles share host table and view lifecycle. Plugin does not own egui objects, draw arbitrary per-frame code or create captured records.

## Fields, filters, details

Host types: bool, signed/unsigned integer, finite physical numeric with unit, enum (raw value and label), bounded string/bytes, time/duration with domain, typed event/signal ref, missing/invalid/stale/unsupported quality. Format never changes underlying value. Columns advertise supported sort/filter operators; null ordering deterministic, units compatible, ties use captured sequence. Host implements standard comparisons, range, enum membership, contains, mask; extension-specific predicates declare typed operands, capability/version and deterministic bounded query evaluation off UI/acquisition threads, or unavailable. No untyped arbitrary evaluation, no callback per captured frame in renderer; same compiled query for matching counts, export and Fixed projection. Missing/incompatible operator never silently broadens saved filter. Children carry stable references, context-only markers and source links; reject cycles, excessive depth/fan-out and dangling/forged refs. Summary/detail descriptors use same field registry. Detail layouts: bounded property grid, hierarchy, raw/bit layout where capability exists; status glyph + text and existing semantic palette only.

## Settings, actions and lifecycle

Settings schema declares bounded typed values, defaults, ranges/enums, validation and revision; host-owned editor, per-instance bindings; no secrets/absolute machine paths in portable state. Preserve opaque compatible settings and unknown fields without executing invalid data; explicit migration with validation, no automatic disk rewrite. Multiple instances and different providers coexist, independent mode/profile, layout, summary, filters, pins/settings. Activation follows existing plugin ownership; resolve capabilities and supported mode; explicit fallback to stored built-in profile on missing/incompatible/unloaded view, retain requested binding and show reason. Cancel obsolete requests, discard stale results by session/source/decoder/provider/view generation. Reload revalidates settings and filters; failure leaves recoverable fallback.

Actions declare stable command ID, label, placement (toolbar/context/detail), availability and permission requirements, bounded request/reply schema and checked dispatcher path. Prototype fixed descriptor requests contain no row data. Future selection-aware action may receive only explicitly authorized typed selection references via existing service contracts; do not grant raw bytes, TX, flashing, script or hardware access by installing a view. Revalidate permission and stale owner/session at execution; asynchronous, cancellable/time-bounded, no UI-thread blocking. Unknown command, invalid reply, timeout and denied permission visible. Native trusted code crash containment is not guaranteed by descriptors; isolation and ABI remain DEV-026 gates.

## Conceptual example (not compilable API)

```json
{
  "viewId": "example.diagnostics.semantic",
  "schemaVersion": 2,
  "modes": ["Fixed", "Chronological"],
  "requires": ["trace.read.derived"],
  "columns": [
    {"field": "diagnostic.service", "title": "Operation"},
    {"field": "diagnostic.outcome", "title": "Result"}
  ],
  "grouping": "example.diagnostics.operation-key",
  "summary": ["diagnostic.did", "diagnostic.outcome"],
  "settings": {"showDuration": {"type": "boolean", "default": true}},
  "actions": [{"command": "example.explain", "placement": "context"}]
}
```

Target illustration only; v1 of #454 does not implement these proposed field names, grouping or capability identifiers. Final SDK proof uses independent example package with manifest, build/load/unload documentation, fixtures and expected result. Extend existing v1 fields and descriptor validation with compatibility tests; no competing query or storage engine.

## Acceptance matrix

| Test | Expected evidence |
|---|---|
| Independent package (Windows/Linux) | Actual provider loads; typed column, summary, hierarchy, detail/status, settings and checked actions |
| Multiple views | Two instances and two providers independently configure/filter/sort/persist; source/recording unchanged |
| Filters/export | Typed supported operators deterministic across modes, match count and export; unsupported/missing operand explicit |
| Lifecycle | Unload/reload, unsupported mode, revision mismatch, settings upgrade/failure, cancelled query, stale result; retained fallback/binding |
| Authorization | No unauthorized selection/capture data, denied protected command, stale owner/session denied, no implicit TX |
| Budget | Reject malformed/oversize descriptor, cycles, unbounded fields/cardinality/work/replies; bounded queues, cancellation and no UI/hot-path blocking under DEV-009 profiles |
| Native | Both themes/density, DPI, keyboard/accessibility, detached and narrow docks, stable focus and non-color errors |

Set numerical runtime budgets through measured DEV-026/009 acceptance, not speculative guarantees. Preserve experimental limits until deliberately revised. ABI and SDK documentation frozen only after separately compiled integration and compatibility/security review.
