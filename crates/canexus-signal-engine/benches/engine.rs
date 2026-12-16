//! Reproducible benchmark suite of the isolated signal engine.
//!
//! An in-house harness (`harness = false`) is used instead of Criterion,
//! which is not in the locked dependency set; see DEV-DEC-046. Every
//! measurement runs one warm-up and then repeats until both a minimum sample
//! count and a minimum measuring time are reached; min, median, p95 and mean
//! are reported, and a JSON record is written for evidence.
//!
//! ```text
//! cargo bench -p canexus-signal-engine --locked --bench engine -- \
//!     [--sizes 10k,100k,1m,10m] [--shapes flat,arrays] [--groups a,b] \
//!     [--legacy-max 1m] [--quick] [--json FILE]
//! ```
//!
//! Default sizes are 10k, 100k and 1M signals for both dataset shapes; 10M
//! is opt-in because building the flat 10M dataset needs ~1 GiB index memory
//! plus the generated ELF. The legacy materialized baseline (the former
//! presentation cache plus linear scan) runs up to `--legacy-max` signals.

use canexus_firmware_debug::elf::elf_build_id;
use canexus_signal_engine::fixture::{dataset, Shape};
use canexus_signal_engine::matcher::{Mode, Options, Query};
use canexus_signal_engine::oracle::Materialized;
use canexus_signal_engine::persist;
use canexus_signal_engine::strings::StringPool;
use canexus_signal_engine::{
    mask, BuildOptions, CancellationToken, DwarfLimits, ElfArtifact, SearchEngine, SearchFields,
    SearchOptions, SearchQuery, SignalIndex,
};
use serde_json::{json, Value};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Config {
    sizes: Vec<u64>,
    shapes: Vec<Shape>,
    groups: Option<Vec<String>>,
    legacy_max: u64,
    min_samples: usize,
    min_time: Duration,
    json: std::path::PathBuf,
}

fn parse_size(text: &str) -> u64 {
    let lower = text.to_ascii_lowercase();
    let (digits, factor) = if let Some(d) = lower.strip_suffix('m') {
        (d, 1_000_000)
    } else if let Some(d) = lower.strip_suffix('k') {
        (d, 1_000)
    } else {
        (lower.as_str(), 1)
    };
    digits.parse::<u64>().expect("size") * factor
}

fn config() -> Config {
    let mut config = Config {
        sizes: vec![10_000, 100_000, 1_000_000],
        shapes: vec![Shape::Flat, Shape::Arrays],
        groups: None,
        legacy_max: 1_000_000,
        min_samples: 10,
        min_time: Duration::from_millis(300),
        json: std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/signal-engine-bench.json"
        )),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sizes" => {
                config.sizes = args
                    .next()
                    .expect("sizes")
                    .split(',')
                    .map(parse_size)
                    .collect();
            }
            "--shapes" => {
                config.shapes = args
                    .next()
                    .expect("shapes")
                    .split(',')
                    .map(|s| match s {
                        "flat" => Shape::Flat,
                        "arrays" => Shape::Arrays,
                        _ => panic!("unknown shape {s}"),
                    })
                    .collect();
            }
            "--groups" => {
                config.groups = Some(
                    args.next()
                        .expect("groups")
                        .split(',')
                        .map(str::to_owned)
                        .collect(),
                );
            }
            "--legacy-max" => config.legacy_max = parse_size(&args.next().expect("size")),
            "--json" => config.json = args.next().expect("path").into(),
            "--quick" => {
                config.min_samples = 3;
                config.min_time = Duration::from_millis(50);
            }
            // Arguments added by `cargo bench` itself.
            "--bench" => {}
            other => panic!("unknown argument {other}"),
        }
    }
    config
}

/// Collected samples of one measurement.
struct Stats {
    samples: Vec<Duration>,
}

impl Stats {
    fn quantile(&self, q: f64) -> Duration {
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let at = ((sorted.len() - 1) as f64 * q).round() as usize;
        sorted[at]
    }

    fn mean(&self) -> Duration {
        self.samples.iter().sum::<Duration>() / self.samples.len() as u32
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// Resident set size of this process in bytes (Linux; 0 elsewhere).
fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<u64>().ok())
        })
        .map_or(0, |kb| kb * 1024)
}

struct Bench {
    config: Config,
    records: Vec<Value>,
}

impl Bench {
    fn enabled(&self, group: &str) -> bool {
        self.config
            .groups
            .as_ref()
            .is_none_or(|groups| groups.iter().any(|g| g == group))
    }

    /// Runs `body` until the sample and time minimums are reached.
    fn measure<T>(
        &mut self,
        group: &str,
        name: &str,
        dataset: &str,
        extra: Value,
        mut body: impl FnMut() -> T,
    ) -> Stats {
        black_box(body());
        let started = Instant::now();
        let mut samples = Vec::new();
        while samples.len() < self.config.min_samples || started.elapsed() < self.config.min_time {
            let t = Instant::now();
            black_box(body());
            samples.push(t.elapsed());
            if samples.len() >= 10_000 {
                break;
            }
        }
        let stats = Stats { samples };
        println!(
            "{group:<22} {name:<44} {dataset:<14} median {:>10.4} ms  p95 {:>10.4} ms  min {:>10.4} ms  n={}",
            ms(stats.quantile(0.5)),
            ms(stats.quantile(0.95)),
            ms(stats.quantile(0.0)),
            stats.samples.len()
        );
        self.records.push(json!({
            "group": group,
            "name": name,
            "dataset": dataset,
            "samples": stats.samples.len(),
            "min_ms": ms(stats.quantile(0.0)),
            "median_ms": ms(stats.quantile(0.5)),
            "p95_ms": ms(stats.quantile(0.95)),
            "mean_ms": ms(stats.mean()),
            "extra": extra,
        }));
        stats
    }

    /// Records a single-shot value (for slow or one-time phases).
    fn once(&mut self, group: &str, name: &str, dataset: &str, elapsed: Duration, extra: Value) {
        println!(
            "{group:<22} {name:<44} {dataset:<14} once   {:>10.4} ms  {extra}",
            ms(elapsed)
        );
        self.records.push(json!({
            "group": group,
            "name": name,
            "dataset": dataset,
            "samples": 1,
            "min_ms": ms(elapsed),
            "median_ms": ms(elapsed),
            "p95_ms": ms(elapsed),
            "mean_ms": ms(elapsed),
            "extra": extra,
        }));
    }
}

/// Query set per mode, chosen from the generated vocabulary so that they
/// hit selective, broad and empty result sets.
const QUERIES: &[(Mode, &str)] = &[
    (Mode::Exact, "motor_rpm_1.input.rpm0"),
    (Mode::Exact, "no_such_signal"),
    (Mode::Prefix, "engine_rpm"),
    (Mode::Prefix, "valve_"),
    (Mode::Literal, "temperature"),
    (Mode::Literal, "Rpm"),
    (Mode::Word, "speed"),
    (Mode::Fuzzy, "eng rpm"),
    (Mode::Fuzzy, "brkprs"),
    (Mode::Fuzzy, "turbo limitmax"),
    (Mode::Regex, r"wheels?\[\d+\]\.speed$"),
    (Mode::Regex, r"^pump_.*\.output\.(fault|status)\d*$"),
    (Mode::Regex, r"channels\[1[0-9]\]\.raw"),
];

fn search_options(threads: usize) -> SearchOptions {
    SearchOptions {
        limit: 100,
        threads,
        parallel_threshold: 0,
        incremental: false,
        ..SearchOptions::default()
    }
}

fn fields(mode: Mode) -> Options {
    SearchFields {
        mode,
        ..SearchFields::default()
    }
}

fn run_dataset(bench: &mut Bench, shape: Shape, requested: u64) {
    let label_base = format!("{}-{}", shape.name(), human(requested));
    let rss_before = rss_bytes();
    let started = Instant::now();
    let elf = dataset(shape, requested, 0x5eed).elf();
    let generate = started.elapsed();
    let artifact = ElfArtifact::from_bytes(elf);
    let bytes = artifact.bytes();

    // --- ELF / DWARF parsing -------------------------------------------
    if bench.enabled("elf_header") {
        bench.measure("elf_header", "build_id", &label_base, json!({}), || {
            elf_build_id(bytes).map(|id| id.map(<[u8]>::len))
        });
    }
    if bench.enabled("elf_symbols") {
        bench.measure(
            "elf_symbols",
            "symbol_table",
            &label_base,
            json!({}),
            || artifact.symbol_count(),
        );
    }
    let parse_start = Instant::now();
    let catalog = artifact.catalog(DwarfLimits::default()).expect("catalog");
    let parse = parse_start.elapsed();
    if bench.enabled("dwarf_parse") {
        let entries = catalog.nodes().len();
        if requested <= 1_000_000 {
            bench.measure(
                "dwarf_parse",
                "catalog",
                &label_base,
                json!({"entries": entries, "elf_bytes": bytes.len()}),
                || {
                    artifact
                        .catalog(DwarfLimits::default())
                        .map(|c| c.nodes().len())
                },
            );
        } else {
            bench.once(
                "dwarf_parse",
                "catalog",
                &label_base,
                parse,
                json!({"entries": entries, "elf_bytes": bytes.len()}),
            );
        }
    }

    // --- Index construction ----------------------------------------------
    let build_start = Instant::now();
    let index = SignalIndex::build(
        &catalog,
        artifact.source().clone(),
        &BuildOptions::default(),
    )
    .expect("index");
    let build = build_start.elapsed();
    let stats = index.statistics();
    let signals = index.signal_count();
    let label = format!("{}-{}", shape.name(), human(signals));
    let index_extra = json!({
        "signals": signals,
        "templates": stats.templates,
        "roots": stats.roots,
        "arrays": stats.arrays,
        "strings": stats.strings,
        "index_bytes": stats.total_bytes,
        "node_bytes": stats.node_bytes,
        "string_pool_bytes": stats.string_pool_bytes,
        "materialized_path_bytes_estimate": stats.materialized_path_bytes_estimate.to_string(),
        "walk_ms": ms(stats.timings.walk),
        "finalize_ms": ms(stats.timings.finalize),
        "generate_ms": ms(generate),
        "elf_bytes": bytes.len(),
    });
    if bench.enabled("index_build") {
        if signals <= 1_000_000 {
            bench.measure(
                "index_build",
                "walk+finalize",
                &label,
                index_extra.clone(),
                || {
                    SignalIndex::build(
                        &catalog,
                        artifact.source().clone(),
                        &BuildOptions::default(),
                    )
                    .map(|ix| ix.signal_count())
                },
            );
        } else {
            bench.once(
                "index_build",
                "walk+finalize",
                &label,
                build,
                index_extra.clone(),
            );
        }
    }
    drop(catalog);
    let index = Arc::new(index);

    // --- Strings ---------------------------------------------------------
    let (pool_bytes, pool_offsets) = index.strings().parts();
    if bench.enabled("string_pool") {
        let (text, offsets) = (pool_bytes.to_owned(), pool_offsets.to_vec());
        bench.measure(
            "string_pool",
            "validate_from_parts",
            &label,
            json!({"strings": offsets.len().saturating_sub(1), "bytes": text.len()}),
            || StringPool::from_parts(text.clone(), offsets.clone()).map(|p| p.len()),
        );
    }
    if bench.enabled("string_interning") {
        let names: Vec<&str> = index.strings().iter().map(|(_, s)| s).collect();
        bench.measure(
            "string_interning",
            "intern_all_unique",
            &label,
            json!({"strings": names.len()}),
            || {
                let mut pool = StringPool::new();
                for name in &names {
                    let _ = pool.intern(name);
                }
                // Second pass hits existing entries only.
                for name in &names {
                    let _ = pool.intern(name);
                }
                pool.len()
            },
        );
    }

    // --- Hierarchy traversal (lazy children, no materialization) ---------
    if bench.enabled("hierarchy") {
        let budget = 200_000u64.min(signals);
        bench.measure(
            "hierarchy",
            "dfs_children_metadata",
            &label,
            json!({"visited": budget}),
            || {
                let mut stack: Vec<_> = index.roots().collect();
                stack.reverse();
                let mut visited = 0u64;
                while let Some(id) = stack.pop() {
                    visited += 1;
                    if visited >= budget {
                        break;
                    }
                    let start = stack.len();
                    stack.extend(index.children(id).expect("children"));
                    stack[start..].reverse();
                }
                visited
            },
        );
        bench.measure(
            "hierarchy",
            "path_lookup_roundtrip",
            &label,
            json!({"lookups": 1000}),
            || {
                let step = (signals / 1000).max(1);
                let mut found = 0;
                for k in 0..1000u64 {
                    let ordinal = (k * step) % signals;
                    let path = index
                        .path(index.signal(ordinal).expect("id"))
                        .expect("path");
                    found += index.find_path(&path).len();
                }
                found
            },
        );
    }

    // --- Search modes, cold (no cache reuse) ------------------------------
    let engine = SearchEngine::new(Arc::clone(&index));
    let auto = std::thread::available_parallelism().map_or(1, usize::from);
    let legacy = (signals <= bench.config.legacy_max
        && (bench.enabled("legacy") || bench.enabled("simd")))
    .then(|| {
        let rss = rss_bytes();
        let t = Instant::now();
        let rows = Materialized::from_index(&index).expect("materialize");
        let elapsed = t.elapsed();
        let heap = rows.heap_bytes();
        (rows, elapsed, heap, rss_bytes().saturating_sub(rss))
    });
    if bench.enabled("search") {
        for &(mode, text) in QUERIES {
            let options = fields(mode);
            let request = SearchQuery::new(text, &options);
            for threads in [1, auto] {
                let page = engine
                    .search(&request, &search_options(threads))
                    .expect("search");
                bench.measure(
                    "search",
                    &format!("{}:{text} t{threads}", mode.name()),
                    &label,
                    json!({"hits": page.total, "visited": page.stats.visited,
                           "evaluated": page.stats.evaluated, "pruned": page.stats.pruned}),
                    || {
                        engine.clear_cache();
                        engine
                            .search(&request, &search_options(threads))
                            .map(|p| p.total)
                    },
                );
                if auto == 1 {
                    break;
                }
            }
        }
    }

    // --- Legacy comparison on identical queries ---------------------------
    if bench.enabled("legacy") {
        if let Some((rows, elapsed, heap, rss)) = &legacy {
            bench.once(
                "legacy",
                "materialize_rows",
                &label,
                *elapsed,
                json!({"heap_bytes": heap, "rss_delta_bytes": rss,
                       "engine_index_bytes": stats.total_bytes}),
            );
            for &(mode, text) in QUERIES.iter().filter(|(m, _)| {
                matches!(m, Mode::Fuzzy | Mode::Regex | Mode::Literal | Mode::Word)
            }) {
                let options = fields(mode);
                let query = Query::new(text, &options).expect("query");
                let request = SearchQuery::new(text, &options);
                let page = engine.search(&request, &search_options(1)).expect("search");
                let (total, _) = rows.search(&query, 100);
                assert_eq!(
                    total, page.total,
                    "legacy and engine totals differ for {text}"
                );
                bench.measure(
                    "legacy",
                    &format!("linear_scan {}:{text}", mode.name()),
                    &label,
                    json!({"hits": total}),
                    || rows.search(&query, 100).0,
                );
            }
        }
    }

    // --- SIMD versus scalar ------------------------------------------------
    if bench.enabled("simd") {
        let masks: Vec<u64> = match &legacy {
            Some((rows, ..)) => rows.rows.iter().map(|r| r.mask).collect(),
            None => index.template_masks().to_vec(),
        };
        let required = mask::required("eng rpm", &fields(Mode::Fuzzy));
        let mut out = Vec::with_capacity(masks.len());
        bench.measure(
            "simd",
            "mask_filter chunks8",
            &label,
            json!({"masks": masks.len()}),
            || {
                out.clear();
                mask::admit_chunks(&masks, required, &mut out);
                out.len()
            },
        );
        bench.measure(
            "simd",
            "mask_filter scalar",
            &label,
            json!({"masks": masks.len()}),
            || {
                out.clear();
                mask::admit_scalar(&masks, required, &mut out);
                out.len()
            },
        );
        if let Some((rows, ..)) = &legacy {
            let options = fields(Mode::Fuzzy);
            for vectorized in [true, false] {
                let query = Query::new("brkprs", &options)
                    .expect("query")
                    .with_vectorized(vectorized);
                let name = if vectorized { "memchr" } else { "scalar" };
                bench.measure(
                    "simd",
                    &format!("fuzzy_subsequence {name}"),
                    &label,
                    json!({"rows": rows.rows.len()}),
                    || rows.search(&query, 100).0,
                );
            }
        }
    }
    drop(legacy);

    // --- Sequential versus parallel ----------------------------------------
    if bench.enabled("parallel") && auto > 1 {
        let options = fields(Mode::Regex);
        let request = SearchQuery::new(r"\.(raw|gain)\d*$", &options);
        for threads in [1, 2, auto] {
            bench.measure(
                "parallel",
                &format!("regex_broad t{threads}"),
                &label,
                json!({}),
                || {
                    engine.clear_cache();
                    engine
                        .search(&request, &search_options(threads))
                        .map(|p| p.total)
                },
            );
        }
    }

    // --- Cold versus warm (page cache) --------------------------------------
    if bench.enabled("cache") {
        let options = fields(Mode::Fuzzy);
        let request = SearchQuery::new("eng rpm", &options);
        let cached = SearchOptions {
            incremental: true,
            ..search_options(0)
        };
        bench.measure("cache", "fuzzy cold", &label, json!({}), || {
            engine.clear_cache();
            engine.search(&request, &cached).map(|p| p.total)
        });
        bench.measure("cache", "fuzzy warm page hit", &label, json!({}), || {
            engine.search(&request, &cached).map(|p| p.total)
        });
    }

    // --- Incremental typing -------------------------------------------------
    if bench.enabled("incremental") {
        let typed = "engine_rpm_1";
        for incremental in [true, false] {
            let options = fields(Mode::Literal);
            bench.measure(
                "incremental",
                &format!("type '{typed}' literal incremental={incremental}"),
                &label,
                json!({"keystrokes": typed.len()}),
                || {
                    engine.clear_cache();
                    let mut total = 0;
                    for end in 1..=typed.len() {
                        let request = SearchQuery::new(&typed[..end], &options);
                        let search = SearchOptions {
                            incremental,
                            ..search_options(0)
                        };
                        total += engine.search(&request, &search).map_or(0, |p| p.total);
                    }
                    total
                },
            );
        }
    }

    // --- Top-K window sizes ---------------------------------------------------
    if bench.enabled("topk") {
        let options = fields(Mode::Fuzzy);
        let request = SearchQuery::new("rpm", &options);
        for limit in [10usize, 100, 1_000, 10_000] {
            bench.measure(
                "topk",
                &format!("fuzzy rpm limit {limit}"),
                &label,
                json!({}),
                || {
                    engine.clear_cache();
                    engine
                        .search(
                            &request,
                            &SearchOptions {
                                limit,
                                ..search_options(0)
                            },
                        )
                        .map(|p| p.results.len())
                },
            );
        }
    }

    // --- Lazy array search (element-index queries) ----------------------------
    if bench.enabled("arrays") && shape == Shape::Arrays {
        for (mode, text) in [
            (Mode::Regex, r"map\[7\]\[1[0-5]\]$"),
            (Mode::Literal, "[3].raw"),
            (Mode::Exact, "valve_rpm_8.map[3][4]"),
        ] {
            let options = fields(mode);
            let request = SearchQuery::new(text, &options);
            bench.measure(
                "arrays",
                &format!("{}:{text}", mode.name()),
                &label,
                json!({}),
                || {
                    engine.clear_cache();
                    engine.search(&request, &search_options(0)).map(|p| p.total)
                },
            );
        }
    }

    // --- Persistent index -------------------------------------------------------
    if bench.enabled("persist") {
        let encoded = persist::encode(&index);
        let size = encoded.len();
        let dir = std::env::temp_dir().join(format!("cxsig-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("index.cxsig");
        let t = Instant::now();
        persist::store(&index, &path).expect("store");
        bench.once(
            "persist",
            "store (fsync)",
            &label,
            t.elapsed(),
            json!({"bytes": size}),
        );
        let source = artifact.source().clone();
        bench.measure("persist", "encode", &label, json!({"bytes": size}), || {
            persist::encode(&index).len()
        });
        bench.measure(
            "persist",
            "decode+validate",
            &label,
            json!({"bytes": size}),
            || persist::decode(&encoded, &source).map(|ix| ix.signal_count()),
        );
        bench.measure(
            "persist",
            "load file (warm index)",
            &label,
            json!({}),
            || {
                persist::load(&path, &source, persist::DEFAULT_MAX_CACHE_BYTES)
                    .map(|ix| ix.signal_count())
            },
        );
        bench.once(
            "persist",
            "cold build (parse+walk+finalize)",
            &label,
            parse + build,
            json!({}),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Cancellation latency -------------------------------------------------
    if bench.enabled("cancel") {
        let options = fields(Mode::Regex);
        let request = SearchQuery::new(r"(a|e|i|o|u)\w*\d$", &options);
        for threads in [1, 0] {
            let mut latencies = Vec::new();
            for _ in 0..10 {
                let token = CancellationToken::new();
                let search = SearchOptions {
                    cancel: Some(token.clone()),
                    ..search_options(threads)
                };
                engine.clear_cache();
                let latency = std::thread::scope(|scope| {
                    let handle = scope.spawn(|| {
                        let result = engine.search(&request, &search);
                        (Instant::now(), result.is_err())
                    });
                    std::thread::sleep(Duration::from_micros(500));
                    let cancelled_at = Instant::now();
                    token.cancel();
                    let (returned, cancelled) = handle.join().expect("join");
                    cancelled.then(|| returned.saturating_duration_since(cancelled_at))
                });
                latencies.extend(latency);
            }
            if !latencies.is_empty() {
                let stats = Stats { samples: latencies };
                bench.once(
                    "cancel",
                    &format!("cancel-to-return latency t{threads} (max of runs)"),
                    &label,
                    stats.quantile(1.0),
                    json!({"median_ms": ms(stats.quantile(0.5)), "runs": stats.samples.len()}),
                );
            }
        }
    }

    bench.records.push(json!({
        "group": "memory",
        "name": "dataset",
        "dataset": label,
        "extra": {
            "index": index_extra,
            "rss_delta_bytes": rss_bytes().saturating_sub(rss_before),
        },
    }));
}

fn human(n: u64) -> String {
    if n >= 1_000_000 && n % 1_000_000 < 50_000 {
        format!("{}M", n / 1_000_000)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

fn main() {
    let config = config();
    let json_path = config.json.clone();
    let sizes = config.sizes.clone();
    let shapes = config.shapes.clone();
    let mut bench = Bench {
        config,
        records: Vec::new(),
    };
    let started = Instant::now();
    for &shape in &shapes {
        for &size in &sizes {
            println!("--- dataset {} {} ---", shape.name(), human(size));
            run_dataset(&mut bench, shape, size);
        }
    }
    let record = json!({
        "suite": "canexus-signal-engine",
        "revision": std::env::var("GITHUB_SHA").ok(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "threads": std::thread::available_parallelism().map_or(1, usize::from),
        "total_seconds": started.elapsed().as_secs_f64(),
        "results": bench.records,
    });
    if let Some(parent) = json_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(&record).expect("json"),
    )
    .expect("write json");
    println!("results written to {}", json_path.display());
}
