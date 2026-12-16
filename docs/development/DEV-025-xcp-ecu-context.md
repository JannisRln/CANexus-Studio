# DEV-025 — XCP widget ECU context (REQ-XCP-UX-002, partial)

2026-12-16 · Increment of the [XCP workspace requirements](../requirements/xcp-workspace.md) and the storage contract's widget field family (`context_mode` inherited/explicit/multiple, context ECU). No requirement or task status promoted.

## Scope

- `canexus_project::xcp_context`: toolkit-independent model. `ContextMode` (Inherited default, Explicit, Multiple with at most 16 ECUs), `Effective::resolve(page_default, mode)`, `target_for_new_binding` (only for an unambiguous single ECU), `classify` (InContext / OutOfContext / MissingEcu) and `unknown_context_ecus`. Existing bindings are never rewritten; context only selects the ECU of new bindings and filters presentation.
- XCP widget payload (`XcpView`): optional `context_mode`, `context_ecu`, `context_ecus`. They are omitted when inherited, so existing payloads serialize unchanged. Inconsistent combinations and invalid ECU keys are rejected by `valid()`.
- Setup tab: an "ECU context" selector lists the project's valid ECU objects (`xcp_ecu::ecu_definitions`), with "Inherit page default" and "Multiple ECUs" options. It warns about context ECUs the project does not define and explains when new measurements stay unassigned or need an explicit ECU.
- Measurement table: a new ECU column shows each binding's own ECU, marked "outside context" or "ECU not in project" as applicable.
- Symbol Explorer `add_symbols`: an unassigned new selection receives the context target once.

## Boundaries

- Pages do not yet store a default ECU. Inherited context is therefore Unassigned, which keeps the previous behavior (no ECU on new selections). The page field belongs to the ADR-014 page schema owner (DEV-029) and is the next coordinated step.
- An explicit per-selection ECU choice in Multiple mode, independent widget kinds (Measurement/Calibration/Variable tables, collapse/pin/auto-hide via shared docking) and native screenshots/keyboard/DPI evidence remain open.

## Evidence

- Local Linux, Rust 1.100.0: `xcp_context` unit tests (4); desktop tests `ecu_context_is_optional_compatible_and_never_rewrites_bindings` and `inconsistent_or_invalid_ecu_context_is_rejected`; all 43 desktop `xcp` tests pass.
- Workspace-wide checks are recorded in STATUS. No native GUI walkthrough has been run.

## Increment — widget-local Symbol Explorer rail (REQ-XCP-UX-003 partial, 2026-12-16)

The `explorer::Rail` runtime state replaces the earlier plain collapse flag in the Setup tab.

- **Rail:** a labeled "› / ⌄ Symbol Explorer" button and a "Pinned / Auto-hide" toggle. Tooltips name the action and the shortcut.
- **Shortcut:** Ctrl+Shift+E, or Cmd+Shift+E on macOS, while the pointer is over the XCP widget. The rail buttons are also reachable with the keyboard.
- **Pinned (default):** the explorer stays open and is collapsed only explicitly.
- **Auto-hide:** a click inside the widget but outside the explorer collapses an unpinned, expanded explorer. Pinning again expands it.
- **Kept state:** collapsing only stops drawing the explorer body. Search text, filters, list/tree mode, marked selection and tree expansion are unchanged when it is expanded again.
- **Lifetime:** the rail lives in `Runtime`, not in `Explorer`, so an artifact change does not reset it. It is never persisted. It changes neither the project file nor the measurement draft, subscriptions or ECU state.
- **Tests:** unit tests `pinned_rail_ignores_outside_clicks_and_toggles_explicitly` and `unpinned_rail_auto_hides_once_and_pinning_reopens`.

Shared docking is not part of this increment. The Craft-next host disables collapse (`collapses(false)`) and rejects collapsed groups in portable layouts. Docking-level collapse is therefore deferred to the DEV-024/025 host owner:

- restoring the previous extent as a dock rail;
- auto-hide as a docking side panel;
- floating an independent Symbol Explorer widget.

Native evidence is also still open: screenshots at 100/150/200 %, Light/Dark and a screen-reader name check.
