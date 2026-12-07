# REQ-CAN-013 — Per-channel bus statistics

Requirement (P1, status unchanged in `docs/requirements`): "Receive/transmit
frame rates and bus/error statistics are visible per channel."

## What is implemented

| Part | Where |
|---|---|
| Controller health (bus state, TEC/REC, error frames, last report ticks) | `canexus-hardware`: `BusState`, `BusHealth`, `worker::Health::bus`, `vector/mod.rs` |
| Periodic chip-state request (500 ms, one non-blocking call from the receive path, no allocation) | `vector/mod.rs` `request_chip_state_if_due` |
| Bus-load estimate (Classic and FD, nominal/data phase) | `canexus-core::statistics::bus_load` |
| Statistics model on the capture thread, ~2 Hz, fixed size | desktop `bus_stats.rs`, fed from `capture.rs` |
| "Bus Statistics" dockable panel, palette entry | desktop `bus_stats_panel.rs`, `main.rs` |

Chip-state decoding follows python-can `xldefine.py` / `xlclass.py`:
`XL_CHIPSTAT_BUSOFF=1`, `ERROR_PASSIVE=2`, `ERROR_WARNING=4`,
`ERROR_ACTIVE=8`; `busStatus`, `txErrorCounter`, `rxErrorCounter` are bytes in
both `s_xl_chip_state` (classic `XLevent`) and `s_xl_can_ev_chip_state`
(`XLcanRxEvent`). The most severe bit wins; a report with `busStatus` 0 means
Error active; unrecognised bits give `Unknown`; before the first report the
state is `Unknown` ("not reported", never shown as healthy). Periodic replies
that repeat the known state do not increase `bus_status_reports` and do not
overwrite `last_driver_status`. The existing bus-off disarm logic
(`Poll::BusStatus` reports) is unchanged. Error frames are counted from
`XL_CAN_EV_TAG_RX_ERROR`/`TX_ERROR`, the `EF` flag of an Rx event and the
classic `ERROR_FRAME` flag; a failed transmission (`TE`) is not counted.
Adapters without chip-state support (mock/PCAN shim) keep `Unknown`.

## Bus-load estimate

An estimate from delivered frames, not a physical measurement. See the module
documentation for the formulas. Summary: Classic length is `47 + 8n` bits
(11-bit ID) or `67 + 8n` (29-bit ID) including 3 bits inter-frame space plus
stuff bits; stuff bits use half of the worst case `floor((g-1)/4)` of the
stuffed region (documented convention, `None` and `WorstCase` are available
as bounds). FD splits arbitration/ACK/EOF/IFS (nominal rate) from
ESI/DLC/payload/stuff-count+CRC (data rate when BRS) with CRC17 up to 16 bytes
and CRC21 above. It excludes lost frames, error and overload frames, and is
`None` (shown as an em dash) when the bit rate is unknown: virtual and
imported sources, and hardware channels opened Listen-only in shared mode
(the other application owns the bit rate). Values are capped at 100 %.

## Verification status

Verified by tests (no hardware):

- core: hand-computed frame lengths (Classic 135/160/55/80 bits worst case,
  111/123 bits unstuffed/nominal, FD 31+105 bits) and loads (24.6 %,
  11.45 %), unavailable/cap cases;
- hardware: fake-driver tests for error active -> warning -> passive -> bus-off
  counters and timestamps (classic), FD chip-state and error-event counting,
  unknown status bits, periodic request bound;
- desktop: rates over windows, Rx/Tx split, unknown bit rate and no
  controller -> none, shared channel -> no load, reset on new session, channel
  bound, stop keeps totals; a virtual capture publishes rates-only statistics.

Unverified (needs the bench test with the VN16xx, see
`first-hardware-test.md` section 2b): that the real driver delivers chip-state
events as requested and with these field semantics, that TEC/REC move as
expected under fault injection, and the load estimate against a reference
tool.

## Known limits

- A 0.5 s load window can be bursty; the average over time is the
  meaningful value. The nominal stuffing convention is not validated against
  a reference tool; V4 `totalBitCnt` is not used.
- Rates are per capture-thread window of delivered observations, not device
  timestamps, so a stalled capture reads low rather than showing bus truth.
- Replay/imported files are not routed through this panel yet.
- Capture loss is session-wide (the ingest layer does not attribute it to a
  channel); driver overflow reports are per channel.

## Bus-off handling (desktop)

Vector reports raw chip-state bits, so the old comparison of
`last_driver_status` with the adapter code `status::BUS_OFF` never matched.
`hardware_source::bus_off_active` now uses `Health::bus.state == BusOff` (a
level) and keeps the "new report with `status::BUS_OFF`" rule for shim
backends. Any channel in bus-off disarms every adapter and the engine with a
notice (`TxBridge::bus_off`, a no-op while already disarmed, so no repeated
notices). Arming while a channel is still bus-off is accepted and disarmed
again at the next health pass (at most 20 ms); a frame sent in between is
refused by the driver as bus-off (`Handle::transmit`, covered by
`classic_bus_off_chip_state_blocks_transmit_and_other_events_pass`) and fails
the row with a bus error. Tests: `vector_bus_off_is_detected_from_the_structured_state`,
`bus_off_on_any_channel_disarms_all_and_repeats_do_not_retrigger`.
