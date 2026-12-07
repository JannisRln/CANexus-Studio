# XCP CAN Classic / CAN FD transport framing

**Owner:** `feat/xcp-can-transport`; in progress, based on the integrated
calibration candidate from #175 (`536465d`). Merge #175 first. No additional
dependency, HAL, desktop or shared scheduler change.

## Contract

An explicitly configured route identifies source, logical channel, request
and response CAN identifiers (including 11/29-bit representation), wire
format, BRS, maximum encoded DLC and outgoing padding. A CTO is one CAN
data-frame payload, not ISO-TP. Classic uses at most eight bytes; FD uses
the existing validated nonlinear DLC table. The adapter exposes transport
limits and the trailing-padding receive policy for Session/CalibrationSession
construction. Minimal DLC fills only unavoidable FD padding; fixed DLC
is an opt-in ECU-specific wire contract. Neither policy can exceed the
configured or negotiated CTO maximum. Unsupported length/negotiation
combinations are reported, not silently truncated.

Receive matches exact source, channel, direction and identifier; unrelated
observations are ignored. Matching remote, wrong-format, empty or oversized
frames report errors; the caller invalidates the affected session. CTO and
DTO capacity checks are separate. A returned borrowed slice retains all
wire bytes, including padding; the XCP session interprets logical response
lengths. The route collision check is conservative across both IDs on the
same source/channel. The host still reserves actual physical routes
exclusively, including aliases across capture sources.

`submit` uses the existing central `TxScheduler` one-shot job with the
existing channel authorization and physical confirmation checks. A job ID
is admission only, not a bus confirmation or ECU acknowledgement. The
host must correlate its job and request, enforce live authorization at
actual adapter dispatch, handle cancellation/queue failure, timeouts,
capture gaps, and invalidate its session on uncertain delivery. No retry
or separate hardware TX path is introduced. This is the framing/admission
primitive, not a complete lifecycle owner or physical hardware adapter.

Interoperability references: [pyXCP configuration](https://pyxcp.readthedocs.io/en/latest/configuration.html)
describes the optional fixed-DLC CAN master setting; [Scapy XCP](https://github.com/secdev/scapy/blob/master/scapy/contrib/automotive/xcp/xcp.py)
provides independent CTO packet definitions. The supported FD length
mapping comes from the existing CAN frame contract. Formal conformance
and actual hardware qualification are not claimed.

## Acceptance evidence

Partial REQ-XCP-001, REQ-XCP-004 and REQ-TX-007/008/017: seven portable tests
cover route conflicts, Classic golden wire, FD padding and negotiated
limits, route filtering and malformed observations, independent CTO/DTO
capacity, physical authorization and one-shot scheduling, and Classic/FD
read/write/readback against the virtual ECU. Existing XCP tests remain.
No CAN FD mixed-format discovery, special DAQ IDs, physical adapter
lifecycle, DAQ configuration, Ethernet or GUI yet. No requirement or
backlog status promotion. Exact-head workspace CI is required; native
main verification remains required. Local Rust tools unavailable.
