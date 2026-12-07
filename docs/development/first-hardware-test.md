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
   Then a cyclic raw row, Start/Stop; **Stop all**.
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
- One hardware channel per session; it appears as desktop channel CAN 1.
- Recording and the temporary disk history anchor their wall clock at the
  first received frame (approximate).
- The fake-driver and mock tests prove the host and backend logic only; the
  real driver's acceptance of the struct layouts, timestamps and bus-off
  behaviour are unverified until this run.
