# Physical CANopen NMT

Status: In Progress. Branch `feat/canopen-physical-nmt`, based on
`7e9311ae`. REQ-OPEN-006/007/008 and REQ-TX-020.

The existing selection-driven NMT toolbar now queues an immutable typed
command for the physical capture worker, not a Send-panel row. One selected
channel or node is mandatory; a broadcast is sent on the first click (DEV-DEC-065).
The worker validates current measurement readiness, live controller health,
source/channel ownership, capture/relay loss, and a fresh received heartbeat
for individual nodes. Broadcast is scoped to the explicitly selected
configured channel. The existing NMT planner creates the standard COB-ID 0
two-byte command. The worker grants one ephemeral DiagnosticRequest on the
exact physical endpoint in addition to measurement Transmit permission.
Grant and scheduler ownership are rechecked every worker pass. One NMT job
can be pending; simultaneous SDO admission is refused. No retries or
automatic sends. Stop, disarm, permission loss and unhealthy controller
withdraw queued work. An already accepted frame cannot be recalled.

UI reports queue admission, pending adapter confirmation, refusal or driver
acceptance. Driver acceptance is not bus-level transmission proof, nor
evidence of an ECU state change; the passive monitor's independent original
NMT and heartbeat observations remain the authoritative evidence. No
hardware echo is synthesized. The stopped measurement locks the controls.

Regression coverage: exact single-node and broadcast wire payload, rejection
without worker authorization or TX readiness, listen-only refusal, stop
withdrawal, fresh channel/node heartbeat and loss, separate service grant,
revocation and fresh explicit action. Windows/Linux CI and real ECU/Vector
qualification remain necessary. Local Rust tools unavailable.

SDO remains limited to one admitted operation per exclusive single-channel
capture, including the previous-local-TX fence. Do not remove that fence to
enable immediate NMT-then-SDO: repeated same-route SDO requires a genuine
delayed-response exclusion contract and distinct operation lifetime,
including late driver report handling. Planned next increment: isolate
per-route state, preserve retired request and provenance fences, then allow
verified sequential operations and typed readback; multi-channel relays
must retain actual per-driver drain/sequence provenance. Project-wide
device inventory is coordinated with the open project-storage work
(#327/#331). No requirement is promoted in this increment.
