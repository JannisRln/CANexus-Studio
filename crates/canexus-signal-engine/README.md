# canexus-signal-engine

Headless, GUI-independent signal index and search engine for firmware
ELF/DWARF debug information. It is developed, tested and benchmarked in
isolation from the CANexus-Studio application (DEV-045, DEV-DEC-046).

## Dependency isolation

Normal dependencies: `canexus-firmware-debug` (shared bounded ELF/DWARF
readers and selector resolution, also used by `canexus-core`), `memchr`,
`regex`, `regex-syntax` and `sha2`. No GUI, egui/eframe/wgpu, CAN hardware,
XCP transport, plugin host, Python runtime or application dependency.
`serde_json` is a dev-dependency (CLI JSON export and benchmark records).
Verify with:

```sh
cargo tree -p canexus-signal-engine -e normal --locked
```

## Package-scoped commands

```sh
cargo check  -p canexus-signal-engine --locked
cargo test   -p canexus-signal-engine --locked
cargo clippy -p canexus-signal-engine --all-targets --locked -- -D warnings
cargo fmt    -p canexus-signal-engine -- --check
cargo bench  -p canexus-signal-engine --locked --bench engine -- [--sizes 10k,100k,1m,10m] [--quick]
cargo run --release -p canexus-signal-engine --example explorer -- firmware.elf \
    --fuzzy "eng rpm" --regex 'wheels\[\d+\]\.speed$'
```

## Pipeline and public API

| Stage | Types |
|---|---|
| Artifact | `ElfArtifact` (immutable bytes, `SourceIdentity` = SHA-256, length, GNU build ID) |
| DWARF | `DwarfCatalog` (alias of the shared bounded `canexus_firmware_debug::dwarf::Catalog`), `DwarfLimits` |
| Index | `SignalIndex`, `BuildOptions`, `IndexLimits`, `TemplateFacts`/`TemplateClass` (access classifier hook), `IndexStatistics`, `BuildTimings` |
| Identity | `SignalId { generation, ordinal }`, `IndexGeneration`, `SignalSelector` (logical selector), `SignalMetadata`, `SignalKind` |
| Search | `SearchEngine`, `SearchQuery`, `SearchMode` (`Fuzzy`, `Literal`, `Word`, `Regex`, `Exact`, `Prefix`), `SearchFields`, `SearchOptions`, `SearchPage`, `SearchResult`, `SearchStats`, `CandidateSource`, `CacheStatistics`, `Access`, `ScoreInput` |
| Tree | `TreeRequest`, `TreePage`, `TreeRow` |
| Context | `Annotations`, `AnnotationsBuilder`, `Annotation`, `ContextId` (units, descriptions, aliases and description-only entries per ECU) |
| Control | `CancellationToken`, `EngineError` |
| Persistence | `persist::{encode, decode, store, load, load_or_build, CacheOutcome}` |
| Test support | `fixture` (deterministic DWARF4/ELF64 writer and dataset generator), `oracle` (exhaustive reference and the former materialized baseline) |

### Index model

Discovery follows the rules of the former `xcp::hierarchy::walk` exactly
(proven by differential tests before that walker was removed). The index
stores one *template* per variable, member and array element template, in
structure-of-arrays form with interned strings (`strings::StringPool`) and
interned types. Array elements are virtual: a concrete signal ordinal is the
preorder position in the fully expanded hierarchy and is decoded/encoded in
O(depth · log width) from per-template subtree sizes. Paths, selectors,
addresses (base + element strides) and children are computed on demand.

### Search model

- Every candidate is evaluated by the shared matcher (`matcher::Query`, also
  re-exported by `canexus_core::symbol_search`). Ranks: exact leaf 0, leaf
  substring 1, path 2, extra fields 3, fuzzy 4+gap (multi-term) / 10+gap
  (subsequence).
- Total ranking key: `(rank, secondary score, depth, path, compilation unit,
  ordinal)`; pages are identical for any thread count.
- Sound prefilter: 64-bit character-class masks per template and per
  subtree; required classes are derived from the query (regex via
  `regex-syntax` HIR). Pruning never drops a match.
- Parallel search uses `std::thread::scope` workers over root and array
  element ranges with a shared atomic work queue; each worker owns a clone
  of the compiled query (thread-local regex caches).
- Incremental reuse only for monotone edits (fuzzy/literal/prefix typing
  that extends the previous query); word, exact and regex queries always
  rescan. Page cache (16 pages) and candidate cache (4 sets) are bounded by
  a byte budget (default 64 MiB).
- Cancellation is polled every 256 visited nodes during search and every
  1024 templates during index construction.

## Guarantees and limits

- **Determinism:** identical inputs give identical ordinals, pages and
  cache files on every run and thread count.
- **Generation fences:** each build or cache load gets a fresh
  `IndexGeneration`; ids and annotations of another generation fail with
  `EngineError::StaleGeneration`.
- **Memory:** `IndexLimits` caps templates, concrete signals and estimated
  index bytes (96 bytes per template plus string bytes during construction);
  a limit failure returns an error and no partial index. Result windows are
  limited to `search::MAX_WINDOW` (1 Mi entries); queries to 512 bytes and
  16 fuzzy terms. Measured memory: about 90 bytes per explicit template
  (flat data); arrays cost one template per element type, independent of
  the element count.
- **Persistent cache:** format `CXSIGIX`, version 1, bound to the SHA-256,
  length and build ID of the ELF; every vector is validated before use and a
  trailing SHA-256 protects the file; writes are atomic (temp file, fsync,
  rename). Invalid or foreign caches are rebuilt (`CacheOutcome::Rebuilt`).
- **No authority:** addresses are offline ELF candidates, never XCP wire
  addresses, bindings or write authorization. Live XCP access and all TX
  gates remain in the application.

## Benchmarks

`benches/engine.rs` is an in-house harness (`harness = false`) because
Criterion is not in the locked dependency set (DEV-DEC-046). Groups:
`elf_header`, `elf_symbols`, `dwarf_parse`, `index_build`, `string_pool`,
`string_interning`, `hierarchy`, `search` (all modes, 1 thread versus all
threads), `legacy` (former materialized rows plus linear scan, with result
totals cross-checked), `simd` (mask filter chunked versus scalar; memchr
versus scalar fuzzy subsequence), `parallel`, `cache` (cold versus page
hit), `incremental`, `topk`, `arrays` (lazy element queries), `persist`
and `cancel`. Datasets are generated deterministically (`fixture::dataset`,
flat and array shapes). Results are written to
the workspace `target/signal-engine-bench.json`. Results and profiling evidence:
[DEV-045](../../docs/development/DEV-045-signal-engine.md).
