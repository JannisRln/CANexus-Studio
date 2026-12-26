---
name: "CANexus Studio"
description: "A native-first, high-density automotive engineering design system for CAN/CAN FD bus analysis, measurement configuration, diagnostics, and test automation in Rust (egui, eframe, Craft UI)."
---

**Status:** Candidate visual specification, pending owner approval and native qualification. Derived from the supplied Google Stitch exports, revision 2 (2026-12-10). Product requirements and accepted ADRs take precedence over this document and illustrative HTML.

## Overview

CANexus Studio is a professional desktop engineering environment built in Rust (`egui`, `eframe`, and `Craft UI`) for Windows and Linux workstations. Its visual identity balances **JetBrains IDE** compact toolbars, **Visual Studio Code** workspace flexibility, **Vector CANalyzer / CANoe** measurement precision, and **CAD** property inspection.

- **Brand Personality:** Calm, technically authoritative, deterministic, and fatigue-free for 8-hour engineering sessions.
- **Design Style:** Crisp **Flat Technical / Native Desktop**. Hierarchy relies on subtle tonal surface steps and hairline `1px` structural dividers rather than heavy drop shadows, glassmorphism, or consumer gradients.
- **Target Viewports & Scaling:** Primary `1920×1080` and `2560×1440` workstations; target usability down to `1280×720` and `150%–200%` OS display scaling; native verification is pending.

### Do's and Don'ts

- **Do** use neutral graphite and slate surfaces with a restrained engineering-blue accent (`#1D4ED8` / `#91A7FF`).
- **Do** pair every semantic color (green running, amber warning, red error) with an icon, glyph, or text label—never rely on color alone.
- **Do** use `Chivo Mono` with `tabular-nums` for all hexadecimal CAN IDs, DLCs, byte payloads, timestamps, and numeric readouts.
- **Do** separate **Pages** (bottom workspace tab strip + `+` button) from **Widgets** (global `Widgets` menu, inserted into the active page of the originating window).
- **Do** provide a single **Save Project** action with a subtle dirty indicator (`*` on the window title / project badge)—never a separate "Save Layout" action.
- **Don't** use consumer-app styling, excessive rounding (`> 6px` on controls), gradients, oversized cards, web-style hero banners, or excessive whitespace.
- **Don't** add onboarding overlays, large explanatory text, or extra start buttons inside an **Empty Trace** table; it must remain a normal empty data table with its standard header and toolbar.
- **Don't** display ordinary Windows extended drive/UNC prefixes in human-readable project paths; preserve original filesystem identity for I/O.

---

## Colors

CANexus Studio supports **Light**, **Dark**, and **System** (OS-following) themes. Surfaces use neutral graphite and slate tones to prevent eye strain and avoid color cast on multi-channel signal plots.

- **Engineering Blue (`primary`):** Focus rings, active page/dock indicators, primary actions, and selected table rows.
- **Slate Neutral (`secondary` / `surface-*`):** Structural chrome, toolbars, dockable panes, and property grids.
- **Semantic States (`success`, `warning`, `error`):** Strictly reserved for bus/measurement state (Online/Running, Bus Warning/Passive, Bus Off/Error Frame), the result of a diagnostic or XCP exchange in the Trace (DEV-DEC-092) and validation feedback.
- **Trace Rows:** A symbol per row kind, always with the matching text. The name carries the color; only failures tint the row. Supporting traffic uses `on-surface-variant`. Colors chosen by the user come from the signal palette, never from the semantic states.
- **Signal Plot Palette:** Candidate trace hues; contrast and color-vision qualification required (`#3B82F6`, `#10B981`, `#F59E0B`, `#EC4899`, `#8B5CF6`, `#06B6D4`) paired with distinct line styles or markers.

```yaml
colors:
  signal-blue: "#3B82F6"
  signal-emerald: "#10B981"
  signal-amber: "#F59E0B"
  signal-magenta: "#EC4899"
  signal-violet: "#8B5CF6"
  signal-cyan: "#06B6D4"
  light:
    primary: "#0037B0"
    on-primary: "#FFFFFF"
    primary-container: "#1D4ED8"
    on-primary-container: "#FFFFFF"
    secondary: "#475569"
    on-secondary: "#FFFFFF"
    secondary-container: "#E2E8F0"
    on-secondary-container: "#1E293B"
    tertiary: "#004E48"
    on-tertiary: "#FFFFFF"
    tertiary-container: "#CCFBF1"
    on-tertiary-container: "#0F766E"
    error: "#BF0715"
    on-error: "#FFFFFF"
    error-container: "#FEE2E2"
    on-error-container: "#7F1D1D"
    success: "#006E2D"
    on-success: "#FFFFFF"
    success-container: "#DCFCE7"
    on-success-container: "#14532D"
    warning: "#904D00"
    on-warning: "#FFFFFF"
    warning-container: "#FEF3C7"
    on-warning-container: "#78350F"
    background: "#F1F3F6"
    on-background: "#16191D"
    surface: "#F4F5F7"
    surface-dim: "#E5E8EC"
    surface-bright: "#FFFFFF"
    surface-container-lowest: "#FFFFFF"
    surface-container-low: "#F8F9FA"
    surface-container: "#EBEDF0"
    surface-container-high: "#E2E5E9"
    surface-container-highest: "#D8DCE2"
    on-surface: "#16191D"
    surface-variant: "#E2E5E9"
    on-surface-variant: "#4B525E"
    outline: "#6B7280"
    outline-variant: "#D0D4DC"
    inverse-surface: "#1E2128"
    inverse-on-surface: "#F4F5F7"
    inverse-primary: "#91A7FF"
  dark:
    primary: "#91A7FF"
    on-primary: "#001B5E"
    primary-container: "#1D4ED8"
    on-primary-container: "#FFFFFF"
    secondary: "#94A3B8"
    on-secondary: "#0F172A"
    secondary-container: "#2A303B"
    on-secondary-container: "#CBD5E1"
    tertiary: "#5EEAD4"
    on-tertiary: "#002B27"
    tertiary-container: "#115E59"
    on-tertiary-container: "#CCFBF1"
    error: "#FCA5A5"
    on-error: "#450A0A"
    error-container: "#7F1D1D"
    on-error-container: "#FEE2E2"
    success: "#6EE7B7"
    on-success: "#022C22"
    success-container: "#14532D"
    on-success-container: "#DCFCE7"
    warning: "#FCD34D"
    on-warning: "#451A03"
    warning-container: "#78350F"
    on-warning-container: "#FEF3C7"
    background: "#14161A"
    on-background: "#E6E8EC"
    surface: "#181A1F"
    surface-dim: "#121418"
    surface-bright: "#2A2E37"
    surface-container-lowest: "#111317"
    surface-container-low: "#1D2026"
    surface-container: "#23272E"
    surface-container-high: "#2A2E37"
    surface-container-highest: "#323742"
    on-surface: "#E6E8EC"
    surface-variant: "#2A2E37"
    on-surface-variant: "#9BA3B0"
    outline: "#6C7483"
    outline-variant: "#323742"
    inverse-surface: "#E6E8EC"
    inverse-on-surface: "#181A1F"
    inverse-primary: "#1D4ED8"
```

---

## Typography

Typography prioritizes crisp legibility at small desktop sizes (`11px–13px`) and high-DPI scaling (`150%–200%`).

- **Headline (`Hubot Sans`):** Used sparingly for project titles, welcome screen headers, and dialog titles.
- **Body & UI (`Commissioner`):** High x-height humanist sans for menus, dock tabs, property labels, and table headers.
- **Monospace (`Chivo Mono`):** Mandatory for CAN IDs (`0x18FEF100`), DLC, hexadecimal byte arrays (`04 8A FF 00 12 3C 00 01`), timestamps (`12.408192 s`), bitmasks, and Python scripts. Use a bundled, licensed monospaced face with verified tabular digits; CSS font features are illustrative, not runtime dependencies.

```yaml
typography:
  display-lg:
    fontFamily: "Hubot Sans"
    fontSize: 36px
    fontWeight: 600
    lineHeight: 44px
    letterSpacing: -0.5px
  display-lg-mobile:
    fontFamily: "Hubot Sans"
    fontSize: 28px
    fontWeight: 600
    lineHeight: 34px
    letterSpacing: -0.25px
  headline-md:
    fontFamily: "Hubot Sans"
    fontSize: 20px
    fontWeight: 600
    lineHeight: 26px
    letterSpacing: -0.2px
  title-sm:
    fontFamily: "Commissioner"
    fontSize: 14px
    fontWeight: 600
    lineHeight: 20px
    letterSpacing: 0px
  body-md:
    fontFamily: "Commissioner"
    fontSize: 13px
    fontWeight: 400
    lineHeight: 18px
    letterSpacing: 0px
  body-sm:
    fontFamily: "Commissioner"
    fontSize: 12px
    fontWeight: 400
    lineHeight: 16px
    letterSpacing: 0px
  label-md:
    fontFamily: "Commissioner"
    fontSize: 12px
    fontWeight: 500
    lineHeight: 16px
    letterSpacing: 0.1px
  label-sm:
    fontFamily: "Commissioner"
    fontSize: 11px
    fontWeight: 500
    lineHeight: 14px
    letterSpacing: 0.2px
  mono-md:
    fontFamily: "Chivo Mono"
    fontSize: 12px
    fontWeight: 400
    lineHeight: 16px
    letterSpacing: 0px
  mono-sm:
    fontFamily: "Chivo Mono"
    fontSize: 11px
    fontWeight: 400
    lineHeight: 14px
    letterSpacing: 0px
```

---

## Layout & Spacing

CANexus Studio uses a **Dockable Multi-Pane Desktop Grid** built on a `4px` base unit.

### Application Shell Hierarchy (Top to Bottom)
1. **Native Window Title Bar (OS-managed):** App icon, Project Name + subtle dirty dot/asterisk (`ECU Powertrain HIL *`), OS-managed window controls; measurement state is available in application chrome. Do not draw a competing custom title bar.
2. **Global Menu Bar (`26px`):** `File`, `Edit`, `View`, `Measurement`, `Widgets`, `Tools`, `Help`.
3. **Global Icon Toolbar (`34` logical points compact / `40` comfortable):** Customizable groups: Project (New, Open, Save), Measurement (Start, Stop, and supported actions), View/Layout, and Command Palette. Resolve shortcuts through the existing command registry; do not bind Escape globally to Stop or override dialog cancellation.
4. **Central Dockable Workspace (`flex-1`):** Splitters (`4px` hit target, `1px` visible divider), dockable tab groups, and floating/detached native windows.
5. **Page Tab Strip (`28px`):** Bottom of the workspace. Visually distinct from dockable widget tabs (uses a subtle bottom-anchored folder tab style with a `+` button directly beside the tabs to create new pages). Never mix page creation and widget creation controls.
6. **Global Status Bar (`24px`):** Hardware connection summary, Bus Load % (`CAN1: 34.2%`, `CAN2 FD: 18.6%`), Error Frame counter, Measurement time (`00:04:18.312`), active density/theme indicator.

### Density Modes: Compact vs. Comfortable
- **Compact Density (Default for engineering):**
  - Table row height: `22px`
  - Widget title bar height: `26px`
  - Widget toolbar height: `32px`, icon size `16px`
  - Control height (inputs, buttons, combos): `24px`
  - Pane internal padding: `6px–8px`
- **Comfortable Density (High-DPI / touch / long reading):**
  - Table row height: `28px`
  - Widget title bar height: `32px`
  - Widget toolbar height: `40px`, icon size `18px`
  - Control height: `30px`
  - Pane internal padding: `10px–12px`

```yaml
spacing:
  gutter-2xs: 2px
  gutter-xs: 4px
  gutter-sm: 6px
  gutter-md: 8px
  gutter-lg: 12px
  gutter-xl: 16px
  section: 24px
  page-margin: 16px
```

---

## Elevation & Depth

CANexus Studio uses **Tonal Layering + `1px` Crisp Structural Borders** (`outline-variant`) rather than drop shadows.
- **Level 0 (`surface-container-lowest`):** Deepest data canvas (Trace table rows, Signal Plot background, Code editor).
- **Level 1 (`surface`):** Main dockable widget body and property inspector panels.
- **Level 2 (`surface-container`):** Toolbars, widget title bars, table column headers, and status bar.
- **Level 3 (`surface-container-high`):** Active tabs, hovered list items, and pressed controls.
- **Floating / Overlays (`surface-container-highest` + `1px` `outline` + subtle `0 8px 24px rgba(0,0,0,0.35)`):** Context menus, Command Palette, modal dialogs, and detached floating widget windows.

---

## Shapes

Sharp, technical geometry with restrained corner radii. Controls never use pill shapes (`9999px`) except for tiny `6px–8px` status dots.

```yaml
rounded:
  none: 0px
  xs: 2px
  sm: 3px
  DEFAULT: 4px
  md: 6px
  lg: 8px
  full: 9999px
```

- **Buttons, Inputs, Combo Boxes, Dock Tabs:** `3px–4px` (`rounded-sm` / `rounded`)
- **Context Menus, Popovers, Dialogs:** `4px–6px` (`rounded` / `rounded-md`)
- **Dockable Widget Frames:** `0px–2px` (`rounded-none` / `rounded-xs`) inside docked splitters; `6px` when floating.
- **Page Tabs:** `4px` top-only or bottom-only depending on strip position.

---

## Motion & Micro-interaction

Engineering tools must feel instantaneous. Transitions are ultra-fast (`60ms–120ms`) and never delay high-frequency keyboard/mouse workflows.

```yaml
motion:
  state-change:
    duration: 80ms
    delay: 0ms
    timingFunction: ease-out
  surface-enter:
    duration: 120ms
    delay: 0ms
    timingFunction: cubic-bezier(0.2, 0, 0, 1)
  surface-exit:
    duration: 80ms
    delay: 0ms
    timingFunction: cubic-bezier(0.3, 0, 1, 1)
```

---

## Voice & Content Strategy

- **Tone:** Precise, terse, and technical. Never use marketing fluff or conversational filler.
- **Capitalization:** Title Case for menu bar items (`Save Project`, `New Page`) and widget titles (`Live CAN Trace`); Sentence case for property descriptions, tooltips, and status messages.
- **Terminology:** Always use *Page* (workspace tab), *Widget* (dockable panel), *Measurement* (acquisition session), *Trace* (frame log), *Database* (DBC/ARXML).
- **Formatting:** Hex values always uppercase with `0x` prefix (`0x18FEF100`). Byte payloads space-separated two-digit uppercase hex (`04 8A FF 00`). Timestamps in seconds with 6 decimal places (`14.082419 s`) or `HH:MM:SS.mmm`.

## Native implementation contract

- Use the existing Rust egui/eframe host and shared Craft UI adapter. All dimensions in the source token blocks are logical egui points; scale exactly once via the platform/toolkit. OS-controlled window chrome is excluded from fixed size targets. Do not implement HTML, Tailwind, a webview, or remote font/icon loading in the application.
- Font families (Hubot Sans, Commissioner, Chivo Mono) are visual candidates. Verify redistribution licenses, glyph coverage, offline availability, and native rendering before adoption. Use existing bundled fonts until the Design System owner approves the transition. Use existing Craft/shared icons and accessible names.
- `canexus.toml` is the project entry point, not `.cnx`. Pages are explicitly named independent files under `canexus/pages/`; keep required portable page file identity and optional display title per ADR-014. Example version, hardware, channel counts, project metadata, status and protocol capabilities in the HTML are illustrative only. Recent entries must not trigger hardware discovery or connection; only present metadata available through bounded read-only services. No implicit capture, TX or script execution.
- Save Project is a single user action, not an assertion of cross-file atomicity. Preserve existing dirty drafts, validation, conflicts and explicit partial-save outcomes. Local navigation, monitor geometry and preferences stay local.
- Measurement topology is a view of authoritative configuration/runtime relationships, not a second runtime. Display TX readiness only from actual service state; no obsolete global manual-arm model. Unsupported services or settings must not be presented as working. An empty Trace is a normal empty table with its usual header and controls.
- Do not impose six decimal timestamp formatting on all views. Preserve existing time precision, provenance and user-configurable columns/units. Plot colors are separate from semantic status colors; use theme-appropriate line palettes and styles. State changes must remain immediately actionable; optional animations must not introduce recurring idle/live redraw work.
- Normal-size text contrast target >= 4.5:1; essential graphical boundaries, focus cues and plot strokes target >= 3:1 against adjacent surfaces. Decorative hairline separators may be lower contrast. Verify selected, hovered, disabled and focus states with actual composited backgrounds. Do not claim WCAG or color-vision qualification solely from token values.

## Native component showcase and references

The second Stitch export contains 13 HTML screen references, 13 PNG reference renders, and five component sticker sheets. Use the [screen reference index](docs/design/README.md#screen-references) for matching PNG and HTML files and the [component sticker sheet index](docs/design/README.md#component-sticker-sheets) for resolved repository paths. The original Stitch export aliases are historical; use the repository index instead. The native Cargo example is the executable component reference to extend. HTML screens use remote CDN assets and are illustrative, not production artifacts. PNGs are design renders at 1440 × 900 (detached windows: 1440 × 932), not captures of the native application or golden regression baselines.

The Design System owner maps tokens to existing shared Rust components and records any necessary deviations here. Other modules consume shared components instead of hard-coding theme values. Requirements REQ-UX-019–027 and ADR-012/013/014 govern behavior. Native Windows/Linux, keyboard/accessibility, high-DPI, both themes/densities, screenshot and measurement-performance qualification are pending.

### Pending visual decisions

- The original shared signal palette falls below 3:1 against the white data canvas for emerald, amber and cyan. Suggested light-only replacements (pending owner approval): emerald `#047857`, amber `#B45309`, cyan `#0E7490`. Keep the original dark palette. All lines must remain distinguishable by labels, styles or markers.
- Use the dark `primary` token `#91A7FF` as the dark accent; resolve selected/hovered/pressed surfaces and active indicator mapping in the native showcase.
- The 34-point global and 32-point widget toolbar heights are intentionally distinct in Compact mode. Validate at narrow widths and high DPI rather than forcing fixed pixels.

## Reference-screen interpretation (revision 2)

The references show example engineering data and manually configured sample pages. They do not define additional product functionality.

- Empty workspace: the shown Page 1 represents an explicitly created page, not a default page. The root-only project has no pages or widgets; show only the page creation affordance.
- Welcome: the detected interfaces section is not a requirement to probe or connect hardware at startup. Prefer removing it, or show already-known local state without starting discovery. Recent project metadata must come from real local records; use native file/folder dialogs.
- Pages: distinguish removing a persisted page from closing a detached native window. Closing a window must not silently delete project data. Retain the required user-defined file name and separate optional display title.
- Menus: reuse current registered shortcuts. F9 starts and Shift+F9 stops the measurement (owner, 2026-12-24); other keys in the export are illustrative, not approved defaults. Escape remains available for cancellation.
- Trace: normal table header and toolbar only when empty; no onboarding overlay. Preserve actual acquisition data, display precision, filter semantics and view-specific state. Owner-approved semantic-first extension (2026-12-15): new widgets prioritize message/operation, interpretation and mode-specific timing; expandable signal/transaction details, optional pinned signals in Fixed, Combined/Classic/Raw and custom plugin profiles. Existing classic reference remains valid for Classic. See [semantic Trace design](docs/design/TRACE-SEMANTIC.md) and REQ-TRACE-061–068.
- Graphics: use theme-specific signal contrast and correct unit-specific axes or clearly labelled normalized scaling. Do not mix rpm, torque and temperature on a misleading common rpm axis.
- Measurement topology: visualize actual directed connections and channel/service state from existing authoritative configuration. Do not imply support for arbitrary processing nodes or Python hooks, and do not create an alternate runtime.
- Interactive Generator: cyclic TX requires explicit activation and actual measurement-bound readiness. The visual labels must reflect the current service, not a separate invented arming model.
- Script Manager / Test Runner: Python files are user-referenced and edited in external editors. The depicted source editor is not an approved built-in editor; replace it with script list, metadata, read-only preview if appropriate, logs and an Open in Editor action. Show only real test results and supported report exports.
- Diagnostics / recording / replay: use real supported services and format capabilities; display actual runtime readiness and errors.
- Detached windows: use the native window manager, per-window active page routing and real docking transactions. Do not duplicate OS chrome or simulate windows inside a single canvas as production behavior.
- Settings / Plugins: use actual preference state and capability/compatibility information. Plugin installation, enablement and actions are governed by the real host authorization and lifecycle.
- Component showcase: the visual WCAG AA label is not evidence of qualification. Verify actual contrast, focus, accessibility, keyboard and platform behavior.

Reference PNGs are not exact pixel specifications. Native toolkit limitations, OS chrome, accessibility and performance requirements take precedence. Agent 1 owns token/component mapping and the native showcase; module owners reuse the shared components. Any deviations must be documented. No external frontend or remote assets are required in production.
