# DEV-032 message timing analysis increment

Status: implementation in review; DEV-032 remains In Progress. No requirement status promotion.
Branch: `feat/DEV-032-message-timing`. Baseline: `05f5e4f`.

## Scope and traceability

REQ-CAN-013 and REQ-TIME-001/002/003 motivate a bounded per-message timing analysis consumer, alongside the existing channel counters and bus-load estimate. This increment supports the CANalyzer replacement priority of message statistics. It does not revise the canonical requirement scope or the post-v1 generator decision.

| Evidence | Implementation | Fixture (pending CI) |
|---|---|---|
| Source/channel, ID width, direction, format and remote identity | MessageKey | source_channel_direction_and_wire_identity_are_distinct |
| Min/max/mean, population standard deviation and peak-to-peak jitter, expected-period deviation | PeriodStatistics, MessageTiming | known_periods_jitter_and_timeout |
| Timeout status uses comparable source-local ticks, not UI refresh or wall time | MessageTiming::timeout_state | known_periods_jitter_and_timeout |
| Loss, clock discontinuity and regression fence adjacent samples | mark_gap, mark_channel_gap, observe | gap_does_not_invent_a_period_or_timeout; clock_changes_and_regressions_fence_periods |
| Rational tick resolution, delta before floating-point conversion | delta_ns | fractional_ticks_preserve_subnanosecond_periods |
| Fixed configured key count, allocation-free observation | MessageTimingMonitor | invalid_config_and_bounded_storage |

## Integration contract

A session-owned analysis consumer constructs a bounded set of message keys from the applicable network definitions or explicit selection. The desktop also adds J1939 senders while observing (see below). DBC cycle times, where present and validated, become optional expected periods. Timeout policy is explicit and independent of nominal period. Deliver ordered, unique observations, before display filtering. Deliver loss fences before the next observation; if scope is unknown, fence all rows. Use a new monitor on measurement generation changes, replay seeks or incompatible configuration revisions. Do not query timeout status with an unrelated clock. For a live source that cannot supply a comparable current timestamp, report Unknown, not a timeout. No timeout before the first valid observation or after a gap until reanchored.

No per-frame allocation or payload copy; storage scales with configured keys, not measurement length. A consumer that adds keys while observing (`MessageTimingMonitor::add`) must bound them. Counters saturate; numeric period statistics are floating-point approximations of source-local tick differences. Prior valid periods survive gap fences, but no period bridges them. This is observation timing, not proof of missing physical transmissions or clock synchronization. No automatic discovery, histograms, missed-message estimation, or bus-load changes in this increment.

## Offline command

```sh
canexus-cli message-timing capture.asc 0 0 123 standard rx classic 10 15
```

This selects source 0, logical channel 0, standard ID 0x123, RX classic data frames, nominal period 10 ms and timeout 15 ms. The existing streaming readers support ASC, BLF, MDF4 and PCAPNG files. Output gives observation count, valid-period statistics, skipped items, discontinuities and timeout status at the last observed frame on the selected route (not wall clock or file end). No matching frame, skipped input or discontinuity returns nonzero. Reader-visible skipped items fence the monitor; unknown upstream losses cannot be inferred. Three process fixtures cover known timings, skipped input and invalid/missing identity. No input modification or hardware access.

## DBC cycle-time binding (2026-12-14)

`statistics::dbc_timing::dbc_timing_configs` turns every message of a `DbcImport` with a validated `GenMsgCycleTime` into a `TimingConfig` for one route (source, channel) and direction, ordered by identifier (standard before extended), at most 4096 messages. The cycle time is the expected period. The timeout is explicit and never implied by the period (`TimeoutPolicy`): `None` (default), `CycleMultiple { percent }` (100–100 000 % of the cycle time, exact integer nanoseconds) or `Fixed(duration)`. Messages without a cycle time are not selected; a payload length over 8 bytes selects CAN FD, otherwise classic data frames, so a classic-length message sent as FD is not matched. Errors: `NoCycleTimes`, `TooManyMessages`, `InvalidPercent`, `ZeroTimeout`.

```sh
canexus-cli message-timing capture.asc 0 0 rx --dbc network.dbc --timeout-percent 150
```

prints `messages=N skipped=S` and one line per selected message with name, identifier, format, expected and timeout period, observations, period statistics, mean deviation from the cycle time and the timeout state at the last frame of the route. Exit codes follow the single-message form (1 for skipped input, discontinuities or no observation of any selected message; 2 for usage, DBC or policy errors). Tests: core unit `multiples_are_exact_integer_arithmetic`, integration `tests/dbc_timing.rs` (4) and CLI process tests `dbc_cycle_times_select_messages_with_an_explicit_timeout_policy`, `dbc_form_rejects_bad_policies_and_dbcs_without_cycle_times`.

## Live desktop binding (2026-12-14)

The Bus Statistics panel has a **Message timing** section for the running (and last stopped) live measurement. `canexus-studio/src/msg_timing.rs`:

- The UI offers the current DBC priority set and a timeout choice (Off — default —, 1.5×, 2× or 3× the cycle time) to the capture through a revisioned `TimingRequest`; only a changed set key or choice publishes a new revision, and the capture thread applies it at the next statistics tick with new monitors (no statistics carry across a configuration change).
- The capture thread's `TimingCollector` (inside `BusStatsCollector`, one per session) builds one bounded `MessageTimingMonitor` per observed channel, at most eight channels and `MAX_DBC_TIMING_MESSAGES` keys in total. Since 2026-12-23 further senders of a J1939 message are added with their first frame, at most `MAX_SENDER_ROWS` in total; see [DEV-046](DEV-046-j1939-integration.md#cycle-time-per-sender-2026-12-23). Selection follows the DEV-035 catalog: per channel, the highest-priority enabled DBC whose scope applies claims an identifier; a claim without a cycle time hides lower-priority cycle times. Keys use the declared payload length (as the core helper); only received frames are timed, transmit echoes are not.
- Every delivered batch is observed before any view filtering. Cumulative upstream (ingest rejection, delivery drop) and relay loss fences every stream before the next observations and after each publish pass; the affected channel is unknown, so all streams are fenced.
- The timeout state is evaluated at the newest frame of the same channel (same source clock), never with the host clock. A channel that falls completely silent keeps its last state — documented limitation.
- The panel shows status (received / in timeout / why nothing is timed), loss fences, truncation, a filter (name, DBC, ID) and at most 200 rows, timeouts first and never-seen rows last.
- The desktop DBC library now keeps the validated `GenMsgCycleTime` per message (`DbcMessageRef::cycle_time`); the built-in demo DBC declares 300 ms for `EngineStatus` and `FdSensorBlock`, matching the virtual cadence (4 fixtures × 75 ms).

Tests: `msg_timing::tests` (8: period statistics, timeout at the newest channel frame including the equality boundary, loss fences, catalog priority/scope/enable, revisions, unconfigured/TX, demo cycle times, text helpers), `bus_stats_panel` ordering/status tests and the extended both-theme/both-density render, and the capture integration test `virtual_capture_times_demo_dbc_messages_against_their_cycle_time` (virtual capture, demo DBC, 300 ms mean, 600 ms limit, totals after Stop).

Not covered (live increment): per-message policy overrides, persisted timeout choice, a native GUI walkthrough and real hardware timing comparison.

## Replay binding (2026-12-14)

An open offline recording (PCAPNG, ASC, BLF, MDF4) feeds the same table when no live measurement runs; the section reads **Message timing (replay)**. The replay worker's `OfflinePlayer` owns a `TimingCollector::for_replay` that follows a per-session `TimingRequest` (same DBC set and timeout choice as live) and observes every emitted frame in replay order before view filtering. A seek or range change restarts every stream (`TimingCollector::restart`), so no period spans a jump; a loop wrap moves the source clock backwards, which the core monitor fences. The table is published at the replay publication interval, only when it changed. Closing the recording clears a replay table; a starting live measurement replaces it.

Tests: `offline_source::tests::replayed_frames_are_timed_against_dbc_cycle_times_and_seek_restarts` (real PCAPNG fixture, 256 ms period against a 250 ms cycle time, timeout at the newest channel frame, no republish without change, seek restart), `msg_timing::tests::restart_discards_streams_but_keeps_the_configuration`.

**Copy table** copies every matching row (not only the 200 drawn) as tab-separated text with a header, durations in milliseconds, plus DBC and gap count (`copied_timing_table_holds_every_matching_row_with_a_header`).

Reader skip fencing (2026-12-15): the core `ReplayEngine` reports, per poll, the batch offsets of frames that directly follow one or more skipped invalid packets (`last_poll_gaps`, bounded by the batch size, cleared by a seek, range change or wrap). The player fences every timing stream right before such a frame (`TimingCollector::note_gap`), so no period spans an unreadable record; each skip counts as one fence, and the replay section reads "Skipped unreadable records restarted the periods N time(s)". Tests: core `replay_engine::skipped_packets_mark_the_following_frame_of_a_poll` (offset inside a batch, mark carried to a later poll, cleared by seek) and desktop `offline_source::tests::replay_timing_never_spans_a_skipped_record` (two 256 ms periods instead of a spanning 512 ms one, one fence, one discontinuity). Truncated tails end the replay and need no fence.

Not covered: no native GUI walkthrough.

## Column sorting (2026-12-15)

Every column header of the Message timing table sorts the table: the first click ascending, the second descending, the third returns to the default order (timeouts first, never-seen messages last). Rows without a value (no period yet, no cycle time, never seen for Timeout) stay last in both directions, and equal values keep the default order. Names compare case-insensitively without allocation; the sort is view state of the panel (egui memory), independent of the filter, and **Copy table** uses the same order. Sorting re-runs over at most `MAX_DBC_TIMING_MESSAGES` rows per frame. Tests: `bus_stats_panel::tests::timing_columns_sort_both_ways_with_empty_values_last`, `header_clicks_cycle_ascending_descending_default`; the existing theme/density render test draws the clickable headers. No native GUI walkthrough; the sort is not persisted across restarts.

## Last 10 or 60 seconds (2026-12-29)

REQ-TRACE-041, [DEV-DEC-152](DECISIONS.md). **Period** beside Timeout chooses which frames count: **Since start** (default), **Last 10 s** or **Last 60 s**. It applies to Received, mean, shortest and longest period, jitter and deviation, to sorting and **Copy table**, and to the message timing in the Trace. A disturbance shows there that the values since the start hide.

- The capture always keeps all three, so a change starts nothing again and also works after Stop and in a replay. The timeout, the gaps and "messages received" stay those of the whole measurement.
- The last seconds end with the newest frame of the channel, on its own clock, not with the wall clock. They consist of 20 slots, the running one included, so "10 s" is the last 9.5 to 10 s.
- After a repeated replay or with another clock they start again. No period spans a loss, but the frames before it still count.
- Cost: about 3.3 KB per received message and, in one run of a release build in a cloud container, 95 ns instead of 49 ns per timed frame.

Core: `MessageTimingMonitor::with_windows` and `recent`. Tests: `a_window_holds_exactly_the_last_frames` (compares every step with a direct calculation), `a_window_starts_again_with_another_or_earlier_clock`, `the_last_seconds_show_a_disturbance_that_the_totals_hide`.

## Between the Trace and the statistics (2026-12-29)

REQ-TRACE-040, REQ-TRACE-044 (partial), [DEV-DEC-158](DECISIONS.md).

- **…** beside a message leads to its frames in the Trace: **Newest frame in Trace**, for a message in timeout the last one before the gap, and **Longest period in Trace**, the frame that ended the longest period within the chosen Period.
- **Show in Bus Statistics** in the row menu of a Trace shows the timing of that message. It also finds the widget on another page and adds it if there is none. A message that is not timed says why.
- The message of the frame selected in the Trace is marked in the table.
- The Trace is found as for a jump from a plot: a chronological one without filters, also behind another tab or on another page. New for both: if every Trace shows only the latest frame per message, one of the current page changes to chronological order. A Trace with filters or a sort order stays as it is.
- In a replay the frames are those of the Trace, also in a file joined from several, where the Trace gives repeated numbers new ones (`replay_timing_never_spans_a_skipped_record`).
- Only frames in the retained history can be shown; otherwise the table says so.

Tests: `known_periods_jitter_and_timeout`, `a_timed_message_shows_its_newest_and_its_slowest_frame`, `the_bus_statistics_and_a_trace_lead_to_each_other`, `a_view_of_the_latest_frames_can_list_every_frame_unless_filtered_or_sorted`.

## Messages without a cycle time (2026-12-29)

REQ-TRACE-041 (partial), [DEV-DEC-159](DECISIONS.md). Bus Statistics, and the message timing in the Trace, cover every received data frame, not only the messages with a cycle time in the DBC.

- A message without a cycle time, or in no DBC, gets its row with its first frame: count, periods and jitter, but no deviation and no timeout. "not in a DBC" stands for a missing name.
- At most 1024 such messages over all channels; more are reported. They do not take the place of messages with a cycle time or of J1939 senders.
- Remote frames and transmitted frames are not timed.
- A frame in another format than its DBC message declares has a row of its own, too.

Tests: `messages_without_a_cycle_time_are_timed_from_their_first_frame`, `virtual_capture_times_demo_dbc_messages_against_their_cycle_time`.

## A section of the Trace (2026-12-29)

REQ-TRACE-041, [DEV-DEC-162](DECISIONS.md). Select the first and the last frame in a chronological Trace (Ctrl+click, also far apart, or Shift+click) and choose **Timing of the selected section** in the row menu. Bus Statistics then shows count, periods, jitter, deviation and timeout of every message in this section.

- All frames from the first to the last one count, also those that the filters of the Trace hide.
- The section is read from the retained history, in memory and on disk, in the background. It works during a measurement, after Stop and in a replay; in a replay it covers the frames shown since the last jump.
- **Period** does not apply to a section. Another **Timeout** or a changed DBC measures it again. **Newest frame in Trace** and **Longest period in Trace** lead to frames of the section.
- **Back to the measurement** shows the values of the measurement again. The section ends with a new measurement or a jump of the replay.
- No period spans missing frames. If the first frames are no longer in the history, or the disk history cannot be read, the table says so. In a replay of files joined into one, their messages are not told apart, which it says too.
- The message timing in the Trace stays that of the measurement.

Code: `timing_section.rs`. Tests: `a_section_is_timed_like_a_measurement_of_only_its_frames`, `a_section_reaches_from_the_disk_into_the_ram`, `no_period_spans_missing_frames`, `a_section_follows_the_settings_and_ends_with_its_measurement`.

## Remaining product gates

- Live and replay consumer binding, including replay reader-skip fencing: see above.
- DBC cycle-time interpretation: `DbcMessageMetadata::cycle_time` provides the validated `GenMsgCycleTime` period (1 ms – 1 h; 0, missing or out of range gives none) since 2026-12-14; bound to the offline consumer with an explicit timeout policy (above). Per-message policy overrides, independent display sorting/filtering and native statistics window remain open.
- Native Windows/Linux workflow and real hardware timing comparison; sustained reference-rate benchmark.
- Rustfmt, Clippy, workspace build/test and exact-head CI must pass before merge.

Local toolchain unavailable in this chat; no local Rust test, formatter, build or Clippy run claimed. Existing requirements and DEV-032 lifecycle remain unchanged; integrate STATUS/BACKLOG evidence after CI and merge, avoiding parallel edits.
