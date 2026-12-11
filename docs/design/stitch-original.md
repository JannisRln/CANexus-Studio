---
name: "CANexus Studio"
description: "A native-first, high-density automotive engineering design system for CAN/CAN FD bus analysis, measurement configuration, diagnostics, and test automation in Rust (egui, eframe, Craft UI)."
---

## Overview

CANexus Studio is a professional desktop engineering environment built in Rust (`egui`, `eframe`, and `Craft UI`) for Windows and Linux workstations. Its visual identity balances **JetBrains IDE** compact toolbars, **Visual Studio Code** workspace flexibility, **Vector CANalyzer / CANoe** measurement precision, and **CAD** property inspection.

- **Brand Personality:** Calm, technically authoritative, deterministic, and fatigue-free for 8-hour engineering sessions.
- **Design Style:** Crisp **Flat Technical / Native Desktop**. Hierarchy relies on subtle tonal surface steps and hairline `1px` structural dividers rather than heavy drop shadows, glassmorphism, or consumer gradients.
- **Target Viewports & Scaling:** Primary `1920×1080` and `2560×1440` workstations; verified down to `1280×720` and `150%–200%` OS display scaling.

### Do's and Don'ts

- **Do** use neutral graphite and slate surfaces with a restrained engineering-blue accent (`#1D4ED8` / `#6989FF`).
- **Do** pair every semantic color (green running, amber warning, red error) with an icon, glyph, or text label—never rely on color alone.
- **Do** use `Chivo Mono` with `tabular-nums` for all hexadecimal CAN IDs, DLCs, byte payloads, timestamps, and numeric readouts.
- **Do** use `canexus.toml` as the canonical project entry point (never `.cnx`), and use one **Save Project** action with a subtle dirty indicator (`*` on the window title / project badge)—never a separate "Save Layout" action.
- **Do** separate **Pages** (bottom workspace tab strip + `+` button, created empty by the user) from **Widgets** (global `Widgets` menu, inserted into the active page of the originating window).
- **Do** keep native OS window chrome and native file dialogs, and require explicit user action before starting hardware, measurement, cyclic transmission, or Python scripts.
- **Don't** bind global `Escape` shortcuts to measurement stop or background actions; reserve `Escape` for dialog and menu cancellation.
- **Don't** display invented application version numbers or imply unsupported backend capabilities.
- **Don't** use consumer-app styling, excessive rounding (`> 6px` on controls), gradients, oversized cards, web-style hero banners, or excessive whitespace.
- **Don't** add onboarding overlays, large explanatory text, or extra start buttons inside an **Empty Trace** table; it must remain a normal empty data table with its standard header and toolbar.
- **Don't** display Windows extended path prefixes (`\\?\`) in project paths.

---

## Colors

CANexus Studio supports **Light**, **Dark**, and **System** (OS-following) themes. Surfaces use neutral graphite and slate tones to prevent eye strain and avoid color cast on multi-channel signal plots.

- **Engineering Blue (`primary`):** Focus rings, active page/dock indicators, primary actions, and selected table rows.
- **Slate Neutral (`secondary` / `surface-*`):** Structural chrome, toolbars, dockable panes, and property grids.
- **Semantic States (`success`, `warning`, `error`):** Strictly reserved for bus/measurement state (Online/Running, Bus Warning/Passive, Bus Off/Error Frame) and validation feedback.
- **Signal Plot Palette:** High-contrast, colorblind-safe trace hues (`#3B82F6`, `#10B981`, `#F59E0B`, `#EC4899`, `#8B5CF6`, `#06B6D4`) paired with distinct line styles or markers.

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
- **Monospace (`Chivo Mono`):** Mandatory for CAN IDs (`0x18FEF100`), DLC, hexadecimal byte arrays (`04 8A FF 00 12 3C 00 01`), timestamps (`12.408192 s`), bitmasks, and Python scripts. Always enable `font-variant-numeric: tabular-nums`.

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
1. **Native Window Title Bar (`32px`):** App icon, Project Name + subtle dirty dot/asterisk (`Powertrain_HIL_Bench/canexus.toml *`), active measurement badge, and OS window controls.
2. **Global Menu Bar (`26px`):** `File`, `Edit`, `View`, `Measurement`, `Widgets`, `Tools`, `Help`.
3. **Global Icon Toolbar (`34px` compact / `40px` comfortable):** Customizable groups: Project (New, Open, Save Project), Measurement (Start/F9, Stop/Shift+F9, Pause, Trigger), View, and Quick Command Palette (`Ctrl+K`).
4. **Central Dockable Workspace (`flex-1`):** Splitters (`4px` hit target, `1px` visible divider), dockable tab groups, and floating/detached native windows.
5. **Page Tab Strip (`28px`):** Bottom of the workspace. Visually distinct from dockable widget tabs (uses a subtle bottom-anchored pill/folder tab style with a `+` button directly beside the tabs to create new pages). Never mix page creation and widget creation controls.
6. **Global Status Bar (`24px`):** Hardware connection summary, Bus Load % (`CAN1: 34.2%`, `CAN2 FD: 18.6%`), Error Frame counter, Measurement time (`00:04:18.312`), active density/theme indicator.

### Density Modes: Compact vs. Comfortable
- **Compact Density (Default for engineering):**
  - Table row height: `22px`
  - Widget title bar height: `26px`
  - Toolbar height: `32px`, icon size `16px`
  - Control height (inputs, buttons, combos): `24px`
  - Pane internal padding: `6px–8px`
- **Comfortable Density (High-DPI / touch / long reading):**
  - Table row height: `28px`
  - Widget title bar height: `32px`
  - Toolbar height: `40px`, icon size `18px`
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

## Components

Component implementations live as individual HTML sticker sheet files in
`components/`. Each file contains the canonical, styled HTML components with
`<!-- COMPONENT: name -->` comment markers. Read each file before use.

- **Button** → `@components/button.html` — `button-primary`, `button-icon`, `button-with-icon`
- **Input Field** → `@components/input-field.html` — `input-field-text`, `input-field-icon`
- **Table** → `@components/table.html` — `table-standard`, `table-interactive`, `table-selectable`
- **Tabs** → `@components/tabs.html` — `tabs-horizontal`, `tabs-with-icon`
- **Typography** → `@components/typography.html` — `typography-display`, `typography-body`, `typography-label`
