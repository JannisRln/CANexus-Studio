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

## Bus events in the Trace (REQ-TRACE-019 / REQ-TRACE-050, DEV-010 package C)

Besides the counters above, the Vector backend now surfaces typed bus events
so the Trace can show them. Requirement statuses are unchanged.

Design (the frame hot path and `TraceHistory<CanFrame>` are untouched):

| Part | Where |
|---|---|
| Typed events: `CanBusEvent::{ErrorFrame{kind}, StateChange{state,tec,rec}}`, `CanErrorKind`, `CanBusState`, bounded `BusEventRing`, `BusEventSet` | `canexus-core` `can::bus_event` |
| Vector decoding: `XL_CAN_EV_TAG_RX_ERROR`/`TX_ERROR` (`errorCode`, python-can `XL_CANFD_RX_EV_ERROR_errorCode`: 1 bit, 2 form, 3 stuff, 4 other, 5 CRC, 6 ACK, 7 NACK, 8 overload, 9 exception), the `EF` flag of an Rx/Tx event and the classic `ERROR_FRAME` flag (class `Unspecified`); chip-state transitions with TEC/REC | `canexus-hardware` `vector/mod.rs` |
| Hand-off: `Channel::take_bus_event()` after a `Poll::BusStatus`; worker queue of `BUS_EVENT_CAPACITY` (1024) events, overflow counted | `canexus-hardware` `lib.rs`, `worker.rs` |
| Per-session ring of `BUS_EVENT_RING_CAPACITY` (4096) events, overflow counted, copied into `Snapshot::bus_events` only when changed | desktop `capture.rs` (`BusEventStore`) |
| Merge into the visible rows, toggle, Inspector | desktop `trace_bus_events.rs` |

Rules:

- Events carry the hardware timestamp of the event, the desktop channel and
  direction (TX_ERROR is Tx). `Poll::BusStatus` and the health counters are
  unchanged, so statistics, the periodic-reply filter and the bus-off TX
  disarm behave as before.
- A state event is produced only when the state changes. The first report is a
  baseline: Error active at start is silent, any other first state is reported.
  Unrecognised status bits never produce a state event.
- Loss is explicit: events dropped by the worker queue or evicted from the
  ring are summed in `BusEventSet::dropped` and shown in the Trace toolbar
  ("Bus events lost: N"). Frames are never affected by bus-event loss.
- Display: Chronological mode only, merged by timestamp into the visible
  window (binary merge-path search plus a two-pointer walk, no allocation).
  Ties: a frame is shown before an event with the same tick. They are hidden
  when any filter is active or the sort is neither Sequence nor Time, and in
  Fixed mode (tooltip says so). Per-view toggle, default on. The page bounds
  of the frame window select the events (an event is shown if it lies in the
  page's time span; a page reaching the oldest or newest retained frame also
  shows earlier or later events).
- Not recorded: recording formats (BLF, PCAPNG, spill cache) are unchanged and
  do not contain error events or state changes yet; imported files have none.
- Which adapters report what: Vector (direct XL backend): error frames and
  chip-state transitions. PCAN shim and mock shim (ABI 2, no event payload):
  none (`take_bus_event()` is always `None`; their bus health stays
  `Unknown`). Virtual and imported sources: none. Adding events to the shim
  ABI needs a version bump and is not part of this change.

Verification: fake-driver tests (raw `XLcanRxEvent`/`XLevent` error and chip
events, transition order, repeat suppression, baseline, TX_ERROR direction,
unknown codes, bounded worker queue with drop count, bus-off transmit blocking
unchanged), core ring tests (overflow accounting, tick ordering, versioning),
desktop merge tests (ties, empty windows, every window equals the slice of the
full merge, descending is the exact reverse, toggle, filter/sort hiding, page
bounds) and a render test. Unverified until the bench test
(`first-hardware-test.md` section 2c): that the real driver emits
`XL_CAN_EV_TAG_RX_ERROR` events with these error codes for a bit-rate mismatch
or open bus, and the exact ordering of bursts.
