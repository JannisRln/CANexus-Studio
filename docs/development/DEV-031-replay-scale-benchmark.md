# DEV-031 replay scale benchmark (10M / 100M events)

Status: evidence for the DEV-031 open item "10M/100M-event timings". These are single-machine,
container measurements. They are **not** acceptance thresholds and say nothing about Windows,
other storage, cold caches or real hardware. No production code changed.

## Tool

`crates/canexus-core/examples/replay_scale.rs` (std only). Phases, each wall-clock timed:

1. `write`: deterministic mixed fixture (about 1/3 FD up to 64 bytes with varied BRS/ESI, classic
   with occasional RTR, 4 channels, standard/extended IDs, strictly increasing timestamps) written
   through the real `RollingRecorder` (segment rollover, per-segment `sync_all`, completion marker).
   Includes fixture generation and batch admission.
2. `index_build`: cold `SegmentSet::build_index` (default `IndexConfig`, stride 1024).
3. `index_rebuild_save` (cache miss: rebuild plus atomic save through `load_or_rebuild_set`, so
   save cost is roughly this minus `index_build`) and `index_load` (cache hit). The loaded index
   must equal the built one, not be stale, and pass `verify_frames`.
4. `seek_1000`: 1000 seeded random seeks through `ReplayEngine` (batch of one, `Speed::Unbounded`);
   latency is seek plus the poll that yields the first frame. Each result must be the expected
   ordinal and timeline. Untimed edge checks: before start, last frame, past the end.
5. `replay_unbounded`: full replay with batch 4096; only `poll` calls are timed. Verification
   (frame count, ordinal and timeline of every frame, XOR content digest equal to the written one)
   runs outside the timed region.

Peak RSS is the cumulative process `VmHWM` (Linux), sampled after each phase; `n/a` elsewhere.
Reads come from the page cache, except where the recording exceeds RAM (see 100M). The run fails
(non-zero exit) on any verification mismatch. Output is a table plus one JSON summary line.

```
cargo run --release -p canexus-core --example replay_scale -- \
  [--events N] [--segment-bytes B] [--dir PATH] [--keep] [--seed S] [--stride N]
```

Defaults: 1,000,000 events, 64 MiB segments, system temp dir, deleted afterwards unless `--keep`.

## Environment

- Intel(R) Xeon(R) Processor @ 2.10GHz (container CPU model string), `nproc` = 4, 15 GiB RAM,
  Linux 6.18 (Firecracker-style VM), virtual disk `/dev/vda`, release profile, rustc via the
  workspace toolchain, `CARGO_TARGET_DIR=/home/user/target-bench`.
- Command lines (seed 0x43414e45585553, 64 MiB segments, `--dir /home/user/bench-tmp`):
  `replay_scale --events 1000000`, `--events 10000000`, `--events 100000000`.

## Results (one run each)

| Events | Segments | Bytes on disk | write | index build | rebuild+save | load | seek p50 / p99 / max | replay | peak RSS |
|---|---|---|---|---|---|---|---|---|---|
| 1M | 3 | 182.7 MB | 0.77 s (1.30M ev/s, 227 MiB/s) | 0.22 s (4.46M ev/s) | 0.23 s | 0.6 ms | 118 / 243 / 396 us | 0.25 s (4.03M fr/s, 702 MiB/s) | 4.8 MiB |
| 10M | 28 | 1.86 GB | 6.34 s (1.58M ev/s, 280 MiB/s) | 2.60 s (3.85M ev/s) | 2.58 s | 5.5 ms | 120 / 251 / 278 us | 2.69 s (3.71M fr/s, 660 MiB/s) | 5.1 MiB |
| 100M | 279 | 18.66 GB | 55.6 s (1.80M ev/s, 320 MiB/s) | 34.8 s (2.87M ev/s) | 32.2 s | 62 ms | 202 / 1031 / 1921 us | 33.7 s (2.97M fr/s, 528 MiB/s) | 18.7 MiB |

Whole-process wall time: 10M 15.8 s, 100M 166.6 s (about 2 min 47 s, under the 3 minute budget;
disk use peaked near 19 GB and was removed afterwards). Persisted index size: 28 KB (1M),
283 KB (10M), 2.8 MB (100M). All runs verified: frame count equal to written, every frame in
order with expected timeline, content digest equal, all 1000 seeks returned the expected ordinal.

## Observations

- Throughput is flat from 1M to 10M, so no super-linear behavior in write, index, seek or replay
  was observed. The 100M slowdown (replay 4.0M to 3.0M fr/s, index build 3.9M to 2.9M ev/s) is
  consistent with the 18.7 GB recording exceeding the 15 GiB RAM page cache so reads partly go to
  the virtual disk; this was not isolated and is a hypothesis.
- Memory is bounded by the index, not the frame count: RSS stays about 5 MiB up to 10M and
  rises to about 18 MiB at 100M (97,872 index entries plus two copies of the set index held
  during the cache compare). No per-frame allocation or O(n^2) path was identified in the
  reader, index or segment code at these sizes; no hot-path fix is proposed.
- Seek latency is sub-millisecond at p50 (opens one segment file, jumps to the nearest index
  entry, scans at most one stride of 1024 frames); p99 grows to about 1 ms at 100M, plausibly
  from cold segment files.
- Index build is read-bound and single-threaded (about 0.5 to 0.8 GB/s warm).

## Limits of this evidence

Single machine, one run per size (no variance estimate), warm cache for 1M/10M, fixed 64 MiB
segments, synthetic uniformly spaced timeline, CAN-only fixture, no GUI, no Trace query, no
Windows. Do not derive acceptance thresholds from these numbers.
