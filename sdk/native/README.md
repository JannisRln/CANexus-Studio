# Experimental external native SDK (ABI 1 / 2)

This is an independently buildable developer preview of the existing
`canexus-plugin-native` contract, not a stable release. It does not depend on
the CANexus Cargo workspace or GUI toolkit. Python 3, CMake 3.20+ and a native
C11 compiler are required. On Windows use a native Visual Studio toolchain.
Build on the target architecture (cross-compilation is not supported by this
example packaging tool).

    python build.py protocol out/org.canexus.sdk.protocol
    python build.py panel out/org.canexus.sdk.panel
    python build.py trace-view out/org.canexus.sdk.trace-view
    python build.py trace-observer out/org.canexus.sdk.trace-observer
    python build.py format out/org.canexus.sdk.format
    python -m unittest discover -s tests -v

Each directory contains schema-2 plugin.json plus one target-specific DLL/SO
with exact byte length and lowercase SHA-256. Do not edit the manifest after
building: the binary descriptor must match its metadata. Artifact hashes are
not part of the descriptor. Use the main CLI's read-only preflight:

    canexus-cli plugins inspect ABSOLUTE_PACKAGE_DIRECTORY

This verifies integrity only; it neither grants trust nor validates executable
ABI. Install and explicitly approve using the application's supported local
workflow; a package is never an approval. No manager round-trip is claimed by
these standalone tests.

## Contract
See include/canexus_plugin.h for the C calling convention and exported symbols.
All integers in signatures are fixed-width. ABI 1 supports commands; ABI 2
additionally supports a read-only capture callback. The loader accepts exact
revisions 1/2, not arbitrary future revisions; a capture declaration requires 2.
There is no range negotiation or host function table in the current ABI.

Descriptor encoding: length-prefixed UTF-8 strings (u16 byte count), three u16
version parts, u16 host contract, u8 kind (protocol 1, transport 2, format 3,
panel 4, automation 5), u8 capability bits (discovery 1, health 2, receive 4),
u16 action count, then each action ID and title as strings and two u32 limits
(request and reply). All numbers are little endian and actions retain manifest
order. Discovery and health are not supported by the native loader.

Ownership: host inputs are borrowed only during the callback, and output
storage belongs to the host. Return the actual written length; never retain
pointers or return allocated memory. The plugin owns instance state and must
release it on destroy. Handles must be nonzero and distinct among live
instances; examples use monotonic IDs and reject stale handles. The host
serializes native calls on its owner worker. No exceptions or panics may unwind
across the boundary; no background execution may survive unload. Zero means
success; nonzero codes are opaque plugin-local failures. SDK constants are
example conventions, not a standardized host error namespace.

### Capture wire layout (ABI 2)
A CXB2 chunk has a 120-byte header: magic at 0, transport (1 CAN/CAN FD,
2 Ethernet) at 4, reserved bytes 5–7, generation/subscription/source u64 at
8/16/24, total/offset/count u32 at 32/36/40, reserved u32 at 44, nine u64
counters at 48 (overflow, discarded, received, pending, queued batches,
queued events, dropped batches, dropped events, peak pending batches).
Each event has a 60-byte header followed by payload: sequence u64 at 0,
channel u32 at 8, direction/origin/quality at 12/13/14, reserved at 15,
ticks/domain/resolution numerator/denominator u64 at 16/24/32/40,
payload length u32 at 48, CAN ID u32 at 52, CAN flags at 56 (extended,
FD, BRS, ESI, remote), DLC at 57, reserved at 58–59. Ethernet CAN fields
are zero. Direction 0 RX/1 TX; origin 0 hardware/1 host/2 synthetic/3 imported;
quality 0 uncorrelated/1 estimated/2 synchronized/3 discontinuous.
Chunks contain at most 256 records and 1 MiB. Never cast to packed structs.
The helper checks framing before exposing records, not all CAN semantics.

### Trace Views
A panel plugin can add its own views to the Trace widget. The host owns the
table (drawing, virtualization, selection, theme, persistence) and the user
picks the view in the profile selector of a Trace. No panel type is required:
a plugin with `trace_view.describe` may omit `panel.describe`.

`trace_view.describe` (no request) returns UTF-8 JSON:

    {"schema_version":1,"views":[{"id":"checksum","title":"XOR checksum",
     "settings_version":1,"modes":["fixed","chronological"],"columns":[
      {"field":"id"},
      {"value":{"id":"supply","kind":"number","unit":"V","decimals":2},"title":"Supply"}]}]}

A column is either a host `field` (sequence, time, delta, channel, direction,
id, name, format, flags, dlc, length, data, count, cycle, interpretation, age,
status) or a `value` the plugin computes. `kind` is boolean, integer, number or
text; `unit` and, for number, `decimals` (0–9) only affect presentation. A value
column needs a `title`. Optional per view: `summary` (none, selected, all) and
`actions` for the row menu. Bounds: 8 views, 24 columns, 8 of them values, 16 KiB.

Value columns need the `receive_capture` capability (therefore ABI 2 and an
exported `cx_plugin_capture`) and the action `trace_view.rows` with
max_request_bytes of at least 8186. Its request is the view ID (u16 length,
UTF-8) followed by one CXB2 CAN chunk with at most 64 frames whose source,
generation, subscription and counters are zero. The reply holds one array per
frame, in request order, with one cell per value column, in descriptor order:

    {"rows":[[12.0],[null],[{"invalid":"too short"}]]}

`null` means not applicable, `{"invalid":"reason"}` an invalid value. Text is at
most 256 bytes without control characters. A reply with a wrong count or type is
rejected as a whole. Compute each value from its frame alone: only displayed
frames are sent, in any order, possibly repeated or never. Results are cached
until another command of the plugin runs. Use DBC signals or `interpretation`
for what a DBC can express. Computed columns cannot be sorted or filtered.

Activating a plugin that declares the capability gives it the displayed frames;
the user is not asked again. No subscription is opened for a panel plugin.
See `examples/trace_view_fixture.h`, `cx_trace_rows_open` in
`include/canexus_trace_view.h` and `trace_rows` in the Rust helper crate.

### Trace observer
A panel plugin can tell the Trace what frames mean, in the same terms as the
built-in protocols: a name, a role, a status, optionally a symbol and one line
of text. The host draws the result and alone chooses the colors: good is green,
caution is the warning color, bad is red. The user can switch the observer off
and change its priority in the **Observers** side view of each Trace. Neither
`panel.describe` nor a Trace View is required.

`trace_observer.describe` (no request, at most 4096 reply bytes) returns:

    {"schema_version":1,"title":"SDK commands","description":"Which frames it knows."}

`trace_observer.observe` needs the `receive_capture` capability (therefore ABI 2
and an exported `cx_plugin_capture`) and max_request_bytes of at least 8060. Its
request is a u32 with flags followed by one CXB2 CAN chunk with at most 64
frames, whose source, generation, subscription and counters are zero. The reply
lists the frames the plugin knows, by ascending index in the request:

    {"frames":[{"index":3,"name":"Answer 11","role":"response","status":"good",
     "symbol":"key","text":"Result 0"}]}

- `role`: message, request, response, transport, control, data
- `status`: neutral (default), good, caution, bad
- `symbol` (optional): envelope, arrow_right, arrow_left, branch, diamond, check,
  cross, dots, exclamation, key, pulse, power, clock, flag, memory
- `name` has at most 96 bytes, `text` (optional) 256, without control characters

A reply with an unknown field or value is rejected as a whole. A `message` with
neutral status and no symbol only names the frame; the first protocol below then
gives the color.

The requests pass **every** CAN frame of the measurement or replay in order, so
the plugin may remember a request and judge the answer that comes later, also in
a following call. Flag 1 (restart) says that frames are missing before the first
one or that the position has jumped: forget what you remembered. Judge a frame
when it arrives; an earlier answer cannot be changed. Capture never waits for a
plugin. One that falls more than 16384 frames behind misses the oldest ones, and
the side view shows how many. After three failed calls in a row it is not asked
again until it is activated anew.

Activating a plugin that declares the capability and both actions gives it all
these frames; the user is not asked again. It cannot transmit. See
`examples/trace_observer_fixture.h`, `cx_trace_observe_open` in
`include/canexus_trace_observer.h` and `trace_observe` in the Rust helper crate.

### Examples and limitations
The passive protocol counts CAN ID 0x123 and reads its last first byte.
The panel returns two toolkit-neutral schema-1 text widgets via panel.describe;
native docking and saved state remain host acceptance gates. The format example
demonstrates bounded reversible byte conversion through commands only; it is
not an import/export registry integration. Fault variants return an unsupported
ABI, omit invoke, or report a length beyond capacity without an invalid write.
Do not approve fault fixtures outside a disposable test environment.

No native transport-provider registration, signal/resource query, host logging,
active TX or hardware access is exposed. Host grants must be applied through
the application service; declarations never grant them. Trusted in-process code
is not sandboxed and a malicious native binary can bypass process-local checks
or hang/crash the application. Do not execute untrusted binaries. Strong timeout
and crash containment require a separately designed isolated process.

## Compatibility gates
REQ-PLG-010/012 remain Accepted, not Verified. DEV-017/026/033 remain open.
Do not freeze the public ABI until the host's cross-transport, authorization,
lifecycle and native Windows/Linux docking evidence is complete. This preview
does not add new host symbols, GUI types or dependencies. Safe Rust FFI exports, native format/transport integration, explicit version negotiation, resource and
diagnostic services and full manager acceptance remain follow-up contracts.

### Standalone Rust helpers
The dependency-free `rust/` crate is deliberately outside the main workspace.
It provides safe borrowed CXB2 parsing, typed CAN/Ethernet event access,
bounded response copies and monotonic instance handles. It does not expose
foreign entry points or a host service table. Consumers must implement and
audit the unsafe C entry points separately (including panic containment).

    cargo test --manifest-path rust/Cargo.toml --locked
    cargo clippy --manifest-path rust/Cargo.toml --all-targets --locked -- -D warnings

### Host integration acceptance

The dedicated SDK workflow builds the example packages independently, then runs
`crates/canexus-plugin-native/tests/sdk_preview.rs` against those artifacts.
It exercises package install/discovery/integrity, deny-by-default trust,
explicit approval, native module negotiation and negative fixtures, revocation,
and the actual scoped host protocol and panel dispatch paths. This is headless
integration, not desktop Plugin Manager UI or native docking acceptance.

    # CANEXUS_SDK_PACKAGES must point to a trusted absolute directory
    # containing these packages, one subdirectory per example name.
    cargo test --locked -p canexus-plugin-native --test sdk_preview -- --ignored

Only execute the included trusted test fixtures. The existing native crate's
version-specific headers remain the host baseline; the standalone combined
header mirrors the same signatures for distribution. Keep them in sync.
