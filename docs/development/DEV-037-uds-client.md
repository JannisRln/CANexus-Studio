# DEV-037: Headless UDS service framework

Status of this document: implementation notes for the task branch. Requirement
statuses (REQ-DIAG-002/003/004/006) remain Proposed and are not changed here.

## Scope

`canexus_core::uds` is a sans-IO UDS (ISO 14229-1) layer. It moves no bytes,
owns no clock and spawns no threads. The owner carries complete UDS messages
over a transport (for example the active ISO-TP sender/receiver) and supplies
monotonic `Duration` timestamps.

- `uds::codec`: typed requests and responses for 0x10, 0x11, 0x3E (including
  the suppressPosRsp bit), 0x22, 0x2E, 0x19 (0x01/0x02/0x0A), 0x14 and raw
  passthrough; full NRC enum with unknown codes preserved. Size is bounded by
  `max_payload` (default 4095). Multi-DID responses need caller-provided DID
  lengths; a single DID or the last DID takes the remaining bytes.
- `uds::client`: one outstanding request. `begin` needs an `Authorization`
  and returns a `Proposal`; nothing is sent. `confirm_sent` starts P2 at the
  observed TX completion. NRC 0x78 extends the deadline to P2* (bounded by
  `max_pending`). `tick` must be called at deadline boundaries. All errors
  end the request; a deadline is inclusive (`now >= deadline` times out).
- `Completed` keeps request bytes, response bytes and the decoded response
  together (REQ-DIAG-004). Negative responses are valid completions.
- Suppressed positive response: the request completes at P2 with
  `response: None`; a negative response arriving earlier is still reported.
- `uds::keepalive`: plans suppressed TesterPresent; active only in
  non-default sessions; any activity restarts the interval.
- `uds::server::VirtualServer`: configurable DIDs (read-only / writable /
  extended-only), DTCs with status masks, session gating, NRC 0x78 chains and
  NRC generation for service, sub-function, DID, length and size.

## Authorization (REQ-DIAG-006)

`Authorization::read_only()` covers 0x10, 0x3E, 0x22 and 0x19.
`with_state_changing()` adds 0x2E, 0x11 and 0x14. `with_raw()` adds raw
services. A request outside the grant fails with `NotAuthorized` before any
state change. This is a policy gate in the core; user-facing confirmation
flows belong to the owner of the diagnostic link.

## Decisions and limits

- A response with the wrong SID, or a negative response naming another SID,
  fails the request with `Mismatch`. A stale late response can therefore abort
  the next request; the owner should flush the transport after a timeout.
- Session timing from a 0x10 response is never applied automatically; see
  "Session timing" below.
- No transfer services, functional addressing or S3 server timer. No
  flashing or vendor-diagnostic claims.

## SecurityAccess and RoutineControl (REQ-DIAG-005, REQ-DIAG-002/003)

- Codec: `Request::SecurityAccessRequestSeed` (odd level 0x01..=0x7D, optional
  data record), `SecurityAccessSendKey` (even level, non-empty key),
  `RoutineControl` (start/stop/requestResults, routine ID, option record,
  status record in the response). NRCs 0x24, 0x33, 0x35, 0x36, 0x37 are
  named `Nrc` variants and surface as negative `Completed` responses.
- Both services need `Authorization::with_state_changing()`.
- `uds::security::SecurityProvider` is supplied by the caller (trait or
  closure `Fn(level, seed) -> Result<SecretBytes, ProviderError>`). Algorithms
  and keys belong to that provider, never to versioned project files.
  `SecurityAccess` is a sans-IO helper: `start` proposes requestSeed,
  `on_completed` calls the provider and proposes sendKey, then reports
  `Unlocked { already_unlocked }`. An all-zero seed means already unlocked.
  Negative responses become `SecurityError::Rejected { stage, nrc }`;
  provider failures send no key.
- Seeds and keys are `SecretBytes`; `Debug` is redacted, as is `Debug` of a
  `Completed` for SID 0x27. Raw bytes stay accessible for the audit trail.
  Raw requests via `Request::Raw` are not redacted.
- `VirtualServer::with_security(SecurityConfig)`: levels with fixed seeds, a
  test-supplied key closure, `max_attempts` and `delay`. The attempt that
  reaches the limit answers 0x36 and starts the lockout; seed requests
  before `now >= until` answer 0x37; afterwards the counter resets. A key
  without a preceding seed answers 0x24. Time is explicit via `handle_at`
  (plain `handle` reuses the last time). Security access outside the default
  session unless `allow_default_session`. A session change or ECU reset
  relocks. `require_security_for_did_read/_write` and
  `require_security_for_service` answer 0x33 while locked. `with_routine`
  adds routines (extended-only, security level, start/stop/result records;
  stop before start and results before start answer 0x24).

## Session timing

`Completed::session_timing()` returns P2 (wire unit ms) and P2* (wire unit
10 ms) as `Duration`s. `Client::apply_session_timing(timing, &TimingLimits)`
is an explicit opt-in: values are clamped (defaults P2 1 ms..5 s, P2*
10 ms..60 s, P2* at least P2) and applied only while the client is idle.

## Verification

Tests: `tests/uds_codec.rs`, `uds_client.rs`, `uds_server.rs`,
`uds_security.rs` (security, routines, timing) and
`uds_isotp_loop.rs` (client and virtual server over ISO-TP including a
203-byte multi-frame response, NRC 0x78 chain and DTC list).

### Segmented-response start

The transport owner can pass the prefix from a confirmed ISO-TP First Frame
to `Client::on_response_start` with a finite transfer timeout. A matching
start received before the P2 or P2* deadline replaces that deadline once
for the current response. Unrelated or short prefixes and repeated start
notifications leave the deadline unchanged. The owner still correlates the
transport route and delivers the reassembled response to `on_message`.

The ISO-TP integration test confirms a First Frame within a 5 ms P2 window
and completes a 200-byte DID response after that window. The client test
covers unrelated and short prefixes, repeated notifications and the
inclusive transfer deadline. This extends proposed REQ-DIAG-002/004 in the
headless client. Transport-owner wiring in the desktop remains open.

The optional `Client::begin_with_timeout` also sets a request-wide ceiling
from proposal time. It covers TX confirmation, P2/P2* and segmented transfer.
The earliest applicable deadline is reported to timer callers. The ceiling
wins at an equal phase deadline, including a suppressed-positive wait.
Tests cover timeout after a pending NRC and a second segmented start,
suppression and confirmation ties, and successful reuse after timeout.
