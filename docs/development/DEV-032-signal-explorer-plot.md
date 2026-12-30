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

## Bars and thresholds in the Numeric Display (2026-12-30)

REQ-VIEW-002.

- **Bars** in the toolbar shows a bar beside each value. Its range comes from the database (DBC) or from the limits of the ECU variable in the project, there in the unit of the shown value. A signal without either has no bar.
- **Scale and thresholds…** in the menu of a signal sets another range and up to four thresholds: error below, warning below, warning above, error above. A value at a threshold is still inside.
- A value beyond a threshold is colored, and the column State says which one, for example "Above 6000". This works without the bars too. The heartbeat still says only whether values arrive.
- Old values and those of a stopped measurement are gray and pass no threshold. A value outside the range fills the bar to its end; the hint says so.
- The bar starts at zero if the range has it, otherwise at the start of the range.
- Scale and thresholds are saved with the signal in the project. Whether the bars are shown is personal. The Calibration Table has no bars: it shows stored values and the limits of the project.

Thresholds are only a display. A trigger is what records or stops something at a limit.

Code: `value_scale.rs`, `value_table.rs`. Tests: `value_scale::tests`, `a_numeric_display_shows_bars_with_the_scale_of_each_signal`.

## XY Plot (2026-12-30)

REQ-VIEW-004; [DEV-DEC-172](DECISIONS.md). The widget **XY Plot** draws signals over another signal instead of over time.

- The first signal is the X axis. **Use as X axis** in the menu of another signal changes that. Signals are added, moved and removed as in Graphics.
- Signals with the same unit share a scale. Each other unit has its own area above the same X axis.
- **Pairs** sets which X value belongs to a sample of Y: the one on the line between the X samples before and after it, or the last one before it, for a gear or a state.
- X has no value in a gap of its samples. The largest gap is three intervals of X, or a number the user sets. Y samples in such a gap are left out, and the line is broken there.
- Each signal says how many pairs it has, how far they are apart at most, how many samples were left out, and whether older ones are no longer in memory.
- A signal of another clock than X is not drawn, and its line says so.
- **Last** limits the plot to the newest seconds. The large point is the newest pair. **Line** joins the points in the order of time.
- The pointer on a point shows both values, the time and how far the nearest X sample is. A double-click shows the frame of Y in the Trace. The wheel zooms, dragging moves the area, **Fit** shows everything again.

Signals and rules are saved in the project; time range and line are personal. If a signal arrives on several channels, one of them is drawn; a binding to a channel chooses it.

Not included: measured values of an area, and a selection of points.

Code: `xy_plot.rs`. Tests: `xy_plot::tests`, `an_xy_plot_draws_the_other_signals_over_the_first`.

## One time in all plots (2026-12-30)

REQ-WORK-006. While the pointer is in a Graphics widget, all other visible plots show the same time, also those in other windows:

- Graphics draws its cursor there, and its legend shows the values of that time. A plot that does not show this time keeps its latest values, and one with a pinned cursor keeps that.
- The XY Plot marks the point that holds at this time in each area. It marks none where the pair was left out.
- A point under the pointer in an XY Plot gives its time to the other plots in the same way.

With a pinned cursor, the others follow the pinned time while the pointer is in that plot. When the pointer leaves, they show the latest values again. All plots use the one time axis of the signal store; samples of several clocks are named in the plot as before.

**In all plots**, beside the measurement cursors A and B, makes them the same in all Graphics widgets: each shows the values between them for its signals, and A and B can be dragged in any of them. It is off at first and not saved.

Not included: the visible time range stays with its plot, and the XY Plot does not show A and B.

Code: `ProjectGraphics::pointer` in `signals.rs`. Test: `plots_show_the_time_under_the_pointer_of_another_plot`.

## Values at the cursor (2026-12-30)

REQ-VIEW-007. Graphics shows the value of the last sample before the cursor; it never invents one between two samples. The hint of a value in the legend says how long before the cursor this sample is and when the next one comes.

If another sample was due before the cursor, the signal has a warning sign: "No sample here: the value is 2.4 s older than the cursor". It uses the same limit as for stale values: the cycle time of the message where it is known. With a cursor, the warning no longer says whether values arrive now.

Code: `AtCursor` in `plot.rs`. Test: `frame_for_demo_signals_has_bounded_traces_legend_and_cursor_readout`.
