# Physical SDO read evidence

**Owner:** `feat/canopen-physical-read-evidence`. In progress after integrated
#247/#265 (`da5452b`) and queue safety #244. Partial REQ-OPEN-002/008,
REQ-TX-007/009/010. No new scheduler or transport.

`PhysicalRead` wraps the existing read plan and SDO host for a single
exclusive, ordinary physical upload. It separately consumes the actual
driver report and exact hardware TX echo for each scheduler request.
Only both together confirm that request. It preserves original response
and echo timestamps, rejects incompatible clock domains and replies whose
original time precedes the echo, and refuses competing master traffic,
duplicate or wrong echoes, revoked permission, loss and central stop.
A completed protocol read is provisional until the owning transport
establishes a final drain fence. Loss or extra SDO traffic before that
fence invalidates the candidate. A bounded list retains owned request
identities so delayed driver reports cannot fall through to ordinary TX.

The API requires explicit physical authorization, an initially idle
scheduler, an externally proven quiet/drained route, current heartbeat
and ownership revision, original fenced observations, and a real final
driver/capture drain. It does not derive a fence from a GUI snapshot and
does not permit implicit route reuse or retries. The physical read limit
is 4096 bytes; the ordinary segmented client limits the number of frames.
Cross-protocol route exclusion and capture health must be supplied by
the actual worker. No writes, block mode, scanning, or automatic arming.

Eight synthetic integration tests exercise the real scheduler and SDO
host, including both delivery orders, every segmented confirmation,
late loss/central stop after candidate completion, retired reports,
reserved generic jobs, bad timestamps, competing masters and adapter
failure. These are not physical adapter tests.

Remaining: expose reliable driver-empty evidence across capture delivery,
wire the gate to the desktop worker and central TX bridge, add explicit
live Explorer read controls and immutable results/audit, mock and native
GUI tests, and physical Vector qualification. No full requirement status
promotion. Exact-head workspace CI and review required before merge.

## Adapter receive-drain evidence

The hardware worker records actual `Poll::Empty` observations, with a saturating
empty-poll counter and original source sequence. `Health::drained_sequence`
rejects stale empty observations, newer frames, stopped workers, receive loss,
submission mismatch and report loss. The consumer must still establish downstream
delivery and a source-sequence fence; relay remapping is not inferred. Two worker
unit tests cover positive and fail-closed cases. The desktop does not yet invoke
this evidence gate. Physical adapter validation remains outstanding.
