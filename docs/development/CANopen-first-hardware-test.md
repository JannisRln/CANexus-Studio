# First physical CANopen bench test (Vector XL)

In progress, partial REQ-OPEN-001/002/008. This standalone diagnostic
executable is a deliberate first-hardware increment, not a second capture
service or desktop feature. It uses the existing native Vector HAL and the
shared authorized ordinary SDO scheduler from PR #249. It does not depend on
the concurrent desktop adapter-queue change #244: there is no asynchronous
application adapter queue, only one direct driver submission. No new SDK,
driver code, or project settings. Actual hardware qualification remains open.

## Install

Download the **CANexus-CANopen-bench-windows-x64** artifact from the exact
successful **CANopen bench probe** workflow, extract the ZIP, and open
PowerShell in the executable directory. Windows x64 and the installed Vector
XL driver (`vxlapi64.dll`) are required. No Rust, CMake, or vendor SDK is
needed for the artifact. Do not run it concurrently with CANexus Studio,
CANalyzer or other programs using the same port for active SDO. Read the
existing [Vector bench checklist](first-hardware-test.md) for cabling and driver
setup.

## Step 1: receive only

Use an isolated, correctly terminated bench CAN bus, not a vehicle or machine
in operation. A second active controller must provide ACKs; listen-only does
not acknowledge frames. Use the actual bus bitrate, not an assumed default.

```powershell
.\canopen_probe.exe list
.\canopen_probe.exe monitor CHANNEL SERIAL CONTROLLER BITRATE 5 1000
```

Replace all uppercase placeholders with the actual discovery values and known
nominal bitrate. The last two arguments are observation duration in seconds
(1–60) and configured heartbeat timeout in milliseconds (100–10000). Choose a
timeout exceeding the node's documented producer period. The program reports
driver capabilities, received frame count, overflow reports, malformed or
discontinuous evidence, latest controller state/error count, and discovered
node IDs with latest observed heartbeat and EMCY. A successful passive run
with zero nodes is **not** proof of CANopen connectivity. A shared channel
explicitly reports that the requested timing was not applied.

## Step 2: one read-only SDO

Only on a dedicated, authorized bench with a known CANopen device supporting
the default SDO server and known bitrate/Node-ID. Stop all other SDO clients.
No motion or machine control. This explicitly opens receive+transmit (normal
acknowledging mode) but the channel is disarmed throughout preflight. It
requires a fresh Pre-operational or Operational heartbeat, no relevant SDO
traffic or unexpected TX during preflight, a drained receive queue, no
observed overflow/malformed evidence and no reported controller fault.
Unknown controller health is not proof of health: the probe arms only after at
least one controller chip-state report shows error active with no error frame.
The quiet window is not a guarantee that another master cannot start later;
ensure exclusive use.

The probe drives the adapter channel directly on one thread instead of the
`canexus-hardware` capture worker and `TxHandle`. A successful bench run
therefore qualifies this probe's single SDO upload, not the desktop TX path,
which uses the worker's generation-fenced arm/disarm.

```powershell
.\canopen_probe.exe read CHANNEL SERIAL CONTROLLER BITRATE 5 1000 NODE 1000:00 --bench --arm-tx
```

For example, replace NODE with the actual observed Node-ID. Object 1000:00
is device type; optional subsequent separate executions can read identity
1018:01 through 1018:04 if supported. The probe only accepts these four-byte
read-only identity queries, sends at most **one** upload-init frame, and
requires actual matching hardware TX echo plus a correlated size-indicated
four-byte server response. Driver acceptance alone is not confirmation.
Early RX is buffered until echo. The final candidate is withheld until a bounded final driver drain (100 ms) checks for deferred overflow, conflicting traffic and valid heartbeat/health. Successful output includes the original hardware tick/domain/resolution of the TX echo and RX response plus the RX sequence. Abort, segmented response, timeout, foreign
master, stopped/stale node, capture loss or controller error fails the
operation. No retry, NMT, SDO download, store/restore, LSS or arbitrary raw TX.
It disarms and closes on ordinary completion/failure. Driver-accepted frames
cannot be recalled; a driver/OS failure is not proof of no transmission.

## Record test evidence

Record artifact run ID and commit SHA, Windows/driver version, adapter model
and serial/channel, bitrate, node model and known Node-ID/heartbeat period,
passive output, active output/exit status, and a second independent bus trace
showing the request and response. For the negative test, use a known supported
setup with no response (e.g. stop the device before preflight) and verify that
the probe refuses or fails instead of reporting a verified value. Do not
change any real device configuration for the first qualification.

The workstation/driver must be tested by the owner; CI has no VN16xx or ECU.
The artifact build and fake-observation tests do not establish physical
compatibility or actual driver behavior. Desktop live CANopen integration and
cross-protocol arbitration remain separate increments. No requirement
promotion until exact-main integration and hardware evidence.
