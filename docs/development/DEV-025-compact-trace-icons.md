# DEV-025 — Compact Trace controls

Status: implementation on feature branch; not accepted or integrated.

Owner direction: reduce crowded Trace controls using meaningful icons and hover tooltips. Preserve visible status, existing actions, native accessibility names, and per-instance settings.

## Scope

- Reusable font-independent vector icons with at least 24 logical-pixel button size, standard egui button/toggle states, and hover/disabled tooltips.
- Trace paging, refresh, jump to live, freeze/resume, filter and column editors, export and clear filters use the shared component. Presets: see [DEV-008](DEV-008-trace-presets.md).
- Keep Chronological/Fixed, Follow, bus events, deletion/reset and status text explicit. Active filters retain a visible marker and count in the status strip; no capture/recording behavior changes.
- Filters and Columns are closed by default and open on demand from their respective toolbar icons in the side pane at widths of at least 740 logical pixels. Closing an editor retains all active filters and per-mode settings. The separate Side tools toggle is removed to reduce toolbar clutter; narrow Trace panels retain the existing inline fallback.
- Exact column widths are disclosed on demand, independently per Trace UI and mode. No persisted configuration schema change; existing widths remain in the view model.
- Native X11 column-width acceptance now opens both independent width editors. Existing accessibility labels and freeze button role retained.

## Traceability and evidence

| Requirement | Implementation | Verification |
|---|---|---|
| REQ-UX-007 | toolbar_icons.rs and main.rs | Icon geometry regression; native keyboard/focus tests required |
| REQ-TRACE-004/005/027 | main.rs | Existing width/preset model retained; adapted X11 column-width/restart scenario |
| REQ-TRACE-011 | main.rs | Filter marker, count, accessible name and clear action; native filter checks required |
| REQ-TRACE-018/023 | main.rs | Existing per-view freeze and settings; native independence tests required |
| REQ-UX-003/012 | main.rs, trace_tools.rs | Stable control geometry; existing live status layout regression from #336 |

On-demand side pane behavior was updated on this branch; a narrow-pane inline fallback remains an explicit UX limitation. A native screenshot and regression verification are still required.

No requirement status promoted. No local Rust toolchain or graphical session available. Rustfmt, Clippy, workspace build/test, Windows/Linux native CI and visual acceptance remain required before integration. No physical hardware test claimed.

## Integration

Reconciled against main 270b23ed (includes merged #334/#335/#336); retain the stable status strip, incremental query refresh, startup and all other main changes. The native fixtures explicitly open the closed-by-default editors using the toolbar, including keyboard-only scenarios. Removed unused SidePane variant. Retain #334's row geometry, disabled starter filter and Analysis columns action. Re-run exact-head CI before merging. Shared BACKLOG/STATUS changes deferred to integration.
