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

A session-owned analysis consumer constructs a fixed set of message keys from the applicable network definitions or explicit selection. DBC cycle times, where present and validated, become optional expected periods. Timeout policy is explicit and independent of nominal period. Deliver ordered, unique observations, before display filtering. Deliver loss fences before the next observation; if scope is unknown, fence all rows. Use a new monitor on measurement generation changes, replay seeks or incompatible configuration revisions. Do not query timeout status with an unrelated clock. For a live source that cannot supply a comparable current timestamp, report Unknown, not a timeout. No timeout before the first valid observation or after a gap until reanchored.

No per-frame allocation or payload copy; storage scales with configured keys, not received identifiers or measurement length. Counters saturate; numeric period statistics are floating-point approximations of source-local tick differences. Prior valid periods survive gap fences, but no period bridges them. This is observation timing, not proof of missing physical transmissions or clock synchronization. No automatic discovery, histograms, missed-message estimation, or bus-load changes in this increment.

## Offline command

```sh
canexus-cli message-timing capture.asc 0 0 123 standard rx classic 10 15
```

This selects source 0, logical channel 0, standard ID 0x123, RX classic data frames, nominal period 10 ms and timeout 15 ms. The existing streaming readers support ASC, BLF, MDF4 and PCAPNG files. Output gives observation count, valid-period statistics, skipped items, discontinuities and timeout status at the last observed frame on the selected route (not wall clock or file end). No matching frame, skipped input or discontinuity returns nonzero. Reader-visible skipped items fence the monitor; unknown upstream losses cannot be inferred. Three process fixtures cover known timings, skipped input and invalid/missing identity. No input modification or hardware access.

## Remaining product gates

- Consumer binding to live and replay data, including loss and generation fencing.
- DBC cycle-time interpretation: `DbcMessageMetadata::cycle_time` provides the validated `GenMsgCycleTime` period (1 ms – 1 h; 0, missing or out of range gives none) since 2026-12-14; binding it to the timing consumer and an explicit per-message timeout policy remain open; independent display sorting/filtering and native statistics window.
- Native Windows/Linux workflow and real hardware timing comparison; sustained reference-rate benchmark.
- Rustfmt, Clippy, workspace build/test and exact-head CI must pass before merge.

Local toolchain unavailable in this chat; no local Rust test, formatter, build or Clippy run claimed. Existing requirements and DEV-032 lifecycle remain unchanged; integrate STATUS/BACKLOG evidence after CI and merge, avoiding parallel edits.
