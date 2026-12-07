# DEV-010 — Vector XL and PEAK PCAN physical CAN capture

Branch ownership: `feat/DEV-010-vector-pcan`. Independent capture increment on
`38c1b3760c0b945c8476c746853e5b358722878e`. DEV-009 and DEV-029 remain open;
this does not bypass their integration gates. No public SDK stabilization.

## Design

Optional native SDK shims built separately with the manufacturer's installed
headers and libraries; the Rust host dynamically loads an explicitly selected,
trusted CANexus shim by absolute path. No vendor headers, DLLs or binaries
are redistributed. The shim uses a fixed C ABI (revision 1), with SDK-specific
types confined to C++. Only the hardware crate contains Rust unsafe code;
the Core's existing forbid-unsafe policy remains unchanged. This is in-process,
not an isolation/security boundary. No Python or IPC in the receive path.

- Vector XL: Windows; XL driver enumeration, init-access permission, Classic
  and ISO FD timing, silent mode (listen) or normal mode (transmit), raw
  driver nanoseconds. If another application (for example CANoe) owns the
  channel, a listen-only open joins it in shared mode without applying the
  requested timing (`ChannelCaps::shared_without_init`); a transmit open fails
  with `status::NO_INIT_ACCESS`.
- PEAK: Windows/Linux with installed PCAN-Basic API and compatible driver;
  attached channel enumeration, available-channel check, listen-only mode
  before initialization and verified afterwards, Classic and ISO FD,
  driver microseconds including Classic timestamp rollover.
- Both: explicit channel identity recheck, bounded discovery and nonblocking
  single-event polling, typed validated CAN frames, status/overflow separate
  from frame data; deterministic shutdown with explicit close status.
- Construct and poll on the capture worker, supplying a new source and clock
  domain per lifetime. Use `poll_into` to submit to existing CaptureInput.
  The included capture worker retains independent fixed-size driver health,
  drains bounded work per iteration, reports failed session admission and stops
  on fatal status.
  Driver-reported overflow has unknown count; if a frame arrives with a Vector
  overflow flag it is discarded conservatively and not reported as a frame.
- Vector transmission (ABI revision 2): see "Transmission" below. PCAN
  transmission is deliberately not implemented and refused with
  `status::UNSUPPORTED`. No automatic reconnect.
  Clock origin comes from vendor timestamps; synchronization, accuracy and
  hardware-vs-driver implementation must be confirmed on each device.

## Transmission (Vector, ABI revision 2)

Layering: the scheduler (`canexus_core::transmit`, sans-IO) produces
`TxRequest`s; the host passes them to `worker::TxHandle::submit`; the
hardware worker thread (the only thread that touches the driver) executes
them and returns `TxReport`s which the host feeds back through
`TxScheduler::confirm` / `fail`. The UI thread never calls the driver.

Safety (DEV-DEC-016): `CaptureWorker` always starts disarmed, `open` never
arms, nothing arms implicitly or persists. `TxHandle::arm()` is the explicit
per-session act (the UI's per-channel physical confirmation maps to
`TxAuthorization::with_allow_physical`). Arming is re-checked by the worker
before every frame; `disarm()` is always possible and queued frames are then
reported `Disarmed` without being sent. A worker opened with
`OpenMode::ListenOnly` refuses `arm()` (`TxFault::RxOnly`).

- Frames: Classic and FD, standard/extended, RTR (Classic), BRS. ESI is
  refused; FD frames are refused on a Classic-timed channel before the driver.
  Classic ports transmit with `xlCanTransmit`; FD ports with
  `xlCanTransmitEx` (it requires a V4 port, so it is not used for Classic).
- Non-blocking: the driver queue being full is reported as
  `TxFault::QueueFull` (nothing queued, no retry or spin); the host queue is
  bounded (`TX_QUEUE_CAPACITY`), reports are bounded (`TX_REPORT_CAPACITY`,
  drops are counted in `Health::tx_reports_dropped`).
- Meaning of success: `TxReport::result == Ok` means the driver queue
  accepted the frame. The bus-level result is the Tx-direction echo
  (`XL_CAN_EV_TAG_TX_OK` / `XL_CAN_MSG_FLAG_TX_COMPLETED`) that arrives through
  the normal receive path with a hardware timestamp. Confirm the scheduler
  with `TimestampOrigin::Host` and do not synthesize a second Tx event.
- Errors: bus-off is a health report (not a fatal capture fault) and makes
  further transmissions fail with `TxFault::BusOff`; unplugged hardware maps
  to `Disconnected`; other statuses are `Driver(code)`.
- Opening in transmit mode sets NORMAL output at open: from then on the
  controller ACKs other nodes' frames even while the host is disarmed. No
  frame of ours is sent before an explicit arm (DEV-DEC-016); this is a bus
  side effect to know about on a live bus.
- Disarm/re-arm: every arm and disarm bumps a generation counter stored in
  each queued job; the worker re-checks it immediately before the driver call,
  so frames queued before a disarm are reported `Disarmed` and never sent
  after a re-arm. `closed` is checked and set under the queue lock, so every
  submitted job is either refused or reported (also if the worker panics: an
  end guard flushes the queue and marks the worker faulted).
  `CaptureWorker::drop` only requests stop (no join, a hung driver must not
  block the caller); use `stop()` for a joined shutdown.
- Overflow: an overflow indication arrives on a valid event; the shim returns
  that event and reports the overflow on the next read. `XL_CAN_QUEUE_OVERFLOW`
  is UNVERIFIED (python-can does not use it); check against the real header.
  A V4 `TX_OK` with the TE flag is reported as bus health, not as a Tx echo.
  Transmit mode also calls `xlCanSetChannelMode(tx=1)` (TX receipts, V3 and
  V4) and fails the open if it is refused; `xlCanRequestChipState` is sent
  after activation so an already bus-off channel is noticed.
- Timestamps: one clock domain per capture: Classic ports deliver the raw
  event `timeStamp`, FD ports `timeStampSync`; do not compare them across
  Classic and FD captures.
- Listen-only is silent only when init access is granted; in shared mode the
  owner's output mode applies and the shim changes nothing.
- Transmit mode sets normal output mode explicitly (the driver may keep a
  previous silent mode); listen mode sets silent mode explicitly when init
  access is granted.
- PCAN: `Transmit` open returns `status::UNSUPPORTED` (the shim opens listen-only
  and verifies it). CAN_Write/CAN_WriteFD needs listen-only handling, echo
  frame configuration and bus-load limits that cannot be validated here.

### API for the GUI/session layer

```rust
let adapter = unsafe { Adapter::load(&locate_shim(Vendor::Vector).ok_or(..)?) }?;
let devices = adapter.discover()?;                 // Vec<Device>, rediscover before open
let mut worker = CaptureWorker::start(adapter, WorkerConfig {
    device, timing, mode: OpenMode::Transmit /* or ListenOnly */,
    source, channel, domain }, session.input())?;
let tx = worker.tx();          // cloneable TxHandle; hand to the scheduler host
tx.arm()?;                     // explicit, per session; tx.disarm() always works
tx.submit(request.request, request.frame)?;      // Err(Disarmed|QueueFull|RxOnly|..)
for r in tx.take_reports(64) {                   // feed the scheduler
    match r.result { Ok(()) => scheduler.confirm(r.request, now, TimestampOrigin::Host),
                     Err(f) => scheduler.fail(r.request, f.failure()) }
}
let health = worker.health();  // phase, caps, tx_armed, tx_accepted, tx_failed, ...
worker.stop()?;                // closes the channel; joins the thread
```

Open failures arrive asynchronously in `health().fault` (with
`last_driver_status`; `status::describe` renders adapter statuses).

## Windows developer guide (Vector VN16xx)

Prerequisites: Windows 10/11 x64; Vector driver and XL Driver Library runtime
(`vxlapi64.dll`, installed with the Vector Driver Setup) and a VN16xx
connected; Vector XL Driver Library SDK (headers and `vxlapi64.lib`, from
Vector's download area; not redistributed here); Visual Studio 2022 Build
Tools (MSVC x64), CMake >= 3.18, Rust 1.100 (the CI toolchain).

```powershell
# 1. Build the shim (x64 Developer PowerShell). Adjust the SDK path.
$sdk = "C:\Users\Public\Documents\Vector\XL Driver Library 20.30.14\bin"
cmake -S crates/canexus-hardware/native -B build/native -A x64 `
  -DCX_VECTOR=ON -DVECTOR_INCLUDE_DIR="$sdk" -DVECTOR_LIBRARY="$sdk\vxlapi64.lib"
cmake --build build/native --config Release
# -> build\native\Release\canexus_vector.dll
```

The shim imports `vxlapi64.dll` at load time. Because the shim is loaded by
absolute path, `vxlapi64.dll` must be resolvable by the Windows loader: it is
installed by the Vector driver setup (System32), or copy it next to the shim.
If it is missing, `Adapter::load` fails with a load error instead of crashing.
CI only compiles `vector.cpp` against a clearly marked test stub
(`native/test-stub/`, not vendor content); the build against the real header
is the owner's first check.

How Rust finds the shim: `locate_shim(Vendor::Vector)` uses, in order, the
absolute path in `CANEXUS_VECTOR_SHIM`, otherwise `canexus_vector.dll` next to
the running executable. PATH and the working directory are never searched.
`Adapter::load` itself requires an absolute path and is `unsafe` (trusted
library).

```powershell
$env:CANEXUS_VECTOR_SHIM = "$PWD\build\native\Release\canexus_vector.dll"
# Discover (prints channel index, serial number as device-id, controller):
cargo run --locked -p canexus-hardware --example hardware_probe -- vector
# RX smoke (listen-only, silent): channel device-id controller bitrate seconds
cargo run --locked -p canexus-hardware --example hardware_probe -- vector 0 12345 0 500000 10
# TX smoke: opens in normal mode, shows the disarmed refusal, then (only with
# --arm-tx) sends one frame 0x123 DE AD BE EF and prints the Tx echo.
# Use a bench bus with a second node (ACK) and termination, never a vehicle.
cargo run --locked -p canexus-hardware --example hardware_probe -- vector 0 12345 0 500000 5 --tx --arm-tx
```

If CANoe/another tool has the channel open, the RX run still works in shared
mode (the probe prints a note and the bitrate is the other tool's); `--tx`
fails with "no init access": close the other application or use another
channel.

Native contract (no SDK, any OS), as run by the CI workflow:

```sh
cmake -S crates/canexus-hardware/native -B build/native-contract -DCX_MOCK=ON
cmake --build build/native-contract --config Release
CANEXUS_TEST_SHIM=$PWD/build/native-contract/libcanexus_mock.so \
  cargo test --locked -p canexus-hardware -- --include-ignored
```

Verified without hardware: the Rust ABI, arming rules, worker/scheduler
round trip, shared-mode and error mapping against the mock;
`vector.cpp` was only syntax-checked against a hand-written stub, never
compiled against the real `vxlapi.h`. Unverified until a VN16xx run:
real struct/constant names, V4 receive-queue size (256 KiB requested for FD;
may need tuning), whether `xlCanSetChannelMode` TX acknowledges apply on the
used firmware, timestamp domain (`timeStampSync` for FD vs raw `timeStamp`
for Classic), echo events, bus-off recovery, behaviour at high load and
shared-channel semantics with CANoe.

## Build and verification

With a compatible vendor SDK (64-bit recommended):

```sh
cmake -S crates/canexus-hardware/native -B build/native -DCX_PCAN=ON
cmake --build build/native --config Release
```

For Vector on Windows use `-DCX_VECTOR=ON`; set
`VECTOR_INCLUDE_DIR`/`VECTOR_LIBRARY` or
`PCAN_INCLUDE_DIR`/`PCAN_LIBRARY` to installed SDK paths when necessary.
Install the matching vendor runtime and driver through the vendor installer.
The default Rust workspace does not require either SDK.

```sh
cargo test --locked -p canexus-hardware
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```

No vendor SDK or physical hardware was available while authoring. Do not
mark DEV-010 Done. Before physical acceptance, build both shims with
the actual SDKs, exercise discovery and removal on named VN and PCAN models,
connect a controlled test bus with another node generating Classic and FD
traffic (including BRS, RTR and 64 bytes), compare with reference capture,
verify no ACK/TX from the silent (listen-only) adapter, then TX single/cyclic/FD with a second node, queue-full and bus-off behaviour, force overflow, bus-off/disconnect,
close/reopen, independent channel clocks, and benchmark loss and latency.
No blanket Vector Linux claim.

| Requirement | Implementation | Evidence / remaining |
|---|---|---|
| REQ-HAL-001/003/007 | Native discovery, RX, lifecycle, two vendors | Partial; SDK compilation, physical validation, TX and SocketCAN pending |
| REQ-HAL-004/005 | Native status, timing, timestamps, silent mode | Partial; dedicated hardware health snapshot, vendor fault testing pending |
| REQ-HAL-006 / REQ-TX | Listen-only, init permission, explicit close; Vector TX behind per-session arm (DEV-DEC-016) | Partial; hardware acceptance pending; GUI integration pending |
| REQ-HAL-008 | Device identity rechecked, logical channel supplied by caller | Partial; local mapping persistence DEV-029 |
| REQ-CORE-004 / REQ-TIME-001 | Raw clock ticks, domain, direction, typed ID | Partial; decode tests added, physical clock evidence pending |
| REQ-CORE-002/003 | Existing bounded CaptureInput | Partial; dedicated worker and separate health, performance evidence pending |

No shared BACKLOG/STATUS changes while this feature branch is unmerged.

## Hardware-free contract and headless probe

The separate native-contract workflow builds a C++ fixture with no SDK,
loads it through the real Rust ABI, and checks discovery, stale selection,
Classic/FD frames, driver overflow, clock reset, fault latch, and close.
This is ABI evidence, not vendor-driver evidence.

Discover hardware (replace the library path with the installed trusted shim):

```sh
cargo run --locked -p canexus-hardware --example hardware_probe -- /absolute/path/to/shim
```

For a finite Classic receive-only test, append the exact discovered channel,
device ID, controller number, nominal bitrate and seconds to that command.
FD capture is available through the explicit Timing API, not this CLI probe.
No automatic channel selection, TX or physical bus confirmation is implied.

The worker owns the driver on a dedicated thread, checks stop between each
receive operation, publishes counters outside the subscriber queues and
continues after budget rejection. Stop the worker from the session service
before stopping the capture session. A hung in-process vendor driver cannot
be forcibly cancelled; GUI/service wiring and physical latency evidence remain
open. The mock verifies typed publication through the real CaptureSession.
