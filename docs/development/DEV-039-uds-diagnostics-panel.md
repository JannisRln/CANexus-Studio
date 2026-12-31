# DEV-039: UDS Diagnostics panel (first vertical slice)

Requirements: REQ-DIAG-007, REQ-DIAG-009 (Proposed), REQ-DIAG-004, REQ-DIAG-006, REQ-SIM-003.
Statuses are unchanged.

## Design

- `crates/canexus-studio/src/diagnostics.rs` is a toolkit-independent controller. It owns the
  DEV-037 UDS `Client` and `VirtualServer` and joins them through the real ISO-TP `Sender` and
  `ActiveReceiver` state machines on a virtual bus (request 0x7E0, response 0x7E8, 1 ms per frame).
- Virtual time is explicit and monotonic. A request is pure, bounded computation (transfer step
  limit 10 000, payload 4095 bytes); nothing sleeps or reads a clock, so the UI thread is not
  blocked. No worker thread is needed for the virtual loop; a real bus adapter will need one.
- Form input (`FormState::build`) and raw hex input (`request_from_bytes`) both yield the same
  `Request` model. A raw `22 F1 90` becomes the typed read request, so request and response bytes
  are identical to the form (REQ-DIAG-009 acceptance criterion).
- Authorization: "Allow state-changing requests" (default off) maps to
  `Authorization::with_state_changing`; "Allow unmodelled raw services" maps to `with_raw`.
  Blocked requests are recorded with a clear message and send no frames.
- History is bounded (256 entries, 256 transport frames per entry with an omitted counter).
  Each entry keeps request/response bytes, decoded result or NRC (code and name), elapsed time,
  P2/P2*, number of NRC 0x78 and ISO-TP frames (Tx/Rx, flow control included).
- `diagnostics_panel.rs` draws the panel. `Panel::Diagnostics` is dockable; it is a tab next to
  Inspector in the default layout. Saved layouts without it still load (`PanelId::Diagnostics` is
  an additive variant; tested).

## Demo ECU

DIDs 0xF190 (VIN, multi-frame), 0xF195 (software version), 0x0100 (writable in the extended
session; answers once with NRC 0x78); DTCs 0x012345, 0x030000, 0xC10028.

## Limits

This section describes the demo ECU. For a real bus see
[Requests on the measurement bus](#requests-on-the-measurement-bus-2026-12-26-dev-dec-093).

Compatibility: layouts saved with the Diagnostics panel fall back to the default layout in older
binaries (the layout version stays 1).

### Segmented reply timing

The desktop virtual ECU exchange passes the accepted ISO-TP First Frame
prefix and its arrival time to the UDS client. A matching start before P2
or P2* allows bounded reassembly on the simulated bus. Single-frame
replies continue through the complete-message path. The diagnostics test
uses a 12 ms P2 window and verifies a positive reply that completes after
that window. Physical transport timing remains a separate acceptance step.

### Passive UDS in Trace (REQ-DIAG-004, partial)

The desktop Diagnostics panel owns the headless UDS client. Its virtual
link opens ISO-TP instances through a private registry. UDS is not a
separate native extension. The hardware capture worker uses the built-in
ISO-TP Monitor, which constructs passive instances through the typed
ProtocolPlugin factory. It never schedules a request or sends flow control.

Trace Name, the Inspector and Name filtering use DBC and project XCP names
first. Otherwise the conventional 11-bit IDs 7DF and 7E0–7EF, and normal
fixed 29-bit IDs 18DB33F1, 18DAxxF1 and 18DAF1xx, are heuristics.
A passive adapter receives both roles as RX. Single frames and first frames
show the service and, for read/write, the first DID. Negative responses
show the original service and NRC. This is header interpretation only.
A name cannot establish that an ECU accepted a request. Raw bytes remain
unchanged. An unrelated protocol on the same IDs can produce false matches.

Live hardware capture reassembles 7E0–7EF and the usual 29-bit identifiers
18DAxxF1 and 18DAF1xx, independently per channel
and direction. Each monitor sees the full ordered source. Each stream has a
4095-byte buffer and a one-second idle timeout on the worker delivery clock.
Eight channels use at most 272 streams in three monitors for 11-bit
identifiers. A further monitor of at most 128 streams serves the 29-bit
identifiers: a stream starts with the first frame of an identifier. If all are
in use, further identifiers keep names per frame only. Loss notifications,
source sequence gaps, invalid continuation and timeout invalidate partial
messages. A new capture creates new state. Only the latest 4096 segmented
completion labels are retained, keyed by raw identity and channel. Earlier
rows retain frame-level hints. No additional
payload copies are retained in the label history. The history of exchanges
keeps request and answer as long as the exchange itself, except those of
SecurityAccess and Authentication. Its limit of 65 536 frames bounds them to
4 MiB.

For the hardware-free Linux check, build the native mock as in CI and run
`CANEXUS_TEST_SHIM="$PWD/build/native-contract/libcanexus_mock.so" cargo test --locked -p canexus-studio uds_listen_only_hardware_trace -- --ignored`.
The special mock-only bitrate 222222 replays a pending response followed by
a segmented VIN reply. Physical adapter timing, project-specific diagnostic
routes remain open.

### Hardware transactions and built-in plugin

The built-in `org.canexus.uds` protocol factory owns the ISO-TP monitors,
route correlation, trace labels and catalog. It provides values for the
host Trace fields Name and Interpretation. The host retains its ordinary
DBC and configured XCP priority. The provider does not open a driver.

Start a measurement and open Diagnostics. The lists **Seen on CAN n** and
**Names of DIDs and DTCs** are below the history. The virtual bus is decoded
in the same way as hardware. Standard request IDs 7E0–7E7 pair with responses 7E8–7EF.
With 29 bits, 18DAxxF1 pairs with 18DAF1xx. A request to all ECUs, 7DF or
18DB33F1, pairs with the answer of each ECU.
One additional normal-addressed pair can be used per capture, for example
with another tester address; sending to it, or **Decode in Trace**, selects it. Use four or more hex digits to preserve an extended identifier
with a low numeric value. This pair replaces the previous custom one.
DID and DTC descriptions apply to subsequent replies in the current capture.
A text DID accepts printable ASCII up to 64 bytes. VIN requires 17 bytes.

A request without an answer is listed as **No answer**, 5 s after the request
or with the next one to the same ECU. "Response pending" starts these 5 s again.
It is not listed if the request asks for no answer (`3E 80`), if the ECU started
any message since, because that could be an answer not recognized here, or if
frames were lost. A request to all ECUs is listed if none of them reacts.
`3E 80` does not end the wait for another answer.

The channel table shows the latest 64 of 256 exchanges. Select a
frame in Trace and expand UDS transaction in the Inspector to jump to a
linked frame. Each exchange keeps at most 64 references including the last
frame. The standalone segmented label cache still holds 4096 entries.
The transaction table has its own value and timing switches. The ordinary
Trace uses the existing Interpretation column. No new native plugin ABI
or user-defined main Trace columns are introduced.

Correlation requires both sides in the ordered capture, including the
request echo for a locally originated request. A new request supersedes
the previous one on that route when it is complete. SID and echoed parameters must match.
Multi-DID reads are not correlated. NRC 78 renews the five-second idle
window. The time to the first response includes pending replies. Total
time ends on the last response frame. An answer may take longer than the window
once it has started. Both use compatible capture clocks
from the final request frame. A missing reply does not imply success.
Capture loss and gaps invalidate pending associations. Records on
conventional identifiers remain heuristic.

Since 2026-12-29 a replay finds the exchanges as well (`replay_uds.rs`), on the
first eight channels of the recording and with the time of the recording. After
a jump or at the start of a loop it begins again with the frames shown from
there. It costs about 0.3 µs per frame (release build, eight channels, frames
without diagnostics, Linux container). Test:
`a_replay_finds_diagnostic_exchanges`.

### Requests on the measurement bus (2026-12-26, DEV-DEC-093)

While a measurement runs, the Diagnostics panel has two targets. **Measurement
bus** is the default and sends on the selected channel, on hardware and on the
virtual bus. **Demo ECU without bus** is the offline loop described above. Both
use the same form, raw input, detail view and history; an entry on the bus names
its channel and identifiers. This replaces the two fixed commands "Read DTC
count" and "Tester present".

| Layer | Responsibility |
|---|---|
| `canexus-plugin-uds/src/session.rs` | `ActiveRequest`, one request without IO or a clock: request, ISO-TP in both directions with flow control, NRC 0x78, result and frames |
| `send_engine/uds.rs` | Turns its frames into one-shot jobs of the common scheduler; keeps a session active; remembers DID lengths and sessions of this measurement |
| `tx_service.rs`, `capture.rs` | One service operation with `Permission::DiagnosticRequest` per request, checked before every pass |
| `uds_live.rs`, `diagnostics_panel.rs` | Target, permissions of the user, progress, history |

Rules:

- Reading services, Tester Present and the default session need no further
  consent once the measurement may send. **Allow state-changing requests** and
  **Allow unmodelled raw services** are off at the start of every measurement
  and are separate from those of the demo ECU. A blocked request is recorded and
  sends nothing.
- One request runs at a time. Stop all, disarm, a revoked permission and the end
  of the measurement withdraw a frame that was not handed over yet and end the
  request with the reason.
- The answer counts only after the adapter has reported the own request on the
  bus. A frame of another sender on the request ID ends the request, because the
  answer could belong to it. A suppressed Tester Present is exempt.
- The reply timeout covers the time to the first frame of the answer
  (50 ms to 10 s, 1 s by default). NRC 0x78 extends it by P2* (5 s).
- **Keep session active** is off by default. It sends `3E 80` every 2 s, only
  while the last confirmed session is not the default one.
- **CAN FD** is off by default. It sends requests, flow control and Tester
  Present as CAN FD frames of 8 to 64 bytes, with or without **Bit rate switch**.
  The ECU has to answer with CAN FD as well; an answer in the other format ends
  the request with that reason. A channel opened for Classic CAN refuses it
  before anything is sent.
- **All ECUs** sends one request that every ECU of the channel receives: on 7DF,
  or on 18DB33F1 if the entered request ID has 29 bits (`conversation.rs`). It
  has to fit one frame. Each ECU on 7E8 to 7EF (18DAF1xx) whose answer starts
  within the reply timeout gets its own flow control, deadlines and history
  entry. An ECU that a request does not concern stays silent, so a missing entry
  is not an error. Another request on the same ID ends those still running;
  complete answers are kept. The consent for state-changing requests applies as
  for a single ECU.
- A read of several DIDs can be separated only if the length of each is known.
  The lengths are learned from reads of a single DID; before that the raw
  response is shown with this explanation.
- A list of DTCs is shown as a table with code, status and its meaning.

The virtual bus has a simulated ECU on CAN 1 (7E0/7E8) with the data of the demo
ECU. It returns to the default session 5 s after the last request.

Limits: normal addressing with padded frames only; no SecurityAccess form, no
flashing. **Keep session active** covers one ECU, not all. The Trace names the
frames of a request to all ECUs, but does not join them to one transaction. The simulated ECU answers in the format of
the request. It cannot be switched off, so another simulated node on 7E0 of the virtual CAN 1
would answer as well. Tests use the virtual bus and the mock adapter; no real ECU
or driver is qualified. Test on an authorized bench before physical use.

### Search history (REQ-DIAG-007)

Search by service, target, result label, VIN or contiguous hex bytes. For
example, enter `F190` for the VIN identifier or `7F 22 31` for a negative
read response. Search checks the entire retained request and final response
separately, including bytes beyond the row preview. Combine with **Issues only**
to narrow the results. **Reset filters** keeps the history and selection.
Selecting a row scrolls to the numbered exchange. Filtering leaves the
inspected exchange available even if it falls outside the results.

### Service browser and fault memory (REQ-DIAG-007)

In **Console**, choose **Service form** and **Browse services** to find a
service by name, group or hexadecimal SID. **Favorite** pins the selected
service for this panel. Update a project profile to share the pins. **Change session** and **Tester Present**
open their forms with positive responses enabled. Check the target and
preview before sending. The live session label reports the last recorded session
for a single route, including requests with a suppressed positive response.
It cannot detect an ECU timing out silently.

In **Fault memory**, **Prepare read** opens the console with `19 02 FF`.
Send it explicitly, then return to **Fault memory**. **Latest** follows the
newest DTC request in the history across all targets, including counts,
clear attempts and failures. Check the target and request bytes, or select
a numbered exchange to keep that result in view while new replies arrive.
When an entry leaves the bounded history, the view returns to Latest.
The status buttons filter records in the chosen response locally. An empty
filter result says nothing about other responses. **Inspect exchange** opens
the matching console detail. Neither selecting an exchange nor filtering it
changes the target, grants permission or sends a request.

### Named reads from ODX-D and PDX (REQ-DIAG-008, partial)

In **Console → Service form → ODX / PDX**, choose **Open ODX-D or PDX…**.
Try [the synthetic VIN fixture](../../crates/canexus-studio/assets/demo-project/vehicle.odx-d)
with **Demo ECU**. Search for `Engine F190`, select the parameter and check
the preview `22 F1 90`. Send explicitly to read the demo VIN. A choice
prepares a single read and leaves the target, raw draft, write DID, write
data and permissions unchanged. The write DID starts blank. **Unload**
removes the panel-local catalog. A failed replacement retains the previous
catalog. A project profile can remember the path and load it on selection.

The background loader scans UTF-8 ODX-D XML (.odx-d or .odx) and .odx-d
members of a PDX ZIP in memory. It lists DIAG-SERVICE short names with a
resolved REQUEST-REF and exactly two CODED-CONST parameters in wire order.
These must be unsigned standard-length big-endian integers at byte positions
0 and 1, with 8-bit SID 34 and a 16-bit DID. Numeric constants are decimal
or explicitly 0x-prefixed. The browser shows the source, skipped service
count and up to eight examples. Duplicate request IDs reject the document.

Limits are 16 MiB per input and in total for expanded definitions, 512
archive members, 250,000 XML nodes per import and 8,192 parameter rows.
No extraction, DTD resolution, PDX index processing, CDD import or schema
validation. Names describe candidate requests and do not establish ECU
compatibility. The fixture exercises the supported subset only.

### Response values and ECU variants (REQ-DIAG-008/010, partial)

A catalog selection for a single ECU binds its response layout when the
form sends a matching read. In **Selected exchange**, look for the parameter
name, source and decoded values. The demo returns VIN WCNX0DEMO00000001.
Recorded values survive catalog replacement. Raw mode, broadcasts, negative
responses and unselected DIDs do not use a catalog layout. The app always
keeps the original bytes. An unsupported layout, DID mismatch or incorrect
payload size cannot produce partial physical values.

Supported positive responses have SID 0x62, a two-byte echoed or constant
DID, and up to 32 contiguous, byte-aligned VALUE fields with DOP-REFs.
Types include printable ASCII, byte fields and signed two's-complement or
unsigned integers up to 32 bits in either byte order. The decoder supports
IDENTICAL and single-scale LINEAR conversion with finite coefficients,
closed integer bounds and referenced unit labels. Bit fields, arbitrary
formulas, variable sizes and multiple response layouts use raw display.

The loader resolves local IDs and explicit DOCREF links to unique container
short names among the imported ODX-D members. Layer inheritance follows
PARENT-REF links up to 32 layers and honors named diagnostic exclusions
and local overrides. Ambiguous parent definitions are skipped. Missing or
cyclic parents invalidate the affected layer. The loader bounds traversal
at 65,536 layer and service visits per document. It does not infer a vehicle
variant, implement vendor-specific precedence rules or access external files.

### Shared ECU profiles

Open **Diagnostics → ECUs & services** in a project. Wide panels have a
resizable list on the left. Narrow panels put the same list in a collapsible
section above the console. Choose an ECU to apply its measurement settings,
favorites and optional catalog. This does not start a measurement or send a
request. The demo ECU always keeps its own offline addressing. Check the
active target before pressing Send.

Try **Engine ECU** in the bundled demo, wait for the import, then choose
**VIN** under **Saved reads**. Check the preview and send to the demo ECU.
A saved single DID uses the form and can bind to a unique matching catalog
entry. Multiple DIDs and DTC requests also open in the form. Raw and write drafts stay untouched.

1. Choose the bus settings. With no measurement running use **Profile settings**
   to configure the future measurement channel and IDs. A three-digit hex ID
   is standard. Use four to eight digits to select extended addressing.
2. Pin services in the form and optionally open a catalog inside the project.
   Under **Profile settings**, enter a stable lowercase file ID and an ECU
   name. Choose **Create profile** or **Update profile**.
3. Prepare a DID or DTC read, enter its name and use **Add read**. Reusing the
   name offers **Replace read**. **Remove** edits the draft.
4. Use **Save project**. Commit the profile and the referenced catalog
   together if redistribution is permitted. Opening a profile only reads
   the catalog. It never copies or rewrites the catalog.

The [demo profile](../../crates/canexus-studio/assets/demo-project/canexus/diagnostics/demo_ecu.toml)
illustrates the schema. Each profile is one normal project object under
`canexus/diagnostics/<id>.toml`. The optional discovery key is
`diagnostics`. Catalog paths start at the project root. Channel names
survive reordering. A missing channel never falls back to another one.
A profile can store up to 64 named reads. A project accepts up to 128 profiles.
Changing an ECU clears request authorizations. Sessions, Tester Present
activation, raw editor drafts, write payloads, received values and exchange
history remain outside the shared profile. The selection itself is local.

## Plot ODX values

1. Open a project and add **ODX Browser** and **Graphics**, **Numeric Display**
   (the value table) or **XY Plot** from Widgets. The browser can float or dock
   independently. It shares the active catalog and target with Diagnostics.
2. Select the ECU profile in Diagnostics or open an ODX-D or PDX file in the
   browser. For an offline example open **demo-values.odx-d** in the bundled
   demo project with capture stopped. Select DID **0100**. Its three byte
   values are 1, 2 and 3. Signal Explorer also searches the loaded catalog
   by DID, source, service and field name.
3. Drag a numeric field to the widget. Confirm the displayed ECU, bus and
   interval before choosing **Start**. With a measurement running, use
   Diagnostics to select a single physical target. The demo and live routes
   have distinct identities. **Cancel** retains the binding without polling.
4. Use **Stop** in the polling window to prevent further reads. An exchange
   already dispatched can finish. To restart after reopening, select the
   matching target and catalog, select the DID and use **Configure polling**.

Each active DID uses one fixed 0x22 request for all bound numeric fields of
the selected description. The UI schedules at most one exchange at a time
through the existing diagnostic transport. Intervals of 100, 500 (default)
and 1000 ms are best effort. A changed target, session or catalog disarms
polling. Ambiguous or changed definitions cannot start a read. Negative
responses and invalid layouts cannot become numeric zeros. Text and byte
arrays remain available in Diagnostics. Up to 32 DIDs can be active.
Samples use a shared host receipt timestamp per response. No ECU clock
synchronization is inferred. This view does not reconstruct samples in replay.
Raw bus recording remains unchanged under DEV-DEC-049.

Widget bindings include target, catalog source, DID, field, unit and decoding
layout. With an active profile choose **Stage interval in ECU profile**, then
save the project to share a preferred interval in the ECU TOML file. The
optional table uses four uppercase hexadecimal digits per DID.

```toml
[polling_ms]
"0100" = 500
```

Project files never arm polling. Loading a project, selecting a row or
dropping a field alone cannot send frames.
