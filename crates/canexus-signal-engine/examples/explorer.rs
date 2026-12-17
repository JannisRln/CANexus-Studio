//! Standalone signal explorer for the isolated engine.
//!
//! ```text
//! cargo run --release -p canexus-signal-engine --example explorer -- firmware.elf \
//!     [--fuzzy "eng rpm"] [--regex 'wheels\[\d+\]\.speed$'] [--exact P] [--prefix P] \
//!     [--literal T] [--word T] [--limit N] [--offset N] [--threads N] [--case] \
//!     [--types] [--addresses] [--access all|static|scalar|mutable] [--repeat N] [--warm] \
//!     [--cache FILE] [--json FILE] [--info PATH] [--interactive]
//! cargo run --release -p canexus-signal-engine --example explorer -- \
//!     --synthetic arrays:1000000 [queries...]
//! ```
//!
//! Without queries (or with `--interactive`) a line-oriented prompt starts;
//! `:help` lists its commands. `--json` writes load/index statistics and the
//! timing of every executed query as a machine-readable benchmark record.

use canexus_signal_engine::fixture::{dataset, Shape};
use canexus_signal_engine::persist::{self, CacheOutcome};
use canexus_signal_engine::{
    Access, BuildOptions, ElfArtifact, SearchEngine, SearchFields, SearchMode, SearchOptions,
    SearchPage, SearchQuery, SignalIndex,
};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default ceiling for firmware files read by the explorer.
const MAX_ELF_BYTES: u64 = 4 << 30;

#[derive(Default)]
struct Args {
    input: Option<PathBuf>,
    synthetic: Option<(Shape, u64)>,
    queries: Vec<(SearchMode, String)>,
    infos: Vec<String>,
    limit: usize,
    offset: usize,
    threads: usize,
    case: bool,
    types: bool,
    addresses: bool,
    access: Access,
    repeat: usize,
    warm: bool,
    cache: Option<PathBuf>,
    json: Option<PathBuf>,
    interactive: bool,
}

fn usage() -> ! {
    eprintln!(
        "usage: explorer <firmware.elf | --synthetic flat|arrays:N> [--fuzzy|--regex|--exact|\
         --prefix|--literal|--word QUERY]... [--limit N] [--offset N] [--threads N] [--case] \
         [--types] [--addresses] [--access all|static|scalar|mutable] [--repeat N] [--warm] \
         [--cache FILE] [--json FILE] [--info PATH] [--interactive]"
    );
    std::process::exit(2)
}

fn parse_access(text: &str) -> Option<Access> {
    Some(match text {
        "all" => Access::All,
        "static" => Access::Static,
        "scalar" => Access::Scalar,
        "mutable" => Access::Mutable,
        _ => return None,
    })
}

fn parse_args() -> Args {
    let mut args = Args {
        limit: 20,
        repeat: 1,
        ..Args::default()
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--synthetic" => {
                let spec = value();
                let (shape, count) = spec.split_once(':').unwrap_or_else(|| usage());
                let shape = match shape {
                    "flat" => Shape::Flat,
                    "arrays" => Shape::Arrays,
                    _ => usage(),
                };
                args.synthetic = Some((shape, count.parse().unwrap_or_else(|_| usage())));
            }
            "--limit" => args.limit = value().parse().unwrap_or_else(|_| usage()),
            "--offset" => args.offset = value().parse().unwrap_or_else(|_| usage()),
            "--threads" => args.threads = value().parse().unwrap_or_else(|_| usage()),
            "--repeat" => args.repeat = value().parse::<usize>().unwrap_or_else(|_| usage()).max(1),
            "--access" => args.access = parse_access(&value()).unwrap_or_else(|| usage()),
            "--cache" => args.cache = Some(value().into()),
            "--json" => args.json = Some(value().into()),
            "--info" => args.infos.push(value()),
            "--warm" => args.warm = true,
            "--case" => args.case = true,
            "--types" => args.types = true,
            "--addresses" => args.addresses = true,
            "--interactive" => args.interactive = true,
            "-h" | "--help" => usage(),
            flag if flag.starts_with("--") => {
                let mode = SearchMode::parse(&flag[2..]).unwrap_or_else(|| usage());
                args.queries.push((mode, value()));
            }
            _ if args.input.is_none() => args.input = Some(arg.into()),
            _ => usage(),
        }
    }
    if args.input.is_none() == args.synthetic.is_none() {
        usage();
    }
    args
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// Loads the artifact and builds or loads the index; returns load facts.
fn load(args: &Args) -> (Arc<SignalIndex>, Value) {
    let started = Instant::now();
    let bytes = match (&args.input, args.synthetic) {
        (Some(path), _) => ElfArtifact::open(path, MAX_ELF_BYTES),
        (None, Some((shape, count))) => {
            let fixture = dataset(shape, count, 0x5eed);
            Ok(ElfArtifact::from_bytes(fixture.elf()))
        }
        (None, None) => usage(),
    };
    let artifact = bytes.unwrap_or_else(|e| {
        eprintln!("error: cannot read firmware: {e}");
        std::process::exit(1)
    });
    let read = started.elapsed();
    let symbols = artifact.symbol_count().ok();
    let options = BuildOptions::default();
    let build = || artifact.build_index(&options);
    let (index, cache) = match &args.cache {
        Some(path) => persist::load_or_build(path, artifact.source(), build)
            .map(|(index, outcome)| (index, Some(outcome))),
        None => build().map(|index| (index, None)),
    }
    .unwrap_or_else(|e| {
        eprintln!("error: index build failed: {e}");
        std::process::exit(1)
    });
    let total = started.elapsed();
    let stats = index.statistics();
    let cache_text = match &cache {
        None => "disabled".to_owned(),
        Some(CacheOutcome::Hit) => "hit".to_owned(),
        Some(CacheOutcome::Miss) => "miss (stored)".to_owned(),
        Some(CacheOutcome::Rebuilt(why)) => format!("rebuilt ({why})"),
        Some(CacheOutcome::StoreFailed(why)) => format!("store failed ({why})"),
    };
    println!(
        "artifact: {} bytes, build-id {}, ELF symbols {}",
        index.source().length,
        index
            .source()
            .build_id
            .as_ref()
            .map_or_else(|| "-".to_owned(), |id| hex(id)),
        symbols.map_or_else(|| "-".to_owned(), |n| n.to_string()),
    );
    println!(
        "index: {} signals, {} templates, {} roots, {} arrays, {} types, {} strings, complete={}",
        stats.signals,
        stats.templates,
        stats.roots,
        stats.arrays,
        stats.types,
        stats.strings,
        stats.complete
    );
    println!(
        "memory: {:.2} MiB total (nodes {:.2}, strings {:.2}, aux {:.2}); materialized paths would need ~{:.2} MiB",
        mib(stats.total_bytes),
        mib(stats.node_bytes),
        mib(stats.string_pool_bytes),
        mib(stats.auxiliary_bytes),
        stats.materialized_path_bytes_estimate as f64 / (1024.0 * 1024.0)
    );
    println!(
        "timing: read {:.1} ms, DWARF parse {:.1} ms, walk {:.1} ms, finalize {:.1} ms, total {:.1} ms; cache {}",
        ms(read),
        ms(stats.timings.parse),
        ms(stats.timings.walk),
        ms(stats.timings.finalize),
        ms(total),
        cache_text
    );
    let facts = json!({
        "source_bytes": index.source().length,
        "build_id": index.source().build_id.as_ref().map(|id| hex(id)),
        "elf_symbols": symbols,
        "signals": stats.signals,
        "templates": stats.templates,
        "roots": stats.roots,
        "arrays": stats.arrays,
        "types": stats.types,
        "strings": stats.strings,
        "complete": stats.complete,
        "memory_bytes": stats.total_bytes,
        "node_bytes": stats.node_bytes,
        "string_pool_bytes": stats.string_pool_bytes,
        "auxiliary_bytes": stats.auxiliary_bytes,
        "materialized_path_bytes_estimate": stats.materialized_path_bytes_estimate.to_string(),
        "read_ms": ms(read),
        "parse_ms": ms(stats.timings.parse),
        "walk_ms": ms(stats.timings.walk),
        "finalize_ms": ms(stats.timings.finalize),
        "load_ms": ms(total),
        "cache": cache_text,
    });
    (Arc::new(index), facts)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Mutable interactive settings.
struct Session {
    mode: SearchMode,
    limit: usize,
    offset: usize,
    threads: usize,
    case: bool,
    types: bool,
    addresses: bool,
    access: Access,
    repeat: usize,
    /// Keeps the query cache between repetitions (otherwise every
    /// repetition is measured cold).
    warm: bool,
    records: Vec<Value>,
}

impl Session {
    fn run(&mut self, engine: &SearchEngine, text: &str) {
        let fields = SearchFields {
            mode: self.mode,
            case_sensitive: self.case,
            types: self.types,
            addresses: self.addresses,
            ..SearchFields::default()
        };
        let mut request = SearchQuery::new(text, &fields);
        request.access = self.access;
        let options = SearchOptions {
            offset: self.offset,
            limit: self.limit,
            threads: self.threads,
            ..SearchOptions::default()
        };
        let mut samples = Vec::with_capacity(self.repeat);
        let mut last: Option<SearchPage> = None;
        for _ in 0..self.repeat {
            if !self.warm {
                engine.clear_cache();
            }
            let started = Instant::now();
            match engine.search(&request, &options) {
                Ok(page) => {
                    samples.push(started.elapsed());
                    last = Some(page);
                }
                Err(e) => {
                    println!("error: {e}");
                    return;
                }
            }
        }
        let Some(page) = last else { return };
        let index = engine.index();
        for (n, hit) in page.results.iter().enumerate() {
            let meta = index.metadata(hit.id).ok();
            let address = meta
                .as_ref()
                .and_then(|m| m.address)
                .map_or_else(|| "-".to_owned(), |a| format!("0x{a:08X}"));
            let ty = meta.as_ref().map_or("", |m| m.type_name.as_str());
            println!(
                "{:>4}. [{:>3}] {}  : {}  @ {}{}",
                page.offset + n + 1,
                hit.rank,
                highlight(&hit.path, &hit.spans),
                ty,
                address,
                if hit.evidence.is_empty() {
                    String::new()
                } else {
                    format!("  ({})", hit.evidence)
                }
            );
        }
        samples.sort_unstable();
        let first = samples.first().copied().unwrap_or_default();
        let median = samples[samples.len() / 2];
        let cache = engine.cache_statistics();
        println!(
            "{} hits ({} shown) in {:.3} ms [{} mode, {} threads, {:?}, visited {}, evaluated {}, pruned {}]{}",
            page.total,
            page.results.len(),
            ms(median),
            self.mode.name(),
            page.stats.threads,
            page.stats.source,
            page.stats.visited,
            page.stats.evaluated,
            page.stats.pruned,
            if self.repeat > 1 {
                format!(" median of {} (min {:.3} ms)", self.repeat, ms(first))
            } else {
                String::new()
            }
        );
        println!(
            "cache: page hits {}, candidate hits {}, misses {}, evictions {}, retained {:.2} MiB of {:.0} MiB",
            cache.page_hits,
            cache.candidate_hits,
            cache.misses,
            cache.evictions,
            mib(cache.retained_bytes),
            mib(cache.budget_bytes)
        );
        self.records.push(json!({
            "mode": self.mode.name(),
            "query": text,
            "case_sensitive": self.case,
            "access": format!("{:?}", self.access),
            "total": page.total,
            "returned": page.results.len(),
            "complete": page.complete,
            "threads": page.stats.threads,
            "source": format!("{:?}", page.stats.source),
            "visited": page.stats.visited,
            "evaluated": page.stats.evaluated,
            "pruned": page.stats.pruned,
            "repeat": self.repeat,
            "warm": self.warm,
            "min_ms": ms(first),
            "median_ms": ms(median),
            "max_ms": ms(samples.last().copied().unwrap_or_default()),
            "top": page.results.iter().take(5).map(|r| r.path.clone()).collect::<Vec<_>>(),
        }));
    }

    fn command(&mut self, engine: &SearchEngine, line: &str) -> bool {
        let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
        let rest = rest.trim();
        match name {
            ":q" | ":quit" | ":exit" => return false,
            ":mode" => match SearchMode::parse(rest) {
                Some(mode) => self.mode = mode,
                None => println!("modes: fuzzy literal word regex exact prefix"),
            },
            ":limit" => self.limit = rest.parse().unwrap_or(self.limit),
            ":offset" => self.offset = rest.parse().unwrap_or(self.offset),
            ":threads" => self.threads = rest.parse().unwrap_or(self.threads),
            ":repeat" => self.repeat = rest.parse().unwrap_or(self.repeat).max(1),
            ":warm" => self.warm = rest != "off",
            ":case" => self.case = rest != "off",
            ":types" => self.types = rest != "off",
            ":addresses" => self.addresses = rest != "off",
            ":access" => self.access = parse_access(rest).unwrap_or(self.access),
            ":stats" => print_stats(engine),
            ":clear" => engine.clear_cache(),
            ":info" => info(engine.index(), rest),
            _ => println!(
                "query text, or :mode M | :limit N | :offset N | :threads N | :repeat N | :warm on/off | \
                 :case on/off | :types on/off | :addresses on/off | :access A | :info PATH | \
                 :stats | :clear | :quit"
            ),
        }
        true
    }
}

fn print_stats(engine: &SearchEngine) {
    let stats = engine.index().statistics();
    let cache = engine.cache_statistics();
    println!(
        "index generation {:?}: {} signals, {:.2} MiB; cache {:?}",
        engine.index().generation(),
        stats.signals,
        mib(stats.total_bytes),
        cache
    );
}

/// Prints metadata and up to 32 children of an exact path.
fn info(index: &SignalIndex, path: &str) {
    let ids = index.find_path(path);
    if ids.is_empty() {
        println!("no signal with path {path:?}");
    }
    for id in ids {
        let Ok(meta) = index.metadata(id) else {
            continue;
        };
        println!(
            "{} : {} ({:?}) depth {} unit {} address {} scalar {} read-only {} children {}",
            meta.path,
            meta.type_name,
            meta.kind,
            meta.depth,
            meta.unit.as_deref().unwrap_or("-"),
            meta.address
                .map_or_else(|| "-".to_owned(), |a| format!("0x{a:08X}")),
            meta.scalar,
            meta.read_only,
            meta.child_count
        );
        if let Some(selector) = &meta.selector {
            println!("  selector: {selector:?}");
        }
        if let Ok(children) = index.children(id) {
            for child in children.take(32) {
                if let Ok(child) = index.metadata(child) {
                    println!("  {} : {}", child.leaf(), child.type_name);
                }
            }
        }
    }
}

/// Marks highlighted spans with brackets for terminal output.
fn highlight(path: &str, spans: &[std::ops::Range<usize>]) -> String {
    let mut out = String::with_capacity(path.len() + spans.len() * 2);
    let mut at = 0;
    for span in spans {
        if span.start < at || span.end > path.len() {
            continue;
        }
        out.push_str(&path[at..span.start]);
        out.push('[');
        out.push_str(&path[span.clone()]);
        out.push(']');
        at = span.end;
    }
    out.push_str(&path[at..]);
    out
}

fn main() {
    let args = parse_args();
    let (index, facts) = load(&args);
    let engine = SearchEngine::new(Arc::clone(&index));
    let mut session = Session {
        mode: SearchMode::Fuzzy,
        limit: args.limit,
        offset: args.offset,
        threads: args.threads,
        case: args.case,
        types: args.types,
        addresses: args.addresses,
        access: args.access,
        repeat: args.repeat,
        warm: args.warm,
        records: Vec::new(),
    };
    for path in &args.infos {
        info(&index, path);
    }
    for (mode, text) in &args.queries {
        session.mode = *mode;
        println!("\n> {} {text:?}", mode.name());
        session.run(&engine, text);
    }
    if args.interactive || (args.queries.is_empty() && args.infos.is_empty()) {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            print!("{}> ", session.mode.name());
            let _ = std::io::stdout().flush();
            line.clear();
            if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let text = line.trim_end_matches(['\r', '\n']);
            if text.starts_with(':') {
                if !session.command(&engine, text) {
                    break;
                }
            } else if !text.is_empty() {
                session.run(&engine, text);
            }
        }
    }
    if let Some(path) = &args.json {
        let record = json!({
            "tool": "canexus-signal-engine explorer",
            "index": facts,
            "queries": session.records,
            "cache": format!("{:?}", engine.cache_statistics()),
            "threads_available": std::thread::available_parallelism().map_or(1, usize::from),
        });
        let text = serde_json::to_string_pretty(&record).unwrap_or_default();
        if let Err(e) = std::fs::write(path, text) {
            eprintln!("error: cannot write {}: {e}", path.display());
            std::process::exit(1);
        }
        println!("benchmark record written to {}", path.display());
    }
}
