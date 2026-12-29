# DEV-032 Signal Explorer and Plot (desktop vertical slice)

First increment of DBC import -> decoding -> signal store -> plot in the egui desktop (`crates/canexus-studio`). Requirement statuses are unchanged; REQ-SIG-003/004/008/009 and REQ-DBC-002/003/008 stay Proposed, REQ-PLOT-002 stays Proposed.

| Requirement | Implementation | Tests |
|---|---|---|
| REQ-DBC-002/003 | `dbc_library.rs`: background import (`DbcLoadJob`), message enumeration through a probe interpretation (the core source has no iterator), per-channel `DbcCatalog` built by `build_catalog`. | `dbc_library::tests` |
| REQ-DBC-008 | Several DBCs, priority order (up/down), enable flag, scope "all channels" or one channel; hidden (shadowed) messages are flagged in the tree. | `priority_order_decides_collisions_per_channel` |
| REQ-SIG-001/003/004 | `signals.rs`: DBC -> message -> signal tree, virtualised rows, incremental multi-token search over ID, names, unit and value labels, type/mux/value-table details. | `incremental_search_*`, `tree_shows_*`, `mux_info_*`, `row_cap_*` |
| REQ-SIG-008 | DBC path shown in header and signal tooltips; files are read only. | manual |
| REQ-SIG-009 | `signal_store.rs`: sample = time, physical, raw, label, validity; fresh/stale by data-time age (`STALE_AFTER_S` = 1 s). | `stale_and_fresh_classification`, `truncated_payload_*` |
| REQ-PLOT-001 | `plot.rs`: shared time axis, wheel zoom, drag pan, follow-live, reset/fit, cursor with value/label readout, overlay (`F`) or lanes (`B`), resizable legend left or right of the traces. | `zoom_*`, `follow_view_*`, `legend_*`, `b_and_f_keys_*`, `frame_for_demo_signals_*` |
| REQ-PLOT-002 | `decimate`: first/min/max/last per pixel column (at most 4 x width points per signal). | `decimation_preserves_column_minimum_and_maximum_and_is_bounded` |
| REQ-ARCH-013 | Acquisition threads only copy a batch into a bounded queue with `try_send` (no-op when nothing is selected); a `signal-decode` thread decodes selected signals only. | `full_queue_drops_*`, `hub_decodes_off_thread_*` |

## Design

- Hooks: `capture.rs` offers each delivered batch next to the recorder tap; `OfflinePlayer::poll` offers replayed frames and resets the store on seek. Only the active origin (live or replay) is decoded; switching clears samples. A new capture or replay source also resets.
- Bounds: 32 signals per display, 16384 samples each, 64 queued chunks, 16 DBC files, 20000 tree rows. Counters: queue-dropped frames, ring-evicted samples, decode errors (stored as invalid samples), out-of-order frames, clock mismatches.
- Time is seconds since the first frame of the epoch in one clock domain; other domains are counted, not plotted.
- Channel scope: the selection names a signal; one series is created per observed (source, channel), so frames of different channels never interleave (REQ-DBC-008). The Explorer lists each bus as `@srcN/chM`; at most 64 series.
- Replay time is the recording timeline relative to its start, so it stays stable across seeks. Samples older than 1 s of data time or an idle source (wall clock) are stale.
- Non-finite and invalid samples are gaps in the plot and excluded from the y range. Visible windows are copied out of the store lock before decimation. The decode thread is joined when the hub is dropped.
- Layout: `Signals` and `Plot` are new panel ids; older layout files without them still load (test), panels can be shown from the toolbar. The default layout adds a bottom row (30% height).
- Demo DBC (`DEMO_DBC`, fabricated) matches virtual fixture IDs 0x123 (ch 0), 0x1ABCDE (extended FD, ch 1, multiplexed) and 0x456 (remote frame, never decodable). The virtual capture sends constant payloads, so demo plots are flat lines.

## Limits and follow-ups

- Decimation scans at most the ring capacity per series per frame (outside the store lock); a block min/max pyramid would make it independent of history.
- No history before a signal is selected; no second cursor, no per-signal axes with ticks; selection and plot state are not persisted.
- Messages are enumerated by scanning `BO_` lines; a core iterator would remove this.

## Favorites and recently used signals (2026-12-29)

REQ-SIG-004 (favorites), REQ-SIG-012; [DEV-DEC-157](DECISIONS.md). The star of a signal makes it a favorite.

- The star is in the Signal Explorer (DBC, CANopen, computed signals and ECU variables that are measured) and in every **+ Signal** list, there also for all variables of an ECU.
- The Signal Explorer lists the favorites above everything else, with their values. The search applies to them too. They can be shown and dragged like any other signal.
- **+ Signal** has the choice **Favorites**: the favorites, then the last 20 signals added to a display, a formula or a trigger.
- A favorite that the project does not have now, for example because its database is switched off, stays in the list and says so.
- Each project has its own lists. They are a file in the state directory of the user (`signal-favorites`), never in the project. Two windows with the same project do not overwrite each other's favorites. At most 500 favorites.

The favorite variables of the Symbol Explorer are kept in the same way (`symbol-favorites`), up to 1000 per project and by the name the list shows, so they stay with a new build of the firmware. All Symbol Explorers of a project share them. If several source files define a variable of that name, all of them are listed. A name that the firmware does not have now is kept, but not listed. Code: `symbol_favorites.rs`.

The favorite objects of a CANopen device are kept the same way (`canopen-favorites`), up to 1000 per project, by channel name, node and object address. They stay with a new description of the device. The favorites of a description that is not assigned to a device last until another one is loaded. Code: `canopen_description/favorites.rs`.

Not included: favorite messages.

The Numeric Display and the Calibration Table show their signals in the order of the project. Before, the order after opening a project depended on which file was loaded first.

Code: `signal_favorites.rs`, `signals/favorites.rs`, `signal_picker.rs`, `project_record.rs`. Tests: `signal_favorites::tests`, `favorites_and_used_signals_are_offered_while_the_project_has_them`, `a_j1939_signal_from_the_trace_binds_the_observed_sender`, `explorer_drop_is_atomic_and_scoped_to_the_destination`.
