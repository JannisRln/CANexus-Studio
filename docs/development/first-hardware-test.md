# First hardware test: Vector VN16xx in CANexus Studio

Owner checklist for the first real run (DEV-010 GUI integration). Use a bench
bus with a second node (ACK, termination), never a vehicle. Transmission is
disarmed at every session start and never persisted (DEV-DEC-016).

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
   time); sorting; **Freeze view** / Resume; **Follow**. Time and Cycle columns are
   whole ms (converted from the clock resolution, also for imported files);
   hardware time is the driver clock (arbitrary epoch), not wall clock.
4. Project DBC: open the project (`canexus.toml`) with its DBC; confirm
   decoded signals (Signals panel, Plot) match a reference tool (CANoe/CANalyzer
   on the same bus, or a known generator).
5. Stop, switch to **Receive + Transmit**, Start. Health shows `TX disarmed`.
   If another application owns the channel the start fails with `No init
   access`; close it or use another channel.
6. Send panel: the checkbox reads **Arm TX (real bus)**. Try Send while
   disarmed: refused. Arm: the line turns to `ARMED: frames go to the REAL bus
   via Vector SN ... ch ...`.
7. Single raw frame (row on CAN 1; CAN 2 does not exist on hardware): Send.
   Then a cyclic raw row, Start/Stop; **Stop all**. (With several channels:
   section 2a.)
8. DBC-encoded row: add from the DBC picker, edit a signal, Send/Start.
9. Sequence: run a short sequence (send + wait steps) from the Sequences
   section.
10. Echo check: each sent frame appears as a **Tx** row in Trace with a
    hardware timestamp (the bus echo; the app does not synthesize a second
    one). Confirm the second node saw the frames.
11. **Disarm**: untick **Arm TX (real bus)** (the adapter is disarmed
    immediately; queued frames are not sent) or use **Stop all** to stop jobs
    while staying armed. Health shows `TX disarmed`. Re-arm, then Stop capture:
    the adapter must be disarmed (health after stop) and the next session
    starts disarmed. A bus-off report also disarms with a notice.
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
5. Arm: ONE **Arm TX (real bus)** checkbox arms every Receive + Transmit
   channel; the line lists them. If one channel refuses, none is armed.
   Listen-only channels are never armed.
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

## 3. What to record when something fails

- The full health line (copy from the status bar) and any red/yellow message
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
  behaviour are unverified until this run.
