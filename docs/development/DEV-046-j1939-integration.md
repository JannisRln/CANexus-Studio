# DEV-046 — Integrated J1939

Status: In Progress. Owner direction DEV-DEC-047; REQ-J1939-001–010. Original design baseline 3081634b4c2eae14646d39f3338ba9c7c9fa0d88 (#496); updated against 4721ab7d8c4d30e409c20b0a25db01ff6cab50e0 (#505), preserving the isolated Signal Engine DEV-045 and DEV-DEC-046 on main; refreshed again against fa1df8132010293fb8d9a1ee2d1af21246e313e0 (#500, DEV-DEC-048); #303, #322, #326, #342, #374, #387, #454, #495 integrated. No open PRs returned at baseline review. Existing branch names are not evidence of active ownership.

## Work packages and ownership

| Package | Scope / existing ownership | Dependencies / completion gate |
|---|---|---|
| A — route/session and data | DEV-017/029; reuse `protocol_plugin/j1939/{live,diagnostics,dbc}.rs`, `j1939.rs`, `plugin_ui/j1939.rs`. Extract session-owned read-only monitor and immutable projections; explicit logical channel and resource scope. | Authorization and generation fencing; shared decoding for compatible subscriptions, bounded snapshots, route isolation; no new TX capability in monitor. |
| B — native widgets | DEV-025/022; refactor `plugin_ui/j1939/{workbench,timeline}.rs`, existing common catalog/dock/project adapters. | A; exactly Network Explorer and Diagnostics; observed ordinary PGN senders, claims/NAME/conflicts, DM1/DM2. Independent instances, minimize/restore, float, duplicate, delete, save/reopen; no private J1939 window or Timeline/PGN UI. Preserve useful bounded evidence internally. |
| C — normal Trace | DEV-025/011/026; existing Trace semantic/combined, core PGN DBC catalog and shared codec. | A; typed derived events and source links; explicit canonical PGN lookup, unknown/ambiguous definitions, BAM/RTS/CTS, original retained frames. Extend common contract only as needed; no separate profile, fake frames, private history or public SDK freeze. |
| D — requests and active transport | DEV-012/017; existing Interactive Generator host, scheduler, service and audit. | A; common request encoder/dispatcher, numeric/DBC PGNs, explicit local NAME/SA ownership, addressed/global destinations, one-shot and protected read-only cyclic jobs. Authorized own-endpoint RTS/CTS receive, bounded timeout and cleanup. Address claim and TP control transmissions only as part of explicit authorized operation, never from passive monitor. |
| E — diagnostic operations | DEV-017/012/025; shared request service from D and Diagnostics from B. | B/D; DM1/DM2 requests, DM3/DM11 list clear/reset and DM22 individual clear/reset; exact scoped approval, explicit confirmation, acknowledgement correlation, no cyclic clears, preserve observed lists until new valid observations. |
| F — qualification | DEV-009/022/025 and all packages. | Virtual and replay/offline fixtures, Windows/Linux native workflows, resource/queue tests, physical interoperability separately authorized. |

Packages A–F are increments of DEV-046, not competing DEV tasks. Before implementation claim disjoint files on a branch and record exact head/ownership in STATUS. Shared host/schema changes must coordinate with existing owners. No package is marked Done.

## DBC integration baseline

Reuse DEV-DEC-048: project `resources.dbc`, ordered logical-channel `dbc` assignments, first matching enabled definition wins per channel, session-local temporary activation reset on project open/reload. PGN-aware matching extends that resolver; no parallel J1939 assignment store. Unassigned resources do not decode. Coordinate with the Database widget.

## PGN matching in Trace (2026-12-23)

First increment of work package C ([DEV-DEC-077](DECISIONS.md)). It extends the common DBC resolver; there is no separate J1939 assignment.

| Case | Result |
|---|---|
| The DBC marks the message as J1939 (`VFrameFormat` = `J1939PG`, or `ProtocolType` = `J1939` without a `VFrameFormat` value) | Frames match by PGN. Priority, source address and PDU1 destination may differ. |
| 29-bit message without this mark, 11-bit message | Exact identifier only. |
| Extended data page set | No PGN match; not J1939. |
| Several messages with the same PGN in one DBC | The exact identifier, then the only message for the same source address. Otherwise this DBC is skipped and the next one is tried. |
| Several DBCs | The first enabled DBC of the channel that interprets the frame wins. |
| No definition | Raw bytes, as before. |

The match applies to the message name, expanded signals, Inspector, summary, pins, signal filter and filter groups. Frames are not changed.

## Series per sender (2026-12-23)

A Graphics or Numeric series is one CAN identifier ([DEV-DEC-078](DECISIONS.md)).

| Action | Bound identifier |
|---|---|
| Drag a signal from a Trace line or the Inspector, or **Add to Graphics/Numeric** | Identifier of the frame, so each sender is its own series |
| Drag the same signal to a Trace filter | Definition in the DBC, which covers every sender |
| Signal Explorer | Identifier in the DBC |

If the DBC matches the identifier only by PGN, the name shows it: `Speed (0xCF00421x)`. The DBC cycle time then also sets when the series becomes stale. A frame with another priority or PDU1 destination is a separate series. The DBC order is the same as in Trace: a series gets no data while a DBC with higher priority interprets its identifier.

## Cycle time per sender (2026-12-23)

**Message timing** in Bus Statistics has one row per CAN identifier ([DEV-DEC-079](DECISIONS.md)), live and in replay.

| Identifier | Row |
|---|---|
| Declared in the DBC with a cycle time | Always; **Not seen** until the first frame |
| Same PGN, another sender, priority or PDU1 destination | From its first received frame, with the cycle time of the DBC message |
| Beyond 1,024 such identifiers over all channels | None; the panel shows a warning |

A sender that never transmits is not reported, because the DBC does not name it. The DBC order is the same as in Trace. Changing the DBCs or the timeout, or a seek in a replay, starts again without the further rows.

## Multi-frame messages in Trace (2026-12-23)

BAM and RTS/CTS transfers are reassembled while capturing or replaying and linked to their frames ([DEV-DEC-080](DECISIONS.md)). They are shown on a channel with an enabled DBC that has J1939 messages.

| Frame | Shown |
|---|---|
| Last frame of a complete transfer (last packet of a BAM, acknowledgement of RTS/CTS) | Name and signals of the message; without a definition the PGN, length and bytes |
| Other frames of the transfer | In the Interpretation column and the tooltip of the name: message, sender and last frame |
| Frames of an incomplete transfer | Received length and reason: timeout, abort with its code, wrong packet, new announcement or capture loss. No name and no values |
| Frames without a known transfer, such as a capture that starts in the middle | Raw bytes; the Inspector says why |

The Inspector also shows the destination, the whole payload and every source frame with its role. A click opens the frame in Chronological, or reports that it is no longer retained. The priority of the message is not transmitted and is shown so.

Lost frames, an unreadable record or a jump in a replay end a transfer; frames before and after are never joined. An abort that fits transfers in both directions is assigned to neither.

Signals of the last frame can be dragged and added to Graphics and Numeric like those of a single frame ([below](#signals-of-multi-frame-messages-in-graphics-and-numeric-2026-12-27)). The definition is found by the rule of [PGN matching](#pgn-matching-in-trace-2026-12-23), with the PGN and the sender of the transfer.

Since 2026-12-30 the last frame is compared with the same message before it (same PGN, sender and destination), in the column **Change**, in the filter "Changed only", in the highlighting of changes and in the expanded signals. All other transport frames are not compared, because their bytes belong to different packets. After an incomplete transfer, lost frames or a jump in a replay there is no message before the next one, and the Trace says so. A chosen reference frame is compared in the same way ([Frame Difference](DEV-025-inspector-selection-drops.md#frame-difference-2026-12-29)).

In the Data column each data packet is compared with the same place in the message before, not with the packet before it. The changed bytes thus have the accent color in the packet that carries them. The packet number and the filling after the message never count as changed. While there is nothing to compare with, and in announcements and acknowledgements, all bytes have the normal color. As for other messages, the chronological Trace compares only while the column Change is shown.

Since 2026-12-28 fill bytes of the last packet and reserved bytes of the transport protocol may have any value (DEV-DEC-119). Before, an ECU that fills with 0x00 instead of 0xFF lost the whole message.

## Signals of multi-frame messages in Graphics and Numeric (2026-12-27)

A selected signal of a message that needs several frames gets a value when the transfer is complete, live and in replay ([DEV-DEC-102](DECISIONS.md)). Add it from the Signal Explorer, or in Trace with **Add to Graphics/Numeric** on the last frame or on one of its signals.

| Point | Rule |
|---|---|
| Time of the value | Last frame of the transfer |
| Sender | As for single frames: the one of the selected identifier. Added from the Trace, it is the sender of the shown message |
| Destination | Compared only for groups that have one (PDU1); a broadcast counts as 0xFF |
| Priority | Ignored, because a transfer does not have one |
| Several DBCs | The enabled one of the highest priority decides |
| Incomplete transfer, lost frames, unreadable record, jump in a replay | No value; frames before and after are never joined |

Limits:

- A signal added while a transfer is running gets its first value from the next one.
- At most 256 pairs of source and channel are joined at once.

## Filters for multi-frame messages in Trace (2026-12-27)

Filters take the last frame of a complete transfer for the message, as the name does.

| Filter | Result |
|---|---|
| Signal filter, such as `EngineConfig.Torque > 200` | Last frames with a matching value |
| Pass or Stop rule for a message or one of its signals | Last frames of every sender |
| **Filter by signal value** (semantic profiles) | Offered on the last frame too |
| Rule or column filter for a CAN ID | Unchanged: the identifier on the bus, so `0x1CEBFF00` finds the packets |

Limits:

- A Stop rule for the message hides its last frame only. To hide the other transport frames, filter their CAN IDs.
- Incomplete transfers have no signals and match no rule for the message.
- The summary choice and pins of the semantic profiles still take single frames only.
- A frame whose transfer is no longer linked (262,144 frames are) is filtered by its CAN ID only.

## Control and diagnostic messages in Trace (2026-12-26)

J1939 defines these messages itself, so no DBC has to contain them ([DEV-DEC-094](DECISIONS.md)). They are named on a channel with an enabled DBC that has J1939 messages, live and in replay. A definition in an enabled DBC comes first.

| Message | Name | Interpretation |
|---|---|---|
| Request (0xEA00) | PGN request | Requested message and ECU, or "all" |
| Acknowledgement (0xE800) | Acknowledgement, Negative acknowledgement, Access denied, Cannot respond | Message and the address that asked, if reported |
| Address Claimed (0xEE00) | Address claimed, Cannot claim address | Main fields of the NAME |
| Commanded Address (0xFED8) | Commanded address | New address and the ECU it is for |
| DM1 (0xFECA), DM2 (0xFECB) | DM1 active faults, DM2 previous faults | Number of faults, lamps that are on, the first four faults |
| DM22 (0xC300) | DM22 clear single fault, DM22 accepted, DM22 refused | List and fault, reported reason code |
| TP.CM (0xEC00), TP.DT (0xEB00) | TP.CM BAM, RTS, CTS, EndOfMsgAck, Abort; TP.DT | Announced message and length, packet number. After the end of the transfer the text of [Multi-frame messages](#multi-frame-messages-in-trace-2026-12-23) |

A message of several frames, such as a DM1 with more than one fault, has its name and text on its last frame. Name filter and sort use these names. The Inspector shows PGN, sender, destination and priority of every J1939 frame, all faults with the lamps and flash codes, and all fields of a NAME.

DM3, DM11, Software, Component and Vehicle identification have a name only, for example in the text of a request. Their content is not decoded.

Limits:

- The text describes one frame. A request is not linked to its answer, and an accepted clearing does not mean that a fault is gone.
- A payload that breaks the format keeps the name and says so. This includes fault lists in the old SPN formats and a single-frame DM1 whose two unused bytes are not 0xFF.
- Codes for the reason of an abort or a DM22 refusal are shown as numbers.
- The layouts follow public descriptions of J1939-21, -73 and -81, not the current SAE text. They were not checked against a real ECU.

Package C is implemented. Its qualification (native Windows, real J1939 DBC and recording) is open.

## Requests from the Interactive Generator (2026-12-26)

**+ J1939 request** adds a row that asks for a parameter group ([DEV-DEC-095](DECISIONS.md)). The list has the identification and diagnostic groups of J1939 and the J1939 messages of the enabled DBCs; any other PGN can be typed, decimal or as `0x…`. A new row is off and goes to all ECUs from address 0xF9 with priority 6. Its settings are in the expanded row; CAN ID and payload show the resulting frame.

| Requested message | One-shot | Cyclic |
|---|---|---|
| Address claims, DM1, DM2, DM5, DM6, DM12, vehicle, component, software and ECU identification, engine hours, fuel consumption, vehicle distance, time and date | Yes | Yes |
| Any other PGN, also from a DBC | Yes | No |
| DM3, DM11, DM22 (clear faults) | No | No |

| Source address | Result |
|---|---|
| Used by another node on the channel since the start of the measurement | Start is refused; a running request stops and names the address |
| 0xFE (no address) | Only for a request for address claims |
| 0xFF, or the same as the destination | Refused |

The request uses the shared scheduler, so TX authorization, Use, Stop and Stop all apply as for every row. Nothing is sent when a project is opened, a row is duplicated or a measurement starts.

Limits:

- CANexus does not claim its source address and does not answer other nodes. An ECU that answers a request of the generator with a directed multi-frame message (RTS/CTS) therefore gets no CTS and gives up; an answer as broadcast (BAM) is received. [Requests from the widgets](#requests-from-the-widgets-2026-12-27) receive both.
- An address counts as used until the measurement ends, even if the ECU is switched off. Every 29-bit identifier without the extended data page counts, also of other protocols.
- The answer is an ordinary Trace line and is not linked to the request.
- The list of read-only groups follows public descriptions, not the current SAE text.

## J1939 widgets (2026-12-26)

**J1939 Network Explorer** and **J1939 Diagnostics** are ordinary widgets of the catalog ([DEV-DEC-096](DECISIONS.md)). They work during a measurement, after it and in replay. They send only on a click, see [Requests from the widgets](#requests-from-the-widgets-2026-12-27). Each instance saves its own channel, ECU and filter in the project.

| Network Explorer: status of an address | Meaning |
|---|---|
| Claimed; Claimed, was 0x… | Last address claim; the ECU had another address before |
| Address conflict | Two ECUs with different NAMEs claimed the address |
| Moved to 0x…; Gave up its address | The ECU claimed another address, or found none |
| Sends without claim | Messages, but no address claim seen |
| Claim may be outdated | Frames were lost since |
| Sent by CANexus | Only own transmissions use the address |

A click on an address shows all NAME fields. An ECU that found no free address is named above the table.

**Diagnostics** first lists every ECU with a fault list. For one ECU it shows the active (DM1) or previous (DM2) faults with lamps, SPN, FMI, occurrences and the time of reception. "No faults" means that the ECU reported an empty list; a list that was never received is shown as such. DM2 does not change DM1. After lost frames or a change of the address the last list stays and is marked as possibly outdated.

Limits:

- An entry says that the address was seen, not that the ECU is still there. A jump in a replay starts again.
- Every 29-bit identifier without the extended data page counts as J1939, also of other protocols on the channel.
- SPN, FMI and manufacturer are numbers, and ECUs have no names, because the DBC import has no such definitions.
- Opening Diagnostics from the Network Explorer is open.

## Requests from the widgets (2026-12-27)

A click sends one request on the bus of the running measurement and shows how it ended ([DEV-DEC-097](DECISIONS.md)).

| Widget | Request | To |
|---|---|---|
| Network Explorer | Address claims | All ECUs |
| Network Explorer, selected ECU | One of the groups that J1939 defines as information, for example vehicle or component identification | This ECU |
| Diagnostics, "All" | DM1 or DM2 | All ECUs |
| Diagnostics, one ECU | The list that is shown, DM1 or DM2 | This ECU |

| Result | Meaning |
|---|---|
| Answer | The group arrived from this ECU after the request was seen on the bus. Fault lists and claims are shown from the observed messages, other answers in a table under the ECU |
| Answer from 0x…, 0x… | Addresses that sent the group within 1.5 s after a request to all; a multi-frame answer counts with its start |
| Does not support, denied access, is busy | Refusal of the ECU (acknowledgement message) |
| Did not answer | Nothing within 1.5 s |
| Stopped after … bytes, aborted | The multi-frame answer is incomplete; no part of it is shown |

- An ECU sends a long answer to one requester only with permission (RTS/CTS). CANexus grants it in blocks of at most 16 packets, acknowledges the end and aborts after a wrong or missing packet. It does this only for the group it has just asked this ECU for, never for other transfers.
- One request runs at a time in a measurement. It holds the same permission as a UDS request; Stop all, disarming, revocation and the end of the measurement withdraw it.
- **Own address** (0xF9 at first) is saved per widget. If another node has sent with it in this measurement, nothing is sent; if this happens during a request, the request ends.
- On the virtual bus a simulated ECU at 0x00 answers requests for its address claim, DM1, DM2, vehicle and component identification and refuses others. It clears its faults as well. It sends nothing on its own.

Limits:

- CANexus does not claim its own address and does not answer requests of other nodes.
- An ECU that also sends the group on its own cannot be told from one that answers.
- Answers other than fault lists and claims stay in the widget that asked, until the next measurement. Only identification is shown as text, all other groups as bytes.
- The waiting times contain 250 ms for the delivery to the program and were not checked against a real ECU.

## Clearing faults (2026-12-27)

**J1939 Diagnostics** can clear faults of the selected ECU ([DEV-DEC-098](DECISIONS.md)).

| Button | Active list (DM1) | Previous list (DM2) |
|---|---|---|
| Clear all… | Request for DM11 | Request for DM3 |
| Clear… beside a fault | DM22 for this active fault | DM22 for this previous fault |

A question first names the faults, the ECU with its NAME, channel, own address and message. Only **Clear faults** sends the command, once. The question is void after a new measurement, and locked if the address was claimed by another ECU meanwhile.

| Result | Meaning |
|---|---|
| Accepted | The ECU acknowledged the command. The list on screen stays until the ECU sends a new one |
| Did not clear | Access denied, busy, not supported, or the code of a refused DM22 as a number |
| No confirmation | No answer, or the request ended after it was sent: the faults may have been cleared |

- Only the answer of this ECU to this command counts; for DM22 also list, SPN and FMI must match.
- Clearing cannot be sent to all ECUs, cyclically or from the Interactive Generator.
- An ECU may delete related data, too. Which data that is depends on the ECU.
- The layout of DM22 follows public descriptions and was not checked against a real ECU.

## From the Explorer to Diagnostics (2026-12-27)

**Open Diagnostics** at the selected ECU of the Network Explorer shows its faults on the same page. It sends nothing.

1. A Diagnostics widget that already shows this channel and ECU comes to the front.
2. Otherwise the first Diagnostics widget of the page switches to this ECU. Its own address and list stay.
3. Without one, a new Diagnostics widget is added. It takes channel and own address from the Explorer.

A minimized widget is docked again. Answers, results and running requests of the J1939 widgets now survive minimizing, changing the page and adding widgets. They end with the widget, the project or the next measurement and are never saved.

## Acceptance and evidence matrix

| Requirement | Baseline / gap | Required test evidence (not run) |
|---|---|---|
| 001/003 | Header, NAME, Request, DM1/DM2 parser present | Existing round-trip and malformed fixtures plus route and ordinary sender inventory. |
| 002/006 | Passive BAM/directed TP present; exact source frames and the reason of incomplete transfers present, with tests | Multi-sender, rewind, hold, ACK, abort, timeout, loss, 1785 bytes; exact constituent frame IDs or explicit unavailable; no guessed associations. |
| 004/007 | Both widgets on the common catalog and the shared monitor and their requests and Open Diagnostics present, with tests; open: native check | Shared monitor survives widget changes, independent instances; stale grant, route, project/replay generation and hidden-widget repaint tests; no TX. |
| 005/008 | PGN-aware Core DBC catalog; PGN matching, reassembled transport payloads and control and diagnostic PGNs in the normal Trace present, with tests | PDU1/PDU2 lookup, source priority, same PGN different routes, missing/ambiguous resources, logical payload decode, normal mixed Trace, exact source navigation after eviction, raw unchanged. |
| 009 | Requests from the generator and a virtual ECU that answers present, with tests; open: address claim, hardware | Exact request encoding (PGN 59904, 3 little-endian bytes), numeric and DBC selection, source claim/conflict, invalid PGN, addressed/global, explicit cyclic read, deny unknown/unsafe cyclic, cancellation and no restore/duplicate start. |
| 010 | Requests for DM1 and DM2 and clearing with DM3, DM11 and DM22 for one ECU present, with tests on a virtual ECU; open: real ECU | Virtual ECU positive/negative/busy/denied/timeout, DM22 own control response, wrong target/SPN/FMI/list/generation, reset acknowledgement not a cleared observation, DM2 independent, no request/TP response on foreign route. |
| UX/PLG/GIT/TX | Shared contracts already exist in increments | Native keyboard/focus, non-color status, both themes/densities, 100/150/200% DPI, narrow/wide dock, save/reopen/worktree isolation, no permissions in project, Stop all and measurement stop even when hidden. |
| DEV-009 / NET-014 | Bounds present, multi-widget budgets/SDK qualification open | Same-route decoder count remains one per compatible authorization scope; compare 0/1/2/4/8 views, queues, CPU, RSS, GUI responsiveness and loss under accepted reference load. No public SDK freeze before NET-014. |

Protocol references for implementation validation: [Linux J1939](https://docs.kernel.org/networking/j1939.html), [UNECE historical J1939-73 reproduction](https://unece.org/fileadmin/DAM/trans/doc/2006/wp29/WP29-140-06e.pdf), [ISOBUS DM22 PGN](https://www.isobus.net/isobus/pGNAndSPN/2055?PGNAndSPN_sort=spn&type=PGN). These are orientation, not current normative SAE conformance evidence. Confirm applicable SAE revision and ECU behavior before hardware qualification. API documentation comments in English. Use AGENTS.md Rustfmt, Clippy, build, test and exact-revision CI gates. No tests were executed in this design increment.
