//! Search over a [`SignalIndex`]: ranked pages, hierarchical tree pages,
//! parallel workers, incremental reuse and cancellation.
//!
//! Every candidate record is evaluated by the shared [`Query`] matcher; the
//! engine only avoids evaluating records that provably cannot match
//! (character masks, sound candidate sets, restriction to the previous
//! result set for monotone query edits). Results are therefore identical to
//! an exhaustive evaluation of all signals ([`crate::oracle`]), and ordering
//! uses a total key, so pages are deterministic for any thread count.

mod cache;
mod scan;
mod tree;

pub use cache::CacheStatistics;
pub use tree::{TreePage, TreeRequest, TreeRow};

use crate::annotations::{Annotations, ContextId};
use crate::index::SignalIndex;
use crate::matcher::{Hit, Options, Query};
use crate::sync::{CancellationToken, IndexGeneration, SignalId};
use crate::{mask, EngineError, Result};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use crate::matcher::Mode as SearchMode;

/// Largest supported `offset + limit` window of one ranked page.
pub const MAX_WINDOW: usize = 1 << 20;

/// Best results among which [`SearchOptions::around`] finds a signal.
pub const LOCATE_WINDOW: usize = 200_000;

/// Access restriction applied before ranking.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Access {
    #[default]
    All,
    /// Signals with a static address candidate.
    Static,
    /// Signals classified as scalar.
    Scalar,
    /// Scalar signals that are not const qualified.
    Mutable,
    /// Arrays, structures and unions with a static address candidate.
    Aggregate,
    /// Pointers with a static address candidate of their own.
    Pointer,
}

/// Inputs to an optional secondary ranking score.
#[derive(Clone, Copy, Debug)]
pub struct ScoreInput<'a> {
    pub ordinal: u64,
    pub path: &'a str,
    pub leaf: &'a str,
    pub type_name: &'a str,
    pub depth: usize,
    pub unit: Option<&'a str>,
    pub address: Option<u64>,
    pub scalar: bool,
    pub read_only: bool,
    pub descriptive: bool,
}

/// Secondary score: lower is better, applied after the match rank.
pub type ScoreFn<'q> = &'q (dyn Fn(&ScoreInput<'_>) -> u32 + Sync);

/// A complete search request. Borrowed parts must outlive the call only.
#[derive(Clone, Copy)]
pub struct SearchQuery<'q> {
    pub text: &'q str,
    pub options: &'q Options,
    pub access: Access,
    /// Include function variables without a fixed address (stack, register).
    pub locals: bool,
    /// Search array templates once, using [*] instead of concrete indices.
    /// Results represent definitions, not selected array elements.
    pub generic_arrays: bool,
    /// Restrict results to these ordinals (for example favorites).
    pub only: Option<&'q BTreeSet<u64>>,
    pub annotations: Option<&'q Annotations>,
    pub context: Option<ContextId>,
    pub secondary: Option<ScoreFn<'q>>,
}

impl<'q> SearchQuery<'q> {
    /// A query with default filters.
    #[must_use]
    pub fn new(text: &'q str, options: &'q Options) -> Self {
        Self {
            text,
            options,
            access: Access::All,
            locals: true,
            generic_arrays: false,
            only: None,
            annotations: None,
            context: None,
            secondary: None,
        }
    }

    /// True if any restriction besides the text applies.
    #[must_use]
    pub fn filtered(&self) -> bool {
        !self.text.is_empty() || self.only.is_some() || self.access != Access::All
    }
}

impl std::fmt::Debug for SearchQuery<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchQuery")
            .field("text", &self.text)
            .field("options", self.options)
            .field("access", &self.access)
            .field("locals", &self.locals)
            .field("generic_arrays", &self.generic_arrays)
            .field("only", &self.only.map(BTreeSet::len))
            .field("context", &self.context)
            .field("secondary", &self.secondary.is_some())
            .finish_non_exhaustive()
    }
}

/// Execution options of one search.
#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub offset: usize,
    pub limit: usize,
    /// Return the page with this ordinal in its middle. `offset` applies if
    /// the ordinal is not among the first [`LOCATE_WINDOW`] results.
    pub around: Option<u64>,
    /// Worker threads; 0 selects the available parallelism.
    pub threads: usize,
    /// Minimum signal count before workers are started.
    pub parallel_threshold: u64,
    pub cancel: Option<CancellationToken>,
    /// Compute highlight spans and evidence for the returned page.
    pub highlight: bool,
    /// Use character-mask pruning (disable only for benchmarks).
    pub prefilter: bool,
    /// Reuse previous candidate sets and identical pages.
    pub incremental: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 100,
            around: None,
            threads: 0,
            parallel_threshold: 50_000,
            cancel: None,
            highlight: true,
            prefilter: true,
            incremental: true,
        }
    }
}

/// How the evaluated candidates were selected.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CandidateSource {
    /// Complete hierarchy with mask pruning.
    #[default]
    Full,
    /// Previous result set of a monotone query edit.
    Incremental,
    /// Explicit ordinal restriction.
    Restricted,
    /// Identical cached page.
    Cached,
}

/// Work statistics of one search.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SearchStats {
    pub elapsed: Duration,
    /// Concrete signals reached by the traversal.
    pub visited: u64,
    /// Signals evaluated by the matcher.
    pub evaluated: u64,
    /// Subtrees skipped without visiting them.
    pub pruned: u64,
    pub threads: usize,
    pub source: CandidateSource,
}

/// One ranked result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchResult {
    pub id: SignalId,
    pub rank: u32,
    pub score: u32,
    pub depth: usize,
    pub path: String,
    pub leaf_start: usize,
    /// Highlight byte ranges within `path` (empty without highlighting).
    pub spans: Vec<std::ops::Range<usize>>,
    pub evidence: String,
    /// True for description-only entries of the selected context.
    pub descriptive: bool,
}

/// One page of ranked results with the complete match count.
#[derive(Clone, Debug)]
pub struct SearchPage {
    pub generation: IndexGeneration,
    pub total: u64,
    pub offset: usize,
    pub results: Vec<SearchResult>,
    /// False if the index is incomplete; counts cover discovered signals.
    pub complete: bool,
    pub stats: SearchStats,
}

/// Thread-safe search front end over one immutable index generation.
#[derive(Debug)]
pub struct SearchEngine {
    index: Arc<SignalIndex>,
    cache: Mutex<cache::QueryCache>,
    /// Work partitions per worker count (they depend only on the index).
    units: Mutex<Vec<(usize, Arc<Vec<scan::Unit>>)>>,
}

/// Ranking key; lexicographic, unique by ordinal.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Key {
    pub(crate) rank: u32,
    pub(crate) score: u32,
    pub(crate) depth: u8,
    pub(crate) path: String,
    pub(crate) unit: Option<String>,
    pub(crate) ordinal: u64,
}

pub(crate) struct Prepared<'q> {
    pub(crate) query: Query,
    pub(crate) required: u64,
    pub(crate) request: SearchQuery<'q>,
    pub(crate) context: Option<&'q crate::annotations::Context>,
}

impl SearchEngine {
    /// Creates an engine with a default cache budget of 64 MiB.
    #[must_use]
    pub fn new(index: Arc<SignalIndex>) -> Self {
        Self::with_cache_budget(index, 64 << 20)
    }

    /// Creates an engine whose query caches retain at most `bytes`.
    #[must_use]
    pub fn with_cache_budget(index: Arc<SignalIndex>, bytes: usize) -> Self {
        Self {
            index,
            cache: Mutex::new(cache::QueryCache::new(bytes)),
            units: Mutex::new(Vec::new()),
        }
    }

    fn units(&self, threads: usize) -> Arc<Vec<scan::Unit>> {
        let Ok(mut cached) = self.units.lock() else {
            return Arc::new(scan::units(&self.index, threads));
        };
        if let Some((_, units)) = cached.iter().find(|(t, _)| *t == threads) {
            return Arc::clone(units);
        }
        let units = Arc::new(scan::units(&self.index, threads));
        // A handful of worker counts is used in practice; keep at most four.
        if cached.len() == 4 {
            cached.remove(0);
        }
        cached.push((threads, Arc::clone(&units)));
        units
    }

    /// The index generation searched by this engine.
    #[must_use]
    pub fn index(&self) -> &Arc<SignalIndex> {
        &self.index
    }

    /// Cache counters and retained bytes.
    #[must_use]
    pub fn cache_statistics(&self) -> CacheStatistics {
        self.cache
            .lock()
            .map(|c| c.statistics())
            .unwrap_or_default()
    }

    /// Drops all cached candidate sets and pages.
    pub fn clear_cache(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }

    pub(crate) fn prepare<'q>(&self, request: &SearchQuery<'q>) -> Result<Prepared<'q>> {
        let query = Query::new(request.text, request.options).map_err(EngineError::InvalidQuery)?;
        let mut required = mask::required(request.text, request.options);
        if query.is_empty() {
            required = 0;
        }
        let context = match (request.annotations, request.context) {
            (Some(annotations), context) => {
                if annotations.generation() != self.index.generation() {
                    return Err(EngineError::StaleGeneration);
                }
                context.and_then(|c| annotations.contexts.get(c.0 as usize))
            }
            (None, _) => None,
        };
        Ok(Prepared {
            query,
            required,
            request: *request,
            context,
        })
    }

    /// Ranked search returning one page and the complete match count.
    pub fn search(&self, request: &SearchQuery<'_>, options: &SearchOptions) -> Result<SearchPage> {
        let started = Instant::now();
        let window = options
            .offset
            .checked_add(options.limit)
            .filter(|&w| w <= MAX_WINDOW)
            .ok_or(EngineError::LimitExceeded("result window"))?;
        let window = match options.around {
            Some(_) => window.max(LOCATE_WINDOW),
            None => window,
        };
        // A cached page implies that the identical query compiled before, so
        // the lookup precedes query compilation.
        let cache_key = cache::CacheKey::new(&self.index, request, options);
        if options.incremental {
            if let Some(key) = &cache_key {
                if let Ok(mut cache) = self.cache.lock() {
                    if let Some(mut page) = cache.page(key) {
                        page.stats = SearchStats {
                            elapsed: started.elapsed(),
                            source: CandidateSource::Cached,
                            ..SearchStats::default()
                        };
                        return Ok(page);
                    }
                }
            }
        }
        let prepared = self.prepare(request)?;
        let restriction = if options.incremental {
            cache_key
                .as_ref()
                .and_then(|key| self.cache.lock().ok()?.candidates(key))
        } else {
            None
        };
        let outcome = scan::ranked(
            &self.index,
            &prepared,
            options,
            window,
            restriction.as_deref(),
            |threads| self.units(threads),
        )?;
        let mut stats = outcome.stats;
        stats.source = if request.only.is_some() {
            CandidateSource::Restricted
        } else if restriction.is_some() {
            CandidateSource::Incremental
        } else {
            CandidateSource::Full
        };
        let offset = options
            .around
            .and_then(|ordinal| outcome.keys.iter().position(|key| key.ordinal == ordinal))
            .map_or(options.offset, |at| at.saturating_sub(options.limit / 2));
        let results = outcome
            .keys
            .into_iter()
            .skip(offset)
            .take(options.limit)
            .map(|key| self.result(&prepared, key, options.highlight))
            .collect::<Result<Vec<_>>>()?;
        stats.elapsed = started.elapsed();
        let page = SearchPage {
            generation: self.index.generation(),
            total: outcome.total,
            offset,
            results,
            complete: self.index.is_complete(),
            stats,
        };
        if options.incremental {
            if let (Some(key), Ok(mut cache)) = (cache_key, self.cache.lock()) {
                cache.store(key, outcome.matched, &page);
            }
        }
        Ok(page)
    }

    fn result(&self, prepared: &Prepared<'_>, key: Key, highlight: bool) -> Result<SearchResult> {
        let ix = &self.index;
        let descriptive = key.ordinal >= ix.signal_count();
        let (leaf_start, hit) = if highlight {
            let (leaf_start, hit) = scan::describe(ix, prepared, key.ordinal)?;
            (leaf_start, hit)
        } else {
            let leaf_start = if descriptive {
                0
            } else {
                let id = ix.signal(key.ordinal)?;
                if prepared.request.generic_arrays {
                    ix.generic_path(id)?.1
                } else {
                    ix.metadata(id)?.leaf_start
                }
            };
            (leaf_start, None)
        };
        let hit = hit.unwrap_or(Hit {
            rank: key.rank,
            spans: Vec::new(),
            evidence: String::new(),
        });
        Ok(SearchResult {
            id: SignalId {
                generation: ix.generation(),
                ordinal: key.ordinal,
            },
            rank: key.rank,
            score: key.score,
            depth: usize::from(key.depth),
            path: key.path,
            leaf_start,
            spans: hit.spans,
            evidence: hit.evidence,
            descriptive,
        })
    }

    /// Match details (rank, spans, evidence) of arbitrary signals, for
    /// example tree rows. `None` means the signal does not match.
    pub fn hits(&self, request: &SearchQuery<'_>, ordinals: &[u64]) -> Result<Vec<Option<Hit>>> {
        let prepared = self.prepare(request)?;
        ordinals
            .iter()
            .map(|&ordinal| scan::describe(&self.index, &prepared, ordinal).map(|(_, hit)| hit))
            .collect()
    }

    /// Hierarchical page: matches and their ancestors in preorder, honoring
    /// expanded/collapsed state, without expanding hidden array elements.
    pub fn tree_page(
        &self,
        request: &SearchQuery<'_>,
        tree: &TreeRequest<'_>,
        options: &SearchOptions,
    ) -> Result<TreePage> {
        let prepared = self.prepare(request)?;
        tree::page(&self.index, &prepared, tree, options)
    }
}
