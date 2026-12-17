# J1939 diagnostic observation timeline

> Historical implementation evidence. The owner-confirmed target scope is now [REQ-J1939-007–010](../requirements/04-protocols.md) and [DEV-046](DEV-046-j1939-integration.md). The private window/traffic/history UI is not the target; preserve applicable bounded Core evidence and passive authorization. Active operations belong to the separate checked service.

In progress: feat/j1939-diagnostic-timeline. Follow-up to merged PR #322.
REQ-J1939-003/005 and REQ-UX-001/007/012 remain partial.

The optional read-only live monitor now receives a post-inventory message
callback and an ordered loss/malformed callback. Existing sinks implementing
only message retain their behavior. The private desktop journal compares
the exact observed DM1/DM2 lists (NAME association, destination, evidence
quality, raw lamp/flash and wire-order DTCs) independently by source and
kind. Identical reports increment a counter. Invalid lists are recorded
separately, not interpreted as cleared faults. A loss fence or malformed
route observation clears comparison baselines; subsequent reports are new
evidence. The loss marker precedes subsequent delivered observations.

The timeline holds the latest 256 meaningful observations and explicit
boundaries. It reports eviction and repeated-message counters. At most
508 comparison slots retain exact lists; all lists remain bounded by
Classic CAN TP payload size. Immutable display copies share Arc entries
and DTC arrays. No recording, full capture history, automatic request,
inferred fault liveness or additional data feed.

The history page filters by source and DM1/DM2 or invalid/loss events,
keeps stable selection until eviction, shows provenance and allows copying
an observed list as TSV. It clears with the capture generation, rather
than mixing evidence between sessions. Native docking and persistent
project configuration remain separate. Existing desktop and new targeted
unit tests must pass exact-head CI before integration. Local Rust tooling
is unavailable; no verification claim.
