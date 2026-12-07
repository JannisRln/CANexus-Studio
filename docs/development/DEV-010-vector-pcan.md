# DEV-010 — Vector XL and PEAK PCAN physical CAN capture

Branch ownership: `feat/DEV-010-vector-pcan`. Independent capture increment on
`38c1b3760c0b945c8476c746853e5b358722878e`. DEV-009 and DEV-029 remain open;
this does not bypass their integration gates. No public SDK stabilization.

## Design

Two backends behind one internal abstraction (`Backend` / `Handle` in
`canexus-hardware`); the public API (`Adapter`, `Channel`, `CaptureWorker`,
`TxHandle`) is the same for both:

- **Vector: direct backend, no SDK, no shim.** The Rust crate loads the
  installed driver library `vxlapi64.dll` (64-bit; 32-bit `vxlapi.dll` is out
  of scope) at runtime with `libloading` and calls the XL API directly
  (`Adapter::load_vector_driver`). All struct layouts and constants are
  written in Rust (`src/vector/xl.rs`, mirrored from python-can's bindings,
  see "Vector direct backend" below). No Vector header, `.lib`, MSVC or CMake is
  needed to build or run; a CI-built `canexus-studio.exe` only needs the
  Vector driver installed on the machine.
- **PCAN (and the hardware-free mock): optional native shim** built separately
  with the manufacturer's installed headers and libraries; the Rust host
  dynamically loads an explicitly selected, trusted CANexus shim by absolute
  path, through a fixed C ABI (revision 2) with SDK types confined to C++.

No vendor headers, DLLs or binaries are redistributed. Only the hardware crate
contains Rust unsafe code; the Core's forbid-unsafe policy is unchanged. This
is in-process, not an isolation/security boundary. No Python or IPC in the
receive path.

- Vector XL (direct backend): Windows; XL driver enumeration, init-access permission, Classic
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
  Driver-reported overflow has unknown count; a Vector frame carrying an
  overflow flag is still delivered and the overflow is reported by the next
  poll.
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
- Overflow: an overflow indication arrives on a valid event; the backend
  returns that event and reports the overflow on the next read.
  `XL_CAN_QUEUE_OVERFLOW` (0x100 in `flagsChip`) is UNVERIFIED (python-can does
  not use it): a wrong value would only affect overflow reporting.
  A V4 `TX_OK` with the TE flag is reported as bus health, not as a Tx echo.
  Transmit mode also calls `xlCanSetChannelMode(tx=1)` (TX receipts, V3 and
  V4) and fails the open if it is refused; `xlCanRequestChipState` is sent
  after activation so an already bus-off channel is noticed.
- Timestamps: one clock domain per capture: Classic ports deliver the raw
  event `timeStamp`, FD ports the event timestamp at offset 24 (python-can's
  `timeStamp`, the vendor header's `timeStampSync`); do not compare them across
  Classic and FD captures.
- Listen-only is silent only when init access is granted; in shared mode the
  owner's output mode applies and the backend changes nothing.
- Transmit mode sets normal output mode explicitly (the driver may keep a
  previous silent mode); listen mode sets silent mode explicitly when init
  access is granted.
- PCAN: `Transmit` open returns `status::UNSUPPORTED` (the shim opens listen-only
  and verifies it). CAN_Write/CAN_WriteFD needs listen-only handling, echo
  frame configuration and bus-load limits that cannot be validated here.

### API for the GUI/session layer

```rust
let adapter = unsafe { Adapter::load_vector_driver() }?;   // vxlapi64.dll, Error::DriverNotFound if absent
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

## Vector direct backend (Windows, Vector VN16xx)

Prerequisites on the PC: Windows 10/11 x64 and the Vector driver setup (it
installs `vxlapi64.dll`; if the DLL is missing install the free "XL Driver
Library" from Vector). Nothing else: no SDK, headers, `.lib`, MSVC or CMake.
Building from source needs only Rust 1.100.

How the DLL is found (`Adapter::load_vector_driver`, `locate_vector_dll`):
1. `CANEXUS_VECTOR_DLL`, an absolute path to an existing file (if set it is the
   only candidate; an invalid value is an error, not a fallback);
2. `%SystemRoot%\System32\vxlapi64.dll` (where the driver setup puts it);
3. last resort on Windows: the plain name `vxlapi64.dll` through the standard
   Windows DLL search.

DLL planting consideration: step 3 uses the standard loader order, so a
malicious `vxlapi64.dll` in the application directory or on `PATH` could be
loaded when no trusted copy exists. Steps 1-2 avoid that; pin the file with
`CANEXUS_VECTOR_DLL` where it matters. The working directory is never searched
explicitly. `load_vector_driver` is `unsafe` (the vendor library is trusted).
A missing DLL yields `Error::DriverNotFound`, shown in the desktop as "Vector
driver library vxlapi64.dll not found - install the Vector driver / XL Driver
Library".

ABI source and conventions: struct layouts and constants mirror python-can
4.6.1 (`can/interfaces/vector/xlclass.py`, `xldefine.py`, `xldriver.py`,
`canlib.py`), written as `#[repr(C)]` / `#[repr(C, packed)]` Rust types.
Functions use `extern "system"` (stdcall on 32-bit, the single x64
convention); `XLstatus` is `i16`, `XLaccess` `u64`, `XLportHandle` `i32`,
`c_ulong` is 32 bit (LLP64). `XLchannelConfig` is packed(1) (227 bytes);
`XLdriverConfig` is 14576 bytes (python-can does not pack it; the offsets are
identical because every member is `u32` or the byte-aligned packed array).
Derivations of every size and offset are documented in the `layout` tests of
`src/vector/xl.rs`, which run on Linux and Windows CI (key values: `XLevent`
48, `XLcanRxEvent` 128 with the timestamp at offset 24 and tag data at 32,
`XLcanTxEvent` 88, `XLcanFdConf` 40).

Behaviour (ported from the former shim, independently reviewed): process-wide
driver lease (`xlOpenDriver`/`xlCloseDriver` reference count, held across an
open), discovery filter (CAN-capable via `XL_BUS_ACTIVE_CAP_CAN`,
non-virtual, FD flag from `XL_CHANNEL_FLAG_CANFD_ISO_SUPPORT`), identity
recheck on open, init-access handling, V3 port (16 KiB queue) for Classic and
V4 port (256 KiB) for FD, `xlCanSetChannelBitrate` / `xlCanFdSetConfiguration`
(80 MHz clock required), explicit output mode, `xlCanSetChannelMode(1, 0)` for
TX receipts, `xlCanRequestChipState` after activation, polled receive with
`XL_ERR_QUEUE_IS_EMPTY`, DLC clamping, extended-ID bit 31, EDL/BRS/ESI/RTR/EF/TE
flags, TX echo as Tx direction, bus-off as health and non-blocking transmit
with queue-full outcome.

Testing without hardware: a fake XL function table (plain Rust `extern
"system"` functions over scripted state, injected instead of a loaded
library) drives the whole backend in `src/vector/tests.rs` on every platform:
discovery filtering, open sequences, init-access refusal, stale identity,
Classic/FD/echo/overflow/bus-off receive, transmit events, queue full,
disconnect, lease and close handling.

```powershell
# On Windows with a VN16xx and the Vector driver installed (no SDK):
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

Native shim contract (PCAN/mock path, no SDK, any OS), as run by the CI workflow:

```sh
cmake -S crates/canexus-hardware/native -B build/native-contract -DCX_MOCK=ON
cmake --build build/native-contract --config Release
CANEXUS_TEST_SHIM=$PWD/build/native-contract/libcanexus_mock.so \
  cargo test --locked -p canexus-hardware -- --include-ignored
```

Verified without hardware: struct sizes and offsets (against values derived
from python-can's definitions), the whole Vector backend logic against the fake
driver, the Rust ABI, arming rules, worker/scheduler round trip, shared-mode
and error mapping against the mock shim. Unverified until a VN16xx run: that
the real `vxlapi64.dll` accepts these layouts exactly as python-can's do
(strong prior, not evidence), `XL_CAN_QUEUE_OVERFLOW`, the V4 receive-queue
size (256 KiB requested for FD; may need tuning), whether
`xlCanSetChannelMode` TX acknowledges apply on the used firmware, timestamp
domain (offset-24 timestamp for FD vs raw `timeStamp` for Classic), echo
events, bus-off recovery, behaviour at high load and shared-channel semantics
with CANoe.

## Build and verification

With a compatible vendor SDK (64-bit recommended):

```sh
cmake -S crates/canexus-hardware/native -B build/native -DCX_PCAN=ON
cmake --build build/native --config Release
```

Vector needs no native build (see above). For the PCAN shim set
`PCAN_INCLUDE_DIR`/`PCAN_LIBRARY` to installed SDK paths when necessary.
Install the matching vendor runtime and driver through the vendor installer.
The default Rust workspace does not require either SDK.

```sh
cargo test --locked -p canexus-hardware
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```

No vendor SDK or physical hardware was available while authoring. Do not
mark DEV-010 Done. Before physical acceptance, run the Vector backend
against the installed driver and build the PCAN shim with the actual SDK, exercise discovery and removal on named VN and PCAN models,
connect a controlled test bus with another node generating Classic and FD
traffic (including BRS, RTR and 64 bytes), compare with reference capture,
verify no ACK/TX from the silent (listen-only) adapter, then TX single/cyclic/FD with a second node, queue-full and bus-off behaviour, force overflow, bus-off/disconnect,
close/reopen, independent channel clocks, and benchmark loss and latency.
No blanket Vector Linux claim.

| Requirement | Implementation | Evidence / remaining |
|---|---|---|
| REQ-HAL-001/003/007 | Native discovery, RX, lifecycle, two vendors | Partial; physical validation, PCAN SDK compilation, PCAN TX and SocketCAN pending |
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

Discover hardware through a PCAN/mock shim (replace the library path with the installed trusted shim; use `vector` instead of a path for the Vector driver):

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
