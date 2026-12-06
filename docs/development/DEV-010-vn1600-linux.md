# DEV-010 — Linux VN1640A and VN1630 interoperability increment

Owner request: support VN1640A and VN1630 on Linux. Independent, stacked on
PR #165, commit 21e5b2f2307437c74985373910c264755de03c00. No changes to
the vendor SDK adapters, shared Core APIs, Cargo dependency graph or shared
status files. DEV-009/029 and TX authorization gates remain open.

## Evidence and distinctions

- User-supplied Vector Linux driver package 26.40.16.0 archive lists base,
  VN1670, VN5650 and hardware-service Debian packages, not VN1640A/VN1630.
  This does not prove that no future or separately supplied driver exists.
- MIT-licensed [jcan reference](https://github.com/ImArjunJ/jcan/blob/6c3a87f1c23b1ddb5b4d4b2acfd2d86f339a5eeb/src/hardware_vector.hpp)
  uses USB VID 1248, PID 1073 for VN1640A, and labels PID 1072 VN1630A.
  The latter mapping conflicts with historical Windows driver metadata (see
  the identity correction below).
  Its README identifies VN1640A as supported and now marks TX debugging done.
  No physical TX evidence was independently reproduced here.
- The original VN1630 appears as PID 1060 in historical Windows driver
  metadata ([reference](https://www.driveridentifier.com/scan/vector-vn1630-driver/download/2042900744/DE4372FE999F4D00AFD6F376D74E70C4/USB%5CVID_1248%26PID_1060)).
  Confirm with a physical descriptor. PID 1072 is not treated as VN1630.
  USB IDs identify candidates only, not operational capabilities.
- The reference performs a main-firmware download and FPGA transfer at
  initialization, using VN1640A-specific blobs. Their independent distribution
  rights and compatibility with other devices are unverified. No firmware
  or vendor binaries are copied or included. Do not reuse VN1640A images on
  either VN1630 model. No bootloader update or flash command is implemented.

## Implemented

- Read-only sysfs discovery, explicit model separation, USB location and
  optional serial/version descriptors. No device claim or driver changes.
- Linux runtime-loaded libusb diagnostic: exact selected bus/address,
  VID/PID/revision and optional serial recheck; refuse kernel-owned interface,
  claim interface 0 without reset or detach; one bounded boot-info command,
  strict response envelope checks, release and close. Only enabled for PID
  1073. Requires explicit bench-only invocation. Response is preserved raw.
- Fixed-size incremental USB event parser for the reference VN1640A RX wire
  layout, including fragmented headers/payloads, multiple records per transfer,
  Classic/FD DLC, RTR, BRS, ID validation, unknown event classification, raw
  event callback, malformed stream fencing. No per-event allocations.
- ESI and hardware clock layout are not established in the reference. The
  candidate frame retains raw control/identifier; FD normalization requires
  explicit ESI evidence. No hardware timestamps or fabricated synchronization.
- The decoder is not yet attached to a live CaptureWorker. There is no live
  bus activation, firmware loading, data-endpoint read or transmission in
  this increment. Hardware remains unavailable, not a virtual substitute.

## Bench procedure

On Linux, build the existing workspace and list USB descriptors:

```sh
cargo run --locked -p canexus-hardware --example vn1600_probe
```

Discovery needs no access to the USB data endpoint. Confirm the printed
model, PID, serial, bus and address. On an isolated VN1640A bench only,
with no active measurement or competing driver, select the locally installed
libusb library and capture the boot response to a new file:

```sh
cargo run --locked -p canexus-hardware --example vn1600_probe -- \
  --bench-boot-info /usr/lib/x86_64-linux-gnu/libusb-1.0.so.0 \
  1 7 boot-info.bin
```

Replace the example bus/address with the actual discovery result. USB access
may require a narrowly scoped local udev policy. No automated privilege
escalation, kernel unbinding or permissions changes are provided.
This command is not validated on physical hardware and must not be run on a
production bus. Original VN1630 and VN1630A are rejected before USB access.

For each model obtain device descriptors, hardware/firmware revisions,
and a reference Windows driver trace from power-on through initialization,
silent capture, controlled Classic/FD (where supported), and shutdown.
Record USB endpoints, command and response sizes/status, channel mapping,
time counter semantics, ESI and error/loss reports. Do not capture unrelated
devices or vehicle traffic. Preserve trace provenance and keep vendor
firmware out of the source tree. Add sanitized protocol fixtures only.

## Requirement traceability

| Requirement | Increment | Status |
|---|---|---|
| REQ-HAL-001/007 | model-aware discovery, raw boot-info diagnostic, wire decoder | Partial; live channel lifecycle and RX/TX not implemented |
| REQ-HAL-004/006 | bounded USB timeouts, exclusive claim, release, fail-closed malformed input | Partial; real driver error/loss and shutdown evidence missing |
| REQ-HAL-005 / REQ-TIME-001 | raw control and original event bytes, no guessed timestamps/ESI | Partial; clock and hardware capability evidence missing |
| REQ-HAL-008 | transient bus/address plus serial/version recheck | Partial; portable mapping integration open |
| REQ-CORE-004 | typed ID and validated wire payload | Partial; no actual CaptureSession publication yet |

## Verification

Run cargo fmt, locked Clippy, workspace build/test, and targeted
`cargo test --locked -p canexus-hardware --test vn1600`. No local Rust toolchain
available at authoring time. Synthetic records are not real capture fixtures;
the boot-info probe has not been executed against either physical device.
DEV-010 remains incomplete, with native vendor SDK builds and real hardware
acceptance still required.

## Additional verification tooling

`vn1600_decode` reads a file containing only concatenated raw event-endpoint
payloads in transfer order. It does not accept a PCAP/PCAPNG container directly,
does not assign timestamps or ESI, and stops on a malformed or truncated
stream. It prints raw control fields and distinguishes non-RX events:

```sh
cargo run --locked -p canexus-hardware --example vn1600_decode -- event-stream.bin
```

The existing native contract CI now additionally checks formatting, hardware
crate Clippy, tests, and a Linux-only fake libusb shared library. The latter
exercises the actual runtime ABI with identity changes, busy interface, wrong
serial, partial request, wrong response command, error status, release
failure, and transfer timeout. Every scenario checks that all fake resources
were released and no USB command was sent on failed identity or busy checks.
This is not evidence that the proprietary firmware accepts the command.

## Experimental VN1640A bench implementation (next increment)

The separate `bench` module implements model-bound local firmware selection,
972-byte image chunks with explicit offsets/final markers, command-response
validation, startup-event wait, required clock read, explicit Classic timing,
silent-output request, activation and best-effort deactivation. Firmware
bytes are supplied by the operator and are not distributed. Matching serial
and bcdDevice is a guard, not proof of image authenticity. No automatic reset,
driver detach, bootloader update or CAN TX. Original VN1630/VN1630A still
reject active access; no shared firmware assumption.

The real Linux libusb transport uses bounded synchronous command and data
transfers on the service thread. Partial data on USB timeouts is passed to the
fragment decoder. The candidate Classic RX path submits directly into
CaptureInput with explicit **host** monotonic timestamps and source-local
sequence. FD records with unknown ESI, nonselected channels, and other events
are separately counted. Hardware error/loss/timestamp semantics are still
unverified. Do not claim losslessness or electrical silence. The startup
event is treated only as a readiness hint. The protocol is strict and may
reject real response layouts until verified against reference traces.
The caller must inspect both capture and deactivation outcomes; release
failure is separately returned by the USB wrapper. No automatic reconnect.

The `vn1640a_bench` example is an explicit isolated-bench-only executable
requiring the libusb path, exact USB location, serial, revision, local main
and FPGA images and explicit timing. It captures for five seconds after
activation and prints frames from a real CaptureSession subscriber plus
the final health outcome. Run it without arguments to see its required
parameters; do not invoke the physical operation without validating the
image provenance, channel mapping and isolation of the bus. The normal
application does not enable this path.

Tests include exact image chunk/padding checks, command ordering, invalid
model/image/identity/timing, clock failure, firmware rejection, cancellation,
activation/cleanup failures, and live CaptureSession publication through a
synthetic transport. A second Linux fake libusb mode exercises the actual
runtime ABI, partial timeout bytes, disconnect and ambiguous activation
failure. It cannot reach physical USB. The source protocol still needs
comparison against actual captures; VN1630 firmware and channel protocol
remain a separate evidence requirement.

## Offline transmit preparation

`vn1600::tx` implements a fixed-capacity candidate TX packet from the pinned
jcan reference, including standard/extended identifiers, Classic RTR,
all FD DLC lengths, BRS and alignment. ESI TX is refused. The scheduler
preparation function checks the local channel mapping and both levels of
explicit physical authorization. It performs no USB I/O and cannot confirm
a bus transmission. The reference TX handle contains only the channel;
the fields needed to correlate an asynchronous bus confirmation with an
individual pending request and interpret flow control still need traces.
The active physical path stays receive-only. No scheduler or core API
changes are made.

## USBPcap evidence collection (both device models)

The read-only `scripts/vn1600_usb_trace.py` accepts classic PCAP or PCAPNG
with USBPcap link type 249. Select the exact capture section/interface and
USB bus/address from Wireshark. It emits JSONL bulk-transfer metadata
(packet index, IRP, endpoint, direction/stage, USB completion status, lengths
and candidate VN1640A command IDs/status where the envelope matches).
It never prints payload or copies firmware by default. USB OUT submission
and IN completion are distinct; a command submission is not proof of success.
For VN1630, candidate IDs are only comparison hints, not protocol validation.

```sh
python scripts/vn1600_usb_trace.py reference.pcapng --bus 1 --address 7 > usb-metadata.jsonl
python scripts/vn1600_usb_trace.py reference.pcapng --bus 1 --address 7 --event-endpoint 0x85 --events event-stream.bin > usb-metadata.jsonl
cargo run --locked -p canexus-hardware --example vn1600_decode -- event-stream.bin
```

Choose the actual IN endpoint from metadata; 0x85 is the VN1640A reference,
not an assertion about the VN1630. Use a single device on an isolated bench
with known test frames, preserve the original capture privately, and only
share sanitized metadata/fixtures. A capture must start at a known event
boundary. USB address reuse after reconnect must be separated into captures.
The extractor rejects failed/truncated selected IN completions, unsupported
packet blocks and malformed container lengths; it does not reconstruct
missing bytes or guess record alignment. The tool does not authenticate
device identity, validate timestamps or infer TX acknowledgements.

## Native asynchronous USB transport

The optional bench executable now accepts `nusb` in place of its libusb
library path. The Linux-only nusb 0.2.7 dependency provides safe ownership
of USB endpoints and kernel transfer buffers. Discovery and direct serial
recheck precede the device-specific protocol. Four reusable 16 KiB bulk-IN
requests (64 KiB payload buffers) are queued before channel activation.
Completion order follows nusb's endpoint contract; waiting for a completion
for 50 ms does not cancel the underlying request. Completed buffers are
resubmitted before the decoder processes the copied bytes. No additional
per-event heap allocation is introduced. Command endpoints use finite
waits and strict responses; ambiguous command transfers poison that stream
instead of permitting stale replies to match later commands.

Stop/deactivation requests are attempted before bounded RX cancellation
and drain. Any remaining completions, discarded bytes and failed/unreaped
requests are reported explicitly. nusb retains ownership during deferred
cancellation; an interface-release error is reported alongside the outcome.
The existing synchronous libusb backend remains available and unchanged
at the physical protocol level. Native asynchronous USB is compiled in
Linux CI and its queue policy is exercised through deterministic fake
completions; actual hardware throughput, cancellation timing and DMA use
remain unmeasured. The normal application still does not activate the
experimental device.

## USB identity correction (additional research)

Historical Windows driver listings distinguish original VN1630 PID 1060
from VN1630A PIDs 1061 and 1062:
[VN1630](https://www.drivermax.com/download/VN1630-Vector-Informatik-GmbH-Vector-Hardware-USB-VID-1248-PID-1060-2567866-1-driver-versions.htm),
[VN1630A 1061](https://www.drivermax.com/download/VN1630A-Vector-Informatik-GmbH-USB-VID-1248-PID-1061-2567867-1-driver-versions.htm),
[VN1630A 1062](https://www.drivermax.com/VN1630A-Vector-Informatik-GmbH-USB-VID-1248-PID-1062-22_14_10_0-2022-07-27-4528618-driver.htm).
A [VN1640A listing](https://www.drivermax.com/download/VN1640A-Vector-Informatik-GmbH-2567869-1-models.htm)
labels 1072 VN1640A, in conflict with jcan. Discovery now explicitly reports
1072 as ambiguous and 1061/1062 as VN1630A candidates. None of these
discovery-only identities are authorized to send protocol commands or
receive firmware. Only 1073 is enabled in the experimental bench protocol;
even that still needs direct hardware/revision evidence. Do not fetch
or run binaries from unofficial driver listings.

If command transport becomes ambiguous during activation, the nusb path
will only permit the exact deactivation OUT command (and only if the
previous OUT transfer has been reaped). Its result is explicitly
`UnconfirmedDeactivation`; stale replies are never used as confirmation.
This is best-effort cleanup, not a claim that the hardware is inactive.

## Multi-channel Classic capture

`bench::run_multi`, `native_usb::run_multi_bench` and
`usb::run_multi_bench` accept one to four explicit physical/logical mappings,
each with its own Classic timing. Firmware is loaded once per device and
all timings are checked against the measured clock before channel configuration.
No duplicate mapping is allowed; configuration remains silent-mode only.
One ordered RX stream supplies a shared source sequence and host clock
domain. Per-channel counters distinguish delivered/rejected frames,
unverified FD and reference RX/TX/statistics/error-counter event tags.
Those tags are not interpreted as bus-off, exact loss counts or TX confirmation.
On partial activation failure, stop or disconnect, every attempted
channel is deactivated in reverse order and each failure is retained.
A device with failed cleanup is not presumed inactive. The single-channel
API remains as a compatibility wrapper. Multi-channel operation is still
experimental and needs physical verification including piggyback capabilities.

The bench executable keeps its original first-channel arguments (logical
channel 1); append up to three
`--channel <physical> <logical> <bitrate> <brp> <tseg1> <tseg2> <sjw>`
groups for additional mappings. Use only physically isolated CAN channels
with known transceivers and correct measured timing. Startup readiness
requires a complete parsed event boundary; partial startup events are
not silently discarded. Any valid complete event is still only a
readiness hint, not proof of transceiver capabilities.

For the FD data-phase investigation, the USBPcap analyzer now accepts
`--timing-words`. It exports the words of exactly 104-byte candidate
0x30010 OUT submissions, identifies only the known nominal fields and
leaves other offsets unlabeled. It never exports firmware chunks. Capture
separate original-driver runs for Classic 500 kbit/s, FD 500 kbit/s /
2 Mbit/s, and FD 500 kbit/s / 4 Mbit/s, with all other timing settings
held constant where possible; compare the exported offset/value pairs.
Repeat with one varied data SJW or sample-point setting at a time.
Compare matching successful driver responses, not just USB OUT submissions.
Review metadata before sharing; synthetic parser tests are not proof of
the real FD configuration. Do not write inferred words to physical hardware
until the layout and bounds have been independently established.
