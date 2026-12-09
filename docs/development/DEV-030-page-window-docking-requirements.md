# DEV-030 — Page navigation, multi-window and docking UX requirements

**Status:** Proposed requirements only. No implementation, architectural approval, or requirement promotion.

## Concept and ownership

- A **project** owns its Pages and the measurement context.
- A **Page** is a named, persistent workspace with a dockable Widget layout.
- An application **window** hosts one or more Pages as tabs. Pages may be moved between windows and monitors; multiple Pages in one detached window are explicitly required.
- A **Widget** belongs to exactly one Page at a time. Widgets may be moved between Pages, including across operating-system windows and monitors. Movement transfers the existing instance; duplication, if provided, creates a separate instance.

## Requirements

1. **Project-first entry:** Respect the project chooser and blank-project model from project-first startup work (#335). No automatically created Pages or Widgets and no automatic capture on project open. An empty project presents a clear action to create its first Page.
2. **Page navigation:** Show current Page and its containing window clearly. Allow creating, renaming, reordering, closing and moving Pages through discoverable tab/context-menu actions. A detached window supports multiple Page tabs.
3. **Detach and reattach:** A Page can be detached into a new operating-system window, transferred to an existing window, and returned to the main window, including across monitors.
4. **Page-local Widgets:** Widgets remain inside their Page's docking workspace. Support docking, horizontal/vertical splitting, tab groups, resizing, closing, and maximizing/restoring within the Page. Maximizing is a reversible presentation change, not an OS-window detach.
5. **Cross-Page drag-and-drop:** Permit dragging a Widget to a Page tab or a Page in another window, including another monitor. Transfer the Widget and its existing identity, configuration, filter and presentation state atomically. The Widget must not temporarily become an orphan.
6. **Close vs. move vs. duplicate:** These actions must be clearly distinguished. Closing removes a Widget from the Page but does not stop capture or recording. Moving preserves its identity and state. Duplication, if supported, creates a new independent instance.
7. **Compact Widget chrome:** Each Widget has a compact title bar with a recognizable title, maximize/restore and close actions; less frequent docking/layout actions belong in a context menu. Widget-specific actions, such as Trace filters, stay in their own compact toolbar.
8. **Persistent layouts:** Save Page membership, docking trees, tab order and placement of detached windows as appropriate to project/user-local state. Restore layouts on reopen without creating implicit demo Pages or Widgets.
9. **Monitor resilience:** If a saved monitor is absent or resolution/DPI changes, recover all Pages/windows into visible reachable bounds. Never strand a Page off-screen.
10. **Measurement independence:** Page changes, Widget moves, window closing and layout restoration must not silently start, stop, reset or interrupt the global capture/recording session. If an operation requires stopping measurement, require an explicit explanation and decision.
11. **Keyboard/accessibility:** Provide keyboard alternatives for moving and docking, focus indication, accessible action names, and predictable focus transfer across windows.
12. **Unsaved changes and conflicts:** Distinguish closing a Page, closing a detached window and closing the project. Offer consistent save/discard/cancel behavior when persisted layouts or project content would change. Preserve project-first project-switch gates.
13. **Responsiveness:** Docking controls and drop targets remain usable at narrow window sizes and across mixed-DPI displays. Do not duplicate global measurement controls in every detached Page window.

## Acceptance scenarios

- Create a root-only project: no Pages/Widgets appear automatically. Create two named Pages and add different Widgets.
- Detach Page A to monitor 2; add Page B to that same detached window as another tab; move Page B back to the main window.
- Drag a configured Trace Widget from Page A in one window to Page B in another window. Verify its identity, active filters, Freeze state and settings survive and it appears on exactly one Page.
- Split a Page into two dock areas, group Widgets as tabs, maximize one and restore: original docking layout returns.
- Close a Widget during live capture: recording and capture continue. Close a detached window: Pages are recoverable according to explicit close/reattach behavior.
- Save and reopen the project with multiple windows. Disconnect monitor 2 and reopen: all Pages and Widgets remain reachable on monitor 1.
- Repeat critical actions with keyboard-only controls and screen-reader-accessible names; verify Windows/Linux and mixed DPI.

## Verification and coordination

Required before acceptance: native screenshots and interaction recordings for one- and two-monitor configurations, drag/drop and restore regression tests, project serialization/reopen tests, Windows/Linux CI and manual accessibility review.

Related project-first startup: [PR #335](https://github.com/JannisRln/CANexus-Studio/pull/335) (closed; verify integration state independently). Trace icon implementation: [PR #337](https://github.com/JannisRln/CANexus-Studio/pull/337). Trace UX requirements: [PR #338](https://github.com/JannisRln/CANexus-Studio/pull/338). This document does not modify those PRs or implement the docking system.
