# CANexus Studio — visual design references

## Current candidate: Stitch revision 2 (2026-12-10)

Read [DESIGN.md](../../DESIGN.md) and [design-tokens.json](design-tokens.json) first. These are the shared visual implementation baseline for desktop contributors. Accepted requirements and ADRs override illustrative screen content. The native Rust/Craft component showcase is the executable reference to extend; no HTML frontend or remote assets are required in production.

**Import status:** Revision 2 specification and token JSON are committed. The original source Markdown, 13 PNGs, 13 screen HTML files and five component HTML files have been extracted byte-for-byte from the owner-uploaded [ZIP archive in Git history](https://github.com/JannisRln/CANexus-Studio/blob/a4116977bd24108a7c6462443b1601d4b8fe0795/stitch_canexus_studio_design_system%202.zip) (source commit `a411697`; redundant archive removed from the current tree). They are design renders, not native test evidence.

Asset directories: [reference-screens](reference-screens/), [html-reference](html-reference/), [components](components/); [original source](stitch-original.md). The original Stitch folder names and file names are preserved within each category. Every extracted member passed ZIP size and CRC-32 verification.

Native Windows/Linux, accessibility, high-DPI, theme/density and performance qualification remain pending. The suggested light plot palette overrides are not yet owner-approved.

## Historical design concept (v0.1)

The following earlier concept is retained for historical context and existing prototype tooling. Where visual styling or navigation differs, use the revision 2 candidate instead; do not treat the old token palette as a competing source of truth.

**Status:** Proposed; not an accepted product or implementation baseline. **Date:** 2026-11-08.

This folder contains the original visual design and the target [egui workspace and component catalog](EGUI-WORKSPACE.md). Use the HTML concept as an interaction reference. The retired Slint concept remains available in Git history. Product requirements live in [../requirements/](../requirements/).

## Contents

- [EGUI-WORKSPACE.md](EGUI-WORKSPACE.md) — target native workspace, design tokens, component catalog and showcase acceptance.

- [DESIGN-SYSTEM.md](DESIGN-SYSTEM.md) — UX principles, components, patterns, implementation constraints and open decisions.
- [tokens.json](tokens.json) — machine-readable proposed theme and spacing tokens.
- [PROTOTYPE.html](PROTOTYPE.html) — standalone interactive HTML/CSS/JavaScript concept with synthetic data; open directly in a modern browser.

### Mockups

Four 1600×960 prototype screenshots were produced: **CAN Analyzer**, **Measurement & Calibration**, **UDS Diagnostics**, and **Design System gallery**. They are available in the original UX design package, but the PNG binary assets have **not yet been committed** to this repository. To reproduce screenshots, run `python -m pip install playwright`, `python -m playwright install chromium`, then `python docs/design/render_mockups.py` from the repository root. The script generates all four PNGs locally from the committed prototype at 1600×960. Do not mistake concept screenshots for product implementation evidence.

## Interaction boundaries

The HTML prototype simulates UI state only. It does **not** connect to hardware, transmit frames, access ECUs, perform XCP writes, capture data or create recordings.

UX decisions in this package do not silently supersede requirements. In particular:
- Capture, recording and display pause are separate actions.
- View-level filters never implicitly change captured or recorded data.
- XCP draft editing cannot implicitly write to an ECU.
- Docking/view state is distinct from long-lived session or measurement state.
- User-local UI state must not generate extra files in ECU source repositories.

## Next

Use DEV-024/025 to verify egui/Craft behavior on Windows and Linux and build the interactive native showcase. The [GUI migration plan](../development/GUI-MIGRATION.md) defines the evidence required before cutover.
