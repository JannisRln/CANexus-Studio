# DEV-025: Shared design system and desktop workspace UX

Status: implementation candidate, native acceptance pending. This increment does not complete DEV-025, DEV-029 or DEV-039.

## Implemented
- Production and component showcase share dark/light palettes. Semantic text colors retain explicit state labels; contrast tests cover normal panel surfaces.
- Main window: compact theme menu, separate measurement and workspace groups, direct access to bus statistics and audit from View, and warning-colored acquisition-loss counters distinct from retention eviction.
- Workspace: single-row horizontally scrollable page tabs, active page and widget count, searchable widget catalog with stable existing widget kinds and explicit disabled reasons, accessible page/widget rename labels. Existing workspace commands, persistence and capture lifetimes remain unchanged.
- Local channel mappings: explicit backend, device and channel labels, semantic state colors, editing disabled while loading or saving; no authorization or mapping schema change.
- Virtual Diagnostics: named input fields, wrapping controls, bounded-height history and explicit positive/negative/blocked/failed outcome labels. The existing UDS request model and permission checks remain unchanged.

## Traceability and acceptance
| Requirement | Evidence in this increment | Remaining |
|---|---|---|
| REQ-UX-007, REQ-UX-014 | Shared palette, menu access, labeled fields, contrast unit tests | Native keyboard, screen reader and high-DPI visual acceptance |
| REQ-UX-015/016/017 | Existing workspace commands retained; catalog matching and resize/no-model-mutation tests | Native many-page navigation, add/move/duplicate, project save/reopen, capture and recording continuity |
| REQ-PROJ-012 | Labeled local channel mapping editor, no store or authorization changes | Native mapping edit and busy-state regression |
| REQ-DIAG-007 | Form/raw request controls and explicit result labels; outcome-label regression test | Native UDS form/raw workflow; real hardware out of scope |

Use the production executable and showcase at 100%, 150% and 200% scale on Windows and Linux. Exercise narrow/wide docks, theme switching, many pages, empty search and limits, virtual capture with simultaneous page changes, and mapped/unmapped/ambiguous channel status. Record actual test evidence before acceptance. No native screenshots or full accessibility conformance are claimed.

The separate Bus Statistics increment is PR #316. Trace filter groups already integrated into the base are preserved. XCP, CANopen, J1939 plugin work and full measurement configuration remain separately owned. No plugin API, capture scheduler, hardware or manifest schema changes are made here. Local Rust tools and a Git checkout are unavailable; GitHub Actions must provide formatting, lint, build and test evidence. Do not merge before the exact candidate has passed all applicable checks.

## CI follow-up (2026-12-09)
- Previous exact head `c8d31a20`: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48233364438) passed on both platforms. [Native desktop CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48233364539) failed: Windows application element lookup incorrectly supplied an omitted ControlType, and the X11 docking regression still expected standalone theme buttons. The Linux native AT-SPI theme test passed before the later docking failure.
- Fixes: preserve optional ControlType lookup semantics in Windows UIA; exercise the new theme menu through real X11 pointer input, assert the palette remains open before Escape, then select Dark through the menu. Existing docking, keyboard and accessibility assertions are retained. The corrected revision requires fresh workspace and native evidence.

- Exact head `434bac18`: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48234434092), [Windows layout recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48234434013), Windows native desktop and Linux AT-SPI theme selection passed. [Linux native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48234434094) still failed in the X11 docking fixture because the centered command palette overlays the compact theme control. The fixture now uses a real pointer click on the primary CAN ID editor, asserts external input focus and continued palette visibility before Escape, then verifies Light/Dark selection separately with the palette closed. Docking and persistence checks are unchanged. Fresh exact-head CI is required.

- Exact head `7a938b67`: Linux native desktop passed (including the X11 docking focus regression), Windows layout recovery passed, and Linux Rust/project-state plus Windows project-state passed. [Windows Rust CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48237121316) failed in an existing quota/export regression with unretained sequences in the tail of an ostensibly drained disk spill. The fixture ignored the result of its ten-second stop deadline. Require a fully stopped worker, empty queue and all expected batches written, with a bounded 90-second test-only deadline; export assertions and production behavior remain unchanged. This is a plausible timing cause, not a confirmed diagnosis until a fresh CI run passes.
