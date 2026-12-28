# DEV-045 · Isolated Signal Engine and Studio integration

Scope: [Issue #501](https://github.com/JannisRln/CANexus-Studio/issues/501), REQ-XCP-UX-004/005/014/019, REQ-ELF-002/003. Starting point: PR #502 (`perf/signal-explorer-search`, head `d47b5d8`), whose commits are contained in this branch. Decision: [DEV-DEC-046](DECISIONS.md).

## Architecture

The Signal Explorer search was split out of the application in two layers.

| Crate | Role | Normal dependencies |
|---|---|---|
| `canexus-firmware-debug` | Lean, GUI-free ELF header/section/symbol reader, GNU build ID, DWARF catalog (`PreparedElfCatalog`), typed selectors (`SymbolKey`, `Step`) and incremental resolution (`selector::Cursor`). Extracted from `canexus-core::xcp`; Core re-exports it, so there is one implementation. | gimli, memchr, serde |
| `canexus-signal-engine` | Isolated engine: compact template index, string and type interning, hierarchy, lazy arrays, exact/prefix/literal/word/fuzzy/regex search, prefilters, parallel ranked search, incremental reuse, top-K, cancellation, generation-bound ids, memory budgets, persistent cache, highlighting. Standalone CLI example and benchmark harness. | canexus-firmware-debug, memchr, regex, regex-syntax, sha2 |
| `canexus-core` | Keeps the A2L helpers in `symbol_search` and re-exports the shared matcher (`Fields`, `Hit`, `Mode`, `Options`, `Query`, `MAX_QUERY_BYTES`) from the engine. The former hierarchy walker `xcp::hierarchy` was removed. | (unchanged otherwise) |
| `canexus-studio` | `project_pages/xcp/symbol_index.rs` is a thin adapter: it builds a `SearchEngine` from the cached `PreparedElfCatalog`, maps engine rows to Explorer rows and keeps the existing owner, A2L, build-identity, access and impact rules. | engine via path dependency |

`cargo tree -p canexus-signal-engine -e normal` lists no egui, eframe, wgpu, GUI, CAN driver, XCP transport, plugin host, Python or Core dependency. The engine builds, tests, benchmarks and runs with `-p canexus-signal-engine` alone.

### Index model

- A template tree in structure-of-arrays form describes the hierarchy once. Array elements are virtual: an element of a repeated structure is not stored, so a 10M-element array costs the size of one element template plus its dimensions.
- A concrete signal ordinal is its preorder position. Per-template subtree sizes map ordinals to (template, element indices) without materialization; `find_path` resolves exact paths including element indices.
- Names, paths segments and type names are interned in a `StringPool`; types in a type table. Each template carries a 64-bit character-class mask used by a sound prefilter (never a false negative); the regex prefilter derives required characters from the parsed HIR only where that is sound.
- `IndexGeneration` stamps every `SignalId`; ids from an older build or cache load are rejected (`EngineError::StaleGeneration`).
- `IndexLimits` caps templates, concrete signals and estimated bytes; exceeding a cap is an explicit error, not truncation.

### Search model

- Every candidate is evaluated by the one shared matcher, so ranking and highlight spans equal the former Studio behaviour. Total order: `(rank, secondary score, depth, path, compilation unit, ordinal)`; results are deterministic for any thread count.
- Parallel search uses `std::thread::scope` workers above 50 000 signals (configurable). Each worker owns a clone of the compiled query, which avoids contention in the regex cache pool. Local top-K heaps merge deterministically; totals are always exact.
- Page cache (16 entries) and candidate cache (4 entries) inside a 64 MiB budget. Candidates are reused only for monotone edits with identical options and generation (appending to fuzzy/literal/prefix queries); regex edits never reuse.
- Cancellation (`CancellationToken`) is polled every 256 visited nodes and on pruned roots; work partitions are cached per engine, so cancel-to-return latency does not scale with root count.
- Persistent cache: `CXSIGIX` version 1, bound to the ELF SHA-256, length and build ID, with a trailing SHA-256 over the payload; written atomically (temporary file, fsync, rename). Any mismatch or corruption is reported and the caller rebuilds. The cache is never an authority for live ECU addresses or access.

## Equivalence with the superseded implementation

- At `3deb7ff`, `crates/canexus-core/tests/signal_engine_parity.rs` compared the engine with the former `canexus_core::xcp::hierarchy` walk for paths, addresses, types, access and array expansion on the rich fixture and generated datasets: passed. The benchmark `legacy` group asserts equal totals for the same queries on both implementations at every size it runs.
- The engine test suite compares ranked pages, totals and highlight spans with an exhaustive reference oracle (`oracle::Reference`) for all modes, pagination, cancellation, stale generations, limits and cache corruption.
- After the parity proof the walker was removed (`c638ceb`); the two hierarchy tests in `canexus-core/tests/xcp_dwarf.rs` now run against the engine. All 55 Studio XCP tests, including owner filters, A2L-only rows, ambiguity, build-identity errors, access filters and tree ancestor reveal, pass on the adapter.
- A real gcc ELF (`-g -O0 -no-pie`, nested structs and a `[1000][8]` array) resolves `car.wheels[1].speed` to `0x40404C` and `counters[999][7]` to `0x40CBBC` through the CLI; a PIE build correctly shows no addresses. The second run hits the persistent cache.

## Benchmarks

Harness: `cargo bench -p canexus-signal-engine --bench engine -- [--sizes 10k,100k,1m,10m] [--groups …] [--json FILE]` (in-house, `harness = false`; Criterion and rayon are not in the locked dependency set). Machine: Linux x86_64, 4 CPUs, Rust 1.100.0, release profile. Revision `3deb7ff`/`c638ceb` (cancel: `fc2587b`). Synthetic `flat` datasets have one root per signal group without arrays; `arrays` datasets use repeated structures. Medians; t1/t4 are 1/4 worker threads.

| Dataset | fuzzy `eng rpm` t4 / t1 | regex `^pump_.*\.output\.(fault\|status)\d*$` t4 / t1 | Index build | Index bytes |
|---|---|---|---|---|
| flat 10k | 1.2 / 0.9 ms | 0.8 / 0.7 ms | 4.7 ms | 1.0 MB |
| flat 100k | 1.8 / 3.5 ms | 1.8 / 3.4 ms | 58 ms | 9.1 MB |
| flat 1M | 9.0 / 30 ms | 9.7 / 28 ms | 709 ms | 84 MB |
| flat 10M | 81 / 290 ms | 82 / 294 ms | 8.2 s | 1.0 GB |
| arrays 1M | 4.0 / 8.2 ms | 9.4 / 21 ms | 10 ms | 2.4 MB |
| arrays 10M | 91 / 315 ms | 48 / 135 ms | 15 ms | 3.9 MB |

All medians meet the proposed Issue #501 targets (10k < 5 ms; 100k < 20/30 ms; 1M < 50/100 ms; 10M < 200/500 ms) with four workers. Single-threaded 10M fuzzy and regex medians stay within the regex target but exceed the 200 ms fuzzy target.

Legacy comparison on identical queries and fixtures (former `xcp::hierarchy` materialization plus a linear matcher scan, as the Studio did before):

| flat 1M | Legacy | Engine |
|---|---|---|
| Build | 587 ms materialize, 202 MB heap, 276 MB RSS delta | 709 ms walk+finalize, 84 MB index |
| fuzzy `eng rpm` | 133 ms | 9.0 ms (t4), 30 ms (t1) |
| regex `^pump_…` | 67 ms | 9.7 ms (t4), 28 ms (t1) |

Other groups: DWARF catalog parse 72 ms (1M flat) and 761 ms (10M flat); persistent cache decode and validate 158 ms versus 790 ms cold build at 1M flat (10M: 2.3 s versus 8.9 s); page cache hit 0.01 ms; incremental typing at 1M flat 80 ms versus 122 ms without reuse; cancel-to-return latency at 10M flat at most 0.5 ms (t1) and 0.8 ms (t4) over ten runs. The 8-byte chunked mask filter beats the scalar loop up to 1M templates and is equal at 10M; the memchr-based fuzzy subsequence test is 10–20 % faster than the scalar one.

### Profiling findings

Callgrind on the 100k flat build showed `selector::resolve` from the root for every member at 61 % and key clone/drop/validation at about 20 %. The incremental `selector::Cursor` and a pushed/popped key stack reduced the 100k walk from 160 ms to 55 ms. Parallel regex search was initially slower than sequential because workers shared the regex cache pool; per-worker query clones reduced 1M regex at t4 from 78 ms to 22 ms (now 9.7 ms). Pre-cancelled search latency at 10M was dominated by recomputing root partitions (7.6 ms); caching them per engine brought it below 1 ms. A remaining ~5 ms fixed cost for Unicode-class regexes is regex compilation, independent of dataset size.

## Standalone CLI

```
cargo run --release -p canexus-signal-engine --example explorer -- firmware.elf --fuzzy "eng rpm"
cargo run --release -p canexus-signal-engine --example explorer -- --synthetic flat:1000000 --regex 'wheels?\[\d+\]\.speed$' --json out.json
cargo run --release -p canexus-signal-engine --example explorer -- firmware.elf --cache firmware.cxsigix --interactive
```

It prints highlighted results with type and address, parse/build/search timings, index memory, cache hits and generation, and exports JSON.

## Studio integration

- `Index` holds a `SearchEngine`, the shared `Arc<PreparedElfCatalog>` from the project ELF cache, A2L annotations and the owner/identity state. Scalar facts (`facts_for`) are computed on demand from the catalog with the former rule, so no rows are materialized.
- `TreeRequest::reveal` and `SearchOptions::around` return the page around one row; for ranked results this covers the best 200,000. The Explorer uses them to keep its place.
- Tree mode uses `tree_page`; list mode uses ranked search, with the Explorer's evidence score as secondary score. Descriptive A2L-only entries, owner filtering, ambiguity counts, build-identity warnings and all verified-operation gates are unchanged.
- The former 32 MiB presentation cache, streaming fallback and `inspect_with_budget` were removed: the compact index replaces them. Background jobs cancel the engine token when dropped.

### Times of the Symbol Explorer (2026-12-28)

Release build, Linux container with 4 CPU cores, generated firmware with 410,000 entries (200,000 variables and 10,000 structures of 20 members). 20 runs, each for another page, so that none comes from the page cache. Test `times_with_a_large_firmware`; loading runs in a worker, drawing does not wait for it.

| Step | Median | Worst |
|---|---|---|
| Tree: load 256 entries | 12.6 ms | 14.8 ms |
| Tree: load around a row | 13.2 ms | 15.6 ms |
| List: load the first 256 entries | 20.2 ms | 22.6 ms |
| List: load from entry 100,000 | 45.5 ms | 48.7 ms |
| List: load around a row | 76.8 ms | 118.5 ms |
| Search `member N` | 23.7 ms | 51.3 ms |
| Compute a frame, without the GPU | 0.2 ms | 0.5 ms |

## Remaining gaps

- The 2026-12-17 owner direction supersedes the earlier resident-only policy; see the combined DEV-043/045 increment below. Warm end-to-end measurements still required.
- No end-to-end keystroke-to-visible measurement in the native GUI, no Windows benchmark and no real customer firmware measurement; native GUI qualification follows CI.md.
- Memory figures are index estimates and RSS deltas; no DHAT/heaptrack run (no unsafe global allocator is allowed).
- Exact and Prefix modes are available in the engine and CLI; the Studio keeps its existing mode set.
- Single-threaded 10M fuzzy search exceeds the proposed 200 ms target.

## Combined DEV-043/045 increment (2026-12-17, PR #506)

- Owner requested generic array definitions, explicit concrete indices and demand-loaded machine-local caches, replacing the resident-only decision. Studio searches wildcard templates instead of virtual instances; concrete path lookup stays checked and does not enumerate other elements. A generic row cannot be used as a measurement or favorite without a concrete selection.
- Studio reuses the CXSIGIX format with a version bump, project/content-scoped names, shared weak in-memory indices and non-fatal disk fallback. The project keeps weak ELF and DWARF references plus the lightweight generation fence. Browser ownership expires after 60 seconds when hidden; DAQ validation is explicit and retains bounded draft facts. The current disk format avoids rebuilding the search index but still reads ELF bytes and prepares DWARF on a cold reopen, because selectors are independently checked against the real catalog.
- Exact selector validation uses the complete parsed catalog and no longer rejects unrelated unsupported hierarchy branches. Shared alias replacement still requires its original uniqueness proof. All live identity, mapping, authorization and generation gates remain unchanged.
- Limitations pending qualification: generic mode currently searches wildcard text, not all concrete array addresses or regex matches; use an exact concrete path for such elements. Eviction resets generation-local expansion, favorites and selection, preserving the search text and options. Checked per-dimension index inputs are provided; range and multi-element selection remain open. Cache disk quota/pruning and real-firmware GUI latency/RSS evidence remain open. No completion or verified status claimed.
