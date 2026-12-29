# XCP workspace — DAQ draft, link check and packet inspection

Owner branch: `feat/xcp-daq-workspace-ui`. DEV-025/029, REQ-XCP-003/007/008,
REQ-XCP-ELF-006, REQ-WORK-002/009 and ADR-007/010/013. This increment
extends the project-owned XCP widget. Only the explicitly confirmed physical session uses the capture worker for XCP transmission.

## Workflow

1. Open a project with an ELF resource. Add the DAQ Configuration and XCP
   Packet Monitor widgets from Widgets > XCP, or create the XCP Workspace
   page. The former combined `builtin.xcp.monitor` widget was removed
   (DEV-DEC-041, no pre-release compatibility). Specify CAN IDs,
   channel and optional source ID. Source is mandatory for an exact route;
   an empty source is explicitly a passive multi-source monitor only. Choose
   from observed source/channel pairs. Source IDs remain runtime-only; a
   portable logical project channel is selected separately and does not imply
   a verified hardware mapping.
2. Select a present project ELF and inspect a case-sensitive search page.
   Indexing uses the existing bounded project ELF snapshot, DWARF parser
   and exact qualified selector resolver on a resource worker, with no GUI
   filesystem access. Two concurrent inspections maximum, 64 results per
   page, 32 draft selections, 12 KiB widget configuration. Missing,
   unsupported, ambiguous and non-UTF-8 selections are diagnosed.
   Results remain offline artifact facts, never verified ECU bindings.
3. Add supported static scalar roots, reorder/remove, validate persisted
   selectors against the selected firmware. Unknown selections stay visible.
   No pointer dereference, address export or inferred event period.
4. Enter explicit event/list IDs, prescaler and hypothetical MAX_DTO/clock
   width. Inspect estimated absolute-PID ODT placement and logical offsets,
   with no split scalar and explicit failure when the timestamp prevents the
   first entry from fitting. The preview is not an ECU's predefined layout
   and must never be supplied to the DAQ decoder as such.
5. Save layout stores only the portable selection and assumptions in the
   existing project manifest widget configuration. No target commands,
   permission, build addresses, cache, measured values or runtime state
   are saved. The packet view keeps source-local sequence and timestamps,
   labels possible CTO/event/service/DTO packets without claiming decoded
   samples, and reports capture loss and bounded current-page coverage.

## Dynamic DAQ from ELF symbols

1. Inspect a project ELF with DWARF and a GNU build ID. In DAQ setup select
   1–32 static scalar roots in measurement order. Use an exclusive Classic
   CAN bench, a fresh TX-enabled capture and one channel with hardware echo.
2. In ECU session choose Dynamic DAQ. Set the event, prescaler and timestamp
   preference. List 0 is fixed. Enter the vendor GET_ID type that returns
   the complete build ID as ASCII hex. Enter one readable range using hex
   ELF start, hex ECU start and hex address extension, with decimal length
   in bytes. Only confirm the floating-point/boolean ABI if documented.
3. Validate dynamic DAQ mapping. The worker resolves the selectors against
   a freshly verified artifact. The map and authorization are runtime-only.
   Confirm exclusive use and separately approve replacement. **FREE_DAQ
   removes every dynamic list on this ECU. Previous lists are not restored.**
4. Studio checks the identity, DAQ capabilities, event, protection and
   negotiated layout before allocation. Each configuration command waits
   for its response. The session shows latest values by symbol after list
   readback and START acknowledgement. See [the single-list contract](xcp-dynamic-daq.md).
5. Use Stop DAQ and disconnect before closing the widget or changing projects.
   ELF revision checks run periodically. Revocation cancels further local
   transmission. It cannot recall requests already claimed by hardware.
   Loss, cancellation or a failed command can leave a partial configuration
   or a transmitting ECU. Check device state before starting another capture.
   There is no automatic retry or rollback.

## Calibration Table

Widgets > XCP > Calibration Table (kind `builtin.xcp.calibration`, DEV-DEC-081).
The XCP Workspace page and the demo project contain one.

1. Add ECU variables with **+ Signal** or by dragging them from the Symbol
   Explorer. They are measured like the signals of a plot.
2. Type a new value: decimal or `0x` for integers, a decimal point for floats,
   0 or 1 for booleans. Arrow and Page keys change it in steps. Enter keeps the
   value and goes to the next row, Esc discards it. Nothing is sent.
3. **Write** or Ctrl+Enter writes one value, **Write all** every new value of
   the table, one after the other. Each value is read back once.
4. The State column shows the result per parameter: verified, another value
   read back, refused with the XCP error, not sent, or no answer. A new value
   that was not verified stays in the field. Nothing is repeated.
5. **Start value** is the first value the table showed since the project was
   opened. A changed ECU value is coloured. **Take start value** in the row menu
   enters it as new value.
6. **Undo** and **Redo** (Ctrl+Z, Ctrl+Y or Ctrl+Shift+Z in a value field) go
   through the new values. After a write, Undo enters the previous ECU value as
   a new value; it is only written with **Write**.
7. **Limits** shows a Min and a Max column. Values outside the limits are not
   written. Limits are part of the project (`canexus/metadata`) and are saved
   with **Save Project**.
   **From A2L** takes missing limits, conversions, units and texts of the shown
   parameters from the A2L file of the ECU. Your own entries stay. A Numeric
   Display has the same button, without the limits. Limits apply
   to the stored values, so they are converted to them; this needs a linear or
   reciprocal conversion or an interpolated table in the A2L file. The hint of
   the message lists what was not taken and why.
   The column **Physical** shows the value in its unit if a parameter has a
   conversion. In a narrow table it is in the hint of the ECU value. ECU value,
   new value, limits and parameter sets are stored values.
   **New physical** takes a new value in the unit of the parameter. Enter turns
   it into the nearest stored value, which then is in **New value**; both fields
   show what will be written.
   A conversion is `factor`, `offset` and `unit` in the entry of the parameter
   in `canexus/metadata`: physical = stored × factor + offset.
   With `reciprocal = true` it is factor / stored + offset, for example a speed
   the ECU stores as the time of one turn (DEV-DEC-133). A stored 0 then has no
   physical value.
   `table = [[stored, physical], ...]` gives points instead, for example of a
   temperature sensor (DEV-DEC-135). Between them is a straight line. Outside the
   table is no physical value: tables and arrays show "outside", a measured
   value is "invalid" and a plot has a gap. A physical value that several stored
   ones share cannot be entered. With `interpolate = false` there is no value
   between the points either, for example for the ratio of each gear
   (DEV-DEC-150).
   **Unit, conversion, texts…** changes it, or removes it. It is in the row menu of
   this table and of a Numeric Display, in the menu of a plotted signal and in
   **View** of an XCP Array. The dialog shows what becomes of the ECU value. All
   elements of an array share one conversion, unless an element has its own in
   the project file.
   Plots, value displays and scripts get the physical value of
   a variable with a conversion (DEV-DEC-124). The column **Raw** of a Numeric
   Display and `raw` in a script are the stored value. A change of a conversion
   restarts a running measurement like a change of the signals.
   A variable can have texts for its stored values, for example 0 = Off and
   1 = On (DEV-DEC-125). They are in the same dialog, one per line, and stand
   behind the number. **From A2L** takes them from the tables (`COMPU_VTAB`,
   `COMPU_VTAB_RANGE`) of the file: whole numbers, at most 256 texts of 128
   bytes. Without texts in the project the names of an enumeration in the
   firmware are used. In this table the list beside **New value** offers the
   texts. Choosing one enters its value; values outside the limits cannot be
   chosen. A variable with texts gets no limits from the A2L file. A
   recording keeps units and texts as they were.
8. **Parameter sets** keeps a named state of the parameters in this table.
   **Save ECU values as set…** takes the current ECU values. Choose a set to
   compare it with the ECU: a line above the table counts the differences, and
   **Set value** shows the value of the set. **Only differences** hides the rest.
   **Enter as new values** takes the differing values as new values. Nothing is
   sent until **Write** or **Write all**.
   **Update** replaces the values of the parameters in the table and keeps the
   other ones of the set.

Parameter sets are files in `canexus/calibration`, one per set, for one ECU.
**Save Project** writes or deletes them, also during the measurement. A set
holds raw values with their type. A value is not used if the variable has
another kind of type now or the value does not fit it exactly; it is never
rounded. Only writable parameters with a current value are saved.
A whole array is saved from the [XCP Array](#xcp-array); the table then compares
its rows with the cells of that array and updates them in it.

**Compare or merge two sets…** in the same menu lists the parameters and cells
in which two sets of an ECU differ, and counts those that only one set has. Mark
lines and choose **Copy to …** to take these values into the other set.
**Duplicate …** makes a second set with the same values, for example to merge
without changing the original. **Edit …** changes single values of the set or
leaves them out. A new value must fit the saved type and the limits. All of this
works without the ECU.

The small ECG line beside an ECU value shows whether samples arrive, also if
the value does not change. The Numeric Display and a live XCP Array have it too.

| Line | Meaning |
| --- | --- |
| Green, beating | Values arrive |
| Red | The measurement runs, but the value is stale, unavailable or unusable |
| Gray, flat | Nothing new and no known rate, no value yet, or not measuring |

Written values are in the working memory of the ECU and lost on a reset.
A variable is read-only when it is constant or in read-only memory of the ELF,
larger than 6 bytes, or when the ECU setup has no firmware identity check.
It is "measured only" while no address range is entered in the ECU setup:
**Enter RAM of the ELF** there permits writing.

A variable outside the RAM of the ELF, or outside the entered address ranges, is not
measured: its row says "Outside readable ranges", and the ECU in the status bar
says "some not readable". The other variables are measured. Add the range in the
ECU setup to read it.

## XCP Array

Widgets > XCP > XCP Array (kind `builtin.xcp.array`, DEV-DEC-087). It shows one
array, table or structure of an ECU as a grid. The demo project contains one
for `cal_ignition_map_ddeg`, in the tab next to the Calibration Table.

1. **Choose array** searches the arrays and structures of the ECU's firmware.
   The name in the toolbar opens the search again.
2. The values are read once when the ECU is measured. **Read** reads them
   again, **Live** every second. An array needs no measured signal.
3. Select cells with the mouse, Shift and the arrow keys, by a row or column
   header, or all with Ctrl+A. Type to enter a value in the active cell; Enter
   goes down, Tab to the right, Esc keeps the old value.
4. **Set**, **Add** and **Multiply** change all selected cells. Ctrl+C and
   Ctrl+V exchange tables with a spreadsheet; decimals need a point. A value
   that does not fit the type refuses the whole change.
5. New values have a colored cell with a corner mark. Delete discards those in
   the selection, **Discard** all, **First values** enters the values that were
   read first. Undo and Redo work as in the Calibration Table.
6. **Write** sends the changed elements only and reads them back. The line
   above the grid shows the result, and for the active cell the reason if its
   value was not written.
7. **Limits** sets one allowed range for all elements, in the unit of the array
   (stored values for a reciprocal conversion or a table).
   **View** has hexadecimal numbers, stored values, colors by value, a chart of
   the selected row and the number of values per row.
8. **Parameter sets** is the menu of the
   [Calibration Table](#calibration-table), here for the whole array. A set takes
   the values read last while the ECU is measured; the dialog says how old they
   are. With a chosen set, a mark in the lower left corner and the tooltip show
   the cells that differ from the ECU. **Enter as new values** is one step for
   Undo. A set with another size or kind of type for the array is not used.
9. **Axes** assigns an array of the ECU to the columns and one to the rows, for
   example `cal_speed_axis_rpm` and `cal_load_axis_pct` in the demo
   (DEV-DEC-122). **From A2L** fills the empty ones with the arrays the A2L file
   of the ECU names, and takes missing units and conversions of the axes and the
   values. The headers then show the points of the axis and the chart is to scale. An axis needs one number for each column or row; otherwise the line
   above the grid says why it is not used. The unit and conversion of the points
   come from the project, see [Calibration Table](#calibration-table).
   **Enter points…** is for an axis the ECU does not store (DEV-DEC-132): type or
   paste the points in the unit of the axis. **From A2L** also takes the fixed
   axes of the file (`FIX_AXIS`). If the ECU stores a map together with its
   axes (`STD_AXIS`), choose the array with the values, for example
   `cal_torque_map.torque_dnm` in the demo. **From A2L** then takes the axes if
   the structure in the firmware is the one the file describes (DEV-DEC-134).
   **Input** below an axis assigns the variable the ECU looks up on it, for
   example the engine speed (DEV-DEC-126). It is measured like a shown signal.
   A mark at each header and a ring show the operating point in the grid, a line
   shows it in the chart. The line above the grid has the inputs and the value
   at this point, linear between the values of the ECU; the ECU may calculate it
   in another way. An input in another unit than its axis is not placed. **From
   A2L** also takes the inputs (`InputQuantity`). **View > Follow the operating
   point** scrolls a large map when the point moves to other cells, but not while
   you type or drag. This setting is personal.
10. If the project has a conversion of the array, the cells, the chart and the
   tooltips show the values in their unit (DEV-DEC-123). The line above the grid
   names the calculation. **Limits** are in this unit too and are saved as
   stored values; those of a reciprocal or a table stay stored values. **Axes > From A2L**
   also takes missing limits of the values. Typed, calculated and pasted values are in this unit
   too and become the nearest stored value. **View > Stored values** switches
   back to the values as the ECU has them. Hexadecimal numbers are always stored
   values, and so are 64 bit integers and arrays in which single elements have
   their own conversion.

Structures are shown as bytes and are read only. Up to 16 arrays per ECU with
up to 16,384 elements each are supported; axes count too. Rows and columns are
the dimensions in the firmware, which does not say what the axes are. Choosing another array restarts
the XCP session of the ECU, which leaves a short gap in its signals.

## Values behind pointers

A value behind a pointer is measured like any other signal (DEV-DEC-100). The
demo project shows `active_gear->ratio` and `fault_list->next->value` in XCP
Values. In its firmware, `active_gear` changes while the vehicle drives,
`knock_map` is null and `idle_hook` points to a function.

1. Open a pointer in the Symbol Explorer. It lists what its type has: the fields
   of a structure, or the value itself (`*knock_map`). Pointers inside open the
   same way. This uses only the firmware; the ECU is not read.
2. Drag a field to a plot or value display, or use **Add to**. Rate, recording
   and replay work as for other signals. The pointer itself is a value too.
3. If the program stores another structure than the declared one, choose it under
   **Points to** in the details. Structures that begin with the declared type
   come first and are marked. The name then has the cast, for example
   `((derived_t *)root)->inner.a`.

When the measurement starts, the pointers on the way are read first. An address
is used only if it is not null, aligned for its type, and completely inside the
ECU's address ranges. The value is then measured by DAQ at that address. The
pointers are read again at least every 100 ms:

| Pointer | Value |
| --- | --- |
| Unchanged | Measured by DAQ at its rate |
| Changed | Read every 100 ms at the new address, until DAQ is restarted; a recording replays these values as well |
| Null, misaligned, outside the ranges or refused by the ECU | None, until the pointer is valid again |

To change a value, drag it to a [Calibration Table](#calibration-table) and
write it there like any other parameter. Right before, the pointers are read
again. If one changed since you requested the write, or is invalid, nothing is
sent and the State column says so. The value must be in writable memory and not
declared `const`. After the write, the pointers are checked once more: if one
changed in this short time, the row says that the value may be in the previous
object.

The ECU menu in the status bar names the signals of the last two table rows and the
reason. The other signals are not affected.

An address in a pointer is one of the program, as in the ELF. The address ranges
of the ECU setup translate it, so they must also cover what is pointed to.

Limits:

- After a pointer changed, samples can come from the old object until the next
  check, normally up to 100 ms. Pointers that change all the time are better
  not measured this way.
- A pointer itself is not written, nor are enumerations and whole arrays behind
  pointers.
- A way has at most 8 pointers, an ECU at most 64 different ones.
- C does not say how many elements a pointer to an array has. One is shown.
- The search finds pointers, not the fields behind them. Open the pointer first.
  At most 512 rows behind pointers are listed, and 64 elements per array.
- Dragging a structure leaves out the pointers in it.
- On Classic CAN, 64-bit pointers cannot be read.
- `void *`, functions and types that the firmware only declares cannot be opened.
- **Save Project** closes the opened pointers in the explorer.

## Remaining production gates

Concurrent multi-ECU sessions, automatic event enumeration, multiple
dynamic lists, exact
complete predefined layout decoding, scaled multi-signal delivery and shared
Graphics/Numeric/recording subscriptions are not implemented here.
Nested member/array selection, optional A2L, shared per-ECU configuration
and physical ECU qualification remain open. No new requirement status.

## Verification

Desktop unit tests cover actual portable DWARF fixture inspection, resource
replacement refusal/reload, runtime-only source IDs and duplicate isolation,
legacy JSON, source-qualified route validation,
ODT byte-budget preview, unverified packet classifications and portable
selection round-trip/duplicate rejection, plus egui rendering of empty,
loaded and packet states in both themes with the actual resource worker.
Windows/Linux workspace and
native desktop CI required. Manual/native feature-specific accessibility
and large-ELF response-time qualification remain separate gates.

## Troubleshooting the offline workspace

- Packet monitor works without firmware. Enter distinct hexadecimal master and
  slave IDs (0–7FF or 0–1FFFFFFF with Extended ID). Capture source is decimal.
  A blank source includes all sources on the selected channel.
- If the table is empty, check the current raw page first. Observed routes
  selects a source and channel together. The monitor checks ID format and then
  the two identifiers within that selection. These hints describe the page
  only and cannot establish whether the ECU is online.
- In DAQ setup, search for a case-sensitive part of a variable name. Press
  Enter or choose Inspect ELF to start at the first page. Editing the filter
  keeps previous results visible and pauses pagination. Show all clears the
  filter and reloads the first page without clearing the DAQ draft.

## Virtual ECU exercise

The offline draft check points to the first missing input or packing problem.
A complete draft does not establish a physical connection. Open **Virtual ECU**
from the check or the widget tabs. No project, ELF or CAN route is required.

1. Choose **Connect virtual ECU**. Confirm that the virtual connection is
   identified in the toolbar and the virtual MAX_CTO and MAX_DTO are 8 B.
2. Choose **Read sample**. The built-in read-only example returns 1500 rpm
   through a single XCP SHORT_UPLOAD. It is a fixed fixture, independent of
   selected project variables and live DAQ.
3. Expand **Test connection loss** and choose **Simulate lost reply**. The
   GET_STATUS response is dropped. Verify the stale sample disappears.
4. Choose **Reset simulation**, reconnect and read again. **Disconnect**
   clears the sample. Duplicating or reloading a widget starts disconnected.

This exercise uses the core VirtualLink entirely in memory. It sends no
CAN traffic and cannot qualify a hardware connection, mapping or timing.

## Passive signal preview

Use **Signal preview** with an existing capture or replay and a known
absolute-PID layout. Choose a single observed source and channel, enter the
master and slave IDs and select the correct ID format. Set CAN FD for FD
traffic. Only received data frames from the slave endpoint are considered.
The preview sends no commands and does not start DAQ.

Enter the PID (00 through FB), byte offset from the start of the packet,
scalar representation and byte order. Offset zero is the PID. Include any
timestamp bytes in the offset. Verify the field against the actual layout
because padding cannot be distinguished from data. For example, a Classic
CAN payload of 07 01 02 with PID 07, offset 1 and U16 shows 513 in
little-endian order and 258 in big-endian order.

The plot uses up to 256 matching packets on the current raw page. Hover for
the source sequence and raw value. Gaps represent short packets or non-finite
values. Packet spacing is ordinal. No sample rate, ECU identity, engineering
unit or negotiated layout is inferred. Preview settings are temporary per widget.

## Physical ECU session

**Bench feature awaiting hardware qualification.** Start a fresh measurement on
one TX-enabled Classic CAN channel with controller health reports and
hardware TX echo. Open **ECU session**. Enter the exact capture source, channel,
master ID, slave ID and 11-bit or 29-bit format. Confirm the selected operation
only on an authorized bench. One operation owns the capture across XCP widgets.
Other frames may be sent before and during the session (DEV-DEC-083). A frame
of another sender on the master ID ends it with a reason.

| Mode | Behavior |
| --- | --- |
| Connection test | CONNECT and automatic DISCONNECT after the optional identity check |
| Stay connected | CONNECT and remain idle until an explicit disconnect |
| Predefined DAQ | Check GET_STATUS, processor capabilities, resolution and list mode before starting an existing absolute-PID acquisition list |
| Dynamic DAQ | Require exact build identity, replace dynamic lists after confirmation and acquire the selected ELF scalars on list 0 |

For predefined DAQ, use the list number, event channel, prescaler and timestamp flag specified by
the ECU. Copy draft settings transfers those inputs only. An offline symbol
selection cannot establish the ECU's ODT layout. The worker refuses to start
a protected, already active, unsupported or mismatched list. It sends no
memory writes and never allocates or rewrites lists.

### Identity comparison (mandatory for dynamic DAQ)

Inspect a firmware ELF in DAQ setup. Select comparison and supply a vendor
GET_ID type (128–255) explicitly defined to return the GNU build ID as ASCII
hex. The selected ID snapshot is limited to 64 binary bytes. The worker
collects the full reply including deferred UPLOAD chunks. A mismatch or
inconclusive result blocks acquisition. The immutable submitted bytes remain
the comparison reference for this operation. This neither authenticates the
ECU nor binds any memory access to an ELF. A project reload invalidates the
inspection result. Confirm again in a fresh capture for a different build.

### Measuring and stopping

The live view keeps the latest 256 frames for the first PID acknowledged by
START. Choose the raw field type, byte order and offset from the ECU layout.
The initial data offset accounts for PID and negotiated timestamp width.
Hover for sequence and value. Spacing represents packet order. The separate
passive preview includes all matching frames from the raw page, potentially
including older sessions.

Use the normal DAQ stop to request STOP for the same list followed by
DISCONNECT. Idle sessions use DISCONNECT directly. Wait for confirmation
before ending capture. Each command requires an active diagnostic operation,
scheduler admission, adapter confirmation, a matching TX echo, a single
matching response and fresh receive drain evidence. The initial quiet
window is 250 ms. Each command and closing drain has a two-second timeout.
An idle session has no pending command deadline. There are no automatic retries.

**Stop all transmissions** cancels local work immediately. It cannot recall
frames handed to a driver. On cancellation, ambiguous traffic, overload,
capture loss, missing echo or timeout the ECU may remain connected or continue
sending data. Check its state independently before starting another capture.
No approval, live packet or session state is saved in the project.

## Resident ELF resources (REQ-XCP-UX-019)

Selecting a present ELF in DAQ setup (or restoring the configured consumer) starts background preparation automatically. Subsequent search and DAQ mapping reuse the project catalog. Closing the widget or stopping measurement does not discard it. The default-enabled **Automatically reload changed ELF** toggle is session-local; detected revision changes revoke affected firmware bindings and refresh only ELF resource metadata. A visible consumer starts background inspection for the replacement. DBCs and configuration drafts are not implicitly reloaded. ECU identity and authorization remain separate; no DAQ restart is implied. Identical-content rewrite deduplication and native large-firmware timing remain unqualified.
