# CANopen Network Explorer — virtual desktop increment

In progress on feat/canopen-network-explorer, partial REQ-OPEN-006/007/008. No dependencies on PR #239 or the protocol plugin registry. The built-in panel uses existing Craft layout and local persistence; open with Show CANopen. It is not automatically opened in existing/default layouts. The controller is independent of egui.

Two separate virtual servers use a bundled EDS, real core heartbeat/NMT/SDO state machines, and compiled TPDO mapping. Time advances explicitly by 100 ms. NMT is confirmed only by later observed heartbeat; EMCY test injection is labeled synthetic. A click on an SDO or NMT action approves it (DEV-DEC-065). SDO read and write require local authorization, use real client/server exchanges and a separate readback. Invalid range, access denial, actual server abort, lost acknowledgement and disconnect do not report verified success. Disconnect/reconnect revokes local authorization. Values persist within the panel until reset. SDO authorization also requires a fresh observed heartbeat matching the actual simulated state. A bounded 128-attempt session audit preserves read results, requested values, verified before/readback and failed or uncertain write outcomes. PDO activity is synthesized only for operational nodes. No real adapter, network scanning, file IO, automatic bus transmission, project persistence or live claims.

The EDS fixture describes two application scalars plus TPDO metadata. The two application values are actually implemented by the virtual server; communication/mapping entries are descriptive only. Arbitrary external EDS loading, live network service, editable PDO mapping and device-supported save/restore remain separate increments. Native GUI interaction and CI must be verified before acceptance.

## External description workbench

The Device descriptions tab accepts an explicitly selected absolute EDS/DCF file on a single background load worker. It retains the previous successful import on failure, keeps semantic diagnostics and source lines visible, and uses visible-row rendering for large dictionaries. Node ID is explicit or taken from DCF commissioning; mismatches are rejected by the importer. The resource is never changed. This is manual direct-file import, not project containment or a live identity binding. A final symlink/non-regular file is rejected by a preflight check; this is not a race-free untrusted project resource opener.

The PDO mapping workbench loads an explicit active mapping from the description, preserves the route and declared granularity, permits local mapping-word drafts only for configurable mappings, invalidates the previous decode when a draft changes, and decodes a manually supplied Classic CAN payload through the core. Static mappings can be decoded but not edited. Disabled/missing mappings are not enabled automatically. No remapping SDO, file export, automatic scanning or live TX is performed. Virtual fixture reset retains the independent description workspace.

The native X11 workflow opens a machine-local CANopen-only layout, imports an actual EDS, filters the OD, loads its mapping, decodes a known payload, rejects a bad length without retaining a stale sample, and checks that the original file is byte-identical. This is a separate acceptance gate from controller tests; Windows-native CANopen interaction remains open.

The same native X11 acceptance now exercises virtual authorization, NMT start, EMCY, successful SDO/readback, independent node values, server abort, lost acknowledgement, disconnect revocation, heartbeat timeout and the failed-operation audit. Unique NMT labels and labelled text fields avoid ambiguous accessibility names. The dedicated Windows interaction gate remains open.

## Passive live hardware view

In progress: Live CANopen tab consumes the existing desktop hardware capture subscriber batches independently of Trace pagination, freeze and eviction. No second hardware session or protocol TX. Per configured logical channel, fixed 127-node monitor and default SDO COB-ID activity counters, 100 ms immutable snapshot, latest heartbeat/EMCY/NMT request, caller heartbeat timeout. SDO-only rows do not imply identity or heartbeat. Counts include observed RX/TX activity, not correlated SDO transactions. Presence uses host delivery time, not hardware clock or hard real-time freshness; loss/overflow/malformed or discontinuous evidence remains uncertain for the session. Stopped capture retains historical data and a new capture resets it. Physical CANopen FD, custom COB-IDs, PDO decode, active configuration and worker SDO ownership remain open. No virtual demo traffic is labeled hardware. Tests use synthetic observations, not physical hardware.

The monitor reuses the app-service maximum physical endpoint bound and polls aggregate loss counters only when a snapshot is due, not on every hardware loop iteration. Bus error frames and bus-off/fault evidence remain sticky. The existing native mock hardware capture regression also checks the final CANopen snapshot receives the assigned channel, fault and overflow counters; that fixture has no real CANopen device.

Only received heartbeat/EMCY frames count as device reports; own TX echoes cannot create device presence. Observed NMT commands (RX or TX) remain separate from reported state. The installed X11 fixture checks that selecting Live CANopen without a hardware capture does not expose the virtual nodes as hardware.

### First desktop hardware check (Windows)

Install the Windows artifact for the exact successful explorer revision. In the main window select Vector, discover channels, select the actual device/channel and known Classic bitrate, use Listen-only, and start capture on a terminated isolated bench with another active controller for ACK. Open Show CANopen → Live CANopen. Set a heartbeat timeout larger than the documented producer period. Verify each logical channel, latest observed heartbeat state and EMCY, and the reported SDO COB-ID traffic counts against an independent trace. Stop capture: rows remain historical; start a new measurement: previous node evidence is discarded. Overflow or fault must make presence uncertain. No SDO writes, NMT or scans are added to the live GUI. For a single active identity read, use the separate `canopen_probe.exe` from #249 after stopping the desktop capture; see CANopen-first-hardware-test.md on that branch. No physical qualification is claimed until the bench test is run.

## Workspace UX (2026-12-22)

The live workspace merges project assignments and bus observations per Node-ID.
An assigned device that never appeared is listed as "Not seen", never as a
timeout. A timed-out or uncertain heartbeat outranks the last reported NMT
state. After a stop all states are neutral and ages read "At stop". EMCY text
names the CiA 301 error class, not a cause; raw code, register and manufacturer
bytes stay visible. Table rows are single controls: click selects a node, hover
shows the complete text and the context menu copies the row.

**All channels** at the top of the network tree replaces the former CANopen
Monitor widget (DEV-DEC-069). It lists the devices of every channel, names
channels with faults and offers the Events, SDO and EMCY history across
channels. It is never an NMT target.

The PDO tab decodes the selected TPDO/RPDO 1–4 as soon as the node has a valid
EDS / DCF; there is no separate apply step. Values and mapping sit side by side.
EDS / DCF shows the import form, assignments and errors in one card, and the
mapping workbench shows draft and test decoding together. The simulation uses
the same cards and tables, a single result line and an SDO log.

Local visual review used a synthetic two-channel fixture under Xvfb with
software GL on Linux (light, dark, 520 and 1260 points wide). It is not native
Windows, accessibility or hardware evidence.
