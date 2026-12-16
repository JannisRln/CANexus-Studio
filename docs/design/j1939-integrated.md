# Integrated J1939 — reduced Design V2 scope

Owner-confirmed 2026-12-16 (DEV-DEC-046; REQ-J1939-007–010). This replaces the broad exploratory J1939 design, not existing general product requirements. Shared [DESIGN.md](../../DESIGN.md), [tokens](design-tokens.json), [Semantic Trace](TRACE-SEMANTIC.md), ADR-012/013/014 and DEV-DEC-045 govern implementation. [Four reference screens](j1939-screens/README.md).

## Widget catalog

Only **J1939 Network Explorer** and **J1939 Diagnostics**. Add from common Widgets catalog on arbitrary project pages; independent local channel/ECU/filter settings, existing minimize/maximize/More, confirmed Delete, float/restore. No J1939 workspace, template, page strip, separate Trace profile, PGN Explorer, Transport Monitor, Diagnostic Timeline, special inspector or additional J1939 plot/numeric/signal/statistics development. Ordinary generic tools remain available as supported.

### Network Explorer

Compact table: SA, ECU (only resolved name), claim evidence, last observation, quality. Explicit logical channel selector, search and conflict filter. Ordinary sender without NAME is still observed; no implied liveness. Expand row for NAME numeric fields, claim evidence, conflict and move details, Cannot Claim. Context actions prepare Request PGN, VIN, Component ID for chosen address; explicit Request Address Claims (global or addressed where appropriate), Open Diagnostics. Never send on selection. Show loss, missing identity and no data separately.

### Diagnostics

Channel and ECU selector; DM1 and DM2 independent tabs, lamp/flash status and table SPN/FMI/OC/CM/description only from available definitions. Timestamp and observation quality stay visible. Request DM1/DM2; DM11 for active and DM3 for previous list; DM22 via DTC context menu with active/previous target. Confirmation shows exact channel, local sender, target address, NAME if unambiguous, action and impact; default addressed, global only supported operations and explicit scope. No cyclic resets, no generic “ECU reset” wording. Pending/sent/ACK/NACK/denied/timeout distinct; DM22 has its own reply semantics. ACK is not proof of empty list; DM2 never clears DM1. Missing, invalid, empty and uncertain are distinct. No separate History UI; chronological evidence belongs in Trace. Retain bounded internal evidence if needed.

### Ordinary Trace

Existing Chronological/Fixed modes and Semantic/Combined/Classic/Raw profiles. On explicitly J1939-enabled route, header interpretation plus canonical PGN-based DBC lookup uses common codec, definitions and priority. Unknown/ambiguous remain raw with reason; no implicit classification of all extended IDs or invented SAE metadata. Inline signals and TP interpretation in normal Trace; BAM/RTS/CTS derived event with original TP.CM/TP.DT references if retained, exact payload length, completion/incomplete/abort/loss only when available. Derived payload is not a CAN frame; unknown transported priority stays unknown. No duplicate capture history; no assumption that all sequence-range frames belong to TP. Raw/Classic retain source frames. Generic filters and selection/navigation as supported by existing host contracts.

### Interactive Generator

Existing widget: add J1939 Request message type. Numeric canonical PGN or DBC choice, explicit logical channel, local source identity/SA, destination (specific/global), priority, generated 29-bit ID and three-byte little-endian payload preview. Explicit single shot or cyclic read-only request using common scheduler. Unknown PGNs fail closed for automatic read-only classification; protected commands cannot bypass approval via arbitrary PGN/raw forms within J1939 request paths. DM3/DM11/DM22 never cyclic. DM22 is not a generic three-byte Request; use typed operation. Pending/result displayed in ordinary TX status and Trace, not a second sender.

## Runtime boundaries

The trusted passive monitor stays read-only and session/route scoped. A separate service-owned active operation uses exact current endpoint/measurement/client authorization; valid local address/NAME and claim state are prerequisites for active participation (protocol-permitted exceptions explicitly validated). Only authorized own-endpoint directed TP may emit CTS/EOM ACK/Abort; no response to unrelated traffic. Stop all, measurement stop, revoke, conflict and stale generation fence pending jobs. Restore, duplicate, opening, selecting and minimizing never initiate transmission; minimized widgets do not request regular repaint. Store portable settings with existing Save Project, no approvals, handles, captured data or physical mapping. See DEV-045 acceptance matrix.

## Visual rules

Use shared compact tables, native icon-led toolbar, focus, density, light/dark, no color-only meaning. Examples are synthetic, use numeric fields and explicit data quality; not native implementation or qualification. The four reference states use static SVG and HTML consistent with the existing design reference convention. No external assets.
