# DEV-039: UDS Diagnostics panel (first vertical slice)

Requirements: REQ-DIAG-007, REQ-DIAG-009 (Proposed), REQ-DIAG-004, REQ-DIAG-006, REQ-SIM-003.
Statuses are unchanged.

## Design

- `examples/craft-desktop/src/diagnostics.rs` is a toolkit-independent controller. It owns the
  DEV-037 UDS `Client` and `VirtualServer` and joins them through the real ISO-TP `Sender` and
  `ActiveReceiver` state machines on a virtual bus (request 0x7E0, response 0x7E8, 1 ms per frame).
- Virtual time is explicit and monotonic. A request is pure, bounded computation (transfer step
  limit 10 000, payload 4095 bytes); nothing sleeps or reads a clock, so the UI thread is not
  blocked. No worker thread is needed for the virtual loop; a real bus adapter will need one.
- Form input (`FormState::build`) and raw hex input (`request_from_bytes`) both yield the same
  `Request` model. A raw `22 F1 90` becomes the typed read request, so request and response bytes
  are identical to the form (REQ-DIAG-009 acceptance criterion).
- Authorization: "Allow state-changing requests" (default off) maps to
  `Authorization::with_state_changing`; "Allow unmodelled raw services" maps to `with_raw`.
  Blocked requests are recorded with a clear message and send no frames.
- History is bounded (256 entries, 256 transport frames per entry with an omitted counter).
  Each entry keeps request/response bytes, decoded result or NRC (code and name), elapsed time,
  P2/P2*, number of NRC 0x78 and ISO-TP frames (Tx/Rx, flow control included).
- `diagnostics_panel.rs` draws the panel. `Panel::Diagnostics` is dockable; it is a tab next to
  Inspector in the default layout. Saved layouts without it still load (`PanelId::Diagnostics` is
  an additive variant; tested).

## Demo ECU

DIDs 0xF190 (VIN, multi-frame), 0xF195 (software version), 0x0100 (writable in the extended
session; answers once with NRC 0x78); DTCs 0x012345, 0x030000, 0xC10028.

## Limits

Virtual ECU only; no real adapter, no security access, no flashing. The panel is not yet
exercised by a screenshot or UI-level test.

Compatibility: layouts saved with the Diagnostics panel fall back to the default layout in older
binaries (the layout version stays 1).

### Segmented reply timing

The desktop virtual ECU exchange passes the accepted ISO-TP First Frame
prefix and its arrival time to the UDS client. A matching start before P2
or P2* allows bounded reassembly on the simulated bus. Single-frame
replies continue through the complete-message path. The diagnostics test
uses a 12 ms P2 window and verifies a positive reply that completes after
that window. Physical transport timing remains a separate acceptance step.
