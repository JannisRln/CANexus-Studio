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

- Vector XL: Windows; XL driver enumeration, exclusive init permission, Classic
  and ISO FD timing, silent mode, raw driver nanoseconds.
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
- No physical TX API is exposed: DEV-017/012 permission/scheduler integration
  and hardware safety acceptance remain pending. No automatic reconnect.
  Clock origin comes from vendor timestamps; synchronization, accuracy and
  hardware-vs-driver implementation must be confirmed on each device.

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

No local Rust toolchain, vendor SDK or physical hardware available in the
authoring environment. CI and native SDK compilation are not yet verified.
Do not mark DEV-010 Done. Before physical acceptance, build both shims with
the actual SDKs, exercise discovery and removal on named VN and PCAN models,
connect a controlled test bus with another node generating Classic and FD
traffic (including BRS, RTR and 64 bytes), compare with reference capture,
verify no ACK/TX from the silent adapter, force overflow, bus-off/disconnect,
close/reopen, independent channel clocks, and benchmark loss and latency.
No blanket Vector Linux claim.

| Requirement | Implementation | Evidence / remaining |
|---|---|---|
| REQ-HAL-001/003/007 | Native discovery, RX, lifecycle, two vendors | Partial; SDK compilation, physical validation, TX and SocketCAN pending |
| REQ-HAL-004/005 | Native status, timing, timestamps, silent mode | Partial; dedicated hardware health snapshot, vendor fault testing pending |
| REQ-HAL-006 | Listen-only, init permission, explicit close | Partial; hardware TX authorization remains absent |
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
