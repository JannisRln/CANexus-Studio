# Trace Jump to Live increment

Scope: partial DEV-025 single-window parity / DEV-008 navigation; no task closure.

Baseline: main `d48d23d87f27f0ec0d60fc97f6b495005d20f1f6`. Workspace and desktop runs 47299076426 and 47299076593 completed successfully on that baseline only. Open PRs #99, #103, #105–#110 did not modify the desktop source at inspection.

| Requirement | Implementation | Evidence / status |
|---|---|---|
| REQ-TRACE-054 (Proposed), ADR-009 live navigation | Each Trace panel exposes Jump to Live. Switches that panel to ascending chronological sequence and requests a one-shot scroll to the latest matching row. Retains filters and Fixed-mode settings. Resumes the current shared frozen display without restarting capture. | Two Rust state/integration tests and native X11/Windows keyboard assertions passed at exact head `00cfa0a`. Partial only. |
| REQ-TRACE-018, REQ-ARCH-028 | Other Trace panel's mode, sort, filter and selection are not changed. The existing display freeze is shared. | State test and X11 simultaneous-view navigation assertion passed in exact-head CI. Partial. |
| REQ-UX-007 | Standard focusable egui button with distinct comparison accessibility name. | Windows keyboard/UIA and X11 AT-SPI preference workflows passed at exact head. |

The operation is view-only. A retained filter may exclude the latest captured frame; Jump to Live follows the latest matching frame, not an unfiltered stream. The button restores chronological ascending sort on the selected panel; its Fixed settings are preserved. The current global freeze resumes both views, which is an existing architectural limitation. No changes to Core, capture lifecycle, shared backlog or CI configuration.

Initial exact-head CI (47302765475) failed Rustfmt on the new capture assertion; both project-state jobs passed. The reported formatting correction is committed. Desktop run 47302765375 was cancelled by subsequent pushes. Exact-head `00cfa0a` passed [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306152395) and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306152759) on Windows and Linux after the #114 fixture reconciliation. Windows logged “Jump to Live resumed the view without stopping capture.” Merged as `9562e83` with the same tested tree; exact-main [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306855881) and [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47306855932) passed.

Remaining gates: full native scroll and focus acceptance on Windows/X11/Wayland beyond the automated fixtures, manual scroll/search/sort auto-follow pause, unseen count, independent display pause, native floating lifecycle (DEV-022), full screen-reader/scale acceptance, large bounded asynchronous queries and performance profile (DEV-008/009), and full DEV-024/025 cutover. No local Rust compiler, rustfmt or subagent available in this session. Do not mark requirements Verified or tasks Done before exact-head and main evidence.


## Wall-clock mapping for Absolute time (REQ-TRACE-015)

Scope: partial DEV-008 / REQ-TRACE-015; no requirement status change. Local tests only (no CI run claimed).

Design. `TimeOrigins` (first frame per clock domain and resolution, already published in the snapshot) now stores a `WallClock` next to each origin: an anchor tick, the Unix time of that tick and a `WallSource`. Absolute time is `anchor_unix + (ticks - anchor_tick) x resolution` (signed), so earlier frames work and every view shows the same value. No mapping, a foreign clock domain or resolution, or a `Discontinuous` timestamp shows `n/a`.

| Source | Mapping | Accuracy claim |
|---|---|---|
| Live capture (virtual and Vector) | `SystemTime::now()` taken by the capture worker when it takes the batch holding the first frame of a clock domain, once per domain per capture epoch | Host-estimated: error includes driver and queue latency up to the worker dequeue (typically milliseconds, not bounded; a backlog adds to it). Not a bus-time measurement. Relative precision stays the source precision. |
| BLF import | Header measurement start (`SYSTEMTIME`, read as UTC) | As recorded; not verified. Zero start means none. |
| MDF4 import | `##HD` start time; if `time_flags` bit 0 (local) and bit 1 (offsets valid) are set, UTC = value - (tz + dst) minutes; local without valid offsets is shown as written like ASC | As recorded. Zero means none. |
| ASC import | `date` line, English layouts only | No zone in the file: shown as written, never shifted by the UTC/local option, labelled "logger's local time". |
| PCAPNG replay (own recordings or others) | Packet timestamp of the first frame, if at or after 2000-01-01 | CANexus recordings store the host-estimated live mapping. Values below the floor are treated as not real. |

ASC uses only the first `date` line before any frame. CANexus-written PCAPNG carries the host-estimated live mapping, which the tooltip says. A host whose zone cannot be resolved is labelled "UTC (local zone unavailable)".

Files with a start before 2000-01-01 (writer placeholders such as CANexus ASC `date` default and zero BLF `SYSTEMTIME`) count as having none. Imports pass the start to the player (`ImportWall`); the temporary PCAPNG still stores ticks as time, so it is never mistaken for a wall clock.

Not used: Vector `timeStampSync` is a hardware sync flag, not a mapping to UTC, and no NTP/PTP or cross-device sync is inferred. Two live clock domains each get their own host reading, so their absolute values must not be compared more precisely than that latency.

Display. Local zone is the default per view, `UTC` checkbox per view (persisted with the view preferences as `time_utc`). The local offset comes from `chrono` (`default-features = false`, features `clock` and `std`; MIT OR Apache-2.0, pulls `iana-time-zone` and OS bindings) and is resolved per displayed timestamp, so DST transitions are followed. No subprocess is started. If the OS zone cannot be resolved, chrono yields UTC and the label then reads local, UTC+00:00. There is no `cargo-deny` or license allowlist in the repository; `packaging/package.py` inventories licenses from locked Cargo metadata, so the new crates appear in `THIRD-PARTY.txt` automatically. The cell tooltip (Absolute mode) and the Inspector state mapping source, zone and uncertainty.

Core additions: `interchange::civil_to_unix_ns`, `BlfSystemTime::unix_ns_utc`, `Mdf4Header::start_unix_ns`, `AscReader::start_naive_unix_ns`.

Tests: mapping arithmetic (forward, negative offsets, midnight/year rollover), unknown domain/resolution/discontinuous, fixed-offset zone formatting independent of the host TZ, once-per-domain origin reading (unit and virtual capture), start-time extraction per format with fixtures, n/a without start time, PCAPNG replay mapping. Open: native verification on Vector hardware and on Windows.
