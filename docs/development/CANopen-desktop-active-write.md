# Physical CANopen SDO uploads and downloads

**Status:** In progress. Combined follow-up to #275 and #281, with original
commit ancestry, reconciled against DEV-017 contract v2 (#282).
Owner branch: `feat/canopen-desktop-active-write`.

## Operation

The same capture worker, TxEngine, TxScheduler and TxBridge serve read and
write. Start a dedicated single physical channel with known default SDO support,
exclusive initialization and no other SDO master or previous local TX. Explicitly
arm through the central Send panel. The CANopen Live Explorer offers raw or
EDS/DCF reads and a typed write of the selected EDS/DCF Object Dictionary entry.
A write requires an imported validated description, read/write access, a
supported scalar type, a nonempty bounded value in EDS syntax, matching node
metadata when bound, exact representability, and declared inclusive limits.
No raw download, write-only object, 1010/1011 store/restore command, automatic
retry, NMT change, or implicit arming. Pre-operational heartbeat is required
throughout a write. Read-only and constant entries cannot be written.

Check the displayed destination, object and encoded value, then press Write live
SDO. The click approves exactly this plan (DEV-DEC-065); there is no separate
consent checkbox.
The GUI sends an immutable plan, not an adapter handle. The worker binds the
plan to its actual capture generation. The app-service grants an ephemeral
`DiagnosticRequest` for a read or `CalibrationWrite` for a write, in addition
to existing endpoint TX approval. It begins and starts an exact session-bound
operation, checks approval before each worker pass, audits the result and
revokes the specific grant at termination. Disarm, central Stop all, lost
authorization and shutdown withdraw pending work. Already accepted frames
cannot be recalled.

Every ordinary expedited or segmented SDO request needs driver acceptance,
the exact hardware TX echo and a correlated ECU response. Final success needs
a fresh actual driver-empty observation, downstream original sequence delivery,
healthy controller, fresh heartbeat, no capture loss and live service approval.
Host confirmation processing time is not presented as the hardware timestamp.
The immutable result preserves the requested encoded value and final RX/echo
provenance. A write displays **download acknowledged, readback and persistence
not verified**. A failed write is uncertain if it reached the ECU; no retry or
rollback is sent. No automatic readback: the current conservative transport
fence permits one admitted operation per capture and retains the reserved route.

## Evidence and outstanding gates

- REQ-OPEN-002/008/009: validated typed write plan, exact write permission,
  pre-operational heartbeat, matching server acknowledgement and audit.
- REQ-OPEN-006/007: live explorer controls and preserved result/provenance.
- REQ-TX-001/007/008/009/010 and DEV-DEC-016/021: shared TX authority,
  operation-specific approval, cancellation, queue withdrawal and observable
  TX/response events. No requirement status promotion.
- Six additional core tests cover typed limits and access, permission, actual
  expedited/segmented confirmations, abort, timeout, lost approval and late loss.
  Three desktop mock-bridge tests cover successful download, separate consent,
  operational-state refusal and withdrawal. A service test checks the exact
  separated permission classes and revocation. Prior read tests are retained.
- Windows/Linux exact-head workspace, native desktop and hardware ABI CI required.
  No physical Vector/ECU validation, independent review or local compiler.
- Repeated operations and readback require an explicit delayed-RX exclusion
  fence beyond an empty adapter queue. Physical multi-channel routing, block
  SDO UI, device-specific save/restore and real hardware qualification remain open.
