# DEV-025 — Launcher V2 layout and form-menu input repair (2026-12-13)

Base: main `a0d571796` (#412). Branch `claude/festive-brahmagupta-yu6xdv`. Scope: project launcher layout (REQ-UX-018/019/020), empty work-area guidance (REQ-UX-025), and a page/widget menu input defect (REQ-UX-021/022). No change to project storage, measurement, capture or command authorization.

## Defect found during native inspection

Under Xvfb with real X11 pointer input, the page-strip **+** popup, the page context/"Manage page" menus and the **Widgets** catalog closed as soon as the user clicked into their text fields (egui default `CloseOnClick`). Creating a page or searching the widget catalog was therefore impossible with the mouse. The existing AT-SPI workflow focuses fields programmatically and did not detect it.

Repair: shared `components::form_menu` / `form_context_menu` use `CloseOnClickOutside`; submenus inherit it through the root menu configuration. Every action in these menus already closes explicitly with `ui.close()`; clicking outside or Escape still dismisses. The **+** form focuses the page file name on opening and accepts Enter. Regression test `form_menu_stays_open_when_its_text_field_is_clicked` fails with the previous `ds::menu` and passes with `form_menu`.

## Launcher

Two-pane layout following `docs/design/reference-screens/png_welcome_launcher` (candidate V2, not an accepted specification): product mark, purpose and version; START section with full-width icon actions *New project* (Ctrl+N) and *Open project* (Ctrl+O) that select the existing form; the existing create/open form in a card; Application Settings and About at the pane bottom; searchable Pinned/All recent rows with monospace path, Pin/Unpin and Remove icon buttons (accessible names unchanged) and an error-tinted *Not found* state. Below 760 logical points the panes stack. A launcher menu bar (File, View with theme/density/settings, Help) and status bar (state, theme · density) replace the two unlabelled stacked buttons. Ctrl+N/Ctrl+O route through the existing checked `NewProject`/`OpenProject` commands; nothing on the launcher starts measurement. Accessible names used by the X11 and Windows UIA workflows are preserved (`New project`/`Open project` toggles, `Project file`, `Search recent projects`, `Pin`/`Unpin`, `Remove from recent`).

Shared chrome rows gained a horizontal GutterSm inset (heights unchanged). The empty main work area shows centered guidance (no pages, all pages detached, or "<page> is empty. Add widgets from the Widgets menu."); the page-strip status text is unchanged.

Not adopted from the reference: detected-interface card, per-project channel/DBC badges, last-opened dates, Plugin Manager and Documentation links — they need data or routes not yet provided by the launcher model.

## Evidence (this container, Linux x86_64, Xvfb 1400×860, software GL)

| Check | Result |
|---|---|
| `cargo fmt --all -- --check` | passed |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | passed |
| `cargo test --locked --workspace --all-targets` | passed, 2302 tests, 0 failed (before final contrast/test additions; affected unit tests re-run) |
| `test_x11_workflow.py --project-start` (release binary, Python 3.12 AT-SPI) | passed |
| `test_x11_workflow.py --setup-workflow`, `--floating-panels` (release binary) | passed; the debug binary timed out on AT-SPI replies in this container, release passed |
| Native screenshots | [dark](DEV-025-launcher-v2/launcher-dark.png), [light](DEV-025-launcher-v2/launcher-light.png), [no pages](DEV-025-launcher-v2/no-pages-hint.png), [empty page](DEV-025-launcher-v2/empty-page-hint.png) |

Light-theme inspection found dark text on the selected primary action; fixed by forcing on-primary-container text/icon colour (white on #1D4ED8 in both themes).

Not verified: Windows UIA/keyboard, Wayland, high DPI, Comfortable density screenshots, screen-reader narration, screenshot regression baselines. Exact-head CI is required. No requirement promoted; DEV-025 remains In Progress.
