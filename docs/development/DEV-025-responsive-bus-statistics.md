# DEV-025 increment — responsive Bus Statistics

Status: implementation candidate; DEV-025 and DEV-032 remain In Progress.
Base main: `a1aa68cc5f1c4dedb94176113bf0e77ba4bf44da`.
Owned production file: `crates/canexus-studio/src/bus_stats_panel.rs`.
No capture, hardware, trace query, persisted layout or public interface changes.

## UX behavior

- In a narrow dock, all nine existing columns become labeled per-channel sections, with an estimated load bar only when a finite nonnegative estimate exists. Above 960 logical points, the existing comparison table is retained, with horizontal scrolling for unusually wide values.
- Session status and capture counters precede data in a single vertical scroll area. Acquisition losses, history retention and uncounted channel frames are distinct; a retention eviction is not presented as acquisition loss.
- Controller warning/passive and bus-off states use existing theme warning/error colors and retain the textual state and TEC/REC. Missing values are not shown as zero. RX and TX counts retain their original semantics (TX echoes).
- No additional worker, polling, dependency or data copy of history is introduced. Rendering remains bounded by the published channel snapshot.

## Traceability

| Requirement | Implementation / test | Evidence status |
|---|---|---|
| REQ-CAN-013 | Wide and compact views retain every existing per-channel metric; load indicator tests cover unavailable, zero and saturation | Unit tests added; not executed locally |
| REQ-CAN-009 | Separate upstream/rejected, history eviction and unattributed counts; acquisition loss predicate tests | Unit tests added; not executed locally |
| REQ-UX-007 | Text labels, semantic theme colors and scrollable narrow view | Native keyboard/accessibility verification pending |
| REQ-UX-012 | Snapshot-only bounded presentation; no new repaint request | Code inspection; runtime profiling pending |

## Native acceptance checklist

On Windows and Linux/X11 (and Wayland where available), using the existing virtual source:

1. Dock Bus Statistics at approximately 296 logical points; verify all metrics and loss information remain reachable vertically without mandatory horizontal scrolling.
2. Expand to at least 960 logical points; verify the comparison table returns and all channels retain their values. Repeat resize during capture and verify capture keeps running.
3. Start and stop capture; verify waiting/live/last-session labels, retained totals and zero final rates. Virtual channels must show unavailable controller/load rather than zero.
4. Force history eviction with a small history budget; verify it is distinguished from upstream loss and rejection. Use a deterministic hardware-health fixture or qualified bench for nonzero loss and error-warning/passive/bus-off checks.
5. Check light/dark, 100/150/200% display scales, keyboard scrolling and accessible text. Record actual platform, commit and results; visual and human screen-reader acceptance are not implied by workspace CI.

Local Git network access and Rust toolchain are unavailable in the implementation environment. Rustfmt, Clippy, build, unit tests and native CI must be checked on the actual PR head before merge. No requirement or backlog status is promoted by this increment.
