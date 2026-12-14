# First hardware test: Vector VN16xx in CANexus Studio

Owner checklist for the first real run (DEV-010 GUI integration). Use a bench
bus with a second node (ACK, termination), never a vehicle. TX readiness is
established only after a successful transmit-capable measurement start and
never persisted (DEV-DEC-027). Readiness alone sends no frames.

## 1. Install and start (Windows x64, no SDK, MSVC or CMake)

Prerequisite on the PC: the **Vector driver setup**, which provides
`vxlapi64.dll`. If the DLL is not present, install the free "XL Driver
Library" from Vector, or set `CANEXUS_VECTOR_DLL` to the absolute path of
`vxlapi64.dll`. CANexus Studio loads the DLL at runtime and bundles nothing
from Vector.

1. GitHub -> Actions -> **Virtual desktop app** -> the latest successful run on
   `main` (after the direct-backend PR is merged) -> Artifacts ->
   **CANexus-Studio-windows-latest**. Download and unzip it.
2. Run the `*-setup.exe` (per-user install).
3. Start **CANexus Studio**.

Sanity check without the GUI is only available from a source checkout (needs
Rust 1.100): `cargo run --locked -p canexus-hardware --example hardware_probe
-- vector` (prints channels).

## 2. Test steps

1. Source selector (toolbar): choose **Vector (XL)**. Discovery runs on a
   worker thread. Expected: channel list with `SN <serial> / HW channel <n> /
   CAN FD capable|Classic only`. If the driver library is missing the panel
   says "Vector driver library vxlapi64.dll not found - install the Vector
   driver / XL Driver Library"; Start stays disabled.
2. Listen-only RX: pick the channel, bitrate (Classic 125k/250k/500k/1M, or
   CAN FD nominal + data with sample points), mode **Listen-only**, Start.
   Check the health line: `running (Listen-only) | RX n | driver overflow
   reports 0 | bus status events ...`. Rows must appear in Trace.
3. Trace: switch chronological and fixed mode; column filters (ID, channel,
   time, Dir, DLC, Name contains); sorting; **Freeze view** / Resume; **Follow**.
   Time is in seconds since the first frame of the capture (one origin per clock,
   shared by all views and never moved by paging), with the precision of the
   source clock (3 decimals for ms sources, up to 6 for ns hardware ticks; the
   Inspector shows the full precision and the clock provenance). A `~` prefix
   marks a frame whose clock has no known first frame or is discontinuous. The
   time filter takes whole milliseconds since the first frame (time filters
   saved by older versions are dropped on load). The
   **Columns** panel selects the time mode (relative, absolute wall clock,
   delta to the previous row) and Hex/Dec for ID and data. Absolute shows the
   date and time (`2026-12-07 14:03:21.123456`, precision of the source clock)
   in the host's local zone; the **UTC** checkbox next to the mode switches that
   view to UTC. For a live capture the mapping is the host clock read when the
   first frame of each clock was received, so the absolute value can be off by
   driver and queue latency (typically milliseconds, not bounded); differences between frames
   keep the source precision. Hardware time itself stays the driver clock
   (arbitrary epoch); Vector `timeStampSync` only flags hardware-synchronised
   timestamps and is not a wall-clock source, so it is not used. The cell
   tooltip and the Inspector name the mapping and its uncertainty. Check on
   hardware: Absolute of the first row is within a few hundred ms of the PC
   clock at start, later rows advance with the Relative column. Replays and
   imports use the file's own start time (BLF header, MDF4 start, ASC `date`
   line which has no zone and is shown as written, PCAPNG packet time); a file
   without one shows `n/a` with an explanation. The Time filter and copy/export
   are unchanged (relative time filter; copy uses what the view shows). Optional columns (hidden by default; enable
   them under **Columns**): Delta (to the previous
   frame with the same ID on the same channel, chronological only), Dir, Name
   (DBC message), DLC, Length (only where it differs from DLC), Flags
   (FD/BRS/ESI/RTR). Cycle stays whole ms. The Delta column restarts at page
   boundaries: `—` means no previous occurrence in the displayed page. The
   Delta time mode follows display order, so it is negative when a view sorted
   descending shows a later frame first.
4. Project DBC: open the project (`canexus.toml`) with its DBC; confirm
   decoded signals (Signals panel, Plot) match a reference tool (CANoe/CANalyzer
   on the same bus, or a known generator).
5. Stop, switch to **Receive + Transmit**, Start. Health shows `TX ready`.
   If another application owns the channel the start fails with `No init
   access`; close it or use another channel.
6. Send panel: there is no separate Arm TX checkbox. With no configured
   automatic start jobs or triggers, verify on the second node that starting
   the measurement alone sends nothing. Send is available once TX is ready.
7. Single raw frame (row on CAN 1; CAN 2 does not exist on hardware): Send.
   Then a cyclic raw row, Start/Stop; **Stop all**. (With several channels:
   section 2a.)
8. DBC-encoded row: add from the DBC picker, edit a signal, Send/Start.
9. Sequence: run a short sequence (send + wait steps) from the Sequences
   section.
10. Echo check: each sent frame appears as a **Tx** row in Trace with a
    hardware timestamp (the bus echo; the app does not synthesize a second
    one). Confirm the second node saw the frames.
11. **Stop all**: cancel running and queued transmit jobs. Verify traffic
    stops and a new explicit Send works without restarting the healthy
    measurement. Stop capture: TX readiness must end and no old jobs may
    restart in the next session. A bus-off report also revokes readiness;
    resolve the fault and start a new measurement before sending again.
12. Optional: unplug the cable (bus status events grow), unplug the device
    (capture stops with a fault message; TX is disarmed).

## 2a. Multi-channel steps (VN16xx, 2 to 4 CAN channels)

1. Discover lists every channel. Tick each channel to capture. Per channel
   choose the **Desktop channel** (CAN 1, CAN 2, ...; must be unique, the
   panel marks duplicates and Start stays disabled), Classic/FD bitrate and
   **Listen-only** or **Receive + Transmit**. "Apply the first selected
   channel's bitrate and mode to all selected" copies the settings.
2. Start is all-or-nothing: channels open one after the other. If one fails
   (for example `No init access` on CAN 2) the already opened ones are closed
   again, nothing is captured and the error names the failed desktop channel,
   device and reason.
3. The status area shows one health line per channel: `CAN n Vector SN .. ch ..:
   running (mode) | RX | driver overflow reports | bus status events (BUS-OFF)
   | TX ... accepted/failed/queue-full`.
4. Cross-connect two channels (or each to a second node). Trace shows frames
   with the desktop channel of the receiving hardware channel (`CAN 1`,
   `CAN 2`, ...); DBC channel scoping, Plot, recording and the disk history use
   the same channel ids (the recording has one interface per channel).
5. After successful measurement start, every Receive + Transmit channel is
   ready; if one channel refuses readiness, none is ready. Listen-only
   channels are never ready for transmission.
6. Send rows, sequences (inline-frame channel combo lists only the assigned
   channels) and triggers go to the hardware channel of their CAN n. A row on
   a listen-only or unassigned channel fails with its own reason ("CAN 2 ... is
   listen-only", "CAN 5 is not assigned to a hardware channel"); a sequence
   with such a step is refused before it sends anything.
7. Send on CAN 1 and see the frame arrive as Rx on CAN 2 (and the Tx echo on
   CAN 1), then the reverse.
8. A fault, disconnect or bus-off on ANY channel disarms ALL channels (a
   fault also ends the capture with an error naming the channel).
9. Cross-channel order: frames of all channels reach Trace in hardware
   timestamp order (one adapter, one clock). The merge waits at most 8 ms for
   a quiet channel, so a busy channel is delayed by at most that long when the
   other channels are silent. A frame of a channel that was silent for more
   than 8 ms can, in rare cases, appear after newer frames of another channel
   (inversion bounded by 8 ms); nothing is dropped by the merge. The sequence
   column is the merged arrival order, not a per-channel vendor sequence.
10. Stop pressed while channels are still opening is a normal stop (no error).
11. Mixed adapters are refused at selection ("Select channels of one adapter").

## 2b. Bus Statistics panel (REQ-CAN-013)

Open it from the layout buttons (**Show Bus Statistics**) or the command
palette (Ctrl+K, "Show Bus Statistics"). It is part of the default layout
(tab group with Inspector/Send); an older saved layout does not contain it
until you open it. One row per desktop channel, refreshed about twice a second.

1. Start a capture with 1 to N channels. Expected: a row per channel that
   delivered a frame (hardware channels are listed from the start), `RX rate`
   and `TX rate` in fps (TX = bus echoes), running `RX frames` / `TX frames`
   totals. Compare the RX rate with the known cycle times of the second node
   (e.g. 100 frames at 10 ms -> about 100 fps) and with CANoe/CANalyzer's
   statistics window on the same bus if available.
2. **Bus load (est.)**: with a known bit rate it shows a percentage. Check it
   against a reference tool: expect agreement within a few percent on
   typical traffic, not exact (bit stuffing is estimated; differences of
   several percent of the load value are plausible; a single 0.5 s window can
   be bursty, judge the average over several windows; see
   `docs/development/REQ-CAN-013-bus-statistics.md`). It shows an em dash for
   a channel opened **Listen-only in shared mode** (another application owns
   the bit rate) and for virtual sources.
3. **Bus state** shows `Error active (TEC 0, REC 0)` on a healthy bus. Expect
   `not reported` only if the driver never delivered a chip-state report
   (should not happen: the app requests it at open and every 500 ms). A
   report without error bits (`busStatus` 0) is shown as Error active.
4. **Error frames / bus state fault injection** (bench only): disconnect the
   second node or the termination while transmitting (Receive + Transmit):
   TEC should climb, state moves Error active -> Error warning -> Error
   passive, and may reach Bus-off (the app then disarms TX with a notice).
   Reconnect: counters decay/recover. Error frames counts increase when
   corrupted frames are seen. Record the observed states and counters.
5. **Driver overflows** counts driver receive-queue overflow reports; it must
   stay 0 at normal load. The footer shows capture loss (upstream, rejected,
   evicted from history) of the whole session.
6. Stop: totals of the last session stay, rates read 0.0 fps. Start again: all
   counters begin at zero.
7. Virtual source: rates only; bus load, error frames, bus state and driver
   overflows show an em dash.
8. **Message timing (DEV-032, optional)**: load a DBC whose messages declare
   `GenMsgCycleTime` (project DBC or Signal Explorer). The **Message timing**
   section lists every cycle-time message per channel with received count,
   mean/min/max period, jitter and mean deviation from the DBC cycle time,
   measured on the adapter timestamps. Choose **Timeout** 1.5x/2x/3x cycle
   time; unplugging the sending node turns its rows to `Timeout` once other
   traffic on the same channel continues (a completely silent channel keeps
   the last state). Compare a known ECU cycle (for example 10 ms) with the
   mean period and record jitter. **Copy table** copies all matching rows as
   tab-separated text for the report. Messages of a DBC that applies to all
   channels are listed per channel; those a channel does not carry stay
   `Not seen`. Capture loss restarts the periods and is shown as a warning.

## 2c. Bus errors and state changes in the Trace (REQ-TRACE-019)

Chronological Trace rows in italics, coloured, with "Bus" in the first column,
show CAN error frames and controller state changes next to the frames
(`Error frame (Stuff error)`, `State: Error passive (TEC 128, REC 0)`). They
use the adapter's hardware timestamp and are merged into the visible rows by
time. Vector only; PCAN and the mock shim report none.

1. Healthy bus: no bus rows appear (a first "Error active" report is only a
   baseline, not a transition). The **Bus events** toggle in the Trace toolbar
   is on.
2. **Provoke error frames by a bit-rate mismatch**: with a second node running
   at 500 kbit/s, open the channel at another rate (e.g. 250 kbit/s) as the
   only init-access application. Expect `Error frame (...)` rows (typically
   Bit/Form/Stuff/CRC errors) at the time the node transmits, the Bus
   Statistics `Error frames` counter rising together, and
   `State: Error warning` and/or `Error passive` (with TEC/REC). A listening
   channel's receive counter rarely reaches bus-off, so **Bus-off is not a
   pass criterion**: pass = error-frame rows appear with plausible classes
   and at least one state transition is shown or the counters move; Bus-off
   (which also disarms TX) only appears when the node transmits. Alternatively remove the termination or the second node
   while transmitting (Receive + Transmit): ACK errors and the same state
   progression. Restore the setup: expect `State: Error active (TEC .., REC ..)`.
3. Click a bus row: the Inspector shows the class, TEC/REC, channel,
   direction and timestamp. Compare error classes and the state order with
   CANoe/CANalyzer on the same bus; record any class the app labels
   `Unknown error code N` (the Vector code table is taken from python-can and
   is unverified against hardware).
4. Toggle **Bus events** off: only frames remain, the filter/sort state is
   untouched. Switch to **Fixed**: the toggle is disabled and its tooltip says
   bus events are shown in Chronological mode only. Setting any filter or
   sorting by another column than Sequence/Time also hides them (they have no
   ID or payload).
5. Error storm: with the mismatch left running for minutes the toolbar shows
   `Bus events lost: N` once the bounded queues overflow (frames are not
   affected). Record whether it appears and how fast the UI stays.
6. Bus events are **not recorded**: a BLF/PCAPNG recording of the same session
   contains the frames only.

## 2e. Trace export, copy and search (REQ-TRACE-012/013/017)

Try these on a stopped capture and again while capturing. None of them changes
capture or recording.

1. **Export...** (last item of the Trace toolbar) opens a dialog: format ASC, BLF
   or CSV; scope **Displayed rows** (the filtered rows of the loaded page),
   **All retained history** (RAM plus any disk history; enabled only after Stop,
   because while capturing the capture worker owns the RAM history) or
   **Selected rows**; an absolute output path. The export runs on a worker with a
   progress bar and **Cancel export**. Frames are written in capture order with
   their original timestamps and channels; bus-error and state events are not
   part of these formats. The file is written as a hidden `.<name>.canexus-part`
   file and renamed on success; cancel or failure removes it, so no partial file
   appears under the chosen name. Evicted history and disk gaps are named in the
   result message and, for ASC, as `//` comment lines at the end of the file.
   A destination inside an ECU project (a `canexus.toml` in the folder or an
   ancestor) is refused until you tick the explicit override; an existing file
   is replaced only with **Replace existing file**. Re-open the files in
   CANalyzer/BusMaster or the CANexus import to compare ids, payloads, times.
2. **Selection**: click a row, Ctrl+click toggles, Shift+click selects a range
   (kept per view; cleared when the mode changes). **Ctrl+C** copies the
   selected rows as tab-separated text of the visible columns (no header).
   Right-click adds **Copy displayed rows (TSV)** (the filtered page, at most
   1000 rows; a notice says when the limit cut it), **Copy selected rows (TSV)**,
   **Clear selection**, **Find in loaded rows** and **Export...** after the
   existing items.
3. **Search**: Ctrl+F opens the bar (Text: case-insensitive over the visible
   columns; Hex: contiguous payload bytes, `??` wildcard). F3 / Shift+F3 or
   the Next/Previous buttons step with wrap-around; the label shows `k of n
   matches in loaded rows`, the match is highlighted and scrolled into view.
   It searches the rows of the loaded page only, not the disk history.
   Stepping to a match pauses Follow of that view.

Keyboard order: the search bar exists only after Ctrl+F and sits between the
column headers and the rows; **Export...** is the last toolbar item, so Tab
reaches the filter fields one stop later than before.
## 2d. Decoded DBC signals in the Trace (REQ-TRACE-014/056)

Load a DBC in the Signals panel (enabled slot, channel scope and priority
decide the match, exactly as for the Trace Name column).

- Select a frame: the Inspector lists the DBC message, its origin (file, slot,
  scope) and each active signal as `name = value unit` with raw value and
  value-table text. Multiplexed messages show only the active signals. A
  payload shorter than a signal needs marks that signal "unavailable"; a frame
  without a DBC match says so.
- A new Trace shows a disclosure triangle directly on every frame that has a
  matching DBC message, without opening Columns or changing a setting. Rows
  start collapsed. Expanding inserts fixed-height child lines; only visible
  expanded frames are decoded. At most
  64 frames stay expanded per view (the oldest collapses) and a new capture or
  source switch collapses all of them. Frames with more than 64 active signals
  show "+N more signals" (the Inspector lists up to 512).
- Verify a frame without a DBC match has no interactive disclosure, and that
  bus-event cells and headers align. Expand and collapse by pointer and
  keyboard in both Trace modes; two Trace instances must retain independent
  expansion. Check Jump to Live, live updates and replay without the Inspector.

## 3. What to record when something fails

- A screenshot of the Bus Statistics panel, the full health line (copy from the status bar) and any red/yellow message
  (Send panel notice, capture error).
- Where available (source checkout): `hardware_probe -- vector` output
  (discovery), and for RX/TX smoke:
  `hardware_probe -- vector <ch> <serial> <ctrl> <bitrate> 10 [--tx --arm-tx]`.
- Vector driver/library version, VN model + firmware, Windows version, whether
  CANoe/other tools were running, bitrate settings, Classic vs FD.
- Expected vs observed (frame IDs, counts, timestamps), screenshots of the
  Trace and Send panel.

## 4. Known limits of this first test

- Classic CAN passes only the bitrate (driver default sample point); FD
  computes explicit segments for the 80 MHz controller clock.
- Up to eight channels of ONE adapter per session (see section 2a); each
  appears as its own desktop channel. Channels of different adapters are
  refused (their clocks are not synchronized). The setup is not persisted.
- Recording and the temporary disk history anchor their wall clock at the
  first received frame (approximate).
- The fake-driver and mock tests prove the host and backend logic only; the
  real driver's acceptance of the struct layouts, timestamps and bus-off
  behaviour are unverified until this run. The same holds for chip-state
  event layout/semantics (TEC/REC, bus state) and the periodic chip-state
  request.
