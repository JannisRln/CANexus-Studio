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
- Session timing from a 0x10 response is exposed but not applied to the
  client configuration automatically.
- No SecurityAccess, RoutineControl, transfer services, functional
  addressing or S3 server timer. No flashing or vendor-diagnostic claims.

## Verification

Tests: `tests/uds_codec.rs`, `uds_client.rs`, `uds_server.rs` and
`uds_isotp_loop.rs` (client and virtual server over ISO-TP including a
203-byte multi-frame response, NRC 0x78 chain and DTC list).
