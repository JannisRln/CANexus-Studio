# J1939 diagnostic workbench UX

> Historical implementation evidence. The owner-confirmed target scope is now [REQ-J1939-007–010](../requirements/04-protocols.md) and [DEV-045](DEV-045-j1939-integration.md). The private window/traffic/history UI is not the target; preserve applicable bounded Core evidence and passive authorization. Active operations belong to the separate checked service.

Status: implementation in progress on feat/j1939-diagnostic-workbench-ux.
Scope: REQ-J1939-005, REQ-UX-001/007/012, partial. Do not promote requirements.

The workbench separates connection and capture health, ECU evidence, active
and previously active diagnostic lists, numeric NAME fields and PGN traffic.
Connect remains explicit and read-only; Connecting is distinct from an
authorized subscription on an idle bus. Capture retirement clears evidence
and selection. Filters are local to the window. An unobserved list is not
equivalent to an observed empty list; uncertainty and claim conflicts are
shown as text, independent of color. No licensed dictionary or inferred
ECU liveness. Source/channel are explicit numeric route IDs.

The PGN overview stores at most 512 keys (PGN, SA, DA), each with an inline
16-byte payload prefix, latest length, priority and sequence range/count.
New keys beyond the cap increment an explicit omitted-message counter;
existing keys continue updating. No full traffic history, fabricated frame
or unbounded payload copies. Normal view publication remains bounded by
the existing 100 ms interval; diagnostic/loss transitions publish promptly.
DTC rows are virtualized and copyable as TSV; ECU filters and PGN filters
operate on bounded snapshots. NAME details use the existing core decoder.

The shared design system and workspace docking are owned by parallel PRs.
Only the J1939 window and its private presentation module are changed.
Project widget persistence, route discovery from the portable configuration,
Signal Explorer, native J1939-specific accessibility and physical hardware
acceptance remain separate. Existing native CI and focused unit tests must
pass before integration; local Rust tooling is unavailable.

## Lamp and traffic presentation

The four reported lamp status and flash fields use the J1939 DM1 bit
positions documented by Enovation Controls (https://support.enovationcontrols.com/hc/en-us/articles/4417542432275-Example-DM1-Lamp-Control)
and Topcon (https://opus-update.topcon.com/projektor/2021_4_3/online_manual/dm1_dm2.html).
Reserved/unavailable and error codes are explicit; the display does not blink
or imply live vehicle warning status. A test covers all four two-bit values.
The PGN overview virtualizes vertical rows and preserves horizontal column
alignment; only visible payload prefixes are formatted.
