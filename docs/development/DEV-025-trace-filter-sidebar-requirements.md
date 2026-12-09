# DEV-025 — Trace toolbar and on-demand filter sidebar requirements

**Status:** Proposed UX requirements; discussion only. No implementation or requirement promotion.

## Goal

Reduce vertical clutter in each native CANexus-Studio Trace while retaining immediate access to essential controls and making active view filters unmistakable. Use the compact, panel-local engineering toolbar pattern familiar from CANalyzer as interaction inspiration, not as a pixel-for-pixel copy.

## Functional requirements

1. **Trace-local toolbar:** Each Trace instance has a compact toolbar immediately above its table. Global capture, recording, device and project actions remain in the application shell. Do not duplicate global actions in the Trace toolbar.
2. **Icon actions:** Use recognizable, consistent vector icons for frequent Trace actions such as Freeze/Resume, Jump to Live, Search, Filters and Columns. Provide hover tooltips, keyboard focus and accessible names. Preserve explicit text for ambiguous modes (Chronological/Fixed), Follow, destructive actions and safety-relevant warnings.
3. **Click-to-open filters:** The Filter icon toggles a side editor **within the corresponding Trace panel**. The filter editor is closed on initial creation of a Trace. It must not open merely because the Trace is activated, resized, or capture begins.
4. **No data-state changes on toggle:** Closing or reopening the editor preserves all filter expressions, active/inactive state, selected mode, sorting, selection, Freeze state and captured/recorded data. The toggle changes presentation only.
5. **Visible filter state:** Even with the editor closed, the toolbar clearly indicates when view filters are active and shows their count. The scope is explicitly identified as **view-only**; filters must not silently affect hardware acceptance or recordings. Users can reach Clear filters deliberately, without making accidental clearing easy.
6. **Per-instance independence:** Primary, comparison and project-created Trace instances maintain independent editor visibility and existing per-view/per-mode filter state. Switching panels or modes must not leak filters between instances.
7. **Columns editor:** The Columns icon opens its own on-demand editor; it must not silently reset filters or column settings. If only one side editor can be visible, switching from Filters to Columns closes only the presentation of the former.
8. **Responsive layout:** Prefer a right-side editor when the Trace is wide enough to leave a useful table. On narrow panels, provide a usable fallback (inline or overlay) without clipping controls or making the table permanently inaccessible. The breakpoint and minimum table width must be validated with actual native screenshots.
9. **Accessibility:** All icon actions are operable by keyboard and exposed with stable accessible names, focus indication and active/disabled states. Tooltip-only semantics are insufficient for keyboard and screen-reader users.
10. **No model changes:** This is a UI/UX refinement. Do not change capture, recording, hardware filters, query semantics, persistence schema or authorization boundaries.

## Acceptance scenarios

- Fresh Trace: filter editor hidden; clicking Filter opens the editor beside the table at a wide viewport; clicking again closes it.
- Apply two independent filters, close the editor: active-filter indication remains visible with count 2 and matching rows remain filtered. Reopen: both expressions remain intact.
- Open Columns while Filters is open: Columns becomes visible, Filters editor closes without clearing its values; returning to Filters restores them.
- Open two Trace instances: changing editor visibility or filter expressions in one does not affect the other.
- Resize from wide to narrow and back, in light and dark themes: the editor remains operable, table and controls do not overlap, and no filter state is lost.
- While live capture updates, toolbar geometry and editor controls do not flicker or jump; Freeze only pauses the relevant view.
- Complete the same open/edit/close workflow with keyboard alone and verify accessible labels on Windows and Linux.

## Evidence required before acceptance

Native before/after screenshots for wide and narrow Trace windows, both Chronological and Fixed modes, in Light and Dark themes; keyboard/accessibility regression evidence; Windows/Linux desktop CI; and explicit confirmation that capture and recording behavior is unchanged.

## Coordination

- Related implementation draft: [PR #337](https://github.com/JannisRln/CANexus-Studio/pull/337) (compact Trace icons and column controls).
- Prerequisite stability work: [PR #336](https://github.com/JannisRln/CANexus-Studio/pull/336); coordinate with [#334](https://github.com/JannisRln/CANexus-Studio/pull/334) and [#335](https://github.com/JannisRln/CANexus-Studio/pull/335).
- This document specifies expected behavior only. Any existing or future code changes belong to the implementation PR, not this requirements PR.
